//! Utilities to test the behavior of the adapters with a failing MongoDB backend.

use std::time::Duration;

use socketioxide::{
    adapter::Adapter,
    extract::{AckSender, Data, SocketRef},
};
use socketioxide_mongodb::drivers::mongodb::mongodb_client::{Client, bson::doc};

const URI: &str = "mongodb://127.0.0.1:27017/?replicaSet=rs0&directConnection=true";

/// The [`handler`](crate::handler) with an additional `backend_outage` event
/// to simulate an outage of MongoDB.
pub async fn handler<A: Adapter>(s: SocketRef<A>) {
    s.on("backend_outage", outage);
    crate::handler(s).await;
}

/// Simulate an outage of MongoDB for the given duration in milliseconds: the only member
/// of the replica set steps down, there is no primary to write to until it is elected again.
/// All the nodes are affected, they share the same replica set.
async fn outage<A: Adapter>(Data(duration): Data<u64>, ack: AckSender<A>) {
    let admin = Client::with_uri_str(URI).await.unwrap().database("admin");

    let secs = duration.div_ceil(1000) as i64;
    admin
        .run_command(doc! { "replSetStepDown": secs, "force": true })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(duration)).await;

    // Wait for the member to be elected again.
    loop {
        let hello = admin.run_command(doc! { "hello": 1 }).await.unwrap();
        if hello.get_bool("isWritablePrimary").unwrap_or(false) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    ack.send(&()).unwrap();
}
