mod fixture;
mod utils;

use bytes::Bytes;
use engineioxide::Packet::*;
use serde::Serialize;
use socketioxide::{
    SendError, SocketError, SocketIo,
    extract::{AckSender, SocketRef},
    handler::ConnectHandler,
};
use socketioxide_core::{Value, packet::Packet, parser::Parse};
use socketioxide_parser_common::CommonParser;
use tokio::sync::mpsc;

use fixture::{create_server, create_ws_connection};

fn create_msg(ns: &'static str, event: &str, data: impl Serialize) -> engineioxide::Packet {
    let packet = Packet::event(ns, CommonParser.encode_value(&data, Some(event)).unwrap());
    match CommonParser.encode(packet) {
        Value::Str(data, _) => Message(data),
        Value::Bytes(_) => unreachable!(),
    }
}
async fn timeout_rcv<T: std::fmt::Debug>(srx: &mut tokio::sync::mpsc::Receiver<T>) -> T {
    tokio::time::timeout(std::time::Duration::from_millis(10), srx.recv())
        .await
        .unwrap()
        .unwrap()
}

async fn timeout_rcv_opt<T>(
    srx: &mut tokio::sync::mpsc::Receiver<T>,
) -> Result<Option<T>, tokio::time::error::Elapsed> {
    tokio::time::timeout(std::time::Duration::from_millis(10), srx.recv()).await
}

#[tokio::test]
pub async fn connect_middleware() {
    let (_svc, io) = SocketIo::new_svc();
    let (tx, mut rx) = mpsc::channel::<usize>(100);

    let handler = |i: usize| {
        let tx1 = tx.clone();
        async move |s: SocketRef| {
            // Socket should be closed for all emit methods on it

            assert!(matches!(
                s.emit("test", &()),
                Err(SendError::Socket(SocketError::Closed))
            ));

            assert!(matches!(
                s.emit_with_ack::<_, ()>("test", &()),
                Err(SendError::Socket(SocketError::Closed))
            ));

            assert!(matches!(
                s.emit("test", &(0, 1, 2, 3)),
                Err(SendError::Socket(SocketError::Closed))
            ));
            assert!(matches!(
                s.emit_with_ack::<_, ()>("test", &Bytes::from_static(&[0, 1, 2, 3])),
                Err(SendError::Socket(SocketError::Closed))
            ));

            tx1.try_send(i).unwrap();
            Ok::<_, std::convert::Infallible>(())
        }
    };
    io.ns(
        "/",
        { async || () }
            .with(handler(3))
            .with(handler(2))
            .with(handler(1)),
    );

    let (_, mut srx) = io.new_dummy_sock("/", ()).await;
    assert_eq!(rx.recv().await.unwrap(), 1);
    assert_eq!(rx.recv().await.unwrap(), 2);
    assert_eq!(rx.recv().await.unwrap(), 3);

    let p = assert_some!(srx.recv().await);
    assert!(matches!(p, Message(s) if s.starts_with('0')));

    assert_err!(rx.try_recv());
}

#[tokio::test]
pub async fn connect_middleware_error() {
    let (_svc, io) = SocketIo::new_svc();
    let (tx, mut rx) = mpsc::channel::<usize>(100);
    #[derive(Debug)]
    struct MyError;

    impl std::fmt::Display for MyError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "MyError")
        }
    }

    let handler = |i: usize, e: bool| {
        let tx1 = tx.clone();
        async move || {
            tx1.try_send(i).unwrap();
            if e { Err(MyError) } else { Ok(()) }
        }
    };

    io.ns(
        "/",
        { async || {} }
            .with(handler(3, false))
            .with(handler(2, true))
            .with(handler(1, false)),
    );

    let (_, mut srx) = io.new_dummy_sock("/", ()).await;

    let p = assert_some!(srx.recv().await);
    assert_eq!(p, Message("4{\"message\":\"MyError\"}".into()));
    rx.recv().await.unwrap();
    rx.recv().await.unwrap();
    assert_err!(rx.try_recv());
}

#[tokio::test]
async fn ns_dyn_connect() {
    let (_svc, io) = SocketIo::new_svc();
    let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(1);

    io.dyn_ns("/admin/{id}/board", async move |s: SocketRef| {
        tx.try_send(s.ns().to_string()).unwrap();
    })
    .unwrap();

    let (_stx, mut _srx) = io.new_dummy_sock("/admin/132/board", ()).await;
    assert_eq!(timeout_rcv(&mut rx).await, "/admin/132/board");
}
#[tokio::test]
async fn ns_dyn_connect_precedence() {
    let (_svc, io) = SocketIo::new_svc();
    let (tx, mut rx) = tokio::sync::mpsc::channel::<bool>(1);
    let tx_clone = tx.clone();

    io.dyn_ns("/admin/{id}/board", async move || {
        tx.try_send(false).unwrap();
    })
    .unwrap();
    io.ns("/admin/test/board", async move || {
        tx_clone.try_send(true).unwrap();
    });

    let (_stx, mut _srx) = io.new_dummy_sock("/admin/test/board", ()).await;
    assert!(timeout_rcv(&mut rx).await);
}

#[tokio::test]
async fn remove_ns_from_connect_handler() {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<()>(2);
    let (_svc, io) = SocketIo::new_svc();

    io.ns("/test1", async move |io: SocketIo| {
        tx.try_send(()).unwrap();
        io.delete_ns("/test1");
    });

    let (stx, mut srx) = io.new_dummy_sock("/test1", ()).await;
    timeout_rcv(&mut srx).await;
    assert_ok!(stx.try_send(create_msg("/test1", "delete_ns", ())));
    timeout_rcv(&mut rx).await;
    assert_ok!(stx.try_send(create_msg("/test1", "delete_ns", ())));
    // No response since ns is already deleted
    let elapsed = tokio::time::timeout(std::time::Duration::from_millis(200), rx.recv()).await;
    assert!(elapsed.is_err() || elapsed.unwrap().is_none());
}

#[tokio::test]
async fn remove_ns_from_middleware() {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<()>(2);
    let (_svc, io) = SocketIo::new_svc();

    let middleware = async move |io: SocketIo| {
        tx.try_send(()).unwrap();
        io.delete_ns("/test1");
        Ok::<(), std::convert::Infallible>(())
    };
    io.ns("/test1", { async || () }.with(middleware));

    let (stx, mut srx) = io.new_dummy_sock("/test1", ()).await;
    timeout_rcv(&mut srx).await;
    assert_ok!(stx.try_send(create_msg("/test1", "delete_ns", ())));
    timeout_rcv(&mut rx).await;
    assert_ok!(stx.try_send(create_msg("/test1", "delete_ns", ())));
    // No response since ns is already deleted
    let elapsed = tokio::time::timeout(std::time::Duration::from_millis(200), rx.recv()).await;
    assert!(elapsed.is_err() || elapsed.unwrap().is_none());
}

#[tokio::test]
async fn remove_ns_from_event_handler() {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<()>(2);
    let (_svc, io) = SocketIo::new_svc();

    io.ns("/test1", async move |s: SocketRef, io: SocketIo| {
        s.on("delete_ns", async move || {
            io.delete_ns("/test1");
            tx.try_send(()).unwrap();
        });
    });

    let (stx, mut srx) = io.new_dummy_sock("/test1", ()).await;
    timeout_rcv(&mut srx).await;
    assert_ok!(stx.try_send(create_msg("/test1", "delete_ns", ())));
    timeout_rcv(&mut rx).await;
    assert_ok!(stx.try_send(create_msg("/test1", "delete_ns", ())));
    // No response since ns is already deleted
    let elapsed = tokio::time::timeout(std::time::Duration::from_millis(200), rx.recv()).await;
    assert!(elapsed.is_err() || elapsed.unwrap().is_none());
}

#[tokio::test]
async fn remove_ns_from_disconnect_handler() {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<&'static str>(2);
    let (_svc, io) = SocketIo::new_svc();

    io.ns("/test2", async move |s: SocketRef, io: SocketIo| {
        tx.try_send("connect").unwrap();
        s.on_disconnect(async move || {
            io.delete_ns("/test2");
            tx.try_send("disconnect").unwrap();
        })
    });

    let (stx, mut srx) = io.new_dummy_sock("/test2", ()).await;
    assert_eq!(timeout_rcv(&mut rx).await, "connect");
    timeout_rcv(&mut srx).await;
    assert_ok!(stx.try_send(Close));
    assert_eq!(timeout_rcv(&mut rx).await, "disconnect");

    let (_stx, mut _srx) = io.new_dummy_sock("/test2", ()).await;
    let elapsed = tokio::time::timeout(std::time::Duration::from_millis(200), rx.recv()).await;
    assert!(elapsed.is_err() || elapsed.unwrap().is_none());
}

/// A client sending the same CONNECT packet twice must not get a second socket.
#[tokio::test]
async fn duplicate_connect_packet() {
    let (_svc, io) = SocketIo::new_svc();
    let (connect_tx, mut connect_rx) = mpsc::channel::<socketioxide::socket::Sid>(10);
    let (disconnect_tx, mut disconnect_rx) = mpsc::channel::<()>(10);

    io.ns("/", async move |s: SocketRef| {
        connect_tx.try_send(s.id).unwrap();
        s.join("room1");
        let disconnect_tx = disconnect_tx.clone();
        s.on_disconnect(async move || {
            disconnect_tx.try_send(()).unwrap();
        });
    });

    let (stx, mut srx) = io.new_dummy_sock("/", ()).await;
    let sid = timeout_rcv(&mut connect_rx).await;
    let connect_ack = timeout_rcv(&mut srx).await;
    assert!(matches!(connect_ack, Message(ref msg) if msg.starts_with('0')));

    stx.try_send(Message("0".into())).unwrap();
    stx.try_send(Message("0{}".into())).unwrap();

    // No second connect handler call, no second ack and the first socket is still alive.
    assert_err!(timeout_rcv_opt(&mut connect_rx).await);
    assert_err!(timeout_rcv_opt(&mut srx).await);
    assert_err!(disconnect_rx.try_recv());
    assert!(io.get_socket(sid).is_some());
    assert_eq!(io.to("room1").sockets().len(), 1);

    // The socket still receives events.
    let (tx, mut rx) = mpsc::channel::<()>(1);
    io.get_socket(sid).unwrap().on("test", async move || {
        tx.try_send(()).unwrap();
    });
    stx.try_send(create_msg("/", "test", ())).unwrap();
    timeout_rcv(&mut rx).await;
}

/// A connect middleware can watch the connection with [`Socket::closed`] and
/// [`Socket::is_closed`] to stop as soon as the client leaves.
///
/// [`Socket::closed`]: socketioxide::socket::Socket::closed
/// [`Socket::is_closed`]: socketioxide::socket::Socket::is_closed
#[tokio::test]
async fn closed_in_middleware() {
    let (svc, io) = create_server().await;
    let (tx, mut rx) = mpsc::channel::<bool>(2);

    let middleware = async move |s: SocketRef| {
        tx.try_send(s.is_closed()).unwrap();
        s.closed().await;
        tx.try_send(s.is_closed()).unwrap();
        Err::<(), _>("client gone")
    };
    io.ns("/", { async || () }.with(middleware));

    let ws = create_ws_connection(&svc).await;
    assert!(!timeout_rcv(&mut rx).await);
    // The middleware is still waiting for the connection to be closed.
    assert_err!(timeout_rcv_opt(&mut rx).await);

    drop(ws);
    let closed = tokio::time::timeout(std::time::Duration::from_millis(200), rx.recv()).await;
    assert!(closed.expect("timeout: `closed` did not resolve").unwrap());
}

/// [`Socket::closed`] follows the connection and not the namespace:
/// a namespace disconnection does not resolve it.
///
/// [`Socket::closed`]: socketioxide::socket::Socket::closed
#[tokio::test]
async fn closed_follows_the_connection() {
    let (svc, io) = create_server().await;
    let (tx, mut rx) = mpsc::channel::<SocketRef>(1);

    io.ns("/", async move |s: SocketRef| tx.try_send(s).unwrap());

    let ws = create_ws_connection(&svc).await;
    let s = timeout_rcv(&mut rx).await;
    assert!(s.connected());
    assert!(!s.is_closed());

    // The socket leaves the namespace but the client keeps the connection open.
    s.clone().disconnect().unwrap();
    assert!(!s.connected());
    let closed = tokio::time::timeout(std::time::Duration::from_millis(50), s.closed()).await;
    assert_err!(closed);
    assert!(!s.is_closed());

    drop(ws);
    tokio::time::timeout(std::time::Duration::from_millis(200), s.closed())
        .await
        .expect("timeout: `closed` did not resolve");
    assert!(s.is_closed());
}

/// A client may emit as soon as it reads the connect packet: a handler registered by the
/// connect handler before its first await point must get this event.
/// See <https://github.com/Totodore/socketioxide/issues/828>.
#[tokio::test]
async fn event_sent_on_connect_packet_reaches_handler() {
    use fixture::send_req;
    use http::Method;

    let (svc, io) = SocketIo::new_svc();
    io.ns("/", async |s: SocketRef| {
        s.on("ping", async |ack: AckSender| {
            ack.send("pong").ok();
        });
    });

    // The client is a task of its own: on this current thread runtime, the connect packet
    // wakes it up before any task spawned once the packet is queued.
    let client = tokio::spawn(async move {
        let open = send_req(&svc, "transport=polling".into(), Method::GET, None).await;
        let open: serde_json::Value = serde_json::from_str(&open).unwrap();
        let params = format!("transport=polling&sid={}", open["sid"].as_str().unwrap());

        send_req(&svc, params.clone(), Method::POST, Some("40".into())).await;
        let connect = send_req(&svc, params.clone(), Method::GET, None).await;
        assert!(connect.starts_with("0{"), "connect packet: {connect}");

        let ping = r#"421["ping"]"#.to_string();
        send_req(&svc, params.clone(), Method::POST, Some(ping)).await;
        // Poll until the ack: the server may send other packets first, like a heartbeat.
        loop {
            let packets = send_req(&svc, params.clone(), Method::GET, None).await;
            if packets.contains(r#"31["pong"]"#) {
                break;
            }
        }
    });

    let ack = tokio::time::timeout(std::time::Duration::from_millis(200), client).await;
    ack.expect("the event sent on the connect packet was dropped")
        .unwrap();
}

/// With the protocol v5, each socket of a connection has an id of its own, sent in its connect
/// packet, which is not the engine.io session id. The packets of the connection reach the socket
/// of their namespace, and the end of the connection disconnects all of them.
#[tokio::test]
pub async fn socket_id_per_namespace() {
    use futures_util::{SinkExt, StreamExt};
    use socketioxide::socket::Sid;
    use tokio_tungstenite::tungstenite::Message;

    let (svc, io) = create_server().await;
    let (event_tx, mut event_rx) = mpsc::channel::<(String, Sid)>(4);
    let (disconnect_tx, mut disconnect_rx) = mpsc::channel::<Sid>(4);
    for ns in ["/", "/admin"] {
        let (event_tx, disconnect_tx) = (event_tx.clone(), disconnect_tx.clone());
        io.ns(ns, async move |s: SocketRef| {
            s.on("test", async move |s: SocketRef| {
                event_tx.try_send((s.ns().to_string(), s.id)).unwrap();
            });
            s.on_disconnect(async move |s: SocketRef| {
                disconnect_tx.try_send(s.id).unwrap();
            });
        });
    }

    // The fixture connects to "/" and does not read the packets.
    let mut ws = create_ws_connection(&svc).await;
    ws.send(Message::text("40/admin,{}")).await.unwrap();
    // The next packet, answering pings.
    async fn next_text(
        ws: &mut (impl StreamExt<Item = TResult> + SinkExt<Message> + Unpin),
    ) -> String {
        loop {
            match ws.next().await.unwrap().unwrap() {
                Message::Text(msg) if msg.as_str() == "2" => {
                    assert!(ws.send(Message::text("3")).await.is_ok());
                }
                Message::Text(msg) => return msg.to_string(),
                msg => panic!("unexpected message: {msg:?}"),
            }
        }
    }
    type TResult = Result<Message, tokio_tungstenite::tungstenite::Error>;
    let open = next_text(&mut ws).await;
    let session: serde_json::Value = serde_json::from_str(&open[1..]).unwrap();
    let session = session["sid"].as_str().unwrap().to_string();
    let mut connected = Vec::new();
    for _ in 0..2 {
        let packet = next_text(&mut ws).await;
        let (ns, payload) = match packet.strip_prefix("40/admin,") {
            Some(payload) => ("/admin", payload),
            None => ("/", packet.strip_prefix("40").unwrap()),
        };
        let payload: serde_json::Value = serde_json::from_str(payload).unwrap();
        connected.push((ns, payload["sid"].as_str().unwrap().to_string()));
    }
    connected.sort();
    let [(_, root), (_, admin)] = connected.try_into().unwrap();

    assert_ne!(root, admin);
    assert_ne!(root, session);
    assert_ne!(admin, session);
    let root: Sid = root.parse().unwrap();
    let admin: Sid = admin.parse().unwrap();
    assert!(io.get_socket(root).is_some());
    assert!(io.of("/admin").unwrap().get_socket(admin).is_some());
    assert!(io.get_socket(session.parse().unwrap()).is_none());

    ws.send(Message::text("42/admin,[\"test\"]")).await.unwrap();
    assert_eq!(timeout_rcv(&mut event_rx).await, ("/admin".into(), admin));
    ws.send(Message::text("42[\"test\"]")).await.unwrap();
    assert_eq!(timeout_rcv(&mut event_rx).await, ("/".into(), root));

    // The end of the connection disconnects the sockets of both namespaces.
    ws.send(Message::text("1")).await.unwrap();
    let mut disconnected = [
        timeout_rcv(&mut disconnect_rx).await,
        timeout_rcv(&mut disconnect_rx).await,
    ];
    disconnected.sort();
    let mut expected = [root, admin];
    expected.sort();
    assert_eq!(disconnected, expected);
}
