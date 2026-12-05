use std::{
    collections::HashMap,
    sync::{Arc, RwLock, Weak},
    time::Duration,
};

use crate::{
    SocketError, SocketIoConfig,
    ack::AckInnerStream,
    adapter::Adapter,
    client::SocketData,
    errors::{ConnectFail, Error},
    handler::{BoxedConnectHandler, ConnectHandler, MakeErasedHandler},
    parser::Parser,
    socket::{DisconnectReason, Socket},
};
use socketioxide_core::{
    Sid, Str, Uid, Value,
    adapter::{BroadcastIter, CoreLocalAdapter, RemoteSocketData, SocketEmitter},
    packet::Packet,
    parser::Parse,
};

/// A [`Namespace`] constructor used for dynamic namespaces
/// A namespace constructor only hold a common handler that will be cloned
/// to the instantiated namespaces.
pub struct NamespaceCtr<A: Adapter> {
    handler: BoxedConnectHandler<A>,
}
pub struct Namespace<A: Adapter> {
    pub path: Str,
    pub(crate) adapter: Arc<A>,
    parser: Parser,
    handler: BoxedConnectHandler<A>,
    /// The sockets of the namespace, by socket id.
    sockets: RwLock<HashMap<Sid, Arc<Socket<A>>>>,
}

/// Marks a connection as joining a namespace until dropped.
struct ConnectingGuard<'a, A: Adapter> {
    ns: &'a Arc<Namespace<A>>,
    data: &'a SocketData<A>,
}
impl<'a, A: Adapter> ConnectingGuard<'a, A> {
    /// Returns `None` if the connection already joined or is joining this namespace.
    fn new(ns: &'a Arc<Namespace<A>>, data: &'a SocketData<A>) -> Option<Self> {
        // A socket is added to its connection before its guard is dropped, so the connection
        // is always found joining or in the namespace when the connection is in progress or done.
        data.start_connecting(ns).then_some(Self { ns, data })
    }
}
impl<A: Adapter> Drop for ConnectingGuard<'_, A> {
    fn drop(&mut self) {
        self.data.stop_connecting(self.ns);
    }
}

/// ===== impl NamespaceCtr =====
impl<A: Adapter> NamespaceCtr<A> {
    pub fn new<C, T>(handler: C) -> Self
    where
        C: ConnectHandler<A, T> + Send + Sync + 'static,
        T: Send + Sync + 'static,
    {
        Self {
            handler: MakeErasedHandler::new_ns_boxed(handler),
        }
    }
    pub fn get_new_ns(
        &self,
        path: Str,
        adapter_state: &A::State,
        config: &SocketIoConfig,
    ) -> Arc<Namespace<A>> {
        let handler = self.handler.boxed_clone();
        Namespace::new_boxed(path, handler, adapter_state, config)
    }
}

impl<A: Adapter> Namespace<A> {
    pub(crate) fn new<C, T>(
        path: Str,
        handler: C,
        adapter_state: &A::State,
        config: &SocketIoConfig,
    ) -> Arc<Self>
    where
        C: ConnectHandler<A, T> + Send + Sync + 'static,
        T: Send + Sync + 'static,
    {
        let handler = MakeErasedHandler::new_ns_boxed(handler);
        Self::new_boxed(path, handler, adapter_state, config)
    }

    fn new_boxed(
        path: Str,
        handler: BoxedConnectHandler<A>,
        adapter_state: &A::State,
        config: &SocketIoConfig,
    ) -> Arc<Self> {
        let parser = config.parser;
        let ack_timeout = config.ack_timeout;
        let uid = config.server_id;
        Arc::new_cyclic(|ns| Self {
            path: path.clone(),
            handler,
            parser,
            sockets: HashMap::new().into(),
            adapter: Arc::new(A::new(
                adapter_state,
                CoreLocalAdapter::new(Emitter::new(ns.clone(), parser, path, ack_timeout, uid)),
            )),
        })
    }

    /// Connects a socket to a namespace.
    ///
    /// Middlewares are first called to check if the connection is allowed.
    /// * If the handler returns an error, a connect_error packet is sent to the client.
    /// * If the handler returns Ok, a connect packet is sent to the client and the handler is called.
    ///   It runs up to its first await point before this function returns, the rest of it is spawned.
    ///
    /// A connect packet for a connection already in or joining this namespace is ignored.
    /// Otherwise it would run the handlers twice and replace (or remove, if the middlewares reject
    /// it) the socket of the connection, without calling its disconnect handler.
    pub(crate) async fn connect(
        self: Arc<Self>,
        esocket: Arc<engineioxide::Socket<SocketData<A>>>,
        auth: Option<Value>,
    ) -> Result<(), ConnectFail> {
        let Some(_guard) = ConnectingGuard::new(&self, &esocket.data) else {
            let sid = esocket.id;
            tracing::debug!(%sid, ns = %self.path, "ignoring duplicate connect packet");
            return Err(ConnectFail);
        };

        let socket: Arc<Socket<A>> = Socket::new(self.clone(), esocket.clone(), self.parser).into();
        let sid = socket.id;

        if let Err(e) = self.handler.call_middleware(socket.clone(), &auth).await {
            tracing::trace!(%sid, ns = %self.path, "emitting connect_error packet");

            // user middleware code might have made the socket join some
            // room in the local/remote adapter. The socket never enters `self.sockets`,
            // so nothing else will ever clean it up. Once disconnected, it cannot join a room anymore.
            socket.cancel_connect();

            let data = e.to_string();
            if let Err(e) = socket.send(Packet::connect_error(self.path.clone(), data)) {
                tracing::debug!(
                    %sid,
                    ns = %self.path,
                    %e,
                    "error sending connect_error packet,
                    closing conn"
                );

                esocket.close(engineioxide::DisconnectReason::TransportError);
            }
            return Err(ConnectFail);
        }

        esocket.data.add_socket(socket.clone());
        self.sockets.write().unwrap().insert(sid, socket.clone());
        tracing::trace!(%sid, ns = %self.path, "socket added to namespace");

        // The socket is in the namespace: it can be closed at any time from now on.
        // It is connected, and its handlers are called, only if its connect packet is sent.
        if let Err(e) = socket.connect() {
            tracing::debug!(%sid, ns = %self.path, %e, "error sending connect packet");

            socket.cancel_connect();
            esocket.close(engineioxide::DisconnectReason::TransportError);

            return Err(ConnectFail);
        }

        // The client may emit as soon as it reads the connect packet. The handler is not only
        // spawned: it runs here up to its first await point, to register the handlers of the
        // socket before a task gets a chance to read these events.
        self.handler.call(socket, auth);

        Ok(())
    }

    /// Removes a socket from the namespace and from its connection.
    ///
    /// The socket is in both since [`Self::connect`]: this is the only way out of either, so
    /// that they stay in sync. A socket holds its connection: it must be removed from it for
    /// both to be dropped.
    pub fn remove_socket(&self, socket: &Socket<A>) {
        let sid = socket.id;
        tracing::trace!(%sid, ns = %self.path, "removing socket from namespace");

        // The socket is removed from the namespace before its rooms: the operators only change
        // the rooms of the sockets of the namespace, so nothing is added once they are removed.
        self.sockets.write().unwrap().remove(&sid);
        self.adapter.get_local().del_all(sid);
        socket.connection().remove_socket(socket);
    }

    pub fn get_socket(&self, sid: Sid) -> Result<Arc<Socket<A>>, Error> {
        self.sockets
            .read()
            .unwrap()
            .get(&sid)
            .cloned()
            .ok_or(Error::SocketGone(sid))
    }

    pub fn get_sockets(&self) -> Vec<Arc<Socket<A>>> {
        self.sockets.read().unwrap().values().cloned().collect()
    }

    /// Closes the entire namespace :
    /// * Closes the adapter
    /// * Closes all the sockets and
    ///   their underlying connections in case of [`DisconnectReason::ClosingServer`]
    /// * Removes all the sockets from the namespace
    ///
    /// This function is using .await points only when called with [`DisconnectReason::ClosingServer`]
    pub async fn close(&self, reason: DisconnectReason) {
        use futures_util::future;
        let sockets = self.sockets.read().unwrap().clone();

        tracing::debug!(ns = %self.path, count = sockets.len(), "closing sockets in namespace");

        // The sockets are disconnected here: once the namespace is removed from the client,
        // they cannot be found anymore when their connection is closed.
        for s in sockets.values() {
            s.clone().disconnect_with(reason);
        }
        if reason == DisconnectReason::ClosingServer {
            future::join_all(sockets.values().map(|s| s.closing_server())).await;
        }
        tracing::debug!(ns = %self.path, "all sockets in namespace closed");

        if let Err(err) = self.adapter.close().await {
            tracing::debug!(ns = %self.path, ?err, "could not close adapter");
        }
    }
}

/// A type erased emitter to discard the adapter type parameter `A`.
/// Otherwise it creates a cyclic dependency between the namespace, the emitter and the adapter.
trait InnerEmitter: Send + Sync + 'static {
    /// Get the remote socket data from the socket ids.
    fn get_remote_sockets(&self, sids: BroadcastIter<'_>, uid: Uid) -> Vec<RemoteSocketData>;
    /// Get all the socket ids in the namespace.
    fn get_all_sids(&self, filter: &dyn Fn(&Sid) -> bool) -> Vec<Sid>;
    /// Send data to the list of socket ids.
    fn send_many(&self, sids: BroadcastIter<'_>, data: Value) -> Result<(), Vec<SocketError>>;
    /// Send data to the list of socket ids with volatile semantics.
    /// Errors are silently discarded.
    fn send_many_volatile(&self, sids: BroadcastIter<'_>, data: Value);
    /// Send data to the list of socket ids and get a stream of acks.
    fn send_many_with_ack(
        &self,
        sids: BroadcastIter<'_>,
        packet: Packet,
        timeout: Duration,
    ) -> (AckInnerStream, u32);
    /// Disconnect all the sockets in the list.
    fn disconnect_many(&self, sids: Vec<Sid>) -> Result<(), Vec<SocketError>>;
}

impl<A: Adapter> InnerEmitter for Namespace<A> {
    fn get_remote_sockets(&self, sids: BroadcastIter<'_>, uid: Uid) -> Vec<RemoteSocketData> {
        let sockets = self.sockets.read().unwrap();
        sids.filter_map(|sid| sockets.get(&sid))
            .map(|socket| RemoteSocketData {
                id: socket.id,
                ns: self.path.clone(),
                server_id: uid,
            })
            .collect()
    }
    fn get_all_sids(&self, filter: &dyn Fn(&Sid) -> bool) -> Vec<Sid> {
        self.sockets
            .read()
            .unwrap()
            .keys()
            .filter(|id| filter(id))
            .copied()
            .collect()
    }

    fn send_many(&self, sids: BroadcastIter<'_>, data: Value) -> Result<(), Vec<SocketError>> {
        let sockets = self.sockets.read().unwrap();
        let errs: Vec<SocketError> = sids
            .filter_map(|sid| sockets.get(&sid))
            .filter_map(|socket| socket.send_raw(data.clone()).err())
            .collect();
        if errs.is_empty() { Ok(()) } else { Err(errs) }
    }

    fn send_many_volatile(&self, sids: BroadcastIter<'_>, data: Value) {
        let sockets = self.sockets.read().unwrap();
        sids.filter_map(|sid| sockets.get(&sid))
            .for_each(|socket| socket.send_raw_volatile(data.clone()));
    }

    fn send_many_with_ack(
        &self,
        sids: BroadcastIter<'_>,
        packet: Packet,
        timeout: Duration,
    ) -> (AckInnerStream, u32) {
        let sockets_map = self.sockets.read().unwrap();
        let sockets = sids.filter_map(|sid| sockets_map.get(&sid));
        AckInnerStream::broadcast(packet, sockets, timeout)
    }

    fn disconnect_many(&self, sids: Vec<Sid>) -> Result<(), Vec<SocketError>> {
        if sids.is_empty() {
            return Ok(());
        }
        // Here we can't take a ref because this would cause a deadlock.
        // Ideally the disconnect / closing process should be refactored to avoid this.
        let sockets = {
            let sock_map = self.sockets.read().unwrap();
            sids.into_iter()
                .filter_map(|sid| sock_map.get(&sid))
                .cloned()
                .collect::<Vec<_>>()
        };

        let errs = sockets
            .into_iter()
            .filter_map(|socket| socket.disconnect().err())
            .collect::<Vec<_>>();
        if errs.is_empty() { Ok(()) } else { Err(errs) }
    }
}

/// Internal interface implementor to apply global operations on a namespace.
#[doc(hidden)]
pub struct Emitter {
    /// This `Weak<dyn>` allows to break the cyclic dependency between the namespace and the emitter.
    ns: Weak<dyn InnerEmitter>,
    parser: Parser,
    path: Str,
    ack_timeout: Duration,
    uid: Uid,
}

impl Emitter {
    fn new<A: Adapter>(
        ns: Weak<Namespace<A>>,
        parser: Parser,
        path: Str,
        ack_timeout: Duration,
        uid: Uid,
    ) -> Self {
        Self {
            ns,
            parser,
            path,
            ack_timeout,
            uid,
        }
    }
}

impl SocketEmitter for Emitter {
    type AckError = crate::AckError;
    type AckStream = AckInnerStream;

    fn get_all_sids(&self, filter: impl Fn(&Sid) -> bool) -> Vec<Sid> {
        self.ns
            .upgrade()
            .map(|ns| ns.get_all_sids(&filter))
            .unwrap_or_default()
    }
    fn get_remote_sockets(&self, sids: BroadcastIter<'_>) -> Vec<RemoteSocketData> {
        self.ns
            .upgrade()
            .map(|ns| ns.get_remote_sockets(sids, self.uid))
            .unwrap_or_default()
    }

    fn send_many(&self, sids: BroadcastIter<'_>, data: Value) -> Result<(), Vec<SocketError>> {
        match self.ns.upgrade() {
            Some(ns) => ns.send_many(sids, data),
            None => Ok(()),
        }
    }

    fn send_many_volatile(&self, sids: BroadcastIter<'_>, data: Value) {
        if let Some(ns) = self.ns.upgrade() {
            ns.send_many_volatile(sids, data);
        }
    }

    fn send_many_with_ack(
        &self,
        sids: BroadcastIter<'_>,
        packet: Packet,
        timeout: Option<Duration>,
    ) -> (Self::AckStream, u32) {
        self.ns
            .upgrade()
            .map(|ns| ns.send_many_with_ack(sids, packet, timeout.unwrap_or(self.ack_timeout)))
            .unwrap_or((AckInnerStream::empty(), 0))
    }

    fn disconnect_many(&self, sids: Vec<Sid>) -> Result<(), Vec<SocketError>> {
        match self.ns.upgrade() {
            Some(ns) => ns.disconnect_many(sids),
            None => Ok(()),
        }
    }
    fn parser(&self) -> impl Parse {
        self.parser
    }
    fn server_id(&self) -> Uid {
        self.uid
    }
    fn path(&self) -> &Str {
        &self.path
    }
    fn ack_timeout(&self) -> Duration {
        self.ack_timeout
    }
}

#[doc(hidden)]
#[cfg(feature = "__test_harness")]
impl Namespace<crate::adapter::LocalAdapter> {
    pub fn new_dummy<const S: usize>(sockets: [Sid; S]) -> Arc<Self> {
        let ns = Namespace::new("/".into(), async || (), &(), &SocketIoConfig::default());
        for sid in sockets {
            ns.sockets
                .write()
                .unwrap()
                .insert(sid, Socket::new_dummy(sid, ns.clone()).into());
        }
        ns
    }

    pub fn clean_dummy_sockets(&self) {
        self.sockets.write().unwrap().clear();
    }
}

impl<A: Adapter> std::fmt::Debug for Namespace<A> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Namespace")
            .field("path", &self.path)
            .field("sockets", &self.sockets)
            .finish()
    }
}

impl<A: Adapter> Drop for Namespace<A> {
    fn drop(&mut self) {
        tracing::debug!(ns = %self.path, "dropping namespace");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{adapter::LocalAdapter, extract::SocketRef, handler::ConnectHandler};
    use engineioxide::Socket as EIoSocket;
    use socketioxide_core::adapter::CoreAdapter;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;

    #[tokio::test]
    async fn rejected_middleware_cleans_up_joined_rooms() {
        let sid = Sid::new();
        let ns = Namespace::<LocalAdapter>::new(
            Str::from("/"),
            { async || () }.with(async |s: SocketRef| {
                s.join("room1");
                Err::<(), _>(std::io::Error::other("rejected"))
            }),
            &(),
            &SocketIoConfig::default(),
        );
        let esocket = EIoSocket::new_dummy(sid, Box::new(|_, _| ()));

        assert!(ns.clone().connect(esocket, None).await.is_err());
        assert!(ns.adapter.get_local().socket_rooms(sid).is_empty());
    }

    /// Create a namespace counting the calls of its middleware.
    /// The middleware joins `room1` on its first call, then rejects the following ones.
    fn counting_ns(calls: Arc<AtomicUsize>) -> Arc<Namespace<LocalAdapter>> {
        Namespace::<LocalAdapter>::new(
            Str::from("/"),
            { async || () }.with(async move |s: SocketRef| {
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    s.join("room1");
                    Ok(())
                } else {
                    Err(std::io::Error::other("rejected"))
                }
            }),
            &(),
            &SocketIoConfig::default(),
        )
    }

    #[tokio::test]
    async fn duplicate_connect_keeps_the_first_socket() {
        let sid = Sid::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let ns = counting_ns(calls.clone());
        let esocket = EIoSocket::new_dummy(sid, Box::new(|_, _| ()));

        assert!(ns.clone().connect(esocket.clone(), None).await.is_ok());
        let socket = esocket.data.get_socket("/").unwrap();

        assert!(ns.clone().connect(esocket, None).await.is_err());

        // The middleware would have rejected the second connection and removed the socket rooms.
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(Arc::ptr_eq(&socket, &ns.get_socket(socket.id).unwrap()));
        assert_eq!(ns.adapter.get_local().socket_rooms(socket.id).len(), 1);
    }

    /// The socket only enters the namespace after its middleware:
    /// a duplicate can be received while the first connection is still pending.
    #[tokio::test]
    async fn duplicate_connect_during_pending_middleware_is_ignored() {
        let sid = Sid::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let ns = Namespace::<LocalAdapter>::new(
            Str::from("/"),
            { async || () }.with({
                let (calls, started, release) = (calls.clone(), started.clone(), release.clone());
                async move || {
                    calls.fetch_add(1, Ordering::SeqCst);
                    started.notify_one();
                    release.notified().await;
                    Ok::<_, std::io::Error>(())
                }
            }),
            &(),
            &SocketIoConfig::default(),
        );
        let esocket = EIoSocket::new_dummy(sid, Box::new(|_, _| ()));

        let first = tokio::spawn(ns.clone().connect(esocket.clone(), None));
        started.notified().await;

        // Without a timeout, a duplicate waiting on the pending middleware would block this test.
        let duplicate = ns.clone().connect(esocket, None);
        let duplicate = tokio::time::timeout(Duration::from_millis(100), duplicate);
        assert!(duplicate.await.expect("should not wait").is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(ns.get_sockets().is_empty());

        release.notify_one();
        assert!(first.await.unwrap().is_ok());
        assert_eq!(ns.get_sockets().len(), 1);
    }

    #[tokio::test]
    async fn connect_again_after_socket_removal() {
        let sid = Sid::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let ns = Namespace::<LocalAdapter>::new(
            Str::from("/"),
            { async || () }.with({
                let calls = calls.clone();
                async move || {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Ok::<_, std::io::Error>(())
                }
            }),
            &(),
            &SocketIoConfig::default(),
        );
        let esocket = EIoSocket::new_dummy(sid, Box::new(|_, _| ()));

        assert!(ns.clone().connect(esocket.clone(), None).await.is_ok());
        let first = esocket.data.get_socket("/").unwrap();
        ns.remove_socket(&first);

        assert!(ns.clone().connect(esocket.clone(), None).await.is_ok());
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let second = esocket.data.get_socket("/").unwrap();
        assert!(!Arc::ptr_eq(&first, &second));
        assert!(Arc::ptr_eq(&second, &ns.get_socket(second.id).unwrap()));
    }

    #[tokio::test]
    async fn connect_again_after_rejected_middleware() {
        let sid = Sid::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let ns = Namespace::<LocalAdapter>::new(
            Str::from("/"),
            { async || () }.with({
                let calls = calls.clone();
                async move || {
                    if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                        Err(std::io::Error::other("rejected"))
                    } else {
                        Ok(())
                    }
                }
            }),
            &(),
            &SocketIoConfig::default(),
        );
        let esocket = EIoSocket::new_dummy(sid, Box::new(|_, _| ()));

        assert!(ns.clone().connect(esocket.clone(), None).await.is_err());
        assert!(ns.clone().connect(esocket, None).await.is_ok());
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    /// A socket whose connect packet cannot be sent never connected to the namespace:
    /// neither its connect handler nor its disconnect handler are called.
    #[tokio::test]
    async fn failed_connect_packet_calls_no_handler() {
        let sid = Sid::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let closed = Arc::new(AtomicUsize::new(0));
        let ns = Namespace::<LocalAdapter>::new(
            Str::from("/"),
            {
                let calls = calls.clone();
                async move || {
                    calls.fetch_add(1, Ordering::SeqCst);
                }
            }
            .with({
                let calls = calls.clone();
                async move |s: SocketRef| {
                    s.on_disconnect(async move || {
                        calls.fetch_add(1, Ordering::SeqCst);
                    });
                    Ok::<_, std::io::Error>(())
                }
            }),
            &(),
            &SocketIoConfig::default(),
        );
        let close_fn = {
            let closed = closed.clone();
            move |_, reason| {
                assert!(matches!(
                    reason,
                    engineioxide::DisconnectReason::TransportError
                ));
                closed.fetch_add(1, Ordering::SeqCst);
            }
        };
        // The packets are never read: the connect packet cannot be sent once the buffer is full.
        let (esocket, _rx) = EIoSocket::new_dummy_piped(sid, Box::new(close_fn), 1);
        while esocket.emit("full").is_ok() {
            tokio::task::yield_now().await;
        }

        assert!(ns.clone().connect(esocket.clone(), None).await.is_err());
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(ns.get_sockets().is_empty());
        assert!(esocket.data.get_sockets().is_empty());
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(closed.load(Ordering::SeqCst), 1);
    }

    /// A socket holds its connection, which holds the socket: it must be dropped once removed.
    #[tokio::test]
    async fn removed_socket_is_dropped() {
        let ns = Namespace::<LocalAdapter>::new(
            Str::from("/"),
            async |s: SocketRef| s.on_disconnect(async || ()),
            &(),
            &SocketIoConfig::default(),
        );
        let esocket = EIoSocket::new_dummy(Sid::new(), Box::new(|_, _| ()));
        assert!(ns.clone().connect(esocket.clone(), None).await.is_ok());
        let socket = esocket.data.get_socket("/").unwrap();
        let weak = Arc::downgrade(&socket);

        socket.disconnect_with(DisconnectReason::ClientNSDisconnect);
        tokio::time::sleep(Duration::from_millis(10)).await;

        assert!(esocket.data.get_sockets().is_empty());
        assert!(ns.get_sockets().is_empty());
        assert!(weak.upgrade().is_none());
    }

    /// A socket is not connected in its middlewares: there is nothing to disconnect.
    #[tokio::test]
    async fn disconnect_in_middleware_is_ignored() {
        let sid = Sid::new();
        let ns = Namespace::<LocalAdapter>::new(
            Str::from("/"),
            { async || () }.with(async |s: SocketRef| {
                s.disconnect().unwrap();
                Ok::<_, std::io::Error>(())
            }),
            &(),
            &SocketIoConfig::default(),
        );
        let (esocket, mut rx) = EIoSocket::new_dummy_piped(sid, Box::new(|_, _| ()), 16);

        assert!(ns.clone().connect(esocket.clone(), None).await.is_ok());
        assert!(esocket.data.get_socket("/").unwrap().connected());

        // Only the connect packet is sent.
        let packet = rx.recv().await.unwrap();
        assert!(matches!(&packet, engineioxide::Packet::Message(msg) if msg.starts_with('0')));
        tokio::task::yield_now().await;
        assert!(rx.try_recv().is_err());
    }
}
