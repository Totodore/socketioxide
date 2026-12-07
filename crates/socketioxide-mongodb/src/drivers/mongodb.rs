use std::task::{Poll, ready};

use crate::MessageExpirationStrategy;

use super::{Driver, Item};
use futures_core::Stream;
use mongodb::{
    change_stream::{
        ChangeStream,
        event::{ChangeStreamEvent, OperationType},
    },
    error::ErrorKind,
};
use socketioxide_core::Uid;

pub use mongodb as mongodb_client;

/// A driver implementation for the [mongodb](docs.rs/mongodb) change stream backend.
#[derive(Debug, Clone)]
pub struct MongoDbDriver {
    collec: mongodb::Collection<Item>,
}

impl MongoDbDriver {
    /// Create a new [`MongoDbDriver`] with a connection to a [`mongodb`] database,
    /// a collection and an eviction strategy.
    pub async fn new(
        db: mongodb::Database,
        collection: &str,
        eviction_strategy: &MessageExpirationStrategy,
    ) -> Result<Self, mongodb::error::Error> {
        let collec = match eviction_strategy {
            MessageExpirationStrategy::CappedCollection(size) => {
                tracing::debug!(
                    ?size,
                    "configuring capped collection as an expiration strategy"
                );
                db.create_collection(collection)
                    .capped(true)
                    .size(*size)
                    .await?;
                db.collection(collection)
            }
            #[cfg(feature = "ttl-index")]
            MessageExpirationStrategy::TtlIndex(ttl) => {
                tracing::debug!(?ttl, "configuring ttl index as an expiration strategy");
                let options = mongodb::options::IndexOptions::builder()
                    .expire_after(*ttl)
                    .background(true)
                    .build();
                let index = mongodb::IndexModel::builder()
                    .keys(mongodb::bson::doc! { "createdAt": 1 })
                    .options(options)
                    .build();

                let collec = db.collection(collection);
                collec.create_index(index).await?;
                collec
            }
        };
        Ok(Self { collec })
    }
}

pin_project_lite::pin_project! {
    /// The stream of document insertion returned by the mongodb change stream.
    pub struct EvStream {
        #[pin]
        stream: ChangeStream<ChangeStreamEvent<Item>>,
    }
}
impl Stream for EvStream {
    type Item = Result<Item, mongodb::error::Error>;

    fn poll_next(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Option<Self::Item>> {
        let mut stream = self.project().stream;
        match ready!(stream.as_mut().poll_next(cx)) {
            Some(Ok(ChangeStreamEvent {
                full_document: Some(doc),
                operation_type: OperationType::Insert,
                ..
            })) => Poll::Ready(Some(Ok(doc))),
            // Not an insertion: poll the next event.
            Some(Ok(_)) => {
                cx.waker().wake_by_ref();
                Poll::Pending
            }
            // The change stream is still usable, only this event is skipped. Yielding
            // the error would make the adapter drop the stream and watch again.
            Some(Err(err)) if matches!(*err.kind, ErrorKind::BsonDeserialization(_)) => {
                tracing::warn!(%err, "could not decode change stream event, skipping it");
                cx.waker().wake_by_ref();
                Poll::Pending
            }
            // The client already tried to resume the change stream: it is lost.
            Some(Err(err)) => Poll::Ready(Some(Err(err))),
            None => Poll::Ready(None),
        }
    }
}

impl Driver for MongoDbDriver {
    type Error = mongodb::error::Error;
    type EvStream = EvStream;

    async fn watch(&self, server_id: Uid, ns: &str) -> Result<EvStream, Self::Error> {
        let stream = self
            .collec
            .watch()
            .pipeline([mongodb::bson::doc! {
              "$match": {
                    "fullDocument.origin": { "$ne": server_id.as_str() },
                    "fullDocument.ns": ns,
                    "$or": [
                        { "fullDocument.target": server_id.as_str() },
                        { "fullDocument.target": { "$exists": false } }
                    ],
              },
            }])
            .await?;
        Ok(EvStream { stream })
    }

    async fn emit(&self, data: &Item) -> Result<(), Self::Error> {
        self.collec.insert_one(data).await?;
        Ok(())
    }
}
