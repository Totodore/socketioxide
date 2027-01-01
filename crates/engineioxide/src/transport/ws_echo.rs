//! A plain websocket echo server built with the websocket layer of the ws transport.
//!
//! Websocket conformance suites such as [Autobahn] expect a server that echoes any message,
//! so they can't talk to an engine.io server. This gives them the websocket layer on its own,
//! set up the same way as for an engine.io connection.
//!
//! [Autobahn]: https://github.com/crossbario/autobahn-testsuite

use std::sync::Arc;

use bytes::Bytes;
use futures_util::{Sink, SinkExt, Stream, StreamExt, TryStreamExt};
use http::{Request, Response, StatusCode};
use http_body_util::Empty;
use hyper_util::rt::TokioIo;
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{Error, Message, protocol::Role},
};

use crate::{body::ResponseBody, config::EngineIoConfig};

use super::{ws, ws_deflate};

/// Upgrades a request to a websocket connection that echoes its text and binary messages,
/// with the websocket extensions of the config.
pub fn echo_req<R: Send + 'static>(
    config: Arc<EngineIoConfig>,
    req: Request<R>,
) -> Response<ResponseBody<Empty<Bytes>>> {
    let Some(ws_key) = req.headers().get("Sec-WebSocket-Key").cloned() else {
        return Response::builder()
            .status(StatusCode::BAD_REQUEST)
            .body(ResponseBody::empty_response())
            .unwrap();
    };
    let negotiated = config
        .ws_per_message_deflate
        .as_ref()
        .and_then(|deflate| ws_deflate::negotiate(deflate, req.headers()));
    let extensions = negotiated.as_ref().map(|n| n.response.clone());

    tokio::spawn(async move {
        let conn = match hyper::upgrade::on(req).await {
            Ok(conn) => TokioIo::new(conn),
            Err(e) => return tracing::debug!(%e, "ws upgrade error"),
        };
        let ws_config = Some(ws::ws_config(&config));

        let res = match (&config.ws_per_message_deflate, negotiated) {
            (Some(deflate), Some(negotiated)) => {
                let deflater = ws_deflate::Deflater::new(deflate, &negotiated);
                let conn = ws_deflate::InflateStream::new(conn, &config, &negotiated);
                let ws = WebSocketStream::from_raw_socket(conn, Role::Server, ws_config).await;
                let (tx, rx) = ws.split();
                echo(rx, ws_deflate::DeflateSink::new(tx, deflater)).await
            }
            _ => {
                let ws = WebSocketStream::from_raw_socket(conn, Role::Server, ws_config).await;
                let (tx, rx) = ws.split();
                echo(rx, tx).await
            }
        };
        if let Err(e) = res {
            tracing::debug!(%e, "ws echo error");
        }
    });

    ws::ws_response(&ws_key, extensions)
}

async fn echo(
    mut rx: impl Stream<Item = Result<Message, Error>> + Unpin,
    mut tx: impl Sink<Message, Error = Error> + Unpin,
) -> Result<(), Error> {
    while let Some(msg) = rx.try_next().await? {
        if msg.is_text() || msg.is_binary() {
            tx.send(msg).await?;
        }
    }
    Ok(())
}
