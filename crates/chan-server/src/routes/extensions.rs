//! Process-ready extension catalog and capability-scoped reverse proxy.

use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::body::Body;
use axum::extract::ws::{Message as ClientMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{FromRequestParts, OriginalUri};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures::{FutureExt, SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::Message as UpstreamMessage;

use crate::extensions::{
    ExtensionCatalog, ExtensionEntry, ExtensionTenantContext, ExtensionView, EXTENSION_PROXY_PREFIX,
};
use crate::extract::{Extension, Path as AxumPath};

const EXTENSION_FRAME_POLICY: &str = "frame-ancestors 'self'";
const EXTENSION_SCOPE_HEADER: &str = "x-chan-extension-scope";
const EXTENSION_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
// Per-item idle bound on both proxied body directions. There is deliberately
// no total request deadline and no body size cap — long-lived streaming and
// multi-MB downloads are legitimate — but a stalled upstream (or stalled
// client body) must not pin the relay task forever.
const UPSTREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_WS_MESSAGE_BYTES: usize = 4 * 1024 * 1024;
const MAX_WS_FRAME_BYTES: usize = 1024 * 1024;

pub async fn api_extensions(Extension(catalog): Extension<Arc<ExtensionCatalog>>) -> Response {
    let entries: Vec<ExtensionView> = catalog.views();
    let mut response = Json(entries).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "private, no-store".parse().unwrap());
    response
        .headers_mut()
        .insert(header::PRAGMA, "no-cache".parse().unwrap());
    response
}

/// Proxy one capability-scoped extension request to its process-private
/// loopback endpoint. The capability lives in the path so relative assets do
/// not need Chan's bearer query, and the extension-owned token never crosses
/// into browser memory.
pub async fn proxy_extension(
    Extension(catalog): Extension<Arc<ExtensionCatalog>>,
    Extension(tenant): Extension<ExtensionTenantContext>,
    AxumPath((id, capability, path)): AxumPath<(String, String, String)>,
    OriginalUri(original_uri): OriginalUri,
    request: Request<Body>,
) -> Response {
    proxy_extension_request(catalog, tenant, id, capability, path, original_uri, request).await
}

/// Axum catch-all parameters require a non-empty suffix, while an extension
/// entrypoint commonly lives at `/`. Keep the exact capability root explicit
/// so it cannot fall through to Chan's SPA fallback.
pub async fn proxy_extension_root(
    Extension(catalog): Extension<Arc<ExtensionCatalog>>,
    Extension(tenant): Extension<ExtensionTenantContext>,
    AxumPath((id, capability)): AxumPath<(String, String)>,
    OriginalUri(original_uri): OriginalUri,
    request: Request<Body>,
) -> Response {
    proxy_extension_request(
        catalog,
        tenant,
        id,
        capability,
        "/".to_string(),
        original_uri,
        request,
    )
    .await
}

/// Namespace-wide response policy. Mounted as the outermost layer on
/// both proxy routes in `lib.rs` (and mirrored by every test router
/// here), so each response leaving the extension namespace (proxied
/// reply, capability miss, proxy error, preflight) carries
/// the policy without per-branch application. The requesting frame is
/// opaque-origin: any response missing the policy surfaces in its
/// console as a CORS violation that masks the true status. The WS 101
/// handshake is exempt because the policy strips hop-by-hop headers,
/// which would break the upgrade, and no fetch reads a 101's headers.
pub async fn extension_response_policy(
    request: Request<Body>,
    next: axum::middleware::Next,
) -> Response {
    let mut response = next.run(request).await;
    if response.status() != StatusCode::SWITCHING_PROTOCOLS {
        apply_extension_response_policy(response.headers_mut());
    }
    response
}

async fn proxy_extension_request(
    catalog: Arc<ExtensionCatalog>,
    tenant: ExtensionTenantContext,
    id: String,
    capability: String,
    path: String,
    original_uri: axum::http::Uri,
    request: Request<Body>,
) -> Response {
    let Some(entry) = catalog.find(&id, &capability).cloned() else {
        // Same anti-enumeration shape as the gateway session gate's
        // 404: a wrong capability is indistinguishable from a path
        // that does not exist at all.
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "not found"})),
        )
            .into_response();
    };

    if let Some(response) = cors_preflight(request.method(), request.headers()) {
        return response;
    }

    // An extension whose process has exited, or that its supervisor stopped,
    // is sent nothing, its token included, whatever holds its port since.
    // The supervisor clears the flag only once it sees the exit, so a port
    // taken between the exit and that observation is still forwarded to.
    if !entry.running() {
        return crate::error::err_code(
            StatusCode::BAD_GATEWAY,
            "extension unavailable".into(),
            "extension_unavailable",
            serde_json::json!({}),
        );
    }

    let upstream = entry.upstream_url(&path, request.uri().query());
    let (mut parts, body) = request.into_parts();
    if parts.headers.contains_key(header::UPGRADE) {
        let websocket = match WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
            Ok(websocket) => websocket,
            Err(rejection) => return rejection.into_response(),
        };
        return proxy_extension_websocket(websocket, upstream, tenant, id).await;
    }
    let mut headers = parts.headers;
    let had_origin = headers.contains_key(header::ORIGIN);
    strip_request_headers(&mut headers);

    let mut outgoing = extension_proxy_client()
        .request(parts.method, upstream.clone())
        .headers(headers)
        .header(EXTENSION_SCOPE_HEADER, &tenant.scope)
        .body(reqwest::Body::wrap_stream(idle_timeout_stream(
            body.into_data_stream(),
            &id,
            "request",
        )));
    if had_origin {
        outgoing = outgoing.header(header::ORIGIN, upstream.origin().ascii_serialization());
    }

    let upstream_response = match outgoing.send().await {
        Ok(response) => response,
        Err(error) => {
            tracing::warn!(extension_id = %id, %error, "extension proxy request failed");
            return crate::error::err_code(
                StatusCode::BAD_GATEWAY,
                "extension unavailable".into(),
                "extension_unavailable",
                serde_json::json!({}),
            );
        }
    };

    let status = upstream_response.status();
    let mut response_headers = upstream_response.headers().clone();
    rewrite_location(
        &mut response_headers,
        &entry,
        &upstream,
        original_uri.path(),
    );
    let body = Body::from_stream(idle_timeout_stream(
        upstream_response.bytes_stream(),
        &id,
        "response",
    ));
    let mut response = Response::new(body);
    *response.status_mut() = status;
    *response.headers_mut() = response_headers;
    #[cfg(test)]
    response
        .extensions_mut()
        .insert(crate::refusal_check::UpstreamResponse);
    response
}

async fn proxy_extension_websocket(
    websocket: WebSocketUpgrade,
    mut upstream: url::Url,
    tenant: ExtensionTenantContext,
    id: String,
) -> Response {
    let origin = upstream.origin().ascii_serialization();
    if upstream.set_scheme("ws").is_err() {
        return crate::error::err_code(
            StatusCode::BAD_GATEWAY,
            "invalid extension websocket URL".into(),
            "extension_websocket_url_invalid",
            serde_json::json!({}),
        );
    }
    let mut upstream_request =
        match extension_websocket_request(upstream.as_str().into_client_request(), &id) {
            Ok(request) => request,
            Err(response) => return *response,
        };
    if let Err(response) =
        extension_websocket_headers(upstream_request.headers_mut(), &tenant.scope, &origin)
    {
        return *response;
    }

    let connection = tokio::time::timeout(
        EXTENSION_CONNECT_TIMEOUT,
        tokio_tungstenite::connect_async_with_config(
            upstream_request,
            Some(extension_websocket_config()),
            false,
        ),
    )
    .await;
    let (upstream_socket, _) = match connection {
        Ok(Ok(connection)) => connection,
        Ok(Err(error)) => {
            tracing::warn!(extension_id = %id, %error, "extension websocket connect failed");
            return crate::error::err_code(
                StatusCode::BAD_GATEWAY,
                "extension unavailable".into(),
                "extension_unavailable",
                serde_json::json!({}),
            );
        }
        Err(_) => {
            tracing::warn!(extension_id = %id, "extension websocket connect timed out");
            return crate::error::err_code(
                StatusCode::BAD_GATEWAY,
                "extension unavailable".into(),
                "extension_unavailable",
                serde_json::json!({}),
            );
        }
    };
    websocket
        .max_message_size(MAX_WS_MESSAGE_BYTES)
        .max_frame_size(MAX_WS_FRAME_BYTES)
        .on_upgrade(move |client| relay_extension_websocket(client, upstream_socket, tenant, id))
}

fn extension_websocket_request(
    request: Result<Request<()>, tokio_tungstenite::tungstenite::Error>,
    id: &str,
) -> Result<Request<()>, Box<Response>> {
    match request {
        Ok(request) => Ok(request),
        Err(error) => {
            tracing::warn!(extension_id = %id, %error, "extension websocket request invalid");
            Err(Box::new(crate::error::err_code(
                StatusCode::BAD_GATEWAY,
                "extension unavailable".into(),
                "extension_unavailable",
                serde_json::json!({}),
            )))
        }
    }
}

fn extension_websocket_headers(
    headers: &mut HeaderMap,
    scope: &str,
    origin: &str,
) -> Result<(), Box<Response>> {
    let Ok(scope) = HeaderValue::from_str(scope) else {
        return Err(Box::new(crate::error::err_code(
            StatusCode::BAD_GATEWAY,
            "extension scope invalid".into(),
            "extension_scope_invalid",
            serde_json::json!({}),
        )));
    };
    let Ok(origin) = HeaderValue::from_str(origin) else {
        return Err(Box::new(crate::error::err_code(
            StatusCode::BAD_GATEWAY,
            "extension origin invalid".into(),
            "extension_origin_invalid",
            serde_json::json!({}),
        )));
    };
    headers.insert(HeaderName::from_static(EXTENSION_SCOPE_HEADER), scope);
    headers.insert(header::ORIGIN, origin);
    Ok(())
}

fn extension_websocket_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(MAX_WS_MESSAGE_BYTES))
        .max_frame_size(Some(MAX_WS_FRAME_BYTES))
}

async fn relay_extension_websocket<S>(
    client: WebSocket,
    upstream: tokio_tungstenite::WebSocketStream<S>,
    mut tenant: ExtensionTenantContext,
    id: String,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (mut client_tx, mut client_rx) = client.split();
    let (mut upstream_tx, mut upstream_rx) = upstream.split();
    loop {
        tokio::select! {
            client_message = client_rx.next() => {
                let Some(client_message) = client_message else { break };
                let client_message = match client_message {
                    Ok(message) => message,
                    Err(error) => {
                        tracing::debug!(extension_id = %id, %error, "extension client websocket closed");
                        break;
                    }
                };
                let close = matches!(client_message, ClientMessage::Close(_));
                if close {
                    super::flush_client_close(&mut client_tx).await;
                }
                if upstream_tx.send(client_to_upstream(client_message)).await.is_err() || close {
                    break;
                }
            }
            upstream_message = upstream_rx.next() => {
                let Some(upstream_message) = upstream_message else { break };
                let upstream_message = match upstream_message {
                    Ok(message) => message,
                    Err(error) => {
                        tracing::debug!(extension_id = %id, %error, "extension upstream websocket closed");
                        break;
                    }
                };
                let close = matches!(upstream_message, UpstreamMessage::Close(_));
                if let Some(message) = upstream_to_client(upstream_message) {
                    if client_tx.send(message).await.is_err() || close {
                        break;
                    }
                }
            }
            changed = tenant.shutdown_rx.changed() => {
                if changed.is_err() || *tenant.shutdown_rx.borrow() {
                    break;
                }
            }
        }
    }
    let _ = upstream_tx.send(UpstreamMessage::Close(None)).await;
    let _ = client_tx.send(ClientMessage::Close(None)).await;
}

fn client_to_upstream(message: ClientMessage) -> UpstreamMessage {
    match message {
        ClientMessage::Text(text) => UpstreamMessage::Text(text.to_string().into()),
        ClientMessage::Binary(bytes) => UpstreamMessage::Binary(bytes.to_vec().into()),
        ClientMessage::Ping(bytes) => UpstreamMessage::Ping(bytes.to_vec().into()),
        ClientMessage::Pong(bytes) => UpstreamMessage::Pong(bytes.to_vec().into()),
        ClientMessage::Close(_) => UpstreamMessage::Close(None),
    }
}

fn upstream_to_client(message: UpstreamMessage) -> Option<ClientMessage> {
    match message {
        UpstreamMessage::Text(text) => Some(ClientMessage::Text(text.to_string().into())),
        UpstreamMessage::Binary(bytes) => Some(ClientMessage::Binary(bytes.to_vec().into())),
        UpstreamMessage::Ping(bytes) => Some(ClientMessage::Ping(bytes.to_vec().into())),
        UpstreamMessage::Pong(bytes) => Some(ClientMessage::Pong(bytes.to_vec().into())),
        UpstreamMessage::Close(_) => Some(ClientMessage::Close(None)),
        UpstreamMessage::Frame(_) => None,
    }
}

fn extension_proxy_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(EXTENSION_CONNECT_TIMEOUT)
            .build()
            .expect("build extension proxy client")
    })
}

/// Bound the idle gap between items on one proxied body stream. A stalled
/// upstream — or a stalled client body — ends the stream cleanly after
/// [`UPSTREAM_IDLE_TIMEOUT`] rather than pinning the relay task forever.
struct IdleTimeoutStream<S> {
    stream: Pin<Box<S>>,
    sleep: Pin<Box<tokio::time::Sleep>>,
    id: String,
    direction: &'static str,
    expired: bool,
}

fn idle_timeout_stream<S>(stream: S, id: &str, direction: &'static str) -> IdleTimeoutStream<S>
where
    S: futures::Stream,
{
    IdleTimeoutStream {
        stream: Box::pin(stream),
        sleep: Box::pin(tokio::time::sleep(UPSTREAM_IDLE_TIMEOUT)),
        id: id.to_string(),
        direction,
        expired: false,
    }
}

impl<S> futures::Stream for IdleTimeoutStream<S>
where
    S: futures::Stream,
{
    type Item = S::Item;

    fn poll_next(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.expired {
            return std::task::Poll::Ready(None);
        }
        match this.stream.as_mut().poll_next(cx) {
            std::task::Poll::Ready(Some(item)) => {
                this.sleep
                    .as_mut()
                    .reset(tokio::time::Instant::now() + UPSTREAM_IDLE_TIMEOUT);
                std::task::Poll::Ready(Some(item))
            }
            std::task::Poll::Ready(None) => std::task::Poll::Ready(None),
            std::task::Poll::Pending => match this.sleep.poll_unpin(cx) {
                std::task::Poll::Ready(()) => {
                    this.expired = true;
                    tracing::warn!(
                        extension_id = %this.id,
                        direction = this.direction,
                        "extension proxy stream idle, closing"
                    );
                    std::task::Poll::Ready(None)
                }
                std::task::Poll::Pending => std::task::Poll::Pending,
            },
        }
    }
}

fn cors_preflight(method: &Method, headers: &HeaderMap) -> Option<Response> {
    if method != Method::OPTIONS {
        return None;
    }
    let requested_method = headers.get(header::ACCESS_CONTROL_REQUEST_METHOD)?;
    if headers.get(header::ORIGIN)?.as_bytes() != b"null" {
        return None;
    }
    let mut response = StatusCode::NO_CONTENT.into_response();
    let response_headers = response.headers_mut();
    response_headers.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("null"),
    );
    response_headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        requested_method.clone(),
    );
    if let Some(requested_headers) = headers.get(header::ACCESS_CONTROL_REQUEST_HEADERS) {
        response_headers.insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            requested_headers.clone(),
        );
    }
    response_headers.insert(
        header::ACCESS_CONTROL_MAX_AGE,
        HeaderValue::from_static("600"),
    );
    response_headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    Some(response)
}

fn strip_request_headers(headers: &mut HeaderMap) {
    strip_hop_by_hop(headers);
    let private_headers: Vec<HeaderName> = headers
        .keys()
        .filter(|name| {
            let name = name.as_str();
            name == "authorization"
                || name == "host"
                || name == "cookie"
                || name == "origin"
                || name == "referer"
                || name == "forwarded"
                || name.starts_with("x-forwarded-")
                || name.starts_with("x-chan-")
        })
        .cloned()
        .collect();
    for name in private_headers {
        headers.remove(name);
    }
}

fn strip_hop_by_hop(headers: &mut HeaderMap) {
    let connection_headers = headers
        .get(header::CONNECTION)
        .and_then(|value| value.to_str().ok())
        .map(|value| {
            value
                .split(',')
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    for name in connection_headers {
        headers.remove(name.as_str());
    }
    for name in [
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    ] {
        headers.remove(name);
    }
}

fn rewrite_location(
    headers: &mut HeaderMap,
    entry: &ExtensionEntry,
    upstream_request: &url::Url,
    original_path: &str,
) {
    let Some(location) = headers
        .get(header::LOCATION)
        .and_then(|value| value.to_str().ok())
    else {
        return;
    };
    let Ok(upstream_location) = upstream_request.join(location) else {
        return;
    };
    let Some(public_path) = entry.public_path_for(&upstream_location) else {
        // Off-origin redirect. A foreign loopback target is never reflected
        // to the browser: the sandboxed page could otherwise hand the
        // parent's browsing context a raw loopback address. Genuinely
        // external targets pass through unchanged.
        if targets_loopback(&upstream_location) {
            headers.remove(header::LOCATION);
        }
        return;
    };
    let tenant_prefix = original_path
        .find(EXTENSION_PROXY_PREFIX)
        .map(|at| &original_path[..at])
        .unwrap_or_default();
    let Ok(value) = HeaderValue::from_str(&format!("{tenant_prefix}{public_path}")) else {
        return;
    };
    headers.insert(header::LOCATION, value);
}

/// Exact loopback hosts an off-origin redirect may target. The URL parser
/// canonicalizes non-standard IPv4 forms (`127.1`, `0x7f...`), so matching
/// the parsed host covers them.
fn targets_loopback(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Ipv4(address)) => address == std::net::Ipv4Addr::LOCALHOST,
        Some(url::Host::Ipv6(address)) => address == std::net::Ipv6Addr::LOCALHOST,
        Some(url::Host::Domain(domain)) => domain == "localhost",
        None => false,
    }
}

/// Trace spans must hide both extension path capabilities and every `t=`
/// query bearer accepted by tenant auth. Other query bytes retain their order
/// and spelling, including empty parameters and percent escapes.
pub(crate) fn loggable_uri(uri: &axum::http::Uri) -> String {
    let mut redacted = redact_extension_capability(uri);
    if let Some(query) = uri.query() {
        if query.split('&').any(|param| param.starts_with("t=")) {
            redacted.truncate(redacted.len() - query.len());
            for (index, param) in query.split('&').enumerate() {
                if index != 0 {
                    redacted.push('&');
                }
                redacted.push_str(if param.starts_with("t=") {
                    "t=[bearer]"
                } else {
                    param
                });
            }
        }
    }
    redacted
}

fn redact_extension_capability(uri: &axum::http::Uri) -> String {
    let path = uri.path();
    let Some(prefix_at) = path.find(EXTENSION_PROXY_PREFIX) else {
        return uri.to_string();
    };
    let after_prefix = prefix_at + EXTENSION_PROXY_PREFIX.len();
    let mut segments = path[after_prefix..].splitn(4, '/');
    let (Some(""), Some(id), Some(capability)) =
        (segments.next(), segments.next(), segments.next())
    else {
        return uri.to_string();
    };
    if capability.len() != 64
        || !capability
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return uri.to_string();
    }
    let capability_start = after_prefix + 1 + id.len() + 1;
    let mut redacted = String::with_capacity(path.len());
    redacted.push_str(&path[..capability_start]);
    redacted.push_str("[capability]");
    redacted.push_str(&path[capability_start + 64..]);
    if let Some(query) = uri.query() {
        redacted.push('?');
        redacted.push_str(query);
    }
    redacted
}

fn apply_extension_response_policy(headers: &mut HeaderMap) {
    strip_hop_by_hop(headers);
    headers.remove(header::SET_COOKIE);
    headers.remove(header::ACCESS_CONTROL_ALLOW_CREDENTIALS);
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("null"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    headers.insert(
        HeaderName::from_static("referrer-policy"),
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    headers.append(
        HeaderName::from_static("content-security-policy"),
        HeaderValue::from_static(EXTENSION_FRAME_POLICY),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use axum::extract::ws::{Message, WebSocketUpgrade};
    use axum::extract::Query;
    use axum::routing::{any, get};
    use axum::Router;
    use std::collections::HashMap;
    use tower::ServiceExt;

    const CAPABILITY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn catalog() -> Arc<ExtensionCatalog> {
        ExtensionCatalog::for_test(vec![ExtensionEntry::for_test(
            "echo",
            "Echo",
            "http://127.0.0.1:9/app/?mode=test#ready",
            "upstream-secret",
            CAPABILITY,
        )])
    }

    /// Mirror of the lib.rs mounting: both proxy routes wrapped by the
    /// namespace response policy.
    fn extension_router(catalog: Arc<ExtensionCatalog>, tenant: ExtensionTenantContext) -> Router {
        Router::new()
            .route(
                "/_chan/extensions/{id}/{capability}/",
                any(proxy_extension_root),
            )
            .route(
                "/_chan/extensions/{id}/{capability}/{*path}",
                any(proxy_extension),
            )
            .route_layer(axum::middleware::from_fn(extension_response_policy))
            .layer(axum::Extension(tenant))
            .layer(axum::Extension(catalog))
    }

    fn tenant() -> (ExtensionTenantContext, tokio::sync::watch::Sender<bool>) {
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        (
            ExtensionTenantContext {
                scope: "tenant-scope".to_string(),
                shutdown_rx,
            },
            shutdown_tx,
        )
    }

    async fn upstream_probe(
        Query(query): Query<HashMap<String, String>>,
        headers: HeaderMap,
    ) -> Response {
        if query.get("t").map(String::as_str) != Some("upstream-secret") {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        if query.get("q").map(String::as_str) != Some("one") {
            return StatusCode::BAD_REQUEST.into_response();
        }
        if headers.contains_key(header::COOKIE) {
            return (StatusCode::BAD_REQUEST, "cookie leaked").into_response();
        }
        if headers.contains_key(header::AUTHORIZATION) {
            return (StatusCode::BAD_REQUEST, "authorization leaked").into_response();
        }
        if headers
            .get(EXTENSION_SCOPE_HEADER)
            .and_then(|value| value.to_str().ok())
            != Some("tenant-scope")
        {
            return (StatusCode::BAD_REQUEST, "scope missing").into_response();
        }
        let origin = headers
            .get(header::ORIGIN)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        if !origin.starts_with("http://127.0.0.1:") {
            return (StatusCode::BAD_REQUEST, "origin not rewritten").into_response();
        }
        let mut response = "proxied".into_response();
        response
            .headers_mut()
            .insert(header::SET_COOKIE, HeaderValue::from_static("unsafe=1"));
        response
    }

    async fn upstream_websocket_probe(
        websocket: WebSocketUpgrade,
        Query(query): Query<HashMap<String, String>>,
        headers: HeaderMap,
    ) -> Result<Response, StatusCode> {
        if query.get("t").map(String::as_str) != Some("upstream-secret")
            || headers
                .get(EXTENSION_SCOPE_HEADER)
                .and_then(|value| value.to_str().ok())
                != Some("tenant-scope")
        {
            return Err(StatusCode::UNAUTHORIZED);
        }
        Ok(websocket.on_upgrade(|mut socket| async move {
            if let Some(Ok(Message::Binary(bytes))) = socket.recv().await {
                let _ = socket.send(Message::Binary(bytes)).await;
            }
        }))
    }

    #[tokio::test]
    async fn catalog_route_serializes_running() {
        let app = Router::new()
            .route("/api/extensions", get(api_extensions))
            .layer(axum::Extension(catalog()));
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/extensions")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value[0]["running"], true, "running is always serialized");
    }

    #[tokio::test]
    async fn catalog_exposes_only_a_same_tenant_proxy_capability() {
        let response = api_extensions(Extension(catalog())).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            "private, no-store"
        );
        let body = to_bytes(response.into_body(), 4096).await.expect("body");
        let value: serde_json::Value = serde_json::from_slice(&body).expect("JSON catalog");
        assert_eq!(
            value[0]["entry_path"],
            format!("{EXTENSION_PROXY_PREFIX}/echo/{CAPABILITY}/app/?mode=test#ready")
        );
        let body = String::from_utf8(body.to_vec()).expect("UTF-8 catalog");
        assert!(!body.contains("127.0.0.1:9"));
        assert!(!body.contains("upstream-secret"));
    }

    #[test]
    fn proxy_url_replaces_browser_auth_with_the_extension_token() {
        let catalog = catalog();
        let entry = catalog.find("echo", CAPABILITY).expect("entry");
        let upstream = entry.upstream_url("/assets/app.js", Some("v=1&t=browser-secret"));
        assert_eq!(upstream.path(), "/assets/app.js");
        assert!(upstream
            .query_pairs()
            .any(|(key, value)| key == "v" && value == "1"));
        assert!(upstream
            .query_pairs()
            .any(|(key, value)| key == "t" && value == "upstream-secret"));
        assert!(!upstream.as_str().contains("browser-secret"));
    }

    #[tokio::test]
    async fn proxy_keeps_one_public_port_and_hides_browser_credentials() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind upstream");
        let address = listener.local_addr().expect("upstream address");
        let upstream = Router::new().route("/", get(upstream_probe));
        let upstream_task = tokio::spawn(async move {
            axum::serve(listener, upstream)
                .await
                .expect("serve upstream")
        });

        let catalog = ExtensionCatalog::for_test(vec![ExtensionEntry::for_test(
            "echo",
            "Echo",
            &format!("http://{address}/"),
            "upstream-secret",
            CAPABILITY,
        )]);
        let (tenant, _shutdown_tx) = tenant();
        let app = extension_router(catalog, tenant);
        let request = Request::builder()
            .uri(format!(
                "/_chan/extensions/echo/{CAPABILITY}/?q=one&t=browser-secret"
            ))
            .header(header::ORIGIN, "null")
            .header(header::COOKIE, "chan=secret")
            .header(header::AUTHORIZATION, "Bearer whatever")
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(request).await.expect("proxy response");
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.headers().get(header::SET_COOKIE).is_none());
        assert_eq!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .unwrap(),
            "null"
        );
        let body = to_bytes(response.into_body(), 1024).await.expect("body");
        assert_eq!(body.as_ref(), b"proxied");

        upstream_task.abort();
        let _ = upstream_task.await;
    }

    #[tokio::test]
    async fn extension_client_close_is_echoed() {
        use crate::routes::ws_close_tests::{assert_reply, close_frames, dial, serve};

        let (closes_tx, mut closes_rx) = tokio::sync::mpsc::unbounded_channel();
        let upstream = Router::new().route(
            "/socket",
            get(move |ws: WebSocketUpgrade| {
                let closes_tx = closes_tx.clone();
                async move {
                    ws.on_upgrade(|mut socket| async move {
                        let mut closes = Vec::new();
                        while let Some(Ok(message)) = socket.recv().await {
                            if let Message::Close(frame) = message {
                                closes.push(frame);
                                let _ = futures::SinkExt::flush(&mut socket).await;
                                break;
                            }
                        }
                        let _ = closes_tx.send(closes);
                    })
                }
            }),
        );
        let (upstream_address, _upstream) = serve(upstream).await;
        let catalog = ExtensionCatalog::for_test(vec![ExtensionEntry::for_test(
            "echo",
            "Echo",
            &format!("http://{upstream_address}/"),
            "upstream-secret",
            CAPABILITY,
        )]);
        let (tenant, _shutdown_tx) = tenant();
        let (address, _proxy) = serve(extension_router(catalog, tenant)).await;
        for close in close_frames() {
            let mut client = dial(
                address,
                &format!("/_chan/extensions/echo/{CAPABILITY}/socket"),
            )
            .await;
            assert_reply(&mut client, close).await;
            let closes = tokio::time::timeout(Duration::from_secs(5), closes_rx.recv())
                .await
                .expect("upstream Close receipt before deadline")
                .expect("upstream reports received Close frames");
            assert_eq!(closes.len(), 1, "one upstream Close per client connection");
            assert!(closes[0].is_none(), "the proxy strips the Close payload");
        }
    }

    #[tokio::test]
    async fn websocket_proxy_uses_the_same_capability_path_and_private_scope() {
        use futures::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message as ClientMessage;

        let upstream_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind upstream");
        let upstream_address = upstream_listener.local_addr().expect("upstream address");
        let upstream = Router::new().route("/socket", get(upstream_websocket_probe));
        let upstream_task = tokio::spawn(async move {
            axum::serve(upstream_listener, upstream)
                .await
                .expect("serve upstream")
        });

        let catalog = ExtensionCatalog::for_test(vec![ExtensionEntry::for_test(
            "echo",
            "Echo",
            &format!("http://{upstream_address}/"),
            "upstream-secret",
            CAPABILITY,
        )]);
        let (tenant, _shutdown_tx) = tenant();
        // The namespace policy layer must leave the 101 handshake
        // untouched; a bridged echo below is the proof.
        let proxy = extension_router(catalog, tenant);
        let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind proxy");
        let proxy_address = proxy_listener.local_addr().expect("proxy address");
        let proxy_task = tokio::spawn(async move {
            axum::serve(proxy_listener, proxy)
                .await
                .expect("serve proxy")
        });

        let url = format!(
            "ws://{proxy_address}/_chan/extensions/echo/{CAPABILITY}/socket?t=browser-secret"
        );
        let (mut socket, _) = tokio_tungstenite::connect_async(url)
            .await
            .expect("connect through proxy");
        socket
            .send(ClientMessage::Binary(b"doom".to_vec().into()))
            .await
            .expect("send binary frame");
        let echoed = socket
            .next()
            .await
            .expect("echo frame")
            .expect("valid echo");
        assert_eq!(echoed.into_data().as_ref(), b"doom");

        proxy_task.abort();
        upstream_task.abort();
        let _ = proxy_task.await;
        let _ = upstream_task.await;
    }

    /// A catalog of one entry whose process its supervisor saw exit, with
    /// its upstream on `address`.
    fn exited_catalog(address: std::net::SocketAddr) -> Arc<ExtensionCatalog> {
        ExtensionCatalog::for_test(vec![ExtensionEntry::for_test(
            "echo",
            "Echo",
            &format!("http://{address}/"),
            "upstream-secret",
            CAPABILITY,
        )
        .exited_for_test()])
    }

    fn assert_extension_unavailable(status: StatusCode, body: &[u8]) {
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        let body: serde_json::Value = serde_json::from_slice(body).expect("JSON refusal");
        assert_eq!(body["code"], "extension_unavailable", "{body}");
    }

    // The exited extension's port stays bound for the whole test, so no other
    // process can take it, and a connection the proxy made to it would wait
    // in its accept queue.
    #[tokio::test]
    async fn an_exited_extension_is_sent_no_request() {
        let port = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the extension's port");
        let (tenant, _shutdown_tx) = tenant();
        let app = extension_router(
            exited_catalog(port.local_addr().expect("port address")),
            tenant,
        );
        let request = Request::builder()
            .uri(format!("/_chan/extensions/echo/{CAPABILITY}/state"))
            .body(Body::empty())
            .unwrap();
        let response = tokio::select! {
            biased;
            accepted = port.accept() => {
                panic!("the proxy connected to an exited extension's port: {accepted:?}")
            }
            response = app.oneshot(request) => response.expect("proxy response"),
        };
        let status = response.status();
        let body = to_bytes(response.into_body(), 4096).await.expect("body");
        assert_extension_unavailable(status, &body);
        assert!(
            port.accept().now_or_never().is_none(),
            "the proxy connected to an exited extension's port"
        );
    }

    #[tokio::test]
    async fn an_exited_extension_is_sent_no_websocket_upgrade() {
        let port = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the extension's port");
        let (tenant, _shutdown_tx) = tenant();
        let proxy = extension_router(
            exited_catalog(port.local_addr().expect("port address")),
            tenant,
        );
        let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind proxy");
        let proxy_address = proxy_listener.local_addr().expect("proxy address");
        let proxy_task = tokio::spawn(async move {
            axum::serve(proxy_listener, proxy)
                .await
                .expect("serve proxy")
        });

        let upgrade = reqwest::Client::new()
            .get(format!(
                "http://{proxy_address}/_chan/extensions/echo/{CAPABILITY}/socket"
            ))
            .header(header::CONNECTION, "Upgrade")
            .header(header::UPGRADE, "websocket")
            .header(header::SEC_WEBSOCKET_VERSION, "13")
            .header(header::SEC_WEBSOCKET_KEY, "dGhlIHNhbXBsZSBub25jZQ==")
            .send();
        let response = tokio::select! {
            biased;
            accepted = port.accept() => {
                panic!("the proxy connected to an exited extension's port: {accepted:?}")
            }
            response = upgrade => response.expect("the proxy answers the upgrade"),
        };
        let status = response.status();
        let body = response.bytes().await.expect("body");
        assert_extension_unavailable(status, &body);
        assert!(
            port.accept().now_or_never().is_none(),
            "the proxy connected to an exited extension's port"
        );

        proxy_task.abort();
        let _ = proxy_task.await;
    }

    #[test]
    fn gateway_frame_policy_marker_is_narrow() {
        let mut headers = HeaderMap::new();
        apply_extension_response_policy(&mut headers);
        assert_eq!(
            headers
                .get_all(HeaderName::from_static("content-security-policy"))
                .iter()
                .next_back()
                .unwrap(),
            EXTENSION_FRAME_POLICY
        );
        assert_eq!(
            headers.get(header::ACCESS_CONTROL_ALLOW_ORIGIN).unwrap(),
            "null"
        );
        assert!(headers.get(header::SET_COOKIE).is_none());
    }

    #[test]
    fn websocket_proxy_bounds_both_sides_of_the_relay() {
        let config = extension_websocket_config();
        assert_eq!(config.max_message_size, Some(MAX_WS_MESSAGE_BYTES));
        assert_eq!(config.max_frame_size, Some(MAX_WS_FRAME_BYTES));
    }

    #[test]
    fn cors_preflight_requires_an_options_request_from_the_opaque_frame() {
        let headers = HeaderMap::from_iter([
            (header::ORIGIN, HeaderValue::from_static("null")),
            (
                header::ACCESS_CONTROL_REQUEST_METHOD,
                HeaderValue::from_static("POST"),
            ),
        ]);

        assert!(cors_preflight(&Method::GET, &headers).is_none());
        let response = cors_preflight(&Method::OPTIONS, &headers).expect("preflight response");
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .unwrap(),
            "null"
        );
    }

    #[test]
    fn strip_request_headers_drops_the_chan_authorization_bearer() {
        let mut headers = HeaderMap::from_iter([
            (
                header::AUTHORIZATION,
                HeaderValue::from_static("Bearer whatever"),
            ),
            (header::COOKIE, HeaderValue::from_static("chan=secret")),
            (
                header::REFERER,
                HeaderValue::from_static("https://attacker.example/"),
            ),
        ]);
        strip_request_headers(&mut headers);
        assert!(headers.get(header::AUTHORIZATION).is_none());
        assert!(headers.get(header::COOKIE).is_none());
        assert!(headers.get(header::REFERER).is_none());
    }

    #[test]
    fn same_origin_redirect_rewrites_to_the_proxy_path() {
        let catalog = catalog();
        let entry = catalog.find("echo", CAPABILITY).expect("entry").clone();
        let upstream = entry.upstream_url("/app/", None);
        let mut headers = HeaderMap::new();
        headers.insert(header::LOCATION, HeaderValue::from_static("/app/next?x=1"));
        rewrite_location(
            &mut headers,
            &entry,
            &upstream,
            &format!("{EXTENSION_PROXY_PREFIX}/echo/{CAPABILITY}/app/"),
        );
        assert_eq!(
            headers.get(header::LOCATION).unwrap(),
            &format!("{EXTENSION_PROXY_PREFIX}/echo/{CAPABILITY}/app/next?x=1"),
        );
    }

    #[test]
    fn external_redirect_passes_through_unchanged() {
        let catalog = catalog();
        let entry = catalog.find("echo", CAPABILITY).expect("entry").clone();
        let upstream = entry.upstream_url("/app/", None);
        let mut headers = HeaderMap::new();
        headers.insert(
            header::LOCATION,
            HeaderValue::from_static("https://example.com/elsewhere"),
        );
        rewrite_location(
            &mut headers,
            &entry,
            &upstream,
            &format!("{EXTENSION_PROXY_PREFIX}/echo/{CAPABILITY}/app/"),
        );
        assert_eq!(
            headers.get(header::LOCATION).unwrap(),
            "https://example.com/elsewhere"
        );
    }

    #[test]
    fn foreign_loopback_redirect_is_stripped() {
        let catalog = catalog();
        let entry = catalog.find("echo", CAPABILITY).expect("entry").clone();
        let upstream = entry.upstream_url("/app/", None);
        let original_path = format!("{EXTENSION_PROXY_PREFIX}/echo/{CAPABILITY}/app/");
        for location in [
            "http://127.0.0.1:3000/admin",
            "http://localhost:8080/",
            "http://[::1]:9000/",
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(header::LOCATION, HeaderValue::from_str(location).unwrap());
            rewrite_location(&mut headers, &entry, &upstream, &original_path);
            assert!(headers.get(header::LOCATION).is_none(), "{location}");
        }
    }

    /// No anonymous caller reaches the proxy routes. A tunnel request whose
    /// assertion names no user, the nil UUID or an empty subject, is refused
    /// with 401 at the devserver's tunnel layer before any proxying, for a
    /// GET, a WebSocket upgrade and a POST alike, as is a request with no
    /// assertion. A grantee reaches the proxy like the owner, and a local
    /// caller carries no `TunnelOrigin` at all.
    #[tokio::test]
    async fn anonymous_callers_are_refused_on_the_proxy_routes_and_grantees_are_not() {
        use crate::devserver::tunnel_test_support::{signed_as, through_the_tunnel};

        let (tenant, _shutdown_tx) = tenant();
        let app = extension_router(catalog(), tenant);
        let tunnel = through_the_tunnel(app.clone());
        let uri = format!("/_chan/extensions/echo/{CAPABILITY}/state");
        let request = |method: Method, upgrade: bool| {
            let builder = Request::builder()
                .method(method)
                .uri(&uri)
                .header(header::ORIGIN, "null");
            if upgrade {
                builder
                    .header(header::UPGRADE, "websocket")
                    .header(header::CONNECTION, "Upgrade")
                    .header(header::SEC_WEBSOCKET_VERSION, "13")
                    .header(header::SEC_WEBSOCKET_KEY, "dGhlIHNhbXBsZSBub25jZQ==")
            } else {
                builder
            }
        };

        for (method, upgrade) in [
            (Method::GET, false),
            (Method::GET, true),
            (Method::POST, false),
        ] {
            let unsigned = request(method.clone(), upgrade)
                .body(Body::empty())
                .unwrap();
            let response = tunnel.clone().oneshot(unsigned).await.expect("unsigned");
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "no assertion {method} upgrade={upgrade}"
            );
            for caller in ["nil", "empty"] {
                let signed = signed_as(request(method.clone(), upgrade), caller)
                    .body(Body::empty())
                    .unwrap();
                let response = tunnel.clone().oneshot(signed).await.expect("anonymous");
                assert_eq!(
                    response.status(),
                    StatusCode::UNAUTHORIZED,
                    "{caller} {method} upgrade={upgrade}"
                );
            }
        }

        // A grantee's GET and POST reach the proxy like the owner's.
        for method in [Method::GET, Method::POST] {
            let signed = signed_as(request(method.clone(), false), "grantee")
                .body(Body::empty())
                .unwrap();
            let response = tunnel.clone().oneshot(signed).await.expect("grantee");
            assert_eq!(
                response.status(),
                StatusCode::BAD_GATEWAY,
                "grantee {method}"
            );
        }

        // Local callers carry no TunnelOrigin and are unaffected.
        let local = request(Method::POST, false).body(Body::empty()).unwrap();
        let response = app.oneshot(local).await.expect("local POST");
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    }

    /// Send `method` for the echo extension's `state` path through the
    /// workspace tenant's own router as `caller`, answering the status, the
    /// body and the frame's `Access-Control-Allow-Origin`.
    async fn through_the_tenant(
        caller: crate::route_authority::test_support::Caller,
        method: Method,
    ) -> (StatusCode, String, Option<HeaderValue>) {
        let router = crate::router_with_extensions(
            crate::state::test_support::make_test_state(false),
            catalog(),
        );
        let request = caller
            .stamp(
                Request::builder()
                    .method(method)
                    .uri(format!("/_chan/extensions/echo/{CAPABILITY}/state"))
                    .header(header::ORIGIN, "null"),
                None,
            )
            .body(Body::empty())
            .unwrap();
        let response = router.oneshot(request).await.expect("infallible router");
        let status = response.status();
        let acao = response
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .cloned();
        let body = to_bytes(response.into_body(), 1 << 16).await.unwrap();
        (status, String::from_utf8_lossy(&body).into_owned(), acao)
    }

    /// A grant is all-or-nothing: a grantee uses the extension proxy's POST,
    /// PUT and DELETE as the owner and a local caller do. Each reaches the
    /// proxy, whose connect to the unreachable test upstream answers 502.
    #[tokio::test]
    async fn a_grantee_may_mutate_through_the_extension_proxy() {
        use crate::route_authority::test_support::Caller;

        for method in [Method::POST, Method::PUT, Method::DELETE] {
            for caller in Caller::ALL {
                let (status, body, _) = through_the_tenant(caller, method.clone()).await;
                assert_eq!(
                    status,
                    StatusCode::BAD_GATEWAY,
                    "{caller:?} {method}: {body}"
                );
            }
        }
    }

    /// The gateway forwards no caller without a session to the extension
    /// proxy, and the devserver serves none: through the workspace tenant's
    /// own router behind the tunnel layer, an assertion naming no user is
    /// refused every verb with the tunnel layer's 401, the one a missing
    /// assertion gets, while the same request signed by a grantee reaches the
    /// proxy.
    #[tokio::test]
    async fn an_anonymous_caller_is_refused_every_verb_through_the_extension_proxy() {
        use crate::devserver::tunnel_test_support::{signed_as, through_the_tunnel};

        let tunnel = through_the_tunnel(crate::router_with_extensions(
            crate::state::test_support::make_test_state(false),
            catalog(),
        ));
        let send = |method: Method, caller: &'static str| {
            let request = signed_as(
                Request::builder()
                    .method(method)
                    .uri(format!("/_chan/extensions/echo/{CAPABILITY}/state"))
                    .header(header::ORIGIN, "null"),
                caller,
            )
            .body(Body::empty())
            .unwrap();
            let tunnel = tunnel.clone();
            async move {
                let response = tunnel.oneshot(request).await.expect("infallible router");
                let status = response.status();
                let body = to_bytes(response.into_body(), 1 << 16).await.unwrap();
                (status, String::from_utf8_lossy(&body).into_owned())
            }
        };

        for caller in ["nil", "empty"] {
            for method in [
                Method::GET,
                Method::POST,
                Method::PUT,
                Method::PATCH,
                Method::DELETE,
                Method::OPTIONS,
            ] {
                let (status, body) = send(method.clone(), caller).await;
                assert_eq!(status, StatusCode::UNAUTHORIZED, "{caller} {method}");
                assert_eq!(body, r#"{"error":"unauthorized"}"#, "{caller} {method}");
            }
        }
        let (status, body) = send(Method::GET, "grantee").await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "grantee GET: {body}");
    }

    #[tokio::test]
    async fn an_unknown_capability_404s_with_the_opaque_frame_cors_headers() {
        let (tenant, _shutdown_tx) = tenant();
        let app = extension_router(catalog(), tenant);

        let stale = "f".repeat(64);
        let request = Request::builder()
            .uri(format!("/_chan/extensions/echo/{stale}/app.js"))
            .header(header::ORIGIN, "null")
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(request).await.expect("stale capability");

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        // Without these the sandboxed frame reports the 404 as a CORS failure
        // and the real status never reaches the console.
        assert_eq!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .expect("ACAO on the 404"),
            "null"
        );
        assert_eq!(
            response
                .headers()
                .get(header::CACHE_CONTROL)
                .expect("no-store on the 404"),
            "private, no-store"
        );
        // Shaped like the gateway session gate's anti-enumeration 404.
        let body = to_bytes(response.into_body(), 1024).await.expect("body");
        assert_eq!(body.as_ref(), br#"{"error":"not found"}"#);
    }

    #[test]
    fn loggable_uri_redacts_every_query_bearer() {
        let cases = [
            ("/ws?t=secret".to_owned(), "/ws?t=[bearer]".to_owned()),
            (
                "/notes/ws?a=1&t=secret&b=%2f+".to_owned(),
                "/notes/ws?a=1&t=[bearer]&b=%2f+".to_owned(),
            ),
            (
                "/ws?t=first&&t=second&t=&last".to_owned(),
                "/ws?t=[bearer]&&t=[bearer]&t=[bearer]&last".to_owned(),
            ),
            (
                format!("/_chan/extensions/echo/{CAPABILITY}/app.js?t=secret"),
                "/_chan/extensions/echo/[capability]/app.js?t=[bearer]".to_owned(),
            ),
            (
                "/ws?a=%2f+&token=keep&t&xt=keep&&".to_owned(),
                "/ws?a=%2f+&token=keep&t&xt=keep&&".to_owned(),
            ),
            ("/ws?".to_owned(), "/ws?".to_owned()),
            (
                "https://localhost/ws?t=secret".to_owned(),
                "https://localhost/ws?t=[bearer]".to_owned(),
            ),
        ];
        let actual: Vec<_> = cases
            .iter()
            .map(|(raw, _)| loggable_uri(&raw.parse().unwrap()))
            .collect();
        let expected: Vec<_> = cases.iter().map(|(_, expected)| expected.clone()).collect();
        assert_eq!(actual, expected);
    }

    #[test]
    fn loggable_uri_redacts_the_capability_segment_everywhere_it_appears() {
        let u = |s: &str| s.parse::<axum::http::Uri>().unwrap();

        // Bare loopback form and the tunnel's tenant-prefixed form.
        assert_eq!(
            loggable_uri(&u(&format!(
                "/_chan/extensions/echo/{CAPABILITY}/app.js?v=1"
            ))),
            "/_chan/extensions/echo/[capability]/app.js?v=1"
        );
        assert_eq!(
            loggable_uri(&u(&format!("/notes/_chan/extensions/echo/{CAPABILITY}/"))),
            "/notes/_chan/extensions/echo/[capability]/"
        );

        // Everything else passes unchanged.
        for raw in [
            "/api/extensions",
            "/notes/api/graph?x=1",
            "/_chan/extensions/echo/not-a-capability/app.js",
        ] {
            assert_eq!(loggable_uri(&u(raw)), raw);
        }
    }

    mod refusal_envelopes {
        use super::*;

        async fn assert_refusal(response: Response, sentence: &str, code: &str) {
            assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
            assert_eq!(
                response
                    .headers()
                    .get(header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok()),
                Some("application/json"),
                "proxy refusal content type"
            );
            assert_eq!(
                to_bytes(response.into_body(), usize::MAX).await.unwrap(),
                format!(
                    "{{\"error\":{},\"code\":{}}}",
                    serde_json::to_string(sentence).unwrap(),
                    serde_json::to_string(code).unwrap()
                ),
                "exact proxy refusal body"
            );
        }

        fn app(url: &str, scope: &str) -> Router {
            let mut state = crate::state::test_support::make_test_state(false);
            Arc::get_mut(&mut state).unwrap().instance_id = scope.into();
            crate::router_with_extensions(
                state,
                ExtensionCatalog::for_test(vec![ExtensionEntry::for_test(
                    "echo",
                    "Echo",
                    url,
                    "upstream-secret",
                    CAPABILITY,
                )]),
            )
        }

        async fn websocket_refusal(app: Router) -> Response {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let result = reqwest::Client::new()
                .get(format!(
                    "http://{addr}/_chan/extensions/echo/{CAPABILITY}/ws"
                ))
                .header(header::CONNECTION, "Upgrade")
                .header(header::UPGRADE, "websocket")
                .header(header::SEC_WEBSOCKET_VERSION, "13")
                .header(header::SEC_WEBSOCKET_KEY, "dGhlIHNhbXBsZSBub25jZQ==")
                .timeout(Duration::from_secs(10))
                .send()
                .await;
            server.abort();
            let response = result.expect("the checked proxy must answer the upgrade request");
            let status = response.status();
            let headers = response.headers().clone();
            let bytes = response.bytes().await.unwrap();
            let mut response = Response::new(Body::from(bytes));
            *response.status_mut() = status;
            *response.headers_mut() = headers;
            response
        }

        #[tokio::test]
        async fn proxy_http_unavailable() {
            let response = app("http://127.0.0.1:9/", "scope")
                .oneshot(
                    Request::get(format!("/_chan/extensions/echo/{CAPABILITY}/state"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
                "null"
            );
            assert_refusal(response, "extension unavailable", "extension_unavailable").await;
        }
        #[tokio::test]
        async fn proxy_websocket_invalid_url() {
            assert_refusal(
                websocket_refusal(app("file:///tmp/extension", "scope")).await,
                "invalid extension websocket URL",
                "extension_websocket_url_invalid",
            )
            .await;
        }
        #[tokio::test]
        async fn proxy_websocket_invalid_scope() {
            assert_refusal(
                websocket_refusal(app("http://127.0.0.1:9/", "invalid\nscope")).await,
                "extension scope invalid",
                "extension_scope_invalid",
            )
            .await;
        }
        #[tokio::test]
        async fn proxy_websocket_unavailable() {
            assert_refusal(
                websocket_refusal(app("http://127.0.0.1:9/", "scope")).await,
                "extension unavailable",
                "extension_unavailable",
            )
            .await;
        }
        #[tokio::test]
        async fn proxy_websocket_request_error_mapper() {
            let result = extension_websocket_request(
                Err(tokio_tungstenite::tungstenite::Error::Io(
                    std::io::Error::other("invalid request"),
                )),
                "echo",
            );
            assert_refusal(
                *result.unwrap_err(),
                "extension unavailable",
                "extension_unavailable",
            )
            .await;
        }
        #[tokio::test]
        async fn proxy_websocket_origin_error_mapper() {
            let mut headers = HeaderMap::new();
            assert_refusal(
                *extension_websocket_headers(&mut headers, "scope", "invalid\norigin").unwrap_err(),
                "extension origin invalid",
                "extension_origin_invalid",
            )
            .await;
        }
        #[tokio::test]
        async fn proxy_websocket_timeout() {
            use tokio::io::AsyncReadExt;
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let (ready, received) = tokio::sync::oneshot::channel();
            let upstream = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut byte = [0];
                socket.read_exact(&mut byte).await.unwrap();
                ready.send(()).unwrap();
                std::future::pending::<()>().await;
            });
            let response =
                tokio::spawn(websocket_refusal(app(&format!("http://{addr}/"), "scope")));
            received.await.unwrap();
            tokio::time::pause();
            tokio::time::advance(EXTENSION_CONNECT_TIMEOUT + Duration::from_millis(1)).await;
            tokio::time::resume();
            let response = response.await.unwrap();
            upstream.abort();
            assert_refusal(response, "extension unavailable", "extension_unavailable").await;
        }

        #[tokio::test]
        async fn upstream_refusal_is_preserved_by_the_checked_proxy() {
            let bytes: &'static [u8] = b"extension refusal\0\xff\n";
            let upstream = Router::new().route(
                "/state",
                axum::routing::get(move || async move {
                    Response::builder()
                        .status(StatusCode::IM_A_TEAPOT)
                        .header(header::CONTENT_TYPE, "application/octet-stream")
                        .header("x-extension-refusal", "kept")
                        .body(Body::from(bytes))
                        .unwrap()
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server =
                tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
            let checked = app(&format!("http://{addr}/"), "scope");
            let result = tokio::spawn(
                checked.oneshot(
                    Request::get(format!("/_chan/extensions/echo/{CAPABILITY}/state"))
                        .body(Body::empty())
                        .unwrap(),
                ),
            )
            .await;
            server.abort();
            assert!(
                result.is_ok(),
                "the checked proxy must preserve an extension's own refusal"
            );
            let response = result.unwrap().unwrap();
            assert_eq!(response.status(), StatusCode::IM_A_TEAPOT);
            assert_eq!(
                response.headers()[header::CONTENT_TYPE],
                "application/octet-stream"
            );
            assert_eq!(response.headers()["x-extension-refusal"], "kept");
            assert_eq!(
                response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
                "null"
            );
            assert_eq!(
                to_bytes(response.into_body(), usize::MAX).await.unwrap(),
                bytes
            );
        }
    }

    #[tokio::test]
    async fn a_dead_upstream_502_is_cors_readable() {
        // catalog() points at 127.0.0.1:9 (nothing listens): the proxy
        // request fails and the handler answers 502. The namespace
        // policy must make that status readable from the frame — this
        // is the masked-502 half of the live incident class.
        let (tenant, _shutdown_tx) = tenant();
        let app = extension_router(catalog(), tenant);

        let request = Request::builder()
            .uri(format!("/_chan/extensions/echo/{CAPABILITY}/app.js"))
            .header(header::ORIGIN, "null")
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(request).await.expect("dead upstream");

        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .expect("ACAO on the 502"),
            "null"
        );
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            "private, no-store"
        );
    }

    #[tokio::test]
    async fn a_websocket_rejection_is_cors_readable() {
        // An upgrade request missing its Sec-WebSocket-Key is refused
        // by the extractor before any proxying; the rejection leaves
        // the namespace carrying the policy like every other response.
        let (tenant, _shutdown_tx) = tenant();
        let app = extension_router(catalog(), tenant);

        let request = Request::builder()
            .uri(format!("/_chan/extensions/echo/{CAPABILITY}/socket"))
            .header(header::ORIGIN, "null")
            .header(header::UPGRADE, "websocket")
            .header(header::CONNECTION, "Upgrade")
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(request).await.expect("ws rejection");

        assert!(
            response.status().is_client_error(),
            "malformed upgrade must be refused, got {}",
            response.status()
        );
        assert_eq!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .expect("ACAO on the WS rejection"),
            "null"
        );
    }
}
