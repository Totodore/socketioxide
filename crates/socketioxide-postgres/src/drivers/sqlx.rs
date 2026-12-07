use std::time::Duration;

use futures_core::stream::BoxStream;
use futures_util::stream;
use sqlx::{
    AssertSqlSafe, PgPool,
    postgres::{PgListener, PgNotification},
};

use super::{Driver, INIT_LOCK_KEY};

pub use sqlx as sqlx_client;

/// A [`Driver`] implementation using the [`sqlx`] PostgreSQL client.
///
/// It uses [`PgListener`] for LISTEN/NOTIFY and [`PgPool`] for queries.
#[derive(Debug, Clone)]
pub struct SqlxDriver {
    client: PgPool,
}

impl SqlxDriver {
    /// Create a new SqlxDriver instance.
    pub fn new(client: PgPool) -> Self {
        Self { client }
    }
}

impl Driver for SqlxDriver {
    type Error = sqlx::Error;
    type Notification = PgNotification;
    type NotificationStream = BoxStream<'static, Self::Notification>;

    async fn init(&self, table: &str) -> Result<(), Self::Error> {
        let mut tx = self.client.begin().await?;

        // syslock to avoid concurrent CREATE TABLE issues when starting
        // multiple node at the same time.
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(INIT_LOCK_KEY)
            .execute(&mut *tx)
            .await?;

        sqlx::query(AssertSqlSafe(format!(
            r#"CREATE TABLE IF NOT EXISTS "{table}" (
                id BIGSERIAL UNIQUE,
                created_at TIMESTAMPTZ DEFAULT NOW(),
                payload BYTEA
        )"#,
        )))
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;

        Ok(())
    }

    async fn listen(&self, channels: &[&str]) -> Result<Self::NotificationStream, Self::Error> {
        let mut listener = PgListener::connect_with(&self.client).await?;
        // The listener must not reconnect by itself: the adapter has to know
        // that notifications were lost, it subscribes again when the stream ends.
        listener.eager_reconnect(false);
        listener.listen_all(channels.iter().copied()).await?;

        let stream = stream::unfold(listener, |mut listener| async move {
            match listener.try_recv().await {
                Ok(Some(notif)) => Some((notif, listener)),
                Ok(None) => {
                    tracing::warn!("sqlx listener connection lost, closing notification stream");
                    None
                }
                Err(err) => {
                    tracing::warn!(%err, "sqlx listener failed, closing notification stream");
                    None
                }
            }
        });

        Ok(Box::pin(stream))
    }

    async fn notify(&self, channel: &str, message: &str) -> Result<(), Self::Error> {
        sqlx::query("SELECT pg_notify($1, $2)")
            .bind(channel)
            .bind(message)
            .execute(&self.client)
            .await?;
        Ok(())
    }

    async fn push_attachment(&self, table: &str, attachment: &[u8]) -> Result<i64, Self::Error> {
        let query = format!("INSERT INTO \"{table}\" (payload) VALUES ($1) RETURNING id");

        let id: i64 = sqlx::query_scalar(AssertSqlSafe(query))
            .bind(attachment)
            .fetch_one(&self.client)
            .await?;

        Ok(id)
    }

    async fn get_attachment(&self, table: &str, id: i64) -> Result<Vec<u8>, Self::Error> {
        let query = format!("SELECT payload FROM \"{table}\" WHERE id = $1");

        let attachment: Vec<u8> = sqlx::query_scalar(AssertSqlSafe(query))
            .bind(id)
            .fetch_one(&self.client)
            .await?;

        Ok(attachment)
    }

    async fn cleanup_attachments(
        &self,
        table: &str,
        interval: Duration,
    ) -> Result<(), Self::Error> {
        let query = format!(
            "DELETE FROM \"{table}\" WHERE created_at < now() - interval '{} milliseconds'",
            interval.as_millis()
        );

        let affected = sqlx::query(AssertSqlSafe(query))
            .execute(&self.client)
            .await?
            .rows_affected();

        tracing::debug!(affected, "pruned attachments");

        Ok(())
    }

    async fn close(&self, _channels: &[&str]) -> Result<(), Self::Error> {
        // PgListener will automatically unlisten channel when being dropped
        Ok(())
    }
}

impl super::Notification for PgNotification {
    fn channel(&self) -> &str {
        PgNotification::channel(self)
    }

    fn payload(&self) -> &str {
        PgNotification::payload(self)
    }
}
