//! A websocket echo server to run the [Autobahn test suite](https://github.com/crossbario/autobahn-testsuite)
//! against the websocket layer of engineioxide, as the suite can't talk to an engine.io server.
//!
//! A connection is set up like the ws transport does for an engine.io connection.
//! Each config is served on its own port and is an agent of `autobahn/fuzzingclient.json`.

use std::{convert::Infallible, sync::Arc};

use engineioxide::{
    config::{EngineIoConfig, PerMessageDeflateConfig},
    ws::{
        deflate::{DeflateSink, Deflater, InflateStream, negotiate},
        ws_config, ws_response,
    },
};
use futures_util::{Sink, SinkExt, Stream, StreamExt, TryStreamExt};
use http_body_util::Empty;
use hyper::{
    Request, Response,
    body::{Body, Bytes, Incoming},
    header::SEC_WEBSOCKET_KEY,
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{Error, Message, protocol::Role},
};

fn configs() -> [(u16, PerMessageDeflateConfig); 2] {
    // The threshold is 0 so that every echoed message is compressed.
    let default = PerMessageDeflateConfig::default().threshold(0);
    let restricted = default
        .clone()
        .server_no_context_takeover(true)
        .client_no_context_takeover(true)
        .server_max_window_bits(9)
        .client_max_window_bits(9);
    [(9001, default), (9002, restricted)]
}

/// Upgrades a request to a websocket connection that echoes its text and binary messages.
fn echo_req(
    config: Arc<EngineIoConfig>,
    deflate: PerMessageDeflateConfig,
    req: Request<Incoming>,
) -> Result<Response<impl Body<Data = Bytes, Error = Infallible>>, &'static str> {
    let ws_key = req.headers().get(SEC_WEBSOCKET_KEY).cloned();
    let ws_key = ws_key.ok_or("missing Sec-WebSocket-Key header")?;
    let negotiated = negotiate(&deflate, req.headers());
    let extensions = negotiated.as_ref().map(|n| n.response.clone());

    tokio::spawn(async move {
        let conn = match hyper::upgrade::on(req).await {
            Ok(conn) => TokioIo::new(conn),
            Err(err) => return println!("Error upgrading connection: {err:?}"),
        };
        let ws_config = Some(ws_config(&config));

        let res = if let Some(negotiated) = negotiated {
            let deflater = Deflater::new(&deflate, &negotiated);
            let conn = InflateStream::new(conn, &config, &negotiated);
            let ws = WebSocketStream::from_raw_socket(conn, Role::Server, ws_config).await;
            let (tx, rx) = ws.split();
            echo(rx, DeflateSink::new(tx, deflater)).await
        } else {
            let ws = WebSocketStream::from_raw_socket(conn, Role::Server, ws_config).await;
            let (tx, rx) = ws.split();
            echo(rx, tx).await
        };
        if let Err(err) = res {
            println!("Error echoing messages: {err:?}");
        }
    });

    Ok(ws_response::<Empty<Bytes>>(&ws_key, extensions))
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

async fn serve(port: u16, deflate: PerMessageDeflateConfig) -> std::io::Result<()> {
    let config = EngineIoConfig::builder()
        .ws_per_message_deflate(deflate.clone())
        .build();
    let config = Arc::new(config);
    let listener = TcpListener::bind(("127.0.0.1", port)).await?;
    println!("listening on port {port}");

    loop {
        let (stream, _) = listener.accept().await?;
        let (config, deflate) = (config.clone(), deflate.clone());
        let svc = service_fn(move |req| {
            let res = echo_req(config.clone(), deflate.clone(), req);
            async move { res }
        });

        tokio::spawn(async move {
            let conn = http1::Builder::new().serve_connection(TokioIo::new(stream), svc);
            if let Err(err) = conn.with_upgrades().await {
                println!("Error serving connection: {err:?}");
            }
        });
    }
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let [a, b] = configs().map(|(port, deflate)| tokio::spawn(serve(port, deflate)));
    tokio::select! {
        res = a => res?,
        res = b => res?,
    }
}
