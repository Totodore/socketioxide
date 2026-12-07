//! The driver ends its notification stream when it loses its subscription.
//! The adapter must subscribe again to keep receiving the notifications.

use std::time::Duration;

use socketioxide::{SocketIo, adapter::Adapter};
use socketioxide_postgres::PostgresAdapterConfig;

mod fixture;

/// A node only waits 50ms for the responses of the other nodes.
fn config() -> PostgresAdapterConfig {
    PostgresAdapterConfig::default().with_request_timeout(Duration::from_millis(50))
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

#[tokio::test]
async fn notifications_are_received_again_after_resubscription() {
    let ([io1, io2], [driver1, _]) = fixture::spawn_servers_with_handles::<2>(config());
    io1.ns("/", async || ()).await.unwrap();
    io2.ns("/", async || ()).await.unwrap();
    let _sock1 = io1.new_dummy_sock("/", ()).await;
    let _sock2 = io2.new_dummy_sock("/", ()).await;
    assert_eq!(socket_count(&io1).await, 2);

    driver1.lose_subscription();
    wait_both_sockets(&io1).await;
}

#[tokio::test]
async fn resubscription_is_retried_until_it_succeeds() {
    let ([io1, io2], [driver1, _]) = fixture::spawn_servers_with_handles::<2>(config());
    io1.ns("/", async || ()).await.unwrap();
    io2.ns("/", async || ()).await.unwrap();
    let _sock1 = io1.new_dummy_sock("/", ()).await;
    let _sock2 = io2.new_dummy_sock("/", ()).await;
    assert_eq!(socket_count(&io1).await, 2);

    driver1.fail_listen(true);
    driver1.lose_subscription();
    // Long enough for the first attempts to fail: the responses of the other node are lost.
    tokio::time::sleep(Duration::from_millis(350)).await;
    assert_eq!(socket_count(&io1).await, 1);

    driver1.fail_listen(false);
    wait_both_sockets(&io1).await;
}
