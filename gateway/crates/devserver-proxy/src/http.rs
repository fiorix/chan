use std::sync::{Arc, Mutex};
use std::time::Instant;

use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get;
use axum::Router;
use tokio::sync::{watch, Semaphore};
use tower_http::trace::TraceLayer;

use crate::config::Config;
use crate::entry_replay::EntryReplayCache;
use crate::registry::Registry;
use crate::session_store::SessionStore;

/// Shared proxy configuration, registry, readiness, session store, and entry-replay cache. The proxy reads its own `__Host-devserver_gate` session and `__Host-devserver_csrf` cookies.
#[derive(Clone)]
pub struct AppState {
    pub cfg: Arc<Config>,
    pub registry: Registry,
    pub readiness: watch::Receiver<bool>,
    pub sessions: SessionStore,
    pub entry_replays: EntryReplayCache,
}

pub fn router(
    cfg: Arc<Config>,
    registry: Registry,
    readiness: watch::Receiver<bool>,
    sessions: SessionStore,
) -> Router {
    let state = AppState {
        entry_replays: EntryReplayCache::new(cfg.entry_replay_max_active),
        cfg,
        registry,
        readiness,
        sessions,
    };
    Router::new()
        // Liveness and control readiness exist only on the configured
        // apex. The handlers enforce Host because axum routes are not
        // host-specific and wildcard tenant traffic shares this listener.
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        // The fallback dispatches on Host. The configured tunnel apex
        // (proxy.example.com) only carries health/readiness; everything
        // else 404s. The node wildcard ({user}--{disc}.p1.proxy.example.com)
        // hands off to the proxy module.
        .fallback(dispatch)
        .with_state(state)
        // The default make-span records the raw URI; the extension
        // capability lane carries a bearer credential in the path, so
        // spans go through the redacting formatter instead.
        .layer(
            TraceLayer::new_for_http().make_span_with(|request: &axum::http::Request<_>| {
                tracing::debug_span!(
                    "request",
                    method = %request.method(),
                    uri = %crate::proxy::loggable_uri(request.uri()),
                    version = ?request.version(),
                )
            }),
        )
}

const TLS_ASK_MAX_CONCURRENT: usize = 64;
const TLS_ASK_RATE_BURST: f64 = 64.0;
const TLS_ASK_RATE_REFILL_PER_SEC: f64 = 32.0;

#[derive(Clone)]
struct TlsAskRateLimiter {
    inner: Arc<Mutex<TlsAskRateState>>,
    capacity: f64,
    refill_per_sec: f64,
}

struct TlsAskRateState {
    tokens: f64,
    last: Instant,
}

impl TlsAskRateLimiter {
    fn new(capacity: f64, refill_per_sec: f64) -> Self {
        Self {
            inner: Arc::new(Mutex::new(TlsAskRateState {
                tokens: capacity,
                last: Instant::now(),
            })),
            capacity,
            refill_per_sec,
        }
    }

    fn try_admit(&self, now: Instant) -> bool {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let elapsed = now.saturating_duration_since(st.last).as_secs_f64();
        st.tokens = (st.tokens + elapsed * self.refill_per_sec).min(self.capacity);
        st.last = now;
        if st.tokens >= 1.0 {
            st.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

#[derive(Clone)]
struct TlsAskState {
    cfg: Arc<Config>,
    registry: Registry,
    readiness: watch::Receiver<bool>,
    concurrency: Arc<Semaphore>,
    rate_limiter: TlsAskRateLimiter,
}

/// Internal router for on-demand TLS admission (`TLS_ASK_BIND_ADDR`).
///
/// Serves only `GET /tls-ask?domain=<host>` on its own dedicated listener,
/// never mounted on the public `BIND_ADDR` router. Returns `200 OK` only when
/// the proxy is `FleetReady` and `domain` is a strict DNS hostname naming an
/// exact `{user}--{disc}` live tunnel registered on this node. Bare `{user}`
/// hosts, the apex host, unknown prefixes, malformed inputs and extra query
/// parameters are rejected so the edge cannot be used for username enumeration
/// or unbounded certificate issuance. Concurrent probes and sustained request
/// rates are bounded before consulting the tunnel registry.
pub fn tls_ask_router(
    cfg: Arc<Config>,
    registry: Registry,
    readiness: watch::Receiver<bool>,
) -> Router {
    tls_ask_router_with_limits(
        cfg,
        registry,
        readiness,
        TLS_ASK_MAX_CONCURRENT,
        TLS_ASK_RATE_BURST,
        TLS_ASK_RATE_REFILL_PER_SEC,
    )
}

fn tls_ask_router_with_limits(
    cfg: Arc<Config>,
    registry: Registry,
    readiness: watch::Receiver<bool>,
    max_concurrent: usize,
    rate_burst: f64,
    rate_refill_per_sec: f64,
) -> Router {
    let state = TlsAskState {
        cfg,
        registry,
        readiness,
        concurrency: Arc::new(Semaphore::new(max_concurrent)),
        rate_limiter: TlsAskRateLimiter::new(rate_burst, rate_refill_per_sec),
    };
    Router::new()
        .route("/tls-ask", get(tls_ask))
        .with_state(state)
        .layer(
            TraceLayer::new_for_http().make_span_with(|request: &axum::http::Request<_>| {
                tracing::debug_span!(
                    "tls_ask",
                    method = %request.method(),
                    path = %request.uri().path(),
                )
            }),
        )
}

async fn tls_ask(State(state): State<TlsAskState>, req: Request) -> Response {
    let Ok(_permit) = state.concurrency.try_acquire() else {
        return tls_ask_response(StatusCode::SERVICE_UNAVAILABLE, "busy");
    };
    if !state.rate_limiter.try_admit(Instant::now()) {
        return tls_ask_response(StatusCode::TOO_MANY_REQUESTS, "rate limited");
    }
    if !*state.readiness.borrow() {
        return tls_ask_response(StatusCode::SERVICE_UNAVAILABLE, "not ready");
    }
    let Some(domain) = extract_single_domain_query(req.uri().query()) else {
        return tls_ask_response(StatusCode::NOT_FOUND, "not found");
    };
    if !is_valid_dns_hostname(&domain) {
        return tls_ask_response(StatusCode::NOT_FOUND, "not found");
    }
    let Some((user, Some(disc))) = state.cfg.parse_wildcard_host(&domain) else {
        return tls_ask_response(StatusCode::NOT_FOUND, "not found");
    };
    if state
        .registry
        .has_unique_user_devserver_by_prefix(&user, &disc)
    {
        tls_ask_response(StatusCode::OK, "ok")
    } else {
        tls_ask_response(StatusCode::NOT_FOUND, "not found")
    }
}

fn tls_ask_response(status: StatusCode, body: &'static str) -> Response {
    let mut response = (status, body).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response
}

fn extract_single_domain_query(query: Option<&str>) -> Option<String> {
    let query = query?;
    let mut found: Option<String> = None;
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        if key != "domain" || found.is_some() {
            return None;
        }
        found = Some(value.into_owned());
    }
    found
}

fn is_valid_dns_hostname(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 {
        return false;
    }
    let mut label_count = 0usize;
    for label in host.split('.') {
        if label.is_empty() || label.len() > 63 {
            return false;
        }
        let bytes = label.as_bytes();
        if !bytes[0].is_ascii_alphanumeric() || !bytes[bytes.len() - 1].is_ascii_alphanumeric() {
            return false;
        }
        if !bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
        {
            return false;
        }
        label_count += 1;
    }
    label_count >= 2
}

async fn healthz(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if request_is_apex(&state, &headers) {
        (StatusCode::OK, "ok").into_response()
    } else {
        (StatusCode::NOT_FOUND, "not found").into_response()
    }
}

async fn readyz(State(state): State<AppState>, headers: HeaderMap) -> StatusCode {
    if !request_is_apex(&state, &headers) {
        StatusCode::NOT_FOUND
    } else if *state.readiness.borrow() {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    }
}

fn request_is_apex(state: &AppState, headers: &HeaderMap) -> bool {
    headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|host| state.cfg.is_apex(host))
}

/// Host-keyed dispatch. The router has no static routes for the
/// wildcard surface (`/`, `/{workspace}`, `/{workspace}/*`) because every
/// request to a wildcard host must first parse `{user}` out of the
/// header. axum's per-host routing requires the same layer stack on
/// each route, so we resolve at the request level instead.
///
/// We deliberately do NOT use axum's `Host` extractor: it consults
/// `Forwarded` and `X-Forwarded-Host` before the actual `Host`
/// header. Both are client-controllable on this listener (nginx may
/// scrub them, but the gateway must not assume so), and that
/// extractor would let a hostile client route their request to a
/// different tenant's wildcard surface by spoofing XFH. We read the
/// raw `Host` header directly here.
async fn dispatch(State(state): State<AppState>, req: Request) -> Response {
    let cfg = &state.cfg;
    let host = match req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
    {
        Some(h) => h.to_string(),
        None => return (StatusCode::BAD_REQUEST, "missing host").into_response(),
    };
    // Apex: only health/readiness routes are wired explicitly; this
    // fallback says everything else on the apex is 404.
    if cfg.is_apex(&host) {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    }
    let Some((user, disc)) = cfg.parse_wildcard_host(&host) else {
        // Host header that is neither the apex nor a recognized
        // wildcard subdomain (a malformed `--` disc form included).
        // Reject so a misrouted public listener doesn't expose the
        // proxy by accident.
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };

    // Wildcard root `/`: an UNAUTHENTICATED bare-domain hit bounces to the
    // dashboard front door (gw.{domain}/workspaces in prod, configurable
    // via DASHBOARD_URL) -- devserver-proxy renders no UI of its own, and an
    // unauthenticated launcher can't call `/api/library/*` (it needs the
    // session cookie), so the dashboard is where you sign in and Open.
    //
    // A root request that DOES carry a `__Host-devserver_gate` session cookie is a
    // whole-devserver open: fall
    // through to the gate, which forwards `/` to the devserver root where
    // the launcher SPA is served. `proxy::handle` is segment-preserving, so
    // `/` forwards unchanged.
    let path = req.uri().path();
    if (path == "/" || path.is_empty())
        && !crate::proxy::has_gate_credential(req.uri(), req.headers())
    {
        return Redirect::to(&cfg.dashboard_url).into_response();
    }

    // Otherwise hand off to the proxy module. It resolves the
    // devserver (disc prefix or gate credential) and applies the gate.
    crate::proxy::handle(state.clone(), user, disc, req).await
}

// dashboard_url derivation lives in Config::from_env; the
// dispatcher just reads cfg.dashboard_url here.

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Method;
    use devserver_control_proto::{
        AdmissionLeaseSigner, AdmissionLeaseVerifier, CanonicalOrigin, ProxyId,
    };
    use tower::ServiceExt;

    fn test_cfg() -> Arc<Config> {
        Arc::new(Config {
            bind_addr: "127.0.0.1:7002".parse().unwrap(),
            tunnel_bind_addr: "127.0.0.1:7100".parse().unwrap(),
            tls_ask_bind_addr: Some("127.0.0.1:7005".parse().unwrap()),
            apex_host: "p1.proxy.chan.app".into(),
            wildcard_suffix: ".p1.proxy.chan.app".into(),
            identity_url: "http://127.0.0.1:7000/".parse().unwrap(),
            identity_auth_token: "x".into(),
            dashboard_url: "https://gw.chan.app/workspaces".into(),
            identity_origin: CanonicalOrigin::parse("https://gw.chan.app").unwrap(),
            entry_verifiers: {
                let signer = gateway_common::devserver_gate::EntrySigner::from_base64(
                    "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
                )
                .unwrap();
                gateway_common::devserver_gate::EntryVerifierRing::from_base64_list(
                    &signer.verifying_key_base64(),
                )
                .unwrap()
            },
            admission_lease_verifier: {
                let signer = AdmissionLeaseSigner::from_base64(
                    "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
                )
                .unwrap();
                AdmissionLeaseVerifier::from_base64(&signer.verifying_key_base64()).unwrap()
            },
            control_url: "http://127.0.0.1:7101/".parse().unwrap(),
            proxy_token: "x".into(),
            proxy_id: ProxyId::parse("p1").unwrap(),
            proxy_base_url: CanonicalOrigin::parse("https://p1.proxy.chan.app").unwrap(),
            max_response_bytes: None,
            max_request_bytes: None,
            request_timeout: None,
            ws_idle_timeout: crate::config::DEFAULT_WS_IDLE_TIMEOUT,
            session_max_active: 10_000,
            session_lifetime: std::time::Duration::from_secs(3600),
            entry_replay_max_active: 10_000,
            forwarded_proto: "https".into(),
        })
    }

    #[test]
    fn strict_dns_hostname_rejects_ports_and_malformed_labels() {
        assert!(is_valid_dns_hostname(
            "alice--0123456789ab.p1.proxy.chan.app"
        ));
        assert!(is_valid_dns_hostname(
            "Alice--0123456789AB.P1.Proxy.Chan.App"
        ));
        assert!(!is_valid_dns_hostname(""));
        assert!(!is_valid_dns_hostname("localhost"));
        assert!(!is_valid_dns_hostname(
            "alice--0123456789ab.p1.proxy.chan.app:443"
        ));
        assert!(!is_valid_dns_hostname(
            "alice--0123456789ab.p1.proxy.chan.app."
        ));
        assert!(!is_valid_dns_hostname(
            ".alice--0123456789ab.p1.proxy.chan.app"
        ));
        assert!(!is_valid_dns_hostname("alice..p1.proxy.chan.app"));
        assert!(!is_valid_dns_hostname(
            "-alice--0123456789ab.p1.proxy.chan.app"
        ));
        assert!(!is_valid_dns_hostname(
            "alice--0123456789ab-.p1.proxy.chan.app"
        ));
        assert!(!is_valid_dns_hostname(&format!(
            "{}.example.com",
            "a".repeat(64)
        )));
        assert!(!is_valid_dns_hostname(&format!(
            "{}.{}.{}.{}.com",
            "a".repeat(63),
            "b".repeat(63),
            "c".repeat(63),
            "d".repeat(63)
        )));
    }

    #[test]
    fn extract_single_domain_query_requires_exact_single_param() {
        assert_eq!(
            extract_single_domain_query(Some("domain=a.example.com")).as_deref(),
            Some("a.example.com")
        );
        assert_eq!(extract_single_domain_query(None), None);
        assert_eq!(extract_single_domain_query(Some("")), None);
        assert_eq!(
            extract_single_domain_query(Some("domain=a.example.com&domain=b.example.com")),
            None
        );
        assert_eq!(
            extract_single_domain_query(Some("domain=a.example.com&extra=1")),
            None
        );
        assert_eq!(
            extract_single_domain_query(Some("other=a.example.com")),
            None
        );
    }

    #[tokio::test]
    async fn tls_ask_fails_closed_when_not_ready_or_unknown() {
        let cfg = test_cfg();
        let registry = Registry::new();
        let (tx, rx) = watch::channel(false);
        let app = tls_ask_router(cfg, registry, rx);

        let unready = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/tls-ask?domain=alice--0123456789ab.p1.proxy.chan.app")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unready.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            unready.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );

        let _ = tx.send(true);
        for uri in [
            "/tls-ask",
            "/tls-ask?domain=",
            "/tls-ask?domain=p1.proxy.chan.app",
            "/tls-ask?domain=alice.p1.proxy.chan.app",
            "/tls-ask?domain=alice--0123456789ab.p1.proxy.chan.app",
            "/tls-ask?domain=alice--0123456789ab.p1.proxy.chan.app:443",
            "/tls-ask?domain=alice--0123456789ab.p1.proxy.chan.app&extra=1",
            "/other",
        ] {
            let res = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::GET)
                        .uri(uri)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::NOT_FOUND, "uri={uri}");
        }

        let post = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/tls-ask?domain=alice--0123456789ab.p1.proxy.chan.app")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(post.status(), StatusCode::METHOD_NOT_ALLOWED);
    }

    #[tokio::test]
    async fn tls_ask_enforces_rate_and_concurrency_limits() {
        let cfg = test_cfg();
        let registry = Registry::new();
        let (_tx, rx) = watch::channel(true);

        let limited =
            tls_ask_router_with_limits(cfg.clone(), registry.clone(), rx.clone(), 4, 2.0, 0.0);
        for expected in [
            StatusCode::NOT_FOUND,
            StatusCode::NOT_FOUND,
            StatusCode::TOO_MANY_REQUESTS,
        ] {
            let res = limited
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::GET)
                        .uri("/tls-ask?domain=alice--0123456789ab.p1.proxy.chan.app")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(res.status(), expected);
        }

        let zero_concurrency = tls_ask_router_with_limits(cfg, registry, rx, 0, 10.0, 10.0);
        let busy = zero_concurrency
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/tls-ask?domain=alice--0123456789ab.p1.proxy.chan.app")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(busy.status(), StatusCode::SERVICE_UNAVAILABLE);
    }
}
