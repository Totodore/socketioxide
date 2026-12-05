//! Tests for disconnect reasons
//! Test are made on polling and websocket transports for engine.io errors and only websocket for socket.io errors:
//! * Heartbeat timeout
//! * Transport close
//! * Multiple http polling
//! * Packet parsing
//!
//! * Client namespace disconnect
//! * Server namespace disconnect
//! * Server connection close

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use socketioxide::{
    SocketIo, extract::SocketRef, handler::ConnectHandler, socket::DisconnectReason,
};
use socketioxide_core::adapter::Room;
use tokio::sync::mpsc;

mod fixture;

use fixture::{create_server, send_req};
use tokio_tungstenite::{WebSocketStream, tungstenite::Message};

use crate::fixture::{StreamImpl, create_polling_connection, create_ws_connection};

fn attach_handler(io: &SocketIo, chan_size: usize) -> mpsc::Receiver<DisconnectReason> {
    let (tx, rx) = mpsc::channel::<DisconnectReason>(chan_size);
    io.ns("/", async move |s: SocketRef| {
        s.on_disconnect(async move |r: DisconnectReason| tx.try_send(r).unwrap())
    });
    rx
}

/// Check that the disconnect handler of `count` sockets is called with the given reason.
async fn assert_reasons(
    rx: &mut mpsc::Receiver<DisconnectReason>,
    count: usize,
    reason: DisconnectReason,
) {
    for _ in 0..count {
        let data = tokio::time::timeout(Duration::from_millis(100), rx.recv())
            .await
            .unwrap_or_else(|_| panic!("timeout waiting for DisconnectReason::{reason:?}"));
        assert_eq!(data, Some(reason));
    }
}

/// Read the packets sent to a websocket client until the server closes the connection.
async fn read_until_close(stream: &mut WebSocketStream<StreamImpl>) -> Vec<String> {
    let read = async {
        let mut packets = Vec::new();
        while let Some(Ok(Message::Text(packet))) = stream.next().await {
            packets.push(packet.to_string());
        }
        packets
    };
    tokio::time::timeout(Duration::from_millis(100), read)
        .await
        .expect("timeout waiting for the server to close the connection")
}

/// Wait for the connection of the socket to be closed.
async fn wait_closed(socket: &SocketRef) {
    tokio::time::timeout(Duration::from_millis(100), socket.closed())
        .await
        .expect("timeout waiting for the connection to be closed");
    assert!(socket.is_closed());
}

// Engine IO Disconnect Reason Tests

#[tokio::test]
pub async fn polling_heartbeat_timeout() {
    let (svc, io) = create_server().await;
    let mut rx = attach_handler(&io, 1);
    create_polling_connection(&svc).await;

    let data = tokio::time::timeout(Duration::from_millis(500), rx.recv())
        .await
        .expect("timeout waiting for DisconnectReason::HeartbeatTimeout")
        .unwrap();

    assert_eq!(data, DisconnectReason::HeartbeatTimeout);
}

#[tokio::test]
pub async fn ws_heartbeat_timeout() {
    let (svc, io) = create_server().await;
    let mut rx = attach_handler(&io, 1);
    let _stream = create_ws_connection(&svc).await;

    let data = tokio::time::timeout(Duration::from_millis(500), rx.recv())
        .await
        .expect("timeout waiting for DisconnectReason::HeartbeatTimeout")
        .unwrap();

    assert_eq!(data, DisconnectReason::HeartbeatTimeout);
}

#[tokio::test]
pub async fn polling_transport_closed() {
    let (svc, io) = create_server().await;
    let mut rx = attach_handler(&io, 1);
    let sid = create_polling_connection(&svc).await;

    send_req(
        &svc,
        format!("transport=polling&sid={sid}"),
        http::Method::POST,
        Some("1".into()),
    )
    .await;

    let data = tokio::time::timeout(Duration::from_millis(100), rx.recv())
        .await
        .expect("timeout waiting for DisconnectReason::TransportClose")
        .unwrap();

    assert_eq!(data, DisconnectReason::TransportClose);
}

#[tokio::test]
pub async fn ws_transport_closed() {
    let (svc, io) = create_server().await;
    let mut rx = attach_handler(&io, 1);
    let mut stream = create_ws_connection(&svc).await;

    stream.send(Message::Text("1".into())).await.unwrap();

    let data = tokio::time::timeout(Duration::from_millis(100), rx.recv())
        .await
        .expect("timeout waiting for DisconnectReason::TransportClose")
        .unwrap();

    assert_eq!(data, DisconnectReason::TransportClose);
}

#[tokio::test]
pub async fn multiple_http_polling() {
    let (svc, io) = create_server().await;
    let mut rx = attach_handler(&io, 1);
    let sid = create_polling_connection(&svc).await;

    // First request to flush the server buffer containing the open packet
    send_req(
        &svc,
        format!("transport=polling&sid={sid}"),
        http::Method::GET,
        None,
    )
    .await;

    let (_, _, data) = futures_util::future::join3(
        send_req(
            &svc,
            format!("transport=polling&sid={sid}"),
            http::Method::GET,
            None,
        ),
        send_req(
            &svc,
            format!("transport=polling&sid={sid}"),
            http::Method::GET,
            None,
        ),
        async move {
            tokio::time::timeout(Duration::from_millis(100), rx.recv())
                .await
                .expect(
                    "timeout waiting for DisconnectReason::DisconnectError::MultipleHttpPolling",
                )
                .unwrap()
        },
    )
    .await;

    assert_eq!(data, DisconnectReason::MultipleHttpPollingError);
}

#[tokio::test]
pub async fn polling_packet_parsing() {
    let (svc, io) = create_server().await;
    let mut rx = attach_handler(&io, 1);
    let sid = create_polling_connection(&svc).await;
    send_req(
        &svc,
        format!("transport=polling&sid={sid}"),
        http::Method::POST,
        Some("aizdunazidaubdiz".into()),
    )
    .await;

    let data = tokio::time::timeout(Duration::from_millis(100), rx.recv())
        .await
        .expect("timeout waiting for DisconnectReason::PacketParsingError")
        .unwrap();

    assert_eq!(data, DisconnectReason::PacketParsingError);
}

#[tokio::test]
pub async fn ws_packet_parsing() {
    let (svc, io) = create_server().await;
    let mut rx = attach_handler(&io, 1);
    let mut stream = create_ws_connection(&svc).await;
    stream
        .send(Message::Text("aizdunazidaubdiz".into()))
        .await
        .unwrap();

    let data = tokio::time::timeout(Duration::from_millis(100), rx.recv())
        .await
        .expect("timeout waiting for DisconnectReason::PacketParsingError")
        .unwrap();

    assert_eq!(data, DisconnectReason::PacketParsingError);
}

// Socket IO Disconnect Reason Tests

#[tokio::test]
pub async fn client_ns_disconnect() {
    let (svc, io) = create_server().await;
    let mut rx = attach_handler(&io, 1);
    let mut stream = create_ws_connection(&svc).await;

    stream.send(Message::Text("41".into())).await.unwrap();

    let data = tokio::time::timeout(Duration::from_millis(100), rx.recv())
        .await
        .expect("timeout waiting for DisconnectReason::ClientNSDisconnect")
        .unwrap();

    assert_eq!(data, DisconnectReason::ClientNSDisconnect);
}

#[tokio::test]
pub async fn server_ns_disconnect() {
    let (tx, mut rx) = mpsc::channel::<(DisconnectReason, Vec<Room>)>(1);
    let (svc, io) = create_server().await;

    io.ns("/", async move |socket: SocketRef, io: SocketIo| {
        socket.join("testRoom1");
        socket.join("testRoom2");
        socket.join("testRoom3");

        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let s = io.sockets().into_iter().next().unwrap();
            s.disconnect().unwrap();
        });

        socket.on_disconnect(async move |s: SocketRef, reason: DisconnectReason| {
            tx.try_send((reason, s.rooms())).unwrap();
        });
    });

    let _stream = create_ws_connection(&svc).await;

    let (disconnect_reason, mut rooms) =
        tokio::time::timeout(Duration::from_millis(100), rx.recv())
            .await
            .expect("timeout waiting for DisconnectReason::ServerNSDisconnect")
            .unwrap();

    assert_eq!(disconnect_reason, DisconnectReason::ServerNSDisconnect);

    // Sort the rooms to guarantee order for the assertion
    rooms.sort();
    assert_eq!(rooms, vec!["testRoom1", "testRoom2", "testRoom3"]);
}

#[tokio::test]
pub async fn server_ns_close() {
    let (tx, mut rx) = mpsc::channel::<DisconnectReason>(1);
    let (svc, io) = create_server().await;
    io.ns("/test", async move |socket: SocketRef, io: SocketIo| {
        socket.on_disconnect(async move |reason: DisconnectReason| tx.try_send(reason).unwrap());
        io.delete_ns("/test");
    });

    let mut ws = create_ws_connection(&svc).await;
    ws.send(Message::Text("40/test,{}".into())).await.unwrap();
    let data = tokio::time::timeout(Duration::from_millis(20), rx.recv())
        .await
        .expect("timeout waiting for DisconnectReason::ServerNSDisconnect")
        .unwrap();
    assert_eq!(data, DisconnectReason::ServerNSDisconnect);
}

/// Closing the connection disconnects the client from all its namespaces first.
#[tokio::test]
pub async fn server_close_connection() {
    let (svc, io) = create_server().await;
    let (tx, mut rx) = mpsc::channel::<(&'static str, DisconnectReason)>(2);
    for ns in ["/", "/test"] {
        let tx = tx.clone();
        io.ns(ns, async move |s: SocketRef| {
            s.on_disconnect(async move |r: DisconnectReason| tx.try_send((ns, r)).unwrap())
        });
    }

    let mut stream = create_ws_connection(&svc).await;
    stream
        .send(Message::Text("40/test,{}".into()))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(10)).await;

    let socket = io.sockets().into_iter().next().unwrap();
    socket.close_connection();
    wait_closed(&socket).await;

    let mut reasons = vec![rx.recv().await.unwrap(), rx.recv().await.unwrap()];
    reasons.sort_by_key(|(ns, _)| *ns);
    let reason = DisconnectReason::ServerNSDisconnect;
    assert_eq!(reasons, [("/", reason), ("/test", reason)]);
    assert!(io.sockets().is_empty());
    assert!(io.of("/test").unwrap().sockets().is_empty());

    // The client gets a disconnect packet for each namespace, then the engine.io close packet.
    let packets = read_until_close(&mut stream).await;
    let mut end = packets[packets.len() - 3..].to_vec();
    end[..2].sort();
    assert_eq!(end, ["41", "41/test,", "1"]);
}

/// A client may keep its connection open after being disconnected from all its namespaces.
#[tokio::test]
pub async fn server_close_connection_after_ns_disconnect() {
    let (svc, io) = create_server().await;
    let mut rx = attach_handler(&io, 2);
    let mut stream = create_ws_connection(&svc).await;

    let socket = io.sockets().into_iter().next().unwrap();
    socket.clone().disconnect().unwrap();
    let reason = rx.recv().await.unwrap();
    assert_eq!(reason, DisconnectReason::ServerNSDisconnect);

    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!socket.is_closed());

    socket.close_connection();
    wait_closed(&socket).await;
    // Calling it again on a closed connection does nothing.
    socket.close_connection();

    // The socket already left its namespace: there is nothing more to notify.
    let packets = read_until_close(&mut stream).await;
    assert_eq!(packets[packets.len() - 2..], ["41", "1"]);
    assert!(rx.try_recv().is_err());
}

/// Same as [`server_close_connection`] with a long-polling request in-flight.
#[tokio::test]
pub async fn server_close_connection_pending_poll() {
    let (svc, io) = create_server().await;
    let mut rx = attach_handler(&io, 1);
    let sid = create_polling_connection(&svc).await;
    let poll = || {
        let params = format!("transport=polling&sid={sid}");
        send_req(&svc, params, http::Method::GET, None)
    };

    // Flush the buffered socket.io open packet so the next poll will actually block.
    poll().await;
    let pending_poll = tokio::spawn({
        let (svc, sid) = (svc.clone(), sid.clone());
        async move {
            let params = format!("transport=polling&sid={sid}");
            send_req(&svc, params, http::Method::GET, None).await
        }
    });
    tokio::time::sleep(Duration::from_millis(10)).await;

    let socket = io.sockets().into_iter().next().unwrap();
    socket.close_connection();
    wait_closed(&socket).await;
    let reason = rx.recv().await.unwrap();
    assert_eq!(reason, DisconnectReason::ServerNSDisconnect);

    // The pending poll returns with the disconnect packet `41`: a pending poll only waits for
    // the next packet. The first char of the payload is stripped by `send_req`.
    let packets = tokio::time::timeout(Duration::from_millis(100), pending_poll)
        .await
        .expect("timeout waiting for the pending poll")
        .unwrap();
    assert_eq!(packets, "1");

    let res = poll().await;
    assert_eq!(res, "{\"code\":\"1\",\"message\":\"Session ID unknown\"}");
}

#[tokio::test]
pub async fn server_ws_closing() {
    let (svc, io) = create_server().await;
    let mut rx = attach_handler(&io, 100);

    let mut streams =
        futures_util::future::join_all((0..100).map(|_| create_ws_connection(&svc))).await;
    futures_util::future::join_all(streams.iter_mut().map(async |s| {
        s.next().await; // engine.io open packet
        s.next().await; // socket.io open packet
        s.next().await; // engine.io ping packet
    }))
    .await;

    tokio::time::timeout(Duration::from_millis(100), io.close())
        .await
        .expect("timeout waiting for server closing");
    let packets = futures_util::future::join_all(streams.iter_mut().map(async |s| {
        (s.next().await, s.next().await, s.next().await) // Closing packet / Closing WS msg / None
    }))
    .await;
    for packet in packets {
        assert!(matches!(packet.0.unwrap().unwrap(), Message::Text(_)));
        assert!(matches!(packet.1.unwrap().unwrap(), Message::Close(_)));
        assert!(packet.2.is_none());
    }
    assert_reasons(&mut rx, 100, DisconnectReason::ClosingServer).await;
}

/// Same as [`server_http_closing`] but with a long-polling request in-flight while the server closes
#[tokio::test]
pub async fn server_http_closing_pending_poll() {
    let (svc, io) = create_server().await;
    let mut rx = attach_handler(&io, 100);
    let sids =
        futures_util::future::join_all((0..100).map(|_| create_polling_connection(&svc))).await;

    // Flush the buffered socket.io open packet so the next poll will actually block.
    futures_util::future::join_all(sids.iter().map(|s| {
        send_req(
            &svc,
            format!("transport=polling&sid={s}"),
            http::Method::GET,
            None,
        )
    }))
    .await;

    // Start a long-polling request for each session. As the buffer is now empty, each request blocks
    // waiting for the next packet while holding the internal channel lock.
    let pending_polls = sids
        .iter()
        .map(|s| {
            let svc = svc.clone();
            let sid = s.clone();
            tokio::spawn(async move {
                send_req(
                    &svc,
                    format!("transport=polling&sid={sid}"),
                    http::Method::GET,
                    None,
                )
                .await
            })
        })
        .collect::<Vec<_>>();

    // Give the pending polls time to acquire the internal channel lock before closing.
    tokio::time::sleep(Duration::from_millis(10)).await;

    tokio::time::timeout(Duration::from_millis(100), io.close())
        .await
        .expect("timeout waiting for server closing");

    // The pending polls should return (with the close packet) rather than hang.
    // The engine.io close packet is `1`; its packet-type char is stripped by `send_req`.
    let packets = futures_util::future::join_all(pending_polls).await;
    for packet in packets {
        assert_eq!(packet.unwrap(), "");
    }
    assert_reasons(&mut rx, 100, DisconnectReason::ClosingServer).await;
}

#[tokio::test]
pub async fn server_http_closing() {
    let (svc, io) = create_server().await;
    let mut rx = attach_handler(&io, 100);
    let mut sids =
        futures_util::future::join_all((0..100).map(|_| create_polling_connection(&svc))).await;
    futures_util::future::join_all(sids.iter_mut().map(|s| {
        send_req(
            &svc,
            format!("transport=polling&sid={s}"),
            http::Method::GET,
            None,
        )
    }))
    .await;

    tokio::time::timeout(Duration::from_millis(20), io.close())
        .await
        .expect("timeout waiting for server closing");
    let packets = futures_util::future::join_all(sids.iter_mut().map(|s| {
        send_req(
            &svc,
            format!("transport=polling&sid={s}"),
            http::Method::GET,
            None,
        )
    }))
    .await;
    for packet in packets {
        assert_eq!(
            packet,
            "{\"code\":\"1\",\"message\":\"Session ID unknown\"}"
        );
    }
    assert_reasons(&mut rx, 100, DisconnectReason::ClosingServer).await;
}

/// The connect handler is spawned after the connection: the client can leave before the
/// registration of the disconnect handler, which must still be called.
#[tokio::test]
pub async fn disconnect_handler_registered_after_disconnection() {
    let (svc, io) = create_server().await;
    let (tx, mut rx) = mpsc::channel::<SocketRef>(1);
    io.ns("/", async move |s: SocketRef| tx.try_send(s).unwrap());

    let mut stream = create_ws_connection(&svc).await;
    let s = rx.try_recv().expect("the socket should be connected");
    stream.send(Message::Text("1".into())).await.unwrap();
    tokio::time::timeout(Duration::from_millis(100), async {
        while s.connected() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("timeout waiting for the disconnection");

    let (tx, mut rx) = mpsc::channel::<DisconnectReason>(1);
    s.on_disconnect(async move |r: DisconnectReason| tx.try_send(r).unwrap());

    let data = tokio::time::timeout(Duration::from_millis(100), rx.recv())
        .await
        .expect("timeout waiting for DisconnectReason::TransportClose")
        .unwrap();

    assert_eq!(data, DisconnectReason::TransportClose);
}

/// A disconnect handler registered in a connect middleware is called
/// when the socket leaves the namespace it was connected to.
#[tokio::test]
pub async fn disconnect_handler_in_middleware() {
    let (svc, io) = create_server().await;
    let (tx, mut rx) = mpsc::channel::<&'static str>(2);

    let middleware = {
        let tx = tx.clone();
        async move |s: SocketRef| {
            s.on_disconnect(async move || tx.try_send("disconnect").unwrap());
            Ok::<(), &'static str>(())
        }
    };
    let handler = async move || tx.try_send("connect").unwrap();
    io.ns("/", handler.with(middleware));

    let mut stream = create_ws_connection(&svc).await;
    assert_eq!(rx.try_recv(), Ok("connect"));

    stream.send(Message::Text("1".into())).await.unwrap();
    let event = tokio::time::timeout(Duration::from_millis(100), rx.recv())
        .await
        .expect("timeout waiting for the disconnect handler");
    assert_eq!(event, Some("disconnect"));
}

/// A socket rejected by a connect middleware never connected to the namespace:
/// its disconnect handler is not called.
#[tokio::test]
pub async fn disconnect_handler_in_rejecting_middleware() {
    let (svc, io) = create_server().await;
    let (tx, mut rx) = mpsc::channel::<&'static str>(2);

    let middleware = {
        let tx = tx.clone();
        async move |s: SocketRef| {
            s.on_disconnect(async move || tx.try_send("disconnect").unwrap());
            Err::<(), _>("rejected")
        }
    };
    let handler = async move || tx.try_send("connect").unwrap();
    io.ns("/", handler.with(middleware));

    let mut stream = create_ws_connection(&svc).await;
    stream.send(Message::Text("1".into())).await.unwrap();
    let event = tokio::time::timeout(Duration::from_millis(100), rx.recv()).await;
    assert!(!matches!(event, Ok(Some(_))), "unexpected call: {event:?}");
}
