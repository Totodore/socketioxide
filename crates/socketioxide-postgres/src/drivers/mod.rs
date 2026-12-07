//! Drivers are an abstraction over the PostgreSQL LISTEN/NOTIFY backend used by the adapter.
//! You can use the provided implementation or implement your own.

use std::time::Duration;

use futures_core::Stream;

/// A driver implementation for the [`sqlx`](https://docs.rs/sqlx) PostgreSQL backend.
#[cfg(feature = "sqlx")]
pub mod sqlx;

/// A driver implementation for the [`tokio-postgres`](https://docs.rs/tokio-postgres)
/// PostgreSQL backend.
#[cfg(feature = "tokio-postgres")]
pub mod tokio_postgres;

/// Fixed, application-wide 64-bit key for the transaction-scoped advisory lock
/// taken around `CREATE TABLE IF NOT EXISTS` in every driver's [`Driver::init`].
#[cfg(any(feature = "sqlx", feature = "tokio-postgres"))]
pub(crate) const INIT_LOCK_KEY: i64 = 0x5_0C10_01DE;

/// The driver trait can be used to support different LISTEN/NOTIFY backends.
/// It must share handlers/connection between its clones.
pub trait Driver: Clone + Send + Sync + 'static {
    /// The error type returned by the driver.
    type Error: std::error::Error + Send + 'static;
    /// The notification type yielded by the notification stream.
    type Notification: Notification;
    /// The stream of notifications returned by [`Driver::listen`].
    type NotificationStream: Stream<Item = Self::Notification> + Send;

    /// Initialize the driver. This is called once when the adapter is created.
    /// It should create the necessary tables or schema if needed.
    fn init(&self, table: &str) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Subscribe to the given NOTIFY channels and return a stream of notifications.
    ///
    /// The stream must end when the subscription is lost, for instance when the connection
    /// used to listen is closed. The driver must not subscribe again by itself behind the
    /// same stream: the notifications sent in the meantime are lost and the adapter has to
    /// know it. When the stream ends, the adapter calls this method again with the same
    /// channels until it succeeds, and then discovers the other nodes again.
    fn listen(
        &self,
        channels: &[&str],
    ) -> impl Future<Output = Result<Self::NotificationStream, Self::Error>> + Send;

    /// Send a NOTIFY message on the given channel with the given payload.
    fn notify(
        &self,
        channel: &str,
        message: &str,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Push an attachment when deferring a NOTIFY message to the attachment table.
    fn push_attachment(
        &self,
        table: &str,
        attachment: &[u8],
    ) -> impl Future<Output = Result<i64, Self::Error>> + Send;

    /// Get an attachment from the attachment table.
    fn get_attachment(
        &self,
        table: &str,
        id: i64,
    ) -> impl Future<Output = Result<Vec<u8>, Self::Error>> + Send;

    /// Cleanup attachments older than a certain timestamp.
    fn cleanup_attachments(
        &self,
        table: &str,
        interval: Duration,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Stop listening to the given channels.
    ///
    /// A driver can be shared between several adapters: this
    /// must not affect the channels listened to by the other ones.
    fn close(&self, channels: &[&str]) -> impl Future<Output = Result<(), Self::Error>> + Send;
}

/// A trait representing a PostgreSQL NOTIFY notification.
pub trait Notification: Send + 'static {
    /// The channel name on which the notification was received.
    fn channel(&self) -> &str;
    /// The payload of the notification.
    fn payload(&self) -> &str;
}
