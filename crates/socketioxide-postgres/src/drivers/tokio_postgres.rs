use std::{
    sync::{Arc, RwLock},
    time::Duration,
};

use futures_util::{StreamExt, sink, stream};
use tokio::sync::mpsc;
use tokio_postgres::{AsyncMessage, Client, Config, Socket, tls::MakeTlsConnect};

use socketioxide_core::adapter::remote::stream::ChanStream;

use super::{Driver, INIT_LOCK_KEY};

pub use tokio_postgres as tokio_postgres_client;

type Listeners = Vec<(String, mpsc::Sender<tokio_postgres::Notification>)>;

const LISTENER_QUEUE_SIZE: usize = 255;

/// A [`Driver`] implementation using the [`tokio_postgres`] PostgreSQL client.
///
/// It drives the client connection to extract notifications from the PostgreSQL server.
///
/// <div class="warning">
///     This driver uses a single connection and never connects again to PostgreSQL.
///     If the connection is lost, the node can no longer communicate with the other nodes
///     until the process is restarted. Use the <code>sqlx</code> driver if you need the node
///     to recover from an outage of PostgreSQL.
/// </div>
#[derive(Debug, Clone)]
pub struct TokioPostgresDriver {
    client: Arc<Client>,
    listeners: Arc<RwLock<Listeners>>,
}

async fn dispatch_notifs(
    listeners: Arc<RwLock<Listeners>>,
    msg: AsyncMessage,
) -> Result<Arc<RwLock<Listeners>>, tokio_postgres::Error> {
    let AsyncMessage::Notification(notif) = msg else {
        return Ok(listeners);
    };

    tracing::trace!(
        chan = notif.channel(),
        "dispatching postgres notification to listeners"
    );

    if let Some((_, tx)) = listeners
        .read()
        .unwrap()
        .iter()
        .find(|(chan, _)| chan == notif.channel())
    {
        if let Err(e) = tx.try_send(notif) {
            tracing::warn!(%e, "failed to send notification");
        }
    } else {
        tracing::debug!(chan = notif.channel(), "no listener for channel");
    }

    Ok(listeners)
}

fn remove_listeners(listeners: &mut Listeners, channels: &[&str]) {
    listeners.retain(|(chan, _)| !channels.contains(&chan.as_str()));
}

fn unlisten_query(channels: &[&str]) -> String {
    channels
        .iter()
        .map(|chan| format!(r#"UNLISTEN "{chan}";"#))
        .collect()
}

impl TokioPostgresDriver {
    /// Connects to the PostgreSQL server using the provided configuration and TLS settings
    /// with [`Config::connect`].
    ///
    /// The resulting connection is driven inside the driver to be
    /// able to receive notifications and dispatch them to the appropriate listeners.
    pub async fn new<T>(config: Config, tls: T) -> Result<Self, tokio_postgres::Error>
    where
        T: MakeTlsConnect<Socket> + Send + Sync + 'static,
        <T as MakeTlsConnect<Socket>>::Stream: Send,
    {
        let (client, mut conn) = config.connect(tls).await?;

        let listeners = Arc::new(RwLock::new(Vec::new()));
        let stream = stream::poll_fn(move |cx| conn.poll_message(cx));
        let sink = sink::unfold(listeners.clone(), dispatch_notifs);
        let conn_listeners = listeners.clone();
        tokio::spawn(async move {
            match stream.forward(sink).await {
                Ok(()) => tracing::debug!("postgres connection closed"),
                Err(err) => tracing::error!(%err, "postgres connection lost"),
            }
            // End the notification streams: the adapters know that their subscription is lost.
            conn_listeners.write().unwrap().clear();
        });

        let driver = TokioPostgresDriver {
            client: Arc::new(client),
            listeners,
        };

        Ok(driver)
    }
}

impl Driver for TokioPostgresDriver {
    type Error = tokio_postgres::Error;
    type Notification = tokio_postgres::Notification;
    type NotificationStream = ChanStream<Self::Notification>;

    async fn init(&self, table: &str) -> Result<(), Self::Error> {
        // syslock to avoid concurrent CREATE TABLE issues when starting
        // multiple node at the same time.
        let st = format!(
            r#"BEGIN;
            SELECT pg_advisory_xact_lock({INIT_LOCK_KEY});
            CREATE TABLE IF NOT EXISTS "{table}" (
                id BIGSERIAL UNIQUE,
                created_at TIMESTAMPTZ DEFAULT NOW(),
                payload BYTEA
            );
            COMMIT;"#
        );

        self.client.batch_execute(&st).await?;

        Ok(())
    }

    async fn listen(&self, channels: &[&str]) -> Result<Self::NotificationStream, Self::Error> {
        let (tx, rx) = mpsc::channel(LISTENER_QUEUE_SIZE);

        {
            let mut listeners = self.listeners.write().unwrap();
            // remove channels before adding them back to avoid potential duplicates.
            remove_listeners(&mut listeners, channels);
            for channel in channels {
                listeners.push((channel.to_string(), tx.clone()));
            }
        }

        let query: String = channels
            .iter()
            .map(|chan| format!(r#"LISTEN "{chan}";"#))
            .collect();

        if let Err(err) = self.client.batch_execute(&query).await {
            // rollback the channel insertion into the listener map.
            remove_listeners(&mut self.listeners.write().unwrap(), channels);
            return Err(err);
        }

        Ok(ChanStream::new(rx))
    }

    async fn notify(&self, channel: &str, message: &str) -> Result<(), Self::Error> {
        self.client
            .execute("SELECT pg_notify($1, $2)", &[&channel, &message])
            .await?;

        Ok(())
    }

    async fn push_attachment(&self, table: &str, attachment: &[u8]) -> Result<i64, Self::Error> {
        let query = format!("INSERT INTO \"{table}\" (payload) VALUES ($1) RETURNING id");
        self.client.query_one_scalar(&query, &[&attachment]).await
    }

    async fn get_attachment(&self, table: &str, id: i64) -> Result<Vec<u8>, Self::Error> {
        let query = format!("SELECT payload FROM \"{table}\" WHERE id = $1");
        self.client.query_one_scalar(&query, &[&id]).await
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

        let affected = self.client.execute(&query, &[]).await?;
        tracing::debug!(affected, "pruned attachments");

        Ok(())
    }

    async fn close(&self, channels: &[&str]) -> Result<(), Self::Error> {
        remove_listeners(&mut self.listeners.write().unwrap(), channels);
        // The connection is shared between all the adapters: `UNLISTEN *` would also
        // stop the notifications of the other namespaces.
        self.client.batch_execute(&unlisten_query(channels)).await
    }
}

impl super::Notification for tokio_postgres::Notification {
    fn channel(&self) -> &str {
        tokio_postgres::Notification::channel(self)
    }

    fn payload(&self) -> &str {
        tokio_postgres::Notification::payload(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unlisten_query_only_targets_the_channels() {
        assert_eq!(unlisten_query(&["a", "b"]), r#"UNLISTEN "a";UNLISTEN "b";"#);
    }

    #[test]
    fn remove_listeners_only_removes_the_channels() {
        let (tx, _rx) = mpsc::channel(1);
        let mut listeners: Listeners = ["a", "b", "c"]
            .into_iter()
            .map(|chan| (chan.to_string(), tx.clone()))
            .collect();

        remove_listeners(&mut listeners, &["a", "c"]);

        assert_eq!(listeners.len(), 1);
        assert_eq!(listeners[0].0, "b");
    }
}
