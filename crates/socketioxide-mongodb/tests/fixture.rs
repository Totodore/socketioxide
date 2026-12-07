#![allow(dead_code)]

use futures_core::Stream;
use socketioxide_core::Uid;
use socketioxide_mongodb::{
    CustomMongoDbAdapter, MongoDbAdapterConfig, MongoDbAdapterCtr,
    drivers::{Driver, Item, ItemHeader},
};
use std::{
    pin::Pin,
    str::FromStr,
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    task,
    time::Duration,
};
use tokio::sync::mpsc;

use socketioxide::{SocketIo, SocketIoConfig, adapter::Emitter};

/// Spawns a number of servers with a stub driver for testing.
/// Every server will be connected to every other server.
pub fn spawn_servers<const N: usize>() -> [SocketIo<CustomMongoDbAdapter<Emitter, StubDriver>>; N] {
    let sync_buff = Arc::new(RwLock::new(Vec::with_capacity(N)));
    spawn_inner(sync_buff, MongoDbAdapterConfig::default()).0
}

/// Spawns `N` servers with a custom config and returns a handle to each stub driver,
/// to make its event stream or its `watch` method fail.
pub fn spawn_servers_with_handles<const N: usize>(
    config: MongoDbAdapterConfig,
) -> (
    [SocketIo<CustomMongoDbAdapter<Emitter, StubDriver>>; N],
    [StubDriver; N],
) {
    let sync_buff = Arc::new(RwLock::new(Vec::with_capacity(N)));
    spawn_inner(sync_buff, config)
}

pub fn spawn_servers_with_request_timeout<const N: usize>(
    request_timeout: Duration,
) -> [SocketIo<CustomMongoDbAdapter<Emitter, StubDriver>>; N] {
    let sync_buff = Arc::new(RwLock::new(Vec::with_capacity(N)));
    let config = MongoDbAdapterConfig::default().with_request_timeout(request_timeout);
    spawn_inner(sync_buff, config).0
}

pub fn spawn_buggy_servers<const N: usize>(
    timeout: Duration,
) -> [SocketIo<CustomMongoDbAdapter<Emitter, StubDriver>>; N] {
    let sync_buff = Arc::new(RwLock::new(Vec::with_capacity(N)));
    let config = MongoDbAdapterConfig::default().with_request_timeout(timeout);
    let (res, _handles) = spawn_inner(sync_buff.clone(), config);

    // Reinject a false heartbeat request to simulate a bad number of servers.
    // This will trigger timeouts when expecting responses from all servers.
    let uid: Uid = Uid::from_str("PHHq01ObWy7Godqx").unwrap();
    let header = ItemHeader::Req { target: None };
    // Heartbeat request
    let data = vec![
        150, 176, 80, 72, 72, 113, 48, 49, 79, 98, 87, 121, 55, 71, 111, 100, 113, 120, 176, 90,
        71, 57, 75, 49, 114, 55, 120, 83, 76, 66, 105, 74, 89, 87, 68, 20, 192, 192, 149, 0, 144,
        144, 192, 192,
    ];
    for (_, tx) in sync_buff.read().unwrap().iter() {
        tx.try_send(Item {
            origin: uid,
            header: header.clone(),
            ns: "/".to_string(),
            data: data.clone(),
            created_at: None,
        })
        .unwrap();
    }

    res
}

fn spawn_inner<const N: usize>(
    sync_buff: Arc<RwLock<ResponseHandlers>>,
    config: MongoDbAdapterConfig,
) -> (
    [SocketIo<CustomMongoDbAdapter<Emitter, StubDriver>>; N],
    [StubDriver; N],
) {
    let (ios, handles) = [0; N]
        .map(|_| {
            let server_id = Uid::new();
            let (driver, mut rx, tx) = StubDriver::new();

            // pipe messages to all other servers
            sync_buff.write().unwrap().push((server_id, tx));
            let sync_buff = sync_buff.clone();
            tokio::spawn(async move {
                while let Some(ref item @ Item { ref header, .. }) = rx.recv().await {
                    tracing::debug!("received data to broadcast {:?}", header);
                    for (server_id, tx) in sync_buff.read().unwrap().iter() {
                        if item.origin != *server_id {
                            tracing::debug!("sending data for {:?}", header);
                            tx.try_send(item.clone()).unwrap();
                        }
                    }
                }
            });

            let adapter = MongoDbAdapterCtr::new_with_driver(driver.clone(), config.clone());
            let mut config = SocketIoConfig::default();
            config.server_id = server_id;
            let (_svc, io) = SocketIo::builder()
                .with_config(config)
                .with_adapter::<CustomMongoDbAdapter<_, _>>(adapter)
                .build_svc();
            (io, driver)
        })
        .into_iter()
        .collect::<(Vec<_>, Vec<_>)>();

    (ios.try_into().unwrap(), handles.try_into().unwrap())
}

type ResponseHandlers = Vec<(Uid, mpsc::Sender<Item>)>;
/// The sending side of the event streams returned by `watch`.
type StreamHandlers = Vec<(Uid, mpsc::Sender<Result<Item, StubError>>)>;

#[derive(Debug, thiserror::Error)]
pub enum StubError {
    #[error("injected stub driver failure")]
    Injected,
}

#[derive(Debug, Clone)]
pub struct StubDriver {
    tx: mpsc::Sender<Item>,
    handlers: Arc<RwLock<StreamHandlers>>,
    /// While true, `watch` returns a driver error.
    fail_watch: Arc<AtomicBool>,
}

impl StubDriver {
    pub fn new() -> (Self, mpsc::Receiver<Item>, mpsc::Sender<Item>) {
        let (tx, rx) = mpsc::channel(255); // driver emitter
        let (tx1, rx1) = mpsc::channel(255); // driver receiver
        let handlers = Arc::new(RwLock::new(Vec::new()));

        tokio::spawn(pipe_handlers(rx1, handlers.clone()));

        let driver = Self {
            tx,
            handlers,
            fail_watch: Arc::new(AtomicBool::new(false)),
        };
        (driver, rx, tx1)
    }

    /// Make the event streams yield an error, like a change stream that could not be
    /// resumed: the events are dropped until `watch` is called again.
    pub fn fail_streams(&self) {
        for (_, handler) in self.handlers.write().unwrap().drain(..) {
            handler.try_send(Err(StubError::Injected)).unwrap();
        }
    }
    /// End the event streams: the events are dropped until `watch` is called again.
    pub fn end_streams(&self) {
        self.handlers.write().unwrap().clear();
    }
    /// While set, `watch` returns a driver error.
    pub fn fail_watch(&self, fail: bool) {
        self.fail_watch.store(fail, Ordering::SeqCst);
    }
}

async fn pipe_handlers(mut rx: mpsc::Receiver<Item>, handlers: Arc<RwLock<StreamHandlers>>) {
    while let Some(ref item @ Item { ref header, .. }) = rx.recv().await {
        let handlers = handlers.read().unwrap();
        tracing::debug!(
            handlers = handlers.len(),
            "received data to broadcast {:?}",
            header
        );
        for (uid, handler) in &*handlers {
            if *uid != item.origin {
                handler.try_send(Ok(item.clone())).unwrap();
            }
        }
    }
}

pin_project_lite::pin_project! {
    pub struct StreamWrapper {
        #[pin]
        rx: mpsc::Receiver<Result<Item, StubError>>,
    }
}

impl Stream for StreamWrapper {
    type Item = Result<Item, StubError>;

    fn poll_next(
        self: Pin<&mut Self>,
        cx: &mut task::Context<'_>,
    ) -> task::Poll<Option<Self::Item>> {
        self.project().rx.poll_recv(cx)
    }
}

impl Driver for StubDriver {
    type Error = StubError;
    type EvStream = StreamWrapper;

    async fn emit(&self, item: &Item) -> Result<(), Self::Error> {
        self.tx.try_send(item.clone()).unwrap();
        Ok(())
    }
    async fn watch(&self, server_id: Uid, _ns: &str) -> Result<Self::EvStream, Self::Error> {
        if self.fail_watch.load(Ordering::SeqCst) {
            return Err(StubError::Injected);
        }
        let (tx, rx) = mpsc::channel(255);
        self.handlers.write().unwrap().push((server_id, tx));
        Ok(StreamWrapper { rx })
    }
}

#[macro_export]
macro_rules! timeout_rcv_err {
    ($srx:expr) => {
        tokio::time::timeout(std::time::Duration::from_millis(10), $srx.recv())
            .await
            .unwrap_err();
    };
}

#[macro_export]
macro_rules! timeout_rcv {
    ($srx:expr) => {
        TryInto::<String>::try_into(
            tokio::time::timeout(std::time::Duration::from_millis(10), $srx.recv())
                .await
                .unwrap()
                .unwrap(),
        )
        .unwrap()
    };
    ($srx:expr, $t:expr) => {
        TryInto::<String>::try_into(
            tokio::time::timeout(std::time::Duration::from_millis($t), $srx.recv())
                .await
                .unwrap()
                .unwrap(),
        )
        .unwrap()
    };
}
