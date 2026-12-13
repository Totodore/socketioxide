//! Utilities to test the behavior of the adapters with a failing PostgreSQL backend.

use std::time::Duration;

use socketioxide::{
    adapter::Adapter,
    extract::{AckSender, Data, SocketRef},
};
use socketioxide_postgres::drivers::sqlx::sqlx_client::{Connection, PgConnection, query};

/// The `postgres` maintenance database: it stays available during the outage.
const ADMIN_URL: &str = "postgres://socketio:socketio@localhost:5432/postgres";

/// The [`handler`](crate::handler) with an additional `backend_outage` event
/// to simulate an outage of PostgreSQL.
pub async fn handler<A: Adapter>(s: SocketRef<A>) {
    s.on("backend_outage", outage);
    crate::handler(s).await;
}

/// Simulate an outage of PostgreSQL for the given duration in milliseconds: every connection
/// to the `socketio` database is closed and the new ones are refused. All the nodes are
/// affected, they share the same database.
async fn outage<A: Adapter>(Data(duration): Data<u64>, ack: AckSender<A>) {
    let mut admin = PgConnection::connect(ADMIN_URL).await.unwrap();

    query("ALTER DATABASE socketio ALLOW_CONNECTIONS false")
        .execute(&mut admin)
        .await
        .unwrap();
    let terminated =
        query("SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = 'socketio'")
            .execute(&mut admin)
            .await;

    tokio::time::sleep(Duration::from_millis(duration)).await;

    // The database must accept connections again whatever happened before:
    // every other postgres test would fail otherwise.
    query("ALTER DATABASE socketio ALLOW_CONNECTIONS true")
        .execute(&mut admin)
        .await
        .unwrap();
    terminated.unwrap();
    ack.send(&()).unwrap();
}
