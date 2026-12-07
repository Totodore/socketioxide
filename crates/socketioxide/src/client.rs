use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use bytes::Bytes;
use engineioxide::Str;
use engineioxide::handler::EngineIoHandler;
use engineioxide::socket::{DisconnectReason as EIoDisconnectReason, Socket as EIoConn};
use futures_util::{FutureExt, TryFutureExt};

use matchit::{Match, Router};
use socketioxide_core::Value;
use socketioxide_core::packet::{Packet, PacketData};
use socketioxide_core::parser::{Parse, ParserState};
use tokio::sync::oneshot;

use crate::{
    ProtocolVersion, SocketIo, SocketIoConfig,
    adapter::Adapter,
    errors::Error,
    handler::ConnectHandler,
    ns::{Namespace, NamespaceCtr},
    parser::{ParseError, Parser},
    socket::{DisconnectReason, Socket},
};

pub struct Client<A: Adapter> {
    pub(crate) config: SocketIoConfig,
    pub(crate) nsps: RwLock<HashMap<Str, Arc<Namespace<A>>>>,
    router: RwLock<Router<NamespaceCtr<A>>>,
    adapter_state: A::State,

    #[cfg(feature = "state")]
    pub(crate) state: state::TypeMap![Send + Sync],
}

// ==== impl Client ====

impl<A: Adapter> Client<A> {
    pub fn new(
        config: SocketIoConfig,
        adapter_state: A::State,
        #[cfg(feature = "state")] mut state: state::TypeMap![Send + Sync],
    ) -> Self {
        #[cfg(feature = "state")]
        state.freeze();

        Self {
            config,
            nsps: RwLock::new(HashMap::new()),
            router: RwLock::new(Router::new()),
            adapter_state,
            #[cfg(feature = "state")]
            state,
        }
    }

    /// Called when a socket connects to a new namespace
    fn sock_connect(
        self: &Arc<Self>,
        auth: Option<Value>,
        ns_path: &str,
        conn: &Arc<EIoConn<ConnData<A>>>,
    ) {
        tracing::debug!(conn_id = %conn.id, ns = ns_path, ?auth, "socket connecting to namespace");
        let protocol: ProtocolVersion = conn.protocol.into();
        let connect = async move |ns: Arc<Namespace<A>>, conn: Arc<EIoConn<ConnData<A>>>| {
            if ns.connect(conn.clone(), auth).await.is_ok() {
                // cancel the connect timeout task for v5
                if let Some(tx) = conn.data.connect_recv_tx.lock().unwrap().take() {
                    tx.send(()).ok();
                }
            }
        };

        if let Some(ns) = self.get_ns(ns_path) {
            tokio::spawn(connect(ns, conn.clone()));
        } else if let Ok(Match { value: ns_ctr, .. }) = self.router.read().unwrap().at(ns_path) {
            let path = Str::copy_from_slice(ns_path);
            let ns = ns_ctr.get_new_ns(path.clone(), &self.adapter_state, &self.config);
            let this = self.clone();
            let conn = conn.clone();
            let adapter = ns.adapter.clone();
            let on_success = move || {
                this.nsps.write().unwrap().insert(path, ns.clone());
                tokio::spawn(connect(ns, conn));
            };
            // We "ask" the adapter implementation to manage the init response itself
            socketioxide_core::adapter::Spawnable::spawn(adapter.init(on_success));
        } else if protocol == ProtocolVersion::V4 && ns_path == "/" {
            tracing::error!(
                conn_id = %conn.id,
                "the root namespace \"/\" must be defined before any connection for protocol v4 (legacy)"
            );
            conn.close(EIoDisconnectReason::TransportClose);
        } else {
            let path = Str::copy_from_slice(ns_path);
            let packet = self
                .parser()
                .encode(Packet::connect_error(path, "Invalid namespace"));
            let _ = match packet {
                Value::Str(p, _) => conn.emit(p).map_err(|e| {
                    tracing::error!(
                        conn_id = %conn.id,
                        %e,
                        "error while sending invalid namespace packet"
                    );
                }),
                Value::Bytes(p) => conn.emit_binary(p).map_err(|e| {
                    tracing::error!(
                        conn_id = %conn.id,
                        %e,
                        "error while sending invalid namespace packet"
                    );
                }),
            };
        }
    }

    /// Propagate a packet to the socket of the connection in its target namespace.
    fn sock_propagate_packet(
        &self,
        packet: Packet,
        conn: &EIoConn<ConnData<A>>,
    ) -> Result<(), Error> {
        let Packet { ns, inner } = packet;
        match inner {
            PacketData::Connect(_) => unreachable!("connect packets should be handled before"),
            // A client never sends a connect error.
            PacketData::ConnectError(_) if self.get_ns(&ns).is_some() => {
                Err(Error::InvalidPacketType)
            }
            PacketData::ConnectError(_) => Ok(()),
            // A socket still in its connect middlewares has not joined its namespace yet.
            inner => match conn.data.sockets.get(&ns).filter(|s| !s.connecting()) {
                Some(socket) => socket.recv(inner),
                // in case of miss, we check if the namespace exists or not
                None if self.get_ns(&ns).is_some() => Err(Error::SocketGone(conn.id)),
                None => {
                    tracing::debug!(conn_id = %conn.id, %ns, "invalid namespace requested");
                    Ok(())
                }
            },
        }
    }

    /// Spawn a task that will close the socket if it is not connected to a namespace
    /// after the [`SocketIoConfig::connect_timeout`] duration
    fn spawn_connect_timeout_task(&self, conn: Arc<EIoConn<ConnData<A>>>) {
        tracing::debug!(conn_id = %conn.id, "spawning connect timeout task");
        let (tx, rx) = oneshot::channel();
        conn.data.connect_recv_tx.lock().unwrap().replace(tx);

        tokio::spawn(
            tokio::time::timeout(self.config.connect_timeout, rx).map_err(move |_| {
                tracing::debug!(conn_id = %conn.id, "connect timeout");
                conn.close(EIoDisconnectReason::TransportClose);
            }),
        );
    }

    /// Adds a new namespace handler
    pub fn add_ns<C, T>(self: Arc<Self>, path: Cow<'static, str>, callback: C) -> A::InitRes
    where
        C: ConnectHandler<A, T>,
        T: Send + Sync + 'static,
    {
        tracing::debug!(ns = %path, "adding namespace");

        let ns_path = Str::from(&path);
        let ns = Namespace::new(ns_path.clone(), callback, &self.adapter_state, &self.config);
        let adapter = ns.adapter.clone();
        let on_success = move || {
            self.nsps.write().unwrap().insert(ns_path, ns);
        };
        adapter.init(on_success)
    }

    pub fn add_dyn_ns<C, T>(&self, path: String, callback: C) -> Result<(), matchit::InsertError>
    where
        C: ConnectHandler<A, T>,
        T: Send + Sync + 'static,
    {
        tracing::debug!(ns = %path, "adding dynamic namespace");

        let ns = NamespaceCtr::new(callback);
        self.router.write().unwrap().insert(path, ns)
    }

    /// Deletes a namespace handler and closes all the connections to it
    pub fn delete_ns(&self, path: &str) {
        #[cfg(feature = "v4")]
        if path == "/" {
            panic!(
                "the root namespace \"/\" cannot be deleted for the socket.io v4 protocol. See https://socket.io/docs/v3/namespaces/#main-namespace for more info"
            );
        }

        tracing::debug!(ns = %path, "deleting namespace");
        if let Some(ns) = self.nsps.write().unwrap().remove(path) {
            ns.close(DisconnectReason::ServerNSDisconnect)
                .now_or_never();
        }
    }

    pub fn get_ns(&self, path: &str) -> Option<Arc<Namespace<A>>> {
        self.nsps.read().unwrap().get(path).cloned()
    }

    /// Closes all engine.io connections and all clients
    #[tracing::instrument(skip(self))]
    pub(crate) async fn close(&self) {
        tracing::debug!("closing all namespaces");
        let ns = { std::mem::take(&mut *self.nsps.write().unwrap()) };
        futures_util::future::join_all(
            ns.values()
                .map(|ns| ns.close(DisconnectReason::ClosingServer)),
        )
        .await;
        tracing::debug!("all namespaces closed");
    }

    pub(crate) fn parser(&self) -> Parser {
        self.config.parser
    }
}

pub struct ConnData<A: Adapter> {
    pub parser_state: ParserState,
    /// Channel used to notify the socket that it has been connected to a namespace for v5
    pub connect_recv_tx: Mutex<Option<oneshot::Sender<()>>>,

    /// Used to store the [`SocketIo`] instance so it can be accessed by any sockets
    pub io: OnceLock<SocketIo<A>>,

    /// A map of each sockets mapped to the engine.io connection (conn).
    pub sockets: ConnSockets<A>,
}

/// The sockets of an engine.io connection, oldest first.
/// With the protocol v5, each socket has an id of its own, so the packets of
/// the connection are routed to their socket from here, by namespace.
///
/// A socket is here from its creation, before its connect middlewares, until it is removed
/// from its namespace, at the end of its disconnect handler.
pub struct ConnSockets<A: Adapter>(Mutex<Vec<Arc<Socket<A>>>>);

impl<A: Adapter> ConnSockets<A> {
    /// Adds a socket to the connection.
    ///
    /// Returns `false` if the connection already has a socket in this namespace:
    /// the socket is then not added.
    pub(crate) fn add(&self, socket: Arc<Socket<A>>) -> bool {
        let mut sockets = self.0.lock().unwrap();
        if sockets.iter().any(|s| Arc::ptr_eq(&s.ns, &socket.ns)) {
            return false;
        }
        sockets.push(socket);
        true
    }

    /// Get the socket of the connection in the namespace with the given path.
    pub(crate) fn get(&self, path: &str) -> Option<Arc<Socket<A>>> {
        let sockets = self.0.lock().unwrap();
        // The newest one: an older socket with this path belongs to a deleted namespace,
        // and stays until the end of its disconnect handler.
        sockets.iter().rev().find(|s| s.ns() == path).cloned()
    }

    /// Get all the sockets of the connection.
    pub(crate) fn all(&self) -> Vec<Arc<Socket<A>>> {
        self.0.lock().unwrap().clone()
    }

    /// Removes this socket.
    ///
    /// Only called by [`Socket::remove`], which removes it from its namespace too.
    pub(crate) fn remove(&self, socket: &Socket<A>) {
        let mut sockets = self.0.lock().unwrap();
        sockets.retain(|s| !std::ptr::eq(s.as_ref(), socket));
    }
}

impl<A: Adapter> Default for ConnSockets<A> {
    fn default() -> Self {
        Self(Mutex::new(Vec::new()))
    }
}

impl<A: Adapter> Default for ConnData<A> {
    fn default() -> Self {
        Self {
            parser_state: ParserState::default(),
            connect_recv_tx: Mutex::new(None),
            io: OnceLock::new(),
            sockets: ConnSockets::default(),
        }
    }
}
impl<A: Adapter> fmt::Debug for ConnData<A> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnData")
            .field("parser_state", &self.parser_state)
            .field("connect_recv_tx", &self.connect_recv_tx)
            .finish()
    }
}

impl<A: Adapter> EngineIoHandler for Client<A> {
    type Data = ConnData<A>;

    #[tracing::instrument(skip(self, conn), fields(conn_id = %conn.id))]
    fn on_connect(self: Arc<Self>, conn: Arc<EIoConn<ConnData<A>>>) {
        conn.data.io.set(SocketIo::from(self.clone())).ok();

        tracing::debug!(conn_id = %conn.id, "eio connection opened");

        let protocol: ProtocolVersion = conn.protocol.into();

        // Connecting the client to the default namespace is mandatory if the SocketIO protocol is v4.
        // Because we connect by default to the root namespace, we should ensure before that the root namespace is defined
        match protocol {
            ProtocolVersion::V4 => {
                tracing::debug!(conn_id = %conn.id, "connecting to default namespace for v4");
                self.sock_connect(None, "/", &conn);
            }
            ProtocolVersion::V5 => self.spawn_connect_timeout_task(conn),
        }
    }

    #[tracing::instrument(skip(self, conn), fields(conn_id = %conn.id))]
    fn on_disconnect(&self, conn: Arc<EIoConn<ConnData<A>>>, reason: EIoDisconnectReason) {
        tracing::debug!(conn_id = %conn.id, ?reason, "eio connection closed");
        let count = conn
            .data
            .sockets
            .all()
            .into_iter()
            .map(|s| s.disconnect_with(reason.clone().into()))
            .count();

        tracing::debug!(conn_id = %conn.id, count, "disconnect handlers spawned for namespaces");
    }

    fn on_message(self: &Arc<Self>, msg: Str, conn: Arc<EIoConn<ConnData<A>>>) {
        tracing::debug!(conn_id = %conn.id, ?msg, "received message");
        let packet =
            match self
                .parser()
                .decode_str(&self.config.parse_config, &conn.data.parser_state, msg)
            {
                Ok(packet) => packet,
                Err(ParseError::NeedsMoreBinaryData) => return,
                Err(e) => {
                    tracing::debug!(conn_id = %conn.id, %e, "socket deserialization error");
                    conn.close(EIoDisconnectReason::PacketParsingError);
                    return;
                }
            };
        tracing::debug!(conn_id = %conn.id, ?packet, "decoded packet");

        let res: Result<(), Error> = match packet.inner {
            PacketData::Connect(auth) => {
                self.sock_connect(auth, &packet.ns, &conn);
                Ok(())
            }
            _ => self.sock_propagate_packet(packet, &conn),
        };
        if let Err(ref err) = res {
            tracing::debug!(conn_id = %conn.id, %err, "error while processing packet");
            if let Some(reason) = err.into() {
                conn.close(reason);
            }
        }
    }

    /// When a binary payload is received from a socket, it is applied to the partial binary packet
    ///
    /// If the packet is complete, it is propagated to the namespace
    fn on_binary(self: &Arc<Self>, data: Bytes, conn: Arc<EIoConn<ConnData<A>>>) {
        tracing::debug!(conn_id = %conn.id, ?data, "received binary");
        let packet =
            match self
                .parser()
                .decode_bin(&self.config.parse_config, &conn.data.parser_state, data)
            {
                Ok(packet) => packet,
                Err(ParseError::NeedsMoreBinaryData) => return,
                Err(e) => {
                    tracing::debug!(conn_id = %conn.id, %e, "socket deserialization error");
                    conn.close(EIoDisconnectReason::PacketParsingError);
                    return;
                }
            };

        let res: Result<(), Error> = match packet.inner {
            PacketData::Connect(auth) => {
                self.sock_connect(auth, &packet.ns, &conn);
                Ok(())
            }
            _ => self.sock_propagate_packet(packet, &conn),
        };
        if let Err(ref err) = res {
            tracing::debug!(conn_id = %conn.id, %err, "error while propagating packet");
            if let Some(reason) = err.into() {
                conn.close(reason);
            }
        }
    }
}
impl<A: Adapter> std::fmt::Debug for Client<A> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut f = f.debug_struct("Client");
        f.field("config", &self.config).field("nsps", &self.nsps);
        #[cfg(feature = "state")]
        let f = f.field("state", &self.state);
        f.finish()
    }
}

#[doc(hidden)]
#[cfg(feature = "__test_harness")]
impl<A: Adapter> Client<A> {
    pub async fn new_dummy_sock(
        self: Arc<Self>,
        ns: &'static str,
        auth: impl serde::Serialize,
    ) -> (
        tokio::sync::mpsc::Sender<engineioxide::Packet>,
        tokio::sync::mpsc::Receiver<engineioxide::Packet>,
    ) {
        let buffer_size = self.config.engine_config.max_buffer_size;
        let conn_id = socketioxide_core::Sid::new();
        let (conn, rx) =
            EIoConn::<ConnData<A>>::new_dummy_piped(conn_id, Box::new(|_, _| {}), buffer_size);
        conn.data.io.set(SocketIo::from(self.clone())).ok();
        let (tx1, mut rx1) = tokio::sync::mpsc::channel(buffer_size);
        tokio::spawn({
            let conn = conn.clone();
            let client = self.clone();
            async move {
                while let Some(packet) = rx1.recv().await {
                    match packet {
                        engineioxide::Packet::Message(msg) => {
                            client.on_message(msg, conn.clone());
                        }
                        engineioxide::Packet::Close => {
                            client.on_disconnect(conn.clone(), EIoDisconnectReason::TransportClose);
                        }
                        engineioxide::Packet::Binary(bin) => {
                            client.on_binary(bin, conn.clone());
                        }
                        _ => {}
                    }
                }
            }
        });
        let parser = crate::parser::Parser::default();
        let val = parser.encode(Packet {
            ns: ns.into(),
            inner: PacketData::Connect(Some(parser.encode_default(&auth).unwrap())),
        });
        if let Value::Str(s, _) = val {
            self.on_message(s, conn.clone());
        }

        // wait for the socket to be connected to the namespace
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        (tx1, rx)
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use socketioxide_core::Sid;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::{Notify, mpsc};

    use crate::extract::SocketRef;

    use crate::adapter::LocalAdapter;
    const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(50);

    fn create_client() -> Arc<super::Client<LocalAdapter>> {
        let config = crate::SocketIoConfig {
            connect_timeout: CONNECT_TIMEOUT,
            ..Default::default()
        };
        let client = Client::new(
            config,
            (),
            #[cfg(feature = "state")]
            Default::default(),
        );
        let client = Arc::new(client);
        client.clone().add_ns("/".into(), async || ());
        client
    }

    #[tokio::test]
    async fn get_ns() {
        let client = create_client();
        let ns = Str::from("/");
        let ns = Namespace::new(ns, async || (), &client.adapter_state, &client.config);
        client.nsps.write().unwrap().insert(Str::from("/"), ns);
        assert!(client.get_ns("/").is_some());
    }

    #[tokio::test]
    async fn io_should_always_be_set() {
        let client = create_client();
        let close_fn = Box::new(move |_, _| {});
        let conn = EIoConn::new_dummy(Sid::new(), close_fn);
        client.on_connect(conn.clone());
        assert!(conn.data.io.get().is_some());
    }

    #[tokio::test]
    async fn connect_timeout_fail() {
        let client = create_client();
        let (close_tx, mut close_rx) = mpsc::channel(1);
        let close_fn = Box::new(move |_, reason| close_tx.try_send(reason).unwrap());
        let conn = EIoConn::new_dummy(Sid::new(), close_fn);
        client.on_connect(conn.clone());
        // The connection is closed
        let res = tokio::time::timeout(CONNECT_TIMEOUT * 2, close_rx.recv())
            .await
            .unwrap();
        // applied in case of ns timeout
        assert_eq!(res, Some(EIoDisconnectReason::TransportClose));
    }

    #[tokio::test]
    async fn connect_timeout() {
        let client = create_client();
        let (close_tx, mut close_rx) = mpsc::channel(1);
        let close_fn = Box::new(move |_, reason| close_tx.try_send(reason).unwrap());
        let conn = EIoConn::new_dummy(Sid::new(), close_fn);
        client.clone().on_connect(conn.clone());
        client.on_message("0".into(), conn.clone());
        // The connection is not closed.
        tokio::time::timeout(CONNECT_TIMEOUT * 2, close_rx.recv())
            .await
            .unwrap_err();
    }

    /// A client with a `/guarded` namespace. Its connect middleware registers an `event` handler
    /// and waits for the returned [`Notify`] before accepting the connection. The handler and the
    /// connect handler set the returned flag.
    fn create_guarded_client() -> (Arc<Client<LocalAdapter>>, Arc<Notify>, Arc<AtomicBool>) {
        let client = create_client();
        let release = Arc::new(Notify::new());
        let called = Arc::new(AtomicBool::new(false));
        let middleware = {
            let (release, called) = (release.clone(), called.clone());
            async move |s: SocketRef| {
                s.on("event", async move || called.store(true, Ordering::SeqCst));
                release.notified().await;
                Ok::<_, std::io::Error>(())
            }
        };
        let handler = {
            let called = called.clone();
            async move || called.store(true, Ordering::SeqCst)
        };
        client
            .clone()
            .add_ns("/guarded".into(), handler.with(middleware));
        (client, release, called)
    }

    /// A socket is in its connection during its connect middlewares, but it has not joined its
    /// namespace yet: an event must not reach a handler registered by a middleware.
    #[tokio::test]
    async fn event_during_a_connect_middleware_closes_the_connection() {
        let (client, _release, called) = create_guarded_client();
        let (close_tx, mut close_rx) = mpsc::channel(4);
        let close_fn = Box::new(move |_, reason| close_tx.try_send(reason).unwrap());
        let conn = EIoConn::new_dummy(Sid::new(), close_fn);
        client.clone().on_connect(conn.clone());
        client.on_message("0/guarded,".into(), conn.clone());
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        let socket = conn.data.sockets.get("/guarded").unwrap();
        assert!(socket.connecting());

        // The connection is closed at once, as for a namespace it did not join.
        client.on_message("2/guarded,[\"event\"]".into(), conn.clone());
        assert_eq!(close_rx.try_recv(), Ok(EIoDisconnectReason::TransportClose));
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        assert!(!called.load(Ordering::SeqCst));
    }

    /// The end of the connection cancels a socket still in its connect middlewares:
    /// it never joins its namespace, even if the middlewares accept it afterwards.
    #[tokio::test]
    async fn connection_closed_during_a_connect_middleware() {
        let (client, release, called) = create_guarded_client();
        let conn = EIoConn::new_dummy(Sid::new(), Box::new(|_, _| ()));
        client.clone().on_connect(conn.clone());
        client.on_message("0/guarded,".into(), conn.clone());
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        assert_eq!(conn.data.sockets.all().len(), 1);

        client.on_disconnect(conn.clone(), EIoDisconnectReason::TransportClose);
        assert!(conn.data.sockets.all().is_empty());

        release.notify_one();
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        assert!(client.get_ns("/guarded").unwrap().get_sockets().is_empty());
        assert!(conn.data.sockets.all().is_empty());
        assert!(!called.load(Ordering::SeqCst));
    }

    /// The parser rejects a string packet during a binary packet: the socket must be closed.
    #[tokio::test]
    async fn string_packet_during_a_binary_packet_closes_the_socket() {
        let client = create_client();
        let (close_tx, mut close_rx) = mpsc::channel(4);
        let close_fn = Box::new(move |_, reason| close_tx.try_send(reason).unwrap());
        let conn = EIoConn::new_dummy(Sid::new(), close_fn);
        client.clone().on_connect(conn.clone());
        client.on_message("0".into(), conn.clone());
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;

        let header = "51-[\"event\",{\"_placeholder\":true,\"num\":0}]";
        client.on_message(header.into(), conn.clone());
        client.on_message("2[\"other\"]".into(), conn.clone());

        let res = tokio::time::timeout(CONNECT_TIMEOUT, close_rx.recv())
            .await
            .expect("the connection should be closed");
        assert_eq!(res, Some(EIoDisconnectReason::PacketParsingError));
    }
}
