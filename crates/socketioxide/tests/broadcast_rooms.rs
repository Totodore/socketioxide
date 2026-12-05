//! Tests for the rooms and the operators selecting sockets from them:
//! * A socket in several of the targeted rooms must be selected only once.
//! * The rooms of a socket are removed when it leaves its namespace: they must not change
//!   afterwards, whether through the socket or through the operators.

mod fixture;

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use engineioxide::Packet;
use futures_util::SinkExt;
use socketioxide::{SocketIo, extract::SocketRef, handler::ConnectHandler, socket::Sid};
use socketioxide_core::adapter::Room;
use tokio::sync::{Notify, mpsc};
use tokio_tungstenite::tungstenite::Message;

use fixture::{create_server, create_ws_connection};

const TIMEOUT: Duration = Duration::from_millis(100);

/// Register a connect handler which joins the `origin` room and gives its socket to the test.
fn attach_handler(io: &SocketIo) -> mpsc::UnboundedReceiver<SocketRef> {
    let (tx, rx) = mpsc::unbounded_channel();
    io.ns("/", async move |s: SocketRef| {
        s.join("origin");
        tx.send(s).ok();
    });
    rx
}

async fn recv<T>(rx: &mut mpsc::UnboundedReceiver<T>) -> T {
    let value = tokio::time::timeout(TIMEOUT, rx.recv()).await;
    value.expect("timeout").expect("channel closed")
}

/// Wait for the socket to be in its namespace or not.
async fn wait_for_socket(io: &SocketIo, sid: Sid, present: bool) {
    let wait = async {
        while io.get_socket(sid).is_some() != present {
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(TIMEOUT, wait).await.expect("timeout");
}

fn rooms(socket: &SocketRef) -> Vec<Room> {
    let mut rooms = socket.rooms();
    rooms.sort();
    rooms
}

/// Join a room with each of the three ways the operators select the sockets whose rooms are
/// changed: a socket by its id, the sockets of the `origin` room and the sockets of the
/// namespace. The joined room has the name of the selection.
async fn join_with_each_operator(io: &SocketIo, socket: &SocketRef) {
    socket.local().join("single").await.unwrap();
    io.within("origin").join("room").await.unwrap();
    io.clone().join("namespace").await.unwrap();
}

#[tokio::test]
async fn emit_to_overlapping_rooms_is_received_once() {
    let (_svc, io) = SocketIo::new_svc();
    io.ns("/", async |s: SocketRef| s.join(["room1", "room2"]));
    let (_stx, mut srx) = io.new_dummy_sock("/", ()).await;
    assert!(matches!(srx.recv().await, Some(Packet::Message(_)))); // connect packet

    io.to(["room1", "room2"]).emit("event", &1).await.unwrap();

    let msg = tokio::time::timeout(TIMEOUT, srx.recv()).await.unwrap();
    assert!(matches!(msg, Some(Packet::Message(m)) if m.contains("event")));
    tokio::time::timeout(TIMEOUT, srx.recv())
        .await
        .expect_err("the event should be received once");
}

#[tokio::test]
async fn sockets_of_overlapping_rooms_are_listed_once() {
    let (_svc, io) = SocketIo::new_svc();
    io.ns("/", async |s: SocketRef| s.join(["room1", "room2"]));
    let (_stx, _srx) = io.new_dummy_sock("/", ()).await;

    assert_eq!(io.to(["room1", "room2"]).sockets().len(), 1);
}

/// The ack stream expects as many acks as selected sockets: it would wait for a second one.
#[tokio::test]
async fn emit_with_ack_to_overlapping_rooms_expects_one_ack() {
    let (_svc, io) = SocketIo::new_svc();
    let (tx, mut rx) = mpsc::channel::<()>(1);
    io.ns("/", async move |s: SocketRef| {
        s.join(["room1", "room2"]);
        tx.try_send(()).unwrap();
    });
    let (_stx, _srx) = io.new_dummy_sock("/", ()).await;
    rx.recv().await.unwrap();

    let stream = io
        .to(["room1", "room2"])
        .timeout(TIMEOUT)
        .emit_with_ack::<_, ()>("event", &1)
        .await
        .unwrap();
    use futures_util::StreamExt;
    let results: Vec<_> = stream.collect().await;
    assert_eq!(results.len(), 1);
}

#[tokio::test]
async fn operators_change_the_rooms_of_a_connected_socket() {
    let (_svc, io) = SocketIo::new_svc();
    let mut sockets = attach_handler(&io);
    let _sock = io.new_dummy_sock("/", ()).await;
    let socket = recv(&mut sockets).await;

    join_with_each_operator(&io, &socket).await;
    assert_eq!(rooms(&socket), ["namespace", "origin", "room", "single"]);
}

/// The rooms of a socket are removed once, when it is removed from its namespace:
/// nothing would remove the rooms the operators add to it afterwards.
#[tokio::test]
async fn operators_ignore_a_removed_socket() {
    let (_svc, io) = SocketIo::new_svc();
    let mut sockets = attach_handler(&io);
    let _sock = io.new_dummy_sock("/", ()).await;
    let socket = recv(&mut sockets).await;
    let _other_sock = io.new_dummy_sock("/", ()).await;
    let other = recv(&mut sockets).await;

    socket.clone().disconnect().unwrap();
    wait_for_socket(&io, socket.id, false).await;

    join_with_each_operator(&io, &socket).await;
    assert!(rooms(&socket).is_empty());
    // The other socket is selected from its room and from the namespace.
    assert_eq!(rooms(&other), ["namespace", "origin", "room"]);
}

/// A socket stays in its namespace until the end of its disconnect handler. Its rooms are
/// still there: it cannot change them itself, and the ones the operators add to it meanwhile
/// are removed with the others.
#[tokio::test]
async fn rooms_in_the_disconnect_handler() {
    let (_svc, io) = SocketIo::new_svc();
    let mut sockets = attach_handler(&io);
    let _sock = io.new_dummy_sock("/", ()).await;
    let socket = recv(&mut sockets).await;

    let (tx, mut rx) = mpsc::unbounded_channel();
    let release = Arc::new(Notify::new());
    socket.on_disconnect({
        let release = release.clone();
        async move |s: SocketRef| {
            s.leave_all();
            s.join("own");
            tx.send(s.rooms()).ok();
            release.notified().await;
        }
    });

    socket.clone().disconnect().unwrap();
    assert_eq!(recv(&mut rx).await, ["origin"]);
    join_with_each_operator(&io, &socket).await;
    assert_eq!(rooms(&socket), ["namespace", "origin", "room", "single"]);

    release.notify_one();
    wait_for_socket(&io, socket.id, false).await;
    assert!(rooms(&socket).is_empty());
}

/// A socket in its connect middlewares can change its rooms, without being in its namespace
/// yet. If it is rejected, its rooms are removed, with the ones the operators added to it,
/// and it cannot join another one.
#[tokio::test]
async fn rooms_in_a_rejected_middleware() {
    let (_svc, io) = SocketIo::new_svc();
    let (tx, mut sockets) = mpsc::unbounded_channel();
    let release = Arc::new(Notify::new());
    let middleware = {
        let release = release.clone();
        async move |s: SocketRef| {
            s.join(["origin", "own"]);
            s.leave("own");
            tx.send(s).ok();
            release.notified().await;
            Err::<(), _>("rejected")
        }
    };
    io.ns("/", { async || () }.with(middleware));
    let (_stx, mut srx) = io.new_dummy_sock("/", ()).await;
    let socket = recv(&mut sockets).await;

    join_with_each_operator(&io, &socket).await;
    // It is only found in its room: it is not in the namespace yet.
    assert_eq!(rooms(&socket), ["origin", "room"]);

    release.notify_one();
    let msg = tokio::time::timeout(TIMEOUT, srx.recv()).await.unwrap();
    assert!(matches!(msg, Some(Packet::Message(m)) if m.starts_with('4'))); // connect error
    assert!(rooms(&socket).is_empty());

    socket.join("own");
    join_with_each_operator(&io, &socket).await;
    assert!(rooms(&socket).is_empty());
}

/// The rooms are stored by socket id, and a client joining a namespace again on the same
/// connection gets a new socket with the same id: the rooms of this socket must not be
/// changed by the rejected one.
#[tokio::test]
async fn rejected_socket_cannot_change_the_rooms_of_its_successor() {
    let (svc, io) = create_server().await;
    let (tx, mut sockets) = mpsc::unbounded_channel();
    let rejected = Arc::new(AtomicBool::new(false));
    // The first connection is rejected.
    let middleware = async move |s: SocketRef| {
        s.join("origin");
        tx.send(s).ok();
        match rejected.swap(true, Ordering::SeqCst) {
            false => Err("rejected"),
            true => Ok(()),
        }
    };
    io.ns("/", { async || () }.with(middleware));

    let mut ws = create_ws_connection(&svc).await;
    let rejected = recv(&mut sockets).await;
    ws.send(Message::text("40{}")).await.unwrap();
    let successor = recv(&mut sockets).await;
    wait_for_socket(&io, successor.id, true).await;
    assert_eq!(rejected.id, successor.id);

    rejected.join("own");
    rejected.leave("origin");
    rejected.leave_all();
    assert_eq!(rooms(&successor), ["origin"]);
}

/// Same as above, with a socket which left its namespace.
#[tokio::test]
async fn disconnected_socket_cannot_change_the_rooms_of_its_successor() {
    let (svc, io) = create_server().await;
    let mut sockets = attach_handler(&io);

    let mut ws = create_ws_connection(&svc).await;
    let disconnected = recv(&mut sockets).await;
    ws.send(Message::text("41")).await.unwrap();
    wait_for_socket(&io, disconnected.id, false).await;

    // Its rooms are removed and it cannot join another one.
    disconnected.join("own");
    assert!(rooms(&disconnected).is_empty());

    ws.send(Message::text("40{}")).await.unwrap();
    let successor = recv(&mut sockets).await;
    assert_eq!(disconnected.id, successor.id);

    disconnected.join("own");
    disconnected.leave("origin");
    disconnected.leave_all();
    assert_eq!(rooms(&successor), ["origin"]);
}
