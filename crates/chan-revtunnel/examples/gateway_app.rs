//! A stand-in for a phone app that reaches its devserver through a gateway,
//! run by the sdme rig in
//! `packaging/gateway/scripts/dev/sdme/devserver-tunnel-e2e/`. It connects
//! the window's socket through the gateway with the app's session cookie and
//! Origin, waits for the first `cs tunnel` trigger, and once the rig creates
//! the go file it binds the listener and hands it to [`client::adopt`] as the
//! phone apps do, over the platform's TLS trust (`chan_tls`). Every socket
//! is routed to the gateway's edge, whatever its host resolves to, as the
//! phone's fabric transport routes it.
//!
//! Usage: `gateway_app <proxy origin> <edge address> <cookie> <window path> <go file>`.
//! It prints one line per step: `window connected`, `trigger <tunnel id>`,
//! `bound <address>`, then `closed` when the devserver ends the tunnel.

use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use chan_revtunnel::client::{self, ClientConfig, ConnectFuture, Transport};
use chan_revtunnel::{TunnelOpen, TunnelSpec};
use futures::StreamExt;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::Uri;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::Connector;

/// Every socket's stream comes from the gateway's TLS edge.
struct ToTheEdge(SocketAddr);

impl Transport for ToTheEdge {
    fn connect<'a>(&'a self, _uri: &'a Uri) -> ConnectFuture<'a> {
        Box::pin(async move { TcpStream::connect(self.0).await.map(Some) })
    }
}

#[tokio::main]
async fn main() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [origin, edge, cookie, window_path, go] = args.as_slice() else {
        return Err(
            "usage: gateway_app <proxy origin> <edge address> <cookie> <window path> <go file>"
                .into(),
        );
    };
    let edge: SocketAddr = edge
        .parse()
        .map_err(|e| format!("edge address {edge}: {e}"))?;
    let ws_origin = origin
        .strip_prefix("https://")
        .map(|rest| format!("wss://{rest}"))
        .ok_or_else(|| format!("proxy origin {origin} is not https"))?;
    let tls = Arc::new(chan_tls::client_config().map_err(|e| e.to_string())?);

    let mut request = format!("{ws_origin}{window_path}")
        .into_client_request()
        .map_err(|e| format!("window socket request: {e}"))?;
    let headers = request.headers_mut();
    headers.insert(
        "Cookie",
        cookie.parse().map_err(|e| format!("cookie: {e}"))?,
    );
    headers.insert(
        "Origin",
        origin.parse().map_err(|e| format!("origin: {e}"))?,
    );
    let stream = TcpStream::connect(edge)
        .await
        .map_err(|e| format!("connect {edge}: {e}"))?;
    let (mut window, _) = tokio_tungstenite::client_async_tls_with_config(
        request,
        stream,
        None,
        Some(Connector::Rustls(tls.clone())),
    )
    .await
    .map_err(|e| format!("window socket: {e}"))?;
    println!("window connected");

    let trigger = loop {
        let frame = window
            .next()
            .await
            .ok_or("the window socket closed before a trigger")?
            .map_err(|e| format!("window socket: {e}"))?;
        let Message::Text(text) = frame else { continue };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(text.as_str()) else {
            continue;
        };
        if value["type"] != "window_command" || value["command"] != "tunnel_open" {
            continue;
        }
        break serde_json::from_value::<TunnelOpen>(value).map_err(|e| format!("trigger: {e}"))?;
    };
    println!("trigger {}", trigger.tunnel_id);
    // Keep reading the window's socket, so its pings are answered.
    let window = tokio::spawn(async move { while let Some(Ok(_)) = window.next().await {} });

    while !Path::new(go).exists() {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let bind_addr: IpAddr = trigger
        .bind_addr
        .parse()
        .map_err(|e| format!("trigger bind address {}: {e}", trigger.bind_addr))?;
    let listener = std::net::TcpListener::bind((bind_addr, trigger.desktop_port))
        .map_err(|e| format!("bind {bind_addr}:{}: {e}", trigger.desktop_port))?;
    let handle = client::adopt(
        ClientConfig {
            base_ws_url: ws_origin,
            bearer: None,
            cookie: Some(cookie.clone()),
            origin: Some(origin.clone()),
            tunnel_id: trigger.tunnel_id.clone(),
            spec: TunnelSpec {
                proto: trigger.proto,
                bind_addr,
                desktop_port: trigger.desktop_port,
                devserver_port: trigger.devserver_port,
            },
            half_close: trigger.half_close,
            connector: Some(Connector::Rustls(tls)),
            transport: Some(Arc::new(ToTheEdge(edge))),
        },
        listener,
        || Ok(()),
    )
    .await
    .map_err(|e| format!("adopt: {e}"))?;
    println!("bound {}", handle.bound);
    handle.wait().await;
    println!("closed");
    window.abort();
    Ok(())
}
