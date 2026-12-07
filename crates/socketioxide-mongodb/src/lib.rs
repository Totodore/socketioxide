#![warn(missing_docs)]
#![cfg_attr(docsrs, feature(doc_cfg))]
//! # A mongodb adapter implementation for the socketioxide crate.
//! The adapter is used to communicate with other nodes of the same application.
//! This allows to broadcast messages to sockets connected on other servers,
//! to get the list of rooms, to add or remove sockets from rooms, etc.
//!
//! To achieve this, the adapter uses [change streams](https://www.mongodb.com/docs/manual/changeStreams/)
//! on a collection. The message expiration process is either handled with TTL-indexes or a capped collection.
//! If you change the message expiration strategy, make sure to first drop the collection.
//! MongoDB doesn't support switching from capped to TTL-indexes on an existing collection.
//!
//! The [`Driver`] abstraction allows the use of any mongodb client.
//! One implementation is provided:
//! * [`MongoDbDriver`](crate::drivers::mongodb::MongoDbDriver) for the [`mongodb`] crate.
//!
//! You can also implement your own driver by implementing the [`Driver`] trait.
//!
//! <div class="warning">
//!     The provided driver implementation is using change streams.
//!     They are only available on replica sets and sharded clusters.
//!     Make sure your mongodb server/cluster is configured accordingly.
//! </div>
//!
//! <div class="warning">
//!     Socketioxide-mongodb is not compatible with <code>@socketio/mongodb-adapter</code>
//!     and <code>@socketio/mongodb-emitter</code>. They use completely different protocols and
//!     cannot be used together. Do not mix socket.io JS servers with socketioxide rust servers.
//! </div>
//!
//! ## Example with the default mongodb driver
//! ```rust
//! # use socketioxide::{SocketIo, extract::{SocketRef, Data}, adapter::Adapter};
//! # use socketioxide_mongodb::{MongoDbAdapterCtr, MongoDbAdapter};
//! # async fn doc_main() -> Result<(), Box<dyn std::error::Error>> {
//! async fn on_connect<A: Adapter>(socket: SocketRef<A>) {
//!     socket.join("room1");
//!     socket.on("event", on_event);
//!     let _ = socket.broadcast().emit("hello", "world").await.ok();
//! }
//! async fn on_event<A: Adapter>(socket: SocketRef<A>, Data(data): Data<String>) {}
//!
//! const URI: &str = "mongodb://127.0.0.1:27017/?replicaSet=rs0&directConnection=true";
//! let client = mongodb::Client::with_uri_str(URI).await?;
//! let adapter = MongoDbAdapterCtr::new_with_mongodb(client.database("test")).await?;
//! let (layer, io) = SocketIo::builder()
//!     .with_adapter::<MongoDbAdapter<_>>(adapter)
//!     .build_layer();
//! Ok(())
//! # }
//! ```
//!
//! Check the [`chat example`](https://github.com/Totodore/socketioxide/tree/main/examples/chat)
//! for more complete examples.
//!
//! ## How does it work?
//!
//! The [`MongoDbAdapterCtr`] is a constructor for the [`MongoDbAdapter`] which is an implementation of
//! the [`Adapter`](https://docs.rs/socketioxide/latest/socketioxide/adapter/trait.Adapter.html) trait.
//! The constructor takes a [`mongodb::Database`] as an argument and will configure a collection
//! according to the chosen message expiration strategy (TTL indexes or capped collection).
//!
//! Then, for each namespace, an adapter is created and it takes a corresponding [`CoreLocalAdapter`].
//! The [`CoreLocalAdapter`] allows to manage the local rooms and local sockets. The default `LocalAdapter`
//! is simply a wrapper around this [`CoreLocalAdapter`].
//!
//! Once it is created the adapter is initialized with the [`MongoDbAdapter::init`] method.
//! It will listen to changes on the event collection and emit heartbeats,
//! messages are composed of a header (in bson) and a binary payload encoded with msgpack.
//! Headers are used to filter and route messages to server/namespaces/event handlers.
//!
//! All messages are encoded with msgpack.
//!
//! There are 7 types of requests:
//! * Broadcast a packet to all the matching sockets.
//! * Broadcast a packet to all the matching sockets and wait for a stream of acks.
//! * Disconnect matching sockets.
//! * Get all the rooms.
//! * Add matching sockets to rooms.
//! * Remove matching sockets to rooms.
//! * Fetch all the remote sockets matching the options.
//! * Heartbeat
//! * Initial heartbeat. When receiving a initial heartbeat all other servers reply a heartbeat immediately.
//!
//! For ack streams, the adapter will first send a `BroadcastAckCount` response to the server that sent the request,
//! and then send the acks as they are received (more details in [`MongoDbAdapter::broadcast_with_ack`] fn).
//!
//! On the other side, each time an action has to be performed on the local server, the adapter will
//! first broadcast a request to all the servers and then perform the action locally.

use std::{
    borrow::Cow,
    collections::HashMap,
    fmt, future,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

use futures_core::{Stream, future::Future};
use futures_util::{StreamExt, future::Either};
use serde::{Serialize, de::DeserializeOwned};
use socketioxide_core::{
    Sid, Uid,
    adapter::errors::{AdapterError, BroadcastError},
    adapter::{
        BroadcastOptions, CoreAdapter, CoreLocalAdapter, DefinedAdapter, RemoteSocketData, Room,
        RoomParam, SocketEmitter,
        remote::{
            InitRes as CoreInitRes,
            heartbeat::{HeartbeatSender, HeartbeatTracker, heartbeat_loop},
            operations::RemoteOperations,
            remote_packet::{
                RequestIn, RequestOut, RequestTypeIn, RequestTypeOut, Response, ResponseTypeId,
            },
            request::RemoteRequestHandler,
            stream::{
                AckStream, ChanStream, DropStream, ResponseHandlers, insert_response_handler,
                wait_responses,
            },
        },
    },
    packet::Packet,
};
use tokio::{sync::mpsc, task::AbortHandle};

use drivers::{Driver, Item, ItemHeader};

/// Drivers are an abstraction over the pub/sub backend used by the adapter.
/// You can use the provided implementation or implement your own.
pub mod drivers;

/// The delay before the first attempt to watch again the events of the collection.
const REWATCH_MIN_DELAY: Duration = Duration::from_millis(100);
/// The maximum delay between two attempts to watch again the events of the collection.
const REWATCH_MAX_DELAY: Duration = Duration::from_secs(5);

/// The configuration of the [`MongoDbAdapter`].
#[derive(Debug, Clone)]
pub struct MongoDbAdapterConfig {
    /// The heartbeat timeout duration. If a remote node does not respond within this duration,
    /// it will be considered disconnected. Default is 60 seconds.
    pub hb_timeout: Duration,
    /// The heartbeat interval duration. The current node will broadcast a heartbeat to the
    /// remote nodes at this interval. Default is 10 seconds.
    pub hb_interval: Duration,
    /// The request timeout. When expecting a response from remote nodes, if they do not respond within
    /// this duration, the request will be considered failed. Default is 5 seconds.
    pub request_timeout: Duration,
    /// The channel size used to receive ack responses. Default is 255.
    ///
    /// If you have a lot of servers/sockets and that you may miss acknowledgement because they arrive faster
    /// than you poll them with the returned stream, you might want to increase this value.
    pub ack_response_buffer: usize,
    /// The collection name used to store socket.io data. Default is "socket.io-adapter".
    pub collection: Cow<'static, str>,
    /// The [`MessageExpirationStrategy`] used to remove old documents.
    /// Default is `Ttl(Duration::from_secs(60))`.
    pub expiration_strategy: MessageExpirationStrategy,
}

/// The strategy used to remove old documents in the mongodb collection.
/// The default mongodb driver supports both [TTL indexes](https://www.mongodb.com/docs/manual/core/index-ttl/)
/// and [capped collections](https://www.mongodb.com/docs/manual/core/capped-collections/).
///
/// Prefer the [`MessageExpirationStrategy::TtlIndex`] strategy for better performance and usability.
#[derive(Debug, Clone)]
pub enum MessageExpirationStrategy {
    /// Use a TTL index to expire documents after a certain duration.
    #[cfg(feature = "ttl-index")]
    TtlIndex(Duration),
    /// Use a capped collection to limit the size in bytes of the collection. Older messages are removed.
    ///
    /// Be aware that if you send a message that is bigger than your capped collection's size,
    /// it will be rejected and won't be broadcast.
    CappedCollection(u64),
}

impl MongoDbAdapterConfig {
    /// Create a new [`MongoDbAdapterConfig`] with default values.
    pub fn new() -> Self {
        Self {
            hb_timeout: Duration::from_secs(60),
            hb_interval: Duration::from_secs(10),
            request_timeout: Duration::from_secs(5),
            ack_response_buffer: 255,
            collection: Cow::Borrowed("socket.io-adapter"),
            #[cfg(feature = "ttl-index")]
            expiration_strategy: MessageExpirationStrategy::TtlIndex(Duration::from_secs(60)),
            #[cfg(not(feature = "ttl-index"))]
            expiration_strategy: MessageExpirationStrategy::CappedCollection(1024 * 1024), // 1MB
        }
    }
    /// The heartbeat timeout duration. If a remote node does not respond within this duration,
    /// it will be considered disconnected. Default is 60 seconds.
    pub fn with_hb_timeout(mut self, hb_timeout: Duration) -> Self {
        self.hb_timeout = hb_timeout;
        self
    }
    /// The heartbeat interval duration. The current node will broadcast a heartbeat to the
    /// remote nodes at this interval. Default is 10 seconds.
    pub fn with_hb_interval(mut self, hb_interval: Duration) -> Self {
        self.hb_interval = hb_interval;
        self
    }
    /// The request timeout. When expecting a response from remote nodes, if they do not respond within
    /// this duration, the request will be considered failed. Default is 5 seconds.
    pub fn with_request_timeout(mut self, request_timeout: Duration) -> Self {
        self.request_timeout = request_timeout;
        self
    }
    /// The channel size used to receive ack responses. Default is 255.
    ///
    /// If you have a lot of servers/sockets and that you may miss acknowledgement because they arrive faster
    /// than you poll them with the returned stream, you might want to increase this value.
    pub fn with_ack_response_buffer(mut self, ack_response_buffer: usize) -> Self {
        self.ack_response_buffer = ack_response_buffer;
        self
    }
    /// The collection name used to store socket.io data. Default is "socket.io-adapter".
    pub fn with_collection(mut self, collection: impl Into<Cow<'static, str>>) -> Self {
        self.collection = collection.into();
        self
    }
    /// The [`MessageExpirationStrategy`] used to remove old documents.
    /// Default is `TtlIndex(Duration::from_secs(60))` with the `ttl-index` feature enabled.
    /// Otherwise it is `CappedCollection(1MB)`
    pub fn with_expiration_strategy(
        mut self,
        expiration_strategy: MessageExpirationStrategy,
    ) -> Self {
        self.expiration_strategy = expiration_strategy;
        self
    }
}

impl Default for MongoDbAdapterConfig {
    fn default() -> Self {
        Self::new()
    }
}

/// The adapter constructor. For each namespace you define, a new adapter instance is created
/// from this constructor.
#[derive(Debug, Clone)]
pub struct MongoDbAdapterCtr<D> {
    driver: D,
    config: MongoDbAdapterConfig,
}

#[cfg(feature = "mongodb")]
impl MongoDbAdapterCtr<drivers::mongodb::MongoDbDriver> {
    /// Create a new adapter constructor with the [`mongodb`](drivers::mongodb) driver
    /// and a default config.
    pub async fn new_with_mongodb(
        db: mongodb::Database,
    ) -> Result<Self, drivers::mongodb::mongodb_client::error::Error> {
        Self::new_with_mongodb_config(db, MongoDbAdapterConfig::default()).await
    }
    /// Create a new adapter constructor with the [`mongodb`](drivers::mongodb) driver
    /// and a custom config.
    pub async fn new_with_mongodb_config(
        db: mongodb::Database,
        config: MongoDbAdapterConfig,
    ) -> Result<Self, drivers::mongodb::mongodb_client::error::Error> {
        use drivers::mongodb::MongoDbDriver;
        let driver =
            MongoDbDriver::new(db, &config.collection, &config.expiration_strategy).await?;
        Ok(Self { driver, config })
    }
}
impl<D: Driver> MongoDbAdapterCtr<D> {
    /// Create a new adapter constructor with a custom mongodb driver and a config.
    ///
    /// You can implement your own driver by implementing the [`Driver`] trait with any mongodb client.
    /// Check the [`drivers`] module for more information.
    pub fn new_with_driver(driver: D, config: MongoDbAdapterConfig) -> Self {
        Self { driver, config }
    }
}

/// Represent any error that might happen when using this adapter.
#[derive(thiserror::Error)]
pub enum Error<D: Driver> {
    /// Mongo driver error
    #[error("driver error: {0}")]
    Driver(D::Error),
    /// Packet encoding error
    #[error("packet encoding error: {0}")]
    Encode(#[from] rmp_serde::encode::Error),
    /// Packet decoding error
    #[error("packet decoding error: {0}")]
    Decode(#[from] rmp_serde::decode::Error),
}

impl<R: Driver> Error<R> {
    fn from_driver(err: R::Error) -> Self {
        Self::Driver(err)
    }
}
impl<R: Driver> fmt::Debug for Error<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Driver(err) => write!(f, "Driver error: {err:?}"),
            Self::Decode(err) => write!(f, "Decode error: {err:?}"),
            Self::Encode(err) => write!(f, "Encode error: {err:?}"),
        }
    }
}

impl<R: Driver> From<Error<R>> for AdapterError {
    fn from(err: Error<R>) -> Self {
        AdapterError::from(Box::new(err) as Box<dyn std::error::Error + Send>)
    }
}

/// The mongodb adapter with the [mongodb](drivers::mongodb::mongodb_client) driver.
#[cfg(feature = "mongodb")]
pub type MongoDbAdapter<E> = CustomMongoDbAdapter<E, drivers::mongodb::MongoDbDriver>;

/// The mongodb adapter implementation.
/// It is generic over the [`Driver`] used to communicate with the mongodb server.
/// And over the [`SocketEmitter`] used to communicate with the local server. This allows to
/// avoid cyclic dependencies between the adapter, `socketioxide-core` and `socketioxide` crates.
pub struct CustomMongoDbAdapter<E, D> {
    /// The driver used by the adapter. This is used to communicate with the mongodb server.
    /// All the mongodb adapter instances share the same driver.
    driver: D,
    /// The configuration of the adapter.
    config: MongoDbAdapterConfig,
    /// A unique identifier for the adapter to identify itself in the mongodb server.
    uid: Uid,
    /// The local adapter, used to manage local rooms and socket stores.
    local: CoreLocalAdapter<E>,
    /// Tracks the liveness of remote nodes based on the heartbeats they send.
    heartbeat: HeartbeatTracker,
    /// A map of response handlers used to await for responses from the remote servers.
    responses: Arc<Mutex<ResponseHandlers<Item>>>,

    ev_stream_task: OnceLock<AbortHandle>,
    hb_task: OnceLock<AbortHandle>,
}

impl<E, D> DefinedAdapter for CustomMongoDbAdapter<E, D> {}
impl<E: SocketEmitter, D: Driver> CoreAdapter<E> for CustomMongoDbAdapter<E, D> {
    type Error = Error<D>;
    type State = MongoDbAdapterCtr<D>;
    type AckStream = Either<E::AckStream, AckStream<E, DropStream<ChanStream<Item>, Item>, Item>>;
    type InitRes = InitRes<D>;

    fn new(state: &Self::State, local: CoreLocalAdapter<E>) -> Self {
        let uid = local.server_id();
        Self {
            local,
            uid,
            driver: state.driver.clone(),
            config: state.config.clone(),
            heartbeat: HeartbeatTracker::new(state.config.hb_timeout),
            responses: Arc::new(Mutex::new(HashMap::new())),
            ev_stream_task: OnceLock::new(),
            hb_task: OnceLock::new(),
        }
    }

    fn init(self: Arc<Self>, on_success: impl FnOnce() + Send + 'static) -> Self::InitRes {
        let fut = async move {
            let stream = self.driver.watch(self.uid, self.local.path()).await?;
            let ev_stream_task = tokio::spawn(self.clone().run_ev_stream(stream)).abort_handle();
            assert!(
                self.ev_stream_task.set(ev_stream_task).is_ok(),
                "Adapter::init should be called only once"
            );
            let hb_task =
                tokio::spawn(heartbeat_loop(self.clone(), self.config.hb_interval)).abort_handle();
            assert!(
                self.hb_task.set(hb_task).is_ok(),
                "Adapter::init should be called only once"
            );

            // Send initial heartbeat when starting.
            self.emit_init_heartbeat().await.map_err(|e| match e {
                Error::Driver(e) => e,
                Error::Encode(_) | Error::Decode(_) => unreachable!(),
            })?;

            on_success();
            Ok(())
        };
        InitRes::<D>::new(Box::pin(fut))
    }

    async fn close(&self) -> Result<(), Self::Error> {
        if let Some(hb_task) = self.hb_task.get() {
            hb_task.abort();
        }
        if let Some(ev_stream_task) = self.ev_stream_task.get() {
            ev_stream_task.abort();
        }
        Ok(())
    }

    /// Get the number of servers by iterating over the node liveness heartbeats.
    async fn server_count(&self) -> Result<u16, Self::Error> {
        <Self as RemoteOperations<E>>::server_count(self).await
    }

    /// Broadcast a packet to all the servers to send them through their sockets.
    async fn broadcast(
        &self,
        packet: Packet,
        opts: BroadcastOptions,
    ) -> Result<(), BroadcastError> {
        <Self as RemoteOperations<E>>::broadcast(self, packet, opts).await
    }

    /// Broadcast a packet to all the servers to send them through their sockets.
    ///
    /// Returns a Stream that is a combination of the local ack stream and a remote ack stream.
    /// Here is a specific protocol in order to know how many message the server expect to close
    /// the stream at the right time:
    /// * Get the number `n` of remote servers.
    /// * Send the broadcast request.
    /// * Expect `n` `BroadcastAckCount` response in the stream to know the number `m` of expected ack responses.
    /// * Expect `sum(m)` broadcast counts sent by the servers.
    ///
    /// Example with 3 remote servers (n = 3):
    /// ```text
    /// +---+                   +---+                   +---+
    /// | A |                   | B |                   | C |
    /// +---+                   +---+                   +---+
    ///   |                       |                       |
    ///   |---BroadcastWithAck--->|                       |
    ///   |---BroadcastWithAck--------------------------->|
    ///   |                       |                       |
    ///   |<-BroadcastAckCount(2)-|     (n = 2; m = 2)    |
    ///   |<-BroadcastAckCount(2)-------(n = 2; m = 4)----|
    ///   |                       |                       |
    ///   |<----------------Ack---------------------------|
    ///   |<----------------Ack---|                       |
    ///   |                       |                       |
    ///   |<----------------Ack---------------------------|
    ///   |<----------------Ack---|                       |
    async fn broadcast_with_ack(
        &self,
        packet: Packet,
        opts: BroadcastOptions,
        timeout: Option<Duration>,
    ) -> Result<Self::AckStream, Self::Error> {
        if opts.is_local(self.uid) {
            tracing::debug!(?opts, "broadcast with ack is local");
            let (local, _) = self.local.broadcast_with_ack(packet, opts, timeout);
            return Ok(Either::Left(local));
        }
        let req = RequestOut::new(self.uid, RequestTypeOut::BroadcastWithAck(&packet), &opts)
            .with_ack_timeout(timeout);
        let req_id = req.id;

        let remote_serv_cnt = <Self as RemoteOperations<E>>::server_count(self)
            .await?
            .saturating_sub(1);
        tracing::trace!(?remote_serv_cnt, "expecting acks from remote servers");

        let (tx, rx) = mpsc::channel(self.config.ack_response_buffer + remote_serv_cnt as usize);
        self.responses.lock().unwrap().insert(req_id, tx);
        // Built before sending the request, to remove the handler if the send fails or is cancelled.
        let remote = DropStream::new(ChanStream::new(rx), self.responses.clone(), req_id);

        HeartbeatSender::send_req(self, req, None).await?;
        let (local, _) = self.local.broadcast_with_ack(packet, opts, timeout);

        // we wait for the configured ack timeout + the adapter request timeout
        let timeout = self
            .config
            .request_timeout
            .saturating_add(timeout.unwrap_or(self.local.ack_timeout()));

        Ok(Either::Right(AckStream::new(
            local,
            remote,
            decode_mongodb_ack,
            timeout,
            remote_serv_cnt,
            req_id,
            self.responses.clone(),
        )))
    }

    async fn disconnect_socket(&self, opts: BroadcastOptions) -> Result<(), BroadcastError> {
        <Self as RemoteOperations<E>>::disconnect_socket(self, opts).await
    }

    async fn rooms(&self, opts: BroadcastOptions) -> Result<Vec<Room>, Self::Error> {
        <Self as RemoteOperations<E>>::rooms(self, opts).await
    }

    async fn add_sockets(
        &self,
        opts: BroadcastOptions,
        rooms: impl RoomParam,
    ) -> Result<(), Self::Error> {
        <Self as RemoteOperations<E>>::add_sockets(self, opts, rooms).await
    }

    async fn del_sockets(
        &self,
        opts: BroadcastOptions,
        rooms: impl RoomParam,
    ) -> Result<(), Self::Error> {
        <Self as RemoteOperations<E>>::del_sockets(self, opts, rooms).await
    }

    async fn fetch_sockets(
        &self,
        opts: BroadcastOptions,
    ) -> Result<Vec<RemoteSocketData>, Self::Error> {
        <Self as RemoteOperations<E>>::fetch_sockets(self, opts).await
    }

    fn get_local(&self) -> &CoreLocalAdapter<E> {
        &self.local
    }
}

impl<E: SocketEmitter, D: Driver> CustomMongoDbAdapter<E, D> {
    /// Drive the event streams for the whole life of the adapter.
    ///
    /// A stream is lost when it yields an error or when it ends (see [`Driver::watch`]): the
    /// adapter watches the events again, otherwise the node would never receive a request
    /// or a response again.
    ///
    /// Every event emitted in the meantime is lost, heartbeats included: the remote nodes
    /// might have been pruned from the [`HeartbeatTracker`]. Once the events are watched again,
    /// a new initial heartbeat is emitted so that every live node says hello again, like at
    /// boot. Without it, the requests of this node would expect no response until the next
    /// regular heartbeat of each remote node.
    async fn run_ev_stream(self: Arc<Self>, mut stream: D::EvStream) {
        let mut delay = REWATCH_MIN_DELAY;
        loop {
            let started_at = Instant::now();
            self.handle_ev_stream(stream).await;
            tracing::warn!("event stream lost, watching again");

            // Streams lost right after their creation must not make this loop spin.
            if started_at.elapsed() > REWATCH_MAX_DELAY {
                delay = REWATCH_MIN_DELAY;
            }
            stream = loop {
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(REWATCH_MAX_DELAY);
                match self.driver.watch(self.uid, self.local.path()).await {
                    Ok(stream) => break stream,
                    Err(err) => tracing::warn!(%err, "could not watch again the events"),
                }
            };
            tracing::info!("watching again the events");

            // Not awaited: the new stream has to be polled to receive the replies.
            let this = self.clone();
            tokio::spawn(async move {
                if let Err(err) = this.emit_init_heartbeat().await {
                    tracing::warn!(%err, "could not emit initial heartbeat after watching again");
                }
            });
        }
    }

    /// Drive an event stream until it is lost: it yielded an error or it ended.
    async fn handle_ev_stream(
        self: &Arc<Self>,
        mut stream: impl Stream<Item = Result<Item, D::Error>> + Unpin,
    ) {
        while let Some(item) = stream.next().await {
            match item {
                Ok(Item {
                    header: ItemHeader::Req { target, .. },
                    data,
                    ..
                }) if target.is_none_or(|id| id == self.uid) => {
                    tracing::debug!(?target, "request header");
                    if let Err(e) = self.recv_item(data) {
                        tracing::warn!(%e, "error receiving request from driver");
                    }
                }
                Ok(Item {
                    header: ItemHeader::Req { target, .. },
                    ..
                }) => {
                    tracing::debug!(?target, "receiving request which is not for us, skipping");
                }
                Ok(
                    item @ Item {
                        header: ItemHeader::Res { request, .. },
                        ..
                    },
                ) => {
                    tracing::trace!(?request, "received response");
                    let handlers = self.responses.lock().unwrap();
                    if let Some(tx) = handlers.get(&request) {
                        if let Err(e) = tx.try_send(item) {
                            tracing::warn!(%e, "error sending response to handler");
                        }
                    } else {
                        tracing::warn!(?request, ?handlers, "could not find req handler");
                    }
                }
                Err(e) => {
                    tracing::warn!(%e, "error receiving event from driver");
                    return;
                }
            }
        }
    }

    /// Decode a request received from the driver and handle it.
    fn recv_item(self: &Arc<Self>, req: Vec<u8>) -> Result<(), Error<D>> {
        let req = rmp_serde::from_slice::<RequestIn>(&req)?;
        <Self as RemoteRequestHandler<E>>::recv_req(self, req);
        Ok(())
    }

    fn new_packet(&self, head: ItemHeader, data: &impl Serialize) -> Result<Item, Error<D>> {
        let ns = &self.local.path();
        let uid = self.uid;
        match self.config.expiration_strategy {
            #[cfg(feature = "ttl-index")]
            MessageExpirationStrategy::TtlIndex(_) => Ok(Item::new_ttl(head, data, uid, ns)?),
            MessageExpirationStrategy::CappedCollection(_) => Ok(Item::new(head, data, uid, ns)?),
        }
    }
}

impl<E: SocketEmitter, D: Driver> RemoteOperations<E> for CustomMongoDbAdapter<E, D> {
    type Error = Error<D>;

    fn local(&self) -> &CoreLocalAdapter<E> {
        &self.local
    }

    fn uid(&self) -> Uid {
        self.uid
    }

    async fn server_count(&self) -> Result<u16, Self::Error> {
        Ok(self.heartbeat.server_count())
    }

    async fn send_req(&self, req: RequestOut<'_>, target: Option<Uid>) -> Result<(), Error<D>> {
        HeartbeatSender::send_req(self, req, target).await
    }

    /// Await for all the responses from the remote servers.
    /// If the target node is specified, only await for the response from that node.
    async fn get_res<T: DeserializeOwned + fmt::Debug + Send + 'static>(
        &self,
        req_id: Sid,
        response_type: ResponseTypeId,
        target: Option<Uid>,
    ) -> Result<impl Stream<Item = Response<T>> + Send, Error<D>> {
        // Check for specific target node
        let remote_serv_cnt = if target.is_none() {
            <Self as RemoteOperations<E>>::server_count(self)
                .await?
                .saturating_sub(1) as usize
        } else {
            1
        };
        let rx = insert_response_handler(&self.responses, req_id, remote_serv_cnt);
        let stream = ChanStream::new(rx).filter_map(|Item { header, data, .. }| {
            let data = match rmp_serde::from_slice::<Response<T>>(&data) {
                Ok(data) => Some(data),
                Err(e) => {
                    tracing::warn!(?header, %e, "error decoding response");
                    None
                }
            };
            future::ready(data)
        });
        Ok(wait_responses(
            stream,
            self.responses.clone(),
            req_id,
            response_type,
            remote_serv_cnt,
            self.config.request_timeout,
        ))
    }
}

impl<E: SocketEmitter, D: Driver> HeartbeatSender for CustomMongoDbAdapter<E, D> {
    type Error = Error<D>;

    fn uid(&self) -> Uid {
        self.uid
    }

    /// Send a request to a specific target node or broadcast it to all nodes if no target is specified.
    async fn send_req(&self, req: RequestOut<'_>, target: Option<Uid>) -> Result<(), Error<D>> {
        tracing::trace!(?req, "sending request");
        let head = ItemHeader::Req { target };
        let req = self.new_packet(head, &req)?;
        self.driver.emit(&req).await.map_err(Error::from_driver)?;
        Ok(())
    }
}

impl<E: SocketEmitter, D: Driver> RemoteRequestHandler<E> for CustomMongoDbAdapter<E, D> {
    type Error = Error<D>;

    fn local(&self) -> &CoreLocalAdapter<E> {
        &self.local
    }

    /// Send a response to the node that sent the request.
    fn send_res<T: Serialize + fmt::Debug + Send + 'static>(
        &self,
        req_id: Sid,
        req_origin: Uid,
        res: Response<T>,
    ) -> impl Future<Output = Result<(), Error<D>>> + Send + 'static {
        tracing::trace!(%req_id, %req_origin, ?res, "sending response");
        let driver = self.driver.clone();
        let head = ItemHeader::Res {
            request: req_id,
            target: req_origin,
        };
        let res = self.new_packet(head, &res);

        async move {
            driver.emit(&res?).await.map_err(Error::from_driver)?;
            Ok(())
        }
    }

    fn recv_heartbeat(self: &Arc<Self>, req_type: RequestTypeIn, origin: Uid) {
        HeartbeatSender::recv_heartbeat(self, &self.heartbeat, req_type, origin);
    }
}

/// The result of the init future.
pub type InitRes<D> = CoreInitRes<<D as Driver>::Error>;

fn decode_mongodb_ack<E: DeserializeOwned + fmt::Debug>(
    item: Item,
) -> Result<Response<E>, Box<dyn std::error::Error + Send>> {
    rmp_serde::from_slice::<Response<E>>(&item.data)
        .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send>)
}

#[cfg(test)]
mod tests {
    use std::{
        pin::Pin,
        task::{Context, Poll},
        time::Duration,
    };

    use futures_core::{FusedStream, Stream};
    use serde::{Deserialize, Serialize};
    use socketioxide_core::{
        Sid, Str, Uid, Value,
        adapter::errors::SocketError,
        adapter::{
            BroadcastFlags, BroadcastIter, BroadcastOptions, CoreAdapter, CoreLocalAdapter,
            RemoteSocketData, SocketEmitter,
        },
        packet::Packet,
        parser::Parse,
    };
    use socketioxide_parser_common::CommonParser;

    use super::*;

    struct StubEmitter(Str);
    struct StubAckStream;
    impl Stream for StubAckStream {
        type Item = (Sid, Result<Value, StubAckError>);
        fn poll_next(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Poll::Ready(None)
        }
    }
    impl FusedStream for StubAckStream {
        fn is_terminated(&self) -> bool {
            true
        }
    }
    #[derive(Debug, Serialize, Deserialize)]
    struct StubAckError;
    impl fmt::Display for StubAckError {
        fn fmt(&self, _: &mut fmt::Formatter<'_>) -> fmt::Result {
            Ok(())
        }
    }
    impl std::error::Error for StubAckError {}

    impl SocketEmitter for StubEmitter {
        type AckError = StubAckError;
        type AckStream = StubAckStream;
        fn get_all_sids(&self, _: impl Fn(&Sid) -> bool) -> Vec<Sid> {
            vec![]
        }
        fn get_remote_sockets(&self, _: BroadcastIter<'_>) -> Vec<RemoteSocketData> {
            vec![]
        }
        fn send_many(&self, _: BroadcastIter<'_>, _: Value) -> Result<(), Vec<SocketError>> {
            Ok(())
        }
        fn send_many_volatile(&self, _: BroadcastIter<'_>, _: Value) {}
        fn send_many_with_ack(
            &self,
            _: BroadcastIter<'_>,
            _: Packet,
            _: Option<Duration>,
        ) -> (Self::AckStream, u32) {
            (StubAckStream, 0)
        }
        fn disconnect_many(&self, _: Vec<Sid>) -> Result<(), Vec<SocketError>> {
            Ok(())
        }
        fn path(&self) -> &Str {
            &self.0
        }
        fn parser(&self) -> impl Parse {
            CommonParser
        }
        fn server_id(&self) -> Uid {
            Uid::ZERO
        }
        fn ack_timeout(&self) -> Duration {
            Duration::from_secs(5)
        }
    }

    /// What the driver does when the adapter sends a request.
    #[derive(Debug, Clone, Copy)]
    enum Mode {
        Success,
        Fail,
        Hang,
    }

    impl Mode {
        async fn run(self) -> Result<(), std::io::Error> {
            match self {
                Mode::Success => Ok(()),
                Mode::Fail => Err(std::io::Error::other("backend is down")),
                Mode::Hang => std::future::pending().await,
            }
        }
    }

    #[derive(Clone)]
    struct StubDriver(Mode);
    impl Driver for StubDriver {
        type Error = std::io::Error;
        type EvStream = futures_util::stream::Empty<Result<Item, Self::Error>>;

        async fn watch(&self, _: Uid, _: &str) -> Result<Self::EvStream, Self::Error> {
            Ok(futures_util::stream::empty())
        }
        async fn emit(&self, _: &Item) -> Result<(), Self::Error> {
            self.0.run().await
        }
    }

    fn adapter(mode: Mode) -> CustomMongoDbAdapter<StubEmitter, StubDriver> {
        let state =
            MongoDbAdapterCtr::new_with_driver(StubDriver(mode), MongoDbAdapterConfig::default());
        CoreAdapter::new(&state, CoreLocalAdapter::new(StubEmitter(Str::from("/"))))
    }

    // `broadcast_with_ack` registers a response handler before publishing its request.
    // The handler must be removed when the request can't be sent, otherwise each failed
    // publish (e.g. during a backend outage) leaks one entry for the lifetime of the namespace.
    fn packet() -> Packet {
        Packet::event(Str::from("/"), Value::Str(Str::from("[\"event\"]"), None))
    }

    fn opts() -> BroadcastOptions {
        let mut opts = BroadcastOptions::default();
        opts.add_flag(BroadcastFlags::Broadcast);
        opts
    }

    #[tokio::test]
    async fn failed_request_removes_the_response_handler() {
        let adapter = adapter(Mode::Fail);
        let res = adapter.broadcast_with_ack(packet(), opts(), None).await;
        assert!(matches!(res, Err(Error::Driver(_))));
        assert!(adapter.responses.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn cancelled_request_removes_the_response_handler() {
        let adapter = adapter(Mode::Hang);
        let fut = adapter.broadcast_with_ack(packet(), opts(), None);
        let res = tokio::time::timeout(Duration::from_millis(10), fut).await;
        assert!(res.is_err());
        assert!(adapter.responses.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn response_handler_lives_as_long_as_the_stream() {
        let adapter = adapter(Mode::Success);
        let stream = adapter
            .broadcast_with_ack(packet(), opts(), None)
            .await
            .map_err(|_| "broadcast should succeed")
            .unwrap();
        assert_eq!(adapter.responses.lock().unwrap().len(), 1);
        drop(stream);
        assert!(adapter.responses.lock().unwrap().is_empty());
    }
}
