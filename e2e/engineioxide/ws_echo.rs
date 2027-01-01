//! A websocket echo server to run the [Autobahn test suite](https://github.com/crossbario/autobahn-testsuite)
//! against the websocket layer of engineioxide, as the suite can't talk to an engine.io server.
//!
//! Each config is served on its own port and is an agent of `autobahn/fuzzingclient.json`.

use std::{convert::Infallible, sync::Arc};

use engineioxide::config::{EngineIoConfig, PerMessageDeflateConfig};
use hyper::{server::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;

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

async fn serve(port: u16, deflate: PerMessageDeflateConfig) -> std::io::Result<()> {
    let config = EngineIoConfig::builder()
        .ws_per_message_deflate(deflate)
        .build();
    let config = Arc::new(config);
    let listener = TcpListener::bind(("127.0.0.1", port)).await?;
    println!("listening on port {port}");

    loop {
        let (stream, _) = listener.accept().await?;
        let config = config.clone();
        let svc = service_fn(move |req| {
            let res = engineioxide::ws_echo_req(config.clone(), req);
            async move { Ok::<_, Infallible>(res) }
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
