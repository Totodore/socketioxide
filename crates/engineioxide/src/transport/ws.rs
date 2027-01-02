//! The ws transport module is responsible for handling websocket connections
//! The only public function is [`new_req`] which is used to upgrade a http request to a websocket connection
//!
//! Other functions are used internally to handle the websocket connection through tasks and channels
//! and to handle upgrade from polling to ws

use std::{sync::Arc, time::Duration};

use futures_util::{
    SinkExt, StreamExt, TryStreamExt,
    stream::{SplitSink, SplitStream},
};
use http::{HeaderValue, Request, Response, StatusCode, request::Parts};
use smallvec::smallvec;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        self, Message,
        handshake::derive_accept_key,
        protocol::{Role, WebSocketConfig},
    },
};
use tokio_util::future::FutureExt as _;
use tracing::field;

use engineioxide_core::{Packet, ProtocolVersion, Sid, Str, TransportType};

use crate::{
    DisconnectReason, Socket, body::ResponseBody, config::EngineIoConfig, engine::EngineIo,
    errors::Error, handler::EngineIoHandler, socket::InternalRx, transport::make_open_packet,
};

/// The time given to a client to read the last packets and the close frame of its connection.
const WS_CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

/// Create a response for websocket upgrade
fn ws_response<B>(ws_key: &HeaderValue) -> Response<ResponseBody<B>> {
    let derived = derive_accept_key(ws_key.as_bytes());
    let sec = derived.parse::<HeaderValue>().unwrap();
    Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header(http::header::UPGRADE, HeaderValue::from_static("websocket"))
        .header(
            http::header::CONNECTION,
            HeaderValue::from_static("Upgrade"),
        )
        .header(http::header::SEC_WEBSOCKET_ACCEPT, sec)
        .body(ResponseBody::empty_response())
        .unwrap() // we are only using constants
}

/// Upgrade a websocket request to create a websocket connection.
///
/// If a sid is provided in the query it means that is is upgraded from an existing HTTP polling request.
/// In this case the http polling request is closed and the SID is kept for the websocket
pub fn new_req<R: Send + 'static, B, H: EngineIoHandler>(
    engine: Arc<EngineIo<H>>,
    protocol: ProtocolVersion,
    sid: Option<Sid>,
    req: Request<R>,
) -> Result<Response<ResponseBody<B>>, Error> {
    let (parts, body) = req.into_parts();
    let req = Request::from_parts(parts.clone(), body);

    let ws_key = parts
        .headers
        .get("Sec-WebSocket-Key")
        .ok_or(Error::InvalidWebSocketKey)?
        .clone();

    tokio::spawn(async move {
        match hyper::upgrade::on(req).await {
            Ok(conn) => {
                let conn = hyper_util::rt::TokioIo::new(conn);
                on_init(engine, conn, protocol, sid, parts).await.ok();
            }
            Err(e) => {
                tracing::debug!(sid = sid.map(field::display), %e, "ws upgrade error");
            }
        }
    });

    Ok(ws_response(&ws_key))
}

/// Handle a websocket connection upgrade
///
/// Sends an open packet if it is not an upgrade from a polling request
///
/// Read packets from the websocket and handle them, it will block until the connection is closed
#[tracing::instrument(
    level = "trace",
    name = "init_websocket",
    skip(engine, conn, req_data, sid),
    fields(sid = sid.map(field::display))
)]
pub async fn on_init<H: EngineIoHandler, S>(
    engine: Arc<EngineIo<H>>,
    conn: S,
    protocol: ProtocolVersion,
    sid: Option<Sid>,
    req_data: Parts,
) -> Result<(), Error>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let res = serve_ws_conn(engine, conn, protocol, sid, req_data).await;
    match &res {
        Ok(()) => {
            tracing::debug!(sid = sid.map(field::display), "ws closed")
        }
        // Only the websocket is closed here: if it was a failed upgrade,
        // the polling transport of the session is still valid.
        Err(e) => {
            tracing::debug!(sid = sid.map(field::display), %e, "ws closed with error");
        }
    }
    res
}

/// Run a websocket connection until it is closed.
async fn serve_ws_conn<H: EngineIoHandler, S>(
    engine: Arc<EngineIo<H>>,
    conn: S,
    protocol: ProtocolVersion,
    sid: Option<Sid>,
    req_data: Parts,
) -> Result<(), Error>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let ws_config = WebSocketConfig::default()
        .read_buffer_size(engine.config.ws_read_buffer_size)
        .max_message_size(Some(engine.config.ws_max_message_size))
        .max_frame_size(Some(engine.config.ws_max_frame_size));

    let ws_init = move || WebSocketStream::from_raw_socket(conn, Role::Server, Some(ws_config));
    let (socket, ws) = if let Some(sid) = sid {
        match engine.get_socket(sid) {
            None => return Err(Error::UnknownSessionID(sid)),
            Some(socket) if socket.is_ws() => return Err(Error::MultipleWebsocketRequests),
            Some(socket) => {
                let mut ws = ws_init().await;

                let upgrade_fut = upgrade_handshake::<H, S>(&socket, &mut ws);
                match tokio::time::timeout(engine.config.upgrade_timeout, upgrade_fut)
                    .with_cancellation_token(&socket.cancellation_token)
                    .await
                {
                    Some(Ok(res)) => res?,
                    Some(Err(_)) => {
                        tracing::debug!(%sid, "ws upgrade timed out, closing session");
                        engine.close_session(socket.id, DisconnectReason::TransportError);
                        return Err(Error::Upgrade);
                    }
                    None => {
                        tracing::debug!(%sid, "socket is being closed");
                        return Err(Error::Upgrade);
                    }
                }
                (socket, ws)
            }
        }
    } else {
        let socket = engine.create_session(protocol, TransportType::Websocket, req_data, false);

        tracing::debug!(sid = %socket.id, "new websocket connection");

        let mut ws = ws_init().await;
        if let Err(e) = init_handshake(socket.id, &mut ws, &engine.config).await {
            // The heartbeat is not running yet, nothing else would close the session.
            engine.close_session(socket.id, DisconnectReason::TransportError);
            return Err(e);
        }
        socket
            .clone()
            .spawn_heartbeat(engine.config.ping_interval, engine.config.ping_timeout);
        (socket, ws)
    };
    let (tx, rx) = ws.split();

    // Pipe between websocket and internal socket channel.
    tokio::spawn(forward_to_socket::<H, S>(socket.clone(), tx));

    // pipe between internal socket channel and websocket
    match forward_to_handler(&engine, rx, &socket)
        .with_cancellation_token(&socket.cancellation_token)
        .await
    {
        Some(Err(ref e)) => {
            let reason =
                Option::<DisconnectReason>::from(e).unwrap_or(DisconnectReason::TransportError);

            tracing::debug!(sid = %socket.id, ?e, "error when handling packet");
            engine.close_session(socket.id, reason);
        }
        Some(Ok(())) => {
            tracing::debug!(sid = %socket.id, "ws transport was closed");
            engine.close_session(socket.id, DisconnectReason::TransportClose);
        }
        None => {
            tracing::debug!(sid = %socket.id, "socket is closing");
        }
    }
    Ok(())
}

/// Forwards all packets received from a websocket to a EngineIo [`Socket`]
async fn forward_to_handler<H: EngineIoHandler, S>(
    engine: &Arc<EngineIo<H>>,
    mut rx: SplitStream<WebSocketStream<S>>,
    socket: &Arc<Socket<H::Data>>,
) -> Result<(), Error>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    while let Some(msg) = rx.try_next().await? {
        match msg {
            Message::Text(msg) => match Packet::parse(socket.protocol, ws_bytes_to_str(msg))? {
                Packet::Close => {
                    tracing::debug!(sid = %socket.id, "received close packet, closing session");
                    engine.close_session(socket.id, DisconnectReason::TransportClose);
                    break;
                }
                Packet::Pong | Packet::Ping => {
                    // A full channel means that the client is already known to be alive.
                    socket.heartbeat_tx.try_send(()).ok();
                    Ok::<(), Error>(())
                }
                Packet::Message(msg) => {
                    engine.handler.on_message(msg, socket.clone());
                    Ok(())
                }
                p => return Err(Error::BadPacket(p)),
            },
            Message::Binary(mut data) => {
                if socket.protocol == ProtocolVersion::V3 && !data.is_empty() {
                    // The first byte is the message type, which we don't need.
                    data = data.split_off(1);
                }
                engine.handler.on_binary(data, socket.clone());
                Ok(())
            }
            Message::Close(_) => {
                tracing::debug!(sid = %socket.id, "websocket closed, closing session");
                engine.close_session(socket.id, DisconnectReason::TransportClose);
                break;
            }
            _ => {
                tracing::debug!(sid = %socket.id, "unexpected ws message");
                Ok(())
            }
        }?
    }
    Ok(())
}

/// Forwards all packets waiting to be sent to the websocket
///
/// The websocket stream is flushed only when the internal channel is drained
async fn forward_to_socket<H: EngineIoHandler, S>(
    socket: Arc<Socket<H::Data>>,
    mut tx: SplitSink<WebSocketStream<S>, Message>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    // A polling request that was in progress during the upgrade may still hold the lock.
    let lock = socket
        .internal_rx
        .lock()
        .with_cancellation_token(&socket.cancellation_token)
        .await;

    let Some(mut internal_rx) = lock else {
        tracing::debug!(sid = %socket.id, "session closed before starting the ws writer");
        return;
    };

    // Forward buffered packets until the channel is closed or the session is cancelled.
    if run_forward_task::<H, S>(&mut internal_rx, &socket, &mut tx)
        .with_cancellation_token(&socket.cancellation_token)
        .await
        .is_none()
    {
        tracing::trace!(sid = %socket.id, "forward to ws task is being closed forcefully");
    }

    tracing::trace!(sid = %socket.id, "ws closing flush");

    // Same here, the client may not read anything anymore.
    let close = async {
        tx.flush().await.ok();
        tx.close().await.ok();
    };
    tokio::time::timeout(WS_CLOSE_TIMEOUT, close).await.ok();
}

async fn run_forward_task<H: EngineIoHandler, S>(
    internal_rx: &mut InternalRx,
    socket: &Socket<H::Data>,
    tx: &mut SplitSink<WebSocketStream<S>, Message>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let InternalRx {
        buffered_rx,
        volatile_rx,
        ..
    } = internal_rx;

    loop {
        tokio::select! {
            biased;
            items = buffered_rx.recv() => {
                let Some(packets) = items else {
                    break;  // buffered_rx is closed, breaking the task
                };
                let rem = std::iter::from_fn(|| buffered_rx.try_recv().ok()).flatten();
                for packet in packets.into_iter().chain(rem) {
                    emit_ws_message::<S, H>(tx, packet, socket).await;
                }
            }
            Ok(()) = volatile_rx.changed() => {
                let val = volatile_rx.borrow_and_update().clone();
                if let Some(packets) = val {
                    tracing::debug!(sid = %socket.id, packets = packets.len(), "ws volatile flush");
                    for item in packets {
                        emit_ws_message::<S, H>(tx, item, socket).await;
                    }
                }
            },
        }

        tracing::trace!(sid = %socket.id, "internal buffer is now empty, parking task and flushing ws");
        tx.flush().await.ok();
    }
}

async fn emit_ws_message<S, H: EngineIoHandler>(
    tx: &mut SplitSink<WebSocketStream<S>, Message>,
    item: Packet,
    socket: &Socket<H::Data>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let res = match item {
        Packet::Binary(bin) | Packet::BinaryV3(bin) => {
            if socket.protocol == ProtocolVersion::V3 {
                // v3 protocol requires packet type as the first byte.
                // This requires a new buffer. This is OK as it is only for the V3 protocol.
                let mut buff = Vec::with_capacity(bin.len() + 1);
                buff.push(0x04);
                buff.extend(bin);
                tx.feed(Message::Binary(buff.into())).await
            } else {
                tx.feed(Message::Binary(bin)).await
            }
        }
        // A Noop Packet maybe sent by the server to upgrade from a polling connection
        // In the case that the packet was not poll in time it will remain in the buffer and therefore
        // it should be discarded here
        Packet::Noop => Ok(()),
        _ => {
            let packet: String = item.into();
            tx.feed(Message::Text(packet.into())).await
        }
    };

    if let Err(e) = res {
        tracing::debug!(sid = %socket.id, %e, "error sending packet");
    }
}

/// Send a Engine.IO [`OpenPacket`] to initiate a websocket connection
async fn init_handshake<S>(
    sid: Sid,
    ws: &mut WebSocketStream<S>,
    config: &EngineIoConfig,
) -> Result<(), Error>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let packet = Packet::Open(make_open_packet(TransportType::Websocket, sid, config));
    let packet: String = packet.into();
    ws.send(Message::Text(packet.into())).await?;
    Ok(())
}

/// Upgrade a session from a polling request to a websocket request.
///
/// Before upgrading the session the server should send a NOOP packet to any pending polling request.
///
/// ## Handshake :
/// ```text
/// CLIENT                                                 SERVER
///│                                                      │
///│   GET /engine.io/?EIO=4&transport=websocket&sid=...  │
///│ ───────────────────────────────────────────────────► │
///│  ◄─────────────────────────────────────────────────┘ │
///│            HTTP 101 (WebSocket handshake)            │
///│                                                      │
///│            -----  WebSocket frames -----             │
///│  ─────────────────────────────────────────────────►  │
///│                         2probe                       │ (ping packet)
///│  ◄─────────────────────────────────────────────────  │
///│                         3probe                       │ (pong packet)
///│  ─────────────────────────────────────────────────►  │
///│                         5                            │ (upgrade packet)
///│                                                      │
///│            -----  WebSocket frames -----             │
/// ```
#[tracing::instrument(level = "trace", skip(socket, ws), fields(sid = %socket.id))]
async fn upgrade_handshake<H: EngineIoHandler, S>(
    socket: &Arc<Socket<H::Data>>,
    ws: &mut WebSocketStream<S>,
) -> Result<(), Error>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    tracing::debug!(sid = %socket.id, "starting websocket connection upgrade");

    // The socket is upgrading, from now on all polling
    // request will return a `Packet::Noop`
    if !socket.start_upgrade() {
        return Err(Error::MultipleWebsocketRequests);
    }

    let res = upgrade_probe::<H, S>(socket, ws).await;
    if res.is_err() {
        socket.abort_upgrade();
    }
    res
}

/// Run the [`upgrade_handshake`] of a socket marked as upgrading.
async fn upgrade_probe<H: EngineIoHandler, S>(
    socket: &Arc<Socket<H::Data>>,
    ws: &mut WebSocketStream<S>,
) -> Result<(), Error>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    // We send a last Noop request to close a potential waiting polling request.
    socket
        .internal_tx
        .send(smallvec![Packet::Noop])
        .await
        .map_err(|_| Error::Upgrade)?;

    // wait for any current polling connection to finish by waiting for the socket to be unlocked
    // All other polling connection will be immediately closed with a NOOP packet.
    let _lock = socket.internal_rx.lock().await;

    // Fetch the next packet from the ws stream, it should be a PingUpgrade packet
    let msg = match ws.next().await {
        Some(Ok(Message::Text(d))) => d,
        _ => Err(Error::Upgrade)?,
    };
    match Packet::parse(socket.protocol, ws_bytes_to_str(msg))? {
        Packet::PingUpgrade => {
            tracing::debug!(sid = %socket.id, "received first ping upgrade");
            // Respond with a PongUpgrade packet
            ws.send(Message::Text(String::from(Packet::PongUpgrade).into()))
                .await?;
        }
        p => Err(Error::BadPacket(p))?,
    };

    // Fetch the next packet from the ws stream, it should be an Upgrade packet
    let msg = match ws.next().await {
        Some(Ok(Message::Text(d))) => d,
        Some(Ok(Message::Close(_))) => {
            tracing::debug!(sid = %socket.id, "ws stream closed before upgrade");
            Err(Error::Upgrade)?
        }
        _ => {
            tracing::debug!(sid = %socket.id, "unexpected ws message before upgrade");
            Err(Error::Upgrade)?
        }
    };
    match Packet::parse(socket.protocol, ws_bytes_to_str(msg))? {
        Packet::Upgrade => {
            tracing::debug!(sid = %socket.id, "ws upgraded successfully")
        }
        p => Err(Error::BadPacket(p))?,
    };

    socket.upgrade_to_websocket().await;
    Ok(())
}

fn ws_bytes_to_str(bytes: tungstenite::Utf8Bytes) -> Str {
    // SAFETY: the bytes are guaranteed to be valid UTF-8 by the tungstenite parser
    unsafe { Str::from_bytes_unchecked(bytes.into()) }
}

#[cfg(test)]
mod tests {
    use std::{pin::pin, task::Poll, time::Duration};

    use bytes::Bytes;
    use futures_util::{StreamExt, poll};
    use http::Request;
    use http_body_util::{BodyExt, Empty};
    use tokio::io::DuplexStream;

    use super::*;
    use crate::transport::polling::polling_req;

    const TIMEOUT: Duration = Duration::from_secs(1);

    #[derive(Debug)]
    struct StubHandler;
    impl EngineIoHandler for StubHandler {
        type Data = ();
        fn on_connect(self: Arc<Self>, _: Arc<Socket<()>>) {}
        fn on_disconnect(&self, _: Arc<Socket<()>>, _: DisconnectReason) {}
        fn on_message(self: &Arc<Self>, _: Str, _: Arc<Socket<()>>) {}
        fn on_binary(self: &Arc<Self>, _: Bytes, _: Arc<Socket<()>>) {}
    }

    fn socket() -> Arc<Socket<()>> {
        Arc::new(Socket::new(
            ProtocolVersion::V4,
            TransportType::Websocket,
            &EngineIoConfig::default(),
            Request::<()>::default().into_parts().0,
            Box::new(|_, _| ()),
            false,
        ))
    }

    async fn ws_pair() -> (WebSocketStream<DuplexStream>, WebSocketStream<DuplexStream>) {
        let (server, client) = tokio::io::duplex(1024);
        (
            WebSocketStream::from_raw_socket(server, Role::Server, None).await,
            WebSocketStream::from_raw_socket(client, Role::Client, None).await,
        )
    }

    /// A polling request can still hold the lock at the end of an upgrade.
    #[tokio::test]
    async fn writer_waits_for_the_lock_of_a_polling_request() {
        let socket = socket();
        let (server, mut client) = ws_pair().await;
        let (tx, _rx) = server.split();

        let polling = socket.internal_rx.lock().await;
        let writer = tokio::spawn(forward_to_socket::<StubHandler, _>(socket.clone(), tx));
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!writer.is_finished(), "the writer should wait for the lock");

        drop(polling);
        socket.emit(Str::from("hello")).unwrap();
        let msg = tokio::time::timeout(TIMEOUT, client.next())
            .await
            .expect("the writer should send the packet")
            .unwrap()
            .unwrap();
        assert_eq!(msg, Message::text("4hello"));
    }

    fn polling_session() -> (Arc<EngineIo<StubHandler>>, Arc<Socket<()>>) {
        let engine = Arc::new(EngineIo::new(
            Arc::new(StubHandler),
            EngineIoConfig::default(),
        ));
        let socket = engine.create_session(
            ProtocolVersion::V4,
            TransportType::Polling,
            Request::<()>::default().into_parts().0,
            false,
        );
        (engine, socket)
    }

    /// The polling request is answered with a noop packet and the session is still opened.
    async fn assert_noop(
        res: Poll<Result<Response<ResponseBody<Empty<Bytes>>>, Error>>,
        engine: &EngineIo<StubHandler>,
        sid: Sid,
    ) {
        let Poll::Ready(res) = res else {
            panic!("the polling request should be answered immediately");
        };
        let res = res.expect("the polling request should not fail");
        let body = res.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(body, "6");
        assert!(engine.get_socket(sid).is_some());
    }

    // In the following tests, futures are polled by hand with `poll!` to interleave an upgrade
    // with the `yield_now` points around the `try_lock` of `polling_req`.

    #[tokio::test]
    async fn polling_request_racing_an_upgrade_start() {
        let (engine, socket) = polling_session();
        let (mut server, _client) = ws_pair().await;
        let mut polling = pin!(polling_req(engine.clone(), ProtocolVersion::V4, socket.id));
        let mut upgrade = pin!(upgrade_handshake::<StubHandler, _>(&socket, &mut server));

        assert!(poll!(polling.as_mut()).is_pending()); // not upgrading yet
        assert!(poll!(upgrade.as_mut()).is_pending()); // holds the lock, waiting for the probe
        assert!(socket.is_upgrading() && socket.internal_rx.try_lock().is_err());
        assert!(poll!(polling.as_mut()).is_pending()); // fails to lock

        assert_noop(poll!(polling), &engine, socket.id).await;
    }

    #[tokio::test]
    async fn polling_request_racing_an_upgrade_abort() {
        let (engine, socket) = polling_session();
        let (mut server, client) = ws_pair().await;
        let mut polling = pin!(polling_req(engine.clone(), ProtocolVersion::V4, socket.id));
        let mut upgrade = pin!(upgrade_handshake::<StubHandler, _>(&socket, &mut server));

        assert!(poll!(upgrade.as_mut()).is_pending()); // holds the lock, waiting for the probe
        assert!(poll!(polling.as_mut()).is_pending());
        assert!(poll!(polling.as_mut()).is_pending()); // fails to lock
        drop(client);
        assert!(matches!(poll!(upgrade.as_mut()), Poll::Ready(Err(_))));
        assert!(!socket.is_upgrading() && socket.is_http());

        assert_noop(poll!(polling), &engine, socket.id).await;
    }

    #[tokio::test]
    async fn polling_request_racing_an_upgrade_end() {
        let (engine, socket) = polling_session();
        let (mut server, mut client) = ws_pair().await;
        let mut polling = pin!(polling_req(engine.clone(), ProtocolVersion::V4, socket.id));
        let mut upgrade = pin!(upgrade_handshake::<StubHandler, _>(&socket, &mut server));

        assert!(poll!(polling.as_mut()).is_pending()); // not upgrading yet
        client.send(Message::text("2probe")).await.unwrap();
        client.send(Message::text("5")).await.unwrap();
        assert!(poll!(upgrade.as_mut()).is_pending()); // stops in `upgrade_to_websocket`
        // Only one of the transport and the flag is updated, whatever the order.
        assert_eq!(socket.is_ws(), socket.is_upgrading());
        assert!(poll!(polling.as_mut()).is_pending()); // fails to lock

        assert_noop(poll!(polling), &engine, socket.id).await;
        upgrade.await.unwrap();
        assert!(socket.is_ws() && !socket.is_upgrading());
    }

    #[tokio::test]
    async fn polling_request_racing_a_whole_upgrade() {
        let (engine, socket) = polling_session();
        let (mut server, mut client) = ws_pair().await;
        let mut polling = pin!(polling_req(engine.clone(), ProtocolVersion::V4, socket.id));

        assert!(poll!(polling.as_mut()).is_pending()); // not upgrading yet
        client.send(Message::text("2probe")).await.unwrap();
        client.send(Message::text("5")).await.unwrap();
        upgrade_handshake::<StubHandler, _>(&socket, &mut server)
            .await
            .unwrap();
        assert!(socket.is_ws());
        socket.emit(Str::from("hello")).unwrap(); // must be left to the ws writer
        assert!(poll!(polling.as_mut()).is_pending()); // takes the lock before the ws writer

        assert_noop(poll!(polling), &engine, socket.id).await;
    }

    #[tokio::test]
    async fn writer_waiting_for_the_lock_stops_with_the_session() {
        let socket = socket();
        let (server, _client) = ws_pair().await;
        let (tx, _rx) = server.split();

        let _polling = socket.internal_rx.lock().await;
        let writer = tokio::spawn(forward_to_socket::<StubHandler, _>(socket.clone(), tx));
        tokio::time::sleep(Duration::from_millis(20)).await;

        socket.cancellation_token.cancel();
        tokio::time::timeout(TIMEOUT, writer)
            .await
            .expect("the writer should stop")
            .unwrap();
    }
}
