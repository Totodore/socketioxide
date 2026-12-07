//! A [`Socket`] represents a client connected to a namespace.
//! The socket struct itself should not be used directly, but through a [`SocketRef`](crate::extract::SocketRef).
use std::{
    borrow::Cow,
    collections::HashMap,
    fmt::{self, Debug},
    future::Future,
    sync::{
        Arc, Mutex, RwLock, RwLockReadGuard,
        atomic::{AtomicI64, AtomicUsize, Ordering},
    },
    time::Duration,
};

use engineioxide::socket::{DisconnectReason as EIoDisconnectReason, Permit};
use serde::Serialize;
use tokio::sync::{
    mpsc::error::TrySendError,
    oneshot::{self, Receiver},
};

#[cfg(feature = "extensions")]
use crate::extensions::Extensions;

use crate::{
    AckError, ProtocolVersion, SendError, SocketError, SocketIo,
    ack::{AckInnerStream, AckResult, AckStream},
    adapter::{Adapter, LocalAdapter},
    client::ConnData,
    errors::Error,
    handler::{
        BoxedDisconnectHandler, BoxedMessageHandler, DisconnectHandler, MakeErasedHandler,
        MessageHandler,
    },
    ns::Namespace,
    operators::{BroadcastOperators, ConfOperators},
    parser::Parser,
};
use socketioxide_core::{
    Value,
    adapter::{
        BroadcastOptions, RemoteSocketData, Room, RoomParam,
        errors::{AdapterError, BroadcastError},
    },
    packet::{ConnectPacket, Packet, PacketData},
    parser::Parse,
};

pub use socketioxide_core::Sid;

/// All the possible reasons for a [`Socket`] to be disconnected from a namespace.
///
/// It can be used as an extractor in the [`on_disconnect`](crate::handler::disconnect) handler.
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub enum DisconnectReason {
    /// The client gracefully closed the connection
    TransportClose,

    /// The client sent multiple polling requests at the same time (it is forbidden according to the engine.io protocol)
    MultipleHttpPollingError,

    /// The client sent a bad request / the packet could not be parsed correctly
    PacketParsingError,

    /// The connection was closed (example: the user has lost connection, or the network was changed from WiFi to 4G)
    TransportError,

    /// The client did not send a PONG packet in the `ping timeout` delay
    HeartbeatTimeout,

    /// The client has manually disconnected the socket using [`socket.disconnect()`](https://socket.io/fr/docs/v4/client-api/#socketdisconnect)
    ClientNSDisconnect,

    /// The socket was forcefully disconnected from the namespace with [`Socket::disconnect`] or with [`SocketIo::delete_ns`](crate::io::SocketIo::delete_ns)
    ServerNSDisconnect,

    /// The server is being closed
    ClosingServer,

    /// The server forcefully closed the connection
    ForcedServerClose,
}

impl std::fmt::Display for DisconnectReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use DisconnectReason::*;
        let str: &'static str = match self {
            TransportClose => "client gracefully closed the connection",
            MultipleHttpPollingError => "client sent multiple polling requests at the same time",
            PacketParsingError => "client sent a bad request / the packet could not be parsed",
            TransportError => "The connection was abruptly closed",
            HeartbeatTimeout => "client did not send a PONG packet in time",
            ClientNSDisconnect => "client has manually disconnected the socket from the namespace",
            ServerNSDisconnect => "socket was forcefully disconnected from the namespace",
            ClosingServer => "server is being closed",
            ForcedServerClose => "connection was forcefully closed by the server",
        };
        f.write_str(str)
    }
}

impl From<EIoDisconnectReason> for DisconnectReason {
    fn from(reason: EIoDisconnectReason) -> Self {
        use DisconnectReason::*;
        match reason {
            EIoDisconnectReason::TransportClose => TransportClose,
            EIoDisconnectReason::TransportError => TransportError,
            EIoDisconnectReason::HeartbeatTimeout => HeartbeatTimeout,
            EIoDisconnectReason::MultipleHttpPollingError => MultipleHttpPollingError,
            EIoDisconnectReason::PacketParsingError => PacketParsingError,
            EIoDisconnectReason::ClosingServer => ClosingServer,
            EIoDisconnectReason::ForcedClose => ForcedServerClose,
        }
    }
}

pub(crate) trait PermitExt<'a> {
    fn send(self, packet: Packet, parser: Parser);
    fn send_raw(self, value: Value);
}
impl<'a> PermitExt<'a> for Permit<'a> {
    fn send(self, packet: Packet, parser: Parser) {
        match parser.encode(packet) {
            Value::Str(msg, None) => self.emit(msg),
            Value::Str(msg, Some(bin_payloads)) => self.emit_many(msg, bin_payloads),
            Value::Bytes(bin) => self.emit_binary(bin),
        }
    }

    fn send_raw(self, value: Value) {
        match value {
            Value::Str(msg, None) => self.emit(msg),
            Value::Str(msg, Some(bin_payloads)) => self.emit_many(msg, bin_payloads),
            Value::Bytes(bin) => self.emit_binary(bin),
        }
    }
}

/// A RemoteSocket is a [`Socket`] that is remotely connected on another server.
/// It implements a subset of the [`Socket`] API.
pub struct RemoteSocket<A> {
    adapter: Arc<A>,
    parser: Parser,
    data: RemoteSocketData,
}

impl<A> RemoteSocket<A> {
    pub(crate) fn new(data: RemoteSocketData, adapter: &Arc<A>, parser: Parser) -> Self {
        Self {
            data,
            adapter: adapter.clone(),
            parser,
        }
    }
    /// Consume the [`RemoteSocket`] and return its underlying data
    #[inline]
    pub fn into_data(self) -> RemoteSocketData {
        self.data
    }
    /// Get a ref to the underlying data of the socket
    #[inline]
    pub fn data(&self) -> &RemoteSocketData {
        &self.data
    }
}
impl<A: Adapter> RemoteSocket<A> {
    /// # Emit a message to a client that is remotely connected on another server.
    ///
    /// See [`Socket::emit`] for more info.
    pub async fn emit<T: ?Sized + Serialize>(
        &self,
        event: impl AsRef<str>,
        data: &T,
    ) -> Result<(), RemoteActionError> {
        let opts = self.get_opts();
        let data = self.parser.encode_value(data, Some(event.as_ref()))?;
        let packet = Packet::event(self.data.ns.clone(), data);
        self.adapter.broadcast(packet, opts).await?;
        Ok(())
    }

    /// # Emit a message to a client that is remotely connected on another server and wait for an acknowledgement.
    ///
    /// See [`Socket::emit_with_ack`] for more info.
    pub async fn emit_with_ack<T: ?Sized + Serialize, V: serde::de::DeserializeOwned>(
        &self,
        event: impl AsRef<str>,
        data: &T,
    ) -> Result<AckStream<V, A>, RemoteActionError> {
        let opts = self.get_opts();
        let data = self.parser.encode_value(data, Some(event.as_ref()))?;
        let packet = Packet::event(self.data.ns.clone(), data);
        let stream = self
            .adapter
            .broadcast_with_ack(packet, opts, None)
            .await
            .map_err(Into::<AdapterError>::into)?;
        Ok(AckStream::new(stream, self.parser))
    }

    /// # Get all room names this remote socket is connected to.
    ///
    /// See [`Socket::rooms`] for more info.
    #[inline]
    pub async fn rooms(&self) -> Result<Vec<Room>, A::Error> {
        self.adapter.rooms(self.get_opts()).await
    }

    /// # Add the remote socket to the specified room(s).
    ///
    /// See [`Socket::join`] for more info.
    #[inline]
    pub fn join(&self, rooms: impl RoomParam) -> impl Future<Output = Result<(), A::Error>> + '_ {
        self.adapter.add_sockets(self.get_opts(), rooms)
    }

    /// # Remove the remote socket from the specified room(s).
    ///
    /// See [`Socket::leave`] for more info.
    #[inline]
    pub fn leave(
        &self,
        rooms: impl RoomParam,
    ) -> impl Future<Output = Result<(), A::Error>> + Send + '_ {
        self.adapter.del_sockets(self.get_opts(), rooms)
    }

    /// # Disconnect the remote socket from the current namespace,
    ///
    /// See [`Socket::disconnect`] for more info.
    #[inline]
    pub async fn disconnect(self) -> Result<(), RemoteActionError> {
        self.adapter.disconnect_socket(self.get_opts()).await?;
        Ok(())
    }

    #[inline(always)]
    fn get_opts(&self) -> BroadcastOptions {
        BroadcastOptions::new_remote(&self.data)
    }
}
impl<A> fmt::Debug for RemoteSocket<A> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteSocket")
            .field("id", &self.data.id)
            .field("server_id", &self.data.server_id)
            .field("ns", &self.data.ns)
            .finish()
    }
}
impl<A> Clone for RemoteSocket<A> {
    fn clone(&self) -> Self {
        Self {
            adapter: self.adapter.clone(),
            parser: self.parser,
            data: self.data.clone(),
        }
    }
}

/// A error that can occur when emitting a message to a remote socket.
#[derive(Debug, thiserror::Error)]
pub enum RemoteActionError {
    /// The message data could not be encoded.
    #[error("cannot encode data: {0}")]
    Serialize(#[from] crate::parser::ParserError),
    /// The remote socket is, in fact, a local socket and we should not emit to it.
    #[error("cannot send the message to the local socket: {0}")]
    Socket(crate::SocketError),
    /// The message could not be sent to the remote server.
    #[error("cannot propagate the request to the server: {0}")]
    Adapter(#[from] AdapterError),
}
impl From<BroadcastError> for RemoteActionError {
    fn from(value: BroadcastError) -> Self {
        // This conversion assumes that we broadcast to a single (remote or not) socket.
        match value {
            BroadcastError::Socket(s) if !s.is_empty() => RemoteActionError::Socket(s[0].clone()),
            BroadcastError::Socket(_) => {
                panic!("BroadcastError with an empty socket vec is not permitted")
            }
            BroadcastError::Adapter(e) => e.into(),
            BroadcastError::Serialize(e) => e.into(),
        }
    }
}

/// The minimal number of pending acks before looking for the abandoned ones.
const ACK_SWEEP_MIN: usize = 64;

/// The lifecycle of a [`Socket`] in its namespace. It only moves forward:
/// a client joining the namespace again gets a new [`Socket`].
enum Lifecycle {
    /// The connect middlewares are running or the connect packet is not sent yet.
    Created,
    /// The connect packet is sent.
    Connected,
    /// The socket is closed, possibly without ever being connected.
    ///
    /// The reason is kept as long as a disconnect handler is still to be called with it:
    /// there is none if a handler was already called or if the socket was never connected.
    Disconnected(Option<DisconnectReason>),
}

/// The [`Lifecycle`] of a socket and its disconnect handler, kept under the same lock:
/// whatever the order of [`Socket::disconnect_with`] and [`Socket::on_disconnect`],
/// the disconnect handler of a connected socket is called once.
struct SocketState<A: Adapter> {
    lifecycle: Lifecycle,
    disconnect_handler: Option<BoxedDisconnectHandler<A>>,
}

/// A Socket represents a client connected to a namespace.
/// It is used to send and receive messages from the client, join and leave rooms, etc.
/// The socket struct itself should not be used directly, but through a [`SocketRef`](crate::extract::SocketRef).
///
/// # Lifecycle
///
/// A socket goes through three states, always in this order:
///
/// * **Created**: the socket is not connected to its namespace yet. This is the state of the
///   socket given to your [connect middlewares](crate::handler::connect#middlewares).
///   You can make it join rooms and register its message and disconnect handlers,
///   but you cannot send it anything: [`emit`](Self::emit) fails with [`SocketError::Closed`].
///   If a middleware rejects the connection, the socket never gets connected
///   and its disconnect handler is never called.
/// * **Connected**: all the middlewares accepted the connection and the client was notified of it.
///   This is the state of the socket given to your [connect handler](crate::handler::connect)
///   and [message handlers](crate::handler::message). You can send and receive events.
/// * **Disconnected**: the socket left its namespace, see [`DisconnectReason`] for the possible
///   reasons. This is the state of the socket given to your
///   [disconnect handler](crate::handler::disconnect). You cannot send it anything
///   or change its rooms anymore, but its [`rooms`](Self::rooms) are still available
///   until the end of the disconnect handler.
///
/// Handlers run in their own task and the client can leave at any time: the socket given to a
/// connect or message handler may already be disconnected. In this case [`emit`](Self::emit)
/// fails with [`SocketError::Closed`], and a handler registered with
/// [`on_disconnect`](Self::on_disconnect) is called immediately.
///
/// A socket is never connected again: a client joining the same namespace again gets a new socket.
///
/// This lifecycle is about the namespace. The state of the underlying connection, which can be
/// shared with other namespaces, is given by [`is_closed`](Self::is_closed).
pub struct Socket<A: Adapter = LocalAdapter> {
    pub(crate) ns: Arc<Namespace<A>>,
    message_handlers: RwLock<HashMap<Cow<'static, str>, BoxedMessageHandler<A>>>,
    fallback_message_handler: RwLock<Option<BoxedMessageHandler<A>>>,
    state: RwLock<SocketState<A>>,
    ack_message: Mutex<HashMap<i64, oneshot::Sender<AckResult<Value>>>>,
    /// The number of entries in `ack_message` at which its abandoned entries are removed.
    ack_sweep_at: AtomicUsize,
    ack_counter: AtomicI64,
    pub(crate) parser: Parser,
    /// The socket id
    pub id: Sid,

    /// A type map of protocol extensions.
    /// It can be used to share data through the lifetime of the socket.
    ///
    /// **Note**: This is not the same data as the `extensions` field on the [`http::Request::extensions()`](http::Request) struct.
    /// If you want to extract extensions from the http request, you should use the [`HttpExtension`](crate::extract::HttpExtension) extractor.
    #[cfg(feature = "extensions")]
    pub extensions: Extensions,
    conn: Arc<engineioxide::Socket<ConnData<A>>>,
}

impl<A: Adapter> Socket<A> {
    pub(crate) fn new(
        ns: Arc<Namespace<A>>,
        conn: Arc<engineioxide::Socket<ConnData<A>>>,
        parser: Parser,
    ) -> Self {
        // The session id is the credential of the connection: with the protocol v5 it is not
        // shared with the application, which can share the socket id with other clients.
        let sid = match conn.protocol.into() {
            ProtocolVersion::V4 => conn.id,
            ProtocolVersion::V5 => Sid::new(),
        };
        Self {
            ns,
            message_handlers: RwLock::new(HashMap::new()),
            fallback_message_handler: RwLock::new(None),
            state: RwLock::new(SocketState {
                lifecycle: Lifecycle::Created,
                disconnect_handler: None,
            }),
            ack_message: Mutex::new(HashMap::new()),
            ack_sweep_at: AtomicUsize::new(ACK_SWEEP_MIN),
            ack_counter: AtomicI64::new(0),
            parser,
            id: sid,
            #[cfg(feature = "extensions")]
            extensions: Extensions::new(),
            conn,
        }
    }

    /// # Registers a [`MessageHandler`] for the given event.
    ///
    /// * See the [`message`](crate::handler::message) module doc for more details on message handler.
    /// * See the [`extract`](crate::extract) module doc for more details on available extractors.
    ///
    /// _It is recommended for code clarity to define your handler as top level function rather than closures._
    ///
    /// # Simple example with an async closure and an async fn:
    /// ```
    /// # use socketioxide::{SocketIo, extract::*};
    /// # use serde::{Serialize, Deserialize};
    /// #[derive(Debug, Serialize, Deserialize)]
    /// struct MyData {
    ///     name: String,
    ///     age: u8,
    /// }
    /// async fn handler(socket: SocketRef, Data(data): Data::<MyData>) {
    ///     println!("Received a test message {:?}", data);
    ///     socket.emit("test-test", &MyData { name: "Test".to_string(), age: 8 }).ok(); // Emit a message to the client
    /// }
    ///
    /// let (_, io) = SocketIo::new_svc();
    /// io.ns("/", async |socket: SocketRef| {
    ///     // Register a handler for the "test" event and extract the data as a `MyData` struct
    ///     // With the Data extractor, the handler is called only if the data can be deserialized as a `MyData` struct
    ///     // If you want to manage errors yourself you can use the TryData extractor
    ///     socket.on("test", async |socket: SocketRef, Data::<MyData>(data)| {
    ///         println!("Received a test message {:?}", data);
    ///         socket.emit("test-test", &MyData { name: "Test".to_string(), age: 8 }).ok(); // Emit a message to the client
    ///     });
    ///     // Do the same thing but with an async function
    ///     socket.on("test_2", handler);
    /// });
    ///
    /// ```
    ///
    /// # Example with a closure and an fn with an acknowledgement + binary data:
    /// ```
    /// # use socketioxide::{SocketIo, extract::*};
    /// # use serde_json::Value;
    /// # use serde::{Serialize, Deserialize};
    /// #[derive(Debug, Serialize, Deserialize)]
    /// struct MyData {
    ///     name: String,
    ///     age: u8,
    /// }
    /// async fn handler(socket: SocketRef, Data(data): Data::<MyData>, ack: AckSender) {
    ///     println!("Received a test message {:?}", data);
    ///     tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    ///     ack.send(&data).ok(); // The data received is sent back to the client through the ack
    ///     socket.emit("test-test", &MyData { name: "Test".to_string(), age: 8 }).ok(); // Emit a message to the client
    /// }
    ///
    /// let (_, io) = SocketIo::new_svc();
    /// io.ns("/", async |socket: SocketRef| {
    ///     // Register an async handler for the "test" event and extract the data as a `MyData` struct
    ///     // Extract the binary payload as a `Vec<Bytes>` with the Bin extractor.
    ///     // It should be the last extractor because it consumes the request
    ///     socket.on("test", async |socket: SocketRef, Data::<MyData>(data), ack: AckSender| {
    ///         println!("Received a test message {:?}", data);
    ///         tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    ///         ack.send(&data).ok(); // The data received is sent back to the client through the ack
    ///         socket.emit("test-test", &MyData { name: "Test".to_string(), age: 8 }).ok(); // Emit a message to the client
    ///     });
    ///     // Do the same thing but with an async function
    ///     socket.on("test_2", handler);
    /// });
    /// ```
    pub fn on<H, T>(&self, event: impl Into<Cow<'static, str>>, handler: H)
    where
        H: MessageHandler<A, T>,
        T: Send + Sync + 'static,
    {
        self.message_handlers
            .write()
            .unwrap()
            .insert(event.into(), MakeErasedHandler::new_message_boxed(handler));
    }

    /// # Registers a fallback [`MessageHandler`] when no other handler is found. You can see this as a 404 handler.
    /// You can register only one fallback handler per socket. If you register multiple handlers, only the last one will be used.
    ///
    /// * See the [`message`](crate::handler::message) module doc for more details on message handler.
    /// * See the [`extract`](crate::extract) module doc for more details on available extractors.
    ///
    /// _It is recommended for code clarity to define your handler as top level function rather than closures._
    ///
    /// # Example:
    /// ```
    /// # use socketioxide::{SocketIo, extract::*};
    /// # use serde::{Serialize, Deserialize};
    /// # use serde_json::Value;
    /// async fn fallback_handler(socket: SocketRef, Event(event): Event, Data(data): Data::<Value>) {
    ///     println!("Received an {event} event with message {:?}", data);
    /// }
    ///
    /// let (_, io) = SocketIo::new_svc();
    /// io.ns("/", async |socket: SocketRef| {
    ///     // Register a fallback handler.
    ///     // In our example it will be always called as there is no other handler.
    ///     socket.on_fallback(fallback_handler);
    /// });
    ///
    /// ```
    pub fn on_fallback<H, T>(&self, handler: H)
    where
        H: MessageHandler<A, T>,
        T: Send + Sync + 'static,
    {
        self.fallback_message_handler
            .write()
            .unwrap()
            .replace(MakeErasedHandler::new_message_boxed(handler));
    }

    /// # Register a disconnect handler.
    /// You can register only one disconnect handler per socket. If you register multiple handlers, only the last one will be used.
    ///
    /// This implementation is slightly different to the socket.io spec.
    /// The difference being that [`rooms`](Self::rooms) are still available in this handler
    /// and only cleaned up AFTER the execution of this handler.
    /// Therefore you must not indefinitely stall/hang this handler, for example by entering an endless loop.
    ///
    /// _It is recommended for code clarity to define your handler as top level function rather than closures._
    ///
    /// * See the [`disconnect`](crate::handler::disconnect) module doc for more details on disconnect handler.
    /// * See the [`extract`](crate::extract) module doc for more details on available extractors.
    ///
    /// The callback will be called when the socket is disconnected from the server or the client or when the underlying connection crashes.
    /// A [`DisconnectReason`] is passed to the callback to indicate the reason for the disconnection.
    ///
    /// The socket can be disconnected before the handler is registered, for example if the client
    /// leaves right after its connection. In this case the handler is called immediately,
    /// unless a disconnect handler was already called for this socket.
    ///
    /// A socket that never connected to its namespace is never disconnected from it:
    /// a handler registered in a [connect middleware](crate::handler::connect#middlewares)
    /// is not called if the connection is rejected or if the client leaves before the end of it.
    ///
    /// # Example
    /// ```
    /// # use socketioxide::{SocketIo, socket::DisconnectReason, extract::*};
    /// # use serde_json::Value;
    /// # use std::sync::Arc;
    /// let (_, io) = SocketIo::new_svc();
    /// io.ns("/", async |socket: SocketRef| {
    ///     socket.on("test", async |socket: SocketRef| {
    ///         // Close the current socket
    ///         socket.disconnect().ok();
    ///     });
    ///     socket.on_disconnect(async |socket: SocketRef, reason: DisconnectReason| {
    ///         println!("Socket {} on ns {} disconnected, reason: {:?}", socket.id, socket.ns(), reason);
    ///     });
    /// });
    pub fn on_disconnect<C, T>(self: &Arc<Self>, callback: C)
    where
        C: DisconnectHandler<A, T> + Send + Sync + 'static,
        T: Send + Sync + 'static,
    {
        let handler = MakeErasedHandler::new_disconnect_boxed(callback);

        let reason = {
            let mut state = self.state.write().unwrap();
            match &mut state.lifecycle {
                Lifecycle::Created | Lifecycle::Connected => {
                    state.disconnect_handler = Some(handler);
                    return;
                }
                Lifecycle::Disconnected(reason) => reason.take(),
            }
        };

        if let Some(reason) = reason {
            // The socket was closed before the registration of its handler.
            // It is already removed from its namespace so there is nothing to clean up after the handler.
            tracing::trace!(sid = %self.id, ?reason, "spawning late disconnect handler");
            handler.call_with_defer(self.clone(), reason, |_| ());
        }
    }

    #[doc = include_str!("../docs/operators/emit.md")]
    pub fn emit<T: ?Sized + Serialize>(
        &self,
        event: impl AsRef<str>,
        data: &T,
    ) -> Result<(), SendError> {
        if !self.connected() {
            return Err(SendError::Socket(SocketError::Closed));
        }

        let permit = match self.reserve() {
            Ok(permit) => permit,
            Err(e) => {
                tracing::debug!(sid = %self.id, ?e, "sending error during emit message");
                return Err(SendError::Socket(e));
            }
        };

        let ns = self.ns.path.clone();
        let data = self.parser.encode_value(data, Some(event.as_ref()))?;

        permit.send(Packet::event(ns, data), self.parser);
        Ok(())
    }

    #[doc = include_str!("../docs/operators/emit_with_ack.md")]
    pub fn emit_with_ack<T: ?Sized + Serialize, V>(
        &self,
        event: impl AsRef<str>,
        data: &T,
    ) -> Result<AckStream<V>, SendError> {
        if !self.connected() {
            return Err(SendError::Socket(SocketError::Closed));
        }
        let permit = match self.reserve() {
            Ok(permit) => permit,
            Err(e) => {
                tracing::debug!(sid = %self.id, ?e, "sending error during emit message");
                return Err(SendError::Socket(e));
            }
        };
        let ns = self.ns.path.clone();
        let data = self.parser.encode_value(data, Some(event.as_ref()))?;
        let packet = Packet::event(ns, data);
        let rx = self.send_with_ack_permit(packet, permit);
        let stream = AckInnerStream::send(rx, self.get_io().config().ack_timeout, self.id);
        Ok(AckStream::<V>::new(stream, self.parser))
    }

    // Room actions

    /// # Add the current socket to the specified room(s).
    ///
    /// # Example
    /// ```rust
    /// # use socketioxide::{SocketIo, extract::*};
    /// async fn handler(socket: SocketRef) {
    ///     // Add all sockets that are in room1 and room3 to room4 and room5
    ///     socket.join(["room4", "room5"]);
    ///     // We should retrieve all the local sockets that are in room3 and room5
    ///     let sockets = socket.within("room4").within("room5").sockets();
    /// }
    ///
    /// let (_, io) = SocketIo::new_svc();
    /// io.ns("/", async |s: SocketRef| s.on("test", handler));
    /// ```
    ///
    /// It does nothing if the socket is disconnected from its namespace.
    pub fn join(&self, rooms: impl RoomParam) {
        if let Some(_state) = self.rooms_guard() {
            self.ns.adapter.get_local().add_all(self.id, rooms)
        }
    }

    /// # Remove the current socket from the specified room(s).
    ///
    /// # Example
    /// ```rust
    /// # use socketioxide::{SocketIo, extract::*};
    /// async fn handler(socket: SocketRef) {
    ///     // Remove all sockets that are in room1 and room3 from room4 and room5
    ///     socket.within("room1").within("room3").leave(["room4", "room5"]);
    /// }
    ///
    /// let (_, io) = SocketIo::new_svc();
    /// io.ns("/", async |s: SocketRef| s.on("test", handler));
    /// ```
    ///
    /// It does nothing if the socket is disconnected from its namespace.
    pub fn leave(&self, rooms: impl RoomParam) {
        if let Some(_state) = self.rooms_guard() {
            self.ns.adapter.get_local().del(self.id, rooms)
        }
    }

    /// # Remove the current socket from all its rooms.
    ///
    /// It does nothing if the socket is disconnected from its namespace.
    pub fn leave_all(&self) {
        if let Some(_state) = self.rooms_guard() {
            self.ns.adapter.get_local().del_all(self.id);
        }
    }

    /// Lock the state of the socket to change its rooms, unless the socket is disconnected.
    fn rooms_guard(&self) -> Option<RwLockReadGuard<'_, SocketState<A>>> {
        // Ideally we should protect the actually written data with the guard :/
        // But the initial adapter architecture does not allow this. It requires a complete refactor.
        let state = self.state.read().unwrap();

        match state.lifecycle {
            Lifecycle::Created | Lifecycle::Connected => Some(state),
            Lifecycle::Disconnected(_) => None,
        }
    }

    /// # Get all room names this socket is connected to.
    ///
    /// # Example
    /// ```rust
    /// # use socketioxide::{SocketIo, extract::SocketRef};
    /// async fn handler(socket: SocketRef) {
    ///     println!("Socket connected to the / namespace with id: {}", socket.id);
    ///     socket.join(["room1", "room2"]);
    ///     let rooms = socket.rooms();
    ///     println!("All rooms in the / namespace: {:?}", rooms);
    /// }
    ///
    /// let (_, io) = SocketIo::new_svc();
    /// io.ns("/", handler);
    /// ```
    pub fn rooms(&self) -> Vec<Room> {
        self.ns
            .adapter
            .get_local()
            .socket_rooms(self.id)
            .into_iter()
            .collect()
    }

    /// # Return true if the socket is connected to the namespace.
    ///
    /// A socket is considered connected when it has been successfully handshaked with the server
    /// and that all [connect middlewares](crate::handler::connect#middlewares) have been executed.
    ///
    /// To know if the underlying connection is still open, see [`is_closed`](Self::is_closed).
    pub fn connected(&self) -> bool {
        matches!(self.state.read().unwrap().lifecycle, Lifecycle::Connected)
    }

    /// # Return true if the underlying engine.io connection is closed.
    ///
    /// When the connection is closed, no more packets can be sent to the client.
    ///
    /// Unlike [`connected`](Self::connected), this is about the connection and not about the
    /// socket.io namespace. It is therefore meaningful inside a
    /// [connect middleware](crate::handler::connect#middlewares), where the socket is
    /// not yet connected to the namespace: it tells whether the client left while the middleware
    /// was running.
    ///
    /// A socket [disconnected](Self::disconnect) from its namespace is not closed as long as the
    /// client keeps the connection open, for example to stay connected to another namespace.
    ///
    /// See [`close_connection`](Self::close_connection) to close the connection and
    /// [`closed`](Self::closed) to wait for the connection to be closed.
    pub fn is_closed(&self) -> bool {
        self.conn.is_closed()
    }

    /// # Wait for the underlying engine.io connection to be closed.
    ///
    /// The future resolves when the client disconnects or when the server closes the connection,
    /// and immediately if the connection is already closed.
    /// Inside a [connect middleware](crate::handler::connect#middlewares),
    /// this lets slow work (an auth lookup, say) be abandoned as soon as the client leaves.
    ///
    /// The future returned won't be resolved if the socket is simply _disconnected_ from its namespace.
    /// Use [`on_disconnect`](Socket::on_disconnect) for this purpose.
    ///
    /// # Example
    /// ```
    /// # use socketioxide::{SocketIo, extract::*, handler::ConnectHandler};
    /// # use std::time::Duration;
    /// async fn auth_lookup(token: &str) -> Result<(), &'static str> {
    ///     // A slow call to an authentication service
    ///     tokio::time::sleep(Duration::from_secs(5)).await;
    ///     Ok(())
    /// }
    ///
    /// async fn auth_middleware(s: SocketRef, Data(token): Data<String>) -> Result<(), &'static str> {
    ///     tokio::select! {
    ///         res = auth_lookup(&token) => res,
    ///         // Stop the lookup as soon as the client is gone
    ///         _ = s.closed() => Err("client gone"),
    ///     }
    /// }
    ///
    /// let (_, io) = SocketIo::new_svc();
    /// io.ns("/", { async |s: SocketRef| {} }.with(auth_middleware));
    /// ```
    pub async fn closed(&self) {
        self.conn.closed().await
    }

    // Socket operators

    #[doc = include_str!("../docs/operators/to.md")]
    pub fn to(&self, rooms: impl RoomParam) -> BroadcastOperators<A> {
        BroadcastOperators::from_sock(self.ns.clone(), self.id, self.parser).to(rooms)
    }

    #[doc = include_str!("../docs/operators/within.md")]
    pub fn within(&self, rooms: impl RoomParam) -> BroadcastOperators<A> {
        BroadcastOperators::from_sock(self.ns.clone(), self.id, self.parser).within(rooms)
    }

    #[doc = include_str!("../docs/operators/except.md")]
    pub fn except(&self, rooms: impl RoomParam) -> BroadcastOperators<A> {
        BroadcastOperators::from_sock(self.ns.clone(), self.id, self.parser).except(rooms)
    }

    #[doc = include_str!("../docs/operators/local.md")]
    pub fn local(&self) -> BroadcastOperators<A> {
        BroadcastOperators::from_sock(self.ns.clone(), self.id, self.parser).local()
    }

    #[doc = include_str!("../docs/operators/timeout.md")]
    pub fn timeout(&self, timeout: Duration) -> ConfOperators<'_, A> {
        ConfOperators::new(self).timeout(timeout)
    }

    #[doc = include_str!("../docs/operators/broadcast.md")]
    pub fn broadcast(&self) -> BroadcastOperators<A> {
        BroadcastOperators::from_sock(self.ns.clone(), self.id, self.parser).broadcast()
    }

    #[doc = include_str!("../docs/operators/volatile.md")]
    pub fn volatile(&self) -> ConfOperators<'_, A> {
        ConfOperators::new(self).volatile()
    }

    /// # Get the [`SocketIo`] context related to this socket
    ///
    /// # Panics
    /// Because [`ConnData::io`] should be immediately set at the creation of the socket.
    /// this should never panic.
    pub(crate) fn get_io(&self) -> &SocketIo<A> {
        self.conn.data.io.get().unwrap()
    }

    /// # Disconnect the socket from the current namespace,
    ///
    /// It will also call the disconnect handler if it is set with a [`DisconnectReason::ServerNSDisconnect`].
    ///
    /// It does nothing if the socket is not [`connected`](Self::connected) to the namespace.
    ///
    /// The underlying connection is kept open, see [`close_connection`](Self::close_connection) to also close it.
    pub fn disconnect(self: Arc<Self>) -> Result<(), SocketError> {
        if !self.connected() {
            return Ok(());
        }

        let res = self.send(Packet::disconnect(self.ns.path.clone()));
        if let Err(SocketError::InternalChannelFull) = res {
            return Err(SocketError::InternalChannelFull);
        }
        self.disconnect_with(DisconnectReason::ServerNSDisconnect);
        Ok(())
    }

    /// # Disconnect the client from all its namespaces and close the underlying engine.io connection.
    ///
    /// Every socket of the client is [disconnected](Self::disconnect) from its namespace:
    /// its disconnect handler is called with a [`DisconnectReason::ServerNSDisconnect`].
    /// The connection is then closed, whether or not this socket is still
    /// [`connected`](Self::connected) to its namespace.
    ///
    /// A client is expected to close the connection itself once it has left all its namespaces,
    /// but nothing forces it to do so: a connection [disconnected](Self::disconnect) from all its
    /// namespaces stays open as long as the client keeps it alive. Use this method to be sure that
    /// the connection and its resources are released, for example when the access of a client is revoked.
    ///
    /// The connection is closed in the background, use [`closed`](Self::closed) to wait for it.
    /// It does nothing if the connection is already closed.
    ///
    /// # Example
    /// ```
    /// # use socketioxide::{SocketIo, extract::*};
    /// let (_, io) = SocketIo::new_svc();
    /// io.ns("/", async |s: SocketRef| {
    ///     s.on("logout", async |s: SocketRef| {
    ///         s.close_connection();
    ///         // Wait for the connection to be closed.
    ///         s.closed().await;
    ///     });
    /// });
    /// ```
    pub fn close_connection(&self) {
        for socket in self.conn.data.sockets.all() {
            if socket.connected() {
                // The connection is closed anyway: the packet is sent on a best-effort basis.
                let ns = socket.ns.path.clone();
                socket.send(Packet::disconnect(ns)).ok();
            }
            socket.disconnect_with(DisconnectReason::ServerNSDisconnect);
        }

        tracing::debug!(sid = %self.id, conn_id = %self.conn.id, "closing connection");
        self.conn.close(EIoDisconnectReason::ForcedClose);
    }

    /// # Get the request info made by the client to connect.
    ///
    /// It might be used to retrieve the [`http::Extensions`]
    pub fn req_parts(&self) -> &http::request::Parts {
        &self.conn.req_parts
    }

    /// # Get the [`TransportType`](crate::TransportType) used by the client to connect with this [`Socket`].
    ///
    /// It can also be accessed as an extractor
    /// # Example
    /// ```
    /// # use socketioxide::{SocketIo, TransportType, extract::*};
    ///
    /// let (_, io) = SocketIo::new_svc();
    /// io.ns("/", async |socket: SocketRef, transport: TransportType| {
    ///     assert_eq!(socket.transport_type(), transport);
    /// });
    pub fn transport_type(&self) -> crate::TransportType {
        self.conn.transport_type()
    }

    /// Get the socket.io [`ProtocolVersion`] used by the client to connect with this [`Socket`].
    ///
    /// It can also be accessed as an extractor:
    /// # Example
    /// ```
    /// # use socketioxide::{SocketIo, ProtocolVersion, extract::*};
    ///
    /// let (_, io) = SocketIo::new_svc();
    /// io.ns("/", async |socket: SocketRef, v: ProtocolVersion| {
    ///     assert_eq!(socket.protocol(), v);
    /// });
    pub fn protocol(&self) -> crate::ProtocolVersion {
        self.conn.protocol.into()
    }

    /// # Get the socket namespace path.
    #[inline]
    pub fn ns(&self) -> &str {
        &self.ns.path
    }

    /// # Close the engine.io connection if it is not already closed.
    ///
    /// Return a future that resolves when the underlying transport is closed.
    pub(crate) async fn closing_server(&self) {
        if !self.conn.is_closed() {
            tracing::debug!(sid = %self.id, conn_id = %self.conn.id, "closing underlying transport");
            self.conn.close(EIoDisconnectReason::ClosingServer);
        }
        self.conn.closed().await;
    }

    /// Connect the socket to its namespace by sending it a connect packet.
    ///
    /// It fails with [`SocketError::Closed`] if the socket is not
    /// in the [`Lifecycle::Created`] state anymore.
    pub(crate) fn connect(&self) -> Result<(), SocketError> {
        // lock the state for the entire fn to ensure consistency.
        let mut state = self.state.write().unwrap();
        if !matches!(state.lifecycle, Lifecycle::Created) {
            return Err(SocketError::Closed);
        }

        let payload = ConnectPacket { sid: self.id };
        let payload = match self.protocol() {
            ProtocolVersion::V5 => Some(self.parser.encode_default(&payload).unwrap()),
            ProtocolVersion::V4 => None,
        };
        self.send(Packet::connect(self.ns.path.clone(), payload))?;

        state.lifecycle = Lifecycle::Connected;
        Ok(())
    }

    pub(crate) fn reserve(&self) -> Result<Permit<'_>, SocketError> {
        match self.conn.reserve() {
            Ok(permit) => Ok(permit),
            Err(TrySendError::Full(_)) => Err(SocketError::InternalChannelFull),
            Err(TrySendError::Closed(_)) => Err(SocketError::Closed),
        }
    }

    pub(crate) fn send(&self, packet: Packet) -> Result<(), SocketError> {
        let permit = self.reserve()?;
        permit.send(packet, self.parser);
        Ok(())
    }
    pub(crate) fn send_raw(&self, value: Value) -> Result<(), SocketError> {
        let permit = self.reserve()?;
        permit.send_raw(value);
        Ok(())
    }

    pub(crate) fn send_raw_volatile(&self, value: Value) {
        match value {
            Value::Str(msg, None) => {
                self.conn.emit_volatile(msg);
            }
            Value::Str(msg, Some(bin_payloads)) => {
                self.conn.emit_many_volatile(msg, bin_payloads);
            }
            Value::Bytes(bin) => {
                self.conn.emit_binary_volatile(bin);
            }
        }
    }

    pub(crate) fn send_with_ack_permit(
        &self,
        mut packet: Packet,
        permit: Permit<'_>,
    ) -> Receiver<AckResult<Value>> {
        let (tx, rx) = oneshot::channel();

        let ack = self.ack_counter.fetch_add(1, Ordering::SeqCst) + 1;
        packet.inner.set_ack_id(ack);
        // insert ack channel before to avoid race condition
        let mut ack_message = self.ack_message.lock().unwrap();
        // retain acks receiver that are now closed if the ack receiver map is above `ack_sweep_at`
        if ack_message.len() >= self.ack_sweep_at.load(Ordering::Relaxed) {
            ack_message.retain(|_, tx| !tx.is_closed());
            let threshold = (ack_message.len() * 2).max(ACK_SWEEP_MIN);
            self.ack_sweep_at.store(threshold, Ordering::Relaxed);
        }
        ack_message.insert(ack, tx);
        drop(ack_message);
        permit.send(packet, self.parser);
        rx
    }

    pub(crate) fn send_with_ack(&self, packet: Packet) -> Receiver<AckResult<Value>> {
        match self.reserve() {
            Ok(permit) => self.send_with_ack_permit(packet, permit),
            Err(err) => {
                let (tx, rx) = oneshot::channel();
                tx.send(Err(AckError::Socket(err))).ok();
                rx
            }
        }
    }

    /// Disconnect a socket which could not be connected to its namespace
    ///
    /// The socket was never connected: its disconnect handler is not called.
    pub(crate) fn cancel_connect(&self) {
        {
            let mut state = self.state.write().unwrap();

            match state.lifecycle {
                Lifecycle::Created => {
                    state.disconnect_handler = None;
                    state.lifecycle = Lifecycle::Disconnected(None);
                }
                Lifecycle::Disconnected(_) | Lifecycle::Connected => {}
            }
        }

        // Once disconnected, the socket cannot join a room anymore: nothing is left behind.
        self.remove();
    }

    /// Removes the socket from its namespace and from its connection.
    ///
    /// A socket holds its connection, which holds its sockets:
    /// it must be removed from it for both to be dropped.
    pub(crate) fn remove(&self) {
        self.ns.remove_socket(self.id);
        self.conn.data.sockets.remove(self);
    }

    /// Whether the socket has not joined its namespace yet: its connect middlewares are running.
    pub(crate) fn connecting(&self) -> bool {
        matches!(self.state.read().unwrap().lifecycle, Lifecycle::Created)
    }

    /// Called when the socket is gracefully disconnected from the server or the client
    ///
    /// It maybe also close when the underlying transport is closed or failed.
    ///
    /// Only the first call has an effect. The disconnect handler is called if the socket was
    /// connected, otherwise the connection of the created socket is cancelled.
    pub(crate) fn disconnect_with(self: Arc<Self>, reason: DisconnectReason) {
        let handler = {
            let mut state = self.state.write().unwrap();
            match state.lifecycle {
                Lifecycle::Disconnected(_) => return, // noop if already disconnected
                Lifecycle::Created => {
                    state.disconnect_handler = None; // Never connected: there is nobody to notify.
                    state.lifecycle = Lifecycle::Disconnected(None);
                    None
                }
                Lifecycle::Connected => {
                    let handler = state.disconnect_handler.take();

                    // Without a handler yet, the reason is kept for a potential later `on_disconnect` call.
                    // If the `on_disconnect` call falls on a `Lifecycle::Disconnected` state with a pending
                    // reason it will call its handler immediately.
                    let pending_reason = handler.is_none().then_some(reason);
                    state.lifecycle = Lifecycle::Disconnected(pending_reason);

                    handler
                }
            }
        };

        match handler {
            Some(handler) => handler.call_with_defer(self, reason, |s| s.remove()),
            None => self.remove(),
        }
    }

    /// Receive data from client
    pub(crate) fn recv(self: Arc<Self>, packet: PacketData) -> Result<(), Error> {
        match packet {
            PacketData::Event(d, ack) | PacketData::BinaryEvent(d, ack) => self.recv_event(d, ack),
            PacketData::EventAck(d, ack) | PacketData::BinaryAck(d, ack) => self.recv_ack(d, ack),
            PacketData::Disconnect => {
                self.disconnect_with(DisconnectReason::ClientNSDisconnect);
                Ok(())
            }
            _ => unreachable!(),
        }
    }

    fn recv_event(self: Arc<Self>, data: Value, ack: Option<i64>) -> Result<(), Error> {
        let event = self.parser.read_event(&data).map_err(|e| {
            tracing::debug!(sid = %self.id, ?e, "failed to read event");
            Error::InvalidEventName
        })?;
        tracing::debug!(sid = %self.id, ?event, "reading event");
        if let Some(handler) = self.message_handlers.read().unwrap().get(event) {
            handler.call(self.clone(), data, ack);
        } else if let Some(fallback) = self.fallback_message_handler.read().unwrap().as_ref() {
            fallback.call(self.clone(), data, ack);
        } else {
            tracing::debug!(sid = %self.id, ns = self.ns(), ?event, "no handler for event, dropping it");
        }
        Ok(())
    }

    fn recv_ack(self: Arc<Self>, data: Value, ack: i64) -> Result<(), Error> {
        if let Some(tx) = self.ack_message.lock().unwrap().remove(&ack) {
            tx.send(Ok(data)).ok();
        } else {
            tracing::debug!(sid = %self.id, ack, "ack not found");
        }
        Ok(())
    }
}

impl<A: Adapter> Debug for Socket<A> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Socket")
            .field("ns", &self.ns())
            .field("ack_message", &self.ack_message)
            .field("ack_counter", &self.ack_counter)
            .field("sid", &self.id)
            .finish()
    }
}
impl<A: Adapter> PartialEq for Socket<A> {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

#[doc(hidden)]
#[cfg(feature = "__test_harness")]
impl Socket<LocalAdapter> {
    /// Creates a dummy socket for testing purposes
    pub fn new_dummy(sid: Sid, ns: Arc<Namespace<LocalAdapter>>) -> Socket<LocalAdapter> {
        use crate::client::Client;
        use crate::io::SocketIoConfig;

        let close_fn = Box::new(move |_, _| ());
        let config = SocketIoConfig::default();
        let io = SocketIo::from(Arc::new(Client::new(
            config,
            (),
            #[cfg(feature = "state")]
            std::default::Default::default(),
        )));
        let mut s = Socket::new(
            ns,
            engineioxide::Socket::new_dummy(sid, close_fn),
            Parser::default(),
        );
        // The dummy socket has the given id, and not the one generated for the protocol v5.
        s.id = sid;
        s.conn.data.io.set(io).unwrap();
        s.state.write().unwrap().lifecycle = Lifecycle::Connected;
        s
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use tokio::sync::mpsc;

    #[tokio::test]
    async fn send_with_ack_error() {
        let sid = Sid::new();
        let ns = Namespace::<LocalAdapter>::new_dummy([sid]);
        let socket: Arc<Socket> = Socket::new_dummy(sid, ns).into();
        let parser = Parser::default();
        // Saturate the channel
        for _ in 0..1024 {
            socket
                .send(Packet::event(
                    "test",
                    parser.encode_value(&(), Some("test")).unwrap(),
                ))
                .unwrap();
        }

        let ack = socket.emit_with_ack::<_, ()>("test", &());
        assert!(matches!(
            ack,
            Err(SendError::Socket(SocketError::InternalChannelFull))
        ));
    }

    /// A socket connected to its namespace.
    fn connected_socket() -> Arc<Socket> {
        let sid = Sid::new();
        let ns = Namespace::<LocalAdapter>::new_dummy([sid]);
        Socket::new_dummy(sid, ns).into()
    }

    /// A socket which is not connected yet, as in a connect middleware.
    fn created_socket() -> Arc<Socket> {
        let conn_id = Sid::new();
        let ns = Namespace::<LocalAdapter>::new_dummy([]);
        let conn = engineioxide::Socket::new_dummy(conn_id, Box::new(|_, _| ()));
        Socket::new(ns, conn, Parser::default()).into()
    }

    /// Register a disconnect handler which sends the reason it is called with.
    fn on_disconnect(socket: &Arc<Socket>) -> mpsc::UnboundedReceiver<DisconnectReason> {
        let (tx, rx) = mpsc::unbounded_channel();
        socket.on_disconnect(async move |reason: DisconnectReason| {
            tx.send(reason).ok();
        });
        rx
    }

    /// The reason given to the disconnect handler, if it is called.
    async fn disconnect_reason(
        rx: &mut mpsc::UnboundedReceiver<DisconnectReason>,
    ) -> Option<DisconnectReason> {
        let timeout = Duration::from_millis(50);
        tokio::time::timeout(timeout, rx.recv())
            .await
            .ok()
            .flatten()
    }

    fn ack_packet() -> Packet {
        let value = Parser::default().encode_value(&(), Some("test")).unwrap();
        Packet::event("test", value)
    }

    /// Send a packet expecting an ack, and let the task of the dummy socket read it.
    async fn send_with_ack(socket: &Socket) -> Receiver<AckResult<Value>> {
        let rx = socket.send_with_ack(ack_packet());
        tokio::task::yield_now().await;
        rx
    }

    /// An ack stream dropped before the answer of the client has nothing to notify anymore.
    #[tokio::test]
    async fn abandoned_acks_do_not_accumulate() {
        let socket = connected_socket();
        for _ in 0..2000 {
            drop(send_with_ack(&socket).await);
        }
        let len = socket.ack_message.lock().unwrap().len();
        assert!(len <= ACK_SWEEP_MIN, "{len} abandoned acks");
    }

    #[tokio::test]
    async fn timed_out_acks_do_not_accumulate() {
        let socket = connected_socket();
        for _ in 0..(ACK_SWEEP_MIN * 3) {
            let rx = send_with_ack(&socket).await;
            let timeout = std::time::Duration::from_micros(1);
            tokio::time::timeout(timeout, rx).await.unwrap_err();
        }
        let len = socket.ack_message.lock().unwrap().len();
        assert!(len <= ACK_SWEEP_MIN, "{len} timed out acks");
    }

    /// The acks still waited for must survive the removal of the abandoned ones.
    #[tokio::test]
    async fn pending_acks_are_kept() {
        let socket = connected_socket();
        let mut pending = Vec::new();
        for _ in 0..(ACK_SWEEP_MIN * 2) {
            pending.push(send_with_ack(&socket).await);
            for _ in 0..10 {
                drop(send_with_ack(&socket).await);
            }
        }

        // The ack ids are the 1-based position of the packets: a pending one every 11 packets.
        for (i, rx) in pending.into_iter().enumerate() {
            let id = (i * 11 + 1) as i64;
            socket
                .clone()
                .recv_ack(Value::Str("ok".into(), None), id)
                .unwrap();
            let value = rx.await.expect("the ack should be kept").unwrap();
            assert!(matches!(value, Value::Str(s, None) if s == "ok"));
        }
    }

    /// The cost of the removal must stay proportional to the number of sent packets.
    #[tokio::test]
    async fn many_pending_acks_do_not_trigger_a_sweep_per_packet() {
        let socket = connected_socket();
        let mut pending = Vec::new();
        for _ in 0..(ACK_SWEEP_MIN * 8) {
            pending.push(send_with_ack(&socket).await);
        }
        let threshold = socket.ack_sweep_at.load(Ordering::Relaxed);
        assert!(threshold >= pending.len(), "threshold: {threshold}");
    }

    #[tokio::test]
    async fn connect_sends_the_connect_packet_once() {
        let socket = created_socket();
        assert!(!socket.connected());

        socket.connect().unwrap();
        assert!(socket.connected());

        let res = socket.connect();
        assert!(matches!(res, Err(SocketError::Closed)));
    }

    #[tokio::test]
    async fn disconnect_handler_is_called_once() {
        let socket = connected_socket();
        let mut rx = on_disconnect(&socket);

        socket
            .clone()
            .disconnect_with(DisconnectReason::TransportClose);
        socket
            .clone()
            .disconnect_with(DisconnectReason::TransportError);
        assert!(!socket.connected());
        // A handler was already called: this one has nothing to be notified of.
        let mut late_rx = on_disconnect(&socket);

        let reason = disconnect_reason(&mut rx).await;
        assert_eq!(reason, Some(DisconnectReason::TransportClose));
        assert_eq!(disconnect_reason(&mut rx).await, None);
        assert_eq!(disconnect_reason(&mut late_rx).await, None);
    }

    /// The client can leave before the registration of the disconnect handler,
    /// which is done by a connect handler spawned after the connection.
    #[tokio::test]
    async fn late_disconnect_handler_is_called_once() {
        let socket = connected_socket();
        socket
            .clone()
            .disconnect_with(DisconnectReason::TransportClose);

        let mut rx = on_disconnect(&socket);
        let mut second_rx = on_disconnect(&socket);

        let reason = disconnect_reason(&mut rx).await;
        assert_eq!(reason, Some(DisconnectReason::TransportClose));
        assert_eq!(disconnect_reason(&mut second_rx).await, None);
    }

    /// A socket closed before being connected was never in its namespace for the user.
    #[tokio::test]
    async fn created_socket_is_not_disconnected() {
        let socket = created_socket();
        let mut rx = on_disconnect(&socket);

        socket
            .clone()
            .disconnect_with(DisconnectReason::TransportClose);
        let mut late_rx = on_disconnect(&socket);
        assert_eq!(disconnect_reason(&mut rx).await, None);
        assert_eq!(disconnect_reason(&mut late_rx).await, None);

        // The connection of the created socket is cancelled.
        let res = socket.connect();
        assert!(matches!(res, Err(SocketError::Closed)));
        assert!(!socket.connected());
    }

    #[tokio::test]
    async fn disconnect_does_nothing_on_a_created_socket() {
        let socket = created_socket();
        let mut rx = on_disconnect(&socket);

        socket.clone().disconnect().unwrap();
        assert_eq!(disconnect_reason(&mut rx).await, None);

        // The socket can still be connected.
        socket.connect().unwrap();
        socket.clone().disconnect().unwrap();
        let reason = disconnect_reason(&mut rx).await;
        assert_eq!(reason, Some(DisconnectReason::ServerNSDisconnect));
    }

    /// A client joining a namespace again gets a new socket, with an id of its own with the
    /// protocol v5: the previous socket must not remove it from the namespace or the connection.
    #[tokio::test]
    async fn closed_socket_does_not_remove_its_successor() {
        let conn_id = Sid::new();
        let config = crate::SocketIoConfig::default();
        let ns = Namespace::<LocalAdapter>::new("/".into(), async || (), &(), &config);
        let conn = engineioxide::Socket::new_dummy(conn_id, Box::new(|_, _| ()));

        assert!(ns.clone().connect(conn.clone(), None).await.is_ok());
        let first = conn.data.sockets.get("/").unwrap();
        first
            .clone()
            .disconnect_with(DisconnectReason::ClientNSDisconnect);
        assert!(ns.get_socket(first.id).is_err());
        assert!(conn.data.sockets.get("/").is_none());

        assert!(ns.clone().connect(conn.clone(), None).await.is_ok());
        let second = conn.data.sockets.get("/").unwrap();
        assert!(!Arc::ptr_eq(&first, &second));
        assert_ne!(first.id, second.id);
        assert_ne!(second.id, conn_id);

        let mut rx = on_disconnect(&first);
        let reason = disconnect_reason(&mut rx).await;
        assert_eq!(reason, Some(DisconnectReason::ClientNSDisconnect));
        first.clone().disconnect().unwrap();
        first
            .clone()
            .disconnect_with(DisconnectReason::TransportClose);
        first.remove();
        tokio::task::yield_now().await;

        assert!(Arc::ptr_eq(&second, &ns.get_socket(second.id).unwrap()));
        assert!(Arc::ptr_eq(&second, &conn.data.sockets.get("/").unwrap()));
        assert!(second.connected());
    }

    /// A socket can be closed between its insertion in the namespace and its connect packet:
    /// the connection is then cancelled on a socket which is already disconnected.
    #[tokio::test]
    async fn cancel_connect_on_a_closed_socket() {
        let socket = created_socket();
        socket.join("room1");
        socket
            .clone()
            .disconnect_with(DisconnectReason::TransportClose);
        assert!(matches!(socket.connect(), Err(SocketError::Closed)));

        socket.cancel_connect();
        assert!(!socket.connected());
        assert!(socket.rooms().is_empty());
    }
}
