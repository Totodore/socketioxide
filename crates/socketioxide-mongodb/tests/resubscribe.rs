//! The event stream of the driver is lost when it yields an error or when it ends.
//! The adapter must watch the events again to keep receiving them,
//! and discover the other nodes again.

use std::time::Duration;

use socketioxide::{SocketIo, adapter::Adapter};
use socketioxide_mongodb::MongoDbAdapterConfig;

mod fixture;

/// A node only waits 50ms for the responses of the other nodes.
fn config() -> MongoDbAdapterConfig {
    MongoDbAdapterConfig::default().with_request_timeout(Duration::from_millis(50))
}

/// No regular heartbeat is emitted during the test (10s interval) and a node is pruned
/// 300ms after its last heartbeat: only an answer to an initial heartbeat makes a node visible.
fn pruning_config() -> MongoDbAdapterConfig {
    MongoDbAdapterConfig::default().with_hb_timeout(Duration::from_millis(300))
}

async fn socket_count(io: &SocketIo<impl Adapter>) -> usize {
    io.fetch_sockets().await.unwrap().len()
}

/// Poll until `io` sees the sockets of both nodes.
async fn wait_both_sockets(io: &SocketIo<impl Adapter>) {
    tokio::time::timeout(Duration::from_secs(3), async {
        while socket_count(io).await != 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the node should see the sockets of the other node again");
}

/// Two nodes with one socket each and a handle to the driver of the first one.
macro_rules! spawn_nodes {
    ($config:expr, $io1:ident, $io2:ident, $driver1:ident) => {
        let ([$io1, $io2], [$driver1, _]) = fixture::spawn_servers_with_handles::<2>($config);
        $io1.ns("/", async || ()).await.unwrap();
        $io2.ns("/", async || ()).await.unwrap();
        let _sock1 = $io1.new_dummy_sock("/", ()).await;
        let _sock2 = $io2.new_dummy_sock("/", ()).await;
        assert_eq!(socket_count(&$io1).await, 2);
    };
}

#[tokio::test]
async fn events_are_received_again_after_a_stream_error() {
    spawn_nodes!(config(), io1, io2, driver1);
    driver1.fail_streams();
    wait_both_sockets(&io1).await;
}

#[tokio::test]
async fn events_are_received_again_after_the_end_of_the_stream() {
    spawn_nodes!(config(), io1, io2, driver1);
    driver1.end_streams();
    wait_both_sockets(&io1).await;
}

#[tokio::test]
async fn nodes_are_discovered_again_after_a_stream_error() {
    spawn_nodes!(pruning_config(), io1, io2, driver1);

    // The nodes heard nothing from each other for longer than the heartbeat timeout.
    tokio::time::sleep(Duration::from_millis(350)).await;
    assert_eq!(socket_count(&io1).await, 1);

    driver1.fail_streams();
    wait_both_sockets(&io1).await;
}

#[tokio::test]
async fn watch_is_retried_until_it_succeeds() {
    spawn_nodes!(config(), io1, io2, driver1);
    driver1.fail_watch(true);
    driver1.fail_streams();
    // Long enough for the first attempts to fail: the responses of the other node are lost.
    tokio::time::sleep(Duration::from_millis(350)).await;
    assert_eq!(socket_count(&io1).await, 1);

    driver1.fail_watch(false);
    wait_both_sockets(&io1).await;
}
