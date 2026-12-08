use std::collections::BTreeMap;
use std::str::FromStr;
use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use chrono::{DateTime, TimeDelta, Utc};
use gateway_common::validators::{valid_username, MAX_USERNAME_EDITS};
use oauth2::PkceCodeVerifier;
use rustrict::CensorStr;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use subtle::ConstantTimeEq;
use tower_http::trace::TraceLayer;
use tower_sessions::{
    cookie::time::Duration, session::Id as TowerSessionId, Expiry, Session, SessionManagerLayer,
    SessionStore,
};
use tower_sessions_sqlx_store::PostgresStore;
use uuid::Uuid;

use crate::api_tokens::{
    ApiToken, ApiTokenService, AuditEntry, CreatedToken, GivenBack, NewToken, PresentedToken,
    RequestMeta, TokenOrigin, ValidatedToken, ACTION_REVOKED_DESKTOP, ACTION_REVOKED_MOBILE,
    DEFAULT_TOKEN_SCOPES,
};
use crate::config::Config;
use crate::error::{Error, Result};
use crate::profile_client::{DevserverGrant, IncomingShare, OwnedDevserverSummary, User};
use crate::static_files;
use crate::token_throttle::TokenThrottle;

/// Production session cookie. `__Host-` requires Secure, `Path=/`, and
/// no `Domain`; tower-sessions defaults to `Path=/` with no `Domain`,
/// and `COOKIE_SECURE` supplies Secure.
const SESSION_COOKIE: &str = "__Host-id_session";
/// Session cookie for `COOKIE_SECURE=false` runs. Browsers reject
/// `__Host-` names without Secure, so an insecure dev session must use
/// a visibly test-only name instead of squatting the production one.
const SESSION_COOKIE_INSECURE_DEV: &str = "id_session_insecure_dev";

/// The `__Host-` production name is only legal on Secure cookies; an
/// insecure run gets the visibly test-only name instead.
fn session_cookie_name(cookie_secure: bool) -> &'static str {
    if cookie_secure {
        SESSION_COOKIE
    } else {
        SESSION_COOKIE_INSECURE_DEV
    }
}
const KEY_USER: &str = "user_id";
const KEY_AUTHENTICATED_AT: &str = "authenticated_at";
const KEY_PENDING: &str = "pending_oauth";
/// Optional post-login redirect target. Set by the share landing
/// when an unauthenticated user lands on `/s/{owner}/{workspace}` so the
/// OAuth callback can resume the flow instead of dropping the user
/// at the dashboard. Stored as a relative path; the callback
/// validates the prefix before using it.
const KEY_POST_LOGIN_REDIRECT: &str = "post_login_redirect";

#[derive(Clone)]
pub struct AppState {
    pub cfg: Arc<Config>,
    pub api_tokens: ApiTokenService,
    /// Per-token-fingerprint rate limiter applied to
    /// /internal/v1/tokens/validate: a defense-in-depth twin of
    /// devserver-proxy's throttle. That throttle meters dial and
    /// lease-refresh validation but not the Hello-name announcement.
    /// This bucket meters announcements too, so a fresh fingerprint's
    /// immediate announcement can be refused here
    /// (`IdentityValidator::announce_devserver_name` spaces its retries
    /// for that). Throttled requests come back as 401 so they are
    /// indistinguishable from "unknown token" on the wire.
    pub token_throttle: TokenThrottle,
    /// One-time desktop-authorize redemption codes; written by the
    /// confirm handler, consumed by `/desktop/authorize/redeem`.
    pub desktop_redemptions: crate::desktop_authorize::RedemptionStore,
    /// One-time mobile-authorize redemption codes; written by
    /// `/mobile/authorize/confirm`, consumed only by
    /// `/mobile/authorize/redeem`.
    pub mobile_redemptions: crate::desktop_authorize::RedemptionStore,
    /// Which hosts the peer-list route refused and when it last said so,
    /// so an agent polling into the refusal is logged at a bounded rate.
    pub wireguard_refusals: crate::wireguard::RefusedPolls,
    pub pool: PgPool,
    pub session_store: PostgresStore,
}

/// Reserved usernames. Anything that could collide with an existing
/// or future top-level path under the identity origin (gw.{domain})
/// goes here. Must stay sorted: the lookup is a binary_search
/// (test-pinned). Kept short on
/// purpose; profanity / leet-speak is handled separately by the
/// rustrict pass.
const RESERVED_USERNAMES: &[&str] = &[
    "admin",
    "administrator",
    "api",
    "app",
    "auth",
    "billing",
    "blog",
    "chan",
    "dashboard",
    "desktop",
    "developer",
    "developers",
    "devserver",
    "docs",
    "help",
    "id",
    "identity",
    "internal",
    "login",
    "logout",
    "me",
    "mobile",
    "oauth",
    "owner",
    "profile",
    "public",
    "root",
    "settings",
    "signed-in",
    "signin",
    "signup",
    "staff",
    "static",
    "status",
    "support",
    "system",
    "team",
    "user",
    "users",
    "workspace",
    "workspaces",
    "www",
];

#[derive(Debug, Deserialize, Serialize)]
struct PendingOauth {
    provider: String,
    state: String,
    verifier: String,
    /// The OpenID Connect nonce the ID token must echo. Defaulted so a
    /// record written by a build without it still reads; a provider that
    /// needs one refuses the callback when it is absent.
    #[serde(default)]
    nonce: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct AuthStartQuery {
    return_to: Option<String>,
}

pub fn router(
    cfg: Arc<Config>,
    store: PostgresStore,
    api_tokens: ApiTokenService,
    token_throttle: TokenThrottle,
) -> Router {
    let (public, internal) = routers(cfg, store, api_tokens, token_throttle);
    public.merge(internal)
}

/// Build physically separate public and internal applications. Production
/// serves these on distinct listeners; the combined [`router`] remains only
/// as a test harness convenience for suites that exercise both surfaces.
pub fn routers(
    cfg: Arc<Config>,
    store: PostgresStore,
    api_tokens: ApiTokenService,
    token_throttle: TokenThrottle,
) -> (Router, Router) {
    // Host-only on the identity origin: no Domain attribute, so the cookie
    // does not propagate to the proxy fleet's tenant origins. The
    // devserver-gate handoff covers the cross-service auth need; see
    // crates/identity/design.md. The `__Host-` name additionally makes
    // the browser reject any Domain-carrying shadow of it, which
    // is why the insecure dev fallback must use a different name.
    let session_layer = SessionManagerLayer::new(store.clone())
        .with_name(session_cookie_name(cfg.cookie_secure))
        .with_secure(cfg.cookie_secure)
        .with_http_only(true)
        .with_same_site(tower_sessions::cookie::SameSite::Lax)
        .with_expiry(Expiry::OnInactivity(Duration::days(30)));

    let pool = api_tokens.pool().clone();
    let state = AppState {
        cfg,
        api_tokens,
        token_throttle,
        desktop_redemptions: Default::default(),
        mobile_redemptions: Default::default(),
        wireguard_refusals: Default::default(),
        pool,
        session_store: store,
    };

    // PAT validation and OAuth-session lookup use separate internal
    // credentials. Each route stays on a sub-router so the session layer
    // does not load a caller cookie implicitly.
    //
    // No per-IP rate limit here. The only caller is devserver-proxy,
    // so a governor at this hop sees one peer IP regardless of how
    // many distinct clients are probing tokens upstream: a single
    // global bucket that can lock out legitimate `chan devserver`
    // handshakes while leaving real attacker shape invisible. The
    // primary PAT brute-force gate sits in devserver-proxy, keyed on
    // a hash of the candidate token; `token_throttle` inside the
    // validate handler is its defense-in-depth twin.
    let validation_internal = Router::new()
        .route("/internal/v1/tokens/validate", post(validate_token))
        .route_layer(middleware::from_fn_with_state(state.clone(), internal_auth));
    let session_internal = Router::new()
        .route("/internal/v1/sessions/whoami", post(session_whoami))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            session_internal_auth,
        ));

    // Operator-only routes accept IDENTITY_ADMIN_TOKEN. Account composite
    // routes accept either that operator token or IDENTITY_ACCOUNT_ADMIN_TOKEN.
    let operator_admin = Router::new()
        .route("/admin/v1/tokens", post(admin_tokens_create))
        .route(
            "/admin/v1/tokens/{token_id}/revoke",
            post(admin_tokens_revoke),
        )
        .route("/admin/v1/sessions", get(admin_list_oauth_sessions))
        .route(
            "/admin/v1/sessions/{admin_session_id}/revoke",
            post(admin_revoke_oauth_session),
        )
        .route(
            "/admin/v1/users/{user_id}/sessions/revoke",
            post(admin_revoke_user_oauth_sessions),
        )
        .route(
            "/admin/v1/sessions/overview",
            get(admin_oauth_session_overview),
        )
        .route(
            "/admin/v1/users/by-oidc-subject",
            get(admin_user_by_oidc_subject),
        )
        .route("/admin/v1/fleet", get(admin_get_fleet))
        .route("/admin/v1/fleet/pause", post(admin_pause_fleet))
        .route("/admin/v1/fleet/resume", post(admin_resume_fleet))
        .route_layer(middleware::from_fn_with_state(state.clone(), admin_auth));
    let account_admin = Router::new()
        .route(
            "/admin/v1/users/{user_id}/access/revoke",
            post(admin_revoke_user_access),
        )
        .route(
            "/admin/v1/users/{user_id}",
            axum::routing::delete(admin_delete_user),
        )
        .route(
            "/admin/v1/users/{user_id}/devserver-policy",
            get(admin_get_devserver_policy).put(admin_put_devserver_policy),
        )
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            account_admin_auth,
        ));

    let wireguard_internal = Router::new()
        .route("/internal/v1/wireguard/peers", get(crate::wireguard::peers))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            crate::wireguard::authenticate,
        ));

    let internal = validation_internal
        .merge(session_internal)
        .merge(wireguard_internal)
        .merge(operator_admin)
        .merge(account_admin)
        .with_state(state.clone())
        .layer(TraceLayer::new_for_http());

    let public = Router::new()
        .route("/healthz", get(healthz))
        .route(crate::signed_in::PATH, get(crate::signed_in::page))
        // chan-desktop's post-consent landing is a GET (or HEAD); every
        // other method is the SPA exactly as the router's fallback answers it,
        // which `any` keeps free of the `Allow` header a `get` route adds.
        .route(
            "/profile",
            axum::routing::any(static_files::handler).get(crate::signed_in::profile),
        )
        // Never let the SPA fallback make a public probe of the internal
        // namespace look successful. The real handlers exist only in the
        // separately served internal router.
        .route("/internal", axum::routing::any(public_internal_not_found))
        .route(
            "/internal/{*path}",
            axum::routing::any(public_internal_not_found),
        )
        .route("/.well-known/chan-gateway", get(gateway_discovery))
        .route("/auth/{provider}", get(auth_start))
        .route("/auth/{provider}/callback", get(auth_callback))
        .route("/api/providers", get(providers_list))
        .route("/api/me", get(me))
        .route("/api/me/username", patch(update_username))
        .route("/api/logout", post(logout))
        .route("/api/profile", axum::routing::delete(delete_profile))
        .route("/api/tokens", get(tokens_list).post(tokens_create))
        .route("/api/tokens/{id}", axum::routing::delete(tokens_revoke))
        .route("/api/tokens/{id}/audit", get(tokens_audit))
        .route("/api/devservers/owned", get(devservers_owned))
        .route("/api/devservers/incoming", get(devservers_incoming))
        .route(
            "/api/devservers/{devserver_id}/grants",
            get(devserver_grants_list).post(devserver_grants_create),
        )
        .route(
            "/api/grants/{id}",
            axum::routing::delete(devserver_grants_delete),
        )
        .route("/s/{owner}", get(share_landing_root))
        .route("/s/{owner}/{workspace}", get(share_landing))
        .route(
            "/desktop/authorize",
            get(crate::desktop_authorize::authorize),
        )
        .route(
            "/desktop/authorize/consent",
            get(crate::desktop_authorize::consent),
        )
        .route(
            "/desktop/authorize/confirm",
            post(crate::desktop_authorize::confirm),
        )
        .route(
            "/desktop/authorize/redeem",
            post(crate::desktop_authorize::redeem),
        )
        .route("/desktop/v1/devserver/entry", post(desktop_devserver_entry))
        .route("/desktop/v1/devservers", get(crate::desktop_roster::roster))
        .route(
            "/desktop/v1/token",
            axum::routing::delete(desktop_token_revoke),
        )
        .route("/mobile/authorize", get(crate::mobile_authorize::authorize))
        .route(
            "/mobile/authorize/consent",
            get(crate::mobile_authorize::consent),
        )
        .route(
            "/mobile/authorize/confirm",
            post(crate::mobile_authorize::confirm),
        )
        .route(
            "/mobile/authorize/redeem",
            post(crate::mobile_authorize::redeem),
        )
        .route("/mobile/v1/devserver/entry", post(mobile_devserver_entry))
        .route(
            "/mobile/v1/devservers",
            get(crate::desktop_roster::mobile_roster),
        )
        .route(
            "/mobile/v1/token",
            axum::routing::delete(mobile_token_revoke),
        )
        .route(
            "/devserver/v1/wireguard/enroll",
            post(crate::wireguard::devserver_enroll),
        )
        .fallback(static_files::handler)
        .with_state(state)
        .layer(session_layer)
        .layer(TraceLayer::new_for_http().make_span_with(public_request_span));

    (public, internal)
}

/// The span the public router's trace layer opens per request: DEBUG with
/// the method, URI and version, as tower-http's default is, except that an
/// OAuth callback records its path alone. Its query carries the
/// authorization code and the state.
fn public_request_span(request: &axum::http::Request<axum::body::Body>) -> tracing::Span {
    let uri = request.uri();
    let path = uri.path();
    let is_callback = path.starts_with("/auth/") && path.ends_with("/callback");
    let shown: &dyn std::fmt::Display = if is_callback { &path } else { uri };
    tracing::debug_span!(
        "request",
        method = %request.method(),
        uri = %shown,
        version = ?request.version(),
    )
}

async fn healthz() -> &'static str {
    "ok"
}

async fn public_internal_not_found() -> StatusCode {
    StatusCode::NOT_FOUND
}

#[derive(Debug, Serialize)]
struct GatewayDiscovery {
    kind: &'static str,
    api_version: u32,
    identity_origin: String,
    desktop_authorize_url: String,
    desktop_entry_url: String,
    /// Account-mode roster (`GET`, PAT bearer with `desktop.account`).
    /// Presence tells a desktop this gateway supports account-level
    /// authorize; a gateway without the key reads as connect-mode only.
    roster_url: String,
    mobile_authorize_url: String,
    mobile_entry_url: String,
    mobile_roster_url: String,
    devserver_proxy_origin: String,
    devserver_proxy_host_depth: u8,
    tunnel_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    wireguard: Option<crate::wireguard::Discovery>,
}

async fn gateway_discovery(State(state): State<AppState>) -> Result<Json<GatewayDiscovery>> {
    let identity_origin = state.cfg.base_url.origin().ascii_serialization();
    let devserver_proxy_origin = state
        .cfg
        .devserver_proxy_origin
        .origin()
        .ascii_serialization();
    let tunnel_origin = state
        .cfg
        .devserver_tunnel_origin
        .origin()
        .ascii_serialization();
    Ok(Json(GatewayDiscovery {
        kind: "chan-gateway",
        api_version: 1,
        identity_origin,
        desktop_authorize_url: state
            .cfg
            .base_url
            .join("/desktop/authorize")
            .map_err(|e| Error::Anyhow(anyhow::anyhow!("discovery authorize url: {e}")))?
            .to_string(),
        desktop_entry_url: state
            .cfg
            .base_url
            .join("/desktop/v1/devserver/entry")
            .map_err(|e| Error::Anyhow(anyhow::anyhow!("discovery entry url: {e}")))?
            .to_string(),
        roster_url: state
            .cfg
            .base_url
            .join("/desktop/v1/devservers")
            .map_err(|e| Error::Anyhow(anyhow::anyhow!("discovery roster url: {e}")))?
            .to_string(),
        mobile_authorize_url: state
            .cfg
            .base_url
            .join("/mobile/authorize")
            .map_err(|e| Error::Anyhow(anyhow::anyhow!("discovery mobile authorize url: {e}")))?
            .to_string(),
        mobile_entry_url: state
            .cfg
            .base_url
            .join("/mobile/v1/devserver/entry")
            .map_err(|e| Error::Anyhow(anyhow::anyhow!("discovery mobile entry url: {e}")))?
            .to_string(),
        mobile_roster_url: state
            .cfg
            .base_url
            .join("/mobile/v1/devservers")
            .map_err(|e| Error::Anyhow(anyhow::anyhow!("discovery mobile roster url: {e}")))?
            .to_string(),
        devserver_proxy_origin,
        devserver_proxy_host_depth: 2,
        tunnel_url: format!("{tunnel_origin}{}", chan_tunnel_proto::TUNNEL_PATH),
        wireguard: state
            .cfg
            .wireguard
            .as_ref()
            .map(|config| config.discovery_for(&state.cfg.base_url))
            .transpose()?,
    }))
}

async fn auth_start(
    State(state): State<AppState>,
    Path(provider): Path<String>,
    Query(query): Query<AuthStartQuery>,
    session: Session,
) -> Result<Response> {
    let p = state.cfg.provider(&provider).ok_or(Error::NotFound)?;
    // Refuse a bad destination before the provider does any work: starting
    // a sign-in can reach the provider's issuer.
    let return_to = query
        .return_to
        .map(|raw| validate_return_to(&state.cfg.base_url, &raw))
        .transpose()?;
    let redirect = state.cfg.redirect_uri(p.name());
    let request = p.authorize(&redirect).await?;
    session
        .insert(
            KEY_PENDING,
            &PendingOauth {
                provider: p.name().to_string(),
                state: request.csrf.secret().clone(),
                verifier: request.verifier.secret().clone(),
                nonce: request.nonce,
            },
        )
        .await
        .map_err(|e| Error::Anyhow(anyhow::anyhow!("session insert: {e}")))?;
    if let Some(return_to) = return_to {
        session
            .insert(KEY_POST_LOGIN_REDIRECT, &return_to)
            .await
            .map_err(|e| Error::Anyhow(anyhow::anyhow!("session insert: {e}")))?;
    }
    Ok(Redirect::to(request.url.as_str()).into_response())
}

#[derive(Debug, Deserialize)]
struct CallbackParams {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

async fn auth_callback(
    State(state): State<AppState>,
    Path(provider): Path<String>,
    Query(q): Query<CallbackParams>,
    headers: HeaderMap,
    session: Session,
) -> Result<Redirect> {
    // Bound the entire callback at 15s. The provider's `state` lifetime
    // and the user's patience both run out well before the worst-case
    // sum of sequential profile-service awaits (exchange + upsert +
    // flags + audit + cycle_id + insert + audit + claim_grants), so a
    // slow profile cannot strand the OAuth window.
    match tokio::time::timeout(
        std::time::Duration::from_secs(15),
        auth_callback_inner(state, provider, q, headers, session),
    )
    .await
    {
        Ok(r) => r,
        Err(_) => {
            tracing::warn!("auth_callback exceeded 15s deadline");
            Err(Error::Anyhow(anyhow::anyhow!("auth_callback timed out")))
        }
    }
}

async fn auth_callback_inner(
    state: AppState,
    provider: String,
    q: CallbackParams,
    headers: HeaderMap,
    session: Session,
) -> Result<Redirect> {
    if let Some(err) = q.error {
        // Provider error codes are OAuth-spec values (`access_denied`,
        // `server_error`, etc.); echoing them is safe. The SPA renders
        // the response body via Svelte interpolation which HTML-escapes,
        // so a hostile provider can't smuggle HTML/JS here either.
        return Err(Error::BadRequest(format!("provider error: {err}")));
    }
    let code = q
        .code
        .ok_or_else(|| Error::BadRequest("missing code".into()))?;
    let state_param = q
        .state
        .ok_or_else(|| Error::BadRequest("missing state".into()))?;

    let pending: PendingOauth = session
        .remove(KEY_PENDING)
        .await
        .map_err(|e| Error::Anyhow(anyhow::anyhow!("session remove: {e}")))?
        .ok_or(Error::BadRequest("no pending oauth".into()))?;
    // Validate state first (constant-time) so a non-constant-time
    // provider compare can't be used to oracle which provider the
    // session expects via response-time differences. Provider check
    // is a plain compare because the value was already trusted on
    // /auth/{provider} entry; pairing it with state validation just
    // catches a session that crossed providers mid-flow.
    if !ct_eq(&pending.state, &state_param) {
        return Err(Error::BadRequest("state mismatch".into()));
    }
    if pending.provider != provider {
        return Err(Error::BadRequest("provider mismatch".into()));
    }

    let p = state.cfg.provider(&provider).ok_or(Error::NotFound)?;
    let redirect_uri = state.cfg.redirect_uri(p.name());
    let info = p
        .exchange(
            &code,
            PkceCodeVerifier::new(pending.verifier),
            &redirect_uri,
            pending.nonce.as_deref(),
        )
        .await?;

    // One atomic round trip: find existing identity, else attach
    // identity to the existing user with this email, else create
    // user + identity. Avatar refresh on the steady-state branch is
    // folded into the same tx server-side. A single transaction is
    // what prevents orphan user rows on concurrent first-time logins
    // and lets a second provider attach to an existing user by email
    // instead of failing on a duplicate.
    let upsert = state
        .cfg
        .profile_client
        .upsert_by_identity(
            p.name(),
            &info.provider_subject,
            info.email.as_deref(),
            info.display_name.as_deref(),
            info.picture_url.as_deref(),
        )
        .await?;
    let user = upsert.user;

    let ip = client_ip(&headers);
    let ua = user_agent(&headers);

    if user.is_blocked() {
        // Record the denied attempt before bouncing the user. The
        // session is never granted, so the SPA never reaches /api/me.
        // Forensic only: a profile outage here loses the row but does
        // not change the user-facing behavior. Surface the failure via
        // warn so an audit gap is visible in logs.
        if let Err(e) = state
            .cfg
            .profile_client
            .write_auth_audit(
                user.id,
                "login_denied",
                ip.as_deref(),
                ua.as_deref(),
                user.block_reason.as_deref(),
            )
            .await
        {
            tracing::warn!(error = ?e, user = %user.username, "write_auth_audit (blocked) failed");
        }
        // If the user was bounced here by /desktop/authorize or
        // /mobile/authorize, finish the flow with a callback error
        // redirect so the client can surface the blocked reason.
        if let Some(params) = crate::desktop_authorize::take_pending(&session).await? {
            return Ok(Redirect::to(&crate::desktop_authorize::error_url(
                &params,
                "account_blocked",
            )));
        }
        if let Some(params) = crate::mobile_authorize::take_pending(&session).await? {
            return Ok(Redirect::to(&crate::mobile_authorize::error_url(
                &params,
                "account_blocked",
            )));
        }
        return Err(Error::Forbidden("account blocked"));
    }

    // Feature-flag gate. `oauth_login` is the allowlist for sign-in.
    // Profile resolves the per-user override on top of the registry
    // default; a fresh deploy ships `default_enabled=false`, so only
    // explicitly granted users can sign in. The deny path leaves the
    // user row in place (matches the blocked-account posture) and
    // 303s to the SPA's denied panel. We do this *before* cycle_id
    // so the session never holds an authenticated state for a
    // denied account.
    let (flags, denial_note) = match state.cfg.profile_client.get_user_flags(user.id).await {
        Ok(flags) => (flags, "oauth_login flag not granted"),
        Err(error) => {
            tracing::warn!(?error, user_id = %user.id, "login feature flag lookup failed");
            (Default::default(), "oauth_login flag lookup failed")
        }
    };
    if !flags.get("oauth_login").copied().unwrap_or(false) {
        if let Err(e) = state
            .cfg
            .profile_client
            .write_auth_audit(
                user.id,
                "login_denied",
                ip.as_deref(),
                ua.as_deref(),
                Some(denial_note),
            )
            .await
        {
            tracing::warn!(error = ?e, user = %user.username, "write_auth_audit (oauth_login deny) failed");
        }
        // Desktop / mobile bounce: route the deny back to the client via
        // its validated callback query so the client can surface it.
        if let Some(params) = crate::desktop_authorize::take_pending(&session).await? {
            return Ok(Redirect::to(&crate::desktop_authorize::error_url(
                &params,
                "oauth_denied",
            )));
        }
        if let Some(params) = crate::mobile_authorize::take_pending(&session).await? {
            return Ok(Redirect::to(&crate::mobile_authorize::error_url(
                &params,
                "oauth_denied",
            )));
        }
        let destination = take_post_login_redirect(&state, &session).await;
        return Ok(Redirect::to(&append_denied_marker(
            &state.cfg.base_url,
            &destination,
        )?));
    }

    // Rotate the session id at the privilege boundary: anything that
    // was in this session before sign-in (pending OAuth state, anon
    // CSRF nonces, a cookie an attacker planted on the victim's
    // browser pre-login) keeps the old id, the freshly authenticated
    // state lives under a new one. Prevents session fixation: a
    // pre-set `__Host-id_session` cannot survive the authentication step.
    let old_store_id = session.id().map(|id| id.to_string());
    session
        .cycle_id()
        .await
        .map_err(|e| Error::Anyhow(anyhow::anyhow!("session cycle_id: {e}")))?;

    // Postgres timestamptz stores microseconds. Stamp the session record at
    // that same precision so whoami can require exact index/record agreement
    // without rejecting every timestamp whose clock supplied nanoseconds.
    let authenticated_at = DateTime::<Utc>::from_timestamp_micros(Utc::now().timestamp_micros())
        .expect("current timestamp is representable");
    session
        .insert(KEY_USER, &user.id)
        .await
        .map_err(|e| Error::Anyhow(anyhow::anyhow!("session insert: {e}")))?;
    session
        .insert(KEY_AUTHENTICATED_AT, &authenticated_at)
        .await
        .map_err(|e| Error::Anyhow(anyhow::anyhow!("session insert: {e}")))?;
    session
        .save()
        .await
        .map_err(|e| Error::Anyhow(anyhow::anyhow!("session save: {e}")))?;
    let store_id = session
        .id()
        .ok_or_else(|| Error::Anyhow(anyhow::anyhow!("authenticated session has no id")))?
        .to_string();
    if let Err(error) = index_authenticated_session(
        &state,
        user.id,
        &store_id,
        authenticated_at,
        old_store_id.as_deref(),
    )
    .await
    {
        let _ = session.flush().await;
        return Err(error);
    }

    if let Err(e) = state
        .cfg
        .profile_client
        .write_auth_audit(
            user.id,
            "login",
            ip.as_deref(),
            ua.as_deref(),
            Some(p.name()),
        )
        .await
    {
        tracing::warn!(error = ?e, user = %user.username, "write_auth_audit (login) failed");
    }

    // Best-effort claim sweep. Profile fills `grantee_user_id` on
    // any pending grant whose email matches one of the user's
    // verified addresses. Pass the user's primary email plus the
    // freshly-observed provider email; previous providers' emails
    // would already have been swept on their own callbacks. A failure
    // here logs and continues so an unhealthy profile call doesn't
    // block sign-in.
    //
    // Caveat: `users.email` is verified-at-link-time, not re-verified
    // here. Provider reassignment (Google Workspace / Microsoft
    // tenant) of the address after signup could theoretically let a
    // stale `users.email` claim a grant intended for the new owner.
    // The freshly-observed provider email is always re-verified
    // through the provider's own check, so the new-owner side will
    // also sweep it on their next sign-in; we accept the race.
    let mut emails: Vec<String> = vec![user.email.clone()];
    if let Some(e) = info.email.as_deref() {
        if !e.eq_ignore_ascii_case(&user.email) {
            emails.push(e.to_string());
        }
    }
    match state
        .cfg
        .profile_client
        .claim_grants(user.id, &emails)
        .await
    {
        Ok(claimed) if claimed > 0 => {
            tracing::info!(user = %user.username, claimed, "claimed pending workspace grants");
        }
        Ok(_) => {}
        Err(e) => {
            tracing::warn!(error = ?e, user = %user.username, "claim_grants failed");
        }
    }

    // Desktop bounce: if /desktop/authorize stashed params before
    // sending the user through OAuth, hand the user to the consent
    // page. We do NOT mint here; that needs the user's explicit
    // click on the consent form. peek (not take) so the stash
    // survives across reloads of the consent page.
    if crate::desktop_authorize::peek_pending(&session)
        .await?
        .is_some()
    {
        return Ok(Redirect::to(crate::desktop_authorize::CONSENT_PATH));
    }
    if crate::mobile_authorize::peek_pending(&session)
        .await?
        .is_some()
    {
        return Ok(Redirect::to(crate::mobile_authorize::CONSENT_PATH));
    }

    // Resume share landing (or any other stashed return path) if the
    // pre-login redirect was set on this session. We validate it
    // starts with `/` and is not a protocol-relative URL (`//host`)
    // so an attacker cannot use the stash to point us at another
    // origin after login.
    let dest = take_post_login_redirect(&state, &session).await;
    Ok(Redirect::to(&dest))
}

fn validate_return_to(base: &url::Url, target: &str) -> Result<String> {
    let unsafe_percent_encoding = target.as_bytes().iter().enumerate().any(|(index, byte)| {
        if *byte != b'%' {
            return false;
        }
        let Some(digits) = target.as_bytes().get(index + 1..index + 3) else {
            return true;
        };
        if digits.len() != 2 || !digits.iter().all(u8::is_ascii_hexdigit) {
            return true;
        }
        let decode = |digit: u8| match digit {
            b'0'..=b'9' => digit - b'0',
            b'a'..=b'f' => digit - b'a' + 10,
            b'A'..=b'F' => digit - b'A' + 10,
            _ => unreachable!("hex digits checked above"),
        };
        let decoded = decode(digits[0]) * 16 + decode(digits[1]);
        decoded == b'/' || decoded == b'\\' || decoded.is_ascii_control()
    });
    if target.is_empty()
        || !target.starts_with('/')
        || target.as_bytes().get(1) == Some(&b'/')
        || target.contains('\\')
        || target.contains('#')
        || target.chars().any(char::is_control)
        || unsafe_percent_encoding
    {
        return Err(Error::BadRequest("invalid return_to".into()));
    }
    let parsed = base
        .join(target)
        .map_err(|_| Error::BadRequest("invalid return_to".into()))?;
    if parsed.origin() != base.origin()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.fragment().is_some()
    {
        return Err(Error::BadRequest("invalid return_to".into()));
    }
    Ok(target.to_string())
}

async fn take_post_login_redirect(state: &AppState, session: &Session) -> String {
    match session.remove::<String>(KEY_POST_LOGIN_REDIRECT).await {
        Ok(Some(path)) => {
            validate_return_to(&state.cfg.base_url, &path).unwrap_or_else(|_| "/".to_string())
        }
        Ok(None) => "/".to_string(),
        Err(error) => {
            tracing::warn!(?error, "session return path removal failed");
            "/".to_string()
        }
    }
}

fn append_denied_marker(base: &url::Url, destination: &str) -> Result<String> {
    let mut target = base
        .join(destination)
        .map_err(|_| Error::BadRequest("invalid return_to".into()))?;
    target
        .query_pairs_mut()
        .append_pair("denied", "oauth_login");
    let mut relative = target.path().to_string();
    if let Some(query) = target.query() {
        relative.push('?');
        relative.push_str(query);
    }
    Ok(relative)
}

async fn index_authenticated_session(
    state: &AppState,
    user_id: Uuid,
    store_id: &str,
    authenticated_at: DateTime<Utc>,
    old_store_id: Option<&str>,
) -> Result<()> {
    let mut tx = state.pool.begin().await?;
    if let Some(old_store_id) = old_store_id.filter(|old| *old != store_id) {
        sqlx::query("DELETE FROM identity_session_index WHERE store_id = $1")
            .bind(old_store_id)
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query(
        "INSERT INTO identity_session_index (user_id, store_id, authenticated_at) \
         VALUES ($1, $2, $3) \
         ON CONFLICT (store_id) DO UPDATE SET \
           user_id = EXCLUDED.user_id, authenticated_at = EXCLUDED.authenticated_at",
    )
    .bind(user_id)
    .bind(store_id)
    .bind(authenticated_at)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

pub(crate) async fn current_user_id(state: &AppState, session: &Session) -> Result<Uuid> {
    current_user_id_optional(state, session)
        .await?
        .ok_or(Error::Unauthorized)
}

/// Resolve authenticated sessions through their revocation index. Missing or
/// mismatched index authority signs the session out; anonymous pre-auth state
/// is preserved for handlers that bounce through sign-in.
pub(crate) async fn current_user_id_optional(
    state: &AppState,
    session: &Session,
) -> Result<Option<Uuid>> {
    let Some(user_id) = session
        .get::<Uuid>(KEY_USER)
        .await
        .map_err(|e| Error::Anyhow(anyhow::anyhow!("session get: {e}")))?
    else {
        return Ok(None);
    };
    let authenticated_at = session
        .get_value(KEY_AUTHENTICATED_AT)
        .await
        .map_err(|e| Error::Anyhow(anyhow::anyhow!("session get: {e}")))?
        .and_then(|value| serde_json::from_value::<DateTime<Utc>>(value).ok());
    if let (Some(store_id), Some(authenticated_at)) = (session.id(), authenticated_at) {
        let indexed = sqlx::query_as::<_, (Uuid, DateTime<Utc>)>(
            "SELECT user_id, authenticated_at FROM identity_session_index WHERE store_id = $1",
        )
        .bind(store_id.to_string())
        .fetch_optional(&state.pool)
        .await?;
        if indexed == Some((user_id, authenticated_at)) {
            return Ok(Some(user_id));
        }
    }
    session
        .flush()
        .await
        .map_err(|e| Error::Anyhow(anyhow::anyhow!("session flush: {e}")))?;
    Ok(None)
}

/// Resolve the session to a non-blocked user. Used by every
/// management endpoint (rename, mint/revoke/list/audit tokens) so a
/// blocked user can't keep mutating their account through a stale
/// cookie. `me`, `logout` and `delete_profile` deliberately don't
/// gate on blocked: `me` returns the row so the SPA can render the
/// blocked view, the other two are always permitted (right to log
/// out, right to delete).
async fn current_active_user(state: &AppState, session: &Session) -> Result<User> {
    let uid = current_user_id(state, session).await?;
    let pc = &state.cfg.profile_client;
    let Some(user) = pc.get_user(uid).await? else {
        let _ = session.flush().await;
        return Err(Error::Unauthorized);
    };
    if user.is_blocked() {
        return Err(Error::Forbidden("account blocked"));
    }
    Ok(user)
}

#[derive(Serialize)]
struct DevserverView {
    /// One live devserver id (registry 2nd key); a user can hold
    /// several. The dashboard pairs this with the profile-backed
    /// owned list (which carries the label) to flip online/offline.
    devserver_id: String,
    /// "online" while the tunnel registration is live.
    status: &'static str,
}

#[derive(Serialize)]
struct MeResponse {
    user: User,
    /// Live devserver snapshot for this user, sourced from the
    /// controller admin tunnel list (one row per live devserver).
    /// Empty when nothing is connected (or the user is blocked, or the
    /// controller is unreachable; in the unreachable case we log and
    /// serve an empty list so the dashboard renders). Per-workspace
    /// online state is NOT here: it comes from the devserver's own API
    /// over the owner's direct connection.
    devservers: Vec<DevserverView>,
    /// Resolved feature flags for this user. Map of flag_key -> bool.
    /// Sourced from profile each call (no caching) so a gradual
    /// rollout takes effect on the next dashboard reload.
    flags: gateway_common::profile_client::FlagMap,
}

async fn me(State(state): State<AppState>, session: Session) -> Result<Response> {
    let uid = current_user_id(&state, &session).await?;
    let pc = &state.cfg.profile_client;
    // User vanished underneath the cookie: invalidate and 401.
    let Some(user) = pc.get_user(uid).await? else {
        let _ = session.flush().await;
        return Err(Error::Unauthorized);
    };

    // Workspace list comes from devserver-control. Blocked users get an empty
    // list; the SPA renders the blocked view from `user.blocked_at`.
    // devserver-control outages also surface as empty (with a log line)
    // rather than failing the whole `/api/me`: the dashboard is the
    // user's only way to discover other state (rename, PATs, account
    // delete), and that state still loads from profile-service.
    let devservers = if user.is_blocked() {
        Vec::new()
    } else {
        match state.cfg.workspace_admin.list_owner_tunnels(user.id).await {
            Ok(rows) => rows
                .into_iter()
                .filter(|t| {
                    crate::devserver_authority::verify_tunnel(
                        &state.cfg.admission_lease_verifier,
                        t,
                    )
                    .is_ok()
                        && t.owner_user_id == user.id
                        && t.user == user.username
                })
                .map(|t| DevserverView {
                    devserver_id: t.devserver_id,
                    status: "online",
                })
                .collect(),
            Err(e) => {
                tracing::warn!(error = ?e, user = %user.username, "devserver list fetch failed");
                Vec::new()
            }
        }
    };

    // Resolve feature flags for this user. Profile unhealthy =>
    // empty map (SPA falls back to "feature off" for everything,
    // which is the safe default).
    let flags = state
        .cfg
        .profile_client
        .get_user_flags(user.id)
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(?error, user_id = %user.id, "profile feature flag lookup failed");
            Default::default()
        });

    Ok(Json(MeResponse {
        user,
        devservers,
        flags,
    })
    .into_response())
}

async fn logout(
    State(state): State<AppState>,
    session: Session,
    headers: HeaderMap,
) -> Result<StatusCode> {
    // Audit only authenticated users, but always flush even if resolving
    // the index fails. Signing out must not depend on index availability.
    let store_id = session.id().map(|id| id.to_string());
    let uid = current_user_id_optional(&state, &session)
        .await
        .ok()
        .flatten();
    session
        .flush()
        .await
        .map_err(|e| Error::Anyhow(anyhow::anyhow!("session flush: {e}")))?;
    if let Some(store_id) = store_id {
        sqlx::query("DELETE FROM identity_session_index WHERE store_id = $1")
            .bind(store_id)
            .execute(&state.pool)
            .await?;
    }
    if let Some(uid) = uid {
        let ip = client_ip(&headers);
        let ua = user_agent(&headers);
        if let Err(error) = state
            .cfg
            .profile_client
            .write_auth_audit(uid, "logout", ip.as_deref(), ua.as_deref(), None)
            .await
        {
            tracing::warn!(?error, user_id = %uid, "logout audit failed");
        }
    }
    Ok(StatusCode::NO_CONTENT)
}

/// Constant-time string equality for OAuth state and bearer
/// comparison. Length inequality short-circuits to false; this leaks
/// the length but no byte of the secret.
fn ct_eq(a: &str, b: &str) -> bool {
    a.as_bytes().ct_eq(b.as_bytes()).into()
}

#[derive(Serialize)]
struct ProvidersResponse {
    providers: Vec<&'static str>,
    /// Button text by provider name, for a provider whose text the
    /// operator sets; always present, `{}` when none has one. The page
    /// keeps its own names for the others.
    labels: BTreeMap<&'static str, String>,
}

async fn providers_list(State(state): State<AppState>) -> Json<ProvidersResponse> {
    let providers = &state.cfg.providers;
    Json(ProvidersResponse {
        providers: providers.iter().map(|p| p.name()).collect(),
        labels: providers
            .iter()
            .filter_map(|p| Some((p.name(), p.label()?.to_owned())))
            .collect(),
    })
}

async fn delete_profile(State(state): State<AppState>, session: Session) -> Result<StatusCode> {
    let uid = current_user_id(&state, &session).await?;

    // Establish denial before acknowledging either synchronous completion or
    // queued work. The profile transaction blocks new authorization and
    // revokes every PAT while deliberately retaining the user row.
    state
        .cfg
        .profile_client
        .mark_user_pending_delete(uid)
        .await?;

    // The profile transaction above also reserves a durable AccountDelete
    // outbox row. This first cut only reduces latency; profile performs the
    // mandatory post-quiet-period cut and finalization after any restart.
    let (oauth, kill, revoke) = tokio::join!(
        revoke_user_oauth_sessions(&state, uid),
        state.cfg.workspace_admin.kill_owner_tunnels(uid),
        state.cfg.workspace_admin.revoke_subject_sessions(uid),
    );
    if let Err(error) = oauth {
        tracing::warn!(%uid, ?error, "account deletion OAuth session cut failed");
    }
    if let Err(error) = kill {
        tracing::warn!(%uid, ?error, "account deletion first tunnel cut failed");
    }
    if let Err(error) = revoke {
        tracing::warn!(%uid, ?error, "account deletion first session cut failed");
    }
    session
        .flush()
        .await
        .map_err(|e| Error::Anyhow(anyhow::anyhow!("session flush: {e}")))?;
    Ok(StatusCode::ACCEPTED)
}

#[derive(Debug, Deserialize)]
struct UsernameBody {
    username: String,
}

#[derive(Serialize)]
struct UsernameResponse {
    username: String,
    edits_remaining: i32,
}

/// Validate the candidate before sending it upstream. Cheap rejects
/// happen here so the SPA gets a fast, specific error; profile-
/// service still re-checks format and uniqueness as a safety net.
async fn update_username(
    State(state): State<AppState>,
    session: Session,
    Json(body): Json<UsernameBody>,
) -> Result<Json<UsernameResponse>> {
    let user = current_active_user(&state, &session).await?;
    let uid = user.id;
    let candidate = body.username.trim().to_ascii_lowercase();

    if !valid_username(&candidate) {
        return Err(Error::BadRequest(
            "username must be 3-32 chars, lowercase alphanumeric or hyphen, no leading/trailing hyphen".into(),
        ));
    }
    if RESERVED_USERNAMES
        .binary_search(&candidate.as_str())
        .is_ok()
    {
        return Err(Error::BadRequest("username is reserved".into()));
    }
    // No explicit reject for the `u<hex>` placeholder shape: the
    // UNIQUE index on username plus profile-service's CAS update
    // (lower(username) <> $2) already make it impossible to rename
    // onto another user's placeholder, and renaming to your own
    // current handle is a no-op upstream.
    // rustrict: leet-normalises and matches an internal profanity
    // list. Adequate for usernames; known to false-positive on some
    // place names and short letter combinations. `RUSTRICT_ALLOWLIST`
    // is a comma-separated escape hatch: any handle that appears in
    // it bypasses the filter (case-insensitive). The check itself
    // still runs after every other validation (length, charset,
    // reserved list) so the allowlist cannot reintroduce shapes the
    // earlier rules already refused.
    if candidate.is_inappropriate() && !is_rustrict_allowed(&candidate) {
        return Err(Error::BadRequest("username not allowed".into()));
    }

    if candidate != user.username {
        // Reject known conflicts before cutting live authority. Profile's
        // atomic update remains the final arbiter of concurrent renames.
        if user.username_edits >= MAX_USERNAME_EDITS {
            return Err(Error::Conflict("rename limit reached".into()));
        }
        if state
            .cfg
            .profile_client
            .find_user_by_username(&candidate)
            .await?
            .is_some_and(|owner| owner.id != uid)
        {
            return Err(Error::Conflict("username taken".into()));
        }
        state.cfg.workspace_admin.kill_owner_tunnels(uid).await?;
    }

    let user = state
        .cfg
        .profile_client
        .update_username(uid, &candidate)
        .await?;

    Ok(Json(UsernameResponse {
        username: user.username,
        edits_remaining: (MAX_USERNAME_EDITS - user.username_edits).max(0),
    }))
}

/// Returns true when the candidate (already lowercased, ASCII)
/// matches an entry in `RUSTRICT_ALLOWLIST`. Env is parsed on every
/// call; the value is short and the rename path is cold.
fn is_rustrict_allowed(candidate: &str) -> bool {
    let Ok(raw) = std::env::var("RUSTRICT_ALLOWLIST") else {
        return false;
    };
    raw.split(',')
        .map(|s| s.trim())
        .any(|s| s.eq_ignore_ascii_case(candidate))
}

#[derive(Debug, Deserialize)]
struct CreateTokenBody {
    label: String,
    /// Lifetime in seconds. An absent or null field, zero, and
    /// negative values mean the token never expires. A positive value
    /// whose expiry cannot be represented as a duration or UTC instant
    /// answers 400 `invalid expires_in`; a JSON integer that does not fit
    /// `i64` fails extraction with 422.
    expires_in: Option<i64>,
    /// Capabilities to grant the token. When absent (or empty), the
    /// service falls back to `DEFAULT_TOKEN_SCOPES` (`["tunnel"]`),
    /// which lets the holder dial chan-tunnel. `tunnel` is the only
    /// live scope this endpoint grants. A scope starting with `desktop.`
    /// answers 400 `invalid scopes`; desktop scopes come from the desktop
    /// authorize flow or the operator mint.
    #[serde(default)]
    scopes: Option<Vec<String>>,
}

#[derive(Serialize)]
struct TokenView {
    id: Uuid,
    label: String,
    expires_at: Option<DateTime<Utc>>,
    created_at: DateTime<Utc>,
    revoked_at: Option<DateTime<Utc>>,
    last_used_at: Option<DateTime<Utc>>,
    scopes: Vec<String>,
}

impl From<ApiToken> for TokenView {
    fn from(t: ApiToken) -> Self {
        Self {
            id: t.id,
            label: t.label,
            expires_at: t.expires_at,
            created_at: t.created_at,
            revoked_at: t.revoked_at,
            last_used_at: t.last_used_at,
            scopes: t.scopes,
        }
    }
}

#[derive(Serialize)]
struct CreatedTokenView {
    #[serde(flatten)]
    token: TokenView,
    /// Plaintext PAT. Shown in the UI exactly once on creation;
    /// never returned again from any endpoint.
    secret: String,
}

fn token_expires_at(now: DateTime<Utc>, lifetime: Option<TimeDelta>) -> Result<DateTime<Utc>> {
    lifetime
        .and_then(|duration| now.checked_add_signed(duration))
        .ok_or_else(|| Error::BadRequest("invalid expires_in".into()))
}

async fn tokens_create(
    State(state): State<AppState>,
    session: Session,
    headers: HeaderMap,
    Json(body): Json<CreateTokenBody>,
) -> Result<(StatusCode, Json<CreatedTokenView>)> {
    let uid = current_active_user(&state, &session).await?.id;
    if body.scopes.as_ref().is_some_and(|scopes| {
        scopes.iter().any(|scope| {
            scope.starts_with(DESKTOP_SCOPE_PREFIX) || scope.starts_with(MOBILE_SCOPE_PREFIX)
        })
    }) {
        return Err(Error::BadRequest("invalid scopes".into()));
    }
    let expires_at = body
        .expires_in
        .filter(|s| *s > 0)
        .map(|s| token_expires_at(Utc::now(), TimeDelta::try_seconds(s)))
        .transpose()?;

    let scopes: Vec<String> = match body.scopes {
        Some(s) if !s.is_empty() => s,
        _ => DEFAULT_TOKEN_SCOPES
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
    };
    let CreatedToken { token, secret } = state
        .api_tokens
        .create(
            NewToken {
                user_id: uid,
                label: &body.label,
                expires_at,
                scopes: &scopes,
                origin: TokenOrigin::Spa,
            },
            &request_meta(&headers),
        )
        .await?;

    // A PAT is a devserver only when it can dial (tunnel scope):
    // register the roster row so the owner sees it and can grant on
    // it before it ever dials in; the label mirrors the PAT label.
    register_devserver_row(&state, uid, &secret, &body.label, &scopes).await;

    Ok((
        StatusCode::CREATED,
        Json(CreatedTokenView {
            token: token.into(),
            secret,
        }),
    ))
}

async fn tokens_list(
    State(state): State<AppState>,
    session: Session,
) -> Result<Json<Vec<TokenView>>> {
    let uid = current_active_user(&state, &session).await?.id;
    let tokens = state.api_tokens.list(uid).await?;
    Ok(Json(tokens.into_iter().map(Into::into).collect()))
}

async fn tokens_revoke(
    State(state): State<AppState>,
    session: Session,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<StatusCode> {
    let user = current_active_user(&state, &session).await?;
    let uid = user.id;
    let meta = request_meta(&headers);
    state
        .cfg
        .profile_client
        .revoke_user_api_token(uid, id, meta.ip.as_deref(), meta.user_agent.as_deref())
        .await?;
    first_cut(&state, uid, &user.username).await;
    Ok(StatusCode::ACCEPTED)
}

/// Best-effort first cut of an owner's whole live surface after one of
/// their PATs is revoked: every tunnel they own and every proxy session
/// they are the subject of. The scope is the owner and not the one PAT.
/// The owner's revoke ([`tokens_revoke`]) has only the token id, and
/// profile's revoke returns nothing that maps it to the token's devserver
/// id. The desktop give-back ([`cut_given_back_token`]) was handed the
/// token itself and makes the same owner-wide cut by choice: it is the cut
/// the owner's revoke of that token makes. devserver-control's exact
/// per-tunnel kill is open to identity, and identity does not call it. A
/// devserver on another PAT is cut here too and comes back on its next
/// dial; one on the revoked PAT redials and fails validation every time.
async fn first_cut(state: &AppState, user_id: Uuid, username: &str) {
    let (kill, revoke) = tokio::join!(
        state.cfg.workspace_admin.kill_owner_tunnels(user_id),
        state.cfg.workspace_admin.revoke_subject_sessions(user_id),
    );
    if let Err(error) = kill {
        tracing::warn!(error = ?error, user = %username, "PAT first tunnel cut failed");
    }
    if let Err(error) = revoke {
        tracing::warn!(error = ?error, user = %username, "PAT first session cut failed");
    }
}

/// `DELETE /desktop/v1/token` -- a desktop PAT revokes itself. The bearer
/// is the whole credential and the only token the route can touch: it
/// takes no id and reads no session, so a browser cookie alone gets 401
/// and a cross-site page cannot forge the header. A revoked, expired,
/// unknown or non-desktop token gets the 401 every invalid bearer gets,
/// which the desktop reads as nothing left to revoke.
///
/// The revoke is the soft one (`revoked_at` set, the row and its audit
/// kept), audited as `revoked_via_desktop` so the owner's history never
/// shows it as their own revoke. A token nothing had used gets no more:
/// it opened nothing. A used one gets the owner's revoke cut as well,
/// through [`cut_given_back_token`]. A task owns both the revoke and the
/// cut's spawn, so a client leaving at the commit cannot lose the cut.
async fn desktop_token_revoke(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<StatusCode> {
    client_token_revoke(
        state,
        headers,
        &[DESKTOP_CONNECT_SCOPE, DESKTOP_ACCOUNT_SCOPE],
        ACTION_REVOKED_DESKTOP,
        "desktop",
    )
    .await
}

/// `DELETE /mobile/v1/token` -- a mobile `mobile.account` PAT revokes
/// itself under [`ACTION_REVOKED_MOBILE`], running [`cut_given_back_token`]
/// when the token had been used.
async fn mobile_token_revoke(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<StatusCode> {
    client_token_revoke(
        state,
        headers,
        &[MOBILE_ACCOUNT_SCOPE],
        ACTION_REVOKED_MOBILE,
        "mobile",
    )
    .await
}

async fn client_token_revoke(
    state: AppState,
    headers: HeaderMap,
    allowed_scopes: &[&str],
    audit_action: &'static str,
    client_label: &'static str,
) -> Result<StatusCode> {
    let token = bearer_token(&headers).ok_or(Error::Unauthorized)?;
    let presented = state.api_tokens.presented(token).await?;
    if !presented
        .scopes
        .iter()
        .any(|scope| allowed_scopes.contains(&scope.as_str()))
    {
        tracing::warn!(
            user = %presented.username,
            "{client_label} token revoke denied: no {client_label} scope on the token",
        );
        return Err(Error::Unauthorized);
    }
    use tracing::instrument::WithSubscriber as _;
    use tracing::Instrument as _;

    let meta = request_meta(&headers);
    // Commit and cut dispatch share a task the request only joins. Dropping
    // the request after the database commits cannot cancel the next step.
    let give_back = async move {
        let given_back = state
            .api_tokens
            .give_back_with_action(presented.user_id, presented.token_id, audit_action, &meta)
            .await?;
        match given_back {
            Some(GivenBack::Unused) => {}
            Some(GivenBack::Used) => {
                let cut = cut_given_back_token(state, presented, meta);
                tokio::spawn(cut.in_current_span().with_current_subscriber());
            }
            // Another revoke landed between the lookup and this one: the
            // token is already gone, which is the invalid-bearer answer.
            None => return Err(Error::Unauthorized),
        }
        Ok(StatusCode::NO_CONTENT)
    };
    tokio::spawn(give_back.in_current_span().with_current_subscriber())
        .await
        .map_err(|error| Error::Anyhow(error.into()))?
}

/// The cut a used token's give-back owes. A desktop gives back only a token
/// it does not keep, but the token can have been presented first: another
/// reader of the desktop's credential store (a roster poll, an entry mint)
/// can pick it up in the moment between a cancelled sign-in storing it and
/// taking it back, and a stolen token is presented by whoever holds it.
/// Either way tunnels and proxy sessions it opened may still be live, so it
/// gets the owner's revoke cut. Profile finds the token already revoked, so
/// it writes no second audit row, and reserves its durable cut of the
/// owner's live surface; the first cut then runs as the owner's revoke runs
/// it. The owner's revoke can await both in its request, because profile
/// commits that revoke and its reservation together; here the revoke has
/// already committed in identity, so the task owning that revoke spawns
/// this before it returns the handler's answer.
/// A failed reservation is logged and does not stop the first cut, but
/// nothing durable repeats the cut then: the token authenticates nothing,
/// a tunnel on it ends at its next lease refresh, and a proxy session the
/// first cut missed runs to its lifetime. An identity that stops before
/// the reservation lands loses the cut the same way.
async fn cut_given_back_token(state: AppState, presented: PresentedToken, meta: RequestMeta) {
    if let Err(error) = state
        .cfg
        .profile_client
        .revoke_user_api_token(
            presented.user_id,
            presented.token_id,
            meta.ip.as_deref(),
            meta.user_agent.as_deref(),
        )
        .await
    {
        tracing::error!(
            error = ?error,
            user = %presented.username,
            token_id = %presented.token_id,
            "reserving the cut of a used desktop token given back failed",
        );
    }
    first_cut(&state, presented.user_id, &presented.username).await;
}

#[derive(Debug, Deserialize)]
struct AuditQuery {
    /// Cap rows returned; defaults to 50, hard-clamped to 200.
    limit: Option<i64>,
}

async fn tokens_audit(
    State(state): State<AppState>,
    session: Session,
    Path(id): Path<Uuid>,
    Query(q): Query<AuditQuery>,
) -> Result<Json<Vec<AuditEntry>>> {
    let uid = current_active_user(&state, &session).await?.id;
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    let rows = state.api_tokens.audit(uid, id, limit).await?;
    Ok(Json(rows))
}

// ---------------------------------------------------------------------------
// Devserver sharing (grants)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateGrantBody {
    grantee_email: String,
}

/// Owner creates / promotes a grant on one of their devservers. The
/// session user is the owner; the URL carries only the devserver_id
/// (not the owner's id), so a stale tab cannot mint grants against
/// somebody else's devserver. A grant gives the WHOLE devserver.
async fn devserver_grants_create(
    State(state): State<AppState>,
    session: Session,
    Path(devserver_id): Path<String>,
    Json(body): Json<CreateGrantBody>,
) -> Result<(StatusCode, Json<DevserverGrant>)> {
    let user = current_active_user(&state, &session).await?;
    // Surface format errors before the round trip; profile re-checks.
    let devserver_id = devserver_id.trim().to_ascii_lowercase();
    if !is_devserver_id_shape(&devserver_id) {
        return Err(Error::BadRequest("invalid devserver id".into()));
    }
    let grant = state
        .cfg
        .profile_client
        .create_devserver_grant(user.id, &devserver_id, body.grantee_email.trim())
        .await?;
    Ok((StatusCode::CREATED, Json(grant)))
}

async fn devserver_grants_list(
    State(state): State<AppState>,
    session: Session,
    Path(devserver_id): Path<String>,
) -> Result<Json<Vec<DevserverGrant>>> {
    let user = current_active_user(&state, &session).await?;
    let devserver_id = devserver_id.trim().to_ascii_lowercase();
    if !is_devserver_id_shape(&devserver_id) {
        return Err(Error::BadRequest("invalid devserver id".into()));
    }
    let rows = state
        .cfg
        .profile_client
        .list_devserver_grants(user.id, &devserver_id)
        .await?;
    Ok(Json(rows))
}

async fn devserver_grants_delete(
    State(state): State<AppState>,
    session: Session,
    Path(grant_id): Path<Uuid>,
) -> Result<StatusCode> {
    let user = current_active_user(&state, &session).await?;
    // Pass the session user as owner_id; profile's DELETE filters on
    // `id = $1 AND owner_user_id = $2`, so a bug here cannot let
    // user A revoke user B's grant; 404 from profile instead.
    let pending = state
        .cfg
        .profile_client
        .delete_devserver_grant(user.id, grant_id)
        .await?;
    Ok(if pending {
        StatusCode::ACCEPTED
    } else {
        StatusCode::NO_CONTENT
    })
}

async fn devservers_owned(
    State(state): State<AppState>,
    session: Session,
) -> Result<Json<Vec<OwnedDevserverSummary>>> {
    let user = current_active_user(&state, &session).await?;
    let rows = state
        .cfg
        .profile_client
        .list_owned_devservers(user.id)
        .await?;
    Ok(Json(rows))
}

async fn devservers_incoming(
    State(state): State<AppState>,
    session: Session,
) -> Result<Json<Vec<IncomingShare>>> {
    let user = current_active_user(&state, &session).await?;
    let rows = state
        .cfg
        .profile_client
        .list_incoming_shares(user.id)
        .await?;
    Ok(Json(rows))
}

/// Shape-only validator; profile re-checks. 1-64 chars, lowercase
/// ascii alnum + `[._-]`, with `.` / `..` / leading-dot rejected to
/// match the canonical rule in profile-service. Share landings use it
/// for the workspace/tenant path segment.
fn is_workspace_name_shape(s: &str) -> bool {
    let len = s.len();
    if !(1..=64).contains(&len) {
        return false;
    }
    if s == "." || s == ".." || s.starts_with('.') {
        return false;
    }
    s.bytes()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'-' | b'_' | b'.'))
}

/// Shape-only validator for a devserver id: 64 lowercase hex chars
/// (SHA-256 of the PAT). profile re-checks; this catches a malformed
/// path segment before the round trip.
fn is_devserver_id_shape(s: &str) -> bool {
    s.len() == 64 && is_lower_hex(s)
}

// ---------------------------------------------------------------------------
// Share landing
// ---------------------------------------------------------------------------

fn is_lower_hex(s: &str) -> bool {
    s.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
}

/// Optional devserver selector on the share landings: a full
/// devserver id or a hex prefix of one (the 12-hex disc form in
/// practice).
#[derive(Debug, Deserialize)]
struct ShareQuery {
    #[serde(default)]
    d: Option<String>,
}

/// Validate a devserver selector (`?d=` / desktop entry body): a full
/// 64-hex id or any hex prefix of one. Returns the lowercased
/// selector, or `None` for shapes that cannot match an id.
fn sanitize_disc_selector(raw: &str) -> Option<String> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() || s.len() > 64 {
        return None;
    }
    is_lower_hex(&s).then_some(s)
}

/// Outcome of picking one of an owner's live devservers for an
/// entry-token mint.
enum EntryTarget {
    Ok {
        devserver_id: String,
        proxy_id: String,
        /// Controller-reported base of the proxy node holding the
        /// registration. The entry mint validates it against the
        /// configured proxy namespace and builds the tenant origin
        /// from it; identity never derives a host on its own.
        proxy_base_url: String,
    },
    /// No live tunnel matches: none at all, none matching the
    /// selector, or an ambiguous disc prefix.
    Offline,
    /// Live target(s) exist but the caller holds no grant on any.
    Denied,
}

/// Pick which of the owner's live devservers an entry mint targets.
///
/// `selector` is an explicit devserver id or a hex prefix of one (the
/// share landings' `?d=`, the desktop entry body's `devserver_id`);
/// it must match exactly one live id. Without a selector, a single
/// live devserver wins outright, and several live devservers resolve
/// to the first (sorted) one the caller can access, so pre-disc
/// clients keep a deterministic target. The access check runs per
/// candidate; the loop is bounded by the owner's live set (itself
/// bounded by the controller's fleet-wide devserver cap).
async fn resolve_entry_target(
    state: &AppState,
    owner_id: Uuid,
    owner_username: &str,
    caller: Uuid,
    selector: Option<&str>,
) -> Result<EntryTarget> {
    let client = &state.cfg.workspace_admin;
    let mut tunnels = client.list_owner_tunnels(owner_id).await?;
    for tunnel in &tunnels {
        crate::devserver_authority::verify_tunnel(&state.cfg.admission_lease_verifier, tunnel)
            .map_err(|error| Error::Upstream(error.to_string()))?;
        if tunnel.owner_user_id != owner_id || tunnel.user != owner_username {
            return Err(Error::Upstream(
                "controller returned a tunnel for the wrong owner".into(),
            ));
        }
    }
    if let Some(sel) = selector {
        tunnels.retain(|t| t.devserver_id.starts_with(sel));
        if tunnels.len() > 1 {
            return Ok(EntryTarget::Offline);
        }
    }
    if tunnels.is_empty() {
        return Ok(EntryTarget::Offline);
    }
    for t in tunnels {
        if state
            .cfg
            .profile_client
            .devserver_access(owner_id, &t.devserver_id, caller)
            .await?
            .is_some()
        {
            return Ok(EntryTarget::Ok {
                devserver_id: t.devserver_id,
                proxy_id: t.proxy_id,
                proxy_base_url: t.proxy_base_url,
            });
        }
    }
    Ok(EntryTarget::Denied)
}

/// Handle `GET /s/{owner}/{workspace}`.
async fn share_landing(
    State(state): State<AppState>,
    session: Session,
    Path((owner, workspace)): Path<(String, String)>,
    Query(query): Query<ShareQuery>,
) -> Result<Response> {
    landing(state, session, owner, Some(workspace), query).await
}

/// Handle `GET /s/{owner}`.
async fn share_landing_root(
    State(state): State<AppState>,
    session: Session,
    Path(owner): Path<String>,
    Query(query): Query<ShareQuery>,
) -> Result<Response> {
    landing(state, session, owner, None, query).await
}

/// Shared body of `share_landing` and `share_landing_root`. A share link may carry `?d=` to pick one of the owner's devservers. Both forms validate the path and sanitize the selector. Without a session, they stash the share URL and 303 to sign-in. With a session, they resolve the owner first, then resolve and refuse a missing or blocked caller. A grant is the whole devserver, so both admit the same callers, the owner and every accepted grantee, through `resolve_entry_target`'s `devserver_access` check, and differ only in the path they sign: `/{workspace}/` for the per-workspace route and `/` for the root. Any other caller gets the not-found an unknown handle gets. Both mint against the controller row's tenant origin and return a no-store POST handoff.
async fn landing(
    state: AppState,
    session: Session,
    owner: String,
    workspace: Option<String>,
    query: ShareQuery,
) -> Result<Response> {
    let owner = owner.trim().to_ascii_lowercase();
    let workspace = workspace.map(|workspace| workspace.trim().to_ascii_lowercase());
    if !valid_username(&owner)
        || workspace
            .as_deref()
            .is_some_and(|workspace| !is_workspace_name_shape(workspace))
    {
        return Err(Error::NotFound);
    }

    // An explicit selector that cannot match any id is a dead link:
    // same 404 shape as unknown/no-access below.
    let selector = match query.d.as_deref() {
        None => None,
        Some(raw) => Some(sanitize_disc_selector(raw).ok_or(Error::NotFound)?),
    };

    // Unauthenticated: stash + send to login. Use a 303 (See Other)
    // so a refresh on the SPA root doesn't re-trigger the share flow.
    let uid = current_user_id_optional(&state, &session).await?;
    let Some(uid) = uid else {
        // The sanitized selector rides the stash so a `?d=`-qualified
        // link survives the sign-in round trip (hex only, safe to
        // embed).
        let dest = match (workspace.as_deref(), selector.as_deref()) {
            (Some(workspace), Some(d)) => format!("/s/{owner}/{workspace}?d={d}"),
            (Some(workspace), None) => format!("/s/{owner}/{workspace}"),
            (None, Some(d)) => format!("/s/{owner}?d={d}"),
            (None, None) => format!("/s/{owner}"),
        };
        session
            .insert(KEY_POST_LOGIN_REDIRECT, &dest)
            .await
            .map_err(|e| Error::Anyhow(anyhow::anyhow!("session insert: {e}")))?;
        return Ok(Redirect::to("/").into_response());
    };

    // Resolve the owner handle. An unknown handle gets the same not-found
    // response as "no access" and "unknown devserver", so the response alone
    // does not tell a stranger whether a handle exists.
    let owner_user = state
        .cfg
        .profile_client
        .find_user_by_username(&owner)
        .await?
        .ok_or(Error::NotFound)?;

    let caller = state
        .cfg
        .profile_client
        .get_user(uid)
        .await?
        .ok_or(Error::NotFound)?;
    if caller.is_blocked() {
        return Err(Error::NotFound);
    }

    // Pick the target devserver (selector, single live, or first
    // accessible). Offline, ambiguous, and no-access all collapse to
    // 404 so a probe cannot tell the cases apart.
    let target = resolve_entry_target(
        &state,
        owner_user.id,
        &owner_user.username,
        uid,
        selector.as_deref(),
    )
    .await?;
    let (devserver_id, proxy_id, proxy_base_url) = match target {
        EntryTarget::Ok {
            devserver_id,
            proxy_id,
            proxy_base_url,
        } => (devserver_id, proxy_id, proxy_base_url),
        EntryTarget::Offline | EntryTarget::Denied => {
            match workspace.as_deref() {
                Some(workspace) => tracing::info!(
                    owner = %owner_user.username,
                    workspace = %workspace,
                    caller = %uid,
                    "share landing: no accessible live devserver target",
                ),
                None => tracing::info!(
                    owner = %owner_user.username,
                    caller = %uid,
                    "whole-devserver landing: no accessible live devserver target",
                ),
            }
            return Err(Error::NotFound);
        }
    };

    // The tenant origin comes from the controller row's node base, not
    // from the shared apex: a row identity cannot place inside the
    // configured proxy namespace is an upstream failure, never a mint.
    let tenant = state
        .cfg
        .tenant_origin_for(
            &owner_user.username,
            &devserver_id,
            &proxy_id,
            &proxy_base_url,
        )
        .map_err(|e| Error::Upstream(e.to_string()))?;
    let tenant_url: url::Url = tenant
        .origin
        .parse()
        .map_err(|e| Error::Upstream(format!("invalid resolved tenant origin: {e}")))?;
    let aud = chan_tunnel_proto::gateway_assertion::canonical_audience(
        tenant_url.scheme(),
        &tenant.authority,
    );
    let next_path = match workspace.as_deref() {
        Some(workspace) => format!("/{workspace}/"),
        None => "/".to_string(),
    };
    // A share landing is a browser navigation on the identity session, so
    // the credential is for a browser.
    let token = gateway_common::devserver_gate::encode_entry(
        &state.cfg.entry_signer,
        uid,
        owner_user.id,
        gateway_common::devserver_gate::ClientType::Browser,
        &devserver_id,
        &aud,
        &proxy_id,
        &next_path,
    )
    .map_err(|e| Error::Anyhow(anyhow::anyhow!("mint entry token: {e}")))?;

    match workspace.as_deref() {
        Some(workspace) => tracing::info!(
            owner = %owner_user.username,
            workspace = %workspace,
            caller = %uid,
            devserver_id = %devserver_id,
            "share landing: minting entry token",
        ),
        None => tracing::info!(
            owner = %owner_user.username,
            caller = %uid,
            devserver_id = %devserver_id,
            "whole-devserver landing: minting entry token",
        ),
    }

    entry_handoff_response(&tenant.origin, &token)
}

fn entry_handoff_response(proxy_origin: &str, credential: &str) -> Result<Response> {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;
    use rand::RngCore;

    let mut nonce_bytes = [0_u8; 18];
    rand::rngs::OsRng.fill_bytes(&mut nonce_bytes);
    let nonce = URL_SAFE_NO_PAD.encode(nonce_bytes);
    let action = format!(
        "{}{}",
        proxy_origin.trim_end_matches('/'),
        gateway_common::devserver_gate::ENTRY_EXCHANGE_PATH,
    );
    let body = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><meta name=\"referrer\" content=\"strict-origin\"></head>\
         <body><form method=\"post\" action=\"{}\"><input type=\"hidden\" name=\"credential\" value=\"{}\"></form>\
         <script nonce=\"{}\">document.forms[0].submit()</script></body></html>",
        crate::pages::html_escape(&action),
        crate::pages::html_escape(credential),
        nonce,
    );
    let csp = format!(
        "default-src 'none'; script-src 'nonce-{nonce}'; form-action {proxy_origin}; base-uri 'none'; frame-ancestors 'none'"
    );
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::REFERRER_POLICY, "strict-origin")
        .header(header::CONTENT_SECURITY_POLICY, csp)
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .body(axum::body::Body::from(body))
        .map_err(|error| Error::Anyhow(error.into()))
}

/// Prefix shared by desktop scopes. `tokens_create` refuses it; the desktop
/// authorize flow and `admin_tokens_create` are their mint paths.
const DESKTOP_SCOPE_PREFIX: &str = "desktop.";

pub(crate) const DESKTOP_CONNECT_SCOPE: &str = "desktop.connect";

/// Account-level desktop scope: one PAT for the whole account, read
/// via the roster endpoint (`crate::desktop_roster`) and accepted by
/// the entry mint below. Sole-scope by the authorize flow's rule
/// (`desktop_authorize::validate`).
pub(crate) const DESKTOP_ACCOUNT_SCOPE: &str = "desktop.account";

/// Prefix shared by mobile scopes. `tokens_create` refuses it; the mobile
/// authorize flow and `admin_tokens_create` are their mint paths.
pub(crate) const MOBILE_SCOPE_PREFIX: &str = "mobile.";

/// Account-level mobile scope: sole scope issued by `/mobile/authorize`
/// and accepted exclusively on `/mobile/v1/*`.
pub(crate) const MOBILE_ACCOUNT_SCOPE: &str = "mobile.account";

/// The dial scope: a PAT carrying it can register on chan-tunnel, so
/// it IS a devserver (`devserver_id` = sha256 of the PAT is the
/// tunnel-registry key). This is what gates devserver-row
/// registration at every mint site ([`register_devserver_row`]).
pub(crate) const TUNNEL_SCOPE: &str = "tunnel";

/// Register the devserver row for a PAT. One shared path for every
/// caller: the mint sites (SPA, operator, desktop authorize) and the
/// validate exchange a dialling tunnel drives. A PAT is a devserver
/// ONLY when it can dial, so a row is registered iff `scopes` carries
/// [`TUNNEL_SCOPE`] -- a desktop.account or desktop.connect mint
/// registers nothing (its id can never appear in the tunnel registry,
/// so a row would be a phantom in the dashboard and the desktop
/// roster). Best-effort, warn only: the row also auto-creates on first
/// grant, a mint site's own work has already landed by the time it
/// calls this, and the validate exchange does not wait for the call at
/// all.
pub(crate) async fn register_devserver_row(
    state: &AppState,
    user_id: Uuid,
    secret: &str,
    label: &str,
    scopes: &[String],
) {
    if !scopes.iter().any(|s| s == TUNNEL_SCOPE) {
        return;
    }
    let devserver_id = chan_tunnel_proto::gateway_assertion::devserver_id_from_token(secret);
    if let Err(e) = state
        .cfg
        .profile_client
        .create_devserver(user_id, &devserver_id, label)
        .await
    {
        tracing::warn!(error = ?e, user = %user_id, "register devserver row failed");
    }
}

/// Stable failure-reason tokens for the desktop entry 404 body. A
/// de-facto desktop API like the `desktop_authorize` `?error=` reasons:
/// the desktop branches on these to narrate the failure, so keep them
/// short and never repurpose one.
const ENTRY_REASON_NO_DEVSERVER: &str = "no_devserver";
const ENTRY_REASON_DEVSERVER_OFFLINE: &str = "devserver_offline";
const ENTRY_REASON_ACCESS_DENIED: &str = "access_denied";

#[derive(Debug, Deserialize)]
struct DesktopEntryBody {
    #[serde(default)]
    path: Option<String>,
    /// Optional explicit target, recorded by chan-desktop from the
    /// authorize callback's devserver pick: the devserver owner's
    /// username (absent = the caller's own devservers) and the full
    /// devserver id. Absent both = first-accessible-live fallback.
    #[serde(default)]
    owner: Option<String>,
    /// Immutable owner identity from the authenticated roster. Required for
    /// every explicit target; usernames are routing/display labels only.
    #[serde(default)]
    owner_user_id: Option<Uuid>,
    #[serde(default)]
    devserver_id: Option<String>,
}

/// Answers for ONE connection, so the fields stay singular. `username`
/// names the devserver's OWNER (the wildcard host label); it equals
/// the caller except for shared devservers targeted via `owner`.
#[derive(Serialize)]
struct DesktopEntryResponse {
    owner_user_id: Uuid,
    username: String,
    devserver_id: String,
    proxy_origin: String,
    entry_exchange_url: String,
    entry_credential: String,
    expires_at: DateTime<Utc>,
}

async fn desktop_devserver_entry(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<DesktopEntryBody>,
) -> Result<Response> {
    client_devserver_entry(
        state,
        headers,
        body,
        &[DESKTOP_CONNECT_SCOPE, DESKTOP_ACCOUNT_SCOPE],
        gateway_common::devserver_gate::ClientType::Desktop,
        "desktop",
    )
    .await
}

async fn mobile_devserver_entry(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<DesktopEntryBody>,
) -> Result<Response> {
    client_devserver_entry(
        state,
        headers,
        body,
        &[MOBILE_ACCOUNT_SCOPE],
        gateway_common::devserver_gate::ClientType::Mobile,
        "mobile",
    )
    .await
}

async fn client_devserver_entry(
    state: AppState,
    headers: HeaderMap,
    body: DesktopEntryBody,
    allowed_scopes: &[&str],
    client_type: gateway_common::devserver_gate::ClientType,
    client_label: &'static str,
) -> Result<Response> {
    let token = bearer_token(&headers).ok_or(Error::Unauthorized)?;
    let validated = state
        .api_tokens
        .validate(token, &request_meta(&headers))
        .await?;
    if !validated
        .scopes
        .iter()
        .any(|scope| allowed_scopes.contains(&scope.as_str()))
    {
        tracing::warn!(
            user = %validated.username,
            "{client_label} entry denied: no {client_label} scope on the token",
        );
        return Err(Error::Unauthorized);
    }

    // Resolve the target owner: an explicit `owner` names a devserver
    // shared with the caller; absent = the caller's own. Unknown
    // owner reads as access_denied so the desktop clears its stored
    // selection without learning whether the handle exists.
    let explicit_target =
        body.owner.is_some() || body.owner_user_id.is_some() || body.devserver_id.is_some();
    let (owner_id, owner_username) = if explicit_target {
        let owner_id = body
            .owner_user_id
            .ok_or_else(|| Error::DesktopEntryNotFound {
                reason: ENTRY_REASON_ACCESS_DENIED,
                username: body.owner.clone().unwrap_or_default(),
                label: None,
            })?;
        if body.devserver_id.is_none() {
            return Err(Error::DesktopEntryNotFound {
                reason: ENTRY_REASON_DEVSERVER_OFFLINE,
                username: body.owner.clone().unwrap_or_default(),
                label: None,
            });
        }
        if owner_id == validated.user_id {
            (validated.user_id, validated.username.clone())
        } else {
            let owner_user = state
                .cfg
                .profile_client
                .get_user(owner_id)
                .await?
                .ok_or_else(|| Error::DesktopEntryNotFound {
                    reason: ENTRY_REASON_ACCESS_DENIED,
                    username: body.owner.clone().unwrap_or_default(),
                    label: None,
                })?;
            (owner_user.id, owner_user.username)
        }
    } else {
        (validated.user_id, validated.username.clone())
    };
    let mut selector = match body.devserver_id.as_deref() {
        None => None,
        Some(raw) => {
            Some(
                sanitize_disc_selector(raw).ok_or_else(|| Error::DesktopEntryNotFound {
                    reason: ENTRY_REASON_DEVSERVER_OFFLINE,
                    username: owner_username.clone(),
                    label: None,
                })?,
            )
        }
    };

    if owner_id != validated.user_id {
        // Authorize a foreign selection before consulting its live directory.
        // Prefixes resolve against grants, so even ambiguity reveals no liveness.
        let selected = selector
            .as_deref()
            .expect("explicit foreign target has a selector");
        let target_id = if is_devserver_id_shape(selected) {
            Some(selected.to_owned())
        } else {
            let shares = state
                .cfg
                .profile_client
                .list_incoming_shares(validated.user_id)
                .await?;
            let ids = shares
                .into_iter()
                .filter(|share| {
                    share.owner_user_id == owner_id && share.devserver_id.starts_with(selected)
                })
                .map(|share| share.devserver_id)
                .collect::<std::collections::BTreeSet<_>>();
            let mut matching = ids.into_iter();
            match (matching.next(), matching.next()) {
                (Some(id), None) => Some(id),
                _ => None,
            }
        };
        let allowed = match target_id.as_deref() {
            Some(id) => state
                .cfg
                .profile_client
                .devserver_access(owner_id, id, validated.user_id)
                .await?
                .is_some_and(|access| access.access),
            None => false,
        };
        if !allowed {
            return Err(Error::DesktopEntryNotFound {
                reason: ENTRY_REASON_ACCESS_DENIED,
                username: owner_username,
                label: None,
            });
        }
        selector = target_id;
    }

    let target = resolve_entry_target(
        &state,
        owner_id,
        &owner_username,
        validated.user_id,
        selector.as_deref(),
    )
    .await?;
    let (devserver_id, proxy_id, proxy_base_url) = match target {
        EntryTarget::Ok {
            devserver_id,
            proxy_id,
            proxy_base_url,
        } => (devserver_id, proxy_id, proxy_base_url),
        EntryTarget::Offline if explicit_target => {
            return Err(Error::DesktopEntryNotFound {
                reason: ENTRY_REASON_DEVSERVER_OFFLINE,
                username: owner_username,
                label: None,
            });
        }
        EntryTarget::Offline => {
            tracing::info!(
                user = %validated.username,
                "desktop entry: no live tunnel",
            );
            return Err(desktop_entry_no_tunnel(&state, &validated).await);
        }
        EntryTarget::Denied => {
            return Err(Error::DesktopEntryNotFound {
                reason: ENTRY_REASON_ACCESS_DENIED,
                username: owner_username,
                label: None,
            });
        }
    };

    let path = validate_desktop_entry_path(body.path.as_deref())?;
    // The desktop pins this exact origin as its sole native-authority
    // source, so it must come from the controller row's node base:
    // a row outside the configured proxy namespace is an upstream
    // failure, never a fallback to the shared apex.
    let tenant = state
        .cfg
        .tenant_origin_for(&owner_username, &devserver_id, &proxy_id, &proxy_base_url)
        .map_err(|e| Error::Upstream(e.to_string()))?;
    let tenant_url: url::Url = tenant
        .origin
        .parse()
        .map_err(|e| Error::Upstream(format!("invalid resolved tenant origin: {e}")))?;
    let aud = chan_tunnel_proto::gateway_assertion::canonical_audience(
        tenant_url.scheme(),
        &tenant.authority,
    );
    let entry_token = gateway_common::devserver_gate::encode_entry(
        &state.cfg.entry_signer,
        validated.user_id,
        owner_id,
        client_type,
        &devserver_id,
        &aud,
        &proxy_id,
        &path,
    )
    .map_err(|e| Error::Anyhow(anyhow::anyhow!("mint {client_label} entry token: {e}")))?;
    let proxy_origin = tenant.origin;
    let entry_exchange_url = format!(
        "{}{}",
        proxy_origin.trim_end_matches('/'),
        gateway_common::devserver_gate::ENTRY_EXCHANGE_PATH,
    );
    tracing::info!(
        user = %validated.username,
        owner = %owner_username,
        devserver_id = %devserver_id,
        path = %path,
        "{client_label} entry: minted entry credential",
    );
    let mut response = Json(DesktopEntryResponse {
        owner_user_id: owner_id,
        username: owner_username,
        devserver_id,
        proxy_origin,
        entry_exchange_url,
        entry_credential: entry_token,
        expires_at: Utc::now() + chrono::Duration::seconds(30),
    })
    .into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response.headers_mut().insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    Ok(response)
}

/// Classify a no-live-tunnel desktop entry for the 404 body: no
/// devserver registered at all vs registered but not currently
/// connected. Best-effort: a failed owned-devserver lookup degrades to
/// the plain 404 so the narration never changes the endpoint's failure
/// mode.
async fn desktop_entry_no_tunnel(state: &AppState, validated: &ValidatedToken) -> Error {
    let owned = match state
        .cfg
        .profile_client
        .list_owned_devservers(validated.user_id)
        .await
    {
        Ok(owned) => owned,
        Err(e) => {
            tracing::warn!(
                user = %validated.username,
                error = %e,
                "desktop entry: owned-devserver lookup failed",
            );
            return Error::NotFound;
        }
    };
    let (reason, label) = match owned.into_iter().next() {
        Some(d) => (ENTRY_REASON_DEVSERVER_OFFLINE, Some(d.label)),
        None => (ENTRY_REASON_NO_DEVSERVER, None),
    };
    Error::DesktopEntryNotFound {
        reason,
        username: validated.username.clone(),
        label,
    }
}

pub(crate) fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
}

fn validate_desktop_entry_path(path: Option<&str>) -> Result<String> {
    let path = path.unwrap_or("/").trim();
    gateway_common::devserver_gate::validate_entry_next_path(path)
        .map_err(|_| Error::BadRequest("invalid entry path".into()))?;
    Ok(path.to_string())
}

async fn internal_auth(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: axum::extract::Request,
    next: Next,
) -> std::result::Result<Response, Error> {
    let provided = bearer_token(&headers);
    match provided {
        Some(t) if ct_eq(t, &state.cfg.internal_auth_token) => Ok(next.run(request).await),
        _ => Err(Error::Unauthorized),
    }
}

async fn session_internal_auth(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: axum::extract::Request,
    next: Next,
) -> std::result::Result<Response, Error> {
    let expected = &state.cfg.session_internal_auth_token;
    if expected.is_empty() {
        return Err(Error::NotFound);
    }
    match bearer_token(&headers) {
        Some(token) if ct_eq(token, expected) => Ok(next.run(request).await),
        _ => Err(Error::Unauthorized),
    }
}

/// Gate for the /admin/v1/* operator surface. An empty
/// IDENTITY_ADMIN_TOKEN disables the surface outright: 404, exactly
/// what an unknown route answers, so a probe cannot tell a disabled
/// deployment from one without the routes. With the surface enabled,
/// a wrong or missing bearer is a plain 401.
async fn admin_auth(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: axum::extract::Request,
    next: Next,
) -> std::result::Result<Response, Error> {
    let expected = &state.cfg.identity_admin_token;
    if expected.is_empty() {
        return Err(Error::NotFound);
    }
    let provided = bearer_token(&headers);
    match provided {
        Some(t) if ct_eq(t, expected) => Ok(next.run(request).await),
        _ => Err(Error::Unauthorized),
    }
}

async fn account_admin_auth(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: axum::extract::Request,
    next: Next,
) -> std::result::Result<Response, Error> {
    let operator = &state.cfg.identity_admin_token;
    let account = &state.cfg.account_admin_token;
    if operator.is_empty() && account.is_empty() {
        return Err(Error::NotFound);
    }
    let authorized = bearer_token(&headers)
        .map(|token| {
            // Evaluate both credentials without short-circuiting their comparison.
            configured_token_matches(token, operator) | configured_token_matches(token, account)
        })
        .unwrap_or(false);
    if authorized {
        Ok(next.run(request).await)
    } else {
        Err(Error::Unauthorized)
    }
}

fn configured_token_matches(provided: &str, expected: &str) -> bool {
    // Compare even an empty configured token to preserve the constant-time path.
    !expected.is_empty() & ct_eq(provided, expected)
}

#[derive(Deserialize)]
struct SessionWhoamiRequest {
    session: String,
}

impl std::fmt::Debug for SessionWhoamiRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionWhoamiRequest")
            .field("session", &"[REDACTED]")
            .finish()
    }
}

#[derive(Serialize)]
struct SessionWhoamiUser {
    id: Uuid,
    username: String,
    blocked: bool,
}

#[derive(Serialize)]
struct SessionWhoamiSession {
    authenticated_at: DateTime<Utc>,
}

#[derive(Serialize)]
struct SessionWhoamiResponse {
    user: SessionWhoamiUser,
    session: SessionWhoamiSession,
}

async fn session_whoami(
    State(state): State<AppState>,
    Json(body): Json<SessionWhoamiRequest>,
) -> Result<Json<SessionWhoamiResponse>> {
    let session_id = TowerSessionId::from_str(&body.session).map_err(|_| Error::Unauthorized)?;
    let record = state
        .session_store
        .load(&session_id)
        .await
        .map_err(|error| Error::Anyhow(anyhow::anyhow!("session load: {error}")))?
        .ok_or(Error::Unauthorized)?;
    let indexed = sqlx::query_as::<_, (Uuid, DateTime<Utc>)>(
        "SELECT user_id, authenticated_at FROM identity_session_index WHERE store_id = $1",
    )
    .bind(session_id.to_string())
    .fetch_optional(&state.pool)
    .await?
    .ok_or(Error::Unauthorized)?;
    let record_user_id = record
        .data
        .get(KEY_USER)
        .and_then(|value| serde_json::from_value::<Uuid>(value.clone()).ok())
        .ok_or(Error::Unauthorized)?;
    let record_authenticated_at = record
        .data
        .get(KEY_AUTHENTICATED_AT)
        .and_then(|value| serde_json::from_value::<DateTime<Utc>>(value.clone()).ok())
        .ok_or(Error::Unauthorized)?;
    if record_user_id != indexed.0 || record_authenticated_at != indexed.1 {
        return Err(Error::Unauthorized);
    }
    let user = state
        .cfg
        .profile_client
        .get_user(indexed.0)
        .await?
        .ok_or(Error::Unauthorized)?;
    if user.is_blocked() {
        return Err(Error::Unauthorized);
    }
    Ok(Json(SessionWhoamiResponse {
        user: SessionWhoamiUser {
            id: user.id,
            username: user.username,
            blocked: false,
        },
        session: SessionWhoamiSession {
            authenticated_at: indexed.1,
        },
    }))
}

#[derive(Debug, Default, Deserialize)]
struct OAuthSessionQuery {
    user_id: Option<Uuid>,
    limit: Option<i64>,
    offset: Option<i64>,
}

#[derive(Debug, Serialize, sqlx::FromRow)]
struct OAuthSessionView {
    id: Uuid,
    user_id: Uuid,
    authenticated_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
}

async fn prune_session_index(state: &AppState) -> Result<()> {
    sqlx::query(
        "DELETE FROM identity_session_index i \
         WHERE NOT EXISTS ( \
           SELECT 1 FROM tower_sessions.session s \
           WHERE s.id = i.store_id AND s.expiry_date > now() \
         )",
    )
    .execute(&state.pool)
    .await?;
    Ok(())
}

async fn admin_list_oauth_sessions(
    State(state): State<AppState>,
    Query(query): Query<OAuthSessionQuery>,
) -> Result<Json<Vec<OAuthSessionView>>> {
    let limit = query.limit.unwrap_or(100);
    let offset = query.offset.unwrap_or(0);
    if !(1..=200).contains(&limit) || offset < 0 {
        return Err(Error::BadRequest("invalid pagination".into()));
    }
    prune_session_index(&state).await?;
    let rows = sqlx::query_as::<_, OAuthSessionView>(
        "SELECT i.admin_session_id AS id, i.user_id, i.authenticated_at, \
                s.expiry_date AS expires_at \
         FROM identity_session_index i \
         JOIN tower_sessions.session s ON s.id = i.store_id \
         WHERE ($1::uuid IS NULL OR i.user_id = $1) \
           AND s.expiry_date > now() \
         ORDER BY i.authenticated_at DESC, i.admin_session_id DESC \
         LIMIT $2 OFFSET $3",
    )
    .bind(query.user_id)
    .bind(limit)
    .bind(offset)
    .fetch_all(&state.pool)
    .await?;
    Ok(Json(rows))
}

#[derive(Serialize)]
struct OAuthRevocationResponse {
    oauth_sessions_revoked: usize,
}

async fn revoke_oauth_session_by_admin_id(
    state: &AppState,
    admin_session_id: Uuid,
) -> Result<usize> {
    let store_id = sqlx::query_scalar::<_, String>(
        "SELECT store_id FROM identity_session_index WHERE admin_session_id = $1",
    )
    .bind(admin_session_id)
    .fetch_optional(&state.pool)
    .await?;
    let Some(store_id) = store_id else {
        return Ok(0);
    };
    let active = match TowerSessionId::from_str(&store_id) {
        Ok(session_id) => {
            let active = state
                .session_store
                .load(&session_id)
                .await
                .map_err(|error| Error::Anyhow(anyhow::anyhow!("session load: {error}")))?
                .is_some();
            state
                .session_store
                .delete(&session_id)
                .await
                .map_err(|error| Error::Anyhow(anyhow::anyhow!("session delete: {error}")))?;
            active
        }
        Err(_) => false,
    };
    sqlx::query("DELETE FROM identity_session_index WHERE admin_session_id = $1")
        .bind(admin_session_id)
        .execute(&state.pool)
        .await?;
    Ok(usize::from(active))
}

async fn admin_revoke_oauth_session(
    State(state): State<AppState>,
    Path(admin_session_id): Path<Uuid>,
) -> Result<Json<OAuthRevocationResponse>> {
    let revoked = revoke_oauth_session_by_admin_id(&state, admin_session_id).await?;
    Ok(Json(OAuthRevocationResponse {
        oauth_sessions_revoked: revoked,
    }))
}

async fn revoke_user_oauth_sessions(state: &AppState, user_id: Uuid) -> Result<usize> {
    let ids = sqlx::query_scalar::<_, Uuid>(
        "SELECT admin_session_id FROM identity_session_index WHERE user_id = $1",
    )
    .bind(user_id)
    .fetch_all(&state.pool)
    .await?;
    let mut revoked = 0;
    for id in ids {
        revoked += revoke_oauth_session_by_admin_id(state, id).await?;
    }
    Ok(revoked)
}

async fn admin_revoke_user_oauth_sessions(
    State(state): State<AppState>,
    Path(user_id): Path<Uuid>,
) -> Result<Json<OAuthRevocationResponse>> {
    let revoked = revoke_user_oauth_sessions(&state, user_id).await?;
    Ok(Json(OAuthRevocationResponse {
        oauth_sessions_revoked: revoked,
    }))
}

#[derive(Serialize)]
struct OAuthSessionOverview {
    generated_at: DateTime<Utc>,
    oauth_sessions_active: i64,
}

async fn admin_oauth_session_overview(
    State(state): State<AppState>,
) -> Result<Json<OAuthSessionOverview>> {
    prune_session_index(&state).await?;
    let active = sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*)::bigint \
         FROM identity_session_index i \
         JOIN tower_sessions.session s ON s.id = i.store_id \
         WHERE s.expiry_date > now()",
    )
    .fetch_one(&state.pool)
    .await?;
    Ok(Json(OAuthSessionOverview {
        generated_at: Utc::now(),
        oauth_sessions_active: active,
    }))
}

#[derive(Debug, Deserialize)]
struct AdminDevserverPolicyBody {
    enabled: bool,
    max_connected_devservers: i32,
}

/// A composite admin route answers a failed drain leg with counts only, and
/// the controller client leaves logging to its caller, so this is the one
/// server-side record of which call failed and the operation, status and
/// body prefix its error carries.
fn warn_drain_failure<T, E: std::fmt::Display>(
    route: &'static str,
    leg: &'static str,
    user_id: Option<Uuid>,
    result: &std::result::Result<T, E>,
) {
    if let Err(error) = result {
        tracing::warn!(
            route,
            leg,
            user_id = user_id.map(tracing::field::display),
            %error,
            "admin control-plane drain failed"
        );
    }
}

fn composite_failure(
    durable: serde_json::Value,
    oauth_sessions_revoked: usize,
    tenant_sessions_revoked: usize,
    tunnels_evicted: usize,
) -> Response {
    (
        StatusCode::BAD_GATEWAY,
        Json(serde_json::json!({
            "error": "partial control-plane drain",
            "durable": durable,
            "oauth_sessions_revoked": oauth_sessions_revoked,
            "tenant_sessions_revoked": tenant_sessions_revoked,
            "tunnels_evicted": tunnels_evicted,
        })),
    )
        .into_response()
}

async fn admin_get_devserver_policy(
    State(state): State<AppState>,
    Path(user_id): Path<Uuid>,
) -> std::result::Result<Json<serde_json::Value>, Response> {
    let policy = state
        .cfg
        .profile_client
        .admin_get_devserver_policy(user_id)
        .await
        .map_err(|error| Error::from(error).into_response())?
        .ok_or_else(|| Error::NotFound.into_response())?;
    Ok(Json(serde_json::json!({
        "policy": policy,
        "tenant_sessions_revoked": 0,
        "tunnels_evicted": 0,
    })))
}

async fn admin_put_devserver_policy(
    State(state): State<AppState>,
    Path(user_id): Path<Uuid>,
    Json(body): Json<AdminDevserverPolicyBody>,
) -> std::result::Result<Json<serde_json::Value>, Response> {
    let previous = state
        .cfg
        .profile_client
        .admin_get_devserver_policy(user_id)
        .await
        .map_err(|error| Error::from(error).into_response())?;
    let policy = state
        .cfg
        .profile_client
        .admin_put_devserver_policy(user_id, body.enabled, body.max_connected_devservers)
        .await
        .map_err(|error| Error::from(error).into_response())?;
    let drain = !body.enabled
        || previous.as_ref().is_some_and(|old| {
            old.enabled
                && body.enabled
                && body.max_connected_devservers <= old.max_connected_devservers
        });
    if !drain {
        return Ok(Json(serde_json::json!({
            "policy": policy,
            "tenant_sessions_revoked": 0,
            "tunnels_evicted": 0,
        })));
    }
    let (sessions, tunnels) = tokio::join!(
        state.cfg.workspace_admin.revoke_owner_sessions(user_id),
        state.cfg.workspace_admin.kill_owner_tunnels(user_id),
    );
    let tenant_sessions_revoked = sessions
        .as_ref()
        .map(|result| result.tenant_sessions_revoked)
        .unwrap_or(0);
    let tunnels_evicted = tunnels.as_ref().copied().unwrap_or(0);
    if sessions.is_err() || tunnels.is_err() {
        let route = "devserver-policy";
        warn_drain_failure(route, "session revoke", Some(user_id), &sessions);
        warn_drain_failure(route, "tunnel kill", Some(user_id), &tunnels);
        return Err(composite_failure(
            serde_json::json!({ "policy": policy }),
            0,
            tenant_sessions_revoked,
            tunnels_evicted,
        ));
    }
    Ok(Json(serde_json::json!({
        "policy": policy,
        "tenant_sessions_revoked": tenant_sessions_revoked,
        "tunnels_evicted": tunnels_evicted,
    })))
}

#[derive(Deserialize)]
struct OidcSubjectQuery {
    #[serde(default)]
    sub: String,
}

/// `GET /admin/v1/users/by-oidc-subject?sub=` -- the user linked to `sub`
/// at the configured OpenID Connect issuer. The caller knows only the
/// issuer's `sub`; the stored subject also names the issuer, which only
/// identity knows, so identity composes it exactly as the sign-in does.
/// No linked user is a 404; a gateway without an issuer is a 409, so a
/// caller pointed at the wrong gateway does not read "no such member".
async fn admin_user_by_oidc_subject(
    State(state): State<AppState>,
    Query(query): Query<OidcSubjectQuery>,
) -> Result<Json<User>> {
    let oidc = state
        .cfg
        .providers
        .iter()
        .find(|provider| provider.name() == "oidc")
        .ok_or_else(|| Error::Conflict("no OpenID Connect issuer is configured".into()))?;
    if query.sub.is_empty() {
        return Err(Error::BadRequest("sub is required".into()));
    }
    state
        .cfg
        .profile_client
        .find_user_by_identity("oidc", &oidc.stored_subject(&query.sub))
        .await?
        .map(Json)
        .ok_or(Error::NotFound)
}

async fn admin_get_fleet(
    State(state): State<AppState>,
) -> std::result::Result<Json<serde_json::Value>, Response> {
    let policy = state
        .cfg
        .profile_client
        .admin_get_fleet_policy()
        .await
        .map_err(|error| Error::from(error).into_response())?;
    Ok(Json(serde_json::json!(policy)))
}

async fn admin_pause_fleet(
    State(state): State<AppState>,
) -> std::result::Result<Json<serde_json::Value>, Response> {
    let policy = state
        .cfg
        .profile_client
        .admin_put_fleet_policy(false)
        .await
        .map_err(|error| Error::from(error).into_response())?;
    let (sessions, tunnels) = tokio::join!(
        state.cfg.workspace_admin.revoke_all_sessions(),
        state.cfg.workspace_admin.kill_all_tunnels(),
    );
    let tenant_sessions_revoked = sessions
        .as_ref()
        .map(|result| result.tenant_sessions_revoked)
        .unwrap_or(0);
    let tunnels_evicted = tunnels.as_ref().copied().unwrap_or(0);
    if sessions.is_err() || tunnels.is_err() {
        let route = "fleet pause";
        warn_drain_failure(route, "session revoke", None, &sessions);
        warn_drain_failure(route, "tunnel kill", None, &tunnels);
        return Err(composite_failure(
            serde_json::json!({ "admissions_enabled": policy.admissions_enabled }),
            0,
            tenant_sessions_revoked,
            tunnels_evicted,
        ));
    }
    Ok(Json(serde_json::json!({
        "admissions_enabled": policy.admissions_enabled,
        "tenant_sessions_revoked": tenant_sessions_revoked,
        "tunnels_evicted": tunnels_evicted,
    })))
}

async fn admin_resume_fleet(
    State(state): State<AppState>,
) -> std::result::Result<Json<serde_json::Value>, Response> {
    let policy = state
        .cfg
        .profile_client
        .admin_put_fleet_policy(true)
        .await
        .map_err(|error| Error::from(error).into_response())?;
    Ok(Json(serde_json::json!({
        "admissions_enabled": policy.admissions_enabled,
        "tenant_sessions_revoked": 0,
        "tunnels_evicted": 0,
    })))
}

async fn admin_revoke_user_access(
    State(state): State<AppState>,
    Path(user_id): Path<Uuid>,
) -> std::result::Result<Json<serde_json::Value>, Response> {
    let durable = state
        .cfg
        .profile_client
        .admin_revoke_user_access(user_id)
        .await
        .map_err(|error| Error::from(error).into_response())?;
    let (oauth, sessions, tunnels) = tokio::join!(
        revoke_user_oauth_sessions(&state, user_id),
        state.cfg.workspace_admin.revoke_subject_sessions(user_id),
        state.cfg.workspace_admin.kill_owner_tunnels(user_id),
    );
    let oauth_sessions_revoked = oauth.as_ref().copied().unwrap_or(0);
    let tenant_sessions_revoked = sessions
        .as_ref()
        .map(|result| result.tenant_sessions_revoked)
        .unwrap_or(0);
    let tunnels_evicted = tunnels.as_ref().copied().unwrap_or(0);
    if oauth.is_err() || sessions.is_err() || tunnels.is_err() {
        let route = "access revoke";
        warn_drain_failure(route, "oauth session revoke", Some(user_id), &oauth);
        warn_drain_failure(route, "session revoke", Some(user_id), &sessions);
        warn_drain_failure(route, "tunnel kill", Some(user_id), &tunnels);
        return Err(composite_failure(
            serde_json::json!({
                "user_id": durable.user_id,
                "username": durable.username,
                "pats_revoked": durable.pats_revoked,
            }),
            oauth_sessions_revoked,
            tenant_sessions_revoked,
            tunnels_evicted,
        ));
    }
    Ok(Json(serde_json::json!({
        "user_id": durable.user_id,
        "username": durable.username,
        "pats_revoked": durable.pats_revoked,
        "oauth_sessions_revoked": oauth_sessions_revoked,
        "tenant_sessions_revoked": tenant_sessions_revoked,
        "tunnels_evicted": tunnels_evicted,
    })))
}

async fn admin_delete_user(
    State(state): State<AppState>,
    Path(user_id): Path<Uuid>,
) -> std::result::Result<Json<serde_json::Value>, Response> {
    let profile_existed = state
        .cfg
        .profile_client
        .get_user(user_id)
        .await
        .map_err(|error| Error::from(error).into_response())?
        .is_some();
    if !profile_existed {
        return Ok(Json(serde_json::json!({
            "user_id": user_id,
            "profile_existed": false,
            "sessions_deleted": 0,
        })));
    }
    state
        .cfg
        .profile_client
        .mark_user_pending_delete(user_id)
        .await
        .map_err(|error| Error::from(error).into_response())?;
    let (oauth, sessions, tunnels) = tokio::join!(
        revoke_user_oauth_sessions(&state, user_id),
        state.cfg.workspace_admin.revoke_subject_sessions(user_id),
        state.cfg.workspace_admin.kill_owner_tunnels(user_id),
    );
    let oauth_sessions_revoked = oauth.as_ref().copied().unwrap_or(0);
    let tenant_sessions_revoked = sessions
        .as_ref()
        .map(|result| result.tenant_sessions_revoked)
        .unwrap_or(0);
    let tunnels_evicted = tunnels.as_ref().copied().unwrap_or(0);
    if oauth.is_err() || sessions.is_err() || tunnels.is_err() {
        let route = "user delete";
        warn_drain_failure(route, "oauth session revoke", Some(user_id), &oauth);
        warn_drain_failure(route, "session revoke", Some(user_id), &sessions);
        warn_drain_failure(route, "tunnel kill", Some(user_id), &tunnels);
        return Err(composite_failure(
            serde_json::json!({
                "user_id": user_id,
                "profile_existed": true,
            }),
            oauth_sessions_revoked,
            tenant_sessions_revoked,
            tunnels_evicted,
        ));
    }

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(55);
    loop {
        if state
            .cfg
            .profile_client
            .get_user(user_id)
            .await
            .map_err(|error| Error::from(error).into_response())?
            .is_none()
        {
            return Ok(Json(serde_json::json!({
                "user_id": user_id,
                "profile_existed": true,
                "sessions_deleted": oauth_sessions_revoked,
            })));
        }
        if tokio::time::Instant::now() >= deadline {
            tracing::warn!(
                %user_id,
                "admin user delete: profile row still present at the deadline"
            );
            return Err(composite_failure(
                serde_json::json!({
                    "user_id": user_id,
                    "profile_existed": true,
                    "delete_pending": true,
                }),
                oauth_sessions_revoked,
                tenant_sessions_revoked,
                tunnels_evicted,
            ));
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
}

#[derive(Debug, Deserialize)]
struct AdminCreateTokenBody {
    email: String,
    /// Scopes to grant. Absent/empty falls back to
    /// `DEFAULT_TOKEN_SCOPES` (`["tunnel"]`), matching the SPA mint;
    /// shape validation (blank / oversized / duplicate entries) is
    /// the same `ApiTokenService::create` pass the SPA path runs.
    #[serde(default)]
    scopes: Option<Vec<String>>,
    #[serde(default)]
    label: Option<String>,
    /// Lifetime in days. Absent = the token never expires (operator
    /// surface; the browser-flow clamp does not apply).
    #[serde(default)]
    expires_days: Option<u32>,
}

/// `POST /admin/v1/tokens` -- mint a PAT for a user by email, without
/// a browser flow. Provisioning surface for chan-gateway-admin; the
/// response is the same one-time `CreatedTokenView` the SPA mint
/// answers, secret included.
async fn admin_tokens_create(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<AdminCreateTokenBody>,
) -> Result<(StatusCode, Json<CreatedTokenView>)> {
    let uid = state
        .api_tokens
        .user_id_by_email(&body.email)
        .await?
        .ok_or(Error::NotFound)?;
    let scopes: Vec<String> = match body.scopes {
        Some(s) if !s.is_empty() => s,
        _ => DEFAULT_TOKEN_SCOPES
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
    };
    let label = body.label.as_deref().unwrap_or("admin mint");
    let expires_at = body
        .expires_days
        .filter(|d| *d > 0)
        .map(|d| token_expires_at(Utc::now(), TimeDelta::try_days(i64::from(d))))
        .transpose()?;
    let CreatedToken { token, secret } = state
        .api_tokens
        .create(
            NewToken {
                user_id: uid,
                label,
                expires_at,
                scopes: &scopes,
                origin: TokenOrigin::Admin,
            },
            &request_meta(&headers),
        )
        .await?;

    // Same gated path the SPA mint takes: a PAT is a devserver only
    // when it can dial (tunnel scope), so an operator minting e.g. a
    // desktop.account PAT registers no row.
    register_devserver_row(&state, uid, &secret, label, &scopes).await;

    Ok((
        StatusCode::CREATED,
        Json(CreatedTokenView {
            token: token.into(),
            secret,
        }),
    ))
}

/// `POST /admin/v1/tokens/{token_id}/revoke` -- operator revoke by
/// token id, without a browser session. Profile owns the durable side
/// (soft-revoke, `revoked_via_admin` audit row, subject-revocation
/// outbox); this route adds the same immediate first cut the SPA
/// revoke performs, so the owner's live tunnels and browser sessions
/// drop now instead of surviving until the next lease refresh and the
/// outbox settlement. 202 like the SPA revoke; unknown token id 404s.
async fn admin_tokens_revoke(
    State(state): State<AppState>,
    Path(token_id): Path<Uuid>,
) -> Result<StatusCode> {
    let uid = state
        .api_tokens
        .owner_of(token_id)
        .await?
        .ok_or(Error::NotFound)?;
    state
        .cfg
        .profile_client
        .admin_revoke_api_token(token_id)
        .await?;
    // Same best-effort posture as `tokens_revoke`: the durable revoke
    // has landed, so a failed cut only delays the drop until the next
    // validate; it must never fail the revoke.
    let (kill, revoke) = tokio::join!(
        state.cfg.workspace_admin.kill_owner_tunnels(uid),
        state.cfg.workspace_admin.revoke_subject_sessions(uid),
    );
    if let Err(error) = kill {
        tracing::warn!(error = ?error, user = %uid, "admin PAT first tunnel cut failed");
    }
    if let Err(error) = revoke {
        tracing::warn!(error = ?error, user = %uid, "admin PAT first session cut failed");
    }
    Ok(StatusCode::ACCEPTED)
}

#[derive(Debug, Deserialize)]
struct ValidateBody {
    token: String,
    /// Both fields are required for a tunnel admission validation and
    /// omitted together on the post-registration display-name refresh.
    #[serde(default)]
    proxy_id: Option<devserver_control_proto::ProxyId>,
    #[serde(default)]
    registration_id: Option<Uuid>,
    /// Optional display name the devserver announced in its tunnel
    /// `Hello` (devserver-proxy forwards it as a follow-up validate
    /// once the registration is accepted). When present, it refreshes
    /// the devserver row's label.
    #[serde(default)]
    name: Option<String>,
}

async fn validate_token(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<ValidateBody>,
) -> Result<Json<ValidatedToken>> {
    // Reject garbage before touching the throttle map. Otherwise every
    // random fingerprint takes a bucket slot under the LRU cap and an
    // attacker spamming malformed tokens can evict legitimate
    // fingerprints' state. A real PAT starts with `chan_pat_`; the same
    // 401 we'd return on "throttled" / "unknown token" keeps the shape
    // indistinguishable on the wire.
    if !body.token.starts_with(crate::api_tokens::TOKEN_PREFIX) {
        return Err(Error::Unauthorized);
    }
    // Per-token-fingerprint rate limit before the DB lookup. Same
    // shape as devserver-proxy's outer throttle: a throttled call comes
    // back as the same 401 an unknown-token call returns, so the
    // throttle is not observable on the wire. See the module doc
    // for the threat model.
    if !state.token_throttle.try_admit(&body.token) {
        tracing::warn!("internal validate_token throttled");
        return Err(Error::Unauthorized);
    }
    // Audit context for the `used` row: `request_meta` takes the first
    // X-Forwarded-For address and the User-Agent. devserver-proxy's
    // validator sends neither header, so both stay NULL on its calls
    // unless a hop in between adds them.
    let meta = request_meta(&headers);
    // Sanitized to profile's label bound so profile never has to
    // reject it; the upsert dedups within the owner's rows. `None`
    // for a name that is blank once the spoofing filter has run.
    let announced = body
        .name
        .as_deref()
        .and_then(sanitize_devserver_display_name);
    // `Some(label)` means "ensure the devserver row with this label".
    // The admission arm always ensures it: a redial mints nothing and
    // profile derives no devserver id of its own, so a row the sweeper
    // took comes back on this exchange, which a live tunnel drives on
    // every dial and every lease refresh. Access never reads the row:
    // profile's `devserver_access` passes the owner for being the owner
    // and a grantee on a grant row. The row is what profile lists as the
    // owner's devservers, so it gives the devserver its label on the
    // account page and the desktop roster and keeps it listed while it
    // is offline, and it is what the sweeper stamps as last seen. A dial
    // that announces no name therefore gets a label-less row, the same
    // shape the grant-create bootstrap inserts.
    let (v, row_label) = match (body.proxy_id, body.registration_id) {
        (Some(proxy_id), Some(registration_id)) if !registration_id.is_nil() => {
            let v = state
                .api_tokens
                .validate_for_admission(&body.token, proxy_id, registration_id, &meta)
                .await?;
            (v, Some(announced.as_deref().unwrap_or("")))
        }
        (None, None) if body.name.is_some() => {
            let v = state.api_tokens.validate(&body.token, &meta).await?;
            (v, announced.as_deref())
        }
        _ => {
            return Err(Error::BadRequest(
                "proxy_id and non-nil registration_id are required for admission".into(),
            ))
        }
    };
    // Through the same gated upsert every mint site uses: tunnel scope
    // only, best-effort. Detached, the way chan-tunnel-server detaches
    // the name announcement, because the caller of this route holds a
    // shorter budget for the whole exchange (5 s in devserver-proxy's
    // `IdentityValidator`) than the profile client's own bound (10 s):
    // waiting on profile here would turn a slow profile into a failed
    // dial and a refused lease refresh, and a lapsed lease closes a
    // live tunnel. The lease in this response, not the row, is what
    // keeps that tunnel up; an ensure that is lost with the task is
    // repeated by the next lease refresh a minute later.
    if let Some(label) = row_label {
        let label = label.to_owned();
        let user_id = v.user_id;
        let scopes = v.scopes.clone();
        let token = body.token;
        tokio::spawn(async move {
            register_devserver_row(&state, user_id, &token, &label, &scopes).await;
        });
    }
    Ok(Json(v))
}

/// Sanitize a tunnel-announced display name: drop invisible/spoofing
/// code points, map control characters to spaces, collapse whitespace,
/// and cap at profile's 64-byte label bound (on a char boundary).
/// `None` for a value that is blank after filtering. Defense in depth
/// against modified clients: a well-behaved client (`chan devserver`)
/// already strips control characters and applies the same bound, but
/// this name renders cross-user in grantees' rosters, so the
/// persistence sink filters too.
fn sanitize_devserver_display_name(raw: &str) -> Option<String> {
    const MAX: usize = 64;
    // Invisible and order-mangling code points are dropped outright (a
    // space would add a visible gap mid-word). Control characters (C0/C1
    // via `is_control`, covers ANSI escapes) map to a space instead so
    // words stay separated, then whitespace runs collapse.
    let mapped: String = raw
        .chars()
        .filter(|c| !is_invisible_char(*c))
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let collapsed = mapped.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    let mut end = MAX.min(collapsed.len());
    while !collapsed.is_char_boundary(end) {
        end -= 1;
    }
    Some(collapsed[..end].trim_end().to_string())
}

/// Zero-width space, joiner and non-joiner, ZWNBSP (BOM), and the bidi
/// embedding, override and isolate controls: invisible or order-mangling
/// in a name another person reads.
pub(crate) fn is_invisible_char(c: char) -> bool {
    matches!(
        c,
        '\u{200B}'..='\u{200D}' | '\u{FEFF}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

/// Bundle the audit-only request context (`client_ip` + `user_agent`)
/// for `ApiTokenService` calls.
pub(crate) fn request_meta(headers: &HeaderMap) -> RequestMeta {
    RequestMeta {
        ip: client_ip(headers),
        user_agent: user_agent(headers),
    }
}

pub(crate) fn client_ip(headers: &HeaderMap) -> Option<String> {
    // Production sits behind a reverse proxy that sets
    // X-Forwarded-For; in dev/test the header is absent and we
    // store NULL in the audit row. Stored as text so we don't
    // pull in the sqlx ipnetwork feature for an audit-only field.
    //
    // Trust boundary: the value is audit-only. *Never* use it for
    // authorization. If the service is ever reachable without nginx
    // in front, an attacker can spoof XFF and forge audit rows.
    // Operators must terminate XFF at nginx and either drop or
    // rewrite any inbound XFF so the chain we see comes only from
    // trusted hops.
    headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .and_then(|s| s.trim().parse::<std::net::IpAddr>().ok())
        .map(|ip| ip.to_string())
}

pub(crate) fn user_agent(headers: &HeaderMap) -> Option<String> {
    // Truncate at 256 *bytes* on a UTF-8 boundary, not chars. A 256-
    // char limit lets a UA string with 4-byte code points reach
    // ~1 KiB in the DB row, which serves no purpose. UA strings in
    // the wild are ASCII so the typical path is char_indices = byte
    // indices anyway; this only matters for adversarial inputs.
    headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(|s| {
            const MAX: usize = 256;
            if s.len() <= MAX {
                s.to_string()
            } else {
                // Walk back to the nearest UTF-8 boundary at or before MAX.
                let mut end = MAX;
                while !s.is_char_boundary(end) {
                    end -= 1;
                }
                s[..end].to_string()
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The request spans the public router opens for `uris`, as a DEBUG
    /// subscriber prints them when they open.
    async fn request_spans(uris: &[&str]) -> String {
        use std::io::Write;
        use std::sync::Mutex;
        use tower::ServiceExt;
        use tracing::instrument::WithSubscriber;

        #[derive(Clone, Default)]
        struct Capture(Arc<Mutex<Vec<u8>>>);
        impl Write for Capture {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://unused:unused@localhost/unused")
            .unwrap();
        pool.close().await;
        let (public, _internal) = routers(
            Arc::new(crate::config::test_config("https://proxy.chan.app")),
            PostgresStore::new(pool.clone()),
            ApiTokenService::new(pool),
            TokenThrottle::new(),
        );
        let capture = Capture::default();
        let writer = capture.clone();
        let dispatch = tracing::Dispatch::new(
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::DEBUG)
                .with_span_events(tracing_subscriber::fmt::format::FmtSpan::NEW)
                .without_time()
                .with_ansi(false)
                .with_writer(move || writer.clone())
                .finish(),
        );
        for uri in uris {
            let request = axum::http::Request::get(*uri)
                .body(axum::body::Body::empty())
                .unwrap();
            let _ = public
                .clone()
                .oneshot(request)
                .with_subscriber(dispatch.clone())
                .await;
        }
        let bytes = capture.0.lock().unwrap().clone();
        String::from_utf8(bytes).unwrap()
    }

    #[tokio::test]
    async fn the_callback_request_span_keeps_the_code_and_state_out() {
        let spans = request_spans(&[
            "/auth/github/callback?code=CODE-SENTINEL&state=STATE-SENTINEL",
            "/auth/oidc/callback?code=CODE-SENTINEL&state=STATE-SENTINEL",
            "/healthz?probe=QUERY-SENTINEL",
        ])
        .await;
        assert!(spans.contains("uri=/auth/github/callback "), "{spans}");
        assert!(spans.contains("uri=/auth/oidc/callback "), "{spans}");
        assert!(!spans.contains("CODE-SENTINEL"), "{spans}");
        assert!(!spans.contains("STATE-SENTINEL"), "{spans}");
        // Other requests keep their query in the span, so the capture can
        // see one.
        assert!(
            spans.contains("uri=/healthz?probe=QUERY-SENTINEL"),
            "{spans}"
        );
    }

    #[test]
    fn token_expiry_checks_duration_and_instant_bounds() {
        let now = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        for duration in [
            TimeDelta::try_seconds(i64::MAX),
            TimeDelta::try_seconds(9_000_000_000_000),
            TimeDelta::try_days(i64::MAX),
            TimeDelta::try_days(i64::from(u32::MAX)),
        ] {
            assert!(matches!(
                token_expires_at(now, duration),
                Err(Error::BadRequest(message)) if message == "invalid expires_in"
            ));
        }
        for seconds in [1, 3600, 30 * 86400, 365 * 86400] {
            assert_eq!(
                token_expires_at(now, TimeDelta::try_seconds(seconds)).unwrap(),
                DateTime::from_timestamp(now.timestamp() + seconds, 0).unwrap()
            );
        }
        assert_eq!(
            token_expires_at(now, TimeDelta::try_days(365)).unwrap(),
            DateTime::from_timestamp(now.timestamp() + 365 * 86400, 0).unwrap()
        );
    }

    #[test]
    fn client_ip_accepts_only_a_well_formed_leftmost_address() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_static("192.0.2.10, 198.51.100.20"),
        );
        assert_eq!(client_ip(&headers).as_deref(), Some("192.0.2.10"));

        headers.insert("x-forwarded-for", HeaderValue::from_static("2001:0db8::1"));
        assert_eq!(client_ip(&headers).as_deref(), Some("2001:db8::1"));

        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_static("attacker prose, 192.0.2.10"),
        );
        assert_eq!(client_ip(&headers), None);
    }

    #[tokio::test]
    async fn entry_handoff_preserves_origin_in_header_and_meta_policy() {
        let response =
            entry_handoff_response("https://alice--aaaaaaaaaaaa.p1.proxy.chan.app", "entry")
                .unwrap();
        assert_eq!(
            response.headers().get(header::REFERRER_POLICY),
            Some(&HeaderValue::from_static("strict-origin"))
        );
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(std::str::from_utf8(&body)
            .unwrap()
            .contains("<meta name=\"referrer\" content=\"strict-origin\">"));
    }

    #[test]
    fn reserved_usernames_are_strictly_sorted() {
        // The lookup is a binary_search, whose result is unspecified on
        // unsorted input: an out-of-order entry silently un-reserves every
        // name the probe sequence skips past.
        for pair in RESERVED_USERNAMES.windows(2) {
            assert!(
                pair[0] < pair[1],
                "out of order: {} >= {}",
                pair[0],
                pair[1]
            );
        }
        assert!(RESERVED_USERNAMES.binary_search(&"desktop").is_ok());
        assert!(RESERVED_USERNAMES.binary_search(&"devserver").is_ok());
        assert!(RESERVED_USERNAMES.binary_search(&"mobile").is_ok());
        assert!(RESERVED_USERNAMES.binary_search(&"signed-in").is_ok());
    }

    #[test]
    fn desktop_entry_path_accepts_single_slash_paths() {
        // The desktop's window-entry mint sends `/{prefix}/index.html` with
        // the prefix normalized to exactly one leading slash
        // (chan-desktop `window_entry_path`); this pins the accept side of
        // that contract.
        for ok in ["/", "/api/x/index.html", "/notes/index.html?w=abc"] {
            assert_eq!(
                validate_desktop_entry_path(Some(ok)).unwrap(),
                ok,
                "{ok} should validate"
            );
        }
        // An omitted path defaults to the devserver root, and surrounding
        // whitespace is trimmed before validation (the trimmed value is
        // what the entry URL is built from).
        assert_eq!(validate_desktop_entry_path(None).unwrap(), "/");
        assert_eq!(validate_desktop_entry_path(Some(" /x \n")).unwrap(), "/x");
    }

    #[test]
    fn desktop_entry_path_rejects_relative_and_url_shaped_paths() {
        for bad in [
            "",
            "  ",
            "api/x/index.html",
            "//evil.example/x",
            "https://evil.example/x",
            "/x\r\nHeader: y",
        ] {
            assert!(
                validate_desktop_entry_path(Some(bad)).is_err(),
                "{bad:?} should be rejected"
            );
        }
    }

    #[test]
    fn desktop_entry_path_rejects_every_signer_invalid_shape_as_bad_request() {
        for path in [
            "/a\\b".to_string(),
            "/a\tb".to_string(),
            "/a\0b".to_string(),
            format!("/{}", "a".repeat(2048)),
        ] {
            assert!(
                matches!(
                    validate_desktop_entry_path(Some(&path)),
                    Err(Error::BadRequest(_))
                ),
                "{path:?}"
            );
        }
    }

    #[test]
    fn desktop_entry_response_pins_full_identity_and_exact_origin_fields() {
        let full_id = "a".repeat(64);
        let proxy_origin = "https://alice--aaaaaaaaaaaa.p1.proxy.chan.app";
        let response = DesktopEntryResponse {
            owner_user_id: Uuid::nil(),
            username: "alice".to_string(),
            devserver_id: full_id.clone(),
            proxy_origin: proxy_origin.to_string(),
            entry_exchange_url: format!(
                "{proxy_origin}{}",
                gateway_common::devserver_gate::ENTRY_EXCHANGE_PATH
            ),
            entry_credential: "entry".to_string(),
            expires_at: Utc::now() + chrono::Duration::seconds(30),
        };
        let wire = serde_json::to_value(response).unwrap();
        assert_eq!(wire["username"], "alice");
        assert_eq!(wire["devserver_id"], full_id);
        assert_eq!(wire["proxy_origin"], proxy_origin);
        let entry_url = wire["entry_exchange_url"].as_str().unwrap();
        assert_eq!(
            url::Url::parse(entry_url)
                .unwrap()
                .origin()
                .ascii_serialization(),
            proxy_origin
        );
        assert_eq!(wire["entry_credential"], "entry");
        assert!(entry_url.split('?').nth(1).is_none());
        assert!(wire.get("entry_url").is_none());
        assert!(wire.get("expires_at").is_some());
    }

    #[test]
    fn devserver_display_name_sanitizes_to_the_label_bound() {
        // Trim; blank reads as absent.
        assert_eq!(
            sanitize_devserver_display_name("  office box  ").as_deref(),
            Some("office box")
        );
        assert_eq!(sanitize_devserver_display_name("   "), None);
        assert_eq!(sanitize_devserver_display_name(""), None);
        // Cap at 64 bytes so profile's label validation never rejects
        // the upsert; multi-byte chars are dropped whole.
        let long = "x".repeat(80);
        assert_eq!(
            sanitize_devserver_display_name(&long).as_deref(),
            Some("x".repeat(64).as_str())
        );
        let mut tricky = "x".repeat(63);
        tricky.push('é');
        assert_eq!(
            sanitize_devserver_display_name(&tricky).as_deref(),
            Some("x".repeat(63).as_str())
        );
    }

    #[test]
    fn devserver_display_name_filters_control_and_invisible_chars() {
        // The name renders cross-user in grantees' rosters; a modified
        // client must not smuggle in terminal escapes, unit-breaking
        // newlines, or spoofing code points.
        // Control characters map to spaces; runs collapse.
        assert_eq!(
            sanitize_devserver_display_name("office\r\nbox").as_deref(),
            Some("office box")
        );
        // ANSI escape: the ESC byte is a control character.
        assert_eq!(
            sanitize_devserver_display_name("a\u{1b}[31mb").as_deref(),
            Some("a [31mb")
        );
        // Bidi override / isolates are dropped outright.
        assert_eq!(
            sanitize_devserver_display_name("abc\u{202E}def").as_deref(),
            Some("abcdef")
        );
        assert_eq!(
            sanitize_devserver_display_name("x\u{2066}y\u{2069}z").as_deref(),
            Some("xyz")
        );
        // Zero-width space/joiner/non-joiner and ZWNBSP are dropped.
        assert_eq!(
            sanitize_devserver_display_name("of\u{200B}f\u{200C}i\u{200D}ce\u{FEFF}").as_deref(),
            Some("office")
        );
        // Nothing left after filtering reads as no name.
        assert_eq!(
            sanitize_devserver_display_name("\u{200B}\u{1b}\u{FEFF}"),
            None
        );
        // Plain unicode survives: accents, CJK, emoji.
        assert_eq!(
            sanitize_devserver_display_name("café 東京 🚀").as_deref(),
            Some("café 東京 🚀")
        );
    }

    #[test]
    fn session_cookie_name_is_host_prefixed_only_when_secure() {
        assert_eq!(session_cookie_name(true), "__Host-id_session");
        // Browsers reject `__Host-` without Secure; the insecure dev
        // name must be visibly distinct from the production one.
        assert_eq!(session_cookie_name(false), "id_session_insecure_dev");
    }

    #[test]
    fn oauth_return_to_accepts_only_same_origin_relative_paths() {
        let base = url::Url::parse("https://id.example.test").unwrap();
        for valid in ["/", "/account/", "/account/?tab=sessions&sort=newest"] {
            assert_eq!(validate_return_to(&base, valid).unwrap(), valid);
        }
        for invalid in [
            "",
            "account/",
            "https://evil.example/account",
            "//evil.example/account",
            "/\\evil.example",
            "/account/#fragment",
            "/%2fevil.example",
            "/%2Fevil.example",
            "/%5cevil.example",
            "/%5Cevil.example",
            "/account/%0aheader",
            "/account/%",
            "/account/%0",
            "/account/%gg",
            "/account/\r\nheader",
        ] {
            assert!(
                validate_return_to(&base, invalid).is_err(),
                "accepted {invalid:?}"
            );
        }
    }

    #[test]
    fn oauth_denial_marker_preserves_safe_query_parameters() {
        let base = url::Url::parse("https://id.example.test").unwrap();
        assert_eq!(
            append_denied_marker(&base, "/account/?tab=access").unwrap(),
            "/account/?tab=access&denied=oauth_login"
        );
    }

    #[tokio::test]
    async fn desktop_and_mobile_redeem_routes_refuse_cross_redemption() {
        use tower::ServiceExt;

        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://unused:unused@127.0.0.1/unused")
            .unwrap();
        pool.close().await;
        let state = AppState {
            cfg: Arc::new(crate::config::test_config("https://proxy.chan.app")),
            api_tokens: ApiTokenService::new(pool.clone()),
            token_throttle: TokenThrottle::new(),
            desktop_redemptions: Default::default(),
            mobile_redemptions: Default::default(),
            wireguard_refusals: Default::default(),
            pool: pool.clone(),
            session_store: PostgresStore::new(pool),
        };

        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let challenge = crate::desktop_authorize::challenge_for(verifier);
        let desktop_code = state.desktop_redemptions.insert(
            crate::desktop_authorize::RedeemPayload {
                id: Uuid::nil(),
                secret: "chan_pat_desktop".into(),
                label: "desktop".into(),
                expires_at: None,
                wireguard: None,
            },
            challenge.clone(),
        );
        let mobile_code = state.mobile_redemptions.insert(
            crate::desktop_authorize::RedeemPayload {
                id: Uuid::nil(),
                secret: "chan_pat_mobile".into(),
                label: "mobile".into(),
                expires_at: None,
                wireguard: None,
            },
            challenge,
        );

        let app = Router::new()
            .route(
                "/desktop/authorize/redeem",
                post(crate::desktop_authorize::redeem),
            )
            .route(
                "/mobile/authorize/redeem",
                post(crate::mobile_authorize::redeem),
            )
            .with_state(state);

        let post_redeem = |uri: &str, code: &str| {
            let app = app.clone();
            let body = serde_json::json!({
                "code": code,
                "code_verifier": verifier,
            })
            .to_string();
            let req = axum::http::Request::builder()
                .method(axum::http::Method::POST)
                .uri(uri)
                .header(header::CONTENT_TYPE, "application/json")
                .body(axum::body::Body::from(body))
                .unwrap();
            async move {
                let res = app.oneshot(req).await.unwrap();
                let status = res.status();
                let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
                    .await
                    .unwrap();
                (status, bytes)
            }
        };

        assert_eq!(
            post_redeem("/mobile/authorize/redeem", &desktop_code)
                .await
                .0,
            StatusCode::GONE
        );
        assert_eq!(
            post_redeem("/desktop/authorize/redeem", &mobile_code)
                .await
                .0,
            StatusCode::GONE
        );

        let (d_status, d_bytes) = post_redeem("/desktop/authorize/redeem", &desktop_code).await;
        assert_eq!(d_status, StatusCode::OK);
        let d_json: serde_json::Value = serde_json::from_slice(&d_bytes).unwrap();
        assert_eq!(d_json["secret"], "chan_pat_desktop");

        let (m_status, m_bytes) = post_redeem("/mobile/authorize/redeem", &mobile_code).await;
        assert_eq!(m_status, StatusCode::OK);
        let m_json: serde_json::Value = serde_json::from_slice(&m_bytes).unwrap();
        assert_eq!(m_json["secret"], "chan_pat_mobile");
        assert!(m_json.get("wireguard").is_none(), "{m_json}");
    }
}
