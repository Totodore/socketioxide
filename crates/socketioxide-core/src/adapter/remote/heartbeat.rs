//! Shared heartbeat/liveness logic for remote adapters.

use std::{
    future::Future,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use tokio::time::MissedTickBehavior;

use super::remote_packet::{RequestOut, RequestTypeIn, RequestTypeOut};
use crate::Uid;

/// Tracks the liveness of remote nodes based on the heartbeats they send.
pub struct HeartbeatTracker {
    /// The last time each remote node was seen alive.
    nodes_liveness: Mutex<Vec<(Uid, Instant)>>,
    /// The duration after which a node is considered dead.
    hb_timeout: Duration,
}

impl HeartbeatTracker {
    /// Create a new `HeartbeatTracker` with the given heartbeat timeout.
    pub fn new(hb_timeout: Duration) -> Self {
        Self {
            nodes_liveness: Mutex::new(Vec::new()),
            hb_timeout,
        }
    }

    /// Record a heartbeat received from `origin`.
    ///
    /// Returns `true` if the node is new, `false` if the node was already known.
    pub fn on_heartbeat(&self, origin: Uid) -> bool {
        let mut nodes_liveness = self.nodes_liveness.lock().unwrap();
        for (id, liveness) in nodes_liveness.iter_mut() {
            if *id == origin {
                *liveness = Instant::now();
                return false;
            }
        }
        nodes_liveness.push((origin, Instant::now()));
        true
    }

    /// The number of live nodes, including the current one.
    ///
    /// Dead nodes are pruned from the tracker.
    pub fn server_count(&self) -> u16 {
        let threshold = Instant::now() - self.hb_timeout;
        let mut nodes_liveness = self.nodes_liveness.lock().unwrap();
        nodes_liveness.retain(|(_, v)| v > &threshold);
        (nodes_liveness.len() + 1) as u16
    }

    /// Whether the given remote node is currently considered alive.
    pub fn is_alive(&self, uid: Uid) -> bool {
        let threshold = Instant::now() - self.hb_timeout;
        self.nodes_liveness
            .lock()
            .unwrap()
            .iter()
            .any(|(id, liveness)| *id == uid && *liveness > threshold)
    }
}

/// The sending side of the heartbeat protocol, implemented by the remote adapters.
pub trait HeartbeatSender: Send + Sync + 'static {
    /// The error type returned by the adapter.
    type Error: std::error::Error + Send + 'static;

    /// The unique identifier of the current node.
    fn uid(&self) -> Uid;

    /// Send a request to a specific target node or broadcast it to all nodes
    /// if no target is specified.
    fn send_req(
        &self,
        req: RequestOut<'_>,
        target: Option<Uid>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Emit a heartbeat to the specified target node or broadcast it to all nodes.
    fn emit_heartbeat(
        &self,
        target: Option<Uid>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send {
        async move {
            self.send_req(
                RequestOut::new_empty(self.uid(), RequestTypeOut::Heartbeat),
                target,
            )
            .await
        }
    }

    /// Emit an initial heartbeat to all nodes.
    fn emit_init_heartbeat(&self) -> impl Future<Output = Result<(), Self::Error>> + Send {
        async move {
            self.send_req(
                RequestOut::new_empty(self.uid(), RequestTypeOut::InitHeartbeat),
                None,
            )
            .await
        }
    }

    /// Receive a heartbeat from a remote node.
    ///
    /// It might be an [`RequestTypeIn::InitHeartbeat`] packet, in which case a
    /// heartbeat is re-emitted to the origin node so it discovers the current one.
    ///
    /// The reply is sent even if the origin node is already known: a node that
    /// lost the messages of the cluster for a while emits a new
    /// [`RequestTypeIn::InitHeartbeat`] to discover the live nodes again.
    fn recv_heartbeat(
        self: &Arc<Self>,
        tracker: &HeartbeatTracker,
        req_type: RequestTypeIn,
        origin: Uid,
    ) {
        tracing::debug!(?req_type, "heartbeat received");
        tracker.on_heartbeat(origin);
        if matches!(req_type, RequestTypeIn::InitHeartbeat) {
            tracing::debug!(
                ?origin,
                "initial heartbeat detected, saying hello to the node"
            );

            let this = self.clone();
            tokio::spawn(async move {
                if let Err(err) = this.emit_heartbeat(Some(origin)).await {
                    tracing::warn!(?err, "could not re-emit heartbeat after new node detection");
                }
            });
        }
    }
}

/// Run the heartbeat loop, emitting a heartbeat to all nodes every `hb_interval`.
///
/// The first tick is skipped as it yields immediately.
///
/// A heartbeat that could not be emitted is logged and the loop keeps running:
/// the other nodes would otherwise consider this one dead for good after a
/// transient failure of the backend. The loop never returns.
pub async fn heartbeat_loop<S: HeartbeatSender>(
    adapter: Arc<S>,
    hb_interval: Duration,
) -> Result<(), S::Error> {
    let mut interval = tokio::time::interval(hb_interval);
    // A slow failing emission must not be followed by a burst of heartbeats.
    interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
    interval.tick().await; // first tick yields immediately
    loop {
        interval.tick().await;
        if let Err(err) = adapter.emit_heartbeat(None).await {
            tracing::warn!(%err, "could not emit heartbeat");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{Arc, Mutex},
        time::Duration,
    };

    use super::*;

    /// Records the requests it sends. The first `failures` ones fail.
    struct TestSender {
        uid: Uid,
        failures: Mutex<usize>,
        sent: Mutex<Vec<(RequestTypeIn, Option<Uid>)>>,
        notify: tokio::sync::Notify,
    }

    impl TestSender {
        fn new(failures: usize) -> Arc<Self> {
            Arc::new(Self {
                uid: Uid::new(),
                failures: Mutex::new(failures),
                sent: Mutex::new(Vec::new()),
                notify: tokio::sync::Notify::new(),
            })
        }

        /// Wait for the next sent request.
        async fn next_sent(&self) -> (RequestTypeIn, Option<Uid>) {
            loop {
                if let Some(sent) = self.sent.lock().unwrap().pop() {
                    return sent;
                }
                tokio::time::timeout(Duration::from_secs(1), self.notify.notified())
                    .await
                    .expect("a request should be sent");
            }
        }
    }

    impl HeartbeatSender for TestSender {
        type Error = std::io::Error;

        fn uid(&self) -> Uid {
            self.uid
        }

        async fn send_req(
            &self,
            req: RequestOut<'_>,
            target: Option<Uid>,
        ) -> Result<(), Self::Error> {
            let failed = {
                let mut failures = self.failures.lock().unwrap();
                let failed = *failures > 0;
                *failures = failures.saturating_sub(1);
                failed
            };
            if failed {
                return Err(std::io::Error::other("backend unreachable"));
            }
            let req_type = match req.r#type {
                RequestTypeOut::Heartbeat => RequestTypeIn::Heartbeat,
                RequestTypeOut::InitHeartbeat => RequestTypeIn::InitHeartbeat,
                _ => unreachable!("only heartbeats are sent"),
            };
            self.sent.lock().unwrap().push((req_type, target));
            self.notify.notify_one();
            Ok(())
        }
    }

    #[test]
    fn on_heartbeat_new_node() {
        let tracker = HeartbeatTracker::new(Duration::from_secs(60));
        assert!(tracker.on_heartbeat(Uid::new()));
    }

    #[test]
    fn on_heartbeat_known_node() {
        let tracker = HeartbeatTracker::new(Duration::from_secs(60));
        let uid = Uid::new();
        assert!(tracker.on_heartbeat(uid));
        assert!(!tracker.on_heartbeat(uid));
    }

    #[test]
    fn server_count_includes_self() {
        let tracker = HeartbeatTracker::new(Duration::from_secs(60));
        assert_eq!(tracker.server_count(), 1);
        tracker.on_heartbeat(Uid::new());
        tracker.on_heartbeat(Uid::new());
        assert_eq!(tracker.server_count(), 3);
    }

    #[test]
    fn dead_nodes_are_pruned() {
        let tracker = HeartbeatTracker::new(Duration::from_millis(50));
        tracker.on_heartbeat(Uid::new());
        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(tracker.server_count(), 1);
    }

    #[test]
    fn is_alive_reflects_timeout() {
        let tracker = HeartbeatTracker::new(Duration::from_millis(50));
        let uid = Uid::new();
        assert!(!tracker.is_alive(uid));
        tracker.on_heartbeat(uid);
        assert!(tracker.is_alive(uid));
        std::thread::sleep(Duration::from_millis(60));
        assert!(!tracker.is_alive(uid));
    }

    #[tokio::test]
    async fn recv_heartbeat_emits_reply_for_new_node() {
        let adapter = TestSender::new(0);
        let tracker = HeartbeatTracker::new(Duration::from_secs(60));
        let origin = Uid::new();
        adapter.recv_heartbeat(&tracker, RequestTypeIn::InitHeartbeat, origin);
        assert!(matches!(
            adapter.next_sent().await,
            (RequestTypeIn::Heartbeat, Some(target)) if target == origin
        ));
    }

    /// A node that was already known emits a new initial heartbeat when it lost
    /// the messages of the cluster for a while: it must get a reply too.
    #[tokio::test]
    async fn recv_heartbeat_emits_reply_for_known_node() {
        let adapter = TestSender::new(0);
        let tracker = HeartbeatTracker::new(Duration::from_secs(60));
        let origin = Uid::new();
        assert!(tracker.on_heartbeat(origin));
        adapter.recv_heartbeat(&tracker, RequestTypeIn::InitHeartbeat, origin);
        assert!(matches!(
            adapter.next_sent().await,
            (RequestTypeIn::Heartbeat, Some(target)) if target == origin
        ));
    }

    #[tokio::test]
    async fn recv_heartbeat_does_not_reply_to_regular_heartbeat() {
        let adapter = TestSender::new(0);
        let tracker = HeartbeatTracker::new(Duration::from_secs(60));
        adapter.recv_heartbeat(&tracker, RequestTypeIn::Heartbeat, Uid::new());
        tokio::task::yield_now().await;
        assert!(adapter.sent.lock().unwrap().is_empty());
        assert_eq!(tracker.server_count(), 2);
    }

    #[tokio::test]
    async fn heartbeat_loop_survives_failed_emissions() {
        let adapter = TestSender::new(2);
        let task = tokio::spawn(heartbeat_loop(adapter.clone(), Duration::from_millis(10)));
        assert!(matches!(
            adapter.next_sent().await,
            (RequestTypeIn::Heartbeat, None)
        ));
        assert_eq!(*adapter.failures.lock().unwrap(), 0);
        assert!(!task.is_finished());
        task.abort();
    }
}
