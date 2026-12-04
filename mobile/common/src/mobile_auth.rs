//! The single-webview auth surface: the OAuth callback the authentication
//! session captures, the devserver open that navigates the one webview, and
//! the app-lifecycle observer that pauses roster polling.
//!
//! The desktop answers its OAuth callback on a loopback listener and opens
//! each devserver tenant in a window of its own. This module carries the
//! mobile shape: `/mobile/authorize` (`mobile.account` scope) runs in a
//! platform browser session, which intercepts the
//! `chan://auth/callback` navigation in-process, and the captured query
//! settles through [`crate::auth`] (`POST /mobile/authorize/redeem`, with
//! unkept tokens self-revoked via `DELETE /mobile/v1/token`). Opening a
//! rostered devserver mints the window record, reinstalls the gateway
//! session cookies (each install returns only after the cookie store
//! confirms), and navigates the single webview to the tenant URL;
//! back-to-Computers navigates it home.
//!
//! The HTTP bridge callbacks that open devservers carry no app handle, so app
//! boot setup stashes one here (`stash_mobile_app_handle`); opens
//! refuse until setup completes. Roster polling pauses while the app is
//! backgrounded through a platform lifecycle observer registered during
//! app boot setup; the OS would freeze
//! the timers anyway, and the foreground transition resyncs immediately
//! instead of waiting out the poll period.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use tauri::Manager;

use crate::gateway::GatewayAttempt;

const RECOVERY_INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const RECOVERY_MAX_BACKOFF: Duration = Duration::from_secs(30);
/// How long one recovery attempt waits on its gateway's tunnel refresh
/// before reporting a retry; the refresh itself keeps running.
#[cfg(not(test))]
const REFRESH_WAIT: Duration = Duration::from_secs(12);
#[cfg(test)]
const REFRESH_WAIT: Duration = Duration::from_millis(300);
const RECOVERY_COMMAND_COOLDOWN: Duration = Duration::from_secs(30);
const LISTENER_RESTART_COOLDOWN: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ProxyProof {
    Proved,
    Restart,
    Unknown,
}

fn classify_proxy_probe(proof: &std::io::Result<bool>) -> ProxyProof {
    match proof {
        Ok(true) => ProxyProof::Proved,
        Ok(false) => ProxyProof::Restart,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::WouldBlock
                    | std::io::ErrorKind::TimedOut
                    | std::io::ErrorKind::Other
            ) =>
        {
            ProxyProof::Unknown
        }
        Err(_) => ProxyProof::Restart,
    }
}

#[derive(Default)]
pub(crate) struct ProxyTimeoutTracker {
    count: u8,
    last: Option<std::time::Instant>,
}

impl ProxyTimeoutTracker {
    fn observe(&mut self, proof: &std::io::Result<bool>, now: std::time::Instant) -> bool {
        if matches!(proof, Err(error) if error.kind() == std::io::ErrorKind::TimedOut) {
            if self
                .last
                .is_none_or(|last| now.duration_since(last) >= Duration::from_secs(1))
            {
                self.count = self.count.saturating_add(1);
                self.last = Some(now);
            }
            if self.count >= 3 {
                *self = Self::default();
                return true;
            }
        } else {
            *self = Self::default();
        }
        false
    }
}

#[derive(Clone, Copy)]
enum RecoveryPhase {
    Connecting,
    Retrying,
    ListenersReady,
    Ready,
}

impl RecoveryPhase {
    fn as_str(self) -> &'static str {
        match self {
            Self::Connecting => "connecting",
            Self::Retrying => "retrying",
            Self::ListenersReady => "listeners-ready",
            Self::Ready => "ready",
        }
    }
}

#[derive(Clone, Copy)]
enum RecoveryImpact<'a> {
    Gateway(&'a str),
    Listeners { proxy: bool, embedded: bool },
    CurrentPage,
}

fn recovery_event(
    phase: RecoveryPhase,
    sequence: u64,
    impact: RecoveryImpact<'_>,
    affects_current_page: bool,
    error: Option<&str>,
    replaced: bool,
) -> serde_json::Value {
    let gateway_id = match impact {
        RecoveryImpact::Gateway(id) => Some(id),
        RecoveryImpact::Listeners { .. } | RecoveryImpact::CurrentPage => None,
    };
    serde_json::json!({
        "phase": phase.as_str(),
        "sequence": sequence,
        "affectsCurrentPage": affects_current_page,
        "gatewayId": gateway_id,
        "error": error,
        "replaced": replaced,
    })
}

fn emit_recovery_state<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &crate::AppState,
    phase: RecoveryPhase,
    impact: RecoveryImpact<'_>,
    error: Option<&str>,
    replaced: bool,
) {
    let _owner = state.recovery_event_lock.lock().unwrap();
    let sequence = state
        .recovery_event_sequence
        .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
        + 1;
    let affects_current_page = app
        .get_webview_window("main")
        .and_then(|window| window.url().ok())
        .is_some_and(|url| {
            let launcher = crate::is_loopback_launcher_page(state, &url);
            let remote = crate::is_remote_devserver_page(state, &url);
            match impact {
                RecoveryImpact::Gateway(id) => crate::resolve_devserver_id_for_window(state, &url)
                    .and_then(|row| crate::gateway::parse_synthesized_id(&row))
                    .is_some_and(|(gateway, _, _)| gateway == id),
                RecoveryImpact::Listeners { proxy, embedded } => {
                    (proxy && (launcher || remote)) || (embedded && launcher)
                }
                RecoveryImpact::CurrentPage => launcher || remote,
            }
        });
    let payload = recovery_event(
        phase,
        sequence,
        impact,
        affects_current_page,
        error,
        replaced,
    );
    #[cfg(test)]
    if let Some(tap) = &*state.recovery_event_tap.lock().unwrap() {
        let _ = tap.send(payload.clone());
    }
    // The payload names a gateway and its error. A page it does not affect
    // ignores it, and must not learn of other gateways from it.
    if !affects_current_page {
        return;
    }
    let _ = tauri::Emitter::emit(app, "mobile-recovery-state", payload);
}

pub(crate) type RecoveryAnswer = watch::Receiver<Option<Result<(), String>>>;

#[derive(Clone, Hash, PartialEq, Eq)]
pub(crate) enum RecoveryScope {
    All,
    Gateway(String),
    ListenersOnly(String),
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
enum RecoveryCommandOutcome {
    Recovered,
    TooSoon,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub(crate) struct RecoveryCommandResult {
    outcome: RecoveryCommandOutcome,
}

impl RecoveryCommandResult {
    fn recovered() -> Self {
        Self {
            outcome: RecoveryCommandOutcome::Recovered,
        }
    }

    fn too_soon() -> Self {
        Self {
            outcome: RecoveryCommandOutcome::TooSoon,
        }
    }
}

type RecoveryCommandAnswer = watch::Receiver<Option<Result<RecoveryCommandResult, String>>>;

pub(crate) struct RecoveryInvocation {
    finished: Arc<OnceLock<std::time::Instant>>,
    answer: RecoveryCommandAnswer,
}

pub(crate) struct RecoveryJob {
    pub(crate) generation: u64,
    pub(crate) cancel: CancellationToken,
    first: RecoveryAnswer,
    finished: Arc<std::sync::atomic::AtomicBool>,
}

/// The OAuth callback the mobile leg sends to `/mobile/authorize` as
/// `redirect_uri` and the authentication session intercepts. Exact value,
/// allowlisted on the gateway's mobile authorize flow with `mobile.account`
/// scope, PKCE, and `/mobile/authorize/redeem`.
pub const MOBILE_REDIRECT_URI: &str = "chan://auth/callback";

/// The callback scheme the authentication session watches for.
pub const MOBILE_CALLBACK_SCHEME: &str = "chan";

/// The query of a captured mobile callback URL, after pinning the URL to the
/// exact callback shape. Parsed-part equality, the way the gateway pins the
/// loopback form: a username, a port, or another host or path is a different
/// URL, not this callback. The query itself is untrusted input for the slot
/// classify; a missing one classifies as a mismatch there, never here.
pub fn mobile_callback_query(callback_url: &str) -> Result<String, String> {
    let url = url::Url::parse(callback_url)
        .map_err(|_| "the sign-in answer was not a URL".to_string())?;
    if url.scheme() != "chan" {
        return Err("the sign-in answer names another scheme".to_string());
    }
    if url.host_str() != Some("auth") {
        return Err("the sign-in answer names another host".to_string());
    }
    if url.path() != "/callback" {
        return Err("the sign-in answer names another path".to_string());
    }
    if url.port().is_some() || !url.username().is_empty() || url.password().is_some() {
        return Err("the sign-in answer carries authority this callback never has".to_string());
    }
    Ok(url.query().unwrap_or_default().to_string())
}

/// What the authentication session answered with: exactly one arm fires
/// per presentation. Shared so host tests drive the mapping the forwarder
/// runs on device.
pub enum MobileAuthOutcome {
    CallbackUrl(String),
    Cancelled,
    Failed(String),
}

/// Where a captured callback URL settles: the validated query, or a fail
/// carrying the reason. A URL that is not the callback fails the live slot
/// loudly instead of ignoring it: the sheet just vanished, and silence
/// would strand the user on a Connecting row.
pub enum MobileCallbackAction {
    Settle(String),
    Fail(String),
}

pub fn mobile_callback_action(callback_url: &str) -> MobileCallbackAction {
    match mobile_callback_query(callback_url) {
        Ok(query) => MobileCallbackAction::Settle(query),
        Err(error) => MobileCallbackAction::Fail(format!("sign-in failed in the browser: {error}")),
    }
}

/// Settle a session outcome through the exact desktop paths: a captured
/// callback settles or fails by shape, a dismissal fails as a browser
/// cancel, and any other failure fails with the system's words.
pub fn settle_mobile_outcome<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    gateway_id: &str,
    attempt: &Arc<GatewayAttempt>,
    outcome: MobileAuthOutcome,
) {
    match outcome {
        MobileAuthOutcome::CallbackUrl(url) => match mobile_callback_action(&url) {
            MobileCallbackAction::Settle(query) => {
                crate::auth::settle_mobile_query(app, gateway_id, attempt, &query);
            }
            MobileCallbackAction::Fail(message) => {
                crate::auth::fail_mobile_signin(app, gateway_id, attempt, message);
            }
        },
        MobileAuthOutcome::Cancelled => crate::auth::fail_mobile_signin(
            app,
            gateway_id,
            attempt,
            "sign-in was cancelled in the browser".to_string(),
        ),
        MobileAuthOutcome::Failed(message) => {
            crate::auth::fail_mobile_signin(app, gateway_id, attempt, message);
        }
    }
}

/// The app handle mobile boot setup stashes for the bridge-open path,
/// which runs without one. Set once; an open before setup completes refuses
/// instead of navigating nowhere.
static MOBILE_APP: OnceLock<tauri::AppHandle> = OnceLock::new();

/// Stash the app handle bridge opens navigate through. Idempotent: app boot
/// setup sets it once and any repeat call carries the same handle.
pub(crate) fn stash_mobile_app_handle(app: &tauri::AppHandle) {
    let _ = MOBILE_APP.set(app.clone());
}

pub(crate) fn mobile_app_handle() -> Option<tauri::AppHandle> {
    MOBILE_APP.get().cloned()
}

/// The live connection `id` names, for a mobile open: a gateway-backed one
/// navigates through its entry session, a direct one to the tenant URL its
/// window record carries the token for.
pub(crate) fn mobile_devserver_conn(
    conns: &crate::devserver::DevserverConns,
    id: &str,
) -> Result<crate::devserver::DevserverConn, String> {
    conns
        .get(id)
        .ok_or_else(|| "devserver is not connected".to_string())
}

/// Build the navigation URL for a remote window on `"main"`, stamping the
/// boot query parameters (`w`, `h`, `client_name`, `kind`, `seed`, `start`,
/// `lib`, `pane`) expected by `workspace-app`.
pub(crate) fn mobile_window_target_url(
    state: &crate::AppState,
    base_url: &str,
    record: &chan_server::WindowRecord,
    holder: Option<&str>,
) -> Result<url::Url, String> {
    let mut parsed = url::Url::parse(base_url).map_err(|e| format!("devserver target URL: {e}"))?;
    if parsed.query_pairs().any(|(key, _)| key == "client_name") {
        let retained = parsed
            .query_pairs()
            .filter(|(key, _)| key != "client_name")
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect::<Vec<_>>();
        parsed.set_query(None);
        if !retained.is_empty() {
            parsed.query_pairs_mut().extend_pairs(retained);
        }
    }
    if holder.is_some() {
        let name = state
            .store
            .lock()
            .map_err(|e| e.to_string())?
            .get()
            .map_err(|e| e.to_string())?
            .client_session_name;
        if !name.is_empty() {
            parsed.query_pairs_mut().append_pair("client_name", &name);
        }
    }
    parsed.query_pairs_mut().append_pair("w", &record.window_id);
    if let Some(holder) = holder {
        parsed.query_pairs_mut().append_pair("h", holder);
    }
    match record.kind {
        chan_server::WindowKind::Terminal => {
            let kind = if record.control {
                "control"
            } else {
                "terminal"
            };
            parsed.query_pairs_mut().append_pair("kind", kind);
            if record.tmux.is_some() {
                parsed.query_pairs_mut().append_pair("seed", "0");
            }
        }
        chan_server::WindowKind::Workspace => {
            if record.start_terminal {
                parsed.query_pairs_mut().append_pair("start", "terminal");
            }
        }
    }
    if !record.library_id.is_empty() {
        parsed
            .query_pairs_mut()
            .append_pair("lib", &record.library_id);
        let pane = state
            .embedded()
            .and_then(|embedded| embedded.pane_color(&record.library_id))
            .or_else(|| {
                chan_server::DevserverFeedSource::pane_color(
                    &*state.devserver_feed,
                    &record.library_id,
                )
            });
        if let Some(color) = pane {
            parsed.query_pairs_mut().append_pair("pane", &color);
        }
    }
    Ok(parsed)
}

pub(crate) fn record_last_remote_origin(state: &crate::AppState, origin: &str, id: &str) {
    *state.last_remote_origin.lock().unwrap() = Some((origin.to_string(), id.to_string()));
}

/// Open a connected devserver in the single webview: mint the window record,
/// refresh the feed, resolve the tenant URL (a gateway devserver's through a
/// validated entry exchange, a direct one's from the record's token), reinstall
/// a gateway's session cookies (the install returns only after the cookie store
/// confirms both), stamp the boot query parameters, and navigate.
pub(crate) async fn mobile_open_devserver(
    state: &Arc<crate::AppState>,
    id: &str,
    kind: chan_server::WindowKind,
    path: Option<String>,
    start_terminal: bool,
) -> Result<(), String> {
    let app = mobile_app_handle()
        .ok_or_else(|| "the mobile app handle is not ready; connect again".to_string())?;
    mobile_open_devserver_with_app(&app, state, id, kind, path, start_terminal).await
}

pub(crate) async fn mobile_open_devserver_with_app<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<crate::AppState>,
    id: &str,
    kind: chan_server::WindowKind,
    path: Option<String>,
    start_terminal: bool,
) -> Result<(), String> {
    let conn = mobile_devserver_conn(&state.devservers, id)?;
    let epoch = conn
        .gateway
        .as_ref()
        .map(|gateway| gateway.begin_operation())
        .transpose()?
        .flatten();
    let record =
        crate::devserver::mint_library_window_with_start(&conn, kind, path, start_terminal).await?;
    if let Err(error) = crate::refresh_devserver_windows(state, id, &conn).await {
        tracing::warn!(devserver = %id, %error, "refreshing devserver windows after mint failed");
    }
    let target = crate::devserver::window_navigation_url(&conn, &record).await?;
    if let Some(gateway) = &conn.gateway {
        gateway.require_operation(epoch)?;
    }
    crate::devserver::install_gateway_webview_session(app, &conn, None)?;
    let url =
        mobile_window_target_url(state, &target, &record, crate::serve::desktop_holder_tag())?;
    let webview = app
        .get_webview_window("main")
        .or_else(|| app.webview_windows().into_values().next())
        .ok_or_else(|| "no webview to open the devserver in".to_string())?;
    crate::wireguard::navigate(app, state, id, &conn, webview, url, epoch).await
}

/// Navigate `"main"` to an already-existing remote window record on a connected
/// devserver, unhiding it if hidden and, for a gateway devserver, reinstalling
/// the WebView session cookies first.
pub(crate) async fn mobile_open_existing_window(
    state: &Arc<crate::AppState>,
    id: &str,
    record: &chan_server::WindowRecord,
) -> Result<(), String> {
    let app = mobile_app_handle()
        .ok_or_else(|| "the mobile app handle is not ready; connect again".to_string())?;
    mobile_open_existing_window_with_app(&app, state, id, record).await
}

pub(crate) async fn mobile_open_existing_window_with_app<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<crate::AppState>,
    id: &str,
    record: &chan_server::WindowRecord,
) -> Result<(), String> {
    mobile_open_existing_window_with_app_inner(app, state, id, record, None).await
}

pub(crate) async fn mobile_open_existing_window_with_app_guarded<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<crate::AppState>,
    id: &str,
    record: &chan_server::WindowRecord,
    generation: u64,
    navigation_epoch: u64,
) -> Result<(), String> {
    mobile_open_existing_window_with_app_inner(
        app,
        state,
        id,
        record,
        Some((generation, navigation_epoch)),
    )
    .await
}

async fn mobile_open_existing_window_with_app_inner<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<crate::AppState>,
    id: &str,
    record: &chan_server::WindowRecord,
    guard: Option<(u64, u64)>,
) -> Result<(), String> {
    let recheck = || -> Result<(), String> {
        if let Some((generation, navigation_epoch)) = guard {
            crate::require_connect_generation(state, id, generation)?;
            if state
                .navigation_epoch
                .load(std::sync::atomic::Ordering::Acquire)
                != navigation_epoch
            {
                return Err("a newer navigation superseded the reconnect".into());
            }
        }
        Ok(())
    };
    recheck()?;
    let conn = mobile_devserver_conn(&state.devservers, id)?;
    let epoch = conn
        .gateway
        .as_ref()
        .map(|gateway| gateway.begin_operation())
        .transpose()?
        .flatten();
    if record.hidden {
        crate::devserver::set_window_visibility(&conn, &record.window_id, false).await?;
        recheck()?;
        if let Some(gateway) = &conn.gateway {
            gateway.require_operation(epoch)?;
        }
        if let Err(error) = crate::refresh_devserver_windows(state, id, &conn).await {
            tracing::warn!(devserver = %id, %error, "refreshing devserver windows after unhide failed");
        }
        recheck()?;
    }
    let target = crate::devserver::window_navigation_url(&conn, record).await?;
    recheck()?;
    if let Some(gateway) = &conn.gateway {
        gateway.require_operation(epoch)?;
    }
    crate::devserver::install_gateway_webview_session(app, &conn, None)?;
    recheck()?;
    let url = mobile_window_target_url(state, &target, record, crate::serve::desktop_holder_tag())?;
    let webview = app
        .get_webview_window("main")
        .ok_or_else(|| "no main webview to open the devserver in".to_string())?;
    crate::wireguard::navigate_guarded(
        app,
        state,
        id,
        &conn,
        webview,
        url,
        crate::wireguard::NavigationFence {
            operation_epoch: epoch,
            reconnect: guard,
        },
    )
    .await
}

/// The loopback launcher URL back-to-Computers navigates home to: the
/// embedded library's root carrying its per-launch bearer token, the same URL
/// the single webview boots on.
pub(crate) fn mobile_launcher_url(state: &crate::AppState) -> Result<url::Url, String> {
    let embedded = state
        .embedded()
        .ok_or_else(|| "the local library is not running".to_string())?;
    launcher_url_for_addr(embedded.addr(), &embedded.launcher_token())
}

/// The launcher root URL for an embedded loopback address and bearer token.
pub(crate) fn launcher_url_for_addr(
    addr: std::net::SocketAddr,
    token: &str,
) -> Result<url::Url, String> {
    url::Url::parse_with_params(&format!("http://{addr}/"), &[("t", token)])
        .map_err(|e| format!("launcher URL: {e}"))
}

/// Navigate `window` back to the loopback launcher URL, clearing active
/// WireGuard selection and remote-origin tracking.
pub(crate) fn navigate_main_to_launcher<R: tauri::Runtime>(
    window: &tauri::WebviewWindow<R>,
    state: &crate::AppState,
) -> Result<(), String> {
    #[cfg(feature = "diagnostic-log")]
    let _timing = crate::timing::Span::new("launcher.navigate");
    if !state
        .listeners_proved
        .load(std::sync::atomic::Ordering::Acquire)
    {
        crate::show_computers_unavailable(window, state);
        schedule_listener_recovery(window.app_handle());
        return Err("the local launcher listener is not proved".into());
    }
    let url = mobile_launcher_url(state)?;
    #[cfg(feature = "diagnostic-log")]
    crate::timing::mark("launcher.dispatch.before");
    // Claim this navigation before dispatch so an older queued reconnect
    // cannot reopen a remote page after the person chose Computers.
    state
        .navigation_epoch
        .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    crate::navigate_main(window, state, url.clone())
        .map_err(|e| format!("returning to Computers: {e}"))?;
    #[cfg(feature = "diagnostic-log")]
    crate::timing::mark("launcher.dispatch.sent");
    state.selected_wireguard.lock().unwrap().take();
    state.last_remote_origin.lock().unwrap().take();
    state
        .computers_error_page
        .store(false, std::sync::atomic::Ordering::Release);
    state.devserver_feed.ping_now();
    *state.main_url.lock().unwrap() = Some(url);
    Ok(())
}

/// Back to Computers: re-navigate the invoking webview to the loopback
/// launcher URL. Registered on the mobile build only; the native affordance
/// that invokes it lives in the app scaffold.
#[tauri::command]
pub(crate) async fn mobile_back_to_computers<R: tauri::Runtime>(
    window: tauri::WebviewWindow<R>,
    state: tauri::State<'_, Arc<crate::AppState>>,
) -> Result<(), String> {
    state
        .navigation_epoch
        .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    if let Err(error) = restart_listeners(window.app_handle(), state.inner()).await {
        crate::show_computers_unavailable(&window, state.inner());
        schedule_listener_recovery(window.app_handle());
        return Err(error);
    }
    navigate_main_to_launcher(&window, state.inner())
}

#[cfg(test)]
pub(crate) fn start_wireguard_recovery<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<crate::AppState>,
    ticket: Option<u64>,
) -> Result<Vec<RecoveryAnswer>, String> {
    start_wireguard_recovery_scoped(app, state, ticket, &RecoveryScope::All)
}

/// Start one retry worker per selected saved gateway. A later suspend
/// supersedes the ticket; a failed refresh keeps retrying without dropping
/// protected traffic outside the tunnel.
fn start_wireguard_recovery_scoped<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<crate::AppState>,
    ticket: Option<u64>,
    scope: &RecoveryScope,
) -> Result<Vec<RecoveryAnswer>, String> {
    #[cfg(test)]
    if let Some(error) = state.resume_error.lock().unwrap().clone() {
        return Err(error);
    }
    let (Some(fabric), Some(ticket)) = (state.gateway_manager.fabric.get(), ticket) else {
        return Ok(Vec::new());
    };
    if fabric.resume_ticket() & !1 != ticket & !1 {
        return Err("WireGuard: foreground attempt superseded".into());
    }
    let ids = state
        .store
        .lock()
        .unwrap()
        .get()
        .map_err(|error| error.to_string())?
        .gateways
        .into_iter()
        .filter(|gateway| {
            gateway.enabled
                && match scope {
                    RecoveryScope::All => true,
                    RecoveryScope::Gateway(id) => gateway.id == *id,
                    RecoveryScope::ListenersOnly(_) => false,
                }
        })
        .map(|gateway| gateway.id)
        .collect::<Vec<_>>();
    let mut first_attempts = Vec::with_capacity(ids.len());
    for id in ids {
        let existing = {
            let mut jobs = state.recovery_jobs.lock().unwrap();
            if let Some(job) = jobs.get(&id).filter(|job| {
                job.generation == ticket && !job.finished.load(std::sync::atomic::Ordering::Acquire)
            }) {
                Some(job.first.clone())
            } else {
                if let Some(old) = jobs.remove(&id) {
                    old.cancel.cancel();
                }
                let cancel = CancellationToken::new();
                let (first_tx, first_rx) = watch::channel(None);
                let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
                jobs.insert(
                    id.clone(),
                    RecoveryJob {
                        generation: ticket,
                        cancel: cancel.clone(),
                        first: first_rx.clone(),
                        finished: Arc::clone(&finished),
                    },
                );
                let app = app.clone();
                let state = Arc::clone(state);
                tauri::async_runtime::spawn(async move {
                    recover_gateway(app, state, id, ticket, cancel, first_tx).await;
                    finished.store(true, std::sync::atomic::Ordering::Release);
                });
                Some(first_rx)
            }
        };
        if let Some(first) = existing {
            first_attempts.push(first);
        }
    }
    Ok(first_attempts)
}

async fn recover_gateway<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: Arc<crate::AppState>,
    id: String,
    ticket: u64,
    cancel: CancellationToken,
    first: watch::Sender<Option<Result<(), String>>>,
) {
    let fabric = state
        .gateway_manager
        .fabric
        .get()
        .expect("recovery fabric exists");
    let mut delay = RECOVERY_INITIAL_BACKOFF;
    #[cfg(test)]
    if let Some(first) = *fabric.first_recovery_backoff.lock().unwrap() {
        delay = first;
    }
    let mut first_pending = true;
    loop {
        if cancel.is_cancelled() || fabric.resume_ticket() & !1 != ticket & !1 {
            break;
        }
        let mut refresh_timed_out = false;
        let enabled = state.store.lock().unwrap().get().is_ok_and(|cfg| {
            cfg.gateways
                .iter()
                .any(|gateway| gateway.id == id && gateway.enabled)
        });
        if !enabled {
            break;
        }
        let result = async {
            tokio::select! {
                _ = cancel.cancelled() => return Err("WireGuard: foreground attempt superseded".into()),
                settled = fabric.settled_gateway(&id) => settled?,
            }
            if cancel.is_cancelled() || fabric.resume_ticket() & !1 != ticket & !1 {
                return Err("WireGuard: foreground attempt superseded".into());
            }
            crate::wireguard::reconcile_saved(&state, &id)?;
            tokio::select! {
                _ = cancel.cancelled() => return Err("WireGuard: foreground attempt superseded".into()),
                settled = fabric.settled_gateway(&id) => settled?,
            }
            let (_, _, refusal) = fabric.view(&id);
            if let Some(refusal) = refusal {
                return Err(refusal);
            }
            // The refresh's Ok is an authenticated answer through the
            // tunnels' new sockets, so no status read follows it. A wait that
            // times out or is cancelled leaves the refresh running for the
            // next attempt to join. A cancel wins over an answer in the same
            // poll, so a replaced job leaves the answer to its successor.
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err("WireGuard: foreground attempt superseded".into()),
                result = fabric.refresh_gateway(&id, REFRESH_WAIT) => {
                    refresh_timed_out = result == Err(crate::wireguard::RefreshError::TimedOut);
                    result?
                }
            }
            let current = fabric.resume_ticket();
            if current & !1 != ticket & !1 {
                return Err("WireGuard: foreground attempt superseded".into());
            }
            Ok(())
        }
        .await;
        if cancel.is_cancelled() || fabric.resume_ticket() & !1 != ticket & !1 {
            break;
        }
        if first_pending {
            let _ = first.send(Some(result.clone()));
            first_pending = false;
        }
        match result {
            Ok(()) => {
                let (status, _, _) = fabric.view(&id);
                tracing::info!(gateway = %id, status = status.as_deref().unwrap_or("unconfigured"), "gateway transport after foreground attempt");
                crate::gateway::resync_roster_polls(&app, &state);
                crate::resync_rostered_devserver_polls(&state);
                state.devserver_feed.ping_now();
                if !cancel.is_cancelled() && fabric.resume_ticket() & 1 == 0 {
                    crate::refresh_launcher(&app, &state);
                    emit_recovery_state(
                        &app,
                        &state,
                        RecoveryPhase::Ready,
                        RecoveryImpact::Gateway(&id),
                        None,
                        false,
                    );
                }
                tracing::info!(gateway = %id, "gateway foreground recovery ready");
                break;
            }
            Err(error) => {
                tracing::warn!(gateway = %id, %error, "gateway foreground recovery retry scheduled");
                if !cancel.is_cancelled() && fabric.resume_ticket() & 1 == 0 {
                    emit_recovery_state(
                        &app,
                        &state,
                        RecoveryPhase::Retrying,
                        RecoveryImpact::Gateway(&id),
                        Some(&error),
                        false,
                    );
                }
            }
        }
        // After a wait that timed out, a refresh that answers before or
        // during the backoff ends it: the next attempt joins the answer
        // instead of waiting out the delay. Any other failure keeps the
        // whole backoff.
        let answered = async {
            if refresh_timed_out {
                fabric.refresh_answered(&id).await;
            } else {
                futures::future::pending::<()>().await;
            }
        };
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = tokio::time::sleep(delay) => {}
            () = answered => {}
        }
        delay = (delay * 2).min(RECOVERY_MAX_BACKOFF);
    }
    if first_pending {
        let _ = first.send(Some(Err("WireGuard: foreground attempt superseded".into())));
    }
}

/// The foreground generation captured after a platform start notification.
#[derive(Clone, Copy, Debug)]
pub struct ResumeTicket(Option<u64>);

/// Whether the current foreground recovery barrier completed. Gateway
/// attempts continue independently after the listeners and global resume.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResumeOutcome {
    Complete,
    Superseded,
    RecoveryFailed(String),
}

/// Pause protected transport and polls when the platform backgrounds the app.
pub fn suspend_mobile<R: tauri::Runtime>(app: &tauri::AppHandle<R>) -> Result<(), String> {
    let state = app
        .try_state::<Arc<crate::AppState>>()
        .ok_or("mobile state is unavailable")?;
    {
        let mut epoch = state.listener_proof_epoch.lock().unwrap();
        *epoch = epoch.wrapping_add(1);
        state
            .mobile_suspended
            .store(true, std::sync::atomic::Ordering::Release);
        state
            .listeners_proved
            .store(false, std::sync::atomic::Ordering::Release);
        if let Some(fabric) = state.gateway_manager.fabric.get() {
            fabric.set_proxy_loopback_allowed(false);
        }
    }
    state.recovery_now.lock().unwrap().clear();
    state.cancel_recovery_jobs();
    // Tunnels live in the foreground only; `mobile_suspended` is already set,
    // so a tunnel still opening is refused rather than kept.
    state.tunnels.close_all();
    if let Some(fabric) = state.gateway_manager.fabric.get() {
        fabric.suspend();
    }
    state.devserver_feed.set_focused(false);
    crate::gateway::set_roster_poll_suspended(&state, true);
    Ok(())
}

/// Capture the current foreground generation for an ordered resume barrier.
pub fn foreground_resume_ticket<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> Result<ResumeTicket, String> {
    let state = app
        .try_state::<Arc<crate::AppState>>()
        .ok_or("mobile state is unavailable")?;
    Ok(ResumeTicket(
        state
            .gateway_manager
            .fabric
            .get()
            .map(|fabric| fabric.resume_ticket()),
    ))
}

/// Release the global suspension and foreground polls after listener proof.
/// Gateway workers continue independently and report their own events.
pub async fn complete_mobile_foreground_resume<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    ticket: ResumeTicket,
) -> Result<ResumeOutcome, String> {
    let state = app
        .try_state::<Arc<crate::AppState>>()
        .ok_or("mobile state is unavailable")?;
    Ok(complete_foreground_resume(app, &state, ticket.0).await)
}

/// Retry the current page's listener and gateway path. Calls for the same
/// page scope join one run; other scopes proceed after listener proof.
#[tauri::command]
pub(crate) async fn mobile_recover_connection<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    window: tauri::WebviewWindow<R>,
    state: tauri::State<'_, Arc<crate::AppState>>,
) -> Result<RecoveryCommandResult, String> {
    let state = Arc::clone(state.inner());
    let scope = recovery_scope_for_window(&window, &state)?;
    if state
        .mobile_suspended
        .load(std::sync::atomic::Ordering::Acquire)
        || state
            .gateway_manager
            .fabric
            .get()
            .is_some_and(|fabric| fabric.resume_ticket() & 1 != 0)
    {
        return Err("mobile recovery is unavailable while the app is suspended".into());
    }
    let mut answer = {
        let mut slots = state.recovery_now.lock().unwrap();
        slots.retain(|_, active| {
            (active.answer.borrow().is_none() && active.answer.has_changed().is_ok())
                || active
                    .finished
                    .get()
                    .is_some_and(|at| at.elapsed() < RECOVERY_COMMAND_COOLDOWN)
        });
        if let Some(active) = slots.get(&scope) {
            if let Some(result) = active.answer.borrow().as_ref() {
                return match result {
                    Ok(_) => Ok(RecoveryCommandResult::too_soon()),
                    Err(error) => Err(error.clone()),
                };
            }
            active.answer.clone()
        } else {
            let (send, receive) = watch::channel(None);
            let finished = Arc::new(OnceLock::new());
            slots.insert(
                scope.clone(),
                RecoveryInvocation {
                    finished: Arc::clone(&finished),
                    answer: receive.clone(),
                },
            );
            let app = app.clone();
            let state = Arc::clone(&state);
            tauri::async_runtime::spawn(async move {
                #[cfg(test)]
                {
                    state
                        .recovery_runs
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let gate = state.recovery_gate.lock().unwrap().clone();
                    if let Some(gate) = gate {
                        gate.notified().await;
                    }
                }
                let ticket = state
                    .gateway_manager
                    .fabric
                    .get()
                    .map(|fabric| fabric.resume_ticket());
                if state
                    .mobile_suspended
                    .load(std::sync::atomic::Ordering::Acquire)
                    || ticket.is_some_and(|ticket| ticket & 1 != 0)
                {
                    let _ = finished.set(std::time::Instant::now());
                    let _ = send.send(Some(Err(
                        "mobile recovery is unavailable while the app is suspended".into(),
                    )));
                    return;
                }
                match &scope {
                    RecoveryScope::All => {}
                    RecoveryScope::Gateway(id) => state.cancel_recovery_gateway(id),
                    RecoveryScope::ListenersOnly(_) => {}
                }
                let result = tokio::time::timeout(Duration::from_secs(30), async {
                    match complete_foreground_resume_scoped(&app, &state, ticket, &scope).await {
                        ResumeOutcome::Complete => {}
                        ResumeOutcome::Superseded => {
                            return Err(
                                "mobile recovery was superseded by another background transition"
                                    .into(),
                            );
                        }
                        ResumeOutcome::RecoveryFailed(error) => return Err(error),
                    }
                    if let RecoveryScope::Gateway(id) = &scope {
                        wait_gateway_first_attempt(&state, id, ticket).await?;
                    }
                    Ok(RecoveryCommandResult::recovered())
                })
                .await
                .unwrap_or_else(|_| Err("mobile recovery timed out after 30 seconds".into()));
                if result.is_err()
                    && !state
                        .listeners_proved
                        .load(std::sync::atomic::Ordering::Acquire)
                {
                    retry_listeners(&app, &state, ticket);
                }
                let _ = finished.set(std::time::Instant::now());
                let _ = send.send(Some(result));
            });
            receive
        }
    };
    while answer.borrow().is_none() {
        answer
            .changed()
            .await
            .map_err(|_| "mobile recovery stopped without an answer".to_string())?;
    }
    let result = answer.borrow().clone().expect("recovery answer is set");
    result
}

async fn wait_gateway_first_attempt(
    state: &crate::AppState,
    id: &str,
    ticket: Option<u64>,
) -> Result<(), String> {
    let Some(fabric) = state.gateway_manager.fabric.get() else {
        return Ok(());
    };
    let mut first = {
        let jobs = state.recovery_jobs.lock().unwrap();
        let job = jobs
            .get(id)
            .filter(|job| Some(job.generation) == ticket)
            .ok_or("this gateway has no foreground recovery attempt")?;
        job.first.clone()
    };
    loop {
        if let Some(answer) = first.borrow().clone() {
            if fabric.resume_ticket() != ticket.unwrap_or_default() {
                return Err(
                    "mobile recovery was superseded by another background transition".into(),
                );
            }
            return answer;
        }
        first
            .changed()
            .await
            .map_err(|_| "gateway recovery stopped without an answer".to_string())?;
    }
}

fn recovery_scope_for_window<R: tauri::Runtime>(
    window: &tauri::WebviewWindow<R>,
    state: &crate::AppState,
) -> Result<RecoveryScope, String> {
    if window.label() != "main" {
        return Err("mobile recovery requires the main window".into());
    }
    // Tauri grants the invoking frame's origin, but exposes the current
    // WebView URL here; a queued old-frame call can only affect the page now
    // selected in this single WebView.
    let current = window
        .url()
        .map_err(|error| format!("reading window URL: {error}"))?;
    if crate::is_loopback_launcher_page(state, &current) {
        return Ok(RecoveryScope::All);
    }
    let origin = current.origin().ascii_serialization();
    let id = state
        .last_remote_origin
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|(known, id)| (known == &origin).then(|| id.clone()))
        .ok_or("mobile recovery requires the currently selected remote origin")?;
    Ok(crate::gateway::parse_synthesized_id(&id)
        .map(|(gateway, _, _)| RecoveryScope::Gateway(gateway))
        .unwrap_or(RecoveryScope::ListenersOnly(origin)))
}

fn embedded_probe_failed(proof: &std::io::Result<bool>) -> bool {
    matches!(proof, Ok(false))
        || matches!(proof, Err(error) if error.kind() != std::io::ErrorKind::WouldBlock)
}

pub(crate) async fn restart_listeners<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &crate::AppState,
) -> Result<(), String> {
    #[cfg(feature = "diagnostic-log")]
    let _timing = crate::timing::Span::new("listeners.proof");
    let proof_epoch = *state.listener_proof_epoch.lock().unwrap();
    #[cfg(test)]
    state.listener_probe_started.notify_one();
    let _owner = {
        #[cfg(feature = "diagnostic-log")]
        let _timing = crate::timing::Span::new("listeners.lock_wait");
        state.listener_recovery_lock.lock().await
    };
    let proxy = state.gateway_manager.fabric.get();
    let embedded = state.embedded().filter(|server| server.listener_started());
    let proxy_proof = match proxy {
        Some(fabric) if fabric.can_probe_proxy_listener() => {
            #[cfg(feature = "diagnostic-log")]
            let _timing = crate::timing::Span::new("listeners.proxy_probe");
            fabric.probe_proxy_listener().await
        }
        None => Ok(true),
        Some(_) => Ok(true),
    };
    let embedded_proof = match embedded {
        Some(server) => {
            #[cfg(feature = "diagnostic-log")]
            let _timing = crate::timing::Span::new("listeners.embedded_probe");
            server.probe_listener().await
        }
        None => Ok(true),
    };
    let proxy_restart_for_timeouts = state
        .proxy_timeouts
        .lock()
        .unwrap()
        .observe(&proxy_proof, std::time::Instant::now());
    let proxy_failed =
        classify_proxy_probe(&proxy_proof) == ProxyProof::Restart || proxy_restart_for_timeouts;
    let embedded_failed = embedded.is_some_and(|server| server.origin_unproved())
        || embedded_probe_failed(&embedded_proof);
    let proxy_unsafe = !matches!(&proxy_proof, Ok(true));
    let embedded_unsafe = embedded_failed || !matches!(&embedded_proof, Ok(true));
    if proxy_unsafe || embedded_unsafe {
        if let Some(fabric) = proxy {
            fabric.set_proxy_loopback_allowed(false);
        }
        state
            .listeners_proved
            .store(false, std::sync::atomic::Ordering::Release);
    }
    if proxy_unsafe || embedded_unsafe {
        park_for_listener_failure(app, state, proxy_unsafe);
    }
    if embedded_failed {
        if let Some(server) = embedded {
            server.retire_unproved_origin()?;
        }
    }
    let (proxy_throttled, embedded_throttled) = {
        let mut last = state.last_listener_restart.lock().unwrap();
        let proxy_throttled = proxy_failed
            && last
                .0
                .is_some_and(|at| at.elapsed() < LISTENER_RESTART_COOLDOWN);
        let embedded_throttled = embedded_failed
            && last
                .1
                .is_some_and(|at| at.elapsed() < LISTENER_RESTART_COOLDOWN);
        let now = std::time::Instant::now();
        if proxy_failed && !proxy_throttled {
            last.0 = Some(now);
        }
        if embedded_failed && !embedded_throttled {
            last.1 = Some(now);
        }
        (proxy_throttled, embedded_throttled)
    };
    let proxy_result = match (proxy, proxy_proof) {
        (Some(_), Ok(true)) => Ok(()),
        (Some(_), _) if proxy_throttled => {
            Err("WireGuard: proxy listener recovery is already retrying".into())
        }
        (Some(fabric), _) if proxy_failed => {
            let restart = {
                #[cfg(feature = "diagnostic-log")]
                let _timing = crate::timing::Span::new("listeners.proxy_restart");
                fabric.restart_proxy_listener().await
            };
            match restart {
                Ok(()) => {
                    let reprobe = {
                        #[cfg(feature = "diagnostic-log")]
                        let _timing = crate::timing::Span::new("listeners.proxy_reprobe");
                        fabric.probe_proxy_listener().await
                    };
                    match reprobe {
                        Ok(true) => Ok(()),
                        Ok(false) => {
                            Err("WireGuard: proxy listener identity is still unproven".into())
                        }
                        Err(error) => Err(error.to_string()),
                    }
                }
                Err(error) => Err(error),
            }
        }
        (Some(_), Err(error)) => Err(format!(
            "WireGuard: proxy listener identity is unknown: {error}"
        )),
        (Some(_), Ok(false)) => unreachable!("failed proof restarts"),
        (None, _) => Ok(()),
    };
    let embedded_result = match (embedded, embedded_proof) {
        (Some(server), Ok(true)) if !embedded_failed => {
            #[cfg(feature = "diagnostic-log")]
            let _timing = crate::timing::Span::new("listeners.save_port");
            server.save_proved_port();
            Ok(())
        }
        (Some(_), _) if embedded_throttled => {
            Err("embedded listener recovery is already retrying".into())
        }
        (Some(server), _) if embedded_failed => {
            let restart = {
                #[cfg(feature = "diagnostic-log")]
                let _timing = crate::timing::Span::new("listeners.embedded_restart");
                server.restart_listener_on_fresh_port().await
            }
            // The launcher's grant follows it to the new origin.
            .and_then(|()| {
                crate::runtime_capability::mint_launcher_origin_grant(app, server.addr())
                    .map(|_| ())
            });
            match restart {
                Ok(()) => {
                    let reprobe = {
                        #[cfg(feature = "diagnostic-log")]
                        let _timing = crate::timing::Span::new("listeners.embedded_reprobe");
                        server.probe_listener().await
                    };
                    match reprobe {
                        Ok(true) => {
                            server.mark_origin_proved();
                            #[cfg(feature = "diagnostic-log")]
                            let _timing = crate::timing::Span::new("listeners.save_port");
                            server.save_proved_port();
                            Ok(())
                        }
                        Ok(false) => Err("embedded listener identity is still unproven".into()),
                        Err(error) => Err(error.to_string()),
                    }
                }
                Err(error) => Err(error),
            }
        }
        (Some(_), Err(error)) => Err(format!("embedded listener identity is unknown: {error}")),
        (Some(_), Ok(false)) => unreachable!("failed proof restarts"),
        (Some(_), Ok(true)) => Err("embedded listener origin remains unproved".into()),
        (None, _) => Ok(()),
    };
    match (proxy_result, embedded_result) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(proxy), Ok(())) => Err(proxy),
        (Ok(()), Err(embedded)) => Err(embedded),
        (Err(proxy), Err(embedded)) => Err(format!("{proxy}; {embedded}")),
    }?;
    {
        let epoch = state.listener_proof_epoch.lock().unwrap();
        if *epoch != proof_epoch {
            return Err("mobile listener proof was superseded by a background transition".into());
        }
        state
            .listeners_proved
            .store(true, std::sync::atomic::Ordering::Release);
        if let Some(fabric) = proxy {
            fabric.set_proxy_loopback_allowed(true);
        }
    }
    if state
        .computers_error_page
        .load(std::sync::atomic::Ordering::Acquire)
    {
        if let Some(window) = app.get_webview_window("main") {
            navigate_main_to_launcher(&window, state)?;
        }
    }
    let replaced = proxy_failed || embedded_failed;
    emit_recovery_state(
        app,
        state,
        RecoveryPhase::ListenersReady,
        RecoveryImpact::Listeners {
            proxy: proxy_failed,
            embedded: embedded_failed,
        },
        None,
        replaced,
    );
    Ok(())
}

fn park_for_listener_failure<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &crate::AppState,
    proxy_unsafe: bool,
) {
    if let Some(server) = state.embedded() {
        server.rotate_launcher_bearer();
    }
    if let Some(window) = app.get_webview_window("main") {
        let remote_page = window
            .url()
            .is_ok_and(|url| crate::is_remote_devserver_page(state, &url));
        if proxy_unsafe || !remote_page {
            crate::show_computers_unavailable(&window, state);
        }
    }
}

fn retry_listeners<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<crate::AppState>,
    ticket: Option<u64>,
) {
    let generation = ticket.unwrap_or(0);
    let cancel = {
        let mut slot = state.listener_recovery.lock().unwrap();
        if slot
            .as_ref()
            .is_some_and(|(old, cancel)| *old == generation && !cancel.is_cancelled())
        {
            return;
        }
        if let Some((_, old)) = slot.take() {
            old.cancel();
        }
        let cancel = CancellationToken::new();
        *slot = Some((generation, cancel.clone()));
        cancel
    };
    let app = app.clone();
    let state = Arc::clone(state);
    tauri::async_runtime::spawn(async move {
        let mut delay = RECOVERY_INITIAL_BACKOFF;
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(delay) => {}
            }
            if cancel.is_cancelled()
                || state
                    .gateway_manager
                    .fabric
                    .get()
                    .is_some_and(|fabric| fabric.resume_ticket() & !1 != generation & !1)
            {
                break;
            }
            match restart_listeners(&app, &state).await {
                Ok(()) if !cancel.is_cancelled() => {
                    let outcome = complete_foreground_resume(&app, &state, ticket).await;
                    if matches!(outcome, ResumeOutcome::Superseded)
                        || !state
                            .computers_error_page
                            .load(std::sync::atomic::Ordering::Acquire)
                    {
                        break;
                    }
                    delay = (delay * 2).min(RECOVERY_MAX_BACKOFF);
                }
                Ok(()) => break,
                Err(error) => {
                    tracing::warn!(%error, "mobile loopback listeners still unavailable");
                    if !cancel.is_cancelled() {
                        emit_recovery_state(
                            &app,
                            &state,
                            RecoveryPhase::Retrying,
                            RecoveryImpact::CurrentPage,
                            Some(&error),
                            false,
                        );
                    }
                    delay = (delay * 2).min(RECOVERY_MAX_BACKOFF);
                }
            }
        }
    });
}

pub(crate) fn schedule_listener_recovery<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    let Some(state) = app.try_state::<Arc<crate::AppState>>() else {
        return;
    };
    let ticket = state
        .gateway_manager
        .fabric
        .get()
        .map(|fabric| fabric.resume_ticket());
    retry_listeners(app, state.inner(), ticket);
}

/// Complete the foreground lifecycle transition: reconcile WireGuard gateways,
/// release the global suspend epoch if still current, and immediately resync
/// gateway roster and connected-devserver polls.
pub(crate) async fn complete_foreground_resume<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<crate::AppState>,
    ticket: Option<u64>,
) -> ResumeOutcome {
    complete_foreground_resume_scoped(app, state, ticket, &RecoveryScope::All).await
}

async fn complete_foreground_resume_scoped<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<crate::AppState>,
    ticket: Option<u64>,
    scope: &RecoveryScope,
) -> ResumeOutcome {
    if let Err(error) = restart_listeners(app, state).await {
        crate::gateway::set_roster_poll_suspended(state, true);
        state.devserver_feed.set_focused(false);
        retry_listeners(app, state, ticket);
        emit_recovery_state(
            app,
            state,
            RecoveryPhase::Retrying,
            RecoveryImpact::CurrentPage,
            Some(&error),
            false,
        );
        return ResumeOutcome::RecoveryFailed(error);
    }
    state.cancel_listener_recovery();
    if let (Some(fabric), Some(ticket)) = (state.gateway_manager.fabric.get(), ticket) {
        if fabric.resume_ticket() != ticket {
            return ResumeOutcome::Superseded;
        }
        if !fabric.resume(ticket) {
            return ResumeOutcome::Superseded;
        }
    }
    state
        .mobile_suspended
        .store(false, std::sync::atomic::Ordering::Release);
    let recovery = start_wireguard_recovery_scoped(app, state, ticket, scope);
    // Public identity polling also serves gateways without WireGuard.
    crate::gateway::set_roster_poll_suspended(state, false);
    state.devserver_feed.set_focused(true);
    crate::gateway::resync_roster_polls(app, state);
    crate::resync_rostered_devserver_polls(state);
    emit_recovery_state(
        app,
        state,
        RecoveryPhase::Connecting,
        RecoveryImpact::CurrentPage,
        None,
        false,
    );
    let ready = recovery.map(|_| ());
    if let (Some(fabric), Some(ticket)) = (state.gateway_manager.fabric.get(), ticket) {
        if fabric.resume_ticket() & !1 != ticket & !1 {
            return ResumeOutcome::Superseded;
        }
    }
    if let Err(error) = &ready {
        tracing::warn!(%error, "foreground WireGuard recovery could not start");
    }
    if let Err(error) = &ready {
        emit_recovery_state(
            app,
            state,
            RecoveryPhase::Retrying,
            RecoveryImpact::CurrentPage,
            Some(error),
            false,
        );
    }
    match ready {
        Ok(()) => ResumeOutcome::Complete,
        Err(error) => ResumeOutcome::RecoveryFailed(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_probe_result_classification_covers_owner_contract() {
        use std::io::ErrorKind;

        assert_eq!(classify_proxy_probe(&Ok(true)), ProxyProof::Proved);
        assert_eq!(classify_proxy_probe(&Ok(false)), ProxyProof::Restart);
        for kind in [ErrorKind::WouldBlock, ErrorKind::TimedOut, ErrorKind::Other] {
            assert_eq!(
                classify_proxy_probe(&Err(std::io::Error::from(kind))),
                ProxyProof::Unknown,
                "{kind:?}"
            );
        }
        for kind in [
            ErrorKind::UnexpectedEof,
            ErrorKind::ConnectionAborted,
            ErrorKind::ConnectionRefused,
            ErrorKind::ConnectionReset,
        ] {
            assert_eq!(
                classify_proxy_probe(&Err(std::io::Error::from(kind))),
                ProxyProof::Restart,
                "{kind:?}"
            );
        }
    }

    #[test]
    fn three_spaced_proxy_timeouts_trigger_rebind_and_other_answers_reset_count() {
        use std::io::ErrorKind;

        let timeout = || Err(std::io::Error::from(ErrorKind::TimedOut));
        let mut tracker = ProxyTimeoutTracker::default();
        let start = std::time::Instant::now();
        assert!(!tracker.observe(&timeout(), start));
        assert!(!tracker.observe(&timeout(), start + Duration::from_millis(500)));
        assert!(!tracker.observe(&timeout(), start + Duration::from_millis(1100)));
        assert!(!tracker.observe(
            &Err(std::io::Error::from(ErrorKind::WouldBlock)),
            start + Duration::from_millis(1200)
        ));
        assert!(!tracker.observe(&timeout(), start + Duration::from_millis(2200)));
        assert!(!tracker.observe(&timeout(), start + Duration::from_millis(3300)));
        assert!(tracker.observe(&timeout(), start + Duration::from_millis(4400)));
        assert!(!tracker.observe(&timeout(), start + Duration::from_millis(5500)));
    }

    async fn proxy_loopback_status(
        fabric: &crate::wireguard::Fabric,
        target: std::net::SocketAddr,
    ) -> u16 {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        let mut client = tokio::net::TcpStream::connect(fabric.address())
            .await
            .unwrap();
        client
            .write_all(
                format!(
                    "GET http://{target}/ HTTP/1.1\r\nHost: {target}\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let mut status_line = String::new();
        tokio::time::timeout(
            Duration::from_secs(2),
            tokio::io::BufReader::new(client).read_line(&mut status_line),
        )
        .await
        .expect("proxy response timed out")
        .expect("proxy closed before a status line");
        status_line
            .split_whitespace()
            .nth(1)
            .expect("HTTP status code")
            .parse()
            .expect("numeric HTTP status")
    }

    #[tokio::test]
    async fn proxy_loopback_gate_follows_boot_proof_and_suspend() {
        use std::sync::atomic::Ordering;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let target = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_addr = target.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut stream, _) = target.accept().await.unwrap();
                let mut request = [0; 256];
                assert!(stream.read(&mut request).await.unwrap() > 0);
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await
                    .unwrap();
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let fabric = crate::wireguard::Fabric::bind_for_mobile().await.unwrap();
        state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .ok()
            .unwrap();
        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));

        assert_eq!(proxy_loopback_status(&fabric, target_addr).await, 403);
        restart_listeners(app.handle(), &state).await.unwrap();
        assert!(state.listeners_proved.load(Ordering::Acquire));
        assert_eq!(proxy_loopback_status(&fabric, target_addr).await, 200);
        suspend_mobile(app.handle()).unwrap();
        assert!(!state.listeners_proved.load(Ordering::Acquire));
        assert_eq!(proxy_loopback_status(&fabric, target_addr).await, 403);
        let ticket = foreground_resume_ticket(app.handle()).unwrap();
        assert_eq!(
            complete_mobile_foreground_resume(app.handle(), ticket)
                .await
                .unwrap(),
            ResumeOutcome::Complete
        );
        assert!(state.listeners_proved.load(Ordering::Acquire));
        assert_eq!(proxy_loopback_status(&fabric, target_addr).await, 200);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn proxy_restart_requires_a_second_identity_proof() {
        use std::io::ErrorKind;
        use std::sync::atomic::Ordering;

        for (post_restart, expected) in [
            (Ok(false), "identity is still unproven"),
            (Err(ErrorKind::WouldBlock), "operation would block"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
                dir.path().join("config.json"),
            )));
            let state = Arc::new(crate::AppState::with_store(store));
            let fabric = crate::wireguard::Fabric::bind_for_mobile().await.unwrap();
            state
                .gateway_manager
                .fabric
                .set(Arc::clone(&fabric))
                .ok()
                .unwrap();
            let app = crate::runtime_capability::tests::mock_mobile_app();
            app.manage(Arc::clone(&state));
            fabric.queue_proxy_probe_for_test(Ok(false));
            fabric.queue_proxy_probe_for_test(post_restart);

            let error = restart_listeners(app.handle(), &state).await.unwrap_err();
            assert!(error.contains(expected), "{error}");
            assert!(state.last_listener_restart.lock().unwrap().0.is_some());
            assert!(!state.listeners_proved.load(Ordering::Acquire));
            assert_eq!(
                proxy_loopback_status(&fabric, "127.0.0.1:9".parse().unwrap()).await,
                403
            );
            assert!(fabric.probe_proxy_listener().await.unwrap());
        }
    }

    #[tokio::test]
    async fn unknown_proxy_proof_parks_remote_page_and_recovery_reopens_launcher() {
        use std::io::ErrorKind;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let fabric = crate::wireguard::tests::fabric().await;
        state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .ok()
            .unwrap();
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state.embedded.set(embedded).ok().unwrap();
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let remote = "https://proxy.example.test/notes";
        let main = crate::runtime_capability::tests::window_at(&app, "main", remote);
        *state.last_remote_origin.lock().unwrap() = Some((
            "https://proxy.example.test".into(),
            "gw:proxy:alice:devserver".into(),
        ));
        app.manage(Arc::clone(&state));

        for kind in [ErrorKind::WouldBlock, ErrorKind::Other] {
            fabric.queue_proxy_probe_for_test(Err(kind));
            assert!(restart_listeners(app.handle(), &state).await.is_err());
            assert_eq!(main.url().unwrap().scheme(), "data");
            assert!(state.last_listener_restart.lock().unwrap().0.is_none());
            assert!(!state
                .listeners_proved
                .load(std::sync::atomic::Ordering::Acquire));
            let mut connection = tokio::net::TcpStream::connect(fabric.address())
                .await
                .unwrap();
            connection
                .write_all(
                    format!(
                        "GET http://{}/ HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
                        state.embedded().unwrap().addr(),
                        state.embedded().unwrap().addr()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            let mut response = [0u8; 256];
            let size = tokio::time::timeout(Duration::from_secs(2), connection.read(&mut response))
                .await
                .unwrap()
                .unwrap();
            assert!(std::str::from_utf8(&response[..size])
                .unwrap()
                .starts_with("HTTP/1.1 403"));
        }

        fabric.queue_proxy_probe_for_test(Ok(true));
        restart_listeners(app.handle(), &state).await.unwrap();
        assert_eq!(main.url().unwrap(), mobile_launcher_url(&state).unwrap());
        assert!(state
            .listeners_proved
            .load(std::sync::atomic::Ordering::Acquire));
        assert!(state.last_listener_restart.lock().unwrap().0.is_none());
    }

    #[tokio::test]
    async fn third_proxy_timeout_attempts_rebind_and_keeps_failed_proof_closed() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let fabric = crate::wireguard::tests::fabric().await;
        state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .ok()
            .unwrap();
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state.embedded.set(embedded).ok().unwrap();
        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        *state.proxy_timeouts.lock().unwrap() = ProxyTimeoutTracker {
            count: 2,
            last: Some(std::time::Instant::now() - Duration::from_secs(2)),
        };
        fabric.queue_proxy_probe_for_test(Err(std::io::ErrorKind::TimedOut));

        let result = restart_listeners(app.handle(), &state).await;
        assert!(state.last_listener_restart.lock().unwrap().0.is_some());
        match result {
            Ok(()) => {
                assert!(fabric.probe_proxy_listener().await.unwrap());
                assert!(state
                    .listeners_proved
                    .load(std::sync::atomic::Ordering::Acquire));
            }
            Err(error) => {
                assert!(
                    error.contains("local proxy port") && error.contains("taken"),
                    "{error}"
                );
                assert!(!state
                    .listeners_proved
                    .load(std::sync::atomic::Ordering::Acquire));
            }
        }
    }

    #[tokio::test]
    async fn proxy_restart_cooldown_does_not_skip_a_failed_embedded_listener() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let fabric = crate::wireguard::tests::fabric().await;
        state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .ok()
            .unwrap();
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state.embedded.set(embedded).ok().unwrap();
        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let prior_proxy_restart = std::time::Instant::now();
        state.last_listener_restart.lock().unwrap().0 = Some(prior_proxy_restart);
        fabric.queue_proxy_probe_for_test(Ok(false));
        state
            .embedded()
            .unwrap()
            .fail_next_probe_for_test(std::io::ErrorKind::TimedOut);

        let error = restart_listeners(app.handle(), &state).await.unwrap_err();

        assert!(error.contains("proxy listener recovery is already retrying"));
        let last = state.last_listener_restart.lock().unwrap();
        assert_eq!(last.0, Some(prior_proxy_restart));
        assert!(last.1.is_some(), "embedded rebind must still be attempted");
    }

    #[test]
    fn recovery_events_have_the_full_field_set_in_every_phase() {
        let expected = std::collections::BTreeSet::from([
            "phase",
            "sequence",
            "affectsCurrentPage",
            "gatewayId",
            "error",
            "replaced",
        ]);
        for phase in [
            RecoveryPhase::Connecting,
            RecoveryPhase::Retrying,
            RecoveryPhase::ListenersReady,
            RecoveryPhase::Ready,
        ] {
            let event = recovery_event(phase, 7, RecoveryImpact::CurrentPage, false, None, false);
            let keys = event
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect::<std::collections::BTreeSet<_>>();
            assert_eq!(keys, expected, "{}", phase.as_str());
            assert_eq!(event["phase"], phase.as_str());
            assert_eq!(event["sequence"], 7);
            assert!(event["gatewayId"].is_null());
            assert!(event["error"].is_null());
        }
    }

    /// Every recovery state from now on, emitted or held back: what the
    /// workers report, whatever page `"main"` shows.
    fn tap_recovery_events(
        state: &crate::AppState,
    ) -> tokio::sync::mpsc::UnboundedReceiver<serde_json::Value> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        *state.recovery_event_tap.lock().unwrap() = Some(tx);
        rx
    }

    /// The recovery state names a gateway and its error, so it goes only to
    /// a page it affects: the launcher hears its own listeners' recovery and
    /// not another gateway's.
    #[tokio::test]
    async fn recovery_state_reaches_only_a_page_it_affects() {
        use tauri::Listener;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state
            .embedded
            .set(embedded)
            .map_err(|_| "installed")
            .unwrap();
        let home = mobile_launcher_url(&state).unwrap();
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let _main = crate::runtime_capability::tests::window_at(&app, "main", home.as_str());
        app.manage(Arc::clone(&state));
        let heard = Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let sink = Arc::clone(&heard);
        app.listen("mobile-recovery-state", move |event| {
            sink.lock()
                .unwrap()
                .push(serde_json::from_str(event.payload()).unwrap());
        });
        emit_recovery_state(
            app.handle(),
            &state,
            RecoveryPhase::Retrying,
            RecoveryImpact::Gateway("gw-other"),
            Some("handshake to gw-other failed"),
            false,
        );
        emit_recovery_state(
            app.handle(),
            &state,
            RecoveryPhase::Connecting,
            RecoveryImpact::CurrentPage,
            None,
            false,
        );
        let heard = heard.lock().unwrap();
        assert_eq!(heard.len(), 1, "only what affects the launcher: {heard:?}");
        assert_eq!(heard[0]["affectsCurrentPage"], true);
        assert!(heard[0]["gatewayId"].is_null());
    }

    #[tokio::test]
    async fn concurrent_recovery_events_arrive_in_sequence_order() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let mut rx = tap_recovery_events(&state);
        let barrier = Arc::new(tokio::sync::Barrier::new(3));
        let mut tasks = Vec::new();
        for _ in 0..2 {
            let app = app.handle().clone();
            let state = Arc::clone(&state);
            let barrier = Arc::clone(&barrier);
            tasks.push(tokio::spawn(async move {
                barrier.wait().await;
                emit_recovery_state(
                    &app,
                    &state,
                    RecoveryPhase::Connecting,
                    RecoveryImpact::CurrentPage,
                    None,
                    false,
                );
            }));
        }
        barrier.wait().await;
        for task in tasks {
            task.await.unwrap();
        }
        let received = tokio::time::timeout(Duration::from_secs(2), async {
            [
                rx.recv().await.unwrap()["sequence"].as_u64().unwrap(),
                rx.recv().await.unwrap()["sequence"].as_u64().unwrap(),
            ]
        })
        .await
        .expect("both recovery events arrive");
        assert_eq!(received, [1, 2]);
    }

    #[tokio::test]
    async fn recover_now_coalesces_concurrent_invokes() {
        use std::sync::atomic::Ordering;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let gate = Arc::new(tokio::sync::Notify::new());
        *state.recovery_gate.lock().unwrap() = Some(Arc::clone(&gate));
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let remote = "https://alice--aaaa.proxy.example/notes";
        let window = crate::runtime_capability::tests::window_at(&app, "main", remote);
        *state.last_remote_origin.lock().unwrap() = Some((
            "https://alice--aaaa.proxy.example".into(),
            "direct-devserver".into(),
        ));
        app.manage(Arc::clone(&state));
        let release = tokio::spawn({
            let state = Arc::clone(&state);
            async move {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
                while state.recovery_runs.load(Ordering::Relaxed) == 0 {
                    assert!(
                        tokio::time::Instant::now() < deadline,
                        "recovery worker did not start"
                    );
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                gate.notify_one();
            }
        });
        let (first, second, released) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(
                mobile_recover_connection(app.handle().clone(), window.clone(), app.state()),
                mobile_recover_connection(app.handle().clone(), window.clone(), app.state()),
                release,
            )
        })
        .await
        .expect("coalesced recovery calls must finish together");
        released.unwrap();
        assert_eq!(first, Ok(RecoveryCommandResult::recovered()));
        assert_eq!(second, Ok(RecoveryCommandResult::recovered()));
        assert_eq!(
            serde_json::to_value(RecoveryCommandResult::recovered()).unwrap(),
            serde_json::json!({"outcome":"recovered"})
        );
        assert_eq!(
            serde_json::to_value(RecoveryCommandResult::too_soon()).unwrap(),
            serde_json::json!({"outcome":"tooSoon"})
        );
        assert_eq!(state.recovery_runs.load(Ordering::Relaxed), 1);
        assert_eq!(
            mobile_recover_connection(app.handle().clone(), window, app.state()).await,
            Ok(RecoveryCommandResult::too_soon())
        );
        assert_eq!(state.recovery_runs.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn different_page_scopes_recover_while_the_first_is_in_flight() {
        use std::sync::atomic::Ordering;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let gate = Arc::new(tokio::sync::Notify::new());
        *state.recovery_gate.lock().unwrap() = Some(Arc::clone(&gate));
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let first_url = "https://first.example.test/page";
        let second_url = "https://second.example.test/page";
        let window = crate::runtime_capability::tests::window_at(&app, "main", first_url);
        *state.last_remote_origin.lock().unwrap() =
            Some(("https://first.example.test".into(), "direct-first".into()));
        app.manage(Arc::clone(&state));

        let first = mobile_recover_connection(app.handle().clone(), window.clone(), app.state());
        let second = async {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            while state.recovery_runs.load(Ordering::Acquire) < 1 {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "first recovery never started"
                );
                tokio::task::yield_now().await;
            }
            window.navigate(second_url.parse().unwrap()).unwrap();
            *state.last_remote_origin.lock().unwrap() =
                Some(("https://second.example.test".into(), "direct-second".into()));
            let second = mobile_recover_connection(app.handle().clone(), window, app.state());
            let release = async {
                while state.recovery_runs.load(Ordering::Acquire) < 2 {
                    assert!(
                        tokio::time::Instant::now() < deadline,
                        "second scope was blocked"
                    );
                    tokio::task::yield_now().await;
                }
                gate.notify_one();
                gate.notify_one();
            };
            let (answer, ()) = tokio::join!(second, release);
            answer
        };
        let (first, second) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(first, second)
        })
        .await
        .expect("both independent scopes must finish");
        assert_eq!(first, Ok(RecoveryCommandResult::recovered()));
        assert_eq!(second, Ok(RecoveryCommandResult::recovered()));
        assert_eq!(state.recovery_runs.load(Ordering::Acquire), 2);
    }

    #[tokio::test]
    async fn launcher_recovery_keeps_another_pages_gateway_worker() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state
            .embedded
            .set(embedded)
            .map_err(|_| "installed")
            .unwrap();
        let home = mobile_launcher_url(&state).unwrap();
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let window = crate::runtime_capability::tests::window_at(&app, "main", home.as_str());
        let (_send, first) = watch::channel(None);
        let cancel = CancellationToken::new();
        state.recovery_jobs.lock().unwrap().insert(
            "gw-other".into(),
            RecoveryJob {
                generation: 0,
                cancel: cancel.clone(),
                first,
                finished: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            },
        );
        app.manage(Arc::clone(&state));

        assert_eq!(
            mobile_recover_connection(app.handle().clone(), window, app.state()).await,
            Ok(RecoveryCommandResult::recovered())
        );
        assert!(!cancel.is_cancelled());
        assert!(state.recovery_jobs.lock().unwrap().contains_key("gw-other"));
        state.cancel_recovery_jobs();
    }

    #[tokio::test]
    async fn finished_gateway_worker_is_replaced_within_the_same_foreground() {
        use std::sync::atomic::AtomicBool;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(Arc::clone(&store)));
        let fabric = crate::wireguard::tests::fabric().await;
        state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .ok()
            .unwrap();
        let mut config = store.lock().unwrap().get().unwrap();
        config.gateways.push(
            serde_json::from_value(serde_json::json!({
                "id":"gw-finished",
                "url":"https://example.test",
                "enabled":true
            }))
            .unwrap(),
        );
        store.lock().unwrap().save(&config).unwrap();
        let old_cancel = CancellationToken::new();
        let (_, first) = watch::channel(None);
        state.recovery_jobs.lock().unwrap().insert(
            "gw-finished".into(),
            RecoveryJob {
                generation: fabric.resume_ticket(),
                cancel: old_cancel.clone(),
                first,
                finished: Arc::new(AtomicBool::new(true)),
            },
        );
        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        start_wireguard_recovery(app.handle(), &state, Some(fabric.resume_ticket())).unwrap();
        assert!(old_cancel.is_cancelled());
        assert!(!state
            .recovery_jobs
            .lock()
            .unwrap()
            .get("gw-finished")
            .unwrap()
            .cancel
            .is_cancelled());
        let (mut first, finished) = {
            let jobs = state.recovery_jobs.lock().unwrap();
            let job = jobs.get("gw-finished").unwrap();
            (job.first.clone(), Arc::clone(&job.finished))
        };
        tokio::time::timeout(Duration::from_secs(2), async {
            while first.borrow().is_none() {
                first.changed().await.unwrap();
            }
        })
        .await
        .expect("the replacement worker reaches its first attempt");
        state.cancel_recovery_jobs();
        tokio::time::timeout(Duration::from_secs(2), async {
            while !finished.load(std::sync::atomic::Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the real worker marks its exit after cancellation");
    }

    #[tokio::test]
    async fn failed_recover_now_retries_and_success_cache_ends_on_suspend() {
        use std::sync::atomic::Ordering;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let window = crate::runtime_capability::tests::window_at(
            &app,
            "main",
            "https://alice--aaaa.proxy.example/notes",
        );
        *state.last_remote_origin.lock().unwrap() = Some((
            "https://alice--aaaa.proxy.example".into(),
            "direct-devserver".into(),
        ));
        *state.resume_error.lock().unwrap() = Some("transient".into());
        app.manage(Arc::clone(&state));
        assert!(
            mobile_recover_connection(app.handle().clone(), window.clone(), app.state())
                .await
                .unwrap_err()
                .contains("transient")
        );
        assert_eq!(state.recovery_runs.load(Ordering::Relaxed), 1);
        assert_eq!(
            mobile_recover_connection(app.handle().clone(), window.clone(), app.state()).await,
            Err("transient".into())
        );
        *state.resume_error.lock().unwrap() = None;
        assert_eq!(
            mobile_recover_connection(app.handle().clone(), window.clone(), app.state()).await,
            Err("transient".into()),
            "a failed answer remains an error throughout the command limit"
        );
        suspend_mobile(app.handle()).unwrap();
        assert!(
            mobile_recover_connection(app.handle().clone(), window.clone(), app.state())
                .await
                .unwrap_err()
                .contains("suspended")
        );
        assert_eq!(state.recovery_runs.load(Ordering::Relaxed), 1);
        assert_eq!(
            complete_foreground_resume(app.handle(), &state, None).await,
            ResumeOutcome::Complete
        );
        mobile_recover_connection(app.handle().clone(), window.clone(), app.state())
            .await
            .unwrap();
        assert_eq!(state.recovery_runs.load(Ordering::Relaxed), 2);
        assert_eq!(
            mobile_recover_connection(app.handle().clone(), window.clone(), app.state()).await,
            Ok(RecoveryCommandResult::too_soon()),
            "only a successful run is a resolved tooSoon answer"
        );
        suspend_mobile(app.handle()).unwrap();
        assert_eq!(
            complete_foreground_resume(app.handle(), &state, None).await,
            ResumeOutcome::Complete
        );
        mobile_recover_connection(app.handle().clone(), window, app.state())
            .await
            .unwrap();
        assert_eq!(state.recovery_runs.load(Ordering::Relaxed), 3);
    }

    /// A direct devserver's page, opened as the launcher opens it, gets the
    /// local listeners' recovery scope when the person reloads it, rather
    /// than a refusal.
    #[tokio::test]
    async fn a_direct_devserver_page_recovers_the_listeners_only() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let window =
            crate::runtime_capability::tests::window_at(&app, "main", "https://example.invalid/");
        let conn = crate::devserver::direct_conn("https://box.tail1234.ts.net", "tok").unwrap();
        let page: url::Url = "https://box.tail1234.ts.net/notes/index.html?w=w-1"
            .parse()
            .unwrap();

        crate::wireguard::navigate(
            app.handle(),
            &state,
            "direct-1",
            &conn,
            window.clone(),
            page,
            None,
        )
        .await
        .unwrap();
        assert!(matches!(
            recovery_scope_for_window(&window, &state),
            Ok(RecoveryScope::ListenersOnly(origin)) if origin == "https://box.tail1234.ts.net"
        ));
    }

    #[tokio::test]
    async fn remote_recovery_is_scoped_to_selected_gateway_and_refuses_stale_origin() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let first = "https://alice--aaaa.proxy.example/notes";
        let second = "https://bob--bbbb.proxy.example/notes";
        let window = crate::runtime_capability::tests::window_at(&app, "main", first);
        *state.last_remote_origin.lock().unwrap() = Some((
            "https://alice--aaaa.proxy.example".into(),
            "gw:aaaa:alice:devserver".into(),
        ));
        assert!(matches!(
            recovery_scope_for_window(&window, &state),
            Ok(RecoveryScope::Gateway(id)) if id == "gw-aaaa"
        ));

        let (first_tx, first_rx) = watch::channel(None);
        let first_cancel = CancellationToken::new();
        let second_cancel = CancellationToken::new();
        state.recovery_jobs.lock().unwrap().insert(
            "gw-aaaa".into(),
            RecoveryJob {
                generation: 0,
                cancel: first_cancel.clone(),
                first: first_rx.clone(),
                finished: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            },
        );
        state.recovery_jobs.lock().unwrap().insert(
            "gw-bbbb".into(),
            RecoveryJob {
                generation: 0,
                cancel: second_cancel.clone(),
                first: first_rx,
                finished: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            },
        );
        let _ = first_tx;
        app.manage(Arc::clone(&state));
        mobile_recover_connection(app.handle().clone(), window.clone(), app.state())
            .await
            .unwrap();
        assert!(first_cancel.is_cancelled());
        assert!(!second_cancel.is_cancelled());
        assert!(state.recovery_jobs.lock().unwrap().contains_key("gw-bbbb"));

        window.navigate(second.parse().unwrap()).unwrap();
        assert!(recovery_scope_for_window(&window, &state).is_err());
        assert!(
            mobile_recover_connection(app.handle().clone(), window.clone(), app.state())
                .await
                .unwrap_err()
                .contains("currently selected remote origin")
        );
        assert!(!second_cancel.is_cancelled());
        *state.last_remote_origin.lock().unwrap() = Some((
            "https://bob--bbbb.proxy.example".into(),
            "gw:bbbb:bob:devserver".into(),
        ));
        assert!(matches!(
            recovery_scope_for_window(&window, &state),
            Ok(RecoveryScope::Gateway(id)) if id == "gw-bbbb"
        ));
        assert_eq!(
            mobile_recover_connection(app.handle().clone(), window, app.state()).await,
            Ok(RecoveryCommandResult::recovered())
        );
        assert!(second_cancel.is_cancelled());
    }

    #[tokio::test]
    async fn listener_port_collision_switches_to_a_fresh_origin() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let library = chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap();
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(library).await;
        let addr = embedded.addr();
        state
            .embedded
            .set(embedded)
            .map_err(|_| "already installed")
            .unwrap();
        state.embedded().unwrap().stop_listener_for_test().await;
        let blocker = crate::embedded::bind_test_port_with_retry(addr).unwrap();
        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        // A failed listener proof must answer before gateway recovery starts.
        *state.resume_error.lock().unwrap() = Some("gateway recovery ran first".into());
        let outcome = complete_mobile_foreground_resume(
            app.handle(),
            foreground_resume_ticket(app.handle()).unwrap(),
        )
        .await
        .unwrap();
        assert!(
            matches!(outcome, ResumeOutcome::RecoveryFailed(error) if error == "gateway recovery ran first")
        );
        assert!(state.last_listener_restart.lock().unwrap().1.is_some());
        assert_ne!(state.embedded().unwrap().addr(), addr);
        assert!(state.embedded().unwrap().probe_listener().await.unwrap());
        drop(blocker);
        suspend_mobile(app.handle()).unwrap();
        assert!(state.listener_recovery.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn unproved_embedded_origin_stays_parked_during_restart_throttle() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state.embedded.set(embedded).ok().unwrap();
        let server = state.embedded().unwrap();
        let original_addr = server.addr();
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let home = mobile_launcher_url(&state).unwrap();
        let main = crate::runtime_capability::tests::window_at(&app, "main", home.as_str());
        app.manage(Arc::clone(&state));
        server.fail_next_probe_for_test(std::io::ErrorKind::TimedOut);
        state.last_listener_restart.lock().unwrap().1 = Some(std::time::Instant::now());
        assert!(restart_listeners(app.handle(), &state)
            .await
            .unwrap_err()
            .contains("already retrying"));
        assert!(server.origin_unproved());
        assert_eq!(main.url().unwrap().scheme(), "data");
        assert!(restart_listeners(app.handle(), &state)
            .await
            .unwrap_err()
            .contains("already retrying"));
        assert_eq!(server.addr(), original_addr);
        assert_eq!(main.url().unwrap().scheme(), "data");
        state.last_listener_restart.lock().unwrap().1 = None;
        restart_listeners(app.handle(), &state).await.unwrap();
        assert_ne!(server.addr(), original_addr);
        assert!(!server.origin_unproved());
        assert_eq!(main.url().unwrap(), mobile_launcher_url(&state).unwrap());
    }

    #[tokio::test]
    async fn healthy_embedded_listener_is_proved_without_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state
            .embedded
            .set(embedded)
            .map_err(|_| "installed")
            .unwrap();
        let home = mobile_launcher_url(&state).unwrap();
        let before = state.embedded().unwrap().listener_task_id();
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let main = crate::runtime_capability::tests::window_at(&app, "main", home.as_str());
        app.manage(Arc::clone(&state));
        let mut events_rx = tap_recovery_events(&state);
        let (first, second) = tokio::join!(
            complete_foreground_resume(app.handle(), &state, None),
            complete_foreground_resume(app.handle(), &state, None),
        );
        assert_eq!(first, ResumeOutcome::Complete);
        assert_eq!(second, ResumeOutcome::Complete);
        assert_eq!(state.embedded().unwrap().listener_task_id(), before);
        assert_eq!(main.url().unwrap(), home);
        assert_eq!(*state.last_listener_restart.lock().unwrap(), (None, None));
        let mut previous = 0;
        let mut ready = Vec::new();
        tokio::time::timeout(Duration::from_secs(2), async {
            while ready.len() < 2 {
                let event = events_rx.recv().await.unwrap();
                let sequence = event["sequence"].as_u64().unwrap();
                assert!(
                    sequence > previous,
                    "recovery events must be ordered for the page"
                );
                previous = sequence;
                if event["phase"] == "listeners-ready" {
                    ready.push(event);
                }
            }
        })
        .await
        .expect("both listener proofs must report readiness");
        for event in &ready {
            assert_eq!(event["phase"], "listeners-ready");
            assert_eq!(event["replaced"], false);
            assert_eq!(event["affectsCurrentPage"], false);
            assert!(event["gatewayId"].is_null());
        }
    }

    #[tokio::test]
    async fn an_absent_proxy_probe_leaves_the_page_live_after_wake() {
        use std::sync::atomic::Ordering;

        for launcher in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
                dir.path().join("config.json"),
            )));
            let state = Arc::new(crate::AppState::with_store(store));
            let fabric = crate::wireguard::tests::fabric().await;
            fabric.probe_unavailable.store(true, Ordering::Release);
            state
                .gateway_manager
                .fabric
                .set(Arc::clone(&fabric))
                .ok()
                .unwrap();
            let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
                chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
            )
            .await;
            state
                .embedded
                .set(embedded)
                .map_err(|_| "installed")
                .unwrap();
            let home = mobile_launcher_url(&state).unwrap();
            let page = if launcher {
                home.clone()
            } else {
                "https://example.test/notes".parse().unwrap()
            };
            let original_bearer = state.embedded().unwrap().launcher_token();
            let app = crate::runtime_capability::tests::mock_mobile_app();
            let main = crate::runtime_capability::tests::window_at(&app, "main", page.as_str());
            app.manage(Arc::clone(&state));

            suspend_mobile(app.handle()).unwrap();
            assert!(!state.listeners_proved.load(Ordering::Acquire));
            let ticket = foreground_resume_ticket(app.handle()).unwrap();
            assert_eq!(
                complete_mobile_foreground_resume(app.handle(), ticket)
                    .await
                    .unwrap(),
                ResumeOutcome::Complete
            );
            assert_eq!(main.url().unwrap(), page);
            assert_eq!(state.embedded().unwrap().launcher_token(), original_bearer);
            assert!(!state.computers_error_page.load(Ordering::Acquire));
            assert!(!state.mobile_suspended.load(Ordering::Acquire));
            assert!(state.listeners_proved.load(Ordering::Acquire));
            assert!(!fabric.can_probe_proxy_listener());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_wake_without_a_proxy_probe_is_ready_after_one_refresh() {
        assert_ready_after_one_refresh(false).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_wake_with_a_proxy_probe_is_ready_after_one_refresh() {
        assert_ready_after_one_refresh(true).await;
    }

    /// A wake refreshes the gateway's tunnel once and reports ready on its
    /// `Ok`, without reading the tunnel's status after it: the stand-in
    /// refresh answers while the silent peer leaves the status unconnected.
    #[cfg(unix)]
    async fn assert_ready_after_one_refresh(probe_available: bool) {
        use base64::Engine;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::Ordering;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(Arc::clone(&store)));
        let fabric = crate::wireguard::tests::fabric().await;
        fabric
            .probe_unavailable
            .store(!probe_available, Ordering::Release);
        assert_eq!(fabric.can_probe_proxy_listener(), probe_available);
        state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .ok()
            .unwrap();
        let conf = dir.path().join("gw.conf");
        let private = base64::engine::general_purpose::STANDARD.encode([6u8; 32]);
        let peer = base64::engine::general_purpose::STANDARD.encode([7u8; 32]);
        std::fs::write(
            &conf,
            format!("[Interface]\nPrivateKey = {private}\nAddress = 10.7.0.2/32\n[Peer]\nPublicKey = {peer}\nEndpoint = 127.0.0.1:9\nAllowedIPs = 10.7.0.0/24\n"),
        )
        .unwrap();
        std::fs::set_permissions(&conf, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mut gateway: crate::config::Gateway = serde_json::from_value(serde_json::json!({
            "id":"gw-release-seam",
            "url":"https://status.example.test",
            "enabled":true,
        }))
        .unwrap();
        gateway.wireguard = Some(conf);
        gateway.wireguard_hosts = vec![crate::config::WireguardHost {
            name: "*.p1.localtest.me".into(),
            addresses: vec!["10.7.0.1".parse().unwrap()],
        }];
        gateway.wireguard_protection = crate::wireguard::prepare(&gateway).protection;
        let mut config = store.lock().unwrap().get().unwrap();
        config.gateways.push(gateway);
        store.lock().unwrap().save(&config).unwrap();
        crate::wireguard::reconcile_saved(&state, "gw-release-seam").unwrap();
        fabric.settled().await.unwrap();
        assert!(fabric
            .view("gw-release-seam")
            .1
            .iter()
            .any(|ingress| ingress.status != "connected"));
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state
            .embedded
            .set(embedded)
            .map_err(|_| "installed")
            .unwrap();
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let home = mobile_launcher_url(&state).unwrap();
        let main = crate::runtime_capability::tests::window_at(&app, "main", home.as_str());
        app.manage(Arc::clone(&state));
        let mut events_rx = tap_recovery_events(&state);
        suspend_mobile(app.handle()).unwrap();
        let ticket = foreground_resume_ticket(app.handle()).unwrap();
        assert_eq!(
            complete_mobile_foreground_resume(app.handle(), ticket)
                .await
                .unwrap(),
            ResumeOutcome::Complete
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let event = events_rx.recv().await.unwrap();
                if event["gatewayId"] == "gw-release-seam" && event["phase"] == "ready" {
                    assert_eq!(event["replaced"], false);
                    break;
                }
            }
        })
        .await
        .expect("the refresh's Ok makes the gateway ready");
        assert_eq!(main.url().unwrap(), home);
        assert!(state.listeners_proved.load(Ordering::Acquire));
        assert_eq!(fabric.refresh_calls.load(Ordering::Acquire), 1);
        assert!(fabric
            .view("gw-release-seam")
            .1
            .iter()
            .any(|ingress| ingress.status != "connected"));
        state.cancel_recovery_jobs();
    }

    #[tokio::test]
    async fn late_listener_proof_does_not_reprove_a_suspended_launcher() {
        use std::sync::atomic::Ordering;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state
            .embedded
            .set(embedded)
            .map_err(|_| "installed")
            .unwrap();
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let remote: url::Url = "https://example.test/notes".parse().unwrap();
        let main = crate::runtime_capability::tests::window_at(&app, "main", remote.as_str());
        *state.main_url.lock().unwrap() = Some(remote.clone());
        app.manage(Arc::clone(&state));

        // Queue the proof before suspension, then let it settle afterward.
        let proof_lock = state.listener_recovery_lock.lock().await;
        let proof_started = state.listener_probe_started.notified();
        let app_for_probe = app.handle().clone();
        let state_for_probe = Arc::clone(&state);
        let late =
            tokio::spawn(async move { restart_listeners(&app_for_probe, &state_for_probe).await });
        proof_started.await;
        suspend_mobile(app.handle()).unwrap();
        drop(proof_lock);
        let _ = tokio::time::timeout(Duration::from_secs(2), late)
            .await
            .expect("the late proof settles")
            .unwrap();
        assert!(state.mobile_suspended.load(Ordering::Acquire));
        assert!(!state.listeners_proved.load(Ordering::Acquire));

        let server = state.embedded().unwrap();
        let addr = server.addr();
        server.stop_listener_for_test().await;
        let holder = crate::embedded::bind_test_port_with_retry(addr).unwrap();
        crate::back_to_computers(app.handle());
        assert_eq!(main.url().unwrap().scheme(), "data");
        drop(holder);
    }

    #[tokio::test]
    async fn every_unsafe_embedded_probe_error_rotates_and_rebinds() {
        use std::io::ErrorKind;
        use std::sync::atomic::Ordering;

        for kind in [
            ErrorKind::BrokenPipe,
            ErrorKind::ConnectionAborted,
            ErrorKind::NotConnected,
            ErrorKind::UnexpectedEof,
            ErrorKind::Other,
            ErrorKind::TimedOut,
            ErrorKind::ConnectionReset,
            ErrorKind::ConnectionRefused,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
                dir.path().join("config.json"),
            )));
            let state = Arc::new(crate::AppState::with_store(store));
            let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
                chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
            )
            .await;
            state
                .embedded
                .set(embedded)
                .map_err(|_| "installed")
                .unwrap();
            let server = state.embedded().unwrap();
            let bearer = server.launcher_token();
            server.fail_next_probe_for_test(kind);
            let app = crate::runtime_capability::tests::mock_mobile_app();
            app.manage(Arc::clone(&state));
            restart_listeners(app.handle(), &state).await.unwrap();
            assert_ne!(server.launcher_token(), bearer, "{kind:?}");
            assert!(
                state.last_listener_restart.lock().unwrap().1.is_some(),
                "{kind:?}"
            );
            assert!(state.listeners_proved.load(Ordering::Acquire), "{kind:?}");
            assert!(server.probe_listener().await.unwrap(), "{kind:?}");
        }
    }

    #[tokio::test]
    async fn embedded_would_block_is_unknown_without_a_rebind() {
        use std::io::ErrorKind;
        use std::sync::atomic::Ordering;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state
            .embedded
            .set(embedded)
            .map_err(|_| "installed")
            .unwrap();
        let server = state.embedded().unwrap();
        let bearer = server.launcher_token();
        server.fail_next_probe_for_test(ErrorKind::WouldBlock);
        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        assert!(restart_listeners(app.handle(), &state).await.is_err());
        assert_ne!(server.launcher_token(), bearer);
        assert!(state.last_listener_restart.lock().unwrap().1.is_none());
        assert!(!state.listeners_proved.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn foreign_embedded_port_that_accepts_and_closes_moves_to_fresh_origin() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state
            .embedded
            .set(embedded)
            .map_err(|_| "installed")
            .unwrap();
        let server = state.embedded().unwrap();
        let old_bearer = server.launcher_token();
        let home = mobile_launcher_url(&state).unwrap();
        let addr = server.addr();
        server.stop_listener_for_test().await;
        let fake = tokio::net::TcpListener::from_std(
            crate::embedded::bind_test_port_with_retry(addr).unwrap(),
        )
        .unwrap();
        let holder = tokio::spawn(async move {
            while let Ok((socket, _)) = fake.accept().await {
                drop(socket);
            }
        });
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let main = crate::runtime_capability::tests::window_at(&app, "main", home.as_str());
        app.manage(Arc::clone(&state));
        let outcome = complete_foreground_resume(app.handle(), &state, None).await;
        assert_eq!(outcome, ResumeOutcome::Complete);
        assert_ne!(server.addr(), addr);
        assert_ne!(main.url().unwrap(), home);
        assert_eq!(main.url().unwrap(), mobile_launcher_url(&state).unwrap());
        state.cancel_listener_recovery();
        assert_ne!(server.launcher_token(), old_bearer);
        assert!(state.last_listener_restart.lock().unwrap().1.is_some());
        holder.abort();
        let _ = holder.await;
    }

    /// A direct devserver has no tunnel: recovering its page proves the
    /// listeners and starts no gateway recovery, so nothing is refreshed,
    /// while the launcher's recovery refreshes the same gateway once.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_direct_devservers_page_recovers_without_a_tunnel_refresh() {
        use base64::Engine;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::Ordering;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(Arc::clone(&store)));
        let fabric = crate::wireguard::tests::fabric().await;
        state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .ok()
            .unwrap();
        let conf = dir.path().join("gw.conf");
        let private = base64::engine::general_purpose::STANDARD.encode([6u8; 32]);
        let peer = base64::engine::general_purpose::STANDARD.encode([7u8; 32]);
        std::fs::write(
            &conf,
            format!("[Interface]\nPrivateKey = {private}\nAddress = 10.7.0.2/32\n[Peer]\nPublicKey = {peer}\nEndpoint = 127.0.0.1:9\nAllowedIPs = 10.7.0.0/24\n"),
        )
        .unwrap();
        std::fs::set_permissions(&conf, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mut gateway: crate::config::Gateway = serde_json::from_value(serde_json::json!({
            "id":"gw-beside-direct",
            "url":"https://beside.example.test",
            "enabled":true,
        }))
        .unwrap();
        gateway.wireguard = Some(conf);
        gateway.wireguard_hosts = vec![crate::config::WireguardHost {
            name: "*.p1.localtest.me".into(),
            addresses: vec!["10.7.0.1".parse().unwrap()],
        }];
        gateway.wireguard_protection = crate::wireguard::prepare(&gateway).protection;
        let mut config = store.lock().unwrap().get().unwrap();
        config.gateways.push(gateway);
        store.lock().unwrap().save(&config).unwrap();
        crate::wireguard::reconcile_saved(&state, "gw-beside-direct").unwrap();
        fabric.settled().await.unwrap();
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state
            .embedded
            .set(embedded)
            .map_err(|_| "installed")
            .unwrap();
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let direct = "https://devbox.example.test";
        let main =
            crate::runtime_capability::tests::window_at(&app, "main", &format!("{direct}/notes"));
        *state.last_remote_origin.lock().unwrap() = Some((direct.into(), "direct-1".into()));
        app.manage(Arc::clone(&state));

        let answer = tokio::time::timeout(
            Duration::from_secs(5),
            mobile_recover_connection(app.handle().clone(), main.clone(), app.state()),
        )
        .await
        .expect("a direct page's recovery answers");
        assert!(answer.is_ok(), "{answer:?}");
        assert!(state.recovery_jobs.lock().unwrap().is_empty());
        assert_eq!(fabric.refresh_attempts.load(Ordering::Acquire), 0);
        assert_eq!(fabric.refresh_calls.load(Ordering::Acquire), 0);

        main.navigate(mobile_launcher_url(&state).unwrap()).unwrap();
        let answer = tokio::time::timeout(
            Duration::from_secs(5),
            mobile_recover_connection(app.handle().clone(), main.clone(), app.state()),
        )
        .await
        .expect("the launcher's recovery answers");
        assert!(answer.is_ok(), "{answer:?}");
        tokio::time::timeout(Duration::from_secs(5), async {
            while fabric.refresh_calls.load(Ordering::Acquire) == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the launcher's recovery refreshes the gateway");
        assert_eq!(fabric.refresh_calls.load(Ordering::Acquire), 1);
        state.cancel_recovery_jobs();
    }

    /// A gateway recovery whose first attempt timed out on a held refresh,
    /// now in a 30 s backoff.
    #[cfg(unix)]
    struct HeldRecovery {
        _dir: tempfile::TempDir,
        _app: tauri::App<tauri::test::MockRuntime>,
        state: Arc<crate::AppState>,
        fabric: Arc<crate::wireguard::Fabric>,
        gate: Arc<tokio::sync::Semaphore>,
        finished: Arc<std::sync::atomic::AtomicBool>,
    }

    #[cfg(unix)]
    impl HeldRecovery {
        fn calls(&self) -> u64 {
            self.fabric
                .refresh_calls
                .load(std::sync::atomic::Ordering::Acquire)
        }

        fn attempts(&self) -> u64 {
            self.fabric
                .refresh_attempts
                .load(std::sync::atomic::Ordering::Acquire)
        }

        fn finished(&self) -> bool {
            self.finished.load(std::sync::atomic::Ordering::Acquire)
        }
    }

    #[cfg(unix)]
    async fn held_recovery() -> HeldRecovery {
        use base64::Engine;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(Arc::clone(&store)));
        let fabric = crate::wireguard::tests::fabric().await;
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        *fabric.refresh_gate.lock().unwrap() = Arc::clone(&gate);
        *fabric.first_recovery_backoff.lock().unwrap() = Some(Duration::from_secs(30));
        state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .ok()
            .unwrap();
        let conf = dir.path().join("gw.conf");
        let private = base64::engine::general_purpose::STANDARD.encode([6u8; 32]);
        let peer = base64::engine::general_purpose::STANDARD.encode([7u8; 32]);
        std::fs::write(
            &conf,
            format!("[Interface]\nPrivateKey = {private}\nAddress = 10.7.0.2/32\n[Peer]\nPublicKey = {peer}\nEndpoint = 127.0.0.1:9\nAllowedIPs = 10.7.0.0/24\n"),
        )
        .unwrap();
        std::fs::set_permissions(&conf, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mut gateway: crate::config::Gateway = serde_json::from_value(serde_json::json!({
            "id":"gw-join",
            "url":"https://join.example.test",
            "enabled":true,
        }))
        .unwrap();
        gateway.wireguard = Some(conf);
        gateway.wireguard_hosts = vec![crate::config::WireguardHost {
            name: "*.p1.localtest.me".into(),
            addresses: vec!["10.7.0.1".parse().unwrap()],
        }];
        gateway.wireguard_protection = crate::wireguard::prepare(&gateway).protection;
        let mut config = store.lock().unwrap().get().unwrap();
        config.gateways.push(gateway);
        store.lock().unwrap().save(&config).unwrap();
        crate::wireguard::reconcile_saved(&state, "gw-join").unwrap();
        fabric.settled().await.unwrap();
        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));

        start_wireguard_recovery(app.handle(), &state, Some(fabric.resume_ticket())).unwrap();
        let (mut first, finished) = {
            let jobs = state.recovery_jobs.lock().unwrap();
            let job = jobs.get("gw-join").expect("a recovery job for the gateway");
            (job.first.clone(), Arc::clone(&job.finished))
        };
        let first = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(answer) = first.borrow_and_update().clone() {
                    break answer;
                }
                first.changed().await.unwrap();
            }
        })
        .await
        .expect("the first attempt answers after its wait");
        assert!(first.unwrap_err().contains("timed out"));
        let held = HeldRecovery {
            _dir: dir,
            _app: app,
            state,
            fabric,
            gate,
            finished,
        };
        assert_eq!(held.calls(), 1);
        assert!(!held.finished());
        held
    }

    /// An attempt that times out on a refresh leaves it running; when it
    /// answers during the backoff, the next attempt joins the answer at once
    /// and the gateway is ready after one tunnel refresh.
    #[cfg(unix)]
    #[tokio::test]
    async fn recovery_joins_its_refresh_and_is_ready_when_it_answers() {
        let held = held_recovery().await;
        held.gate.close();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !held.finished() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the gateway is ready once its refresh answers, not after the backoff");
        assert_eq!(held.calls(), 1);
        assert_eq!(held.attempts(), 2);
        held.state.cancel_recovery_jobs();
    }

    /// An answer ends the backoff only after a wait that timed out: an
    /// attempt that fails before its refresh keeps the whole backoff, though
    /// the answer is still kept.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_recovery_failing_before_its_refresh_keeps_its_backoff() {
        let held = held_recovery().await;
        held.fabric
            .fail_refresh
            .store(true, std::sync::atomic::Ordering::Release);
        held.gate.close();
        tokio::time::timeout(Duration::from_secs(5), async {
            while held.attempts() < 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the answer ends the first backoff");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(held.attempts(), 2, "a failed attempt skipped its backoff");
        assert!(!held.finished());
        held.state.cancel_recovery_jobs();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn scoped_recovery_waits_for_its_gateway_failure() {
        use base64::Engine;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(Arc::clone(&store)));
        let fabric = crate::wireguard::tests::fabric().await;
        fabric
            .fail_refresh
            .store(true, std::sync::atomic::Ordering::Release);
        state
            .gateway_manager
            .fabric
            .set(fabric.clone())
            .ok()
            .unwrap();
        let conf = dir.path().join("gw.conf");
        let private = base64::engine::general_purpose::STANDARD.encode([6u8; 32]);
        let peer = base64::engine::general_purpose::STANDARD.encode([7u8; 32]);
        std::fs::write(
            &conf,
            format!("[Interface]\nPrivateKey = {private}\nAddress = 10.7.0.2/32\n[Peer]\nPublicKey = {peer}\nEndpoint = 127.0.0.1:9\nAllowedIPs = 10.7.0.0/24\n"),
        )
        .unwrap();
        std::fs::set_permissions(&conf, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mut gateway: crate::config::Gateway = serde_json::from_value(serde_json::json!({
            "id": "gw-wait",
            "url": "https://wait.example.test",
            "enabled": true,
        }))
        .unwrap();
        gateway.wireguard = Some(conf);
        gateway.wireguard_hosts = vec![crate::config::WireguardHost {
            name: "*.p1.localtest.me".into(),
            addresses: vec!["10.7.0.1".parse().unwrap()],
        }];
        gateway.wireguard_protection = crate::wireguard::prepare(&gateway).protection;
        {
            let mut guard = store.lock().unwrap();
            let mut config = guard.get().unwrap();
            config.gateways.push(gateway);
            guard.save(&config).unwrap();
        }
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let remote = "https://wait.example.test/page";
        let window = crate::runtime_capability::tests::window_at(&app, "main", remote);
        *state.last_remote_origin.lock().unwrap() = Some((
            "https://wait.example.test".into(),
            "gw:wait:owner:devserver".into(),
        ));
        app.manage(Arc::clone(&state));

        let result = tokio::time::timeout(
            Duration::from_secs(2),
            mobile_recover_connection(app.handle().clone(), window, app.state()),
        )
        .await
        .expect("scoped recovery must answer within the first-attempt bound");
        assert!(result.unwrap_err().contains("test refresh failed"));
        assert!(
            fabric
                .refresh_attempts
                .load(std::sync::atomic::Ordering::Acquire)
                > 0
        );
        state.cancel_recovery_jobs();
    }

    #[tokio::test]
    async fn gateway_ready_signals_launcher_library_change() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(Arc::clone(&store)));
        let gateway: crate::config::Gateway = serde_json::from_value(serde_json::json!({
            "id": "gw-ready",
            "url": "https://ready.example.test",
            "enabled": true,
        }))
        .unwrap();
        {
            let mut guard = store.lock().unwrap();
            let mut config = guard.get().unwrap();
            config.gateways.push(gateway);
            guard.save(&config).unwrap();
        }
        let fabric = crate::wireguard::tests::fabric().await;
        state
            .gateway_manager
            .fabric
            .set(fabric.clone())
            .ok()
            .unwrap();
        let embedded = crate::embedded::EmbeddedServer::for_tests(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        let changed = embedded.library_change_notify();
        state
            .embedded
            .set(embedded)
            .map_err(|_| "installed")
            .unwrap();
        let waiter = tokio::spawn(async move { changed.notified().await });
        tokio::task::yield_now().await;
        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));

        let mut attempts =
            start_wireguard_recovery(app.handle(), &state, Some(fabric.resume_ticket())).unwrap();
        let mut first = attempts.pop().expect("enabled gateway has a worker");
        tokio::time::timeout(Duration::from_secs(2), async {
            while first.borrow().is_none() {
                first.changed().await.unwrap();
            }
        })
        .await
        .expect("gateway first attempt answers");
        assert_eq!(first.borrow().clone(), Some(Ok(())));
        tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("gateway ready re-lists the launcher")
            .unwrap();
        state.cancel_recovery_jobs();
    }

    #[tokio::test]
    async fn embedded_timeout_with_live_accept_task_rotates_and_rebinds() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state
            .embedded
            .set(embedded)
            .map_err(|_| "installed")
            .unwrap();
        let server = state.embedded().unwrap();
        let original_bearer = server.launcher_token();
        let original_url = mobile_launcher_url(&state).unwrap();
        assert!(server.listener_task_alive());
        server.fail_next_probe_for_test(std::io::ErrorKind::TimedOut);
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let main = crate::runtime_capability::tests::window_at(&app, "main", original_url.as_str());
        app.manage(Arc::clone(&state));

        restart_listeners(app.handle(), &state).await.unwrap();

        assert!(server.listener_task_alive());
        assert!(server.probe_listener().await.unwrap());
        assert_ne!(server.launcher_token(), original_bearer);
        assert!(state.last_listener_restart.lock().unwrap().1.is_some());
        assert_eq!(main.url().unwrap(), mobile_launcher_url(&state).unwrap());
    }

    #[tokio::test]
    async fn embedded_only_timeout_keeps_remote_page_selected() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state
            .embedded
            .set(embedded)
            .map_err(|_| "installed")
            .unwrap();
        let server = state.embedded().unwrap();
        let original_bearer = server.launcher_token();
        server.fail_next_probe_for_test(std::io::ErrorKind::TimedOut);
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let remote = "https://proxy.example.test/page?lib=lib-example";
        let main = crate::runtime_capability::tests::window_at(&app, "main", remote);
        app.manage(Arc::clone(&state));

        restart_listeners(app.handle(), &state).await.unwrap();

        assert_eq!(main.url().unwrap().as_str(), remote);
        assert_ne!(server.launcher_token(), original_bearer);
        assert!(!state
            .computers_error_page
            .load(std::sync::atomic::Ordering::Acquire));
        assert!(server.probe_listener().await.unwrap());
    }

    #[tokio::test]
    async fn foreign_embedded_port_parks_page_rotates_bearer_and_recovers() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let fabric = crate::wireguard::tests::fabric().await;
        state.gateway_manager.fabric.set(fabric).ok().unwrap();
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state
            .embedded
            .set(embedded)
            .map_err(|_| "installed")
            .unwrap();
        let old = state.embedded().unwrap().launcher_token();
        let home = mobile_launcher_url(&state).unwrap();
        let addr = state.embedded().unwrap().addr();
        state.embedded().unwrap().stop_listener_for_test().await;
        let fake = tokio::net::TcpListener::from_std(
            crate::embedded::bind_test_port_with_retry(addr).unwrap(),
        )
        .unwrap();
        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let received = Arc::clone(&seen);
        let impostor = tokio::spawn(async move {
            while let Ok((mut socket, _)) = fake.accept().await {
                let mut buf = [0u8; 2048];
                let read = socket.read(&mut buf).await.unwrap();
                received
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&buf[..read]).into_owned());
                socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 32\r\nConnection: close\r\n\r\n",
                    )
                    .await
                    .unwrap();
                socket.write_all(&[0u8; 32]).await.unwrap();
            }
        });
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let main = crate::runtime_capability::tests::window_at(&app, "main", home.as_str());
        app.manage(Arc::clone(&state));
        assert_eq!(
            complete_foreground_resume(app.handle(), &state, None).await,
            ResumeOutcome::Complete
        );
        assert_ne!(state.embedded().unwrap().launcher_token(), old);
        assert_ne!(state.embedded().unwrap().addr(), addr);
        for request in seen.lock().unwrap().iter() {
            assert!(!request.contains("Authorization:"));
            assert!(!request.contains("Cookie:"));
            assert!(!request.contains(&old));
        }
        let new_home = mobile_launcher_url(&state).unwrap();
        assert_eq!(main.url().unwrap(), new_home);
        assert_ne!(new_home, home);
        assert_eq!(
            crate::runtime_capability::mint_launcher_origin_grant(
                app.handle(),
                state.embedded().unwrap().addr()
            ),
            Ok(false),
            "the fresh port's origin was not granted the launcher's commands"
        );
        assert!(state.embedded().unwrap().probe_listener().await.unwrap());
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let response = client
            .get(format!(
                "http://{}/api/library/devservers",
                state.embedded().unwrap().addr()
            ))
            .bearer_auth(&old)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
        impostor.abort();
        let _ = impostor.await;
    }

    #[tokio::test]
    async fn silent_foreign_port_is_replaced_after_a_bounded_probe() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state
            .embedded
            .set(embedded)
            .map_err(|_| "installed")
            .unwrap();
        let old = state.embedded().unwrap().launcher_token();
        let home = mobile_launcher_url(&state).unwrap();
        let addr = state.embedded().unwrap().addr();
        state.embedded().unwrap().stop_listener_for_test().await;
        let fake = tokio::net::TcpListener::from_std(
            crate::embedded::bind_test_port_with_retry(addr).unwrap(),
        )
        .unwrap();
        let holder = tokio::spawn(async move {
            let (_socket, _) = fake.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(2)).await;
        });
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let main = crate::runtime_capability::tests::window_at(&app, "main", home.as_str());
        app.manage(Arc::clone(&state));
        let outcome = complete_foreground_resume(app.handle(), &state, None).await;
        assert_eq!(outcome, ResumeOutcome::Complete);
        assert_eq!(main.url().unwrap(), mobile_launcher_url(&state).unwrap());
        assert_ne!(state.embedded().unwrap().addr(), addr);
        assert_ne!(state.embedded().unwrap().launcher_token(), old);
        assert!(state.last_listener_restart.lock().unwrap().1.is_some());
        assert!(state.embedded().unwrap().listener_task_alive());
        assert!(state.embedded().unwrap().probe_listener().await.unwrap());
        holder.abort();
    }

    #[tokio::test]
    async fn page_recovery_cannot_resume_a_suspended_app() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let fabric = crate::wireguard::tests::fabric().await;
        state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .ok()
            .unwrap();
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let window = crate::runtime_capability::tests::window_at(
            &app,
            "main",
            "https://alice--aaaa.proxy.example/notes",
        );
        *state.last_remote_origin.lock().unwrap() = Some((
            "https://alice--aaaa.proxy.example".into(),
            "gw:aaaa:alice:devserver".into(),
        ));
        app.manage(Arc::clone(&state));
        suspend_mobile(app.handle()).unwrap();
        assert!(
            mobile_recover_connection(app.handle().clone(), window, app.state())
                .await
                .unwrap_err()
                .contains("suspended")
        );
        assert_eq!(fabric.resume_ticket() & 1, 1);
        assert!(crate::gateway::is_roster_poll_suspended(&state));
        assert!(state.recovery_now.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn suspend_does_not_cancel_a_worker_registered_after_its_cancel_sweep() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let fabric = crate::wireguard::tests::fabric().await;
        state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .ok()
            .unwrap();
        let fresh = CancellationToken::new();
        let fresh_for_hook = fresh.clone();
        let state_for_hook = Arc::clone(&state);
        *fabric.on_suspend.lock().unwrap() = Some(Arc::new(move || {
            let (_, first) = watch::channel(None);
            state_for_hook.recovery_jobs.lock().unwrap().insert(
                "new-foreground".into(),
                RecoveryJob {
                    generation: 2,
                    cancel: fresh_for_hook.clone(),
                    first,
                    finished: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                },
            );
        }));
        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        suspend_mobile(app.handle()).unwrap();
        assert!(
            !fresh.is_cancelled(),
            "suspend may cancel only workers it owned before advancing the epoch"
        );
        assert!(state
            .recovery_jobs
            .lock()
            .unwrap()
            .contains_key("new-foreground"));
        *fabric.on_suspend.lock().unwrap() = None;
        state.cancel_recovery_jobs();
    }

    #[tokio::test]
    async fn foreground_resume_reports_complete_and_superseded_tickets() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let no_fabric = foreground_resume_ticket(app.handle()).unwrap();
        assert_eq!(
            complete_mobile_foreground_resume(app.handle(), no_fabric).await,
            Ok(ResumeOutcome::Complete)
        );

        let fabric = crate::wireguard::tests::fabric().await;
        state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .map_err(|_| "already installed")
            .unwrap();
        let stale = foreground_resume_ticket(app.handle()).unwrap();
        fabric.suspend();
        assert_eq!(
            complete_mobile_foreground_resume(app.handle(), stale).await,
            Ok(ResumeOutcome::Superseded)
        );

        *state.resume_error.lock().unwrap() = Some("fake recovery failed".into());
        let retry = foreground_resume_ticket(app.handle()).unwrap();
        assert!(matches!(
            complete_mobile_foreground_resume(app.handle(), retry).await,
            Ok(ResumeOutcome::RecoveryFailed(_))
        ));
    }

    #[test]
    fn callback_query_pins_the_exact_callback_shape() {
        assert_eq!(
            mobile_callback_query("chan://auth/callback?code=c1&state=s1").as_deref(),
            Ok("code=c1&state=s1"),
        );
        assert_eq!(
            mobile_callback_query("chan://auth/callback").as_deref(),
            Ok(""),
            "a missing query classifies downstream, never here",
        );
        assert_eq!(
            mobile_callback_query("chan://auth/callback?code=c1#frag").as_deref(),
            Ok("code=c1"),
            "a fragment is ignored; only the query classifies",
        );
        for url in [
            "https://auth/callback?code=c1",
            "chan://evil.example/callback?code=c1",
            "chan://auth@evil.example/callback?code=c1",
            "chan://auth:1/callback?code=c1",
            "chan://auth/callback/x?code=c1",
            "chan://auth/other?code=c1",
            "chan://auth?code=c1",
            "::::",
            "",
        ] {
            assert!(
                mobile_callback_query(url).is_err(),
                "{url:?} is not the mobile callback",
            );
        }
    }

    #[test]
    fn redirect_uri_is_the_registered_callback() {
        assert_eq!(MOBILE_REDIRECT_URI, "chan://auth/callback");
        assert_eq!(MOBILE_CALLBACK_SCHEME, "chan");
        assert!(
            mobile_callback_query(MOBILE_REDIRECT_URI).is_ok(),
            "the redirect we send parses as the callback we accept",
        );
    }

    fn direct_conn() -> crate::devserver::DevserverConn {
        crate::devserver::DevserverConn {
            https: false,
            host: "127.0.0.1".into(),
            port: 7000,
            token: "token".into(),
            name: "direct".into(),
            gateway: None,
        }
    }

    fn gateway_conn() -> crate::devserver::DevserverConn {
        let mut conn = direct_conn();
        conn.gateway = Some(Box::new(crate::devserver::GatewayConn::new(
            "https://id.example".into(),
            "https://id.example/mobile/v1/devserver/entry".into(),
            "https://owner--disc.proxy.example".into(),
            "chan_pat_x".into(),
        )));
        conn
    }

    #[test]
    fn mobile_open_takes_connected_gateway_and_direct_rows() {
        let conns = crate::devserver::DevserverConns::default();
        assert_eq!(
            mobile_devserver_conn(&conns, "gw:1").unwrap_err(),
            "devserver is not connected",
        );
        conns.set("direct".into(), direct_conn());
        let conn = mobile_devserver_conn(&conns, "direct").expect("a direct row opens");
        assert!(conn.gateway.is_none());
        conns.set("gw:1".into(), gateway_conn());
        let conn = mobile_devserver_conn(&conns, "gw:1").expect("gateway-backed row opens");
        assert!(conn.gateway.is_some());
    }

    #[test]
    fn launcher_url_format() {
        let addr: std::net::SocketAddr = "127.0.0.1:8471".parse().unwrap();
        assert_eq!(
            launcher_url_for_addr(addr, "tok-123").unwrap().as_str(),
            "http://127.0.0.1:8471/?t=tok-123"
        );
        assert_eq!(
            launcher_url_for_addr(addr, "a+b&c=d/e").unwrap().as_str(),
            "http://127.0.0.1:8471/?t=a%2Bb%26c%3Dd%2Fe",
            "bearer token query parameter must be URL-encoded"
        );
    }

    #[test]
    fn launcher_url_needs_the_embedded_library() {
        let (_dir, state) = crate::gateway::tests::pat_load_test_state("https://id.example");
        assert_eq!(
            mobile_launcher_url(&state).unwrap_err(),
            "the local library is not running",
        );
    }

    #[tokio::test]
    async fn mobile_open_refuses_before_app_setup_stashes_handle() {
        // Mobile boot setup stashes MOBILE_APP on device; in a host unit
        // test MOBILE_APP is unset, so the open refuses before touching the
        // connection.
        let (_dir, state) = crate::gateway::tests::pat_load_test_state("https://id.example");
        assert!(mobile_app_handle().is_none());
        let refused = mobile_open_devserver(
            &state,
            "gw:1",
            chan_server::WindowKind::Workspace,
            None,
            false,
        )
        .await
        .unwrap_err();
        assert!(
            refused.contains("not ready"),
            "an unstashed open names the missing handle: {refused}",
        );

        let record = chan_server::WindowRecord {
            window_id: "w-1".into(),
            library_id: "lib-1".into(),
            kind: chan_server::WindowKind::Workspace,
            title: "notes Window 1".into(),
            ordinal: 1,
            label: "notes".into(),
            workspace_path: Some("/srv/notes".into()),
            prefix: "/notes".into(),
            token: "tok".into(),
            persisted: true,
            connected: true,
            holders: None,
            active_transfer: false,
            control: false,
            tmux: None,
            hidden: false,
            origin: chan_server::WindowOrigin::Native,
            start_terminal: false,
            native_terminal: None,
        };
        let refused_existing = mobile_open_existing_window(&state, "gw:1", &record)
            .await
            .unwrap_err();
        assert!(refused_existing.contains("not ready"), "{refused_existing}");
    }

    #[tokio::test]
    async fn mobile_open_existing_window_navigates_main_to_gateway_tenant_url() {
        let (_dir, state) = crate::gateway::tests::pat_load_test_state("https://id.example");
        let conn = gateway_conn();
        conn.gateway
            .as_ref()
            .unwrap()
            .seed_fresh_session_for_test("csrf-open");
        let record = chan_server::WindowRecord {
            window_id: "w-42".into(),
            library_id: "lib-99".into(),
            kind: chan_server::WindowKind::Workspace,
            title: "notes Window 1".into(),
            ordinal: 1,
            label: "notes".into(),
            workspace_path: Some("/srv/notes".into()),
            prefix: "/api/notes-1a2b3c".into(),
            token: "unused-on-gateway".into(),
            persisted: true,
            connected: true,
            holders: None,
            active_transfer: false,
            control: false,
            tmux: None,
            hidden: false,
            origin: chan_server::WindowOrigin::Native,
            start_terminal: false,
            native_terminal: None,
        };

        let app = tauri::test::mock_app();
        // Refuses when disconnected.
        assert_eq!(
            mobile_open_existing_window_with_app(app.handle(), &state, "gw:1", &record)
                .await
                .unwrap_err(),
            "devserver is not connected"
        );

        state.devservers.set("gw:1".into(), conn);
        // Refuses when main webview does not exist.
        assert!(
            mobile_open_existing_window_with_app(app.handle(), &state, "gw:1", &record)
                .await
                .unwrap_err()
                .contains("no main webview")
        );

        let main = tauri::WebviewWindowBuilder::new(
            &app,
            "main",
            tauri::WebviewUrl::External("http://127.0.0.1:8471/?t=boot".parse().unwrap()),
        )
        .build()
        .expect("mock main webview");

        mobile_open_existing_window_with_app(app.handle(), &state, "gw:1", &record)
            .await
            .expect("existing gateway window opens in main");
        let navigated = main.url().unwrap();
        assert_eq!(
            format!(
                "{}{}",
                navigated.origin().ascii_serialization(),
                navigated.path()
            ),
            "https://owner--disc.proxy.example/api/notes-1a2b3c/index.html"
        );
        let pairs: std::collections::HashMap<String, String> =
            navigated.query_pairs().into_owned().collect();
        assert_eq!(pairs.get("w").map(String::as_str), Some("w-42"));
        assert_eq!(pairs.get("lib").map(String::as_str), Some("lib-99"));
        assert_eq!(pairs.get("kind"), None);
        assert_eq!(pairs.get("seed"), None);
        assert_eq!(pairs.get("start"), None);
        assert_eq!(
            pairs.get("h").map(String::as_str),
            crate::serve::desktop_holder_tag()
        );
        assert_eq!(
            state.last_remote_origin.lock().unwrap().as_ref(),
            Some(&(
                "https://owner--disc.proxy.example".to_string(),
                "gw:1".to_string()
            ))
        );
    }

    /// Settle a mobile query against a live slot through the real
    /// [`crate::auth::settle_mobile_query`], holding the slot lock the
    /// desktop callback tests serialize on.
    async fn settle_against_test_slot(query: &str) -> bool {
        let _serial = crate::auth::tests::SLOT_TEST_LOCK.lock().await;
        let attempt = Arc::new(GatewayAttempt::default());
        crate::auth::tests::install_pending_for_test("gw-mobile", &attempt);
        let (_dir, state) = crate::gateway::tests::pat_load_test_state("https://id.example");
        let app = tauri::test::mock_app();
        app.manage(state);
        crate::auth::settle_mobile_query(app.handle().clone(), "gw-mobile", &attempt, query);
        // The spawned settle runs detached; the slot verdict is synchronous.
        !crate::auth::tests::take_pending_for_test()
    }

    #[tokio::test]
    async fn mobile_query_consumes_the_slot_on_a_state_match() {
        // The error arm, so no redeem runs: classify plus take plus the
        // spawned settle are what this proves, and the redeem is the shared
        // desktop path with its own tests.
        assert!(
            settle_against_test_slot("error=user_cancelled&state=cancel-test").await,
            "a matching mobile query consumes the slot",
        );
    }

    #[tokio::test]
    async fn mobile_query_ignores_a_mismatch_and_leaves_the_slot() {
        assert!(
            !settle_against_test_slot("error=user_cancelled&state=wrong").await,
            "a state mismatch ignores without consuming",
        );
        let _serial = crate::auth::tests::SLOT_TEST_LOCK.lock().await;
        let attempt = Arc::new(GatewayAttempt::default());
        crate::auth::tests::install_pending_for_test("gw-mobile", &attempt);
        let (_dir, state) = crate::gateway::tests::pat_load_test_state("https://id.example");
        let app = tauri::test::mock_app();
        app.manage(state);
        crate::auth::settle_mobile_query(app.handle().clone(), "gw-other", &attempt, "code=c1");
        assert!(
            crate::auth::tests::take_pending_for_test(),
            "another id ignores without consuming",
        );
    }

    #[tokio::test]
    async fn mobile_fail_consumes_only_its_own_slot() {
        let _serial = crate::auth::tests::SLOT_TEST_LOCK.lock().await;
        let attempt = Arc::new(GatewayAttempt::default());
        crate::auth::tests::install_pending_for_test("gw-mobile", &attempt);
        let (_dir, state) = crate::gateway::tests::pat_load_test_state("https://id.example");
        let app = tauri::test::mock_app();
        app.manage(state);
        crate::auth::fail_mobile_signin(
            app.handle().clone(),
            "gw-other",
            &attempt,
            "sheet gone".into(),
        );
        assert!(
            crate::auth::tests::take_pending_for_test(),
            "a foreign fail leaves the slot",
        );
        crate::auth::tests::install_pending_for_test("gw-mobile", &attempt);
        crate::auth::fail_mobile_signin(
            app.handle().clone(),
            "gw-mobile",
            &attempt,
            "sheet gone".into(),
        );
        assert!(
            !crate::auth::tests::take_pending_for_test(),
            "a matching fail consumes the slot",
        );
    }

    #[test]
    fn malformed_callback_maps_to_a_fail_carrying_the_reason() {
        match mobile_callback_action("chan://auth/callback?code=c1&state=s1") {
            MobileCallbackAction::Settle(query) => {
                assert_eq!(query, "code=c1&state=s1");
            }
            MobileCallbackAction::Fail(message) => {
                panic!("a well-formed callback settles, failing with: {message}")
            }
        }
        match mobile_callback_action("chan://auth/other?code=c1") {
            MobileCallbackAction::Fail(message) => {
                assert!(
                    message.contains("another path"),
                    "the fail carries the system's words: {message}"
                );
            }
            MobileCallbackAction::Settle(query) => {
                panic!("a malformed callback fails, settling with: {query}")
            }
        }
    }

    #[tokio::test]
    async fn malformed_callback_fails_loudly_instead_of_ignoring() {
        let _serial = crate::auth::tests::SLOT_TEST_LOCK.lock().await;
        let attempt = Arc::new(GatewayAttempt::default());
        crate::auth::tests::install_pending_for_test("gw-mobile", &attempt);
        let (_dir, state) = crate::gateway::tests::pat_load_test_state("https://id.example");
        let app = tauri::test::mock_app();
        app.manage(state);
        settle_mobile_outcome(
            app.handle().clone(),
            "gw-mobile",
            &attempt,
            MobileAuthOutcome::CallbackUrl("https://evil.example/phish?code=c1".into()),
        );
        assert!(
            !crate::auth::tests::take_pending_for_test(),
            "a malformed callback fails the slot instead of ignoring it",
        );
    }

    #[tokio::test]
    async fn cancel_and_failure_outcomes_consume_the_slot() {
        let _serial = crate::auth::tests::SLOT_TEST_LOCK.lock().await;
        let (_dir, state) = crate::gateway::tests::pat_load_test_state("https://id.example");
        let app = tauri::test::mock_app();
        app.manage(state);
        for outcome in [
            MobileAuthOutcome::Cancelled,
            MobileAuthOutcome::Failed("sheet exploded".into()),
        ] {
            let attempt = Arc::new(GatewayAttempt::default());
            crate::auth::tests::install_pending_for_test("gw-mobile", &attempt);
            settle_mobile_outcome(app.handle().clone(), "gw-mobile", &attempt, outcome);
            assert!(
                !crate::auth::tests::take_pending_for_test(),
                "a terminal outcome fails the slot instead of ignoring it",
            );
        }
    }

    #[tokio::test]
    async fn mobile_query_with_no_slot_ignores_quietly() {
        let _serial = crate::auth::tests::SLOT_TEST_LOCK.lock().await;
        assert!(
            !crate::auth::tests::take_pending_for_test(),
            "the serial lock means no slot is live here",
        );
        let attempt = Arc::new(GatewayAttempt::default());
        let (_dir, state) = crate::gateway::tests::pat_load_test_state("https://id.example");
        let app = tauri::test::mock_app();
        app.manage(state);
        crate::auth::settle_mobile_query(app.handle().clone(), "gw-mobile", &attempt, "code=c1");
    }

    fn test_window_record(
        window_id: &str,
        library_id: &str,
        kind: chan_server::WindowKind,
    ) -> chan_server::WindowRecord {
        chan_server::WindowRecord {
            window_id: window_id.into(),
            library_id: library_id.into(),
            kind,
            title: "Test".into(),
            ordinal: 1,
            label: "Test".into(),
            workspace_path: Some("/srv/notes".into()),
            prefix: "/notes".into(),
            token: "tok".into(),
            persisted: true,
            connected: true,
            holders: None,
            active_transfer: false,
            control: false,
            tmux: None,
            hidden: false,
            origin: chan_server::WindowOrigin::Native,
            start_terminal: false,
            native_terminal: None,
        }
    }

    fn query_map(url: &url::Url) -> std::collections::HashMap<String, String> {
        url.query_pairs().into_owned().collect()
    }

    #[test]
    fn mobile_window_target_url_stamps_every_branch_and_sanitizes_client_name() {
        let (_dir, state) = crate::gateway::tests::pat_load_test_state("https://id.example");
        {
            let mut store = state.store.lock().unwrap();
            let mut cfg = store.get().unwrap();
            cfg.client_session_name = "iPhone 16 & Pro".into();
            store.save(&cfg).unwrap();
        }
        state
            .devserver_feed
            .seed_library_id("gw:1".into(), "lib-99".into());
        state
            .devserver_feed
            .set_color("gw:1".into(), Some("#112233".into()));

        // Workspace with start_terminal, untrusted client_name, and feed pane fallback.
        let mut ws = test_window_record("w-1/a", "lib-99", chan_server::WindowKind::Workspace);
        ws.start_terminal = true;
        let ws_url = mobile_window_target_url(
            &state,
            "https://owner--disc.proxy.example/notes/index.html?client_name=evil",
            &ws,
            Some("deadbeef00112233"),
        )
        .unwrap();
        let ws_q = query_map(&ws_url);
        assert_eq!(
            ws_q.get("client_name").map(String::as_str),
            Some("iPhone 16 & Pro")
        );
        assert_eq!(ws_q.get("w").map(String::as_str), Some("w-1/a"));
        assert_eq!(ws_q.get("h").map(String::as_str), Some("deadbeef00112233"));
        assert_eq!(ws_q.get("start").map(String::as_str), Some("terminal"));
        assert_eq!(ws_q.get("lib").map(String::as_str), Some("lib-99"));
        assert_eq!(ws_q.get("pane").map(String::as_str), Some("#112233"));
        assert_eq!(ws_q.get("kind"), None);
        assert_eq!(ws_q.get("seed"), None);
        assert!(ws_url.as_str().contains("pane=%23112233"), "{ws_url}");
        assert!(ws_url.as_str().contains("w=w-1%2Fa"), "{ws_url}");
        assert!(!ws_url.as_str().contains("evil"), "{ws_url}");

        // Standalone tmux terminal stamps kind=terminal and seed=0.
        let mut term = test_window_record("w-2", "lib-99", chan_server::WindowKind::Terminal);
        term.tmux = Some(chan_server::TmuxWindowMark {
            connection: "tmux-1".into(),
            control: false,
            user_label: false,
        });
        let term_url = mobile_window_target_url(
            &state,
            "https://owner--disc.proxy.example/terminal/index.html",
            &term,
            Some("holder1"),
        )
        .unwrap();
        let term_q = query_map(&term_url);
        assert_eq!(term_q.get("kind").map(String::as_str), Some("terminal"));
        assert_eq!(term_q.get("seed").map(String::as_str), Some("0"));
        assert_eq!(term_q.get("start"), None);

        // Plain terminal without tmux omits seed.
        term.tmux = None;
        let plain_term_url = mobile_window_target_url(
            &state,
            "https://owner--disc.proxy.example/terminal/index.html",
            &term,
            Some("holder1"),
        )
        .unwrap();
        assert_eq!(query_map(&plain_term_url).get("seed"), None);

        // Control terminal stamps kind=control and preserves raw ?t= alongside stripped client_name.
        term.control = true;
        term.tmux = Some(chan_server::TmuxWindowMark {
            connection: "tmux-1".into(),
            control: true,
            user_label: false,
        });
        let ctrl_url = mobile_window_target_url(
            &state,
            "http://127.0.0.1:7001/control-0/index.html?client_name=evil&t=raw-tok",
            &term,
            None,
        )
        .unwrap();
        let ctrl_q = query_map(&ctrl_url);
        assert_eq!(ctrl_q.get("t").map(String::as_str), Some("raw-tok"));
        assert_eq!(ctrl_q.get("kind").map(String::as_str), Some("control"));
        assert_eq!(ctrl_q.get("seed").map(String::as_str), Some("0"));
        assert_eq!(ctrl_q.get("client_name"), None);
        assert_eq!(ctrl_q.get("h"), None);

        // Empty client_session_name omits client_name even when holder is Some.
        {
            let mut store = state.store.lock().unwrap();
            let mut cfg = store.get().unwrap();
            cfg.client_session_name.clear();
            store.save(&cfg).unwrap();
        }
        let empty_name_url = mobile_window_target_url(
            &state,
            "https://owner--disc.proxy.example/notes/index.html?client_name=evil",
            &ws,
            Some("holder1"),
        )
        .unwrap();
        assert_eq!(query_map(&empty_name_url).get("client_name"), None);
    }

    #[tokio::test]
    async fn mobile_open_existing_window_unhides_refreshes_feed_and_stamps_url() {
        use chan_server::DevserverFeedSource;

        let hidden_flag = Arc::new(std::sync::Mutex::new(true));
        let vis_requests = Arc::new(std::sync::Mutex::new(Vec::<(
            String,
            serde_json::Value,
            Option<String>,
            Option<String>,
        )>::new()));
        let hidden_r = Arc::clone(&hidden_flag);
        let vis_r = Arc::clone(&vis_requests);
        let hidden_list = Arc::clone(&hidden_flag);

        let router = axum::Router::new()
            .route(
                "/api/library/windows/{id}/visibility",
                axum::routing::post(
                    move |axum::extract::Path(id): axum::extract::Path<String>,
                          headers: axum::http::HeaderMap,
                          axum::Json(body): axum::Json<serde_json::Value>| {
                        let hidden = Arc::clone(&hidden_r);
                        let vis = Arc::clone(&vis_r);
                        async move {
                            let cookie = headers
                                .get(axum::http::header::COOKIE)
                                .and_then(|v| v.to_str().ok())
                                .map(str::to_string);
                            let csrf = headers
                                .get("x-chan-csrf")
                                .and_then(|v| v.to_str().ok())
                                .map(str::to_string);
                            vis.lock().unwrap().push((id, body.clone(), cookie, csrf));
                            if let Some(val) = body.get("hidden").and_then(|v| v.as_bool()) {
                                *hidden.lock().unwrap() = val;
                            }
                            axum::http::StatusCode::NO_CONTENT
                        }
                    },
                ),
            )
            .route(
                "/api/library/windows",
                axum::routing::get(move || {
                    let hidden = *hidden_list.lock().unwrap();
                    async move {
                        let mut rec = test_window_record(
                            "w-77",
                            "lib-77",
                            chan_server::WindowKind::Workspace,
                        );
                        rec.prefix = "/api/notes".into();
                        rec.hidden = hidden;
                        axum::Json(vec![rec])
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let (_dir, state) = crate::gateway::tests::pat_load_test_state("https://id.example");
        let origin = format!("http://127.0.0.1:{}", addr.port());
        let gw = crate::devserver::GatewayConn::new(
            origin.clone(),
            format!("{origin}/mobile/v1/devserver/entry"),
            origin.clone(),
            "pat".into(),
        );
        gw.seed_fresh_session_for_test("csrf-unhide");
        state.devservers.set(
            "gw:1".into(),
            crate::devserver::DevserverConn {
                https: false,
                host: "127.0.0.1".into(),
                port: addr.port(),
                token: String::new(),
                name: "box".into(),
                gateway: Some(Box::new(gw)),
            },
        );
        let mut record = test_window_record("w-77", "lib-77", chan_server::WindowKind::Workspace);
        record.prefix = "/api/notes".into();
        record.hidden = true;
        state.devserver_feed.register_windows(
            "gw:1".into(),
            Arc::new(std::sync::Mutex::new(
                crate::state::DevserverWindowSnapshot::from(vec![record.clone()]),
            )),
        );
        state
            .devserver_feed
            .set_color("gw:1".into(), Some("#abcdef".into()));

        let app = tauri::test::mock_app();
        let main = tauri::WebviewWindowBuilder::new(
            &app,
            "main",
            tauri::WebviewUrl::External("http://127.0.0.1:8471/?t=boot".parse().unwrap()),
        )
        .build()
        .unwrap();

        mobile_open_existing_window_with_app(app.handle(), &state, "gw:1", &record)
            .await
            .expect("open existing hidden window");

        let vis = vis_requests.lock().unwrap().clone();
        assert_eq!(vis.len(), 1);
        assert_eq!(vis[0].0, "w-77");
        assert_eq!(vis[0].1, serde_json::json!({ "hidden": false }));
        assert!(vis[0]
            .2
            .as_deref()
            .is_some_and(|c| c.contains("__Host-devserver_gate=test-gate")));
        assert_eq!(vis[0].3.as_deref(), Some("csrf-unhide"));

        let feed_windows = state.devserver_feed.windows();
        assert_eq!(feed_windows.len(), 1);
        assert!(!feed_windows[0].hidden);

        let q = query_map(&main.url().unwrap());
        assert_eq!(q.get("w").map(String::as_str), Some("w-77"));
        assert_eq!(q.get("lib").map(String::as_str), Some("lib-77"));
        assert_eq!(q.get("pane").map(String::as_str), Some("#abcdef"));

        server.abort();
    }

    #[tokio::test]
    async fn mobile_open_devserver_with_app_mints_refreshes_feed_and_navigates() {
        let library_home = tempfile::tempdir().unwrap();
        let library = chan_workspace::Library::open_at(library_home.path().join("library.toml"))
            .expect("open library");
        let embedded = crate::embedded::EmbeddedServer::for_tests(library).await;
        let notify = embedded.library_change_notify();

        let minted_list = Arc::new(std::sync::Mutex::new(
            Vec::<chan_server::WindowRecord>::new(),
        ));
        let minted_post = Arc::clone(&minted_list);
        let minted_get = Arc::clone(&minted_list);

        let router = axum::Router::new().route(
            "/api/library/windows",
            axum::routing::post(
                move |axum::Json(req): axum::Json<chan_server::CreateWindow>| {
                    let minted = Arc::clone(&minted_post);
                    async move {
                        let mut rec = test_window_record("w-minted", "lib-88", req.kind);
                        rec.prefix = "/terminal".into();
                        rec.workspace_path = req.workspace_path;
                        rec.start_terminal = req.start_terminal;
                        minted.lock().unwrap().push(rec.clone());
                        axum::Json(rec)
                    }
                },
            )
            .get(move || {
                let minted = Arc::clone(&minted_get);
                async move { axum::Json(minted.lock().unwrap().clone()) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let (_dir, state) = crate::gateway::tests::pat_load_test_state("https://id.example");
        let _ = state.embedded.set(embedded);
        let origin = format!("http://127.0.0.1:{}", addr.port());
        let gw = crate::devserver::GatewayConn::new(
            origin.clone(),
            format!("{origin}/mobile/v1/devserver/entry"),
            origin.clone(),
            "pat".into(),
        );
        gw.seed_fresh_session_for_test("csrf-mint");
        state.devservers.set(
            "gw:1".into(),
            crate::devserver::DevserverConn {
                https: false,
                host: "127.0.0.1".into(),
                port: addr.port(),
                token: String::new(),
                name: "box".into(),
                gateway: Some(Box::new(gw)),
            },
        );
        state.devserver_feed.register_windows(
            "gw:1".into(),
            Arc::new(std::sync::Mutex::new(
                crate::state::DevserverWindowSnapshot::default(),
            )),
        );
        state
            .devserver_feed
            .set_color("gw:1".into(), Some("#445566".into()));
        state.embedded().unwrap().install_devserver_feed(
            Arc::clone(&state.devserver_feed) as Arc<dyn chan_server::DevserverFeedSource>
        );

        let notified = notify.notified();
        let app = tauri::test::mock_app();
        let main = tauri::WebviewWindowBuilder::new(
            &app,
            "main",
            tauri::WebviewUrl::External("http://127.0.0.1:8471/?t=boot".parse().unwrap()),
        )
        .build()
        .unwrap();

        mobile_open_devserver_with_app(
            app.handle(),
            &state,
            "gw:1",
            chan_server::WindowKind::Terminal,
            None,
            false,
        )
        .await
        .expect("mint and open devserver window");

        tokio::time::timeout(std::time::Duration::from_secs(2), notified)
            .await
            .expect("refresh fires library_change_notify");
        assert_eq!(
            state
                .devserver_feed
                .record_for_window_id("w-minted")
                .map(|(id, _)| id),
            Some("gw:1".to_string())
        );
        let q = query_map(&main.url().unwrap());
        assert_eq!(q.get("w").map(String::as_str), Some("w-minted"));
        assert_eq!(q.get("kind").map(String::as_str), Some("terminal"));
        assert_eq!(q.get("lib").map(String::as_str), Some("lib-88"));
        assert_eq!(q.get("pane").map(String::as_str), Some("#445566"));
        assert_eq!(
            state.last_remote_origin.lock().unwrap().as_ref(),
            Some(&(origin, "gw:1".to_string()))
        );

        server.abort();
    }

    #[tokio::test]
    async fn mobile_open_devserver_with_app_preserves_last_remote_origin_on_error() {
        let library_home = tempfile::tempdir().unwrap();
        let library = chan_workspace::Library::open_at(library_home.path().join("library.toml"))
            .expect("open library");
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(library).await;

        let router = axum::Router::new().route(
            "/api/library/windows",
            axum::routing::post(
                move |axum::Json(req): axum::Json<chan_server::CreateWindow>| async move {
                    let mut rec = test_window_record("w-minted-err", "lib-err", req.kind);
                    rec.prefix = "/terminal".into();
                    axum::Json(rec)
                },
            )
            .get(|| async { axum::Json(Vec::<chan_server::WindowRecord>::new()) }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let (_dir, state) = crate::gateway::tests::pat_load_test_state("https://id.example");
        let _ = state.embedded.set(embedded);
        let origin = format!("http://127.0.0.1:{}", addr.port());
        let gw = crate::devserver::GatewayConn::new(
            origin.clone(),
            format!("{origin}/mobile/v1/devserver/entry"),
            origin.clone(),
            "pat".into(),
        );
        gw.seed_fresh_session_for_test("csrf-err");
        let conn = crate::devserver::DevserverConn {
            https: false,
            host: "127.0.0.1".into(),
            port: addr.port(),
            token: String::new(),
            name: "box".into(),
            gateway: Some(Box::new(gw)),
        };
        state.devservers.set("gw:1".into(), conn.clone());

        let app = tauri::test::mock_app();

        // Previously on loopback (None): error before/during navigation leaves None.
        let err = mobile_open_devserver_with_app(
            app.handle(),
            &state,
            "gw:1",
            chan_server::WindowKind::Terminal,
            None,
            false,
        )
        .await
        .unwrap_err();
        assert!(err.contains("no webview"), "{err}");
        assert!(state.last_remote_origin.lock().unwrap().is_none());

        // Previously on a remote origin: error leaves prior origin intact.
        let prev = (
            "https://prev.proxy.example".to_string(),
            "gw:prev".to_string(),
        );
        *state.last_remote_origin.lock().unwrap() = Some(prev.clone());
        let err = mobile_open_devserver_with_app(
            app.handle(),
            &state,
            "gw:1",
            chan_server::WindowKind::Terminal,
            None,
            false,
        )
        .await
        .unwrap_err();
        assert!(err.contains("no webview"), "{err}");
        assert_eq!(
            state.last_remote_origin.lock().unwrap().as_ref(),
            Some(&prev)
        );

        // Failed wireguard::navigate with an active main webview also preserves prior origin.
        let main = tauri::WebviewWindowBuilder::new(
            &app,
            "main",
            tauri::WebviewUrl::External("https://prev.proxy.example/notes".parse().unwrap()),
        )
        .build()
        .unwrap();
        let fabric = crate::wireguard::tests::fabric().await;
        assert!(state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .is_ok());
        {
            let mut guard = state.store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            let mut wg_gw: crate::config::Gateway = serde_json::from_value(serde_json::json!({
                "id": "gw-test",
                "url": "https://id.example",
            }))
            .unwrap();
            wg_gw.wireguard = Some("/nonexistent/client.conf".into());
            cfg.gateways.push(wg_gw);
            guard.save(&cfg).unwrap();
        }
        let access = crate::wireguard::AccessGuard::new(
            &state,
            "gw:1",
            "gw-test",
            state.native_policy_generation("gw:1"),
        )
        .expect("access guard result")
        .expect("configured WireGuard gateway produces access guard");
        let mut wg_conn = conn;
        wg_conn.gateway.as_mut().unwrap().access = Some(access);
        let nav_err = crate::wireguard::navigate(
            app.handle(),
            &state,
            "gw:1",
            &wg_conn,
            main.clone(),
            format!("{origin}/terminal/index.html?w=w-minted-err")
                .parse()
                .unwrap(),
            None,
        )
        .await
        .unwrap_err();
        assert!(nav_err.contains("no operation epoch"), "{nav_err}");
        assert_eq!(
            state.last_remote_origin.lock().unwrap().as_ref(),
            Some(&prev)
        );

        // Concurrent navigate_main_to_launcher clears last_remote_origin and stays None if nav fails.
        state
            .listeners_proved
            .store(true, std::sync::atomic::Ordering::Release);
        navigate_main_to_launcher(&main, &state).unwrap();
        assert!(state.last_remote_origin.lock().unwrap().is_none());
        let nav_err = crate::wireguard::navigate(
            app.handle(),
            &state,
            "gw:1",
            &wg_conn,
            main,
            format!("{origin}/terminal/index.html?w=w-minted-err")
                .parse()
                .unwrap(),
            None,
        )
        .await
        .unwrap_err();
        assert!(nav_err.contains("no operation epoch"), "{nav_err}");
        assert!(state.last_remote_origin.lock().unwrap().is_none());

        server.abort();
    }

    #[tokio::test]
    async fn wg_proxy_entry_exchange_cookies_and_window_url_e2e() {
        use std::sync::atomic::Ordering;
        use std::sync::Mutex;

        let calls = Arc::new(Mutex::new(Vec::<String>::new()));
        let entry_cookies_and_csrf =
            Arc::new(Mutex::new(Vec::<(Option<String>, Option<String>)>::new()));
        let windows_store = Arc::new(Mutex::new(Vec::<chan_server::WindowRecord>::new()));
        let peer_port_cell = Arc::new(OnceLock::<u16>::new());

        let ds64 = "d".repeat(64);
        let owner_user_id = uuid::Uuid::from_u128(7);

        let router = axum::Router::new()
            .route(
                "/mobile/v1/devserver/entry",
                axum::routing::post({
                    let calls = Arc::clone(&calls);
                    let peer_port_cell = Arc::clone(&peer_port_cell);
                    let ds64 = ds64.clone();
                    move |headers: axum::http::HeaderMap,
                          axum::Json(req): axum::Json<serde_json::Value>| {
                        let calls = Arc::clone(&calls);
                        let peer_port_cell = Arc::clone(&peer_port_cell);
                        let ds64 = ds64.clone();
                        async move {
                            let auth = headers
                                .get(axum::http::header::AUTHORIZATION)
                                .and_then(|v| v.to_str().ok());
                            assert_eq!(auth, Some("Bearer pat-f2f4"));
                            let path = req.get("path").and_then(|v| v.as_str()).unwrap_or("/");
                            calls
                                .lock()
                                .unwrap()
                                .push(format!("POST /mobile/v1/devserver/entry {path}"));
                            let port = *peer_port_cell.get().expect("peer port set");
                            let proxy_origin =
                                format!("http://alice--dddddddddddd.p1.localtest.me:{port}");
                            axum::Json(serde_json::json!({
                                "owner_user_id": owner_user_id,
                                "username": "alice",
                                "devserver_id": ds64,
                                "proxy_origin": proxy_origin,
                                "entry_exchange_url": format!("{proxy_origin}/_chan/entry"),
                                "entry_credential": format!("entry-cred-secret:{path}"),
                            }))
                        }
                    }
                }),
            )
            .route(
                "/_chan/entry",
                axum::routing::post({
                    let calls = Arc::clone(&calls);
                    move |body: String| {
                        let calls = Arc::clone(&calls);
                        async move {
                            calls.lock().unwrap().push("POST /_chan/entry".into());
                            let cred = url::form_urlencoded::parse(body.as_bytes())
                                .find(|(k, _)| k == "credential")
                                .map(|(_, v)| v.into_owned())
                                .expect("credential form field");
                            let location = cred
                                .strip_prefix("entry-cred-secret:")
                                .expect("expected entry credential prefix")
                                .to_string();
                            axum::response::Response::builder()
                                .status(axum::http::StatusCode::SEE_OTHER)
                                .header("location", location)
                                .header(
                                    "set-cookie",
                                    "__Host-devserver_gate=gate-f2f4; Path=/; HttpOnly; Max-Age=120",
                                )
                                .header(
                                    "set-cookie",
                                    "__Host-devserver_csrf=csrf-f2f4; Path=/; Max-Age=120",
                                )
                                .body(axum::body::Body::empty())
                                .unwrap()
                        }
                    }
                }),
            )
            .route(
                "/api/library/workspaces",
                axum::routing::get({
                    let calls = Arc::clone(&calls);
                    move |headers: axum::http::HeaderMap| {
                        let calls = Arc::clone(&calls);
                        async move {
                            let cookie = headers
                                .get(axum::http::header::COOKIE)
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("");
                            assert!(cookie.contains("__Host-devserver_gate=gate-f2f4"));
                            calls.lock().unwrap().push("GET /api/library/workspaces".into());
                            axum::Json(Vec::<chan_server::LauncherWorkspace>::new())
                        }
                    }
                }),
            )
            .route(
                "/api/library/windows",
                axum::routing::post({
                    let calls = Arc::clone(&calls);
                    let entry_cookies_and_csrf = Arc::clone(&entry_cookies_and_csrf);
                    let windows_store = Arc::clone(&windows_store);
                    move |headers: axum::http::HeaderMap,
                          axum::Json(req): axum::Json<chan_server::CreateWindow>| {
                        let calls = Arc::clone(&calls);
                        let entry_cookies_and_csrf = Arc::clone(&entry_cookies_and_csrf);
                        let windows_store = Arc::clone(&windows_store);
                        async move {
                            let cookie = headers
                                .get(axum::http::header::COOKIE)
                                .and_then(|v| v.to_str().ok())
                                .map(str::to_string);
                            let csrf = headers
                                .get("x-chan-csrf")
                                .and_then(|v| v.to_str().ok())
                                .map(str::to_string);
                            assert!(cookie
                                .as_deref()
                                .is_some_and(|c| c.contains("__Host-devserver_gate=gate-f2f4")
                                    && c.contains("__Host-devserver_csrf=csrf-f2f4")));
                            assert_eq!(csrf.as_deref(), Some("csrf-f2f4"));
                            entry_cookies_and_csrf.lock().unwrap().push((cookie, csrf));
                            calls.lock().unwrap().push("POST /api/library/windows".into());
                            let mut rec = test_window_record("w-wg-minted", "lib-f2f4", req.kind);
                            rec.prefix = "/terminal".into();
                            rec.workspace_path = req.workspace_path;
                            rec.start_terminal = req.start_terminal;
                            windows_store.lock().unwrap().push(rec.clone());
                            axum::Json(rec)
                        }
                    }
                })
                .get({
                    let calls = Arc::clone(&calls);
                    let windows_store = Arc::clone(&windows_store);
                    move |headers: axum::http::HeaderMap| {
                        let calls = Arc::clone(&calls);
                        let windows_store = Arc::clone(&windows_store);
                        async move {
                            let cookie = headers
                                .get(axum::http::header::COOKIE)
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("");
                            assert!(cookie.contains("__Host-devserver_gate=gate-f2f4"));
                            calls.lock().unwrap().push("GET /api/library/windows".into());
                            axum::Json(windows_store.lock().unwrap().clone())
                        }
                    }
                }),
            )
            .route(
                "/api/library/local-color",
                axum::routing::get({
                    let calls = Arc::clone(&calls);
                    move |headers: axum::http::HeaderMap| {
                        let calls = Arc::clone(&calls);
                        async move {
                            let cookie = headers
                                .get(axum::http::header::COOKIE)
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("");
                            assert!(cookie.contains("__Host-devserver_gate=gate-f2f4"));
                            calls.lock().unwrap().push("GET /api/library/local-color".into());
                            axum::Json(serde_json::json!({ "color": "#336699" }))
                        }
                    }
                }),
            )
            .route(
                "/",
                axum::routing::get(|| async {
                    r#"<!doctype html><html><head><meta name="chan-launcher-host-os" content="linux"></head></html>"#
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let axum_addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(Arc::clone(&store)));
        let fabric = crate::wireguard::tests::fabric().await;
        assert!(state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .is_ok());

        let gateway_id = "gw-f2f4";
        let client_key = crate::wireguard_keys::generate(dir.path(), gateway_id).unwrap();
        let peer = crate::wireguard::tests::start_loopback_peer_forwarder(
            &client_key.public_key,
            axum_addr,
        )
        .await;
        peer_port_cell.set(peer.http_port).unwrap();

        let identity_origin = format!("http://id.p1.localtest.me:{}", peer.http_port);
        let proxy_apex = format!("http://localtest.me:{}", peer.http_port);
        let proxy_origin = format!(
            "http://alice--dddddddddddd.p1.localtest.me:{}",
            peer.http_port
        );

        let ingress = crate::config::WireguardIngress {
            id: "p1".into(),
            endpoint: peer.endpoint.clone(),
            public_key: peer.public_key.clone(),
            hosts: vec![crate::config::WireguardHost {
                name: "*.p1.localtest.me".into(),
                addresses: vec!["10.7.0.1".parse().unwrap()],
            }],
        };
        let mut gw_cfg: crate::config::Gateway = serde_json::from_value(serde_json::json!({
            "id": gateway_id,
            "url": identity_origin,
        }))
        .unwrap();
        gw_cfg.wireguard_public_key = Some(client_key.public_key.clone());
        gw_cfg.wireguard_enrolled_key = Some(client_key.public_key);
        gw_cfg.wireguard_key_file = Some(client_key.path.clone());
        gw_cfg.wireguard_enrollment = Some(crate::config::WireguardEnrollment {
            key_file: client_key.path,
            addresses: vec!["10.7.0.2/32".into()],
            allowed_ips: vec!["10.7.0.1/32".into()],
            persistent_keepalive: Some(5),
            ingresses: vec![ingress],
        });
        let prepared = crate::wireguard::prepare(&gw_cfg);
        gw_cfg.wireguard_protection = prepared.protection;
        {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            cfg.client_session_name = "iPhone-WG".into();
            cfg.gateways.push(gw_cfg);
            guard.save(&cfg).unwrap();
        }
        crate::wireguard::reconcile_saved(&state, gateway_id).unwrap();
        fabric.settled_gateway(gateway_id).await.unwrap();

        state.gateway_manager.seed_test_runtime(
            gateway_id,
            crate::devserver::GatewayDiscovery {
                kind: "chan-gateway".into(),
                api_version: 1,
                identity_origin: identity_origin.clone(),
                mobile_authorize_url: format!("{identity_origin}/mobile/authorize"),
                mobile_entry_url: format!("{identity_origin}/mobile/v1/devserver/entry"),
                mobile_roster_url: format!("{identity_origin}/mobile/v1/devservers"),
                devserver_proxy_origin: proxy_apex,
                devserver_proxy_host_depth: 2,
                wireguard: None,
            },
            vec![crate::gateway::RosterDevserver {
                owner_user_id,
                owner: "alice".into(),
                devserver_id: ds64.clone(),
                label: "wg-box".into(),
                online: true,
                shared: false,
                proxy_origin: None,
            }],
        );
        crate::auth::test_gateway_pats().lock().unwrap().insert(
            identity_origin.clone(),
            crate::auth::StoredPat {
                id: "pat-id-f2f4".into(),
                secret: "pat-f2f4".into(),
                label: "f2f4".into(),
                expires_at: String::new(),
            },
        );

        let library_home = tempfile::tempdir().unwrap();
        let library = chan_workspace::Library::open_at(library_home.path().join("library.toml"))
            .expect("open library");
        let embedded = crate::embedded::EmbeddedServer::for_tests(library).await;
        let notify = embedded.library_change_notify();
        embedded.install_devserver_feed(
            Arc::clone(&state.devserver_feed) as Arc<dyn chan_server::DevserverFeedSource>
        );
        let _ = state.embedded.set(embedded);

        let app = crate::runtime_capability::tests::mock_mobile_app();
        let main = tauri::WebviewWindowBuilder::new(
            &app,
            "main",
            tauri::WebviewUrl::External("http://127.0.0.1:8471/?t=boot".parse().unwrap()),
        )
        .build()
        .unwrap();

        let synth_id = crate::gateway::synthesized_row_id(gateway_id, "alice", &ds64);
        crate::devserver::with_test_wireguard_http(fabric.address(), async {
            crate::connect_devserver(app.handle().clone(), Arc::clone(&state), synth_id.clone())
                .await
                .expect("connect_devserver through WireGuard");
            let notified = notify.notified();
            mobile_open_devserver_with_app(
                app.handle(),
                &state,
                &synth_id,
                chan_server::WindowKind::Terminal,
                None,
                false,
            )
            .await
            .expect("mobile_open_devserver_with_app through WireGuard");
            tokio::time::timeout(std::time::Duration::from_secs(2), notified)
                .await
                .expect("refresh fires library_change_notify");
        })
        .await;

        assert!(peer.hits.load(Ordering::Relaxed) > 0);
        let recorded = calls.lock().unwrap().clone();
        for required in [
            "POST /mobile/v1/devserver/entry /",
            "POST /_chan/entry",
            "GET /api/library/workspaces",
            "POST /api/library/windows",
            "GET /api/library/windows",
            "GET /api/library/local-color",
        ] {
            assert!(
                recorded.iter().any(|c| c == required),
                "missing {required} in {recorded:?}"
            );
        }
        assert_eq!(entry_cookies_and_csrf.lock().unwrap().len(), 1);
        assert!(state
            .devservers
            .get(&synth_id)
            .unwrap()
            .gateway
            .as_ref()
            .unwrap()
            .access
            .is_some());
        assert!(state
            .devserver_feed
            .record_for_window_id("w-wg-minted")
            .is_some());

        let navigated = main.url().unwrap();
        assert_eq!(navigated.origin().ascii_serialization(), proxy_origin);
        assert!(!navigated.as_str().contains("entry-cred-secret"));
        let q = query_map(&navigated);
        assert_eq!(q.get("w").map(String::as_str), Some("w-wg-minted"));
        assert_eq!(q.get("kind").map(String::as_str), Some("terminal"));
        assert_eq!(q.get("lib").map(String::as_str), Some("lib-f2f4"));
        assert_eq!(q.get("pane").map(String::as_str), Some("#336699"));
        assert_eq!(q.get("client_name").map(String::as_str), Some("iPhone-WG"));
        let holder = q.get("h").expect("holder tag");
        assert_eq!(holder.len(), 32);
        assert!(holder
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));

        crate::auth::test_gateway_pats()
            .lock()
            .unwrap()
            .remove(&identity_origin);
        server_task.abort();
    }

    #[tokio::test]
    async fn resume_wireguard_multi_gateway_mixed_outcomes_unparks_healthy_and_resyncs_roster() {
        use base64::Engine;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let roster_hits = Arc::new(AtomicUsize::new(0));
        let roster_hits_r = Arc::clone(&roster_hits);
        let addr_cell = Arc::new(std::sync::OnceLock::<std::net::SocketAddr>::new());
        let addr_cell_r = Arc::clone(&addr_cell);

        let router = axum::Router::new()
            .route(
                "/.well-known/chan-gateway",
                axum::routing::get(move || {
                    let addr = *addr_cell_r.get().expect("addr set");
                    let origin = format!("http://{addr}");
                    async move {
                        axum::Json(serde_json::json!({
                            "kind": "chan-gateway",
                            "api_version": 1,
                            "identity_origin": origin,
                            "mobile_authorize_url": format!("{origin}/mobile/authorize"),
                            "mobile_entry_url": format!("{origin}/mobile/v1/devserver/entry"),
                            "mobile_roster_url": format!("{origin}/mobile/v1/devservers"),
                            "devserver_proxy_origin": "https://proxy.example.test",
                            "devserver_proxy_host_depth": 2,
                        }))
                    }
                }),
            )
            .route(
                "/mobile/v1/devservers",
                axum::routing::get(move || {
                    let hits = Arc::clone(&roster_hits_r);
                    async move {
                        hits.fetch_add(1, Ordering::Relaxed);
                        axum::Json(serde_json::json!({
                            "user_id": uuid::Uuid::from_u128(1),
                            "username": "alice",
                            "devservers": [],
                        }))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        addr_cell.set(addr).unwrap();
        let server_task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(Arc::clone(&store)));
        let fabric = crate::wireguard::tests::fabric().await;
        assert!(state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .is_ok());

        let healthy_conf = dir.path().join("healthy.conf");
        let failing_conf = dir.path().join("failing.conf");
        let priv_key = base64::engine::general_purpose::STANDARD.encode([4u8; 32]);
        let peer_pub = base64::engine::general_purpose::STANDARD.encode([5u8; 32]);
        for path in [&healthy_conf, &failing_conf] {
            std::fs::write(
                path,
                format!(
                    "[Interface]\nPrivateKey = {priv_key}\nAddress = 10.7.0.2/32\n[Peer]\nPublicKey = {peer_pub}\nEndpoint = 127.0.0.1:9\nAllowedIPs = 10.7.0.0/24\n"
                ),
            )
            .unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }

        let healthy_origin = format!("http://{addr}");
        let mut gw_failing: crate::config::Gateway = serde_json::from_value(serde_json::json!({
            "id": "gw-failing",
            "url": "https://failing.example.test",
            "enabled": true,
        }))
        .unwrap();
        gw_failing.wireguard = Some(failing_conf.clone());
        gw_failing.wireguard_hosts = vec![crate::config::WireguardHost {
            name: "*.p2.localtest.me".into(),
            addresses: vec!["10.7.0.1".parse().unwrap()],
        }];
        gw_failing.wireguard_protection = crate::wireguard::prepare(&gw_failing).protection;

        let mut gw_healthy: crate::config::Gateway = serde_json::from_value(serde_json::json!({
            "id": "gw-healthy",
            "url": healthy_origin,
            "enabled": true,
        }))
        .unwrap();
        gw_healthy.wireguard = Some(healthy_conf);
        gw_healthy.wireguard_hosts = vec![crate::config::WireguardHost {
            name: "*.p1.localtest.me".into(),
            addresses: vec!["10.7.0.1".parse().unwrap()],
        }];
        gw_healthy.wireguard_protection = crate::wireguard::prepare(&gw_healthy).protection;

        {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            // Place gw-failing first to confirm a failure does not skip gw-healthy.
            cfg.gateways.push(gw_failing);
            cfg.gateways.push(gw_healthy);
            guard.save(&cfg).unwrap();
        }

        crate::wireguard::reconcile_saved(&state, "gw-failing").unwrap();
        crate::wireguard::reconcile_saved(&state, "gw-healthy").unwrap();
        fabric.settled().await.unwrap();

        crate::auth::test_gateway_pats().lock().unwrap().insert(
            healthy_origin.clone(),
            crate::auth::StoredPat {
                id: "pat-resume".into(),
                secret: "secret-resume".into(),
                label: "resume".into(),
                expires_at: String::new(),
            },
        );
        let app = tauri::test::mock_app();
        app.manage(Arc::clone(&state));
        crate::gateway::connect_gateway(
            app.handle().clone(),
            Arc::clone(&state),
            "gw-healthy".into(),
            false,
        )
        .await
        .expect("connect gw-healthy to start roster poll");

        // Corrupt gw-failing's saved protection before foreground resume so reconcile_saved fails.
        {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            cfg.gateways
                .iter_mut()
                .find(|g| g.id == "gw-failing")
                .unwrap()
                .wireguard_protection
                .networks
                .push("not-a-cidr".into());
            guard.save(&cfg).unwrap();
        }

        let healthy_before = fabric.ingress_instances("gw-healthy");
        fabric
            .fail_refresh
            .store(true, std::sync::atomic::Ordering::Relaxed);
        fabric.suspend();
        crate::gateway::set_roster_poll_suspended(&state, true);
        let hits_before = roster_hits.load(Ordering::Relaxed);
        let ticket = fabric.resume_ticket();
        let held = fabric.hold_retirement_for_test("gw-failing");
        let first_owner = start_wireguard_recovery(app.handle(), &state, Some(ticket)).unwrap();
        let same_owner = start_wireguard_recovery(app.handle(), &state, Some(ticket)).unwrap();
        assert_eq!(first_owner.len(), 2);
        assert!(
            first_owner
                .iter()
                .zip(&same_owner)
                .all(|(a, b)| a.same_channel(b)),
            "one foreground generation must keep one worker per gateway"
        );
        assert_eq!(state.recovery_jobs.lock().unwrap().len(), 2);
        fabric.queue_proxy_probe_for_test(Ok(true));
        let app_for_resume = app.handle().clone();
        let state_for_resume = Arc::clone(&state);
        let resume = tokio::spawn(async move {
            complete_foreground_resume(&app_for_resume, &state_for_resume, Some(ticket)).await
        });
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
        while fabric
            .require_destination("gw-healthy", "https://box.p1.localtest.me:8080")
            .is_err()
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the blocked sibling delayed healthy gateway recovery"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while fabric.refresh_attempts.load(Ordering::Relaxed) == 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "foreground did not attempt an authenticated refresh"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(1), resume)
                .await
                .expect("the foreground barrier must not wait for the held gateway")
                .unwrap(),
            ResumeOutcome::Complete
        );
        held.cancel();
        assert_eq!(
            fabric.ingress_instances("gw-healthy"),
            healthy_before,
            "a failed refresh leaves the open ingress in place"
        );

        assert!(
            fabric
                .require_destination("gw-healthy", "https://box.p1.localtest.me:8080")
                .is_ok(),
            "healthy gateway must unpark even when sibling fails reconcile_saved"
        );
        assert_eq!(
            fabric
                .require_destination("gw-failing", "https://box.p2.localtest.me:8080")
                .unwrap_err(),
            "WireGuard: waiting for foreground recovery",
            "failing gateway must stay parked waiting for foreground recovery"
        );
        assert!(!state.gateway_manager.is_roster_poll_suspended());

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while roster_hits.load(Ordering::Relaxed) <= hits_before {
            assert!(
                tokio::time::Instant::now() < deadline,
                "foreground resume must trigger roster poll resync"
            );
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }

        crate::gateway::cascade_disconnect(
            app.handle(),
            &state,
            "gw-healthy",
            crate::gateway::CascadeReason::UserDisconnect,
        )
        .await;
        assert!(
            !state
                .recovery_jobs
                .lock()
                .unwrap()
                .contains_key("gw-healthy"),
            "disconnect must cancel its recovery worker"
        );
        suspend_mobile(app.handle()).unwrap();
        assert!(
            state.recovery_jobs.lock().unwrap().is_empty(),
            "backgrounding must cancel all remaining recovery workers"
        );
        crate::auth::test_gateway_pats()
            .lock()
            .unwrap()
            .remove(&healthy_origin);
        server_task.abort();
    }

    #[tokio::test]
    async fn resume_wireguard_cancels_when_interleaved_suspend_supersedes_ticket() {
        use base64::Engine;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(Arc::clone(&store)));
        let fabric = crate::wireguard::tests::fabric().await;
        assert!(state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .is_ok());

        let conf = dir.path().join("gw.conf");
        let priv_key = base64::engine::general_purpose::STANDARD.encode([6u8; 32]);
        let peer_pub = base64::engine::general_purpose::STANDARD.encode([7u8; 32]);
        std::fs::write(
            &conf,
            format!(
                "[Interface]\nPrivateKey = {priv_key}\nAddress = 10.7.0.2/32\n[Peer]\nPublicKey = {peer_pub}\nEndpoint = 127.0.0.1:9\nAllowedIPs = 10.7.0.0/24\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&conf, std::fs::Permissions::from_mode(0o600)).unwrap();

        let mut gw: crate::config::Gateway = serde_json::from_value(serde_json::json!({
            "id": "gw-cancel",
            "url": "https://cancel.example.test",
            "enabled": true,
        }))
        .unwrap();
        gw.wireguard = Some(conf);
        gw.wireguard_hosts = vec![crate::config::WireguardHost {
            name: "*.p1.localtest.me".into(),
            addresses: vec!["10.7.0.1".parse().unwrap()],
        }];
        gw.wireguard_protection = crate::wireguard::prepare(&gw).protection;
        {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            cfg.gateways.push(gw);
            guard.save(&cfg).unwrap();
        }
        crate::wireguard::reconcile_saved(&state, "gw-cancel").unwrap();
        fabric.settled().await.unwrap();

        fabric.suspend();
        crate::gateway::set_roster_poll_suspended(&state, true);
        let stale_ticket = fabric.resume_ticket();
        // Interleaved suspend moves the lifecycle epoch past stale_ticket.
        fabric.suspend();

        let app = tauri::test::mock_app();
        let err = start_wireguard_recovery(app.handle(), &state, Some(stale_ticket))
            .expect_err("interleaved suspend must cancel recovery before scheduling");
        assert!(err.contains("superseded"), "{err}");

        complete_foreground_resume(app.handle(), &state, Some(stale_ticket)).await;
        assert!(
            state.gateway_manager.is_roster_poll_suspended(),
            "superseded foreground resume must leave roster polls suspended"
        );
        assert_eq!(
            fabric
                .require_destination("gw-cancel", "https://box.p1.localtest.me:8080")
                .unwrap_err(),
            "WireGuard: waiting for foreground recovery"
        );
    }

    #[tokio::test]
    async fn complete_foreground_resume_parked_gateway_recovers_on_reconcile_and_after_deny() {
        use base64::Engine;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(Arc::clone(&store)));
        let fabric = crate::wireguard::tests::fabric().await;
        assert!(state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .is_ok());

        let repair_conf = dir.path().join("repair.conf");
        let deny_conf = dir.path().join("deny.conf");
        let priv_key = base64::engine::general_purpose::STANDARD.encode([8u8; 32]);
        let peer_pub = base64::engine::general_purpose::STANDARD.encode([9u8; 32]);
        for path in [&repair_conf, &deny_conf] {
            std::fs::write(
                path,
                format!(
                    "[Interface]\nPrivateKey = {priv_key}\nAddress = 10.7.0.2/32\n[Peer]\nPublicKey = {peer_pub}\nEndpoint = 127.0.0.1:9\nAllowedIPs = 10.7.0.0/24\n"
                ),
            )
            .unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }

        let mut gw_repair: crate::config::Gateway = serde_json::from_value(serde_json::json!({
            "id": "gw-repair",
            "url": "https://repair.example.test",
            "enabled": true,
        }))
        .unwrap();
        gw_repair.wireguard = Some(repair_conf);
        gw_repair.wireguard_hosts = vec![crate::config::WireguardHost {
            name: "*.p1.localtest.me".into(),
            addresses: vec!["10.7.0.1".parse().unwrap()],
        }];
        let valid_repair_protection = crate::wireguard::prepare(&gw_repair).protection;
        gw_repair.wireguard_protection = valid_repair_protection.clone();

        let mut gw_deny: crate::config::Gateway = serde_json::from_value(serde_json::json!({
            "id": "gw-deny",
            "url": "https://deny.example.test",
            "enabled": true,
        }))
        .unwrap();
        gw_deny.wireguard = Some(deny_conf);
        gw_deny.wireguard_hosts = vec![crate::config::WireguardHost {
            name: "*.p2.localtest.me".into(),
            addresses: vec!["10.7.0.1".parse().unwrap()],
        }];
        let valid_deny_protection = crate::wireguard::prepare(&gw_deny).protection;
        gw_deny.wireguard_protection = valid_deny_protection.clone();

        {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            cfg.gateways.push(gw_repair);
            cfg.gateways.push(gw_deny);
            guard.save(&cfg).unwrap();
        }

        crate::wireguard::reconcile_saved(&state, "gw-repair").unwrap();
        crate::wireguard::reconcile_saved(&state, "gw-deny").unwrap();
        fabric.settled().await.unwrap();

        // Corrupt both gateways' saved protection so foreground reconcile_saved fails transiently.
        {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            for gw in &mut cfg.gateways {
                gw.wireguard_protection.networks.push("not-a-cidr".into());
            }
            guard.save(&cfg).unwrap();
        }

        fabric.suspend();
        // While globally suspended (lifecycle & 1 != 0), deny and reconcile must keep rows parked.
        fabric.deny("gw-deny").unwrap();
        assert_eq!(
            fabric
                .require_destination("gw-deny", "https://box.p2.localtest.me:8080")
                .unwrap_err(),
            "WireGuard: waiting for foreground recovery"
        );

        let ticket = fabric.resume_ticket();
        let app = tauri::test::mock_app();
        complete_foreground_resume(app.handle(), &state, Some(ticket)).await;
        assert_eq!(fabric.resume_ticket() & 1, 0);
        for (gw_id, origin) in [
            ("gw-repair", "https://box.p1.localtest.me:8080"),
            ("gw-deny", "https://box.p2.localtest.me:8080"),
        ] {
            assert_eq!(
                fabric.require_destination(gw_id, origin).unwrap_err(),
                "WireGuard: waiting for foreground recovery",
                "{gw_id} should be parked after failed foreground reconcile_saved"
            );
        }

        // Repair saved protection for both gateways.
        {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            cfg.gateways
                .iter_mut()
                .find(|g| g.id == "gw-repair")
                .unwrap()
                .wireguard_protection = valid_repair_protection;
            cfg.gateways
                .iter_mut()
                .find(|g| g.id == "gw-deny")
                .unwrap()
                .wireguard_protection = valid_deny_protection;
            guard.save(&cfg).unwrap();
        }

        // The failed foreground attempt owns a retry after the saved config is repaired.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        while fabric
            .require_destination("gw-repair", "https://box.p1.localtest.me:8080")
            .is_err()
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "failed foreground recovery was not retried"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        fabric
            .require_destination("gw-repair", "https://box.p1.localtest.me:8080")
            .expect("repaired gateway must unpark on its retry");

        // Path 2: fabric.deny clears row.suspended when not globally suspended, and subsequent
        // reconcile_saved unparks gw-deny cleanly.
        fabric.deny("gw-deny").unwrap();
        fabric.settled_gateway("gw-deny").await.unwrap();
        assert_eq!(
            fabric
                .require_destination("gw-deny", "https://box.p2.localtest.me:8080")
                .unwrap_err(),
            "WireGuard: disconnected"
        );
        crate::wireguard::reconcile_saved(&state, "gw-deny").unwrap();
        fabric.settled_gateway("gw-deny").await.unwrap();
        fabric
            .require_destination("gw-deny", "https://box.p2.localtest.me:8080")
            .expect("denied then reconciled gateway must unpark");
    }
}
