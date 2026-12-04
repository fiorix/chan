//! Shared mobile runtime for the iOS and Android app crates.
//!
//! This crate owns the single-WebView loopback launcher, gateway and devserver flows, WireGuard transport, OAuth settlement, and IPC. Platform crates supply their Tauri context, ACL resources, and native adapters.

// Test-only fixtures cover cross-module behavior and leave some helpers unused.
#![cfg_attr(test, allow(dead_code))]

pub(crate) mod auth;
mod boot;
pub(crate) mod config;
pub(crate) mod connection_health;
pub(crate) mod devserver;
#[cfg(any(target_os = "ios", test))]
pub(crate) mod downloads;
pub(crate) mod embedded;
mod external_open;
pub(crate) mod gateway;
pub mod ios_proxy_floor;

pub(crate) mod last_window;
pub(crate) mod mobile_auth;
pub(crate) mod native_transfer;
mod platform;
pub(crate) mod revtunnel;
pub mod runtime_capability;
pub(crate) mod serve;
pub(crate) mod state;
pub(crate) mod terminal_opacity;
#[cfg(feature = "diagnostic-log")]
pub(crate) mod timing;
pub(crate) mod webview_cache;
pub(crate) mod window_feed;
pub(crate) mod window_ops;
pub(crate) mod wireguard;
pub(crate) mod wireguard_keys;

pub use auth::StoredPat;
pub use auth::{
    constant_time_state_equal, mobile_pat_label, pkce_s256_challenge, signin_attempt_is_current,
};
pub use boot::run;
pub use gateway::GatewayAttempt;
pub use mobile_auth::{
    complete_mobile_foreground_resume, foreground_resume_ticket, mobile_callback_action,
    mobile_callback_query, settle_mobile_outcome, suspend_mobile, MobileAuthOutcome,
    MobileCallbackAction, ResumeOutcome, ResumeTicket, MOBILE_CALLBACK_SCHEME, MOBILE_REDIRECT_URI,
};
pub use platform::MobilePlatform;
pub(crate) use state::{AppState, DevserverFeed};
pub use wireguard::AccessGuard;

/// Lock native cookie writes for one origin when no WireGuard guard applies.
/// The caller owns the guard until the native completion callback finishes.
pub fn cookie_writer_for_origin<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    origin: &str,
) -> Result<tokio::sync::OwnedMutexGuard<()>, String> {
    let state = app
        .try_state::<Arc<AppState>>()
        .ok_or("gateway cookie state is unavailable")?;
    state.cookie_writer(origin)
}

use std::sync::Arc;

use tauri::Manager;

/// Fallback build identifier when no native platform is installed. Platform
/// crates stamp and log their own identifier; the version alone cannot
/// distinguish a pre-release build from the preceding release bundle.
pub(crate) const CHAN_IOS_BUILD_ID: &str = match option_env!("CHAN_IOS_BUILD_ID") {
    Some(id) => id,
    None => "unknown",
};

/// Error marker for native access that requires an explicit trust grant.
pub(crate) const NATIVE_TRUST_REQUIRED: &str = "native_trust_required";

/// Process-wide tracing: `CHAN_LOG` wins, else warnings everywhere and info
/// from the shared and platform crates, to stderr (the platform console).
fn default_log_filter() -> tracing_subscriber::EnvFilter {
    #[cfg(feature = "diagnostic-log")]
    return tracing_subscriber::EnvFilter::new(
        "warn,chan_mobile=info,app=info,chan_android=info,chan_wireguard::proxy=info,chan_wireguard::wake=info",
    );
    #[cfg(not(feature = "diagnostic-log"))]
    tracing_subscriber::EnvFilter::new("warn,chan_mobile=info,app=info,chan_android=info")
}

pub(crate) fn init_tracing() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("CHAN_LOG")
                .unwrap_or_else(|_| default_log_filter()),
        )
        .with_writer(std::io::stderr)
        .init();
}

const TMUX_NEW_WINDOW_DISPATCH_JS: &str =
    "window.dispatchEvent(new CustomEvent('chan:command', { detail: { name: 'app.tmux.newWindow' } }));";

/// The one IPC command table for the single webview. The ACL in
/// `capabilities/` and [`runtime_capability`] grants exactly these names
/// to `"main"` on the origins that may call them; keep them in step.
pub(crate) fn app_invoke_handler(
) -> impl Fn(tauri::ipc::Invoke<tauri::Wry>) -> bool + Send + Sync + 'static {
    tauri::generate_handler![
        // The app's terminal background opacity: a page reads it at load
        // and the Settings slider writes it; later changes reach the
        // webview as the terminal_opacity::EVENT event.
        terminal_opacity::terminal_background_opacity,
        terminal_opacity::set_terminal_background_opacity,
        // Back to Computers on the single-webview build: re-navigates
        // to the loopback launcher URL.
        mobile_auth::mobile_back_to_computers,
        mobile_auth::mobile_recover_connection,
        reload_window,
        // The gateway CSRF token a tenant page presents on its
        // management calls.
        devserver::gateway_csrf_token,
        // Single-webview workspace-app commands.
        native_vocabulary,
        open_external_url,
        close_window_refusal,
        request_close_window,
        focus_library_window,
        create_library_window,
        open_new_window,
        toggle_launcher_panel,
        show_computers_for_window,
        reconnect_devserver_for_window,
        abandon_devserver_for_window,
        // Loopback-only delivery trigger for pending Computers card focus.
        mobile_deliver_pending_show_card,
        // `cs tunnel`: a listener on the phone's loopback, the page's list
        // of its devserver's tunnels, and the native view one opens in.
        revtunnel::open_reverse_tunnel,
        revtunnel::list_reverse_tunnels,
        revtunnel::open_reverse_tunnel_view,
    ]
}

/// Same page ignoring query and fragment, so a launcher showing its bearer
/// token still reads as home.
pub(crate) fn same_page(left: &url::Url, right: &url::Url) -> bool {
    left.scheme() == right.scheme()
        && left.host_str() == right.host_str()
        && left.port() == right.port()
        && left.path() == right.path()
}

/// Reload through the native WebView so a stalled page need not fetch its
/// own reload script before the request reaches the repaired listener.
#[tauri::command]
async fn reload_window<R: tauri::Runtime>(
    window: tauri::WebviewWindow<R>,
    state: tauri::State<'_, Arc<AppState>>,
    token_stored: Option<bool>,
) -> Result<(), String> {
    let _ = token_stored;
    reload_window_impl(&window, state.inner()).await
}

async fn reload_window_impl<R: tauri::Runtime>(
    window: &tauri::WebviewWindow<R>,
    state: &AppState,
) -> Result<(), String> {
    if window.label() != "main" {
        return Err("mobile reload requires the main window".into());
    }
    let current = window
        .url()
        .map_err(|error| format!("reading window URL: {error}"))?;
    {
        let last = state.last_reload.lock().unwrap();
        if last.as_ref().is_some_and(|(url, at)| {
            same_page(url, &current) && at.elapsed() < std::time::Duration::from_secs(2)
        }) {
            return Err("mobile reload was requested too recently".into());
        }
    }
    let launcher = is_loopback_launcher_page(state, &current);
    if launcher {
        ensure_computers_listener(window, state).await?;
    }
    let mut last = state.last_reload.lock().unwrap();
    if last.as_ref().is_some_and(|(url, at)| {
        same_page(url, &current) && at.elapsed() < std::time::Duration::from_secs(2)
    }) {
        return Err("mobile reload was requested too recently".into());
    }
    let target = if launcher {
        mobile_auth::mobile_launcher_url(state)?
    } else {
        current.clone()
    };
    navigate_main(window, state, target.clone())
        .map_err(|error| format!("reloading window: {error}"))?;
    *state.main_url.lock().unwrap() = Some(target);
    *last = Some((current, std::time::Instant::now()));
    Ok(())
}

/// Return the main WebView to the local launcher for a platform Back gesture.
/// Safe to call from Android's Java UI thread: the current URL comes from
/// process state, never from the WebView's blocking URL getter.
pub fn back_to_computers<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    let Some(window) = app.get_webview_window("main") else {
        tracing::warn!("back gesture with no main window");
        return;
    };
    let state = app.state::<Arc<AppState>>();
    if !state
        .listeners_proved
        .load(std::sync::atomic::Ordering::Acquire)
    {
        show_computers_unavailable(&window, &state);
        mobile_auth::schedule_listener_recovery(app);
        return;
    }
    let home = match mobile_auth::mobile_launcher_url(&state) {
        Ok(url) => url,
        Err(error) => {
            tracing::warn!(%error, "back gesture with no local library");
            return;
        }
    };
    match state.main_url.lock().unwrap().as_ref() {
        Some(current) if same_page(current, &home) => return,
        _ => {}
    }
    if let Err(error) = mobile_auth::navigate_main_to_launcher(&window, state.inner()) {
        tracing::warn!(%error, "back-to-Computers navigation failed");
    }
}

/// Whether the recorded main URL names this process's local launcher.
/// Missing state, window, or recorded URL is an error so a platform Back
/// handler never mistakes a failed lookup for a reason to background the app.
/// This may run synchronously on Android's Java UI thread: it only takes a
/// short state lock and never asks the WebView event loop for its URL.
pub fn main_is_launcher<R: tauri::Runtime>(app: &tauri::AppHandle<R>) -> Result<bool, String> {
    let state = app
        .try_state::<Arc<AppState>>()
        .ok_or("mobile platform state is unavailable")?;
    app.get_webview_window("main")
        .ok_or("main WebView is unavailable")?;
    recorded_main_is_launcher(&state)
}

/// Whether the page `"main"` was last sent to, or last finished loading, is
/// the loopback launcher. A launcher that is still loading counts: its
/// listeners may not be up yet (see [`notify_launcher`]).
fn recorded_main_is_launcher(state: &AppState) -> Result<bool, String> {
    let current = state
        .main_url
        .lock()
        .unwrap()
        .clone()
        .ok_or("main WebView URL is unavailable")?;
    let home = mobile_auth::mobile_launcher_url(state)?;
    Ok(same_page(&current, &home))
}

/// Navigate `"main"` from native code. The page it shows stops counting as
/// current at once, before the next page's load starts, so a launcher that
/// is being replaced is not taken for a listening one. A navigation that left
/// a listening launcher, or that follows one with no load started between,
/// is watched for a failure before it commits.
pub(crate) fn navigate_main<R: tauri::Runtime>(
    window: &tauri::WebviewWindow<R>,
    state: &AppState,
    url: url::Url,
) -> tauri::Result<()> {
    let leaving = state
        .main_page_generation
        .load(std::sync::atomic::Ordering::Acquire);
    let left_launcher = *state.launcher_listening.lock().unwrap() == Some(leaving)
        || *state.launcher_left_at.lock().unwrap() == Some(leaving);
    let generation = state
        .main_page_generation
        .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
        + 1;
    if left_launcher {
        *state.launcher_left_at.lock().unwrap() = Some(generation);
    }
    window.navigate(url)?;
    // Only WebKit leaves a failed navigation unreported, and it reports the
    // URL being loaded while the navigation is pending.
    if left_launcher && cfg!(any(target_os = "ios", test)) {
        watch_uncommitted_navigation(window, state, generation);
    }
    Ok(())
}

/// How often, and how many times, a native navigation that left a listening
/// launcher is checked for a failure before it committed: every 2 s for
/// 150 s. WebKit's 60 s timeout counts idle time, so a CONNECT that answers
/// near its own 30 s bound before a silent server fails at about 90 s; the
/// watch outlasts that with room. Tests check every few milliseconds, so
/// they check more times.
#[cfg_attr(test, allow(dead_code))]
const UNCOMMITTED_CHECK_EVERY: std::time::Duration = std::time::Duration::from_secs(2);
const UNCOMMITTED_CHECKS: u32 = if cfg!(test) { 2_000 } else { 75 };

/// Watch a native navigation that left a listening launcher. On iOS a load
/// that fails before it commits reports nothing to wry: the launcher stays
/// on screen but counts as replaced, so it would hear none of its events
/// until it reloads. [`reprove_uncommitted`] proves it again.
fn watch_uncommitted_navigation<R: tauri::Runtime>(
    window: &tauri::WebviewWindow<R>,
    state: &AppState,
    generation: u64,
) {
    #[cfg(test)]
    let Some(every) = *state.uncommitted_check_every_for_test.lock().unwrap() else {
        return;
    };
    #[cfg(not(test))]
    let every = {
        let _ = state;
        UNCOMMITTED_CHECK_EVERY
    };
    let window = window.clone();
    tauri::async_runtime::spawn(async move {
        for _ in 0..UNCOMMITTED_CHECKS {
            tokio::time::sleep(every).await;
            let Some(state) = window.try_state::<Arc<AppState>>() else {
                return;
            };
            if !reprove_uncommitted(&window, &state, generation) {
                return;
            }
        }
    });
}

/// Prove again the launcher a native navigation left, once that navigation
/// has failed before it committed: no load has started since its dispatch
/// (the page generation is still `generation`), and the WebView reports the
/// launcher's URL again, as WebKit does once a provisional load fails
/// (while it is pending, WebKit reports the URL being loaded). The document
/// is then still the launcher the navigation left, so its delivery script
/// runs there and proves it at `generation`. Returns whether to check again.
fn reprove_uncommitted<R: tauri::Runtime>(
    window: &tauri::WebviewWindow<R>,
    state: &AppState,
    generation: u64,
) -> bool {
    if state
        .main_page_generation
        .load(std::sync::atomic::Ordering::Acquire)
        != generation
    {
        return false;
    }
    let (Ok(home), Ok(current)) = (mobile_auth::mobile_launcher_url(state), window.url()) else {
        return true;
    };
    if !same_page(&current, &home) {
        return true;
    }
    #[cfg(test)]
    state.delivery_evals.lock().unwrap().push(generation);
    if let Err(error) = window.eval(launcher_delivery_script(generation)) {
        tracing::warn!(%error, "proving the launcher again failed");
    }
    false
}

/// The launcher's delivery script for page generation `generation`. It waits
/// for a FIFO-ordered event listen on the launcher so App.svelte's onMount
/// listeners (the notice listener, then the card listener) are active in
/// EventManager before it asks for the pending notices and card.
fn launcher_delivery_script(generation: u64) -> String {
    format!(
        r#"(function(){{
  var generation={generation};
  var deliver=function(){{
    var api=window.__TAURI__;
    var invoke=(api&&((api.core&&api.core.invoke)||api.invoke))||(window.__TAURI_INTERNALS__&&window.__TAURI_INTERNALS__.invoke);
    var listen=api&&api.event&&api.event.listen;
    if(!invoke)return;
    var ask=function(){{return invoke("mobile_deliver_pending_show_card",{{generation:generation}});}};
    if(listen){{
      listen("launcher-show-devserver-card",function(){{}}).then(function(u){{
        if(typeof u==="function")u();
        return ask();
      }},ask);
    }}else{{
      ask();
    }}
  }};
  if(document.readyState==="complete"){{deliver();}}
  else{{window.addEventListener("load",deliver,{{once:true}});}}
}})();"#
    )
}

/// Run the page hooks of `"main"`, for every page-load event boot hears: a
/// load's start retires the page it replaces, and a finished load tells the
/// platform the WebView is ready, records its URL and, on the launcher,
/// schedules the delivery that proves its listener and hands it what waited.
/// A load that finishes after a native navigation's dispatch and before the
/// next load starts is the outgoing page's, and gets no delivery.
pub(crate) fn on_main_page_load<R: tauri::Runtime>(
    webview: &tauri::Webview<R>,
    event: tauri::webview::PageLoadEvent,
    url: &url::Url,
) {
    if webview.label() != "main" {
        return;
    }
    let Some(state) = webview.try_state::<Arc<AppState>>() else {
        return;
    };
    if matches!(event, tauri::webview::PageLoadEvent::Started) {
        let started = state
            .main_page_generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
            + 1;
        state
            .main_started_generation
            .store(started, std::sync::atomic::Ordering::Release);
        return;
    }
    #[cfg(feature = "diagnostic-log")]
    let _timing = crate::timing::Span::new("webview.page_load.callback");
    if let Ok(platform) = state.platform() {
        platform.on_main_webview_ready();
    }
    *state.main_url.lock().unwrap() = Some(url.clone());
    let Ok(home) = mobile_auth::mobile_launcher_url(&state) else {
        return;
    };
    if !same_page(url, &home) {
        return;
    }
    let generation = state
        .main_page_generation
        .load(std::sync::atomic::Ordering::Acquire);
    if generation
        != state
            .main_started_generation
            .load(std::sync::atomic::Ordering::Acquire)
    {
        return;
    }
    #[cfg(test)]
    state.delivery_evals.lock().unwrap().push(generation);
    if let Err(error) = webview.eval(launcher_delivery_script(generation)) {
        tracing::warn!(%error, "scheduling the launcher's delivery failed");
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct NativeVocabulary {
    pub(crate) version: String,
    pub(crate) build: String,
    pub(crate) commands: Vec<String>,
}

pub(crate) fn native_vocabulary_for<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> NativeVocabulary {
    NativeVocabulary {
        version: app.package_info().version.to_string(),
        build: crate::platform::global()
            .map(|platform| platform.build_id())
            .unwrap_or(CHAN_IOS_BUILD_ID)
            .to_string(),
        commands: runtime_capability::GATEWAY_WINDOW_COMMANDS
            .iter()
            .map(|cmd| (*cmd).to_string())
            .collect(),
    }
}

#[tauri::command]
async fn native_vocabulary(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    first_paint_ms: Option<u32>,
) -> NativeVocabulary {
    #[cfg(feature = "diagnostic-log")]
    if let Some(navigation_ms) = first_paint_ms {
        if window.label() == "main"
            && app.try_state::<Arc<AppState>>().is_some_and(|state| {
                window
                    .url()
                    .is_ok_and(|url| is_loopback_launcher_page(state.inner(), &url))
            })
        {
            tracing::info!(
                target: "chan_mobile::timing",
                stage = "launcher.first_paint",
                navigation_ms,
                thread = ?std::thread::current().id(),
                "mobile timing"
            );
        }
    }
    #[cfg(not(feature = "diagnostic-log"))]
    let _ = (window, first_paint_ms);
    native_vocabulary_for(&app)
}

#[tauri::command]
async fn open_external_url(app: tauri::AppHandle, url: String) -> Result<(), String> {
    external_open::open(&app, &url)
}

async fn devserver_workspace_path(
    conn: &devserver::DevserverConn,
    workspace_id: Option<String>,
) -> Result<String, String> {
    let workspace_id =
        workspace_id.ok_or_else(|| "a workspace window needs a workspace id".to_string())?;
    let wanted = workspace_id.trim_start_matches('/');
    devserver::fetch_workspaces(conn)
        .await?
        .into_iter()
        .find(|row| row.prefix.trim_start_matches('/') == wanted)
        .map(|row| row.path)
        .ok_or_else(|| format!("no workspace {wanted} on this devserver"))
}

fn is_loopback_launcher_page(state: &AppState, current: &url::Url) -> bool {
    mobile_auth::mobile_launcher_url(state).is_ok_and(|home| same_page(current, &home))
}

fn resolve_devserver_id_for_window(state: &AppState, current: &url::Url) -> Option<String> {
    if is_loopback_launcher_page(state, current) {
        return None;
    }
    let exact_origin = current.origin().ascii_serialization();
    if let Some((id, _)) = state.devservers.entry_for_origin(&exact_origin) {
        return Some(id);
    }
    if let Some(lib_id) = current
        .query_pairs()
        .find(|(k, _)| k == "lib")
        .map(|(_, v)| v.into_owned())
        .filter(|lib| lib.starts_with("lib-"))
    {
        if let Some(id) = state.devserver_feed.devserver_id_for_library(&lib_id) {
            return Some(id);
        }
    }
    state
        .last_remote_origin
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|(origin, id)| (origin == &exact_origin).then(|| id.clone()))
}

fn is_remote_devserver_page(state: &AppState, current: &url::Url) -> bool {
    if is_loopback_launcher_page(state, current) {
        return false;
    }
    let exact_origin = current.origin().ascii_serialization();
    state.devservers.entry_for_origin(&exact_origin).is_some()
        || current
            .query_pairs()
            .any(|(k, v)| k == "lib" && v.starts_with("lib-"))
        || state
            .last_remote_origin
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|(origin, _)| origin == &exact_origin)
}

pub(crate) async fn focus_library_window_impl<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<AppState>,
    window: &tauri::WebviewWindow<R>,
    window_id: String,
) -> Result<(), String> {
    if window_id.is_empty() || window_id.contains("::") {
        return Err(format!("invalid window id {window_id:?}"));
    }
    let current = window
        .url()
        .map_err(|e| format!("reading window URL: {e}"))?;
    let exact_origin = current.origin().ascii_serialization();
    let (id, conn) = state
        .devservers
        .entry_for_origin(&exact_origin)
        .ok_or_else(|| "window does not belong to a connected devserver".to_string())?;
    let record = match state.devserver_feed.record_for_window_id(&window_id) {
        Some((owner_id, record)) if owner_id == id => record,
        _ => devserver::fetch_library_windows(&id, &conn)
            .await?
            .into_iter()
            .find(|r| r.window_id == window_id)
            .ok_or_else(|| format!("window {window_id} was not found"))?,
    };
    let already_open = current
        .query_pairs()
        .any(|(k, v)| k == "w" && v == window_id);
    if already_open {
        if record.hidden {
            devserver::set_window_visibility(&conn, &record.window_id, false).await?;
            if let Err(error) = refresh_devserver_windows(state, &id, &conn).await {
                tracing::warn!(devserver = %id, %error, "refreshing devserver windows after focus unhide failed");
            }
        }
        return Ok(());
    }
    mobile_auth::mobile_open_existing_window_with_app(app, state, &id, &record).await
}

#[tauri::command]
async fn focus_library_window(
    app: tauri::AppHandle,
    state: tauri::State<'_, Arc<AppState>>,
    window: tauri::WebviewWindow,
    window_id: String,
) -> Result<(), String> {
    focus_library_window_impl(&app, state.inner(), &window, window_id).await
}

pub(crate) async fn create_library_window_impl<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<AppState>,
    window: &tauri::WebviewWindow<R>,
    kind: chan_server::WindowKind,
    workspace_id: Option<String>,
) -> Result<(), String> {
    let current = window
        .url()
        .map_err(|e| format!("reading window URL: {e}"))?;
    let exact_origin = current.origin().ascii_serialization();
    let (id, conn) = state
        .devservers
        .entry_for_origin(&exact_origin)
        .ok_or_else(|| "window does not belong to a connected devserver".to_string())?;
    let workspace_path = match kind {
        chan_server::WindowKind::Terminal => None,
        chan_server::WindowKind::Workspace => {
            Some(devserver_workspace_path(&conn, workspace_id).await?)
        }
    };
    mobile_auth::mobile_open_devserver_with_app(app, state, &id, kind, workspace_path, false).await
}

#[tauri::command]
async fn create_library_window(
    app: tauri::AppHandle,
    state: tauri::State<'_, Arc<AppState>>,
    window: tauri::WebviewWindow,
    kind: chan_server::WindowKind,
    workspace_id: Option<String>,
) -> Result<(), String> {
    create_library_window_impl(&app, state.inner(), &window, kind, workspace_id).await
}

pub(crate) async fn open_new_window_impl<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<AppState>,
    window: &tauri::WebviewWindow<R>,
) -> Result<(), String> {
    let current = window
        .url()
        .map_err(|e| format!("reading window URL: {e}"))?;
    let exact_origin = current.origin().ascii_serialization();
    let (id, conn) = state
        .devservers
        .entry_for_origin(&exact_origin)
        .ok_or_else(|| "window does not belong to a connected devserver".to_string())?;
    let active_window_id = current
        .query_pairs()
        .find(|(k, _)| k == "w")
        .map(|(_, v)| v.into_owned());
    let record = if let Some(wid) = active_window_id.as_deref() {
        match state.devserver_feed.record_for_window_id(wid) {
            Some((owner_id, record)) if owner_id == id => Some(record),
            _ => devserver::fetch_library_windows(&id, &conn)
                .await
                .ok()
                .and_then(|windows| windows.into_iter().find(|r| r.window_id == wid)),
        }
    } else {
        None
    };
    if let Some(r) = &record {
        if r.tmux.as_ref().is_some_and(|mark| !mark.control) {
            return window
                .eval(TMUX_NEW_WINDOW_DISPATCH_JS)
                .map_err(|e| format!("asking the tmux window for a new window: {e}"));
        }
    }
    let (kind, workspace_path) = match record {
        Some(r) => {
            let workspace_path = match r.kind {
                chan_server::WindowKind::Terminal => None,
                chan_server::WindowKind::Workspace => r.workspace_path,
            };
            (r.kind, workspace_path)
        }
        None => (chan_server::WindowKind::Terminal, None),
    };
    mobile_auth::mobile_open_devserver_with_app(app, state, &id, kind, workspace_path, false).await
}

#[tauri::command]
async fn open_new_window(
    app: tauri::AppHandle,
    state: tauri::State<'_, Arc<AppState>>,
    window: tauri::WebviewWindow,
) -> Result<(), String> {
    open_new_window_impl(&app, state.inner(), &window).await
}

pub(crate) fn toggle_launcher_panel_impl<R: tauri::Runtime>(
    window: &tauri::WebviewWindow<R>,
    state: &AppState,
) -> Result<(), String> {
    let home = mobile_auth::mobile_launcher_url(state)?;
    if window.url().is_ok_and(|current| same_page(&current, &home)) {
        return Ok(());
    }
    mobile_auth::navigate_main_to_launcher(window, state)
}

#[tauri::command]
fn toggle_launcher_panel(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Arc<AppState>>,
) -> Result<(), String> {
    toggle_launcher_panel_impl(&window, state.inner())
}

#[tauri::command]
fn close_window_refusal() -> Option<String> {
    None
}

pub(crate) async fn request_close_window_impl<R: tauri::Runtime>(
    window: &tauri::WebviewWindow<R>,
    state: &Arc<AppState>,
) -> Result<(), String> {
    let current = {
        #[cfg(feature = "diagnostic-log")]
        let _timing = timing::Span::new("close.webview_url");
        window
            .url()
            .map_err(|e| format!("reading window URL: {e}"))?
    };
    if is_loopback_launcher_page(state, &current) {
        return Ok(());
    }
    state
        .navigation_epoch
        .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    let window_id = current
        .query_pairs()
        .find(|(k, _)| k == "w")
        .map(|(_, v)| v.into_owned())
        .filter(|id| !id.is_empty());
    let exact_origin = current.origin().ascii_serialization();
    let devserver = state.devservers.entry_for_origin(&exact_origin);
    if let (Some((id, conn)), Some(wid)) = (devserver, window_id.as_deref()) {
        if state
            .devserver_feed
            .record_for_window_id(wid)
            .is_some_and(|(owner, _)| owner == id)
        {
            let discarded = {
                #[cfg(feature = "diagnostic-log")]
                let _timing = timing::Span::new("close.remote_discard");
                devserver::discard_library_window(&conn, wid).await
            };
            match discarded {
                Ok(()) => {
                    let refreshed = {
                        #[cfg(feature = "diagnostic-log")]
                        let _timing = timing::Span::new("close.remote_refresh");
                        refresh_devserver_windows(state, &id, &conn).await
                    };
                    if let Err(error) = refreshed {
                        tracing::warn!(
                            devserver = %id,
                            %error,
                            "refreshing devserver windows after close failed"
                        );
                    }
                }
                Err(error) => {
                    tracing::warn!(
                        devserver = %id,
                        window = %wid,
                        %error,
                        "discarding remote window on close failed"
                    );
                }
            }
        }
    }
    let already_launcher = {
        #[cfg(feature = "diagnostic-log")]
        let _timing = timing::Span::new("close.webview_url_after_discard");
        window
            .url()
            .is_ok_and(|u| is_loopback_launcher_page(state, &u))
    };
    if already_launcher {
        return Ok(());
    }
    mobile_auth::navigate_main_to_launcher(window, state)
}

#[tauri::command]
async fn request_close_window(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Arc<AppState>>,
) -> Result<(), String> {
    #[cfg(feature = "diagnostic-log")]
    let _timing = timing::Span::new("close.ipc");
    request_close_window_impl(&window, state.inner()).await
}

async fn ensure_computers_listener<R: tauri::Runtime>(
    window: &tauri::WebviewWindow<R>,
    state: &AppState,
) -> Result<(), String> {
    if let Err(error) = mobile_auth::restart_listeners(window.app_handle(), state).await {
        mobile_auth::schedule_listener_recovery(window.app_handle());
        return Err(error);
    }
    state.cancel_listener_recovery();
    Ok(())
}

pub(crate) fn show_computers_unavailable<R: tauri::Runtime>(
    window: &tauri::WebviewWindow<R>,
    state: &AppState,
) {
    state
        .navigation_epoch
        .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    state
        .computers_error_page
        .store(true, std::sync::atomic::Ordering::Release);
    if let Err(error) = navigate_main(window, state, computers_unavailable_url()) {
        tracing::warn!(%error, "native Computers error page navigation failed");
        if let Err(close_error) = window.close() {
            tracing::warn!(%close_error, "closing unsafe mobile webview failed");
        }
    }
}

pub(crate) fn computers_unavailable_url() -> url::Url {
    // This page has no dependency on either local listener or the remote gateway.
    const PAGE: &str = "data:text/html,%3Chtml%3E%3Cmeta%20name%3Dviewport%20content%3Dwidth%3Ddevice-width%3E%3Cbody%3E%3Ch1%3EComputers%20is%20unavailable%3C%2Fh1%3E%3Cp%3EThe%20app%20is%20reconnecting%20to%20its%20local%20server.%20This%20can%20take%20a%20minute%20or%20more.%3C%2Fp%3E%3C%2Fbody%3E%3C%2Fhtml%3E";
    PAGE.parse().expect("static error page URL")
}

pub(crate) async fn show_computers_for_window_impl<R: tauri::Runtime>(
    window: &tauri::WebviewWindow<R>,
    state: &AppState,
) -> Result<(), String> {
    let current = {
        #[cfg(feature = "diagnostic-log")]
        let _timing = timing::Span::new("show.webview_url");
        window
            .url()
            .map_err(|e| format!("reading window URL: {e}"))?
    };
    if !is_remote_devserver_page(state, &current) {
        return Err("window is not on a devserver page".to_string());
    }
    state
        .navigation_epoch
        .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    let card = resolve_devserver_id_for_window(state, &current);
    let listeners = {
        #[cfg(feature = "diagnostic-log")]
        let _timing = timing::Span::new("show.ensure_listeners");
        ensure_computers_listener(window, state).await
    };
    if let Err(error) = listeners {
        show_computers_unavailable(window, state);
        return Err(error);
    }
    *state.pending_show_card.lock().unwrap() = Some(card);
    if let Err(error) = mobile_auth::navigate_main_to_launcher(window, state) {
        state.pending_show_card.lock().unwrap().take();
        return Err(error);
    }
    Ok(())
}

#[tauri::command]
async fn show_computers_for_window(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Arc<AppState>>,
) -> Result<(), String> {
    #[cfg(feature = "diagnostic-log")]
    let _timing = timing::Span::new("show.ipc");
    show_computers_for_window_impl(&window, state.inner()).await
}

/// Emit what waited for the launcher on `"main"`: the pending notices, then
/// the pending show-computers card. Runs only on the loopback launcher page,
/// once its listeners attach, and marks that page as listening for later
/// notices. A call from a page `"main"` has since replaced (its generation
/// is not current) does nothing: what waits stays for the next launcher.
pub(crate) fn mobile_deliver_pending_show_card_impl<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    window: &tauri::WebviewWindow<R>,
    state: &AppState,
    generation: u64,
) -> Result<(), String> {
    if window.label() != "main" {
        return Err("launcher card delivery is restricted to main".to_string());
    }
    let home = mobile_auth::mobile_launcher_url(state)?;
    let current = window
        .url()
        .map_err(|e| format!("reading window URL: {e}"))?;
    if !same_page(&current, &home) {
        return Err("launcher card delivery requires the loopback launcher page".to_string());
    }
    let notices = {
        let mut pending = state.pending_notices.lock().unwrap();
        if generation
            != state
                .main_page_generation
                .load(std::sync::atomic::Ordering::Acquire)
        {
            return Ok(());
        }
        *state.launcher_listening.lock().unwrap() = Some(generation);
        std::mem::take(&mut *pending)
    };
    for notice in &notices {
        gateway::emit_launcher_notice(app, Some(state), notice);
    }
    let Some(card) = state.pending_show_card.lock().unwrap().take() else {
        return Ok(());
    };
    emit_to_launcher(
        app,
        Some(state),
        "launcher-show-devserver-card",
        serde_json::json!({ "devserverId": card }),
    )
    .map_err(|e| format!("emitting launcher-show-devserver-card: {e}"))
}

/// The most launcher notices kept for a launcher that is not listening: as
/// many as the launcher shows at once (`MAX_NOTICES` in its
/// `notices.svelte.ts`).
pub(crate) const PENDING_NOTICES_MAX: usize = 4;

/// Show the person a launcher notice: at once when the launcher page on
/// `"main"` is current and has proven its listener, else once the next
/// launcher page does, since another page, or a launcher still loading or
/// being replaced, has no listener to hear it. A newer pending notice about
/// the same source replaces the older one.
pub(crate) fn notify_launcher<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &AppState,
    notice: gateway::LauncherNotice,
) {
    let mut pending = state.pending_notices.lock().unwrap();
    let current = state
        .main_page_generation
        .load(std::sync::atomic::Ordering::Acquire);
    if *state.launcher_listening.lock().unwrap() == Some(current) {
        drop(pending);
        gateway::emit_launcher_notice(app, Some(state), &notice);
        return;
    }
    pending.retain(|queued| queued.source_id() != notice.source_id());
    pending.push(notice);
    let excess = pending.len().saturating_sub(PENDING_NOTICES_MAX);
    pending.drain(..excess);
}

/// Emit an event only the launcher listens for: its notices, the sign-in
/// result, the serve-set signal, Abandon's and the show-computers card.
/// It goes out only while the page `"main"` shows is a launcher that proved
/// its listener on the current load (by `state`, the app's state; none
/// proves nothing), or while there is no webview at all,
/// so a devserver's page in `"main"` never hears what these payloads name
/// (other rows, the sign-in's label and expiry, error texts). Tauri cannot
/// hold an event back from a page's own listener (a listener on any target
/// hears every emit), so the check is made here, before emitting. An event
/// held back is dropped: the launcher reads current rows and sign-in state
/// when it loads, and a notice that must wait goes through
/// [`notify_launcher`].
pub(crate) fn emit_to_launcher<R: tauri::Runtime, S: serde::Serialize + Clone>(
    app: &tauri::AppHandle<R>,
    state: Option<&AppState>,
    event: &str,
    payload: S,
) -> tauri::Result<()> {
    if !launcher_is_listening(app, state) {
        tracing::debug!(
            event,
            "held back a launcher event from a page that is no launcher"
        );
        return Ok(());
    }
    tauri::Emitter::emit(app, event, payload)
}

fn launcher_is_listening<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: Option<&AppState>,
) -> bool {
    if app.webview_windows().is_empty() {
        return true;
    }
    let Some(state) = state else {
        return false;
    };
    let current = state
        .main_page_generation
        .load(std::sync::atomic::Ordering::Acquire);
    let listening = *state.launcher_listening.lock().unwrap();
    listening == Some(current)
}

#[tauri::command]
fn mobile_deliver_pending_show_card(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Arc<AppState>>,
    generation: u64,
) -> Result<(), String> {
    mobile_deliver_pending_show_card_impl(&app, &window, state.inner(), generation)
}

pub(crate) async fn reconnect_devserver_for_window_impl<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<AppState>,
    window: &tauri::WebviewWindow<R>,
) -> Result<(), String> {
    let id = window
        .url()
        .ok()
        .and_then(|url| resolve_devserver_id_for_window(state, &url));
    let bound = std::time::Duration::from_secs(30);
    #[cfg(test)]
    let bound = state
        .reconnect_timeout_for_test
        .lock()
        .unwrap()
        .unwrap_or(bound);
    match tokio::time::timeout(
        bound,
        reconnect_devserver_for_window_unbounded(app, state, window),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => {
            if let Some(id) = id {
                state.cancel_devserver(&id);
            }
            Err("restarting the devserver timed out after 30 seconds".into())
        }
    }
}

async fn reconnect_devserver_for_window_unbounded<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<AppState>,
    window: &tauri::WebviewWindow<R>,
) -> Result<(), String> {
    let current = window
        .url()
        .map_err(|e| format!("reading window URL: {e}"))?;
    let Some(id) = resolve_devserver_id_for_window(state, &current) else {
        return Err("the active devserver could not be identified".into());
    };
    let generation = state.native_policy_generation(&id);
    let navigation_epoch = state
        .navigation_epoch
        .load(std::sync::atomic::Ordering::Acquire);
    if state.devserver_connecting.lock().unwrap().contains(&id) {
        return Err("the devserver is already reconnecting".into());
    }
    let current_window_id = current
        .query_pairs()
        .find(|(k, _)| k == "w")
        .map(|(_, v)| v.into_owned());
    let bumped = teardown_devserver_connection_with_page_stop(app, state, &id, false).await;
    let generation = generation.saturating_add(u64::from(bumped));
    require_connect_generation(state, &id, generation)?;
    connect_devserver_at_generation(app.clone(), Arc::clone(state), id.clone(), generation).await?;
    require_connect_generation(state, &id, generation)?;
    let reconnected_record = if let Some(wid) = current_window_id.as_deref() {
        match state.devserver_feed.record_for_window_id(wid) {
            Some((owner_id, record)) if owner_id == id => Some(record),
            _ => match state.devservers.get(&id) {
                Some(conn) => devserver::fetch_library_windows(&id, &conn)
                    .await
                    .ok()
                    .and_then(|windows| windows.into_iter().find(|r| r.window_id == wid)),
                None => None,
            },
        }
    } else {
        None
    };
    require_connect_generation(state, &id, generation)?;
    if state
        .navigation_epoch
        .load(std::sync::atomic::Ordering::Acquire)
        != navigation_epoch
    {
        return Err("a newer navigation superseded the reconnect".into());
    }
    if let Some(record) = reconnected_record {
        mobile_auth::mobile_open_existing_window_with_app_guarded(
            app,
            state,
            &id,
            &record,
            generation,
            navigation_epoch,
        )
        .await?;
    } else if let Ok(home) = mobile_auth::mobile_launcher_url(state) {
        if !window.url().is_ok_and(|u| same_page(&u, &home)) {
            mobile_auth::navigate_main_to_launcher(window, state)?;
        }
    }
    Ok(())
}

#[tauri::command]
async fn reconnect_devserver_for_window(
    app: tauri::AppHandle,
    state: tauri::State<'_, Arc<AppState>>,
    window: tauri::WebviewWindow,
) -> Result<(), String> {
    reconnect_devserver_for_window_impl(&app, state.inner(), &window).await
}

/// Tell the app that Abandon tore `id`'s connection down.
fn emit_devserver_abandon<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &AppState,
    id: &str,
) -> tauri::Result<()> {
    emit_to_launcher(app, Some(state), "devserver-abandon", id)
}

pub(crate) async fn abandon_devserver_for_window_impl<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<AppState>,
    window: &tauri::WebviewWindow<R>,
) -> Result<(), String> {
    let current = window
        .url()
        .map_err(|e| format!("reading window URL: {e}"))?;
    let id = resolve_devserver_id_for_window(state, &current);
    state
        .navigation_epoch
        .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    if let Some(id) = id.as_deref() {
        state.invalidate_devserver_connect(id);
    }
    let navigation = match ensure_computers_listener(window, state).await {
        Ok(()) => mobile_auth::navigate_main_to_launcher(window, state),
        Err(error) => {
            show_computers_unavailable(window, state);
            Err(error)
        }
    };
    if let Some(id) = id {
        let task_app = app.clone();
        let task_state = Arc::clone(state);
        let teardown = tauri::async_runtime::spawn(async move {
            teardown_devserver_connection(&task_app, &task_state, &id).await;
            emit_devserver_abandon(&task_app, &task_state, &id).map(|()| id)
        });
        #[cfg(test)]
        state.abandon_teardown.lock().unwrap().replace(teardown);
        #[cfg(not(test))]
        drop(teardown);
    }
    navigation
}

#[tauri::command]
async fn abandon_devserver_for_window(
    app: tauri::AppHandle,
    state: tauri::State<'_, Arc<AppState>>,
    window: tauri::WebviewWindow,
) -> Result<(), String> {
    abandon_devserver_for_window_impl(&app, state.inner(), &window).await
}

/// Re-push the launcher feed and tell the webview the serve set
/// changed, the pair every devserver state change ends with.
pub(crate) fn refresh_launcher<R: tauri::Runtime>(app: &tauri::AppHandle<R>, state: &AppState) {
    if let Some(embedded) = state.embedded() {
        embedded.signal_library_change();
    }
    let _ = emit_to_launcher(app, Some(state), serve::SERVES_CHANGED, ());
}

/// Disconnect a devserver at the person's request, or because its row was
/// removed, moved or lost trust, or a direct devserver rejected the phone's
/// token: stop any connect still in flight, then tear the connection down.
pub(crate) async fn disconnect_devserver<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &AppState,
    id: &str,
) {
    state.invalidate_devserver_connect(id);
    teardown_devserver_connection(app, state, id).await;
}

/// Fully tear down a devserver connection: drop the connection, forget
/// its feed rows, and reap its control terminal, then refresh the
/// launcher. Idempotent; safe to call when the devserver is already
/// disconnected.
pub(crate) async fn teardown_devserver_connection<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &AppState,
    id: &str,
) {
    teardown_devserver_connection_with_page_stop(app, state, id, true).await;
}

/// Tear down a devserver connection, optionally leaving `"main"` on its
/// WireGuard-backed remote page (used by reconnect so `DisconnectOverlay`
/// stays mounted across transient failures and recovers in place).
async fn teardown_devserver_connection_with_page_stop<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &AppState,
    id: &str,
    stop_wireguard_page: bool,
) -> bool {
    #[cfg(test)]
    if let Some(observe) = state.teardown_observed_urls.lock().unwrap().as_ref() {
        let url = app
            .get_webview_window("main")
            .and_then(|window| window.url().ok());
        let _ = observe.send(url);
    }
    let removed_wireguard = state.remove_devserver(id).is_some_and(|conn| {
        conn.gateway
            .as_ref()
            .is_some_and(|gateway| gateway.access.is_some())
    });
    // Reconnect leaves `selected_wireguard` set after dropping `state.devservers[id]`;
    // a subsequent full teardown must still stop `"main"` on the remote page.
    let selected_wireguard = stop_wireguard_page
        && state
            .selected_wireguard
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|selected| selected.id == id);
    let bumped = removed_wireguard || selected_wireguard;
    if bumped {
        state.bump_native_policy_generation(id);
    }
    if stop_wireguard_page {
        wireguard::stop_selected(app, state, id);
    }
    // A full teardown reaps the control terminal, so the reconnect
    // block must not outlive it: the block's invariant is that a kept
    // "process exited" terminal exists for the user to close.
    state.control_terminal_dead.lock().unwrap().remove(id);
    state.devserver_feed.set_down(id, false);
    close_devserver_control_terminal(app, state, id).await;
    refresh_launcher(app, state);
    bumped
}

pub(crate) fn require_connect_generation(
    state: &AppState,
    id: &str,
    generation: u64,
) -> Result<(), String> {
    if state.native_policy_generation(id) != generation {
        return Err("the devserver connection changed while connecting".into());
    }
    Ok(())
}

/// The roster row for a gateway devserver, refused when the roster no longer
/// lists it or when a shared row has no persisted native-trust record for its
/// exact owner and devserver. An owned row never needs trust.
fn require_rostered_native_policy(
    state: &AppState,
    gateway_id: &str,
    owner: &str,
    devserver_id: &str,
) -> Result<gateway::RosterDevserver, String> {
    let row = state
        .gateway_manager
        .roster_row(gateway_id, owner, devserver_id)
        .ok_or_else(|| "the gateway roster no longer contains this devserver".to_string())?;
    let cfg = state
        .store
        .lock()
        .unwrap()
        .get()
        .map_err(|e| e.to_string())?;
    let gateway = cfg
        .gateways
        .iter()
        .find(|gateway| gateway.id == gateway_id)
        .ok_or_else(|| format!("no gateway {gateway_id}"))?;
    if row.shared && !gateway.trusts_native(row.owner_user_id, devserver_id) {
        return Err(NATIVE_TRUST_REQUIRED.to_string());
    }
    Ok(row)
}

/// [`require_rostered_native_policy`], refused as well when the devserver's
/// native-policy generation moved past `expected_generation`, so a connect
/// that raced a trust grant or revoke stops at its next recheck.
fn require_rostered_native_policy_generation(
    state: &AppState,
    id: &str,
    gateway_id: &str,
    owner: &str,
    devserver_id: &str,
    expected_generation: u64,
) -> Result<gateway::RosterDevserver, String> {
    require_connect_generation(state, id, expected_generation)?;
    require_rostered_native_policy(state, gateway_id, owner, devserver_id)
}

/// Split the gateway proxy origin into the host and port the connection stores.
fn origin_host_port(origin: &str) -> Result<(String, u16), String> {
    let parsed =
        url::Url::parse(origin).map_err(|e| format!("invalid gateway proxy origin: {e}"))?;
    let host = parsed
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| "gateway proxy origin has no host".to_string())?
        .to_string();
    let port = parsed
        .port_or_known_default()
        .ok_or_else(|| "gateway proxy origin has no port and an unknown scheme".to_string())?;
    Ok((host, port))
}

/// The name shown for a gateway devserver: its configured label, else the
/// gateway URL's host, else the proxy origin's host, else the raw gateway URL.
fn gateway_display_name(configured_label: &str, gateway_url: &str, proxy_origin: &str) -> String {
    if !configured_label.is_empty() {
        return configured_label.to_string();
    }
    url::Url::parse(gateway_url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .or_else(|| {
            url::Url::parse(proxy_origin)
                .ok()
                .and_then(|u| u.host_str().map(str::to_string))
        })
        .unwrap_or_else(|| gateway_url.to_string())
}

/// The runtime-independent head of a rostered-devserver connect: mint the
/// entry through the gateway with the explicit `(owner, devserver_id)` target
/// and narrate failures (a 401 runs the gateway cascade; an offline row emits
/// a devserver-sourced notice beside the failed connect).
#[cfg(test)]
async fn rostered_conn<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<AppState>,
    id: &str,
    gateway_id: &str,
    owner: &str,
    devserver_id: &str,
) -> Result<devserver::DevserverConn, String> {
    rostered_conn_at_generation(
        app,
        state,
        id,
        gateway_id,
        owner,
        devserver_id,
        state.native_policy_generation(id),
    )
    .await
}

async fn rostered_conn_at_generation<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<AppState>,
    id: &str,
    gateway_id: &str,
    owner: &str,
    devserver_id: &str,
    generation: u64,
) -> Result<devserver::DevserverConn, String> {
    let row = require_rostered_native_policy(state, gateway_id, owner, devserver_id)?;
    let Some(discovery) = state.gateway_manager.discovery(gateway_id) else {
        return Err("connect the gateway first - its roster supplies this devserver".into());
    };
    let row_label = row.label;
    let Some(pat) = auth::load_gateway_pat(&discovery.identity_origin)? else {
        return Err("the gateway sign-in is missing - reconnect the gateway".into());
    };
    let access = wireguard::AccessGuard::new(state, id, gateway_id, generation)?;
    let gateway = match devserver::gateway_conn_guarded(
        &discovery,
        pat.secret,
        Some(devserver::GatewayEntryTarget {
            owner_user_id: row.owner_user_id,
            owner: owner.to_string(),
            devserver_id: devserver_id.to_string(),
        }),
        access,
    )
    .await
    {
        Ok(gateway) => gateway,
        Err(devserver::GatewayEntryError::Unauthorized) => {
            // The caller holds this row's policy lock, which the cascade needs.
            // Return the refusal so the caller releases it before teardown.
            let app = app.clone();
            let state = Arc::clone(state);
            let gateway_id = gateway_id.to_string();
            tauri::async_runtime::spawn(async move {
                gateway::cascade_disconnect(
                    &app,
                    &state,
                    &gateway_id,
                    gateway::CascadeReason::Unauthorized,
                )
                .await;
            });
            return Err("the gateway sign-in is no longer valid - reconnect the gateway".into());
        }
        Err(e @ devserver::GatewayEntryError::DevserverOffline { .. }) => {
            let label = if row_label.is_empty() {
                devserver_id.chars().take(12).collect::<String>()
            } else {
                row_label.clone()
            };
            gateway::emit_notice(
                app,
                "info",
                "devserver",
                id,
                &label,
                "Devserver offline",
                &e.to_string(),
            );
            return Err(e.to_string());
        }
        Err(e) => return Err(e.to_string()),
    };
    let (host, port) = origin_host_port(&gateway.proxy_origin)?;
    let name = gateway_display_name(
        &row_label,
        &discovery.identity_origin,
        &gateway.proxy_origin,
    );
    Ok(devserver::DevserverConn {
        https: false,
        host,
        port,
        token: String::new(),
        name,
        gateway: Some(Box::new(gateway)),
    })
}

fn to_launcher_workspace(
    devserver_id: &str,
    library_id: Option<String>,
    row: devserver::DevserverWorkspaceRow,
) -> chan_server::LauncherWorkspace {
    let slug = row.prefix.trim_start_matches('/').to_string();
    chan_server::LauncherWorkspace {
        workspace_id: slug.clone(),
        path: row.path,
        status: row.status,
        error: row.error,
        label: row.label,
        on: row.on,
        library_id,
        devserver_id: Some(devserver_id.to_string()),
        prefix: slug,
    }
}

fn devserver_route_prefix(slug: &str) -> String {
    if slug.starts_with('/') {
        slug.to_string()
    } else {
        format!("/{slug}")
    }
}

async fn refresh_devserver_workspace_cache(
    state: &Arc<AppState>,
    id: &str,
    conn: &devserver::DevserverConn,
) -> Result<(), String> {
    let rows = devserver::fetch_workspaces(conn).await?;
    let library_id = state.devserver_feed.library_id_of(id);
    let mapped = rows
        .into_iter()
        .map(|r| to_launcher_workspace(id, library_id.clone(), r))
        .collect();
    state.devserver_feed.set_workspaces(id.to_string(), mapped);
    if let Some(embedded) = state.embedded() {
        embedded.signal_library_change();
    }
    Ok(())
}

pub(crate) async fn refresh_devserver_windows(
    state: &AppState,
    id: &str,
    conn: &devserver::DevserverConn,
) -> Result<(), String> {
    let windows = devserver::fetch_library_windows(id, conn).await?;
    let tmux = devserver::fetch_library_tmux(id, conn).await;
    let mut changed = state.devserver_feed.set_down(id, false);
    changed |= state.devserver_feed.replace_windows(id, windows);
    if let Ok(tmux_connections) = tmux {
        changed |= state
            .devserver_feed
            .replace_tmux_connections(id, tmux_connections);
    }
    if changed {
        if let Some(embedded) = state.embedded() {
            embedded.signal_library_change();
        }
    }
    Ok(())
}

/// Wake every connected rostered-devserver poll loop immediately after mobile
/// foreground resume so cached workspaces, windows, and tmux connections
/// refresh without waiting out the poll interval.
pub(crate) fn resync_rostered_devserver_polls(state: &AppState) {
    state.devserver_poll_resync.notify_waiters();
}

/// Whether mobile lifecycle suspension is active on either the roster poll
/// flag or the WireGuard fabric epoch, so connected-devserver polls do not
/// issue doomed background requests or mark cached rows down during sleep.
pub(crate) fn is_rostered_devserver_poll_suspended(state: &AppState) -> bool {
    gateway::is_roster_poll_suspended(state)
        || state
            .gateway_manager
            .fabric
            .get()
            .is_some_and(|fabric| fabric.resume_ticket() & 1 != 0)
}

pub(crate) fn rostered_devserver_poll_suspend_generation(state: &AppState) -> (u64, Option<u64>) {
    (
        gateway::roster_poll_suspend_generation(state),
        state
            .gateway_manager
            .fabric
            .get()
            .map(|fabric| fabric.resume_ticket() & !1),
    )
}

/// Periodically refresh a connected devserver's workspace and window lists in
/// [`DevserverFeed`], stopping cleanly once `id` is disconnected or replaced by
/// another connection in `state.devservers`, or once a direct devserver
/// rejects the phone's token, which it hands to the rejected-token hook. A
/// direct devserver has no window feed, so the window list rides this poll.
fn spawn_devserver_poll(
    state: Arc<AppState>,
    id: String,
    conn: devserver::DevserverConn,
    snapshot: Arc<std::sync::Mutex<state::DevserverWindowSnapshot>>,
    initial_ws: Vec<devserver::DevserverWorkspaceRow>,
    cancel: tokio_util::sync::CancellationToken,
) {
    const POLL: std::time::Duration = std::time::Duration::from_secs(5);
    #[cfg(test)]
    let test_scope = devserver::capture_test_wireguard_scope();
    let task = async move {
        let initial_lib = state.devserver_feed.library_id_of(&id);
        let mut last_ws = Some((initial_ws, initial_lib));
        let mut resync = std::pin::pin!(state.devserver_poll_resync.notified());
        resync.as_mut().enable();
        loop {
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep(POLL) => {}
                _ = &mut resync => {}
            }
            resync.set(state.devserver_poll_resync.notified());
            resync.as_mut().enable();
            if cancel.is_cancelled() || !state.devservers.is_same_conn(&id, &conn) {
                return;
            }
            if is_rostered_devserver_poll_suspended(&state) {
                continue;
            }
            let suspend_gen = rostered_devserver_poll_suspend_generation(&state);
            let ws_res = devserver::fetch_workspaces(&conn).await;
            let feed_open = snapshot.lock().unwrap().feed_open;
            let (win_res, tmux_res) = if ws_res.is_ok() && !feed_open {
                (
                    Some(devserver::fetch_library_windows(&id, &conn).await),
                    Some(devserver::fetch_library_tmux(&id, &conn).await),
                )
            } else {
                (None, None)
            };
            if cancel.is_cancelled() || !state.devservers.is_same_conn(&id, &conn) {
                return;
            }
            let mut changed = false;
            match ws_res {
                Ok(rows) => {
                    if state.devserver_feed.set_down(&id, false) {
                        changed = true;
                    }
                    if let Some(Ok(windows)) = win_res {
                        let mut snap = snapshot.lock().unwrap();
                        if !snap.feed_open {
                            if let Some(lib_id) = windows.first().map(|w| w.library_id.clone()) {
                                state.devserver_feed.seed_library_id(id.clone(), lib_id);
                            }
                            if snap.windows != windows {
                                snap.windows = windows;
                                changed = true;
                            }
                        }
                    }
                    if let Some(Ok(tmux_connections)) = tmux_res {
                        let needs_library_id = state
                            .devserver_feed
                            .library_id_of(&id)
                            .as_deref()
                            .unwrap_or("")
                            .is_empty();
                        let mut snap = snapshot.lock().unwrap();
                        if !snap.feed_open {
                            if needs_library_id {
                                if let Some(lib_id) = tmux_connections
                                    .first()
                                    .map(|t| t.library_id.clone())
                                    .filter(|lib_id| !lib_id.is_empty())
                                {
                                    state.devserver_feed.seed_library_id(id.clone(), lib_id);
                                }
                            }
                            if snap.tmux_connections != tmux_connections {
                                snap.tmux_connections = tmux_connections;
                                changed = true;
                            }
                        }
                    }
                    let library_id = state.devserver_feed.library_id_of(&id);
                    let key = (rows.clone(), library_id.clone());
                    if last_ws.as_ref() != Some(&key) {
                        let mapped = rows
                            .into_iter()
                            .map(|r| to_launcher_workspace(&id, library_id.clone(), r))
                            .collect();
                        state.devserver_feed.set_workspaces(id.clone(), mapped);
                        last_ws = Some(key);
                        changed = true;
                    }
                }
                Err(e) => {
                    if is_rostered_devserver_poll_suspended(&state)
                        || rostered_devserver_poll_suspend_generation(&state) != suspend_gen
                    {
                        tracing::debug!(
                            devserver = %id,
                            error = %e,
                            "ignoring devserver workspace poll failure across background suspension"
                        );
                        continue;
                    }
                    if conn.gateway.is_none() && devserver::is_direct_token_rejection(&e) {
                        // A rotated or reset token stays rejected: stop
                        // polling with it, and let the hook tell the person
                        // and disconnect the row.
                        tracing::warn!(devserver = %id, "direct devserver rejected the phone's token");
                        state.devserver_feed.set_down(&id, true);
                        if let Some(embedded) = state.embedded() {
                            embedded.signal_library_change();
                        }
                        if let Some(hook) = state.devserver_token_rejected_hook.get() {
                            hook(&id, &e);
                        }
                        #[cfg(test)]
                        state.devserver_poll_processed.notify_one();
                        return;
                    }
                    tracing::debug!(
                        devserver = %id,
                        error = %e,
                        "polling devserver workspaces failed"
                    );
                    if state.devserver_feed.set_down(&id, true) {
                        changed = true;
                    }
                }
            }
            if changed {
                if let Some(embedded) = state.embedded() {
                    embedded.signal_library_change();
                }
            }
            #[cfg(test)]
            state.devserver_poll_processed.notify_one();
        }
    };
    #[cfg(test)]
    if let Some(scope) = test_scope {
        tauri::async_runtime::spawn(scope.run(task));
        return;
    }
    tauri::async_runtime::spawn(task);
}

/// Connect one devserver row: a rostered gateway devserver (a synthesized
/// `gw:` row) through its gateway ([`connect_rostered_devserver_inner`]), any
/// other row directly at the address saved with it
/// ([`connect_direct_devserver_inner`]).
pub(crate) async fn connect_devserver<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: Arc<AppState>,
    id: String,
) -> Result<(), String> {
    let generation = state.native_policy_generation(&id);
    connect_devserver_at_generation(app, state, id, generation).await
}

async fn connect_devserver_at_generation<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: Arc<AppState>,
    id: String,
    generation: u64,
) -> Result<(), String> {
    let rostered = gateway::parse_synthesized_id(&id);
    let Some(cancel) = state.begin_devserver_connect(&id, generation)? else {
        return Ok(());
    };
    struct ConnectingGuard<R: tauri::Runtime> {
        app: tauri::AppHandle<R>,
        state: Arc<AppState>,
        id: String,
        cancel: Arc<tokio_util::sync::CancellationToken>,
    }
    impl<R: tauri::Runtime> Drop for ConnectingGuard<R> {
        fn drop(&mut self) {
            self.state.finish_devserver_connect(&self.id, &self.cancel);
            refresh_launcher(&self.app, &self.state);
        }
    }
    let _connecting = ConnectingGuard {
        app: app.clone(),
        state: Arc::clone(&state),
        id: id.clone(),
        cancel: Arc::clone(&cancel),
    };
    refresh_launcher(&app, &state);
    let result = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err("devserver connection was canceled".into()),
        result = async {
            match &rostered {
                Some((gateway_id, owner, devserver_id)) => {
                    connect_rostered_devserver_inner(
                        &app,
                        &state,
                        &id,
                        gateway_id,
                        owner,
                        devserver_id,
                        generation,
                    )
                    .await
                }
                None => connect_direct_devserver_inner(&app, &state, &id, generation).await,
            }
        } => result,
    };
    if cancel.is_cancelled() {
        return Err("devserver connection was canceled".into());
    }
    result
}

/// Connect one rostered gateway devserver: enforce native trust policy across
/// every async seam, mint the exact-origin runtime capability grant, install
/// the WebView session cookies, authenticate the proxy by fetching workspaces
/// (plus best-effort windows, colour, and host OS), populate
/// [`DevserverFeed`], and start the window feed and the poll loop.
async fn connect_rostered_devserver_inner<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<AppState>,
    id: &str,
    gateway_id: &str,
    owner: &str,
    devserver_id: &str,
    policy_generation: u64,
) -> Result<(), String> {
    let policy_lock = state.native_policy_lock(id);
    let _policy_guard = policy_lock.lock().await;
    require_connect_generation(state, id, policy_generation)?;
    if state.devservers.is_connected(id) {
        return Ok(());
    }
    let recheck = || {
        require_rostered_native_policy_generation(
            state,
            id,
            gateway_id,
            owner,
            devserver_id,
            policy_generation,
        )
    };
    recheck()?;
    let conn = rostered_conn_at_generation(
        app,
        state,
        id,
        gateway_id,
        owner,
        devserver_id,
        policy_generation,
    )
    .await?;

    let proxy_origin = conn
        .gateway
        .as_ref()
        .expect("rostered connections are gateway-backed")
        .proxy_origin
        .clone();
    recheck()?;
    conn.gateway
        .as_ref()
        .expect("gateway connection")
        .require_access()?;
    runtime_capability::mint_exact_origin_grant(app, &proxy_origin)
        .map_err(|e| format!("granting native access for this devserver failed: {e}"))?;
    recheck()?;
    devserver::install_gateway_webview_session(app, &conn, None)
        .map_err(|e| format!("installing gateway WebView session: {e}"))?;

    let rows = devserver::fetch_workspaces(&conn)
        .await
        .map_err(|e| format!("authenticating gateway devserver proxy: {e}"))?;
    recheck()?;

    let windows = match devserver::fetch_library_windows(id, &conn).await {
        Ok(windows) => windows,
        Err(e) => {
            tracing::debug!(
                devserver = %id,
                error = %e,
                "eager gateway library windows fetch failed; the poll loop will retry",
            );
            Vec::new()
        }
    };
    recheck()?;

    let tmux_connections = match devserver::fetch_library_tmux(id, &conn).await {
        Ok(tmux_connections) => tmux_connections,
        Err(e) => {
            tracing::debug!(
                devserver = %id,
                error = %e,
                "eager gateway library tmux fetch failed; the poll loop will retry",
            );
            Vec::new()
        }
    };
    recheck()?;

    let color = match devserver::fetch_local_color(&conn).await {
        Ok(color) => Some(color),
        Err(e) => {
            tracing::debug!(
                devserver = %id,
                error = %e,
                "eager gateway pane-colour seed failed",
            );
            None
        }
    };
    recheck()?;

    let host_os = match devserver::fetch_gateway_host_os(&conn).await {
        Ok(os) => Some(os),
        Err(e) => {
            tracing::debug!(
                devserver = %id,
                error = %e,
                "gateway OS seed failed; the machine icon stays neutral",
            );
            None
        }
    };
    recheck()?;

    #[cfg(test)]
    let commit_gate = state.connect_before_commit.lock().unwrap().clone();
    #[cfg(test)]
    if let Some((entered, release)) = commit_gate {
        entered.notify_one();
        release.notified().await;
    }
    let library_id = library_id_from_records(&windows, &tmux_connections);
    let fetched = FetchedDevserver {
        rows,
        windows,
        tmux_connections,
        library_id,
        os: host_os.map(|os| (os, None)),
        color,
    };
    let (snapshot, cancel) =
        commit_devserver_connection(state, id, policy_generation, &conn, &fetched)?;
    #[cfg(test)]
    let after_commit_gate = state.connect_after_commit.lock().unwrap().clone();
    #[cfg(test)]
    if let Some((entered, release)) = after_commit_gate {
        entered.notify_one();
        release.notified().await;
    }
    window_feed::spawn_rostered_devserver_feed(
        Arc::clone(state),
        id.to_string(),
        conn.clone(),
        Arc::clone(&snapshot),
        cancel.clone(),
    );
    spawn_devserver_poll(
        Arc::clone(state),
        id.to_string(),
        conn,
        snapshot,
        fetched.rows,
        cancel,
    );
    Ok(())
}

/// Tell the person a direct devserver rejected the phone's token and
/// disconnect its row, so the connect after they paste the new token starts
/// fresh. The boot's rejected-token hook runs this. A row removed meanwhile
/// gets no notice: the removal already tore it down.
pub(crate) async fn reject_direct_devserver_token<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &AppState,
    id: &str,
    message: &str,
) {
    let row = state
        .store
        .lock()
        .unwrap()
        .get()
        .ok()
        .and_then(|cfg| cfg.devservers.into_iter().find(|d| d.id == id));
    if let Some(row) = row {
        notify_launcher(
            app,
            state,
            gateway::LauncherNotice::new(
                "error",
                "devserver",
                id,
                &config::devserver_name(&row),
                "Devserver token rejected",
                message,
            ),
        );
    }
    disconnect_devserver(app, state, id).await;
}

/// Grant a direct devserver's pages the app's native commands when its
/// address earns them ([`devserver::direct_origin_may_call_native`]): an https
/// address on another machine, the only kind a connect accepts.
fn grant_direct_origin<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    conn: &devserver::DevserverConn,
) -> Result<(), String> {
    if devserver::direct_origin_may_call_native(conn) {
        runtime_capability::mint_exact_origin_grant(app, &devserver::conn_base_origin(conn))
            .map_err(|e| format!("granting native access for this devserver failed: {e}"))?;
    }
    Ok(())
}

/// Connect a devserver saved by address, as the person typed or pasted it:
/// no connect script runs on a phone, so the devserver must already be
/// reachable, at an https address on another machine such as the one
/// `tailscale serve` gives it, and the token must have come with the address.
/// Refuse any other address before sending anything
/// ([`devserver::direct_address_refusal`]). Probe its health, check its
/// protocol, authenticate by fetching its workspaces (plus best-effort
/// windows, tmux connections and colour), grant its pages the app's native
/// commands ([`grant_direct_origin`]), populate [`DevserverFeed`], and start
/// the poll loop, which carries its window list.
async fn connect_direct_devserver_inner<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<AppState>,
    id: &str,
    policy_generation: u64,
) -> Result<(), String> {
    let policy_lock = state.native_policy_lock(id);
    let _policy_guard = policy_lock.lock().await;
    require_connect_generation(state, id, policy_generation)?;
    if state.devservers.is_connected(id) {
        return Ok(());
    }
    let (url, token) = {
        let cfg = state
            .store
            .lock()
            .unwrap()
            .get()
            .map_err(|e| e.to_string())?;
        let ds = cfg
            .devservers
            .iter()
            .find(|d| d.id == id)
            .ok_or_else(|| format!("no devserver {id}"))?;
        (ds.url.clone(), ds.token.trim().to_string())
    };
    let mut conn = devserver::direct_conn(&url, &token)?;
    if let Some(refusal) = devserver::direct_address_refusal(&conn) {
        #[cfg(test)]
        let admitted = state
            .admit_loopback_direct_for_test
            .load(std::sync::atomic::Ordering::SeqCst)
            && devserver::is_this_device_host(&conn.host);
        #[cfg(not(test))]
        let admitted = false;
        if !admitted {
            return Err(refusal);
        }
    }
    if token.is_empty() {
        return Err("this devserver has no token: edit it and paste its https address with `?t=<token>`, the token `chan devserver status --url` prints".into());
    }
    let info = devserver::fetch_devserver_info(&conn).await?;
    require_connect_generation(state, id, policy_generation)?;
    if info.protocol != chan_server::devserver_api::DEVSERVER_API_PROTOCOL {
        return Err(format!(
            "the devserver speaks management protocol {} and this app speaks {}; update whichever is older",
            info.protocol,
            chan_server::devserver_api::DEVSERVER_API_PROTOCOL
        ));
    }
    if !info.host_label.trim().is_empty() {
        conn.name = info.host_label.clone();
    }
    let rows = devserver::fetch_workspaces(&conn)
        .await
        .map_err(|e| format!("authenticating with the devserver: {e}"))?;
    require_connect_generation(state, id, policy_generation)?;
    let windows = devserver::fetch_library_windows(id, &conn)
        .await
        .unwrap_or_else(|e| {
            tracing::debug!(devserver = %id, error = %e, "eager library windows fetch failed; the poll loop will retry");
            Vec::new()
        });
    let tmux_connections = devserver::fetch_library_tmux(id, &conn)
        .await
        .unwrap_or_else(|e| {
            tracing::debug!(devserver = %id, error = %e, "eager library tmux fetch failed; the poll loop will retry");
            Vec::new()
        });
    let color = devserver::fetch_local_color(&conn)
        .await
        .map_err(|e| tracing::debug!(devserver = %id, error = %e, "eager pane-colour seed failed"))
        .ok();
    require_connect_generation(state, id, policy_generation)?;
    grant_direct_origin(app, &conn)?;
    let library_id = Some(info.library_id.clone())
        .filter(|lib_id| !lib_id.is_empty())
        .or_else(|| library_id_from_records(&windows, &tmux_connections));
    let os = Some(info.os.clone())
        .filter(|os| !os.is_empty())
        .map(|os| (os, info.pretty_name.clone()));
    let fetched = FetchedDevserver {
        rows,
        windows,
        tmux_connections,
        library_id,
        os,
        color,
    };
    #[cfg(test)]
    let commit_gate = state.connect_before_commit.lock().unwrap().clone();
    #[cfg(test)]
    if let Some((entered, release)) = commit_gate {
        entered.notify_one();
        release.notified().await;
    }
    let (snapshot, cancel) =
        commit_devserver_connection(state, id, policy_generation, &conn, &fetched)?;
    spawn_devserver_poll(
        Arc::clone(state),
        id.to_string(),
        conn,
        snapshot,
        fetched.rows,
        cancel,
    );
    Ok(())
}

/// What a connect fetched from a devserver, before it is committed.
struct FetchedDevserver {
    rows: Vec<devserver::DevserverWorkspaceRow>,
    windows: Vec<chan_server::WindowRecord>,
    tmux_connections: Vec<chan_server::TmuxConnectionRecord>,
    library_id: Option<String>,
    /// The host's OS family and its human name, for the machine icon.
    os: Option<(String, Option<String>)>,
    /// The pane colour, when its fetch answered.
    color: Option<Option<String>>,
}

/// The devserver library's id as its window or tmux records carry it.
fn library_id_from_records(
    windows: &[chan_server::WindowRecord],
    tmux_connections: &[chan_server::TmuxConnectionRecord],
) -> Option<String> {
    windows
        .first()
        .map(|w| w.library_id.clone())
        .filter(|lib_id| !lib_id.is_empty())
        .or_else(|| {
            tmux_connections
                .first()
                .map(|t| t.library_id.clone())
                .filter(|lib_id| !lib_id.is_empty())
        })
}

/// Make `conn` the live connection for `id` and fill [`DevserverFeed`] with
/// what the connect fetched, in one step under the native policy generation
/// the connect began at, so a newer connect or a teardown supersedes it whole.
/// Answers the window snapshot the loops share and their cancel token.
fn commit_devserver_connection(
    state: &Arc<AppState>,
    id: &str,
    policy_generation: u64,
    conn: &devserver::DevserverConn,
    fetched: &FetchedDevserver,
) -> Result<
    (
        Arc<std::sync::Mutex<state::DevserverWindowSnapshot>>,
        tokio_util::sync::CancellationToken,
    ),
    String,
> {
    state
        .at_native_policy_generation(id, policy_generation, || {
            state.devservers.set(id.to_string(), conn.clone());
            state.devserver_feed.set_down(id, false);
            if let Some(lib_id) = fetched.library_id.clone() {
                state.devserver_feed.seed_library_id(id.to_string(), lib_id);
            }
            let snapshot = Arc::new(std::sync::Mutex::new(state::DevserverWindowSnapshot {
                windows: fetched.windows.clone(),
                tmux_connections: fetched.tmux_connections.clone(),
                health: Default::default(),
                feed_open: false,
            }));
            state
                .devserver_feed
                .register_windows(id.to_string(), Arc::clone(&snapshot));
            let library_id = state.devserver_feed.library_id_of(id);
            let mapped = fetched
                .rows
                .iter()
                .cloned()
                .map(|r| to_launcher_workspace(id, library_id.clone(), r))
                .collect();
            state.devserver_feed.set_workspaces(id.to_string(), mapped);
            if let Some((os, pretty_name)) = fetched.os.clone() {
                state
                    .devserver_feed
                    .seed_os(id.to_string(), os, pretty_name);
            }
            if let Some(color) = fetched.color.clone() {
                state.devserver_feed.set_color(id.to_string(), color);
            }
            let cancel = state.replace_devserver_cancel(id);
            (snapshot, cancel)
        })
        .ok_or_else(|| "the devserver connection was superseded".to_string())
}

/// Persist native trust for a shared gateway devserver and bump its policy
/// generation so an in-flight connect rechecks. An owned devserver is refused:
/// it never needs trust.
async fn grant_devserver_native_trust(
    app: &tauri::AppHandle,
    state: &Arc<AppState>,
    id: &str,
) -> Result<(), String> {
    let (gateway_id, owner, devserver_id) = gateway::parse_synthesized_id(id)
        .ok_or_else(|| "native trust is only available for gateway devservers".to_string())?;
    let policy_lock = state.native_policy_lock(id);
    let _policy_guard = policy_lock.lock().await;
    let row = state
        .gateway_manager
        .roster_row(&gateway_id, &owner, &devserver_id)
        .ok_or_else(|| "the gateway roster no longer contains this devserver".to_string())?;
    if !row.shared {
        return Err("owned devservers do not require native trust".to_string());
    }
    config::set_native_trust(
        &state.store,
        &gateway_id,
        row.owner_user_id,
        &owner,
        &devserver_id,
        true,
    )?;
    state.bump_native_policy_generation(id);
    refresh_launcher(app, state);
    Ok(())
}

/// Withdraw native trust from a shared gateway devserver, bump its policy
/// generation, and tear down its live connection, which was admitted under the
/// trust being withdrawn.
async fn revoke_devserver_native_trust<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<AppState>,
    id: &str,
) -> Result<(), String> {
    let (gateway_id, owner, devserver_id) = gateway::parse_synthesized_id(id)
        .ok_or_else(|| "native trust is only available for gateway devservers".to_string())?;
    let policy_lock = state.native_policy_lock(id);
    let _policy_guard = policy_lock.lock().await;
    let row = state
        .gateway_manager
        .roster_row(&gateway_id, &owner, &devserver_id)
        .ok_or_else(|| "the gateway roster no longer contains this devserver".to_string())?;
    if !row.shared {
        return Err("owned devservers do not carry revocable native trust".to_string());
    }
    config::set_native_trust(
        &state.store,
        &gateway_id,
        row.owner_user_id,
        &owner,
        &devserver_id,
        false,
    )?;
    state.bump_native_policy_generation(id);
    crate::teardown_devserver_connection(app, state, id).await;
    refresh_launcher(app, state);
    Ok(())
}

/// The user explicitly closed the control terminal window. Reaping the
/// registry row and refreshing the launcher removes it cleanly.
pub(crate) async fn close_devserver_control_terminal<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &AppState,
    id: &str,
) {
    let was_connected = state.devservers.is_connected(id);
    if was_connected {
        state.remove_devserver(id);
    }
    // Closing a dead control terminal (the user read the death
    // reason) clears the reconnect block: the devserver is now ready
    // to connect again.
    state.control_terminal_dead.lock().unwrap().remove(id);
    state.control_terminal_runs.lock().unwrap().remove(id);
    let label = format!("control-terminal-{id}");
    state.remove_buried(&label);
    if let Some(embedded) = state.embedded() {
        embedded.reap_control_window(&label).await;
        embedded.signal_library_change();
    }
    let _ = app;
}

pub(crate) async fn discard_devserver_window_in_state(
    state: &AppState,
    window_id: &str,
) -> Result<bool, String> {
    let Some((devserver_id, record)) = state
        .devserver_feed
        .record_for_window_id(window_id)
        .or_else(|| state.devserver_feed.record_for_native_label(window_id))
    else {
        return Ok(false);
    };
    let Some(conn) = state.devservers.get(&devserver_id) else {
        return Err(format!("devserver {devserver_id} is not connected"));
    };
    devserver::discard_library_window(&conn, &record.window_id).await?;
    if let Err(error) = refresh_devserver_windows(state, &devserver_id, &conn).await {
        tracing::warn!(
            devserver = %devserver_id,
            %error,
            "refreshing devserver windows after discard failed"
        );
    }
    Ok(true)
}

async fn discard_devserver_window_by_id(
    app: &tauri::AppHandle,
    window_id: &str,
) -> Result<bool, String> {
    let state = app.state::<Arc<AppState>>();
    discard_devserver_window_in_state(state.inner(), window_id).await
}

/// Open a devserver workspace in the single webview: mint the window
/// record on the devserver's library, resolve the tenant URL through
/// the validated entry exchange, reinstall the gateway session
/// cookies, then navigate. Reached over the desktop bridge from the
/// launcher's `workspaces/open` route.
pub(crate) async fn open_devserver_workspace_impl(
    state: &Arc<AppState>,
    id: String,
    path: String,
    start_terminal: bool,
) -> Result<(), String> {
    mobile_auth::mobile_open_devserver(
        state,
        &id,
        chan_server::WindowKind::Workspace,
        Some(path),
        start_terminal,
    )
    .await
}

/// Mint a standalone terminal window on a connected devserver's
/// library and navigate the single webview to it (the launcher's
/// per-devserver New Terminal button). Reached over the desktop
/// bridge from the launcher's per-devserver `terminal` route.
pub(crate) async fn open_devserver_terminal_impl(
    state: &Arc<AppState>,
    id: String,
) -> Result<(), String> {
    mobile_auth::mobile_open_devserver(state, &id, chan_server::WindowKind::Terminal, None, false)
        .await
}

/// Forget (unmount) a workspace on a connected devserver via its management
/// API. Reached over the desktop bridge from the launcher's
/// `workspaces/{prefix}` DELETE route.
pub(crate) async fn forget_devserver_workspace_impl(
    state: &Arc<AppState>,
    id: String,
    prefix: String,
    force: bool,
) -> Result<chan_server::SetWorkspaceOnOutcome, String> {
    let conn = state
        .devservers
        .get(&id)
        .ok_or_else(|| format!("devserver {id} is not connected"))?;
    match devserver::forget_workspace(&conn, &devserver_route_prefix(&prefix), force).await {
        Ok(()) => {
            if let Err(e) = refresh_devserver_workspace_cache(state, &id, &conn).await {
                tracing::warn!(
                    devserver = %id,
                    error = %e,
                    "refreshing devserver workspaces after forget failed"
                );
            }
            Ok(chan_server::SetWorkspaceOnOutcome::Done { workspace: None })
        }
        Err(devserver::SetWorkspaceOnError::ActiveTerminals { active_terminals }) => {
            Ok(chan_server::SetWorkspaceOnOutcome::NeedsForce { active_terminals })
        }
        Err(devserver::SetWorkspaceOnError::Refused { message })
        | Err(devserver::SetWorkspaceOnError::Other { message }) => Err(message),
    }
}

/// Set a registered devserver workspace on or off, distinct from Forget
/// ([`forget_devserver_workspace_impl`]). Reached over the desktop bridge from
/// the launcher's `workspaces/on|off` routes.
pub(crate) async fn set_devserver_workspace_on_impl(
    state: &Arc<AppState>,
    id: String,
    prefix: String,
    on: bool,
    force: bool,
) -> Result<chan_server::SetWorkspaceOnOutcome, String> {
    let conn = state
        .devservers
        .get(&id)
        .ok_or_else(|| format!("devserver {id} is not connected"))?;
    match devserver::set_workspace_on(&conn, &devserver_route_prefix(&prefix), on, force).await {
        Ok(row) => {
            if let Err(e) = refresh_devserver_workspace_cache(state, &id, &conn).await {
                tracing::warn!(
                    devserver = %id,
                    error = %e,
                    "refreshing devserver workspaces after toggle failed"
                );
            }
            let workspace = if on {
                row.map(|row| {
                    to_launcher_workspace(&id, state.devserver_feed.library_id_of(&id), row)
                })
            } else {
                None
            };
            Ok(chan_server::SetWorkspaceOnOutcome::Done { workspace })
        }
        Err(devserver::SetWorkspaceOnError::ActiveTerminals { active_terminals }) => {
            Ok(chan_server::SetWorkspaceOnOutcome::NeedsForce { active_terminals })
        }
        Err(devserver::SetWorkspaceOnError::Refused { message })
        | Err(devserver::SetWorkspaceOnError::Other { message }) => Err(message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;
    use std::sync::Mutex;
    use tauri::Listener;
    use tracing_subscriber::prelude::*;

    #[test]
    fn default_filter_enables_shared_info_events() {
        let subscriber = tracing_subscriber::registry().with(default_log_filter());
        tracing::subscriber::with_default(subscriber, || {
            assert!(tracing::enabled!(tracing::Level::INFO));
            assert!(!tracing::enabled!(target: "unrelated_crate", tracing::Level::INFO));
            assert_eq!(
                tracing::enabled!(target: "chan_wireguard::proxy", tracing::Level::INFO),
                cfg!(feature = "diagnostic-log")
            );
            assert_eq!(
                tracing::enabled!(target: "chan_wireguard::wake", tracing::Level::INFO),
                cfg!(feature = "diagnostic-log")
            );
            assert!(!tracing::enabled!(target: "chan_wireguard::endpoint", tracing::Level::INFO));
        });
    }

    #[test]
    fn cookie_writer_for_origin_holds_only_its_origin_until_guard_drop() {
        let app = runtime_capability::tests::mock_mobile_app();
        assert!(cookie_writer_for_origin(app.handle(), "https://a.example")
            .unwrap_err()
            .contains("cookie state is unavailable"));
        let (_dir, state) = test_state();
        app.manage(state);
        let first = cookie_writer_for_origin(app.handle(), "https://a.example").unwrap();
        assert!(cookie_writer_for_origin(app.handle(), "https://a.example")
            .unwrap_err()
            .contains("previous gateway cookie write"));
        let other = cookie_writer_for_origin(app.handle(), "https://b.example").unwrap();
        drop(first);
        let same = cookie_writer_for_origin(app.handle(), "https://a.example").unwrap();
        drop((same, other));
    }

    #[tokio::test]
    async fn fake_platform_installs_cookies_and_failed_page_stop_still_returns_home() {
        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        let fake = Arc::new(platform::FakePlatform::default());
        state
            .platform
            .set(fake.clone())
            .map_err(|_| "already installed")
            .unwrap();
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let main = runtime_capability::tests::window_at(&app, "main", home.as_str());
        let origin = "https://fake-mobile.example";
        let gateway = devserver::GatewayConn::new(
            origin.into(),
            format!("{origin}/mobile/v1/devserver/entry"),
            origin.into(),
            "fake-pat".into(),
        );
        gateway.seed_fresh_session_for_test("fake-csrf");
        let conn = devserver::DevserverConn {
            https: false,
            host: "fake-mobile.example".into(),
            port: 443,
            token: String::new(),
            name: "fake".into(),
            gateway: Some(Box::new(gateway)),
        };
        devserver::install_gateway_webview_session(app.handle(), &conn, Some("main")).unwrap();
        assert_eq!(
            fake.calls.lock().unwrap()[0],
            format!("cookies:{origin}:test-gate:fake-csrf")
        );

        let remote: url::Url = format!("{origin}/notes").parse().unwrap();
        main.navigate(remote.clone()).unwrap();
        *state.main_url.lock().unwrap() = Some(remote);
        wireguard::select_for_test(&state, "gw:fake", origin);
        state.bump_native_policy_generation("gw:fake");
        fake.fail_stop
            .store(true, std::sync::atomic::Ordering::Relaxed);
        wireguard::stop_selected(app.handle(), &state, "gw:fake");
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !same_page(&main.url().unwrap(), &home) {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("failed native stop still returns home");
        assert!(fake
            .calls
            .lock()
            .unwrap()
            .contains(&"stop:main".to_string()));
        assert_eq!(main_is_launcher(app.handle()), Ok(true));
    }

    #[tokio::test]
    async fn forced_wireguard_return_parks_without_listener_proof() {
        let (_dir, state) = test_state();
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let origin = "https://proxy.example.test";
        let main = runtime_capability::tests::window_at(&app, "main", &format!("{origin}/notes"));
        wireguard::select_for_test(&state, "gw:unproved", origin);
        state.bump_native_policy_generation("gw:unproved");

        wireguard::stop_selected(app.handle(), &state, "gw:unproved");

        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while main.url().unwrap().scheme() != "data" {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("forced return must open the native unavailable page");
        state.cancel_listener_recovery();
    }

    /// The page generation `"main"` shows now: what the delivery script of
    /// the page showing now carries.
    fn current_page(state: &AppState) -> u64 {
        state.main_page_generation.load(Ordering::Acquire)
    }

    fn test_state() -> (tempfile::TempDir, Arc<AppState>) {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        (dir, Arc::new(AppState::with_store(store)))
    }

    #[tokio::test]
    async fn main_is_launcher_uses_recorded_url_without_reading_webview() {
        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let main = runtime_capability::tests::window_at(&app, "main", home.as_str());
        assert!(main_is_launcher(app.handle())
            .unwrap_err()
            .contains("URL is unavailable"));
        *state.main_url.lock().unwrap() = Some(home.clone());
        assert_eq!(main_is_launcher(app.handle()), Ok(true));
        main.navigate("https://example.com/notes".parse().unwrap())
            .unwrap();
        assert_eq!(
            main_is_launcher(app.handle()),
            Ok(true),
            "a WebView URL read would see a navigation absent from recorded state"
        );
        *state.main_url.lock().unwrap() = Some("https://example.com/notes".parse().unwrap());
        assert_eq!(main_is_launcher(app.handle()), Ok(false));

        let no_window = runtime_capability::tests::mock_mobile_app();
        no_window.manage(Arc::clone(&state));
        assert!(main_is_launcher(no_window.handle())
            .unwrap_err()
            .contains("main WebView"));
        let no_state = runtime_capability::tests::mock_mobile_app();
        assert!(main_is_launcher(no_state.handle())
            .unwrap_err()
            .contains("state"));
    }

    #[tokio::test]
    async fn finished_main_page_load_records_its_url() {
        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        let remote: url::Url = "https://example.com/notes".parse().unwrap();
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let main = runtime_capability::tests::window_at(&app, "main", home.as_str());
        let other = runtime_capability::tests::window_at(&app, "other", home.as_str());

        on_main_page_load(
            main.as_ref(),
            tauri::webview::PageLoadEvent::Started,
            &remote,
        );
        assert_eq!(current_page(&state), 1, "a load's start retires the page");
        on_main_page_load(
            other.as_ref(),
            tauri::webview::PageLoadEvent::Started,
            &remote,
        );
        on_main_page_load(
            other.as_ref(),
            tauri::webview::PageLoadEvent::Finished,
            &remote,
        );
        assert!(state.main_url.lock().unwrap().is_none());
        assert_eq!(current_page(&state), 1, "another webview is not main");
        on_main_page_load(
            main.as_ref(),
            tauri::webview::PageLoadEvent::Finished,
            &remote,
        );
        assert_eq!(*state.main_url.lock().unwrap(), Some(remote));
        assert_eq!(current_page(&state), 1);
        assert!(
            state.delivery_evals.lock().unwrap().is_empty(),
            "only the launcher gets the delivery script"
        );
        on_main_page_load(
            main.as_ref(),
            tauri::webview::PageLoadEvent::Finished,
            &home,
        );
        assert_eq!(*state.delivery_evals.lock().unwrap(), vec![1]);
    }

    /// Each native navigation of `"main"` retires the page it replaces as it
    /// is dispatched, before the next page's load starts.
    #[tokio::test]
    async fn every_native_navigation_of_main_retires_its_page() {
        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let remote: url::Url = "https://example.com/notes".parse().unwrap();
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let main = runtime_capability::tests::window_at(&app, "main", remote.as_str());

        reload_window_impl(&main, &state).await.unwrap();
        assert_eq!(current_page(&state), 1, "a reload");
        mobile_auth::navigate_main_to_launcher(&main, &state).unwrap();
        assert_eq!(current_page(&state), 2, "the way back to Computers");
        show_computers_unavailable(&main, &state);
        assert_eq!(current_page(&state), 3, "the Computers error page");
        let conn = devserver::DevserverConn {
            https: false,
            host: "example.com".into(),
            port: 443,
            token: String::new(),
            name: "remote".into(),
            gateway: None,
        };
        wireguard::navigate(
            app.handle(),
            &state,
            "gw:remote",
            &conn,
            main.clone(),
            remote,
            None,
        )
        .await
        .unwrap();
        assert_eq!(current_page(&state), 4, "a remote page");
    }

    #[tokio::test]
    async fn launcher_navigation_records_home_after_a_remote_page() {
        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        let remote: url::Url = "https://example.com/notes".parse().unwrap();
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let main = runtime_capability::tests::window_at(&app, "main", remote.as_str());
        *state.main_url.lock().unwrap() = Some(remote);

        mobile_auth::navigate_main_to_launcher(&main, &state).unwrap();
        assert_eq!(main.url().unwrap(), home);
        assert_eq!(*state.main_url.lock().unwrap(), Some(home));
    }

    #[tokio::test]
    async fn wireguard_navigation_records_its_remote_target() {
        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        let remote: url::Url = "https://example.com/notes".parse().unwrap();
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let main = runtime_capability::tests::window_at(&app, "main", home.as_str());
        *state.main_url.lock().unwrap() = Some(home.clone());
        let conn = devserver::DevserverConn {
            https: false,
            host: "example.com".into(),
            port: 443,
            token: String::new(),
            name: "remote".into(),
            gateway: None,
        };

        wireguard::navigate(
            app.handle(),
            &state,
            "gw:remote",
            &conn,
            main.clone(),
            remote.clone(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(main.url().unwrap(), remote);
        assert_eq!(*state.main_url.lock().unwrap(), Some(remote.clone()));

        let generation = state.native_policy_generation("gw:remote");
        let navigation_epoch = state.navigation_epoch.load(Ordering::Acquire);
        state.listeners_proved.store(true, Ordering::Release);
        mobile_auth::navigate_main_to_launcher(&main, &state).unwrap();
        assert!(wireguard::navigate_guarded(
            app.handle(),
            &state,
            "gw:remote",
            &conn,
            main.clone(),
            remote.clone(),
            wireguard::NavigationFence {
                operation_epoch: None,
                reconnect: Some((generation, navigation_epoch)),
            },
        )
        .await
        .is_err());
        assert_eq!(main.url().unwrap(), home);

        let navigation_epoch = state.navigation_epoch.load(Ordering::Acquire);
        state.bump_native_policy_generation("gw:remote");
        assert!(wireguard::navigate_guarded(
            app.handle(),
            &state,
            "gw:remote",
            &conn,
            main.clone(),
            remote,
            wireguard::NavigationFence {
                operation_epoch: None,
                reconnect: Some((generation, navigation_epoch)),
            },
        )
        .await
        .is_err());
        assert_eq!(main.url().unwrap(), home);
    }

    #[tokio::test]
    async fn back_to_computers_uses_recorded_state_when_webview_disagrees() {
        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        let remote: url::Url = "https://example.com/notes".parse().unwrap();
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let main = runtime_capability::tests::window_at(&app, "main", home.as_str());

        *state.main_url.lock().unwrap() = Some(remote.clone());
        back_to_computers(app.handle());
        assert_eq!(*state.main_url.lock().unwrap(), Some(home.clone()));
        main.navigate(remote.clone()).unwrap();
        back_to_computers(app.handle());
        assert_eq!(main.url().unwrap(), remote);
        assert_eq!(*state.main_url.lock().unwrap(), Some(home));
    }

    #[tokio::test]
    async fn back_to_computers_parks_without_listener_proof() {
        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let remote: url::Url = "https://example.com/notes".parse().unwrap();
        let main = runtime_capability::tests::window_at(&app, "main", remote.as_str());
        *state.main_url.lock().unwrap() = Some(remote);
        let epoch_before = state.navigation_epoch.load(Ordering::Acquire);

        back_to_computers(app.handle());

        assert_eq!(main.url().unwrap().scheme(), "data");
        assert!(state.navigation_epoch.load(Ordering::Acquire) > epoch_before);
        state.cancel_listener_recovery();
    }

    #[tokio::test]
    async fn shared_rostered_policy_requires_exact_persisted_trust() {
        let (_dir, state) = test_state();
        let gateway_id = "gw-feedface";
        let owner = "bob";
        let devserver_id = "d".repeat(64);
        let synth_id = gateway::synthesized_row_id(gateway_id, owner, &devserver_id);
        {
            let mut store = state.store.lock().unwrap();
            let mut cfg = store.get().unwrap();
            cfg.gateways.push(config::Gateway {
                id: gateway_id.into(),
                url: "https://id.example.test".into(),
                label: String::new(),
                enabled: true,
                added_at: 0,
                native_trust: Vec::new(),
                wireguard: None,
                wireguard_public_key: None,
                wireguard_key_file: None,
                wireguard_pending_enrollment: None,
                wireguard_enrolled_key: None,
                wireguard_enrollment: None,
                wireguard_cleanup: None,
                wireguard_protection: Default::default(),
                wireguard_hosts: Vec::new(),
            });
            store.save(&cfg).unwrap();
        }
        let discovery = devserver::GatewayDiscovery {
            kind: "chan-gateway".into(),
            api_version: 1,
            identity_origin: "https://id.example.test".into(),
            mobile_authorize_url: "https://id.example.test/mobile/authorize".into(),
            mobile_entry_url: "https://id.example.test/mobile/v1/devserver/entry".into(),
            mobile_roster_url: "https://id.example.test/mobile/v1/devservers".into(),
            devserver_proxy_origin: "https://devserver.example.test".into(),
            devserver_proxy_host_depth: 2,
            wireguard: None,
        };
        state.gateway_manager.seed_test_runtime(
            gateway_id,
            discovery.clone(),
            vec![gateway::RosterDevserver {
                owner_user_id: uuid::Uuid::from_u128(2),
                owner: owner.into(),
                devserver_id: devserver_id.clone(),
                label: "shared".into(),
                online: true,
                shared: true,
                proxy_origin: Some("https://bob--dddddddddddd.p1.devserver.example.test".into()),
            }],
        );

        let app = tauri::test::mock_app();
        assert_eq!(
            rostered_conn(
                app.handle(),
                &state,
                &synth_id,
                gateway_id,
                owner,
                &devserver_id
            )
            .await
            .unwrap_err(),
            NATIVE_TRUST_REQUIRED
        );

        config::set_native_trust(
            &state.store,
            gateway_id,
            uuid::Uuid::from_u128(3),
            "someone-else",
            &devserver_id,
            true,
        )
        .unwrap();
        assert_eq!(
            require_rostered_native_policy(&state, gateway_id, owner, &devserver_id).unwrap_err(),
            NATIVE_TRUST_REQUIRED,
            "trust for another owner must not widen the grant"
        );

        config::set_native_trust(
            &state.store,
            gateway_id,
            uuid::Uuid::from_u128(2),
            owner,
            &devserver_id,
            true,
        )
        .unwrap();
        assert!(require_rostered_native_policy_generation(
            &state,
            &synth_id,
            gateway_id,
            owner,
            &devserver_id,
            0
        )
        .is_ok());
        state.bump_native_policy_generation(&synth_id);
        assert!(
            require_rostered_native_policy_generation(
                &state,
                &synth_id,
                gateway_id,
                owner,
                &devserver_id,
                0
            )
            .unwrap_err()
            .contains("changed while connecting"),
            "bumped generation aborts an in-flight connect seam"
        );

        state
            .gateway_manager
            .seed_test_runtime(gateway_id, discovery, Vec::new());
        assert!(
            require_rostered_native_policy(&state, gateway_id, owner, &devserver_id)
                .unwrap_err()
                .contains("roster no longer contains"),
            "persisted trust must not outlive authenticated roster membership"
        );
    }

    #[tokio::test]
    async fn rostered_unauthorized_returns_before_its_row_policy_lock_is_released() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let stub = axum::Router::new().route(
            "/mobile/v1/devserver/entry",
            axum::routing::post(|| async { axum::http::StatusCode::UNAUTHORIZED }),
        );
        let server = tokio::spawn(async move {
            axum::serve(listener, stub).await.unwrap();
        });
        let (_dir, state) = test_state();
        let gateway_id = "gw-feedface";
        let devserver_id = "d".repeat(64);
        let id = gateway::synthesized_row_id(gateway_id, "alice", &devserver_id);
        {
            let mut store = state.store.lock().unwrap();
            let mut cfg = store.get().unwrap();
            cfg.gateways.push(config::Gateway {
                id: gateway_id.into(),
                url: origin.clone(),
                label: String::new(),
                enabled: true,
                added_at: 0,
                native_trust: Vec::new(),
                wireguard: None,
                wireguard_public_key: None,
                wireguard_key_file: None,
                wireguard_pending_enrollment: None,
                wireguard_enrolled_key: None,
                wireguard_enrollment: None,
                wireguard_cleanup: None,
                wireguard_protection: Default::default(),
                wireguard_hosts: Vec::new(),
            });
            store.save(&cfg).unwrap();
        }
        state.gateway_manager.seed_test_runtime(
            gateway_id,
            devserver::GatewayDiscovery {
                kind: "chan-gateway".into(),
                api_version: 1,
                identity_origin: origin.clone(),
                mobile_authorize_url: format!("{origin}/mobile/authorize"),
                mobile_entry_url: format!("{origin}/mobile/v1/devserver/entry"),
                mobile_roster_url: format!("{origin}/mobile/v1/devservers"),
                devserver_proxy_origin: "https://proxy.chan.app".into(),
                devserver_proxy_host_depth: 2,
                wireguard: None,
            },
            vec![gateway::RosterDevserver {
                owner_user_id: uuid::Uuid::from_u128(1),
                owner: "alice".into(),
                devserver_id: devserver_id.clone(),
                label: String::new(),
                online: true,
                shared: false,
                proxy_origin: None,
            }],
        );
        auth::test_gateway_pats().lock().unwrap().insert(
            origin.clone(),
            auth::StoredPat {
                id: "test-pat".into(),
                secret: "test-only".into(),
                label: "test".into(),
                expires_at: String::new(),
            },
        );
        let app = tauri::test::mock_app();
        let (signal, mut signals) = tokio::sync::mpsc::unbounded_channel();
        app.listen(serve::SERVES_CHANGED, move |_| {
            let _ = signal.send(());
        });
        let lock = state.native_policy_lock(&id);
        let guard = lock.lock().await;
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            rostered_conn(
                app.handle(),
                &state,
                &id,
                gateway_id,
                "alice",
                &devserver_id,
            ),
        )
        .await;
        if result.is_err() {
            drop(guard);
            server.abort();
            auth::test_gateway_pats().lock().unwrap().remove(&origin);
            panic!("rostered 401 must return while its caller holds the row policy lock");
        }
        let message = result.unwrap().expect_err("401 refuses the row connect");
        assert!(message.contains("sign-in is no longer valid"), "{message}");
        tokio::time::timeout(std::time::Duration::from_secs(5), signals.recv())
            .await
            .expect("401 must start the gateway cascade before the row lock is released")
            .expect("the gateway change listener remains live");
        assert!(state.gateway_manager.view(gateway_id).is_none());
        drop(guard);
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            gateway::cascade_disconnect(
                app.handle(),
                &state,
                gateway_id,
                gateway::CascadeReason::Unauthorized,
            ),
        )
        .await
        .expect("the cascade completes after the row lock is released");
        assert!(!auth::test_gateway_pats()
            .lock()
            .unwrap()
            .contains_key(&origin));
        server.abort();
    }

    #[tokio::test]
    async fn offline_rostered_row_notices_and_fails_the_connect() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let stub = axum::Router::new().route(
            "/mobile/v1/devserver/entry",
            axum::routing::post(|| async {
                axum::http::Response::builder()
                    .status(404)
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        r#"{"error":"not found","reason":"devserver_offline","label":"lap"}"#,
                    ))
                    .unwrap()
            }),
        );
        let server = tokio::spawn(async move {
            axum::serve(listener, stub).await.unwrap();
        });

        let ds64 = "d".repeat(64);
        let (_dir, state) = test_state();
        {
            let mut store = state.store.lock().unwrap();
            let mut cfg = store.get().unwrap();
            cfg.gateways.push(config::Gateway {
                id: "gw-feedface".into(),
                url: origin.clone(),
                label: String::new(),
                enabled: true,
                added_at: 0,
                native_trust: Vec::new(),
                wireguard: None,
                wireguard_public_key: None,
                wireguard_key_file: None,
                wireguard_pending_enrollment: None,
                wireguard_enrolled_key: None,
                wireguard_enrollment: None,
                wireguard_cleanup: None,
                wireguard_protection: Default::default(),
                wireguard_hosts: Vec::new(),
            });
            store.save(&cfg).unwrap();
        }
        state.gateway_manager.seed_test_runtime(
            "gw-feedface",
            devserver::GatewayDiscovery {
                kind: "chan-gateway".into(),
                api_version: 1,
                identity_origin: origin.clone(),
                mobile_authorize_url: format!("{origin}/mobile/authorize"),
                mobile_entry_url: format!("{origin}/mobile/v1/devserver/entry"),
                mobile_roster_url: format!("{origin}/mobile/v1/devservers"),
                devserver_proxy_origin: "https://proxy.chan.app".into(),
                devserver_proxy_host_depth: 2,
                wireguard: None,
            },
            vec![gateway::RosterDevserver {
                owner_user_id: uuid::Uuid::from_u128(1),
                owner: "alice".into(),
                devserver_id: ds64.clone(),
                label: String::new(),
                online: false,
                shared: false,
                proxy_origin: None,
            }],
        );
        auth::test_gateway_pats().lock().unwrap().insert(
            origin.clone(),
            auth::StoredPat {
                id: "pat-1".into(),
                secret: "s3cret".into(),
                label: "test".into(),
                expires_at: String::new(),
            },
        );
        let app = tauri::test::mock_app();
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        app.listen(gateway::LAUNCHER_NOTICE, move |event| {
            let _ = tx.send(event.payload().to_string());
        });

        let message = rostered_conn(
            app.handle(),
            &state,
            &format!("gw:feedface:alice:{ds64}"),
            "gw-feedface",
            "alice",
            &ds64,
        )
        .await
        .expect_err("offline entry fails the connect");
        assert!(message.contains("not currently connected"), "{message}");
        let payload = rx.try_recv().expect("offline notice emitted");
        let notice: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(notice["kind"], "info");
        assert_eq!(notice["source"]["type"], "devserver");

        auth::test_gateway_pats().lock().unwrap().remove(&origin);
        server.abort();
    }

    #[tokio::test]
    async fn rostered_conn_happy_path_builds_gateway_connection() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let identity_origin = format!("http://{addr}");
        let proxy_apex = format!("http://localtest.me:{}", addr.port());
        let proxy_origin = format!("http://alice--aaaaaaaaaaaa.p1.localtest.me:{}", addr.port());
        let response_proxy = proxy_origin.clone();
        let owner_user_id = uuid::Uuid::from_u128(7);
        let ds64 = "a".repeat(64);
        let ds64_route = ds64.clone();

        let router = axum::Router::new()
            .route(
                "/mobile/v1/devserver/entry",
                axum::routing::post(move || {
                    let proxy_origin = response_proxy.clone();
                    let ds64 = ds64_route.clone();
                    async move {
                        axum::Json(serde_json::json!({
                            "owner_user_id": owner_user_id,
                            "username": "alice",
                            "devserver_id": ds64,
                            "proxy_origin": proxy_origin,
                            "entry_exchange_url": format!("{proxy_origin}/_chan/entry"),
                            "entry_credential": "entry-cred-1",
                        }))
                    }
                }),
            )
            .route(
                "/_chan/entry",
                axum::routing::post(|| async {
                    axum::response::Response::builder()
                        .status(axum::http::StatusCode::SEE_OTHER)
                        .header("location", "/")
                        .header(
                            "set-cookie",
                            "__Host-devserver_gate=opaque-gate; Path=/; HttpOnly",
                        )
                        .header("set-cookie", "__Host-devserver_csrf=csrf-tok; Path=/")
                        .body(axum::body::Body::empty())
                        .unwrap()
                }),
            );
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });

        let (_dir, state) = test_state();
        let gateway_id = "gw-happy";
        {
            let mut store = state.store.lock().unwrap();
            let mut cfg = store.get().unwrap();
            cfg.gateways.push(config::Gateway {
                id: gateway_id.into(),
                url: identity_origin.clone(),
                label: "Prod Gateway".into(),
                enabled: true,
                added_at: 0,
                native_trust: Vec::new(),
                wireguard: None,
                wireguard_public_key: None,
                wireguard_key_file: None,
                wireguard_pending_enrollment: None,
                wireguard_enrolled_key: None,
                wireguard_enrollment: None,
                wireguard_cleanup: None,
                wireguard_protection: Default::default(),
                wireguard_hosts: Vec::new(),
            });
            store.save(&cfg).unwrap();
        }
        state.gateway_manager.seed_test_runtime(
            gateway_id,
            devserver::GatewayDiscovery {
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
            vec![gateway::RosterDevserver {
                owner_user_id,
                owner: "alice".into(),
                devserver_id: ds64.clone(),
                label: "workstation".into(),
                online: true,
                shared: false,
                proxy_origin: None,
            }],
        );
        auth::test_gateway_pats().lock().unwrap().insert(
            identity_origin.clone(),
            auth::StoredPat {
                id: "pat-happy".into(),
                secret: "secret-happy".into(),
                label: "happy".into(),
                expires_at: String::new(),
            },
        );

        let app = tauri::test::mock_app();
        let synth_id = gateway::synthesized_row_id(gateway_id, "alice", &ds64);
        let conn = rostered_conn(app.handle(), &state, &synth_id, gateway_id, "alice", &ds64)
            .await
            .expect("happy-path rostered connect builds DevserverConn");
        assert_eq!(conn.name, "workstation");
        assert_eq!(conn.port, addr.port());
        assert_eq!(conn.gateway.as_ref().unwrap().proxy_origin, proxy_origin);

        auth::test_gateway_pats()
            .lock()
            .unwrap()
            .remove(&identity_origin);
        server.abort();
    }

    #[tokio::test]
    async fn workspace_lifecycle_helpers_and_disconnected_refusals() {
        assert_eq!(devserver_route_prefix("notes-1a2b"), "/notes-1a2b");
        assert_eq!(devserver_route_prefix("/notes-1a2b"), "/notes-1a2b");

        let mapped = to_launcher_workspace(
            "gw:1",
            Some("lib-77".into()),
            devserver::DevserverWorkspaceRow {
                prefix: "/notes-1a2b".into(),
                path: "/srv/notes".into(),
                label: "notes".into(),
                on: true,
                status: chan_server::WorkspaceStatus::Running,
                error: None,
                url: "https://alice--disc.proxy.example/notes-1a2b/index.html".into(),
            },
        );
        assert_eq!(mapped.workspace_id, "notes-1a2b");
        assert_eq!(mapped.prefix, "notes-1a2b");
        assert_eq!(mapped.devserver_id.as_deref(), Some("gw:1"));
        assert_eq!(mapped.library_id.as_deref(), Some("lib-77"));

        let (_dir, state) = test_state();
        assert!(set_devserver_workspace_on_impl(
            &state,
            "gw:1".into(),
            "notes".into(),
            true,
            false
        )
        .await
        .unwrap_err()
        .contains("not connected"));
        assert!(
            forget_devserver_workspace_impl(&state, "gw:1".into(), "notes".into(), false)
                .await
                .unwrap_err()
                .contains("not connected")
        );
    }

    #[tokio::test]
    async fn set_and_forget_devserver_workspace_impl_map_outcomes() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = axum::Router::new()
            .route(
                "/api/library/workspaces/notes/on",
                axum::routing::post(|| async {
                    axum::Json(serde_json::json!({
                        "workspace_id": "notes",
                        "path": "/srv/notes",
                        "status": "running",
                        "error": null,
                        "label": "notes",
                        "on": true,
                        "library_id": "lib-1",
                        "devserver_id": null,
                        "prefix": "notes",
                    }))
                }),
            )
            .route(
                "/api/library/workspaces/notes/off",
                axum::routing::post(
                    |axum::Json(body): axum::Json<serde_json::Value>| async move {
                        if body.get("force").and_then(|v| v.as_bool()) == Some(true) {
                            axum::http::Response::builder()
                                .status(axum::http::StatusCode::NO_CONTENT)
                                .body(axum::body::Body::empty())
                                .unwrap()
                        } else {
                            axum::http::Response::builder()
                                .status(axum::http::StatusCode::CONFLICT)
                                .header("content-type", "application/json")
                                .body(axum::body::Body::from(
                                    r#"{"error":"live_terminals","active_terminals":2}"#,
                                ))
                                .unwrap()
                        }
                    },
                ),
            )
            .route(
                "/api/library/workspaces/notes",
                axum::routing::delete(|| async { axum::http::StatusCode::NO_CONTENT }),
            )
            .route(
                "/api/library/workspaces",
                axum::routing::get(|| async { axum::Json(Vec::<serde_json::Value>::new()) }),
            );
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });

        let (_dir, state) = test_state();
        let gw = devserver::GatewayConn::new(
            format!("http://{addr}"),
            format!("http://{addr}/mobile/v1/devserver/entry"),
            format!("http://{addr}"),
            "pat".into(),
        );
        gw.seed_fresh_session_for_test("csrf-ws");
        state.devservers.set(
            "gw:1".into(),
            devserver::DevserverConn {
                https: false,
                host: "127.0.0.1".into(),
                port: addr.port(),
                token: String::new(),
                name: "box".into(),
                gateway: Some(Box::new(gw)),
            },
        );
        state
            .devserver_feed
            .seed_library_id("gw:1".into(), "lib-1".into());

        let on_outcome =
            set_devserver_workspace_on_impl(&state, "gw:1".into(), "notes".into(), true, false)
                .await
                .unwrap();
        let chan_server::SetWorkspaceOnOutcome::Done { workspace } = on_outcome else {
            panic!("expected Done on mount");
        };
        let ws = workspace.expect("turn-on returns workspace row");
        assert_eq!(ws.prefix, "notes");
        assert_eq!(ws.devserver_id.as_deref(), Some("gw:1"));
        assert_eq!(ws.library_id.as_deref(), Some("lib-1"));

        let unforced_off =
            set_devserver_workspace_on_impl(&state, "gw:1".into(), "notes".into(), false, false)
                .await
                .unwrap();
        assert!(matches!(
            unforced_off,
            chan_server::SetWorkspaceOnOutcome::NeedsForce {
                active_terminals: 2
            }
        ));

        let forced_off =
            set_devserver_workspace_on_impl(&state, "gw:1".into(), "notes".into(), false, true)
                .await
                .unwrap();
        assert!(matches!(
            forced_off,
            chan_server::SetWorkspaceOnOutcome::Done { workspace: None }
        ));

        let forgotten =
            forget_devserver_workspace_impl(&state, "gw:1".into(), "notes".into(), true)
                .await
                .unwrap();
        assert!(matches!(
            forgotten,
            chan_server::SetWorkspaceOnOutcome::Done { workspace: None }
        ));

        server.abort();
    }

    fn sample_remote_record(
        library_id: &str,
        window_id: &str,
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

    #[tokio::test]
    async fn workspace_poll_does_not_replace_a_feed_opened_during_fetch() {
        let (entered_tx, mut entered_rx) = tokio::sync::mpsc::unbounded_channel();
        let release = Arc::new(tokio::sync::Notify::new());
        let release_handler = Arc::clone(&release);
        let live_tmux = chan_server::TmuxConnectionRecord {
            connection: "term/live".into(),
            library_id: "lib-live".into(),
            origin: chan_server::TmuxOrigin {
                program: "tmux".into(),
                command: None,
                local: true,
            },
            version: "3.4".into(),
            session: None,
            windows: Vec::new(),
            window_cap: 8,
            errors: Vec::new(),
            control_window: "w-live".into(),
        };
        let mut stale_tmux = live_tmux.clone();
        stale_tmux.connection = "term/stale".into();
        let router = axum::Router::new()
            .route(
                "/api/library/workspaces",
                axum::routing::get(|| async {
                    axum::Json(Vec::<chan_server::LauncherWorkspace>::new())
                }),
            )
            .route(
                "/api/library/windows",
                axum::routing::get(move || {
                    let release = Arc::clone(&release_handler);
                    let entered = entered_tx.clone();
                    async move {
                        let _ = entered.send(());
                        release.notified().await;
                        axum::Json(vec![sample_remote_record(
                            "lib-stale",
                            "w-stale",
                            chan_server::WindowKind::Workspace,
                        )])
                    }
                }),
            )
            .route(
                "/api/library/tmux",
                axum::routing::get(move || {
                    let rows = vec![stale_tmux.clone()];
                    async move { axum::Json(rows) }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let (_dir, state) = test_state();
        let origin = format!("http://127.0.0.1:{}", addr.port());
        let gateway = devserver::GatewayConn::new(
            origin.clone(),
            format!("{origin}/mobile/v1/devserver/entry"),
            origin,
            "pat-poll".into(),
        );
        gateway.seed_fresh_session_for_test("csrf-poll");
        let conn = devserver::DevserverConn {
            https: false,
            host: "127.0.0.1".into(),
            port: addr.port(),
            token: String::new(),
            name: "poll-box".into(),
            gateway: Some(Box::new(gateway)),
        };
        let id = "gw:poll-race".to_string();
        state.devservers.set(id.clone(), conn.clone());
        let snapshot = Arc::new(Mutex::new(state::DevserverWindowSnapshot::default()));
        state
            .devserver_feed
            .register_windows(id.clone(), Arc::clone(&snapshot));
        let cancel = state.replace_devserver_cancel(&id);
        spawn_devserver_poll(
            Arc::clone(&state),
            id,
            conn,
            Arc::clone(&snapshot),
            Vec::new(),
            cancel.clone(),
        );
        state.devserver_poll_resync.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(2), entered_rx.recv())
            .await
            .expect("workspace poll reached the window fetch")
            .expect("window fetch signal");
        {
            let mut snap = snapshot.lock().unwrap();
            snap.feed_open = true;
            snap.windows = vec![sample_remote_record(
                "lib-live",
                "w-live",
                chan_server::WindowKind::Workspace,
            )];
            snap.tmux_connections = vec![live_tmux];
        }
        let processed = state.devserver_poll_processed.notified();
        tokio::pin!(processed);
        processed.as_mut().enable();
        release.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(2), processed)
            .await
            .expect("workspace poll processed both stale responses");
        assert_eq!(snapshot.lock().unwrap().windows[0].window_id, "w-live");
        assert_eq!(
            snapshot.lock().unwrap().tmux_connections[0].connection,
            "term/live"
        );
        cancel.cancel();
        server.abort();
    }

    async fn install_test_embedded(
        state: &AppState,
    ) -> (tempfile::TempDir, Arc<tokio::sync::Notify>) {
        let lib_home = tempfile::tempdir().unwrap();
        let library = chan_workspace::Library::open_at(lib_home.path().join("library.toml"))
            .expect("open library");
        let embedded = crate::embedded::EmbeddedServer::for_tests(library).await;
        let notify = embedded.library_change_notify();
        embedded.install_devserver_feed(
            Arc::clone(&state.devserver_feed) as Arc<dyn chan_server::DevserverFeedSource>
        );
        let _ = state.embedded.set(embedded);
        (lib_home, notify)
    }

    fn query_map(url: &url::Url) -> std::collections::HashMap<String, String> {
        url.query_pairs().into_owned().collect()
    }

    #[tokio::test]
    async fn refresh_devserver_windows_updates_feed_and_signals_library_change() {
        use chan_server::DevserverFeedSource;

        let windows_store = Arc::new(Mutex::new(vec![sample_remote_record(
            "lib-1",
            "w-1",
            chan_server::WindowKind::Workspace,
        )]));
        let ws_get = Arc::clone(&windows_store);
        let router = axum::Router::new().route(
            "/api/library/windows",
            axum::routing::get(move || {
                let ws = Arc::clone(&ws_get);
                async move { axum::Json(ws.lock().unwrap().clone()) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let (_dir, state) = test_state();
        let (_lib_home, notify) = install_test_embedded(&state).await;
        let origin = format!("http://127.0.0.1:{}", addr.port());
        let gw = devserver::GatewayConn::new(
            origin.clone(),
            format!("{origin}/mobile/v1/devserver/entry"),
            origin,
            "pat".into(),
        );
        gw.seed_fresh_session_for_test("csrf-ref");
        let conn = devserver::DevserverConn {
            https: false,
            host: "127.0.0.1".into(),
            port: addr.port(),
            token: String::new(),
            name: "box".into(),
            gateway: Some(Box::new(gw)),
        };
        state.devservers.set("gw:1".into(), conn.clone());
        state.devserver_feed.register_windows(
            "gw:1".into(),
            Arc::new(Mutex::new(state::DevserverWindowSnapshot::default())),
        );
        state.devserver_feed.set_down("gw:1", true);

        let notified = notify.notified();
        refresh_devserver_windows(&state, "gw:1", &conn)
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), notified)
            .await
            .expect("first refresh clears down and notifies");
        assert_eq!(state.devserver_feed.windows().len(), 1);

        // Repeat with unchanged response must not fire a spurious change signal.
        refresh_devserver_windows(&state, "gw:1", &conn)
            .await
            .unwrap();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(80), notify.notified())
                .await
                .is_err(),
            "unchanged snapshot should not re-signal"
        );

        server.abort();
    }

    #[tokio::test]
    async fn refresh_and_connect_fetch_library_tmux_into_devserver_feed() {
        use chan_server::DevserverFeedSource;

        let tmux_record = chan_server::TmuxConnectionRecord {
            connection: "term/one".into(),
            library_id: "lib-tmux".into(),
            origin: chan_server::TmuxOrigin {
                program: "tmux".into(),
                command: Some("tmux -CC".into()),
                local: true,
            },
            version: "3.4".into(),
            session: Some(chan_server::TmuxSessionStatus {
                id: "$0".into(),
                name: "main".into(),
            }),
            windows: Vec::new(),
            window_cap: 8,
            errors: Vec::new(),
            control_window: "w-ctrl".into(),
        };
        let tmux_store = Arc::new(Mutex::new(vec![tmux_record.clone()]));
        let tmux_get = Arc::clone(&tmux_store);
        let ds64 = "c".repeat(64);
        let owner_user_id = uuid::Uuid::from_u128(9);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let proxy_origin = format!("http://alice--cccccccccccc.p1.localtest.me:{}", addr.port());
        let proxy_for_entry = proxy_origin.clone();
        let ds64_entry = ds64.clone();

        let router = axum::Router::new()
            .route(
                "/mobile/v1/devserver/entry",
                axum::routing::post(move || {
                    let ds64 = ds64_entry.clone();
                    let proxy_origin = proxy_for_entry.clone();
                    async move {
                        axum::Json(serde_json::json!({
                            "owner_user_id": owner_user_id,
                            "username": "alice",
                            "devserver_id": ds64,
                            "proxy_origin": proxy_origin,
                            "entry_exchange_url": format!("{proxy_origin}/_chan/entry"),
                            "entry_credential": "cred-tmux",
                        }))
                    }
                }),
            )
            .route(
                "/_chan/entry",
                axum::routing::post(|| async {
                    axum::response::Response::builder()
                        .status(axum::http::StatusCode::SEE_OTHER)
                        .header("location", "/")
                        .header(
                            "set-cookie",
                            "__Host-devserver_gate=gate-tmux; Path=/; HttpOnly; Max-Age=120",
                        )
                        .header(
                            "set-cookie",
                            "__Host-devserver_csrf=csrf-tmux; Path=/; Max-Age=120",
                        )
                        .body(axum::body::Body::empty())
                        .unwrap()
                }),
            )
            .route(
                "/api/library/workspaces",
                axum::routing::get(|| async {
                    axum::Json(Vec::<chan_server::LauncherWorkspace>::new())
                }),
            )
            .route(
                "/api/library/windows",
                axum::routing::get(|| async { axum::Json(Vec::<chan_server::WindowRecord>::new()) }),
            )
            .route(
                "/api/library/tmux",
                axum::routing::get(move || {
                    let store = Arc::clone(&tmux_get);
                    async move { axum::Json(store.lock().unwrap().clone()) }
                }),
            )
            .route(
                "/api/library/local-color",
                axum::routing::get(|| async { axum::Json(serde_json::json!({ "color": "#3b82f6" })) }),
            )
            .route(
                "/",
                axum::routing::get(|| async {
                    r#"<!doctype html><html><head><meta name="chan-launcher-host-os" content="linux"></head></html>"#
                }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let (_dir, state) = test_state();
        let (_lib_home, notify) = install_test_embedded(&state).await;
        let origin = format!("http://127.0.0.1:{}", addr.port());
        let gw = devserver::GatewayConn::new(
            origin.clone(),
            format!("{origin}/mobile/v1/devserver/entry"),
            origin,
            "pat".into(),
        );
        gw.seed_fresh_session_for_test("csrf-tmux");
        let conn = devserver::DevserverConn {
            https: false,
            host: "127.0.0.1".into(),
            port: addr.port(),
            token: String::new(),
            name: "box".into(),
            gateway: Some(Box::new(gw)),
        };
        state.devservers.set("gw:tmux".into(), conn.clone());
        state.devserver_feed.register_windows(
            "gw:tmux".into(),
            Arc::new(Mutex::new(state::DevserverWindowSnapshot::default())),
        );

        let notified = notify.notified();
        refresh_devserver_windows(&state, "gw:tmux", &conn)
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), notified)
            .await
            .expect("tmux refresh signals library change");
        assert_eq!(
            state.devserver_feed.tmux_connections(),
            vec![tmux_record.clone()]
        );
        assert_eq!(
            state.devserver_feed.library_id_of("gw:tmux").as_deref(),
            Some("lib-tmux")
        );

        // connect_rostered_devserver_inner also seeds tmux_connections on initial connect.
        let gateway_id = "gw-tmux2";
        {
            let mut store = state.store.lock().unwrap();
            let mut cfg = store.get().unwrap();
            cfg.gateways.push(config::Gateway {
                id: gateway_id.into(),
                url: format!("http://127.0.0.1:{}", addr.port()),
                label: "Gateway".into(),
                enabled: true,
                added_at: 0,
                native_trust: Vec::new(),
                wireguard: None,
                wireguard_public_key: None,
                wireguard_key_file: None,
                wireguard_pending_enrollment: None,
                wireguard_enrolled_key: None,
                wireguard_enrollment: None,
                wireguard_cleanup: None,
                wireguard_protection: Default::default(),
                wireguard_hosts: Vec::new(),
            });
            store.save(&cfg).unwrap();
        }
        let local_origin = format!("http://127.0.0.1:{}", addr.port());
        let proxy_apex = format!("http://localtest.me:{}", addr.port());
        state.gateway_manager.seed_test_runtime(
            gateway_id,
            devserver::GatewayDiscovery {
                kind: "chan-gateway".into(),
                api_version: 1,
                identity_origin: local_origin.clone(),
                mobile_authorize_url: format!("{local_origin}/mobile/authorize"),
                mobile_entry_url: format!("{local_origin}/mobile/v1/devserver/entry"),
                mobile_roster_url: format!("{local_origin}/mobile/v1/devservers"),
                devserver_proxy_origin: proxy_apex,
                devserver_proxy_host_depth: 2,
                wireguard: None,
            },
            vec![gateway::RosterDevserver {
                owner_user_id,
                owner: "alice".into(),
                devserver_id: ds64.clone(),
                label: "box".into(),
                online: true,
                shared: false,
                proxy_origin: None,
            }],
        );
        auth::test_gateway_pats().lock().unwrap().insert(
            local_origin.clone(),
            auth::StoredPat {
                id: "pat-tmux".into(),
                secret: "secret-tmux".into(),
                label: "tmux".into(),
                expires_at: String::new(),
            },
        );
        let app = runtime_capability::tests::mock_mobile_app();
        let synth_id = gateway::synthesized_row_id(gateway_id, "alice", &ds64);
        connect_devserver(app.handle().clone(), Arc::clone(&state), synth_id.clone())
            .await
            .expect("connect_devserver populates tmux_connections");
        assert!(state
            .devserver_feed
            .tmux_connections()
            .contains(&tmux_record));
        assert_eq!(
            state.devserver_feed.library_id_of(&synth_id).as_deref(),
            Some("lib-tmux")
        );

        auth::test_gateway_pats()
            .lock()
            .unwrap()
            .remove(&local_origin);
        server.abort();
    }

    #[test]
    fn native_vocabulary_returns_version_build_and_gateway_commands() {
        let app = tauri::test::mock_app();
        let vocab = native_vocabulary_for(app.handle());
        assert_eq!(vocab.version, app.package_info().version.to_string());
        assert_eq!(vocab.build, CHAN_IOS_BUILD_ID);
        let expected: Vec<String> = runtime_capability::GATEWAY_WINDOW_COMMANDS
            .iter()
            .map(|c| (*c).to_string())
            .collect();
        assert_eq!(vocab.commands, expected);
    }

    #[test]
    fn native_vocabulary_runs_as_an_async_command() {
        fn require_future<F: std::future::Future<Output = NativeVocabulary>>(
            _: impl Fn(tauri::AppHandle, tauri::WebviewWindow, Option<u32>) -> F,
        ) {
        }
        require_future(native_vocabulary);
    }

    #[tokio::test]
    async fn focus_library_window_validates_unhides_and_avoids_reloading_same_window() {
        let windows_store = Arc::new(Mutex::new(vec![
            {
                let mut r =
                    sample_remote_record("lib-1", "w-1", chan_server::WindowKind::Workspace);
                r.hidden = true;
                r
            },
            {
                let mut r = sample_remote_record("lib-1", "w-2", chan_server::WindowKind::Terminal);
                r.prefix = "/terminal".into();
                r.hidden = true;
                r
            },
        ]));
        let vis_hits = Arc::new(Mutex::new(Vec::<(String, bool)>::new()));
        let ws_get = Arc::clone(&windows_store);
        let ws_post = Arc::clone(&windows_store);
        let vis_r = Arc::clone(&vis_hits);

        let router = axum::Router::new()
            .route(
                "/api/library/windows",
                axum::routing::get(move || {
                    let ws = Arc::clone(&ws_get);
                    async move { axum::Json(ws.lock().unwrap().clone()) }
                }),
            )
            .route(
                "/api/library/windows/{id}/visibility",
                axum::routing::post(
                    move |axum::extract::Path(id): axum::extract::Path<String>,
                          axum::Json(body): axum::Json<serde_json::Value>| {
                        let ws = Arc::clone(&ws_post);
                        let vis = Arc::clone(&vis_r);
                        async move {
                            let hidden = body["hidden"].as_bool().unwrap_or(false);
                            vis.lock().unwrap().push((id.clone(), hidden));
                            if let Some(row) =
                                ws.lock().unwrap().iter_mut().find(|r| r.window_id == id)
                            {
                                row.hidden = hidden;
                            }
                            axum::http::StatusCode::NO_CONTENT
                        }
                    },
                ),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let (_dir, state) = test_state();
        let origin = format!("http://127.0.0.1:{}", addr.port());
        let gw = devserver::GatewayConn::new(
            origin.clone(),
            format!("{origin}/mobile/v1/devserver/entry"),
            origin.clone(),
            "pat".into(),
        );
        gw.seed_fresh_session_for_test("csrf-focus");
        state.devservers.set(
            "gw:1".into(),
            devserver::DevserverConn {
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
            Arc::new(Mutex::new(state::DevserverWindowSnapshot::from(
                windows_store.lock().unwrap().clone(),
            ))),
        );

        let app = tauri::test::mock_app();
        let start_url = format!("{origin}/notes/index.html?w=w-1&lib=lib-1");
        let main = tauri::WebviewWindowBuilder::new(
            &app,
            "main",
            tauri::WebviewUrl::External(start_url.parse().unwrap()),
        )
        .build()
        .unwrap();

        // Reject invalid window ids.
        assert!(
            focus_library_window_impl(app.handle(), &state, &main, String::new())
                .await
                .is_err()
        );
        assert!(
            focus_library_window_impl(app.handle(), &state, &main, "lib-1::w-2".into())
                .await
                .is_err()
        );

        // Focusing already-open w-1 unhides without reloading URL.
        focus_library_window_impl(app.handle(), &state, &main, "w-1".into())
            .await
            .unwrap();
        assert_eq!(main.url().unwrap().as_str(), start_url);
        assert_eq!(vis_hits.lock().unwrap().as_slice(), [("w-1".into(), false)]);
        assert!(
            !state
                .devserver_feed
                .record_for_window_id("w-1")
                .unwrap()
                .1
                .hidden
        );

        // Focusing w-2 unhides and navigates main to w-2.
        focus_library_window_impl(app.handle(), &state, &main, "w-2".into())
            .await
            .unwrap();
        assert_eq!(
            query_map(&main.url().unwrap()).get("w").map(String::as_str),
            Some("w-2")
        );
        assert!(
            !state
                .devserver_feed
                .record_for_window_id("w-2")
                .unwrap()
                .1
                .hidden
        );

        // Loopback origin is rejected.
        main.navigate("http://127.0.0.1:8471/?t=boot".parse().unwrap())
            .unwrap();
        assert!(
            focus_library_window_impl(app.handle(), &state, &main, "w-1".into())
                .await
                .is_err()
        );

        server.abort();
    }

    #[tokio::test]
    async fn create_library_window_and_open_new_window_handle_tmux_workspace_and_terminal() {
        let minted = Arc::new(Mutex::new(Vec::<chan_server::CreateWindow>::new()));
        let minted_r = Arc::clone(&minted);
        let router = axum::Router::new()
            .route(
                "/api/library/workspaces",
                axum::routing::get(|| async {
                    axum::Json(vec![chan_server::LauncherWorkspace {
                        workspace_id: "notes-1a2b".into(),
                        path: "/srv/notes".into(),
                        status: chan_server::WorkspaceStatus::Running,
                        error: None,
                        label: "notes".into(),
                        on: true,
                        library_id: Some("lib-1".into()),
                        devserver_id: None,
                        prefix: "notes-1a2b".into(),
                    }])
                }),
            )
            .route(
                "/api/library/windows",
                axum::routing::post(
                    move |axum::Json(req): axum::Json<chan_server::CreateWindow>| {
                        let minted = Arc::clone(&minted_r);
                        async move {
                            let idx = {
                                let mut guard = minted.lock().unwrap();
                                guard.push(req.clone());
                                guard.len()
                            };
                            let mut rec =
                                sample_remote_record("lib-1", &format!("w-new-{idx}"), req.kind);
                            rec.workspace_path = req.workspace_path;
                            rec.prefix = if req.kind == chan_server::WindowKind::Workspace {
                                "/notes-1a2b".into()
                            } else {
                                "/terminal".into()
                            };
                            axum::Json(rec)
                        }
                    },
                )
                .get(|| async { axum::Json(Vec::<chan_server::WindowRecord>::new()) }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let (_dir, state) = test_state();
        let origin = format!("http://127.0.0.1:{}", addr.port());
        let gw = devserver::GatewayConn::new(
            origin.clone(),
            format!("{origin}/mobile/v1/devserver/entry"),
            origin.clone(),
            "pat".into(),
        );
        gw.seed_fresh_session_for_test("csrf-create");
        state.devservers.set(
            "gw:1".into(),
            devserver::DevserverConn {
                https: false,
                host: "127.0.0.1".into(),
                port: addr.port(),
                token: String::new(),
                name: "box".into(),
                gateway: Some(Box::new(gw)),
            },
        );
        let mut ws_rec = sample_remote_record("lib-1", "w-ws", chan_server::WindowKind::Workspace);
        ws_rec.workspace_path = Some("/srv/notes".into());
        let mut tmux_rec =
            sample_remote_record("lib-1", "w-tmux", chan_server::WindowKind::Terminal);
        tmux_rec.tmux = Some(chan_server::TmuxWindowMark {
            connection: "c1".into(),
            control: false,
            user_label: false,
        });
        state.devserver_feed.register_windows(
            "gw:1".into(),
            Arc::new(Mutex::new(state::DevserverWindowSnapshot::from(vec![
                ws_rec, tmux_rec,
            ]))),
        );

        let app = tauri::test::mock_app();
        let main = tauri::WebviewWindowBuilder::new(
            &app,
            "main",
            tauri::WebviewUrl::External(
                format!("{origin}/notes-1a2b/index.html?w=w-tmux&lib=lib-1")
                    .parse()
                    .unwrap(),
            ),
        )
        .build()
        .unwrap();

        // Non-control tmux window dispatches app.tmux.newWindow without minting.
        open_new_window_impl(app.handle(), &state, &main)
            .await
            .unwrap();
        assert!(minted.lock().unwrap().is_empty());

        // Workspace window mints another window of the same workspace_path.
        main.navigate(
            format!("{origin}/notes-1a2b/index.html?w=w-ws&lib=lib-1")
                .parse()
                .unwrap(),
        )
        .unwrap();
        open_new_window_impl(app.handle(), &state, &main)
            .await
            .unwrap();
        assert_eq!(minted.lock().unwrap().len(), 1);
        assert_eq!(
            minted.lock().unwrap()[0].kind,
            chan_server::WindowKind::Workspace
        );
        assert_eq!(
            minted.lock().unwrap()[0].workspace_path.as_deref(),
            Some("/srv/notes")
        );
        assert_eq!(
            query_map(&main.url().unwrap()).get("w").map(String::as_str),
            Some("w-new-1")
        );

        // create_library_window resolves workspace_id to /srv/notes and navigates.
        create_library_window_impl(
            app.handle(),
            &state,
            &main,
            chan_server::WindowKind::Workspace,
            Some("notes-1a2b".into()),
        )
        .await
        .unwrap();
        assert_eq!(minted.lock().unwrap().len(), 2);
        assert_eq!(
            query_map(&main.url().unwrap()).get("w").map(String::as_str),
            Some("w-new-2")
        );

        server.abort();
    }

    #[tokio::test]
    async fn toggle_launcher_and_show_computers_and_abandon_and_reconnect_flow() {
        let (_dir, state) = test_state();
        let (_lib_home, _notify) = install_test_embedded(&state).await;
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();

        let app = tauri::test::mock_app();
        let main = tauri::WebviewWindowBuilder::new(
            &app,
            "main",
            tauri::WebviewUrl::External(home.clone()),
        )
        .build()
        .unwrap();

        // Loopback: toggle_launcher_panel is a no-op; remote-only commands refuse.
        toggle_launcher_panel_impl(&main, &state).unwrap();
        assert_eq!(main.url().unwrap(), home);
        assert!(show_computers_for_window_impl(&main, &state).await.is_err());
        abandon_devserver_for_window_impl(app.handle(), &state, &main)
            .await
            .expect("abandon returns to Computers even when no devserver is resolved");
        reconnect_devserver_for_window_impl(app.handle(), &state, &main)
            .await
            .expect_err("reconnect cannot acknowledge a missing devserver");

        // Navigate to a remote origin with ?lib=lib-1 (simulating a disconnected
        // devserver whose library_ids cache still remembers gw:1).
        state
            .devserver_feed
            .seed_library_id("gw:1".into(), "lib-1".into());
        let remote_url: url::Url =
            "https://alice--aaaa.proxy.example/notes/index.html?w=w-1&lib=lib-1"
                .parse()
                .unwrap();
        main.navigate(remote_url.clone()).unwrap();

        // show_computers_for_window navigates home and queues pending_show_card.
        show_computers_for_window_impl(&main, &state).await.unwrap();
        assert!(same_page(&main.url().unwrap(), &home));
        assert_eq!(
            *state.pending_show_card.lock().unwrap(),
            Some(Some("gw:1".to_string()))
        );

        // Delivery emits launcher-show-devserver-card once and clears the slot.
        let (card_tx, mut card_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        main.listen("launcher-show-devserver-card", move |event| {
            let _ = card_tx.send(event.payload().to_string());
        });
        mobile_deliver_pending_show_card_impl(app.handle(), &main, &state, current_page(&state))
            .unwrap();
        let payload = card_rx.try_recv().expect("card event emitted");
        let parsed: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(parsed["devserverId"], "gw:1");
        assert!(state.pending_show_card.lock().unwrap().is_none());
        // Second call is a no-op.
        mobile_deliver_pending_show_card_impl(app.handle(), &main, &state, current_page(&state))
            .unwrap();
        assert!(card_rx.try_recv().is_err());

        // toggle_launcher_panel from remote navigates home.
        main.navigate(remote_url.clone()).unwrap();
        toggle_launcher_panel_impl(&main, &state).unwrap();
        assert!(same_page(&main.url().unwrap(), &home));

        // abandon_devserver_for_window tears down, navigates home, and emits devserver-abandon.
        state.devservers.set(
            "gw:1".into(),
            devserver::DevserverConn {
                https: false,
                host: "127.0.0.1".into(),
                port: 9999,
                token: String::new(),
                name: "box".into(),
                gateway: None,
            },
        );
        let (teardown_tx, mut teardown_rx) = tokio::sync::mpsc::unbounded_channel();
        *state.teardown_observed_urls.lock().unwrap() = Some(teardown_tx);
        main.navigate(remote_url).unwrap();
        abandon_devserver_for_window_impl(app.handle(), &state, &main)
            .await
            .unwrap();
        assert_eq!(settle_abandon(&state).await, "gw:1");
        let teardown_url = teardown_rx
            .try_recv()
            .expect("Abandon teardown must report the current URL")
            .expect("main URL must be readable during teardown");
        assert!(
            same_page(&teardown_url, &home),
            "Abandon must navigate before teardown"
        );
        assert!(!state.devservers.is_connected("gw:1"));
        assert!(same_page(&main.url().unwrap(), &home));
    }

    /// Awaits the teardown the last Abandon spawned and returns the devserver id
    /// it emitted `devserver-abandon` for, once that emit returned. A Rust
    /// listener on the event is no witness here: Tauri parks an emit that meets
    /// another thread's emit on the same app and hands it to Rust listeners
    /// only at a later emit that finds one.
    async fn settle_abandon(state: &AppState) -> String {
        let teardown = state
            .abandon_teardown
            .lock()
            .unwrap()
            .take()
            .expect("Abandon recorded no teardown");
        tokio::time::timeout(std::time::Duration::from_secs(30), teardown)
            .await
            .expect("Abandon teardown still running after 30 s")
            .expect("Abandon teardown task panicked")
            .expect("Abandon's devserver-abandon emit failed")
    }

    /// The launcher's own events go out only while "main" shows a launcher
    /// that proved its listener on the current load: a devserver's page, a
    /// launcher still loading and a launcher being replaced hear none.
    /// A native navigation away from a listening launcher that fails before
    /// it commits (WebKit tells wry nothing) leaves the launcher showing.
    /// Once the WebView reports the launcher's URL again and no load has
    /// started, the launcher is proved again and hears its events. Nothing
    /// is proved while a navigation to another page is pending, after a load
    /// starts, or when the page left was no listening launcher.
    #[tokio::test]
    async fn a_launcher_a_failed_navigation_left_is_proved_again() {
        use std::sync::atomic::Ordering;
        use std::time::Duration;

        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        *state.uncommitted_check_every_for_test.lock().unwrap() = Some(Duration::from_millis(5));
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        let devserver: url::Url = "https://alice--aaaa.proxy.example/notes/index.html?w=w-1"
            .parse()
            .unwrap();
        let main = runtime_capability::tests::window_at(&app, "main", home.as_str());
        let heard = Arc::new(std::sync::Mutex::new(0usize));
        let count = Arc::clone(&heard);
        app.listen(serve::SERVES_CHANGED, move |_| *count.lock().unwrap() += 1);
        let prove = |generation| {
            mobile_deliver_pending_show_card_impl(app.handle(), &main, &state, generation).unwrap()
        };
        let evals = || state.delivery_evals.lock().unwrap().clone();
        let settle = || tokio::time::sleep(Duration::from_millis(60));
        prove(current_page(&state));
        refresh_launcher(app.handle(), &state);
        assert_eq!(*heard.lock().unwrap(), 1, "the listening launcher");

        // Pending: WebKit reports the URL being loaded.
        navigate_main(&main, &state, devserver.clone()).unwrap();
        let left = current_page(&state);
        settle().await;
        assert_eq!(evals(), Vec::<u64>::new(), "no proof while it is pending");
        refresh_launcher(app.handle(), &state);
        assert_eq!(
            *heard.lock().unwrap(),
            1,
            "a launcher being left hears nothing"
        );

        // Failed: WebKit reports the launcher's URL again, no load started.
        main.navigate(home.clone()).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while evals().is_empty() {
            assert!(
                std::time::Instant::now() < deadline,
                "the launcher was not proved again"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(evals(), vec![left]);
        prove(left);
        refresh_launcher(app.handle(), &state);
        assert_eq!(*heard.lock().unwrap(), 2, "the launcher proved again");

        // Committed: a load started, so nothing is proved.
        state.delivery_evals.lock().unwrap().clear();
        navigate_main(&main, &state, devserver.clone()).unwrap();
        state.main_page_generation.fetch_add(1, Ordering::AcqRel);
        main.navigate(home.clone()).unwrap();
        settle().await;
        assert_eq!(evals(), Vec::<u64>::new(), "a load started");

        // Left a page that was no listening launcher: nothing is proved.
        main.navigate(devserver).unwrap();
        state.main_page_generation.fetch_add(1, Ordering::AcqRel);
        navigate_main(&main, &state, home).unwrap();
        settle().await;
        assert_eq!(evals(), Vec::<u64>::new(), "the page left was no launcher");
    }

    /// A second native navigation dispatched while the first is still pending
    /// (a repeat tap, a reconnect) has left the same launcher, so a failure
    /// before it commits proves that launcher again too.
    #[tokio::test]
    async fn a_second_dispatch_before_the_first_commits_still_proves_the_launcher() {
        use std::time::Duration;

        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        *state.uncommitted_check_every_for_test.lock().unwrap() = Some(Duration::from_millis(5));
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        let devserver: url::Url = "https://alice--aaaa.proxy.example/notes/index.html?w=w-1"
            .parse()
            .unwrap();
        let main = runtime_capability::tests::window_at(&app, "main", home.as_str());
        mobile_deliver_pending_show_card_impl(app.handle(), &main, &state, current_page(&state))
            .unwrap();

        navigate_main(&main, &state, devserver.clone()).unwrap();
        navigate_main(&main, &state, devserver).unwrap();
        let second = current_page(&state);
        main.navigate(home).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while state.delivery_evals.lock().unwrap().is_empty() {
            assert!(
                std::time::Instant::now() < deadline,
                "the launcher the first dispatch left was not proved again"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(*state.delivery_evals.lock().unwrap(), vec![second]);
    }

    #[tokio::test]
    async fn launcher_events_reach_only_the_listening_launcher() {
        use std::sync::atomic::Ordering;

        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        let main = runtime_capability::tests::window_at(
            &app,
            "main",
            "https://alice--aaaa.proxy.example/notes/index.html?w=w-1",
        );
        let heard = Arc::new(std::sync::Mutex::new(Vec::<&'static str>::new()));
        for event in [
            gateway::LAUNCHER_NOTICE,
            serve::SERVES_CHANGED,
            "devserver-abandon",
        ] {
            let heard = Arc::clone(&heard);
            app.listen(event, move |_| heard.lock().unwrap().push(event));
        }
        let emit_each = || {
            gateway::emit_notice(
                app.handle(),
                "error",
                "gateway",
                "gw:1",
                "Work",
                "Gateway",
                "unreachable",
            );
            refresh_launcher(app.handle(), &state);
            emit_devserver_abandon(app.handle(), &state, "gw:1").unwrap();
        };
        emit_each();
        assert_eq!(
            *heard.lock().unwrap(),
            Vec::<&str>::new(),
            "a devserver's page"
        );
        main.navigate(home).unwrap();
        state.main_page_generation.fetch_add(1, Ordering::AcqRel);
        emit_each();
        assert_eq!(
            *heard.lock().unwrap(),
            Vec::<&str>::new(),
            "a loading launcher"
        );
        mobile_deliver_pending_show_card_impl(app.handle(), &main, &state, current_page(&state))
            .unwrap();
        emit_each();
        assert_eq!(
            *heard.lock().unwrap(),
            vec![
                gateway::LAUNCHER_NOTICE,
                serve::SERVES_CHANGED,
                "devserver-abandon"
            ],
            "the listening launcher"
        );
        heard.lock().unwrap().clear();
        state.main_page_generation.fetch_add(1, Ordering::AcqRel);
        emit_each();
        assert_eq!(
            *heard.lock().unwrap(),
            Vec::<&str>::new(),
            "a replaced launcher"
        );
    }

    /// Every emit of the phone apps goes through `emit_to_launcher`, save
    /// the two a devserver's page listens for: the recovery state and the
    /// terminal opacity. A new direct emit fails here until it is placed.
    #[test]
    fn only_the_recovery_state_and_opacity_skip_the_launcher_check() {
        let common = concat!(env!("CARGO_MANIFEST_DIR"), "/src");
        let mut direct = Vec::new();
        for dir in [
            common.to_string(),
            format!("{common}/../../ios/src"),
            format!("{common}/../../android/src"),
        ] {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.extension().and_then(|ext| ext.to_str()) != Some("rs") {
                    continue;
                }
                let text = std::fs::read_to_string(&path).unwrap();
                let production = ["mod tests {", "pub(crate) mod tests {", "pub mod tests {"]
                    .iter()
                    .fold(text.as_str(), |rest, module| {
                        rest.split(&format!("\n#[cfg(test)]\n{module}"))
                            .next()
                            .unwrap()
                    });
                let name = path.file_name().unwrap().to_string_lossy().into_owned();
                for line in production.lines().map(str::trim) {
                    if line.starts_with("//") {
                        continue;
                    }
                    if [
                        "emit(",
                        "emit_to(",
                        "emit_filter(",
                        "emit_str(",
                        "emit_str_to(",
                        "emit_str_filter(",
                    ]
                    .iter()
                    .any(|call| {
                        line.contains(&format!(".{call}")) || line.contains(&format!("::{call}"))
                    }) {
                        direct.push(format!("{name}: {line}"));
                    }
                }
            }
        }
        direct.sort();
        assert_eq!(
            direct,
            vec![
                "lib.rs: tauri::Emitter::emit(app, event, payload)",
                "mobile_auth.rs: let _ = tauri::Emitter::emit(app, \"mobile-recovery-state\", payload);",
                "terminal_opacity.rs: if let Err(e) = app.emit(EVENT, Payload { percent }) {",
            ]
        );
    }

    #[test]
    fn the_abandon_event_names_the_devserver() {
        let (_dir, state) = test_state();
        let app = runtime_capability::tests::mock_mobile_app();
        let (tx, rx) = std::sync::mpsc::channel();
        app.listen("devserver-abandon", move |event| {
            let _ = tx.send(event.payload().to_string());
        });
        emit_devserver_abandon(app.handle(), &state, "gw:1").unwrap();
        assert_eq!(rx.try_recv().as_deref(), Ok("\"gw:1\""));
    }

    #[tokio::test]
    async fn reconnect_devserver_for_window_reconnects_and_reopens_active_window() {
        let hold_workspaces = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let workspaces_entered = Arc::new(tokio::sync::Notify::new());
        let release_workspaces = Arc::new(tokio::sync::Notify::new());
        let hold_for_route = Arc::clone(&hold_workspaces);
        let entered_for_route = Arc::clone(&workspaces_entered);
        let release_for_route = Arc::clone(&release_workspaces);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let identity_origin = format!("http://{addr}");
        let proxy_apex = format!("http://localtest.me:{}", addr.port());
        let proxy_origin = format!("http://alice--bbbbbbbbbbbb.p1.localtest.me:{}", addr.port());
        let proxy_for_entry = proxy_origin.clone();
        let ds64 = "b".repeat(64);
        let ds64_entry = ds64.clone();

        let router = axum::Router::new()
            .route(
                "/mobile/v1/devserver/entry",
                axum::routing::post(move || {
                    let proxy_origin = proxy_for_entry.clone();
                    let ds64 = ds64_entry.clone();
                    async move {
                        axum::Json(serde_json::json!({
                            "owner_user_id": uuid::Uuid::from_u128(7),
                            "username": "alice",
                            "devserver_id": ds64,
                            "proxy_origin": proxy_origin,
                            "entry_exchange_url": format!("{proxy_origin}/_chan/entry"),
                            "entry_credential": "entry-cred-reconn",
                        }))
                    }
                }),
            )
            .route(
                "/_chan/entry",
                axum::routing::post(|| async {
                    axum::response::Response::builder()
                        .status(axum::http::StatusCode::SEE_OTHER)
                        .header("location", "/")
                        .header(
                            "set-cookie",
                            "__Host-devserver_gate=gate-reconn; Path=/; HttpOnly; Max-Age=120",
                        )
                        .header(
                            "set-cookie",
                            "__Host-devserver_csrf=csrf-reconn; Path=/; Max-Age=120",
                        )
                        .body(axum::body::Body::empty())
                        .unwrap()
                }),
            )
            .route(
                "/api/library/workspaces",
                axum::routing::get(move || {
                    let hold = Arc::clone(&hold_for_route);
                    let entered = Arc::clone(&entered_for_route);
                    let release = Arc::clone(&release_for_route);
                    async move {
                        if hold.load(Ordering::Acquire) {
                            entered.notify_one();
                            release.notified().await;
                        }
                        axum::Json(Vec::<chan_server::LauncherWorkspace>::new())
                    }
                }),
            )
            .route(
                "/api/library/windows",
                axum::routing::get(|| async {
                    let mut rec = sample_remote_record(
                        "lib-reconn",
                        "w-reopen",
                        chan_server::WindowKind::Workspace,
                    );
                    rec.prefix = "/notes".into();
                    axum::Json(vec![rec])
                }),
            )
            .route(
                "/api/library/local-color",
                axum::routing::get(|| async { axum::Json(serde_json::json!({ "color": "#223344" })) }),
            )
            .route(
                "/",
                axum::routing::get(|| async {
                    r#"<!doctype html><html><head><meta name="chan-launcher-host-os" content="linux"></head></html>"#
                }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let (_dir, state) = test_state();
        let (_lib_home, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let gateway_id = "gw-reconn";
        {
            let mut store = state.store.lock().unwrap();
            let mut cfg = store.get().unwrap();
            cfg.gateways.push(config::Gateway {
                id: gateway_id.into(),
                url: identity_origin.clone(),
                label: "Gateway".into(),
                enabled: true,
                added_at: 0,
                native_trust: Vec::new(),
                wireguard: None,
                wireguard_public_key: None,
                wireguard_key_file: None,
                wireguard_pending_enrollment: None,
                wireguard_enrolled_key: None,
                wireguard_enrollment: None,
                wireguard_cleanup: None,
                wireguard_protection: Default::default(),
                wireguard_hosts: Vec::new(),
            });
            store.save(&cfg).unwrap();
        }
        state.gateway_manager.seed_test_runtime(
            gateway_id,
            devserver::GatewayDiscovery {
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
            vec![gateway::RosterDevserver {
                owner_user_id: uuid::Uuid::from_u128(7),
                owner: "alice".into(),
                devserver_id: ds64.clone(),
                label: "workstation".into(),
                online: true,
                shared: false,
                proxy_origin: None,
            }],
        );
        auth::test_gateway_pats().lock().unwrap().insert(
            identity_origin.clone(),
            auth::StoredPat {
                id: "pat-reconn".into(),
                secret: "secret-reconn".into(),
                label: "reconn".into(),
                expires_at: String::new(),
            },
        );
        let synth_id = gateway::synthesized_row_id(gateway_id, "alice", &ds64);
        state
            .devserver_feed
            .seed_library_id(synth_id.clone(), "lib-reconn".into());

        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let stale_url = format!("{proxy_origin}/notes/index.html?w=w-reopen&lib=lib-reconn");
        let main = tauri::WebviewWindowBuilder::new(
            &app,
            "main",
            tauri::WebviewUrl::External(stale_url.parse().unwrap()),
        )
        .build()
        .unwrap();

        reconnect_devserver_for_window_impl(app.handle(), &state, &main)
            .await
            .expect("reconnect succeeds and reopens active window");

        assert!(state.devservers.is_connected(&synth_id));
        let reopened = main.url().unwrap();
        assert_eq!(reopened.origin().ascii_serialization(), proxy_origin);
        let q = query_map(&reopened);
        assert_eq!(q.get("w").map(String::as_str), Some("w-reopen"));
        assert_eq!(q.get("lib").map(String::as_str), Some("lib-reconn"));
        assert_eq!(q.get("pane").map(String::as_str), Some("#223344"));

        // If the window record no longer exists after reconnect, return home.
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        main.navigate(
            format!("{proxy_origin}/notes/index.html?w=w-gone&lib=lib-reconn")
                .parse()
                .unwrap(),
        )
        .unwrap();
        reconnect_devserver_for_window_impl(app.handle(), &state, &main)
            .await
            .expect("reconnect with gone window navigates home");
        assert!(same_page(&main.url().unwrap(), &home));

        state.remove_devserver(&synth_id);
        for restart in [true, false] {
            main.navigate(stale_url.parse().unwrap()).unwrap();
            *state.last_remote_origin.lock().unwrap() =
                Some((proxy_origin.clone(), synth_id.clone()));
            hold_workspaces.store(true, Ordering::Release);
            let app_for_connect = app.handle().clone();
            let state_for_connect = Arc::clone(&state);
            let main_for_connect = main.clone();
            let id_for_connect = synth_id.clone();
            let pending = tokio::spawn(async move {
                if restart {
                    reconnect_devserver_for_window_impl(
                        &app_for_connect,
                        &state_for_connect,
                        &main_for_connect,
                    )
                    .await
                } else {
                    connect_devserver(app_for_connect, state_for_connect, id_for_connect).await
                }
            });
            tokio::time::timeout(
                std::time::Duration::from_secs(3),
                workspaces_entered.notified(),
            )
            .await
            .expect("pending connect reached the held workspace response");
            abandon_devserver_for_window_impl(app.handle(), &state, &main)
                .await
                .expect("Abandon reaches Computers while a connect is pending");
            assert_eq!(settle_abandon(&state).await, synth_id);
            assert!(same_page(&main.url().unwrap(), &home));
            let feed_starts = state.feed_connect_starts.lock().unwrap().len();
            release_workspaces.notify_one();
            let result = tokio::time::timeout(std::time::Duration::from_secs(3), pending)
                .await
                .expect("pending connect settled after Abandon")
                .expect("pending task did not panic");
            assert!(
                result.is_err(),
                "Abandon must invalidate the pending connect"
            );
            assert!(!state.devservers.is_connected(&synth_id));
            assert!(state
                .devserver_feed
                .record_for_window_id("w-reopen")
                .is_none());
            assert_eq!(state.feed_connect_starts.lock().unwrap().len(), feed_starts);
            assert!(same_page(&main.url().unwrap(), &home));
        }

        // The final generation check must be atomic with registration: Abandon
        // can arrive after the last remote fetch and its preceding recheck.
        hold_workspaces.store(false, Ordering::Release);
        let commit_entered = Arc::new(tokio::sync::Notify::new());
        let commit_release = Arc::new(tokio::sync::Notify::new());
        *state.connect_before_commit.lock().unwrap() =
            Some((Arc::clone(&commit_entered), Arc::clone(&commit_release)));
        main.navigate(stale_url.parse().unwrap()).unwrap();
        *state.last_remote_origin.lock().unwrap() = Some((proxy_origin.clone(), synth_id.clone()));
        let app_for_connect = app.handle().clone();
        let state_for_connect = Arc::clone(&state);
        let main_for_connect = main.clone();
        let pending = tokio::spawn(async move {
            reconnect_devserver_for_window_impl(
                &app_for_connect,
                &state_for_connect,
                &main_for_connect,
            )
            .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(3), commit_entered.notified())
            .await
            .expect("connect reached its final registration seam");
        abandon_devserver_for_window_impl(app.handle(), &state, &main)
            .await
            .unwrap();
        assert_eq!(settle_abandon(&state).await, synth_id);
        let feed_starts = state.feed_connect_starts.lock().unwrap().len();
        commit_release.notify_one();
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(3), pending)
                .await
                .expect("late commit settled")
                .expect("late commit task did not panic")
                .is_err()
        );
        assert!(!state.devservers.is_connected(&synth_id));
        assert_eq!(state.feed_connect_starts.lock().unwrap().len(), feed_starts);
        assert!(same_page(&main.url().unwrap(), &home));
        *state.connect_before_commit.lock().unwrap() = None;
        hold_workspaces.store(true, Ordering::Release);

        // Abandon must cancel the registered feed before its own teardown:
        // hold that teardown at listener proof while the connect leaves commit.
        hold_workspaces.store(false, Ordering::Release);
        let after_commit_entered = Arc::new(tokio::sync::Notify::new());
        let after_commit_release = Arc::new(tokio::sync::Notify::new());
        *state.connect_after_commit.lock().unwrap() = Some((
            Arc::clone(&after_commit_entered),
            Arc::clone(&after_commit_release),
        ));
        state.remove_devserver(&synth_id);
        main.navigate(stale_url.parse().unwrap()).unwrap();
        *state.last_remote_origin.lock().unwrap() = Some((proxy_origin.clone(), synth_id.clone()));
        let proof_guard = state.listener_recovery_lock.lock().await;
        let app_for_connect = app.handle().clone();
        let state_for_connect = Arc::clone(&state);
        let main_for_connect = main.clone();
        let pending = tokio::spawn(async move {
            reconnect_devserver_for_window_impl(
                &app_for_connect,
                &state_for_connect,
                &main_for_connect,
            )
            .await
        });
        tokio::time::timeout(
            std::time::Duration::from_secs(3),
            after_commit_entered.notified(),
        )
        .await
        .expect("connection committed before the feed task starts");
        let feed_cancel = state
            .devserver_cancel_for_test(&synth_id)
            .expect("committed connection owns a feed cancel token");
        let app_for_abandon = app.handle().clone();
        let state_for_abandon = Arc::clone(&state);
        let main_for_abandon = main.clone();
        let abandoning = tokio::spawn(async move {
            abandon_devserver_for_window_impl(
                &app_for_abandon,
                &state_for_abandon,
                &main_for_abandon,
            )
            .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(3), feed_cancel.cancelled())
            .await
            .expect("Abandon cancels the committed feed before listener proof");
        assert!(state.devservers.is_connected(&synth_id));
        let feed_starts = state.feed_connect_starts.lock().unwrap().len();
        after_commit_release.notify_one();
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(3), pending)
                .await
                .expect("reconnect settled after feed cancellation")
                .expect("reconnect task did not panic")
                .is_err()
        );
        assert_eq!(state.feed_connect_starts.lock().unwrap().len(), feed_starts);
        drop(proof_guard);
        abandoning.await.unwrap().unwrap();
        assert_eq!(settle_abandon(&state).await, synth_id);
        assert!(!state.devservers.is_connected(&synth_id));
        assert!(same_page(&main.url().unwrap(), &home));
        *state.connect_after_commit.lock().unwrap() = None;

        // The generation belongs to the attempt's start, before it queues
        // behind another holder of this devserver's policy lock.
        state.remove_devserver(&synth_id);
        main.navigate(stale_url.parse().unwrap()).unwrap();
        *state.last_remote_origin.lock().unwrap() = Some((proxy_origin.clone(), synth_id.clone()));
        let policy_lock = state.native_policy_lock(&synth_id);
        let policy_guard = policy_lock.lock().await;
        let app_for_connect = app.handle().clone();
        let state_for_connect = Arc::clone(&state);
        let id_for_connect = synth_id.clone();
        let pending = tokio::spawn(async move {
            connect_devserver(app_for_connect, state_for_connect, id_for_connect).await
        });
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if state
                    .devserver_connecting
                    .lock()
                    .unwrap()
                    .contains(&synth_id)
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("connect reached the held policy lock");
        abandon_devserver_for_window_impl(app.handle(), &state, &main)
            .await
            .unwrap();
        assert_eq!(settle_abandon(&state).await, synth_id);
        drop(policy_guard);
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(3), pending)
                .await
                .expect("connect settled after policy lock released")
                .expect("connect task did not panic")
                .is_err()
        );
        assert!(!state.devservers.is_connected(&synth_id));
        assert!(same_page(&main.url().unwrap(), &home));
        hold_workspaces.store(true, Ordering::Release);

        // Computers, Close, and Back leave the connection usable, but a
        // reconnect started on their old page must not undo their navigation.
        for departure in ["computers", "close", "back"] {
            state.remove_devserver(&synth_id);
            main.navigate(stale_url.parse().unwrap()).unwrap();
            *state.last_remote_origin.lock().unwrap() =
                Some((proxy_origin.clone(), synth_id.clone()));
            let app_for_connect = app.handle().clone();
            let state_for_connect = Arc::clone(&state);
            let main_for_connect = main.clone();
            let pending = tokio::spawn(async move {
                reconnect_devserver_for_window_impl(
                    &app_for_connect,
                    &state_for_connect,
                    &main_for_connect,
                )
                .await
            });
            tokio::time::timeout(
                std::time::Duration::from_secs(3),
                workspaces_entered.notified(),
            )
            .await
            .expect("reconnect reached the held workspace response");
            match departure {
                "computers" => show_computers_for_window_impl(&main, &state).await.unwrap(),
                "close" => request_close_window_impl(&main, &state).await.unwrap(),
                _ => mobile_auth::navigate_main_to_launcher(&main, &state).unwrap(),
            }
            release_workspaces.notify_one();
            assert!(
                tokio::time::timeout(std::time::Duration::from_secs(3), pending)
                    .await
                    .expect("reconnect settled after navigation")
                    .expect("reconnect task did not panic")
                    .is_err()
            );
            assert!(same_page(&main.url().unwrap(), &home));
        }

        // Show and the Back command can wait for listener proof while a
        // reconnect answers. Their early epoch claim must win during that wait.
        for departure in ["computers", "back"] {
            state.remove_devserver(&synth_id);
            main.navigate(stale_url.parse().unwrap()).unwrap();
            *state.last_remote_origin.lock().unwrap() =
                Some((proxy_origin.clone(), synth_id.clone()));
            let proof_guard = state.listener_recovery_lock.lock().await;
            let app_for_connect = app.handle().clone();
            let state_for_connect = Arc::clone(&state);
            let main_for_connect = main.clone();
            let pending = tokio::spawn(async move {
                reconnect_devserver_for_window_impl(
                    &app_for_connect,
                    &state_for_connect,
                    &main_for_connect,
                )
                .await
            });
            tokio::time::timeout(
                std::time::Duration::from_secs(3),
                workspaces_entered.notified(),
            )
            .await
            .expect("reconnect reached the held workspace response");
            let epoch_before = state.navigation_epoch.load(Ordering::Acquire);
            let main_for_departure = main.clone();
            let state_for_departure = Arc::clone(&state);
            let app_for_departure = app.handle().clone();
            let leaving = tokio::spawn(async move {
                if departure == "computers" {
                    show_computers_for_window_impl(&main_for_departure, &state_for_departure).await
                } else {
                    mobile_auth::mobile_back_to_computers(
                        main_for_departure,
                        app_for_departure.state::<Arc<AppState>>(),
                    )
                    .await
                }
            });
            let claimed = tokio::time::timeout(std::time::Duration::from_secs(3), async {
                loop {
                    let current = state.navigation_epoch.load(Ordering::Acquire);
                    if current != epoch_before {
                        break current;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("departure claimed navigation before listener proof");
            assert!(!leaving.is_finished());
            release_workspaces.notify_one();
            assert!(
                tokio::time::timeout(std::time::Duration::from_secs(3), pending)
                    .await
                    .expect("reconnect settled during listener proof")
                    .expect("reconnect task did not panic")
                    .is_err()
            );
            assert_eq!(main.url().unwrap().as_str(), stale_url);
            assert_eq!(state.navigation_epoch.load(Ordering::Acquire), claimed);
            drop(proof_guard);
            leaving.await.unwrap().unwrap();
            assert!(same_page(&main.url().unwrap(), &home));
        }

        // The old request must stop when Abandon wins, so a new Connect from
        // Computers can reach the remote even while that old reply is held.
        for restart in [true, false] {
            state.remove_devserver(&synth_id);
            main.navigate(stale_url.parse().unwrap()).unwrap();
            *state.last_remote_origin.lock().unwrap() =
                Some((proxy_origin.clone(), synth_id.clone()));
            hold_workspaces.store(true, Ordering::Release);
            let app_for_old = app.handle().clone();
            let state_for_old = Arc::clone(&state);
            let main_for_old = main.clone();
            let id_for_old = synth_id.clone();
            let old = tokio::spawn(async move {
                if restart {
                    reconnect_devserver_for_window_impl(&app_for_old, &state_for_old, &main_for_old)
                        .await
                } else {
                    connect_devserver(app_for_old, state_for_old, id_for_old).await
                }
            });
            tokio::time::timeout(
                std::time::Duration::from_secs(3),
                workspaces_entered.notified(),
            )
            .await
            .expect("old connect reached the held workspace reply");
            abandon_devserver_for_window_impl(app.handle(), &state, &main)
                .await
                .unwrap();
            assert_eq!(settle_abandon(&state).await, synth_id);
            assert!(tokio::time::timeout(std::time::Duration::from_secs(2), old)
                .await
                .expect("Abandon must stop the old connect without a remote reply")
                .expect("old connect task did not panic")
                .is_err());
            assert!(!state
                .devserver_connecting
                .lock()
                .unwrap()
                .contains(&synth_id));
            let app_for_new = app.handle().clone();
            let state_for_new = Arc::clone(&state);
            let id_for_new = synth_id.clone();
            let new = tokio::spawn(async move {
                connect_devserver(app_for_new, state_for_new, id_for_new).await
            });
            tokio::time::timeout(
                std::time::Duration::from_secs(3),
                workspaces_entered.notified(),
            )
            .await
            .expect("new Connect reached the remote before the old reply was released");
            release_workspaces.notify_waiters();
            tokio::time::timeout(std::time::Duration::from_secs(3), new)
                .await
                .expect("new Connect settled")
                .expect("new Connect task did not panic")
                .expect("new Connect succeeded");
            assert!(state.devservers.is_connected(&synth_id));
        }

        // Disconnect during a first connect, before it commits: the teardown
        // finds no connection and no selected page, so only the disconnect's
        // own invalidation stops the commit.
        disconnect_devserver(app.handle(), &state, &synth_id).await;
        assert!(state.selected_wireguard.lock().unwrap().is_none());
        hold_workspaces.store(false, Ordering::Release);
        let commit_entered = Arc::new(tokio::sync::Notify::new());
        let commit_release = Arc::new(tokio::sync::Notify::new());
        *state.connect_before_commit.lock().unwrap() =
            Some((Arc::clone(&commit_entered), Arc::clone(&commit_release)));
        let connecting = tokio::spawn(connect_devserver(
            app.handle().clone(),
            Arc::clone(&state),
            synth_id.clone(),
        ));
        tokio::time::timeout(std::time::Duration::from_secs(3), commit_entered.notified())
            .await
            .expect("the first connect reached its commit");
        disconnect_devserver(app.handle(), &state, &synth_id).await;
        commit_release.notify_one();
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(3), connecting)
                .await
                .expect("the overtaken connect settled")
                .expect("the overtaken connect did not panic")
                .is_err(),
            "a gateway connect overtaken by a disconnect must not commit"
        );
        assert!(!state.devservers.is_connected(&synth_id));
        *state.connect_before_commit.lock().unwrap() = None;

        auth::test_gateway_pats()
            .lock()
            .unwrap()
            .remove(&identity_origin);
        server.abort();
    }

    #[tokio::test]
    async fn f3_f6_stopped_tunnel_refuses_reconnect_until_reconcile_saved_recovers() {
        use std::sync::atomic::Ordering;

        let peer_port_cell = Arc::new(std::sync::OnceLock::<u16>::new());
        let ds64 = "b".repeat(64);
        let owner_user_id = uuid::Uuid::from_u128(7);

        let router = axum::Router::new()
            .route(
                "/mobile/v1/devserver/entry",
                axum::routing::post({
                    let peer_port_cell = Arc::clone(&peer_port_cell);
                    let ds64 = ds64.clone();
                    move |axum::Json(req): axum::Json<serde_json::Value>| {
                        let peer_port_cell = Arc::clone(&peer_port_cell);
                        let ds64 = ds64.clone();
                        async move {
                            let path = req.get("path").and_then(|v| v.as_str()).unwrap_or("/");
                            let port = *peer_port_cell.get().expect("peer port set");
                            let proxy_origin =
                                format!("http://alice--bbbbbbbbbbbb.p1.localtest.me:{port}");
                            axum::Json(serde_json::json!({
                                "owner_user_id": owner_user_id,
                                "username": "alice",
                                "devserver_id": ds64,
                                "proxy_origin": proxy_origin,
                                "entry_exchange_url": format!("{proxy_origin}/_chan/entry"),
                                "entry_credential": format!("entry-cred-f3f6:{path}"),
                            }))
                        }
                    }
                }),
            )
            .route(
                "/_chan/entry",
                axum::routing::post(|body: String| async move {
                    let cred = url::form_urlencoded::parse(body.as_bytes())
                        .find(|(k, _)| k == "credential")
                        .map(|(_, v)| v.into_owned())
                        .expect("credential form field");
                    let location = cred
                        .strip_prefix("entry-cred-f3f6:")
                        .expect("expected entry credential prefix")
                        .to_string();
                    axum::response::Response::builder()
                        .status(axum::http::StatusCode::SEE_OTHER)
                        .header("location", location)
                        .header(
                            "set-cookie",
                            "__Host-devserver_gate=gate-f3f6; Path=/; HttpOnly; Max-Age=120",
                        )
                        .header(
                            "set-cookie",
                            "__Host-devserver_csrf=csrf-f3f6; Path=/; Max-Age=120",
                        )
                        .body(axum::body::Body::empty())
                        .unwrap()
                }),
            )
            .route(
                "/api/library/workspaces",
                axum::routing::get(|| async { axum::Json(Vec::<chan_server::LauncherWorkspace>::new()) }),
            )
            .route(
                "/api/library/windows",
                axum::routing::get(|| async {
                    let mut rec = sample_remote_record(
                        "lib-reconn",
                        "w-reopen",
                        chan_server::WindowKind::Workspace,
                    );
                    rec.prefix = "/notes".into();
                    axum::Json(vec![rec])
                }),
            )
            .route(
                "/api/library/local-color",
                axum::routing::get(|| async { axum::Json(serde_json::json!({ "color": "#223344" })) }),
            )
            .route(
                "/",
                axum::routing::get(|| async {
                    r#"<!doctype html><html><head><meta name="chan-launcher-host-os" content="linux"></head></html>"#
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let axum_addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(AppState::with_store(Arc::clone(&store)));
        let fabric = wireguard::tests::fabric().await;
        assert!(state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .is_ok());

        let gateway_id = "gw-f3f6";
        let client_key = wireguard_keys::generate(dir.path(), gateway_id).unwrap();
        let peer =
            wireguard::tests::start_loopback_peer_forwarder(&client_key.public_key, axum_addr)
                .await;
        peer_port_cell.set(peer.http_port).unwrap();

        let identity_origin = format!("http://{axum_addr}");
        let proxy_apex = format!("http://localtest.me:{}", peer.http_port);
        let proxy_origin = format!(
            "http://alice--bbbbbbbbbbbb.p1.localtest.me:{}",
            peer.http_port
        );

        let mut gw_cfg: config::Gateway = serde_json::from_value(serde_json::json!({
            "id": gateway_id,
            "url": identity_origin,
        }))
        .unwrap();
        gw_cfg.wireguard_public_key = Some(client_key.public_key.clone());
        gw_cfg.wireguard_enrolled_key = Some(client_key.public_key);
        gw_cfg.wireguard_key_file = Some(client_key.path.clone());
        gw_cfg.wireguard_enrollment = Some(config::WireguardEnrollment {
            key_file: client_key.path,
            addresses: vec!["10.7.0.2/32".into()],
            allowed_ips: vec!["10.7.0.1/32".into()],
            persistent_keepalive: Some(5),
            ingresses: vec![config::WireguardIngress {
                id: "p1".into(),
                endpoint: peer.endpoint.clone(),
                public_key: peer.public_key.clone(),
                hosts: vec![config::WireguardHost {
                    name: "*.p1.localtest.me".into(),
                    addresses: vec!["10.7.0.1".parse().unwrap()],
                }],
            }],
        });
        let prepared = wireguard::prepare(&gw_cfg);
        gw_cfg.wireguard_protection = prepared.protection;
        {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            cfg.gateways.push(gw_cfg);
            guard.save(&cfg).unwrap();
        }
        wireguard::reconcile_saved(&state, gateway_id).unwrap();
        fabric.settled_gateway(gateway_id).await.unwrap();

        state.gateway_manager.seed_test_runtime(
            gateway_id,
            devserver::GatewayDiscovery {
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
            vec![gateway::RosterDevserver {
                owner_user_id,
                owner: "alice".into(),
                devserver_id: ds64.clone(),
                label: "workstation".into(),
                online: true,
                shared: false,
                proxy_origin: None,
            }],
        );
        auth::test_gateway_pats().lock().unwrap().insert(
            identity_origin.clone(),
            auth::StoredPat {
                id: "pat-f3f6".into(),
                secret: "secret-f3f6".into(),
                label: "f3f6".into(),
                expires_at: String::new(),
            },
        );
        let (_lib_home, _notify) = install_test_embedded(&state).await;

        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let main = tauri::WebviewWindowBuilder::new(
            &app,
            "main",
            tauri::WebviewUrl::External("http://127.0.0.1:8471/?t=boot".parse().unwrap()),
        )
        .build()
        .unwrap();
        let synth_id = gateway::synthesized_row_id(gateway_id, "alice", &ds64);

        devserver::with_test_wireguard_http(fabric.address(), async {
            connect_devserver(app.handle().clone(), Arc::clone(&state), synth_id.clone())
                .await
                .expect("initial rostered connect over WireGuard");
            let rec = state
                .devserver_feed
                .record_for_window_id("w-reopen")
                .expect("w-reopen in feed")
                .1;
            mobile_auth::mobile_open_existing_window_with_app(
                app.handle(),
                &state,
                &synth_id,
                &rec,
            )
            .await
            .expect("open existing window over WireGuard");
            assert!(state
                .devservers
                .get(&synth_id)
                .unwrap()
                .gateway
                .as_ref()
                .unwrap()
                .access
                .is_some());
            assert!(peer.hits.load(Ordering::Relaxed) > 0);
            assert_eq!(
                main.url().unwrap().origin().ascii_serialization(),
                proxy_origin
            );

            // Stop p1's WireGuard tunnel; reconnect must fail closed with STOPPED.
            fabric
                .shut_down_ingress_for_test(gateway_id, &format!("{gateway_id}/p1"))
                .await;
            assert_eq!(
                fabric.view(gateway_id).0.as_deref(),
                Some("stopped; connect the gateway again")
            );
            let remote_before_err = main.url().unwrap();
            let epoch_before_err = state
                .navigation_epoch
                .load(std::sync::atomic::Ordering::Acquire);
            let err = reconnect_devserver_for_window_impl(app.handle(), &state, &main)
                .await
                .expect_err("reconnect must fail closed while tunnel is stopped");
            assert!(err.contains("stopped; connect the gateway again"), "{err}");
            assert!(!state.devservers.is_connected(&synth_id));
            assert_eq!(
                main.url().unwrap(),
                remote_before_err,
                "failed WireGuard reconnect must keep main on the remote DisconnectOverlay page"
            );
            assert!(
                state.selected_wireguard.lock().unwrap().is_some(),
                "failed WireGuard reconnect must keep selected_wireguard intact"
            );

            // Recover via reconcile_saved and reconnect cleanly without bouncing via loopback.
            wireguard::reconcile_saved(&state, gateway_id).unwrap();
            fabric.settled_gateway(gateway_id).await.unwrap();

            let hits_before = peer.hits.load(Ordering::Relaxed);
            reconnect_devserver_for_window_impl(app.handle(), &state, &main)
                .await
                .expect("reconnect succeeds after tunnel recovery");
            assert!(state.devservers.is_connected(&synth_id));
            assert!(state
                .devservers
                .get(&synth_id)
                .unwrap()
                .gateway
                .as_ref()
                .unwrap()
                .access
                .is_some());
            assert_eq!(
                state
                    .navigation_epoch
                    .load(std::sync::atomic::Ordering::Acquire),
                epoch_before_err + 1,
                "successful WireGuard reconnect must navigate directly without bouncing via loopback"
            );
            let reopened = main.url().unwrap();
            assert_eq!(reopened.origin().ascii_serialization(), proxy_origin);
            let q = query_map(&reopened);
            assert_eq!(q.get("w").map(String::as_str), Some("w-reopen"));
            assert_eq!(q.get("lib").map(String::as_str), Some("lib-reconn"));
            assert_eq!(q.get("pane").map(String::as_str), Some("#223344"));
            assert!(peer.hits.load(Ordering::Relaxed) > hits_before);
        })
        .await;

        auth::test_gateway_pats()
            .lock()
            .unwrap()
            .remove(&identity_origin);
        server.abort();
    }

    #[tokio::test]
    async fn f6_f7_create_mutate_close_and_focus_observe_shared_feed() {
        let mut seed_rec =
            sample_remote_record("lib-1", "w-seed", chan_server::WindowKind::Workspace);
        seed_rec.prefix = "/notes-1a2b".into();
        let windows_store = Arc::new(Mutex::new(vec![seed_rec]));

        let router = axum::Router::new()
            .route(
                "/api/library/workspaces",
                axum::routing::get(|| async {
                    axum::Json(vec![chan_server::LauncherWorkspace {
                        workspace_id: "notes-1a2b".into(),
                        path: "/srv/notes".into(),
                        status: chan_server::WorkspaceStatus::Running,
                        error: None,
                        label: "notes".into(),
                        on: true,
                        library_id: Some("lib-1".into()),
                        devserver_id: None,
                        prefix: "notes-1a2b".into(),
                    }])
                }),
            )
            .route(
                "/api/library/windows",
                axum::routing::post({
                    let windows_store = Arc::clone(&windows_store);
                    move |axum::Json(req): axum::Json<chan_server::CreateWindow>| {
                        let windows_store = Arc::clone(&windows_store);
                        async move {
                            let mut rec = sample_remote_record("lib-1", "w-new-1", req.kind);
                            rec.workspace_path = req.workspace_path;
                            rec.prefix = "/notes-1a2b".into();
                            rec.hidden = false;
                            windows_store.lock().unwrap().push(rec.clone());
                            axum::Json(rec)
                        }
                    }
                })
                .get({
                    let windows_store = Arc::clone(&windows_store);
                    move || {
                        let windows_store = Arc::clone(&windows_store);
                        async move { axum::Json(windows_store.lock().unwrap().clone()) }
                    }
                }),
            )
            .route(
                "/api/library/windows/{id}/visibility",
                axum::routing::post({
                    let windows_store = Arc::clone(&windows_store);
                    move |axum::extract::Path(id): axum::extract::Path<String>,
                          axum::Json(body): axum::Json<serde_json::Value>| {
                        let windows_store = Arc::clone(&windows_store);
                        async move {
                            let hidden = body["hidden"].as_bool().unwrap_or(false);
                            if let Some(row) = windows_store
                                .lock()
                                .unwrap()
                                .iter_mut()
                                .find(|r| r.window_id == id)
                            {
                                row.hidden = hidden;
                            }
                            axum::http::StatusCode::NO_CONTENT
                        }
                    }
                }),
            )
            .route(
                "/api/library/windows/{id}/label",
                axum::routing::put({
                    let windows_store = Arc::clone(&windows_store);
                    move |axum::extract::Path(id): axum::extract::Path<String>,
                          axum::Json(body): axum::Json<serde_json::Value>| {
                        let windows_store = Arc::clone(&windows_store);
                        async move {
                            let label = body["label"].as_str().unwrap_or("").to_string();
                            if let Some(row) = windows_store
                                .lock()
                                .unwrap()
                                .iter_mut()
                                .find(|r| r.window_id == id)
                            {
                                row.label = label;
                            }
                            axum::http::StatusCode::NO_CONTENT
                        }
                    }
                }),
            )
            .route(
                "/api/library/windows/{id}",
                axum::routing::delete({
                    let windows_store = Arc::clone(&windows_store);
                    move |axum::extract::Path(id): axum::extract::Path<String>| {
                        let windows_store = Arc::clone(&windows_store);
                        async move {
                            let mut guard = windows_store.lock().unwrap();
                            let before = guard.len();
                            guard.retain(|r| r.window_id != id);
                            if guard.len() < before {
                                axum::http::StatusCode::NO_CONTENT
                            } else {
                                axum::http::StatusCode::NOT_FOUND
                            }
                        }
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let (_dir, state) = test_state();
        let (_lib_home, notify) = install_test_embedded(&state).await;
        let origin = format!("http://127.0.0.1:{}", addr.port());
        let gw = devserver::GatewayConn::new(
            origin.clone(),
            format!("{origin}/mobile/v1/devserver/entry"),
            origin.clone(),
            "pat".into(),
        );
        gw.seed_fresh_session_for_test("csrf-f6f7");
        state.devservers.set(
            "gw:1".into(),
            devserver::DevserverConn {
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
            Arc::new(Mutex::new(state::DevserverWindowSnapshot::from(
                windows_store.lock().unwrap().clone(),
            ))),
        );

        let app = tauri::test::mock_app();
        let seed_url = format!("{origin}/notes-1a2b/index.html?w=w-seed&lib=lib-1");
        let main = tauri::WebviewWindowBuilder::new(
            &app,
            "main",
            tauri::WebviewUrl::External(seed_url.parse().unwrap()),
        )
        .build()
        .unwrap();

        // 1. Create via single-webview command -> feed + notify + navigation.
        let notified = notify.notified();
        create_library_window_impl(
            app.handle(),
            &state,
            &main,
            chan_server::WindowKind::Workspace,
            Some("notes-1a2b".into()),
        )
        .await
        .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), notified)
            .await
            .expect("create notifies library change");
        assert!(state
            .devserver_feed
            .record_for_window_id("w-new-1")
            .is_some());
        assert_eq!(
            query_map(&main.url().unwrap()).get("w").map(String::as_str),
            Some("w-new-1")
        );

        // 2. Hide via remote window_ops -> feed reflects hidden == true + notify.
        let notified = notify.notified();
        window_ops::hide_remote_window(&state, "gw:1", "w-new-1")
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), notified)
            .await
            .expect("hide notifies library change");
        assert!(
            state
                .devserver_feed
                .record_for_window_id("w-new-1")
                .unwrap()
                .1
                .hidden
        );

        // 3. Rename via remote window_ops -> feed reflects label + notify.
        let notified = notify.notified();
        window_ops::set_remote_window_label(&state, "w-new-1", "Renamed-Pair")
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), notified)
            .await
            .expect("label notifies library change");
        assert_eq!(
            state
                .devserver_feed
                .record_for_window_id("w-new-1")
                .unwrap()
                .1
                .label,
            "Renamed-Pair"
        );

        // 4. Focus from w-seed -> observes hidden == true in feed, unhides, preserves label, navigates.
        main.navigate(seed_url.parse().unwrap()).unwrap();
        let notified = notify.notified();
        focus_library_window_impl(app.handle(), &state, &main, "w-new-1".into())
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), notified)
            .await
            .expect("focus unhide notifies library change");
        let focused_rec = state
            .devserver_feed
            .record_for_window_id("w-new-1")
            .unwrap()
            .1;
        assert!(!focused_rec.hidden);
        assert_eq!(focused_rec.label, "Renamed-Pair");
        assert_eq!(
            query_map(&main.url().unwrap()).get("w").map(String::as_str),
            Some("w-new-1")
        );

        // 5. Close via discard_devserver_window_in_state -> removes from feed + focus fails.
        let notified = notify.notified();
        assert!(discard_devserver_window_in_state(&state, "w-new-1")
            .await
            .unwrap());
        tokio::time::timeout(std::time::Duration::from_secs(2), notified)
            .await
            .expect("discard notifies library change");
        assert!(state
            .devserver_feed
            .record_for_window_id("w-new-1")
            .is_none());
        let missing_err = focus_library_window_impl(app.handle(), &state, &main, "w-new-1".into())
            .await
            .expect_err("focusing closed window must fail");
        assert!(
            missing_err.contains("window w-new-1 was not found"),
            "{missing_err}"
        );

        server.abort();
    }

    #[tokio::test]
    async fn f6_f8_show_computers_card_delivery_and_launcher_toggle() {
        // Platform crates assert the generated ACL; this shared test owns
        // navigation and card delivery.
        const EXACT_ORIGIN: &str = "https://alice--f6f8aabbccdd.p1.proxy.chan.app";
        const REMOTE_PAGE: &str =
            "https://alice--f6f8aabbccdd.p1.proxy.chan.app/notes/index.html?w=w-1&lib=lib-1";

        let app = runtime_capability::tests::mock_mobile_app();
        let (_dir, state) = test_state();
        let (_lib_home, _notify) = install_test_embedded(&state).await;
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();

        let main = runtime_capability::tests::window_at(&app, "main", home.as_str());
        let other = runtime_capability::tests::window_at(&app, "other", REMOTE_PAGE);

        // Navigate main to remote origin, seed remote tracking + WireGuard selection + feed.
        state
            .devserver_feed
            .seed_library_id("gw:1".into(), "lib-1".into());
        main.navigate(REMOTE_PAGE.parse().unwrap()).unwrap();
        wireguard::select_for_test(&state, "gw:1", EXACT_ORIGIN);
        *state.last_remote_origin.lock().unwrap() =
            Some((EXACT_ORIGIN.to_string(), "gw:1".to_string()));
        let epoch_before = state
            .navigation_epoch
            .load(std::sync::atomic::Ordering::Acquire);

        show_computers_for_window_impl(&main, &state).await.unwrap();
        assert!(same_page(&main.url().unwrap(), &home));
        assert!(
            state
                .navigation_epoch
                .load(std::sync::atomic::Ordering::Acquire)
                > epoch_before
        );
        assert!(state.selected_wireguard.lock().unwrap().is_none());
        assert!(state.last_remote_origin.lock().unwrap().is_none());
        assert_eq!(
            *state.pending_show_card.lock().unwrap(),
            Some(Some("gw:1".to_string()))
        );

        // Card delivery rejects non-main and non-loopback, then emits once on main at home.
        assert!(mobile_deliver_pending_show_card_impl(
            app.handle(),
            &other,
            &state,
            current_page(&state)
        )
        .is_err());
        main.navigate(REMOTE_PAGE.parse().unwrap()).unwrap();
        assert!(mobile_deliver_pending_show_card_impl(
            app.handle(),
            &main,
            &state,
            current_page(&state)
        )
        .is_err());

        main.navigate(home.clone()).unwrap();
        let (card_tx, mut card_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        main.listen("launcher-show-devserver-card", move |event| {
            let _ = card_tx.send(event.payload().to_string());
        });
        mobile_deliver_pending_show_card_impl(app.handle(), &main, &state, current_page(&state))
            .unwrap();
        let payload = card_rx.try_recv().expect("card event emitted");
        let parsed: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(parsed["devserverId"], "gw:1");
        assert!(state.pending_show_card.lock().unwrap().is_none());
        mobile_deliver_pending_show_card_impl(app.handle(), &main, &state, current_page(&state))
            .unwrap();
        assert!(card_rx.try_recv().is_err());

        // toggle_launcher_panel returns home from remote and resets epoch/state, then is a no-op on loopback.
        main.navigate(REMOTE_PAGE.parse().unwrap()).unwrap();
        wireguard::select_for_test(&state, "gw:1", EXACT_ORIGIN);
        *state.last_remote_origin.lock().unwrap() =
            Some((EXACT_ORIGIN.to_string(), "gw:1".to_string()));
        let epoch_remote = state
            .navigation_epoch
            .load(std::sync::atomic::Ordering::Acquire);
        toggle_launcher_panel_impl(&main, &state).unwrap();
        assert!(same_page(&main.url().unwrap(), &home));
        let epoch_home = state
            .navigation_epoch
            .load(std::sync::atomic::Ordering::Acquire);
        assert!(epoch_home > epoch_remote);
        assert!(state.selected_wireguard.lock().unwrap().is_none());
        assert!(state.last_remote_origin.lock().unwrap().is_none());

        toggle_launcher_panel_impl(&main, &state).unwrap();
        assert!(same_page(&main.url().unwrap(), &home));
        assert_eq!(
            state
                .navigation_epoch
                .load(std::sync::atomic::Ordering::Acquire),
            epoch_home
        );
    }

    #[tokio::test]
    async fn show_computers_switches_to_a_proved_origin_when_its_port_is_taken() {
        let (_dir, state) = test_state();
        let library_home = tempfile::tempdir().unwrap();
        let library =
            chan_workspace::Library::open_at(library_home.path().join("library.toml")).unwrap();
        let embedded = embedded::EmbeddedServer::for_tests_listening(library).await;
        let addr = embedded.addr();
        state
            .embedded
            .set(embedded)
            .map_err(|_| "already installed")
            .unwrap();
        let app = runtime_capability::tests::mock_mobile_app();
        let remote = "https://alice--aaaa.proxy.example/notes/index.html?w=w-1&lib=lib-1";
        let main = runtime_capability::tests::window_at(&app, "main", remote);
        app.manage(Arc::clone(&state));
        *state.last_remote_origin.lock().unwrap() =
            Some(("https://alice--aaaa.proxy.example".into(), "gw:1".into()));
        state.embedded().unwrap().stop_listener_for_test().await;
        let blocker = embedded::bind_test_port_with_retry(addr).unwrap();
        tokio::time::timeout(
            std::time::Duration::from_secs(3),
            show_computers_for_window_impl(&main, &state),
        )
        .await
        .unwrap()
        .unwrap();
        assert_ne!(state.embedded().unwrap().addr(), addr);
        assert_eq!(
            main.url().unwrap(),
            mobile_auth::mobile_launcher_url(&state).unwrap()
        );
        assert!(state.listeners_proved.load(Ordering::Acquire));
        assert!(state.last_listener_restart.lock().unwrap().1.is_some());
        drop(blocker);
    }

    #[tokio::test]
    async fn abandon_uses_a_fresh_proved_launcher_origin() {
        let (_dir, state) = test_state();
        let library_dir = tempfile::tempdir().unwrap();
        let server = embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(library_dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state.embedded.set(server).ok().unwrap();
        let fabric = wireguard::tests::fabric().await;
        state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .ok()
            .unwrap();
        let addr = state.embedded().unwrap().addr();
        state.embedded().unwrap().stop_listener_for_test().await;
        let blocker = embedded::bind_test_port_with_retry(addr).unwrap();
        fabric.queue_proxy_probe_for_test(Ok(true));
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let main =
            runtime_capability::tests::window_at(&app, "main", "https://remote.example/notes");

        abandon_devserver_for_window_impl(app.handle(), &state, &main)
            .await
            .unwrap();
        assert_ne!(state.embedded().unwrap().addr(), addr);
        assert_eq!(
            main.url().unwrap(),
            mobile_auth::mobile_launcher_url(&state).unwrap()
        );
        assert!(state.listeners_proved.load(Ordering::Acquire));
        drop(blocker);
    }

    #[tokio::test]
    async fn native_reload_reissues_the_current_url_without_page_javascript() {
        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let app = runtime_capability::tests::mock_mobile_app();
        let remote = "https://alice--aaaa.proxy.example/notes/index.html?w=w-1&lib=lib-1";
        let main = runtime_capability::tests::window_at(&app, "main", remote);
        reload_window_impl(&main, &state).await.unwrap();
        assert_eq!(main.url().unwrap().as_str(), remote);
        assert_eq!(
            state.main_url.lock().unwrap().as_ref().unwrap().as_str(),
            remote
        );
        assert!(reload_window_impl(&main, &state)
            .await
            .unwrap_err()
            .contains("too recently"));
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        main.navigate(home.clone()).unwrap();
        reload_window_impl(&main, &state).await.unwrap();
        assert_eq!(main.url().unwrap(), home);
    }

    #[tokio::test]
    async fn suspended_unproved_launcher_blocks_back_toggle_and_close() {
        use std::sync::atomic::Ordering;

        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        let app = runtime_capability::tests::mock_mobile_app();
        let remote: url::Url = "https://example.test/notes".parse().unwrap();
        let main = runtime_capability::tests::window_at(&app, "main", remote.as_str());
        *state.main_url.lock().unwrap() = Some(remote.clone());
        app.manage(Arc::clone(&state));
        state.listeners_proved.store(true, Ordering::Release);
        mobile_auth::suspend_mobile(app.handle()).unwrap();
        assert!(!state.listeners_proved.load(Ordering::Acquire));

        back_to_computers(app.handle());
        assert_eq!(main.url().unwrap().scheme(), "data");
        assert!(toggle_launcher_panel_impl(&main, &state).is_err());
        assert_eq!(main.url().unwrap().scheme(), "data");
        assert!(request_close_window_impl(&main, &state).await.is_err());
        assert_eq!(main.url().unwrap().scheme(), "data");
        assert!(!state.listeners_proved.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn launcher_reload_requires_a_fresh_embedded_proof() {
        use std::sync::atomic::Ordering;

        let (dir, state) = test_state();
        let embedded = embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state
            .embedded
            .set(embedded)
            .map_err(|_| "installed")
            .unwrap();
        let app = runtime_capability::tests::mock_mobile_app();
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        let main = runtime_capability::tests::window_at(&app, "main", home.as_str());
        app.manage(Arc::clone(&state));
        mobile_auth::suspend_mobile(app.handle()).unwrap();
        assert!(!state.listeners_proved.load(Ordering::Acquire));
        reload_window_impl(&main, &state).await.unwrap();
        assert!(state.listeners_proved.load(Ordering::Acquire));
        assert_eq!(main.url().unwrap(), home);

        let server = state.embedded().unwrap();
        let old_addr = server.addr();
        let old_bearer = server.launcher_token();
        server.stop_listener_for_test().await;
        let holder = embedded::bind_test_port_with_retry(old_addr).unwrap();
        *state.last_reload.lock().unwrap() = None;
        reload_window_impl(&main, &state).await.unwrap();
        assert_ne!(server.addr(), old_addr);
        assert_ne!(server.launcher_token(), old_bearer);
        assert_eq!(
            main.url().unwrap(),
            mobile_auth::mobile_launcher_url(&state).unwrap()
        );
        assert_ne!(main.url().unwrap(), home);
        assert!(state.listeners_proved.load(Ordering::Acquire));
        drop(holder);
    }

    #[tokio::test]
    async fn native_reload_ignores_remote_token_flag_and_uses_current_page() {
        let (_dir, state) = test_state();
        let app = runtime_capability::tests::mock_mobile_app();
        let first = "https://alice--aaaa.proxy.example/notes";
        let second = "https://bob--bbbb.proxy.example/workspace";
        let main = runtime_capability::tests::window_at(&app, "main", first);
        app.manage(Arc::clone(&state));
        reload_window(main.clone(), app.state(), Some(true))
            .await
            .unwrap();
        assert_eq!(main.url().unwrap().as_str(), first);
        main.navigate(second.parse().unwrap()).unwrap();
        reload_window(main.clone(), app.state(), Some(false))
            .await
            .unwrap();
        assert_eq!(main.url().unwrap().as_str(), second);
        assert!(reload_window(main.clone(), app.state(), Some(true))
            .await
            .unwrap_err()
            .contains("too recently"));
    }

    #[tokio::test]
    async fn f1_f9_context_boot_webview_and_embedded_launcher_align() {
        // The platform crates pin their context identifiers and versions.
        let app = runtime_capability::tests::mock_mobile_app();
        let (_dir, state) = test_state();
        let lib_home = tempfile::tempdir().unwrap();
        let library = chan_workspace::Library::open_at(lib_home.path().join("library.toml"))
            .expect("open library");
        let embedded = embedded::EmbeddedServer::for_tests_listening(library).await;
        embedded.install_devserver_feed(
            Arc::clone(&state.devserver_feed) as Arc<dyn chan_server::DevserverFeedSource>
        );
        let _ = state.embedded.set(embedded);
        let embedded = state.embedded().expect("embedded server installed");
        let launcher_url = mobile_auth::mobile_launcher_url(&state).unwrap();

        let main = tauri::WebviewWindowBuilder::new(
            &app,
            "main",
            tauri::WebviewUrl::External(launcher_url.clone()),
        )
        .build()
        .unwrap();

        let vocab = native_vocabulary_for(app.handle());
        assert_eq!(vocab.version, app.package_info().version.to_string());
        let expected_cmds: Vec<String> = runtime_capability::GATEWAY_WINDOW_COMMANDS
            .iter()
            .map(|c| (*c).to_string())
            .collect();
        assert_eq!(vocab.commands, expected_cmds);

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let windows_url = format!("http://{}/api/library/windows", embedded.addr());
        let authed = client
            .get(&windows_url)
            .bearer_auth(embedded.launcher_token())
            .send()
            .await
            .unwrap();
        assert_eq!(authed.status(), reqwest::StatusCode::OK);
        let unauthed = client.get(&windows_url).send().await.unwrap();
        assert_eq!(unauthed.status(), reqwest::StatusCode::UNAUTHORIZED);

        assert_eq!(main.url().unwrap(), launcher_url);
    }

    #[tokio::test]
    async fn reconnect_devserver_for_window_unauthorized_cascade_clears_selected_and_returns_home()
    {
        use std::sync::atomic::{AtomicBool, Ordering};

        let reject_entry = Arc::new(AtomicBool::new(false));
        let peer_port_cell = Arc::new(std::sync::OnceLock::<u16>::new());
        let ds64 = "e".repeat(64);
        let owner_user_id = uuid::Uuid::from_u128(11);

        let router = axum::Router::new()
            .route(
                "/mobile/v1/devserver/entry",
                axum::routing::post({
                    let reject_entry = Arc::clone(&reject_entry);
                    let peer_port_cell = Arc::clone(&peer_port_cell);
                    let ds64 = ds64.clone();
                    move || {
                        let reject_entry = Arc::clone(&reject_entry);
                        let peer_port_cell = Arc::clone(&peer_port_cell);
                        let ds64 = ds64.clone();
                        async move {
                            if reject_entry.load(Ordering::Acquire) {
                                return axum::response::Response::builder()
                                    .status(axum::http::StatusCode::UNAUTHORIZED)
                                    .body(axum::body::Body::empty())
                                    .unwrap();
                            }
                            let port = *peer_port_cell.get().expect("peer port set");
                            let proxy_origin =
                                format!("http://alice--eeeeeeeeeeee.p1.localtest.me:{port}");
                            let body = serde_json::json!({
                                "owner_user_id": owner_user_id,
                                "username": "alice",
                                "devserver_id": ds64,
                                "proxy_origin": proxy_origin,
                                "entry_exchange_url": format!("{proxy_origin}/_chan/entry"),
                                "entry_credential": "entry-cred-unauth",
                            });
                            axum::response::Response::builder()
                                .status(axum::http::StatusCode::OK)
                                .header("content-type", "application/json")
                                .body(axum::body::Body::from(body.to_string()))
                                .unwrap()
                        }
                    }
                }),
            )
            .route(
                "/_chan/entry",
                axum::routing::post(|| async {
                    axum::response::Response::builder()
                        .status(axum::http::StatusCode::SEE_OTHER)
                        .header("location", "/")
                        .header(
                            "set-cookie",
                            "__Host-devserver_gate=gate-unauth; Path=/; HttpOnly; Max-Age=120",
                        )
                        .header(
                            "set-cookie",
                            "__Host-devserver_csrf=csrf-unauth; Path=/; Max-Age=120",
                        )
                        .body(axum::body::Body::empty())
                        .unwrap()
                }),
            )
            .route(
                "/api/library/workspaces",
                axum::routing::get(|| async {
                    axum::Json(Vec::<chan_server::LauncherWorkspace>::new())
                }),
            )
            .route(
                "/api/library/windows",
                axum::routing::get(|| async {
                    let mut rec = sample_remote_record(
                        "lib-unauth",
                        "w-unauth",
                        chan_server::WindowKind::Workspace,
                    );
                    rec.prefix = "/notes".into();
                    axum::Json(vec![rec])
                }),
            )
            .route(
                "/api/library/local-color",
                axum::routing::get(|| async { axum::Json(serde_json::json!({ "color": "#223344" })) }),
            )
            .route(
                "/",
                axum::routing::get(|| async {
                    r#"<!doctype html><html><head><meta name="chan-launcher-host-os" content="linux"></head></html>"#
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let axum_addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(AppState::with_store(Arc::clone(&store)));
        let fabric = wireguard::tests::fabric().await;
        assert!(state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .is_ok());

        let gateway_id = "gw-unauth";
        let client_key = wireguard_keys::generate(dir.path(), gateway_id).unwrap();
        let peer =
            wireguard::tests::start_loopback_peer_forwarder(&client_key.public_key, axum_addr)
                .await;
        peer_port_cell.set(peer.http_port).unwrap();

        let identity_origin = format!("http://{axum_addr}");
        let proxy_apex = format!("http://localtest.me:{}", peer.http_port);
        let proxy_origin = format!(
            "http://alice--eeeeeeeeeeee.p1.localtest.me:{}",
            peer.http_port
        );

        let mut gw_cfg: config::Gateway = serde_json::from_value(serde_json::json!({
            "id": gateway_id,
            "url": identity_origin,
        }))
        .unwrap();
        gw_cfg.wireguard_public_key = Some(client_key.public_key.clone());
        gw_cfg.wireguard_enrolled_key = Some(client_key.public_key);
        gw_cfg.wireguard_key_file = Some(client_key.path.clone());
        gw_cfg.wireguard_enrollment = Some(config::WireguardEnrollment {
            key_file: client_key.path,
            addresses: vec!["10.7.0.2/32".into()],
            allowed_ips: vec!["10.7.0.1/32".into()],
            persistent_keepalive: Some(5),
            ingresses: vec![config::WireguardIngress {
                id: "p1".into(),
                endpoint: peer.endpoint.clone(),
                public_key: peer.public_key.clone(),
                hosts: vec![config::WireguardHost {
                    name: "*.p1.localtest.me".into(),
                    addresses: vec!["10.7.0.1".parse().unwrap()],
                }],
            }],
        });
        let prepared = wireguard::prepare(&gw_cfg);
        gw_cfg.wireguard_protection = prepared.protection;
        {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            cfg.gateways.push(gw_cfg);
            guard.save(&cfg).unwrap();
        }
        wireguard::reconcile_saved(&state, gateway_id).unwrap();
        fabric.settled_gateway(gateway_id).await.unwrap();

        state.gateway_manager.seed_test_runtime(
            gateway_id,
            devserver::GatewayDiscovery {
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
            vec![gateway::RosterDevserver {
                owner_user_id,
                owner: "alice".into(),
                devserver_id: ds64.clone(),
                label: "workstation".into(),
                online: true,
                shared: false,
                proxy_origin: None,
            }],
        );
        auth::test_gateway_pats().lock().unwrap().insert(
            identity_origin.clone(),
            auth::StoredPat {
                id: "pat-unauth".into(),
                secret: "secret-unauth".into(),
                label: "unauth".into(),
                expires_at: String::new(),
            },
        );
        let (_lib_home, _notify) = install_test_embedded(&state).await;
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();

        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let main = tauri::WebviewWindowBuilder::new(
            &app,
            "main",
            tauri::WebviewUrl::External(home.clone()),
        )
        .build()
        .unwrap();
        let synth_id = gateway::synthesized_row_id(gateway_id, "alice", &ds64);

        devserver::with_test_wireguard_http(fabric.address(), async {
            connect_devserver(app.handle().clone(), Arc::clone(&state), synth_id.clone())
                .await
                .expect("initial rostered connect over WireGuard");
            let rec = state
                .devserver_feed
                .record_for_window_id("w-unauth")
                .expect("w-unauth in feed")
                .1;
            mobile_auth::mobile_open_existing_window_with_app(
                app.handle(),
                &state,
                &synth_id,
                &rec,
            )
            .await
            .expect("open existing window over WireGuard");
            assert_eq!(
                main.url().unwrap().origin().ascii_serialization(),
                proxy_origin
            );
            assert!(state.selected_wireguard.lock().unwrap().is_some());

            // Gateway revokes session (401); reconnect triggers cascade_disconnect -> stop_selected -> home.
            reject_entry.store(true, Ordering::Release);
            let err = reconnect_devserver_for_window_impl(app.handle(), &state, &main)
                .await
                .expect_err("401 entry must fail reconnect");
            assert!(err.contains("sign-in is no longer valid"), "{err}");

            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
            loop {
                let cleared = state.selected_wireguard.lock().unwrap().is_none();
                let at_home = main.url().is_ok_and(|u| same_page(&u, &home));
                if cleared && at_home {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "unauthorized cascade did not clear selected_wireguard ({cleared}) and return home ({at_home})"
                );
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await;

        auth::test_gateway_pats()
            .lock()
            .unwrap()
            .remove(&identity_origin);
        server.abort();
    }

    #[tokio::test]
    async fn reconnect_devserver_for_window_coalesces_when_connecting_and_returns_home_without_w_param(
    ) {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let entry_hits = Arc::new(AtomicUsize::new(0));
        let entry_hits_r = Arc::clone(&entry_hits);
        let block_first_entry = Arc::new(AtomicBool::new(true));
        let block_first_entry_r = Arc::clone(&block_first_entry);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let identity_origin = format!("http://{addr}");
        let proxy_apex = format!("http://localtest.me:{}", addr.port());
        let proxy_origin = format!("http://alice--ffffffffffff.p1.localtest.me:{}", addr.port());
        let proxy_for_entry = proxy_origin.clone();
        let ds64 = "f".repeat(64);
        let ds64_entry = ds64.clone();

        let router = axum::Router::new()
            .route(
                "/mobile/v1/devserver/entry",
                axum::routing::post(move || {
                    let entry_hits = Arc::clone(&entry_hits_r);
                    let block_first_entry = Arc::clone(&block_first_entry_r);
                    let proxy_origin = proxy_for_entry.clone();
                    let ds64 = ds64_entry.clone();
                    async move {
                        entry_hits.fetch_add(1, Ordering::Relaxed);
                        if block_first_entry.swap(false, Ordering::AcqRel) {
                            std::future::pending::<()>().await;
                        }
                        axum::Json(serde_json::json!({
                            "owner_user_id": uuid::Uuid::from_u128(12),
                            "username": "alice",
                            "devserver_id": ds64,
                            "proxy_origin": proxy_origin,
                            "entry_exchange_url": format!("{proxy_origin}/_chan/entry"),
                            "entry_credential": "entry-cred-missing-w",
                        }))
                    }
                }),
            )
            .route(
                "/_chan/entry",
                axum::routing::post(|| async {
                    axum::response::Response::builder()
                        .status(axum::http::StatusCode::SEE_OTHER)
                        .header("location", "/")
                        .header(
                            "set-cookie",
                            "__Host-devserver_gate=gate-mw; Path=/; HttpOnly; Max-Age=120",
                        )
                        .header(
                            "set-cookie",
                            "__Host-devserver_csrf=csrf-mw; Path=/; Max-Age=120",
                        )
                        .body(axum::body::Body::empty())
                        .unwrap()
                }),
            )
            .route(
                "/api/library/workspaces",
                axum::routing::get(|| async {
                    axum::Json(Vec::<chan_server::LauncherWorkspace>::new())
                }),
            )
            .route(
                "/api/library/windows",
                axum::routing::get(|| async {
                    axum::Json(vec![sample_remote_record(
                        "lib-mw",
                        "w-1",
                        chan_server::WindowKind::Workspace,
                    )])
                }),
            )
            .route(
                "/api/library/local-color",
                axum::routing::get(|| async { axum::Json(serde_json::json!({ "color": "#112233" })) }),
            )
            .route(
                "/",
                axum::routing::get(|| async {
                    r#"<!doctype html><html><head><meta name="chan-launcher-host-os" content="linux"></head></html>"#
                }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let (_dir, state) = test_state();
        let (_lib_home, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let gateway_id = "gw-mw";
        {
            let mut store = state.store.lock().unwrap();
            let mut cfg = store.get().unwrap();
            cfg.gateways.push(config::Gateway {
                id: gateway_id.into(),
                url: identity_origin.clone(),
                label: "Gateway".into(),
                enabled: true,
                added_at: 0,
                native_trust: Vec::new(),
                wireguard: None,
                wireguard_public_key: None,
                wireguard_key_file: None,
                wireguard_pending_enrollment: None,
                wireguard_enrolled_key: None,
                wireguard_enrollment: None,
                wireguard_cleanup: None,
                wireguard_protection: Default::default(),
                wireguard_hosts: Vec::new(),
            });
            store.save(&cfg).unwrap();
        }
        state.gateway_manager.seed_test_runtime(
            gateway_id,
            devserver::GatewayDiscovery {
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
            vec![gateway::RosterDevserver {
                owner_user_id: uuid::Uuid::from_u128(12),
                owner: "alice".into(),
                devserver_id: ds64.clone(),
                label: "workstation".into(),
                online: true,
                shared: false,
                proxy_origin: None,
            }],
        );
        auth::test_gateway_pats().lock().unwrap().insert(
            identity_origin.clone(),
            auth::StoredPat {
                id: "pat-mw".into(),
                secret: "secret-mw".into(),
                label: "mw".into(),
                expires_at: String::new(),
            },
        );
        let synth_id = gateway::synthesized_row_id(gateway_id, "alice", &ds64);
        state
            .devserver_feed
            .seed_library_id(synth_id.clone(), "lib-mw".into());

        let app = runtime_capability::tests::mock_mobile_app();
        let url_without_w = format!("{proxy_origin}/notes/index.html?lib=lib-mw");
        let main = tauri::WebviewWindowBuilder::new(
            &app,
            "main",
            tauri::WebviewUrl::External(url_without_w.parse().unwrap()),
        )
        .build()
        .unwrap();

        // An in-flight reconnect refuses explicitly instead of acknowledging a no-op.
        state
            .devserver_connecting
            .lock()
            .unwrap()
            .insert(synth_id.clone());
        assert!(
            connect_devserver(app.handle().clone(), Arc::clone(&state), synth_id.clone())
                .await
                .unwrap_err()
                .contains("already reconnecting")
        );
        reconnect_devserver_for_window_impl(app.handle(), &state, &main)
            .await
            .expect_err("in-flight reconnect must report why it did nothing");
        assert_eq!(entry_hits.load(Ordering::Relaxed), 0);
        assert_eq!(main.url().unwrap().as_str(), url_without_w);
        state.devserver_connecting.lock().unwrap().remove(&synth_id);

        // A dropped reconnect future must release its connecting entry.
        *state.reconnect_timeout_for_test.lock().unwrap() =
            Some(std::time::Duration::from_millis(150));
        let timeout_error = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            reconnect_devserver_for_window_impl(app.handle(), &state, &main),
        )
        .await
        .expect("Reconnect must honor its own bound")
        .unwrap_err();
        assert!(timeout_error.contains("timed out"), "{timeout_error}");
        *state.reconnect_timeout_for_test.lock().unwrap() = None;
        assert_eq!(entry_hits.load(Ordering::Relaxed), 1);
        assert!(!state
            .devserver_connecting
            .lock()
            .unwrap()
            .contains(&synth_id));

        // Missing ?w= query param reconnects the devserver and returns main home.
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        state.listeners_proved.store(false, Ordering::Release);
        assert!(
            reconnect_devserver_for_window_impl(app.handle(), &state, &main)
                .await
                .unwrap_err()
                .contains("not proved")
        );
        assert_eq!(main.url().unwrap().scheme(), "data");
        main.navigate(url_without_w.parse().unwrap()).unwrap();
        *state.main_url.lock().unwrap() = Some(url_without_w.parse().unwrap());
        state.listeners_proved.store(true, Ordering::Release);
        reconnect_devserver_for_window_impl(app.handle(), &state, &main)
            .await
            .expect("reconnect without ?w= returns home");
        assert!(entry_hits.load(Ordering::Relaxed) > 0);
        assert!(state.devservers.is_connected(&synth_id));
        assert!(same_page(&main.url().unwrap(), &home));

        auth::test_gateway_pats()
            .lock()
            .unwrap()
            .remove(&identity_origin);
        server.abort();
    }

    #[tokio::test]
    async fn open_new_window_handles_control_plain_terminal_and_missing_or_unknown_w() {
        let minted = Arc::new(Mutex::new(Vec::<chan_server::CreateWindow>::new()));
        let minted_r = Arc::clone(&minted);
        let router = axum::Router::new().route(
            "/api/library/windows",
            axum::routing::post(
                move |axum::Json(req): axum::Json<chan_server::CreateWindow>| {
                    let minted = Arc::clone(&minted_r);
                    async move {
                        let idx = {
                            let mut guard = minted.lock().unwrap();
                            guard.push(req.clone());
                            guard.len()
                        };
                        let mut rec =
                            sample_remote_record("lib-1", &format!("w-new-{idx}"), req.kind);
                        rec.workspace_path = req.workspace_path;
                        rec.prefix = "/terminal".into();
                        axum::Json(rec)
                    }
                },
            )
            .get(|| async { axum::Json(Vec::<chan_server::WindowRecord>::new()) }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let (_dir, state) = test_state();
        let origin = format!("http://127.0.0.1:{}", addr.port());
        let gw = devserver::GatewayConn::new(
            origin.clone(),
            format!("{origin}/mobile/v1/devserver/entry"),
            origin.clone(),
            "pat".into(),
        );
        gw.seed_fresh_session_for_test("csrf-open-new");
        state.devservers.set(
            "gw:1".into(),
            devserver::DevserverConn {
                https: false,
                host: "127.0.0.1".into(),
                port: addr.port(),
                token: String::new(),
                name: "box".into(),
                gateway: Some(Box::new(gw)),
            },
        );
        let mut ctrl_rec =
            sample_remote_record("lib-1", "w-ctrl", chan_server::WindowKind::Terminal);
        ctrl_rec.control = true;
        let term_rec = sample_remote_record("lib-1", "w-term", chan_server::WindowKind::Terminal);
        state.devserver_feed.register_windows(
            "gw:1".into(),
            Arc::new(Mutex::new(state::DevserverWindowSnapshot::from(vec![
                ctrl_rec, term_rec,
            ]))),
        );

        let app = tauri::test::mock_app();
        let main = tauri::WebviewWindowBuilder::new(
            &app,
            "main",
            tauri::WebviewUrl::External(
                format!("{origin}/terminal/index.html?w=w-ctrl&lib=lib-1")
                    .parse()
                    .unwrap(),
            ),
        )
        .build()
        .unwrap();

        for (start_url, expected_w) in [
            (
                format!("{origin}/terminal/index.html?w=w-ctrl&lib=lib-1"),
                "w-new-1",
            ),
            (
                format!("{origin}/terminal/index.html?w=w-term&lib=lib-1"),
                "w-new-2",
            ),
            (format!("{origin}/terminal/index.html?lib=lib-1"), "w-new-3"),
            (
                format!("{origin}/terminal/index.html?w=w-unknown&lib=lib-1"),
                "w-new-4",
            ),
        ] {
            main.navigate(start_url.parse().unwrap()).unwrap();
            open_new_window_impl(app.handle(), &state, &main)
                .await
                .unwrap();
            assert_eq!(
                query_map(&main.url().unwrap()).get("w").map(String::as_str),
                Some(expected_w)
            );
        }

        let requests = minted.lock().unwrap();
        assert_eq!(requests.len(), 4);
        for req in requests.iter() {
            assert_eq!(req.kind, chan_server::WindowKind::Terminal);
            assert_eq!(req.workspace_path, None);
        }

        server.abort();
    }

    #[tokio::test]
    async fn create_library_window_handles_terminal_and_missing_or_unknown_workspace_id() {
        let minted = Arc::new(Mutex::new(Vec::<chan_server::CreateWindow>::new()));
        let minted_r = Arc::clone(&minted);
        let router = axum::Router::new()
            .route(
                "/api/library/workspaces",
                axum::routing::get(|| async {
                    axum::Json(vec![chan_server::LauncherWorkspace {
                        workspace_id: "notes-1a2b".into(),
                        path: "/srv/notes".into(),
                        status: chan_server::WorkspaceStatus::Running,
                        error: None,
                        label: "notes".into(),
                        on: true,
                        library_id: Some("lib-1".into()),
                        devserver_id: None,
                        prefix: "notes-1a2b".into(),
                    }])
                }),
            )
            .route(
                "/api/library/windows",
                axum::routing::post(
                    move |axum::Json(req): axum::Json<chan_server::CreateWindow>| {
                        let minted = Arc::clone(&minted_r);
                        async move {
                            minted.lock().unwrap().push(req.clone());
                            let mut rec = sample_remote_record("lib-1", "w-term-1", req.kind);
                            rec.workspace_path = req.workspace_path;
                            rec.prefix = "/terminal".into();
                            axum::Json(rec)
                        }
                    },
                )
                .get(|| async { axum::Json(Vec::<chan_server::WindowRecord>::new()) }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let (_dir, state) = test_state();
        let origin = format!("http://127.0.0.1:{}", addr.port());
        let gw = devserver::GatewayConn::new(
            origin.clone(),
            format!("{origin}/mobile/v1/devserver/entry"),
            origin.clone(),
            "pat".into(),
        );
        gw.seed_fresh_session_for_test("csrf-create-branches");
        state.devservers.set(
            "gw:1".into(),
            devserver::DevserverConn {
                https: false,
                host: "127.0.0.1".into(),
                port: addr.port(),
                token: String::new(),
                name: "box".into(),
                gateway: Some(Box::new(gw)),
            },
        );

        let app = tauri::test::mock_app();
        let main = tauri::WebviewWindowBuilder::new(
            &app,
            "main",
            tauri::WebviewUrl::External(
                format!("{origin}/notes-1a2b/index.html?w=w-1&lib=lib-1")
                    .parse()
                    .unwrap(),
            ),
        )
        .build()
        .unwrap();

        create_library_window_impl(
            app.handle(),
            &state,
            &main,
            chan_server::WindowKind::Terminal,
            None,
        )
        .await
        .unwrap();
        assert_eq!(minted.lock().unwrap().len(), 1);
        assert_eq!(
            minted.lock().unwrap()[0].kind,
            chan_server::WindowKind::Terminal
        );
        assert_eq!(minted.lock().unwrap()[0].workspace_path, None);
        assert_eq!(
            query_map(&main.url().unwrap()).get("w").map(String::as_str),
            Some("w-term-1")
        );

        let missing_err = create_library_window_impl(
            app.handle(),
            &state,
            &main,
            chan_server::WindowKind::Workspace,
            None,
        )
        .await
        .expect_err("workspace window without workspace_id must fail");
        assert!(
            missing_err.contains("needs a workspace id"),
            "{missing_err}"
        );

        let unknown_err = create_library_window_impl(
            app.handle(),
            &state,
            &main,
            chan_server::WindowKind::Workspace,
            Some("missing-ws".into()),
        )
        .await
        .expect_err("unknown workspace_id must propagate error");
        assert!(
            unknown_err.contains("no workspace missing-ws on this devserver"),
            "{unknown_err}"
        );
        assert_eq!(minted.lock().unwrap().len(), 1);

        server.abort();
    }

    #[tokio::test]
    async fn focus_library_window_already_open_visible_skips_visibility_and_falls_back_to_fetch() {
        let mut vis_rec =
            sample_remote_record("lib-1", "w-vis", chan_server::WindowKind::Workspace);
        vis_rec.hidden = false;
        let mut uncached_rec =
            sample_remote_record("lib-1", "w-uncached", chan_server::WindowKind::Terminal);
        uncached_rec.prefix = "/terminal".into();
        uncached_rec.hidden = false;

        let server_windows = vec![vis_rec.clone(), uncached_rec];
        let vis_hits = Arc::new(Mutex::new(Vec::<(String, bool)>::new()));
        let vis_r = Arc::clone(&vis_hits);

        let router = axum::Router::new()
            .route(
                "/api/library/windows",
                axum::routing::get(move || {
                    let windows = server_windows.clone();
                    async move { axum::Json(windows) }
                }),
            )
            .route(
                "/api/library/windows/{id}/visibility",
                axum::routing::post(
                    move |axum::extract::Path(id): axum::extract::Path<String>,
                          axum::Json(body): axum::Json<serde_json::Value>| {
                        let vis = Arc::clone(&vis_r);
                        async move {
                            let hidden = body["hidden"].as_bool().unwrap_or(false);
                            vis.lock().unwrap().push((id, hidden));
                            axum::http::StatusCode::NO_CONTENT
                        }
                    },
                ),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let (_dir, state) = test_state();
        let origin = format!("http://127.0.0.1:{}", addr.port());
        let gw = devserver::GatewayConn::new(
            origin.clone(),
            format!("{origin}/mobile/v1/devserver/entry"),
            origin.clone(),
            "pat".into(),
        );
        gw.seed_fresh_session_for_test("csrf-focus-branch");
        state.devservers.set(
            "gw:1".into(),
            devserver::DevserverConn {
                https: false,
                host: "127.0.0.1".into(),
                port: addr.port(),
                token: String::new(),
                name: "box".into(),
                gateway: Some(Box::new(gw)),
            },
        );
        // Feed caches only w-vis; w-uncached is absent from devserver_feed.
        state.devserver_feed.register_windows(
            "gw:1".into(),
            Arc::new(Mutex::new(state::DevserverWindowSnapshot::from(vec![
                vis_rec,
            ]))),
        );

        let app = tauri::test::mock_app();
        let start_url = format!("{origin}/notes/index.html?w=w-vis&lib=lib-1");
        let main = tauri::WebviewWindowBuilder::new(
            &app,
            "main",
            tauri::WebviewUrl::External(start_url.parse().unwrap()),
        )
        .build()
        .unwrap();

        focus_library_window_impl(app.handle(), &state, &main, "w-vis".into())
            .await
            .unwrap();
        assert_eq!(main.url().unwrap().as_str(), start_url);
        assert!(
            vis_hits.lock().unwrap().is_empty(),
            "already-open non-hidden window must issue zero visibility POSTs"
        );

        focus_library_window_impl(app.handle(), &state, &main, "w-uncached".into())
            .await
            .unwrap();
        assert_eq!(
            query_map(&main.url().unwrap()).get("w").map(String::as_str),
            Some("w-uncached")
        );
        assert!(vis_hits.lock().unwrap().is_empty());

        server.abort();
    }

    #[tokio::test]
    async fn failed_reconnect_then_teardown_and_trust_revoke_clears_selected_wireguard_and_returns_home(
    ) {
        use std::sync::atomic::{AtomicBool, Ordering};

        let reject_entry = Arc::new(AtomicBool::new(false));
        let peer_port_cell = Arc::new(std::sync::OnceLock::<u16>::new());
        let ds64 = "c".repeat(64);
        let owner_user_id = uuid::Uuid::from_u128(19);

        let router = axum::Router::new()
            .route(
                "/mobile/v1/devserver/entry",
                axum::routing::post({
                    let reject_entry = Arc::clone(&reject_entry);
                    let peer_port_cell = Arc::clone(&peer_port_cell);
                    let ds64 = ds64.clone();
                    move || {
                        let reject_entry = Arc::clone(&reject_entry);
                        let peer_port_cell = Arc::clone(&peer_port_cell);
                        let ds64 = ds64.clone();
                        async move {
                            if reject_entry.load(Ordering::Acquire) {
                                return axum::response::Response::builder()
                                    .status(axum::http::StatusCode::SERVICE_UNAVAILABLE)
                                    .body(axum::body::Body::empty())
                                    .unwrap();
                            }
                            let port = *peer_port_cell.get().expect("peer port set");
                            let proxy_origin =
                                format!("http://bob--cccccccccccc.p1.localtest.me:{port}");
                            let body = serde_json::json!({
                                "owner_user_id": owner_user_id,
                                "username": "bob",
                                "devserver_id": ds64,
                                "proxy_origin": proxy_origin,
                                "entry_exchange_url": format!("{proxy_origin}/_chan/entry"),
                                "entry_credential": "entry-cred-teardown",
                            });
                            axum::response::Response::builder()
                                .status(axum::http::StatusCode::OK)
                                .header("content-type", "application/json")
                                .body(axum::body::Body::from(body.to_string()))
                                .unwrap()
                        }
                    }
                }),
            )
            .route(
                "/_chan/entry",
                axum::routing::post(|| async {
                    axum::response::Response::builder()
                        .status(axum::http::StatusCode::SEE_OTHER)
                        .header("location", "/")
                        .header(
                            "set-cookie",
                            "__Host-devserver_gate=gate-td; Path=/; HttpOnly; Max-Age=120",
                        )
                        .header(
                            "set-cookie",
                            "__Host-devserver_csrf=csrf-td; Path=/; Max-Age=120",
                        )
                        .body(axum::body::Body::empty())
                        .unwrap()
                }),
            )
            .route(
                "/api/library/workspaces",
                axum::routing::get(|| async {
                    axum::Json(Vec::<chan_server::LauncherWorkspace>::new())
                }),
            )
            .route(
                "/api/library/windows",
                axum::routing::get(|| async {
                    let mut rec = sample_remote_record(
                        "lib-td",
                        "w-td",
                        chan_server::WindowKind::Workspace,
                    );
                    rec.prefix = "/notes".into();
                    axum::Json(vec![rec])
                }),
            )
            .route(
                "/api/library/local-color",
                axum::routing::get(|| async { axum::Json(serde_json::json!({ "color": "#445566" })) }),
            )
            .route(
                "/",
                axum::routing::get(|| async {
                    r#"<!doctype html><html><head><meta name="chan-launcher-host-os" content="linux"></head></html>"#
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let axum_addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(AppState::with_store(Arc::clone(&store)));
        let fabric = wireguard::tests::fabric().await;
        assert!(state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .is_ok());

        let gateway_id = "gw-td";
        let client_key = wireguard_keys::generate(dir.path(), gateway_id).unwrap();
        let peer =
            wireguard::tests::start_loopback_peer_forwarder(&client_key.public_key, axum_addr)
                .await;
        peer_port_cell.set(peer.http_port).unwrap();

        let identity_origin = format!("http://{axum_addr}");
        let proxy_apex = format!("http://localtest.me:{}", peer.http_port);
        let proxy_origin = format!(
            "http://bob--cccccccccccc.p1.localtest.me:{}",
            peer.http_port
        );

        let mut gw_cfg: config::Gateway = serde_json::from_value(serde_json::json!({
            "id": gateway_id,
            "url": identity_origin,
        }))
        .unwrap();
        gw_cfg.wireguard_public_key = Some(client_key.public_key.clone());
        gw_cfg.wireguard_enrolled_key = Some(client_key.public_key);
        gw_cfg.wireguard_key_file = Some(client_key.path.clone());
        gw_cfg.wireguard_enrollment = Some(config::WireguardEnrollment {
            key_file: client_key.path,
            addresses: vec!["10.7.0.2/32".into()],
            allowed_ips: vec!["10.7.0.1/32".into()],
            persistent_keepalive: Some(5),
            ingresses: vec![config::WireguardIngress {
                id: "p1".into(),
                endpoint: peer.endpoint.clone(),
                public_key: peer.public_key.clone(),
                hosts: vec![config::WireguardHost {
                    name: "*.p1.localtest.me".into(),
                    addresses: vec!["10.7.0.1".parse().unwrap()],
                }],
            }],
        });
        let prepared = wireguard::prepare(&gw_cfg);
        gw_cfg.wireguard_protection = prepared.protection;
        {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            cfg.gateways.push(gw_cfg);
            guard.save(&cfg).unwrap();
        }
        config::set_native_trust(&state.store, gateway_id, owner_user_id, "bob", &ds64, true)
            .unwrap();
        wireguard::reconcile_saved(&state, gateway_id).unwrap();
        fabric.settled_gateway(gateway_id).await.unwrap();

        state.gateway_manager.seed_test_runtime(
            gateway_id,
            devserver::GatewayDiscovery {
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
            vec![gateway::RosterDevserver {
                owner_user_id,
                owner: "bob".into(),
                devserver_id: ds64.clone(),
                label: "shared-box".into(),
                online: true,
                shared: true,
                proxy_origin: None,
            }],
        );
        auth::test_gateway_pats().lock().unwrap().insert(
            identity_origin.clone(),
            auth::StoredPat {
                id: "pat-td".into(),
                secret: "secret-td".into(),
                label: "td".into(),
                expires_at: String::new(),
            },
        );
        let (_lib_home, _notify) = install_test_embedded(&state).await;
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();

        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let main = tauri::WebviewWindowBuilder::new(
            &app,
            "main",
            tauri::WebviewUrl::External(home.clone()),
        )
        .build()
        .unwrap();
        let synth_id = gateway::synthesized_row_id(gateway_id, "bob", &ds64);

        devserver::with_test_wireguard_http(fabric.address(), async {
            connect_devserver(app.handle().clone(), Arc::clone(&state), synth_id.clone())
                .await
                .expect("initial rostered connect over WireGuard");
            let rec = state
                .devserver_feed
                .record_for_window_id("w-td")
                .expect("w-td in feed")
                .1;
            mobile_auth::mobile_open_existing_window_with_app(
                app.handle(),
                &state,
                &synth_id,
                &rec,
            )
            .await
            .expect("open existing window over WireGuard");
            assert_eq!(
                main.url().unwrap().origin().ascii_serialization(),
                proxy_origin
            );
            assert!(state.selected_wireguard.lock().unwrap().is_some());

            // Non-401 failure during reconnect removes state.devservers[synth_id] while keeping
            // selected_wireguard set so main stays on DisconnectOverlay.
            reject_entry.store(true, Ordering::Release);
            let err = reconnect_devserver_for_window_impl(app.handle(), &state, &main)
                .await
                .expect_err("503 entry must fail reconnect");
            assert!(!err.contains("sign-in is no longer valid"), "{err}");
            assert!(!state.devservers.is_connected(&synth_id));
            assert_eq!(
                main.url().unwrap().origin().ascii_serialization(),
                proxy_origin
            );
            assert!(state.selected_wireguard.lock().unwrap().is_some());

            // Tearing down an unrelated devserver must leave synth_id selected on main.
            teardown_devserver_connection(app.handle(), &state, "gw-other:alice:deadbeef").await;
            assert!(state.selected_wireguard.lock().unwrap().is_some());
            assert_eq!(
                main.url().unwrap().origin().ascii_serialization(),
                proxy_origin
            );

            // Revoking trust calls teardown_devserver_connection while state.devservers lacks synth_id;
            // stop_selected must still clear selected_wireguard and return main home.
            revoke_devserver_native_trust(app.handle(), &state, &synth_id)
                .await
                .expect("revoke_devserver_native_trust succeeds after failed reconnect");

            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
            loop {
                let cleared = state.selected_wireguard.lock().unwrap().is_none();
                let at_home = main.url().is_ok_and(|u| same_page(&u, &home));
                if cleared && at_home {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "trust revocation after failed reconnect did not clear selected_wireguard ({cleared}) and return home ({at_home})"
                );
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }

            // Direct teardown_devserver_connection without a prior trust-revocation generation bump
            // must also stop a selected WireGuard page when state.devservers no longer holds id.
            let direct_url = format!("{proxy_origin}/notes/index.html?w=w-td&lib=lib-td");
            main.navigate(direct_url.parse().unwrap()).unwrap();
            wireguard::select_for_test(&state, &synth_id, &proxy_origin);
            assert!(state.selected_wireguard.lock().unwrap().is_some());
            teardown_devserver_connection(app.handle(), &state, &synth_id).await;

            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
            loop {
                let cleared = state.selected_wireguard.lock().unwrap().is_none();
                let at_home = main.url().is_ok_and(|u| same_page(&u, &home));
                if cleared && at_home {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "direct teardown after empty devservers did not clear selected_wireguard ({cleared}) and return home ({at_home})"
                );
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await;

        auth::test_gateway_pats()
            .lock()
            .unwrap()
            .remove(&identity_origin);
        server.abort();
    }

    #[tokio::test]
    async fn failed_wireguard_navigate_preserves_last_remote_origin_for_reconnect_and_abandon() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let reject_entry = Arc::new(AtomicBool::new(false));
        let peer_port_cell = Arc::new(std::sync::OnceLock::<u16>::new());
        let ds64 = "e".repeat(64);
        let owner_user_id = uuid::Uuid::from_u128(23);

        let router = axum::Router::new()
            .route(
                "/mobile/v1/devserver/entry",
                axum::routing::post({
                    let reject_entry = Arc::clone(&reject_entry);
                    let peer_port_cell = Arc::clone(&peer_port_cell);
                    let ds64 = ds64.clone();
                    move || {
                        let reject_entry = Arc::clone(&reject_entry);
                        let peer_port_cell = Arc::clone(&peer_port_cell);
                        let ds64 = ds64.clone();
                        async move {
                            if reject_entry.load(Ordering::Acquire) {
                                return axum::response::Response::builder()
                                    .status(axum::http::StatusCode::SERVICE_UNAVAILABLE)
                                    .body(axum::body::Body::empty())
                                    .unwrap();
                            }
                            let port = *peer_port_cell.get().expect("peer port set");
                            let proxy_origin =
                                format!("http://bob--eeeeeeeeeeee.p1.localtest.me:{port}");
                            let body = serde_json::json!({
                                "owner_user_id": owner_user_id,
                                "username": "bob",
                                "devserver_id": ds64,
                                "proxy_origin": proxy_origin,
                                "entry_exchange_url": format!("{proxy_origin}/_chan/entry"),
                                "entry_credential": "entry-cred-nav-err",
                            });
                            axum::response::Response::builder()
                                .status(axum::http::StatusCode::OK)
                                .header("content-type", "application/json")
                                .body(axum::body::Body::from(body.to_string()))
                                .unwrap()
                        }
                    }
                }),
            )
            .route(
                "/_chan/entry",
                axum::routing::post(|| async {
                    axum::response::Response::builder()
                        .status(axum::http::StatusCode::SEE_OTHER)
                        .header("location", "/")
                        .header(
                            "set-cookie",
                            "__Host-devserver_gate=gate-nav; Path=/; HttpOnly; Max-Age=120",
                        )
                        .header(
                            "set-cookie",
                            "__Host-devserver_csrf=csrf-nav; Path=/; Max-Age=120",
                        )
                        .body(axum::body::Body::empty())
                        .unwrap()
                }),
            )
            .route(
                "/api/library/workspaces",
                axum::routing::get(|| async {
                    axum::Json(Vec::<chan_server::LauncherWorkspace>::new())
                }),
            )
            .route(
                "/api/library/windows",
                axum::routing::get(|| async {
                    let mut rec = sample_remote_record(
                        "lib-nav",
                        "w-nav",
                        chan_server::WindowKind::Workspace,
                    );
                    rec.prefix = "/notes".into();
                    axum::Json(vec![rec])
                }),
            )
            .route(
                "/api/library/local-color",
                axum::routing::get(|| async { axum::Json(serde_json::json!({ "color": "#112233" })) }),
            )
            .route(
                "/",
                axum::routing::get(|| async {
                    r#"<!doctype html><html><head><meta name="chan-launcher-host-os" content="linux"></head></html>"#
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let axum_addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(AppState::with_store(Arc::clone(&store)));
        let fabric = wireguard::tests::fabric().await;
        assert!(state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .is_ok());

        let gateway_id = "gw-nav";
        let client_key = wireguard_keys::generate(dir.path(), gateway_id).unwrap();
        let peer =
            wireguard::tests::start_loopback_peer_forwarder(&client_key.public_key, axum_addr)
                .await;
        peer_port_cell.set(peer.http_port).unwrap();

        let identity_origin = format!("http://{axum_addr}");
        let proxy_apex = format!("http://localtest.me:{}", peer.http_port);
        let proxy_origin = format!(
            "http://bob--eeeeeeeeeeee.p1.localtest.me:{}",
            peer.http_port
        );

        let mut gw_cfg: config::Gateway = serde_json::from_value(serde_json::json!({
            "id": gateway_id,
            "url": identity_origin,
        }))
        .unwrap();
        gw_cfg.wireguard_public_key = Some(client_key.public_key.clone());
        gw_cfg.wireguard_enrolled_key = Some(client_key.public_key);
        gw_cfg.wireguard_key_file = Some(client_key.path.clone());
        gw_cfg.wireguard_enrollment = Some(config::WireguardEnrollment {
            key_file: client_key.path,
            addresses: vec!["10.7.0.2/32".into()],
            allowed_ips: vec!["10.7.0.1/32".into()],
            persistent_keepalive: Some(5),
            ingresses: vec![config::WireguardIngress {
                id: "p1".into(),
                endpoint: peer.endpoint.clone(),
                public_key: peer.public_key.clone(),
                hosts: vec![config::WireguardHost {
                    name: "*.p1.localtest.me".into(),
                    addresses: vec!["10.7.0.1".parse().unwrap()],
                }],
            }],
        });
        let prepared = wireguard::prepare(&gw_cfg);
        gw_cfg.wireguard_protection = prepared.protection;
        {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            cfg.gateways.push(gw_cfg);
            guard.save(&cfg).unwrap();
        }
        config::set_native_trust(&state.store, gateway_id, owner_user_id, "bob", &ds64, true)
            .unwrap();
        wireguard::reconcile_saved(&state, gateway_id).unwrap();
        fabric.settled_gateway(gateway_id).await.unwrap();

        state.gateway_manager.seed_test_runtime(
            gateway_id,
            devserver::GatewayDiscovery {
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
            vec![gateway::RosterDevserver {
                owner_user_id,
                owner: "bob".into(),
                devserver_id: ds64.clone(),
                label: "nav-box".into(),
                online: true,
                shared: true,
                proxy_origin: None,
            }],
        );
        auth::test_gateway_pats().lock().unwrap().insert(
            identity_origin.clone(),
            auth::StoredPat {
                id: "pat-nav".into(),
                secret: "secret-nav".into(),
                label: "nav".into(),
                expires_at: String::new(),
            },
        );
        let (_lib_home, _notify) = install_test_embedded(&state).await;
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();

        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let main = tauri::WebviewWindowBuilder::new(
            &app,
            "main",
            tauri::WebviewUrl::External(home.clone()),
        )
        .build()
        .unwrap();
        let synth_id = gateway::synthesized_row_id(gateway_id, "bob", &ds64);

        devserver::with_test_wireguard_http(fabric.address(), async {
            connect_devserver(app.handle().clone(), Arc::clone(&state), synth_id.clone())
                .await
                .expect("initial rostered connect over WireGuard");
            let rec = state
                .devserver_feed
                .record_for_window_id("w-nav")
                .expect("w-nav in feed")
                .1;
            mobile_auth::mobile_open_existing_window_with_app(
                app.handle(),
                &state,
                &synth_id,
                &rec,
            )
            .await
            .expect("open existing window over WireGuard");
            // Keep main on a non-lib remote URL so resolution after reconnect drop relies on
            // last_remote_origin.
            let non_lib_remote: url::Url = format!("{proxy_origin}/notes/index.html?w=w-nav")
                .parse()
                .unwrap();
            main.navigate(non_lib_remote.clone()).unwrap();
            assert_eq!(
                state.last_remote_origin.lock().unwrap().as_ref(),
                Some(&(proxy_origin.clone(), synth_id.clone()))
            );
            assert!(state.selected_wireguard.lock().unwrap().is_some());

            // Simulate a background transition (fabric.suspend) racing wireguard::navigate
            // while main is already on the remote page.
            let conn = state.devservers.get(&synth_id).expect("connected conn");
            let stale_epoch = conn
                .gateway
                .as_ref()
                .unwrap()
                .begin_operation()
                .expect("epoch before suspend");
            fabric.suspend();
            let ticket = fabric.resume_ticket();
            let nav_err = wireguard::navigate(
                app.handle(),
                &state,
                &synth_id,
                &conn,
                main.clone(),
                format!("{proxy_origin}/notes/index.html?w=w-nav")
                    .parse()
                    .unwrap(),
                stale_epoch,
            )
            .await
            .expect_err("suspended fabric must fail wireguard::navigate check_epoch");
            assert!(
                nav_err.contains("crossed a background transition"),
                "{nav_err}"
            );
            assert_eq!(
                state.last_remote_origin.lock().unwrap().as_ref(),
                Some(&(proxy_origin.clone(), synth_id.clone())),
                "failed wireguard::navigate must preserve last_remote_origin while main stays on remote page"
            );
            assert!(state.selected_wireguard.lock().unwrap().is_some());
            assert_eq!(main.url().unwrap(), non_lib_remote);

            // Resume fabric, then fail a subsequent reconnect with 503 (clearing state.devservers
            // and state.devserver_feed for synth_id).
            assert!(fabric.resume(ticket));
            wireguard::reconcile_saved(&state, gateway_id).unwrap();
            fabric.settled_gateway(gateway_id).await.unwrap();

            reject_entry.store(true, Ordering::Release);
            let reconn_err = reconnect_devserver_for_window_impl(app.handle(), &state, &main)
                .await
                .expect_err("503 entry must fail reconnect");
            assert!(!reconn_err.contains("sign-in is no longer valid"), "{reconn_err}");
            assert!(!state.devservers.is_connected(&synth_id));
            assert_eq!(
                resolve_devserver_id_for_window(&state, &main.url().unwrap()),
                Some(synth_id.clone()),
                "last_remote_origin must still resolve synth_id after failed reconnect"
            );
            assert!(state.selected_wireguard.lock().unwrap().is_some());

            // abandon_devserver_for_window_impl must resolve synth_id, clear selected_wireguard
            // and last_remote_origin, and return main home.
            abandon_devserver_for_window_impl(app.handle(), &state, &main)
                .await
                .expect("abandon_devserver_for_window succeeds after failed navigate and reconnect");

            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
            loop {
                let cleared_wg = state.selected_wireguard.lock().unwrap().is_none();
                let cleared_origin = state.last_remote_origin.lock().unwrap().is_none();
                let at_home = main.url().is_ok_and(|u| same_page(&u, &home));
                if cleared_wg && cleared_origin && at_home {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "abandon did not clear selected_wireguard ({cleared_wg}), last_remote_origin ({cleared_origin}), and return home ({at_home})"
                );
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await;

        auth::test_gateway_pats()
            .lock()
            .unwrap()
            .remove(&identity_origin);
        server.abort();
    }

    #[tokio::test]
    async fn suspended_rostered_poll_preserves_cached_rows_and_foreground_resume_resyncs_immediately(
    ) {
        use chan_server::{DevserverFeedSource, DevserverRegistry};
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let fail_workspaces = Arc::new(AtomicBool::new(false));
        let hold_workspaces = Arc::new(AtomicBool::new(false));
        let entered_workspaces = Arc::new(tokio::sync::Notify::new());
        let release_workspaces = Arc::new(tokio::sync::Notify::new());
        let workspace_hits = Arc::new(AtomicUsize::new(0));

        let workspaces_store = Arc::new(Mutex::new(vec![chan_server::LauncherWorkspace {
            workspace_id: "notes-1a2b".into(),
            path: "/srv/notes".into(),
            status: chan_server::WorkspaceStatus::Running,
            error: None,
            label: "notes".into(),
            on: true,
            library_id: Some("lib-sleep".into()),
            devserver_id: None,
            prefix: "notes-1a2b".into(),
        }]));
        let windows_store = Arc::new(Mutex::new(vec![sample_remote_record(
            "lib-sleep",
            "w-1",
            chan_server::WindowKind::Workspace,
        )]));
        let tmux_store = Arc::new(Mutex::new(Vec::<chan_server::TmuxConnectionRecord>::new()));

        let ds64 = "e".repeat(64);
        let owner_user_id = uuid::Uuid::from_u128(11);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let identity_origin = format!("http://127.0.0.1:{}", addr.port());
        let proxy_apex = format!("http://localtest.me:{}", addr.port());
        let proxy_origin = format!("http://alice--eeeeeeeeeeee.p1.localtest.me:{}", addr.port());

        let router = axum::Router::new()
            .route(
                "/mobile/v1/devserver/entry",
                axum::routing::post({
                    let ds64 = ds64.clone();
                    let proxy_origin = proxy_origin.clone();
                    move || {
                        let ds64 = ds64.clone();
                        let proxy_origin = proxy_origin.clone();
                        async move {
                            axum::Json(serde_json::json!({
                                "owner_user_id": owner_user_id,
                                "username": "alice",
                                "devserver_id": ds64,
                                "proxy_origin": proxy_origin,
                                "entry_exchange_url": format!("{proxy_origin}/_chan/entry"),
                                "entry_credential": "cred-sleep",
                            }))
                        }
                    }
                }),
            )
            .route(
                "/_chan/entry",
                axum::routing::post(|| async {
                    axum::response::Response::builder()
                        .status(axum::http::StatusCode::SEE_OTHER)
                        .header("location", "/")
                        .header(
                            "set-cookie",
                            "__Host-devserver_gate=gate-sleep; Path=/; HttpOnly; Max-Age=120",
                        )
                        .header(
                            "set-cookie",
                            "__Host-devserver_csrf=csrf-sleep; Path=/; Max-Age=120",
                        )
                        .body(axum::body::Body::empty())
                        .unwrap()
                }),
            )
            .route(
                "/api/library/workspaces",
                axum::routing::get({
                    let fail = Arc::clone(&fail_workspaces);
                    let hold = Arc::clone(&hold_workspaces);
                    let entered = Arc::clone(&entered_workspaces);
                    let release = Arc::clone(&release_workspaces);
                    let hits = Arc::clone(&workspace_hits);
                    let store = Arc::clone(&workspaces_store);
                    move || {
                        let fail = Arc::clone(&fail);
                        let hold = Arc::clone(&hold);
                        let entered = Arc::clone(&entered);
                        let release = Arc::clone(&release);
                        let hits = Arc::clone(&hits);
                        let store = Arc::clone(&store);
                        async move {
                            hits.fetch_add(1, Ordering::AcqRel);
                            if hold.load(Ordering::Acquire) {
                                let wait_release = release.notified();
                                tokio::pin!(wait_release);
                                wait_release.as_mut().enable();
                                entered.notify_waiters();
                                wait_release.await;
                            }
                            if fail.load(Ordering::Acquire) {
                                axum::response::Response::builder()
                                    .status(axum::http::StatusCode::INTERNAL_SERVER_ERROR)
                                    .body(axum::body::Body::from("suspended upstream"))
                                    .unwrap()
                            } else {
                                axum::response::IntoResponse::into_response(axum::Json(
                                    store.lock().unwrap().clone(),
                                ))
                            }
                        }
                    }
                }),
            )
            .route(
                "/api/library/windows",
                axum::routing::get({
                    let store = Arc::clone(&windows_store);
                    move || {
                        let store = Arc::clone(&store);
                        async move { axum::Json(store.lock().unwrap().clone()) }
                    }
                }),
            )
            .route(
                "/api/library/tmux",
                axum::routing::get({
                    let store = Arc::clone(&tmux_store);
                    move || {
                        let store = Arc::clone(&store);
                        async move { axum::Json(store.lock().unwrap().clone()) }
                    }
                }),
            )
            .route(
                "/api/library/local-color",
                axum::routing::get(|| async { axum::Json(serde_json::json!({ "color": null })) }),
            )
            .route(
                "/",
                axum::routing::get(|| async {
                    r#"<!doctype html><html><head><meta name="chan-launcher-host-os" content="linux"></head></html>"#
                }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let (_dir, state) = test_state();
        let (_lib_home, notify) = install_test_embedded(&state).await;
        let gateway_id = "gw-sleep123";
        {
            let mut store = state.store.lock().unwrap();
            let mut cfg = store.get().unwrap();
            cfg.gateways.push(config::Gateway {
                id: gateway_id.into(),
                url: identity_origin.clone(),
                label: "Sleep Gateway".into(),
                enabled: true,
                added_at: 0,
                native_trust: Vec::new(),
                wireguard: None,
                wireguard_public_key: None,
                wireguard_key_file: None,
                wireguard_pending_enrollment: None,
                wireguard_enrolled_key: None,
                wireguard_enrollment: None,
                wireguard_cleanup: None,
                wireguard_protection: Default::default(),
                wireguard_hosts: Vec::new(),
            });
            store.save(&cfg).unwrap();
        }
        state.gateway_manager.seed_test_runtime(
            gateway_id,
            devserver::GatewayDiscovery {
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
            vec![gateway::RosterDevserver {
                owner_user_id,
                owner: "alice".into(),
                devserver_id: ds64.clone(),
                label: "box".into(),
                online: true,
                shared: false,
                proxy_origin: Some(proxy_origin.clone()),
            }],
        );
        auth::test_gateway_pats().lock().unwrap().insert(
            identity_origin.clone(),
            auth::StoredPat {
                id: "pat-sleep".into(),
                secret: "secret-sleep".into(),
                label: "sleep".into(),
                expires_at: String::new(),
            },
        );
        let reg = config::DevserverConfigRegistry::new(
            Arc::clone(&state.store),
            Arc::clone(&state.devserver_remove_hook),
            Arc::clone(&state.devservers),
            Arc::clone(&state.devserver_connecting),
            Arc::clone(&state.devserver_feed),
            Arc::clone(&state.gateway_manager),
        );

        let app = runtime_capability::tests::mock_mobile_app();
        let synth_id = gateway::synthesized_row_id(gateway_id, "alice", &ds64);
        let loopback_fabric = wireguard::tests::fabric().await;
        devserver::with_test_wireguard_http(loopback_fabric.address(), async {
            connect_devserver(app.handle().clone(), Arc::clone(&state), synth_id.clone())
                .await
                .expect("connect rostered devserver");
            tokio::task::yield_now().await;

            assert!(!state.devserver_feed.is_down(&synth_id));
            assert!(!reg.list()[0].rows_hidden);
            assert_eq!(state.devserver_feed.workspaces().len(), 1);
            assert_eq!(state.devserver_feed.windows().len(), 1);

            // 1. Pre-fetch suspension skips HTTP fetching and preserves cached rows.
            let hits_before_suspend = workspace_hits.load(Ordering::Acquire);
            fail_workspaces.store(true, Ordering::Release);
            gateway::set_roster_poll_suspended(&state, true);
            resync_rostered_devserver_polls(&state);
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(60), notify.notified())
                    .await
                    .is_err(),
                "suspended poll wakeup must not flip down or signal library change"
            );
            assert_eq!(
                workspace_hits.load(Ordering::Acquire),
                hits_before_suspend,
                "suspended poll must skip fetch_workspaces"
            );
            assert!(!state.devserver_feed.is_down(&synth_id));
            assert!(!reg.list()[0].rows_hidden);
            assert_eq!(state.devserver_feed.workspaces().len(), 1);
            assert_eq!(state.devserver_feed.windows().len(), 1);

            // 2. Mid-flight background transition ignores failure and keeps cached rows visible.
            gateway::set_roster_poll_suspended(&state, false);
            hold_workspaces.store(true, Ordering::Release);
            let wait_entered = entered_workspaces.notified();
            tokio::pin!(wait_entered);
            wait_entered.as_mut().enable();
            resync_rostered_devserver_polls(&state);
            tokio::time::timeout(std::time::Duration::from_secs(1), wait_entered)
                .await
                .expect("poll enters fetch_workspaces immediately on resync");
            gateway::set_roster_poll_suspended(&state, true);
            hold_workspaces.store(false, Ordering::Release);
            release_workspaces.notify_waiters();
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(80), notify.notified())
                    .await
                    .is_err(),
                "mid-flight background failure must not mark devserver down"
            );
            assert!(!state.devserver_feed.is_down(&synth_id));
            assert!(!reg.list()[0].rows_hidden);
            assert_eq!(state.devserver_feed.workspaces().len(), 1);
            assert_eq!(state.devserver_feed.windows().len(), 1);

            // 3. Genuine foreground outage marks down and sets rows_hidden.
            gateway::set_roster_poll_suspended(&state, false);
            let wait_down = notify.notified();
            tokio::pin!(wait_down);
            wait_down.as_mut().enable();
            resync_rostered_devserver_polls(&state);
            tokio::time::timeout(std::time::Duration::from_secs(1), wait_down)
                .await
                .expect("foreground outage notifies library change immediately");
            assert!(state.devserver_feed.is_down(&synth_id));
            assert!(reg.list()[0].rows_hidden);
            assert!(state.devserver_feed.workspaces().is_empty());

            // 4. complete_foreground_resume wakes poll immediately (< 1s vs 5s POLL),
            // clears is_down / rows_hidden, and refreshes workspaces, windows, and tmux.
            gateway::set_roster_poll_suspended(&state, true);
            fail_workspaces.store(false, Ordering::Release);
            workspaces_store
                .lock()
                .unwrap()
                .push(chan_server::LauncherWorkspace {
                    workspace_id: "docs-3c4d".into(),
                    path: "/srv/docs".into(),
                    status: chan_server::WorkspaceStatus::Running,
                    error: None,
                    label: "docs".into(),
                    on: true,
                    library_id: Some("lib-sleep".into()),
                    devserver_id: None,
                    prefix: "docs-3c4d".into(),
                });
            windows_store.lock().unwrap().push(sample_remote_record(
                "lib-sleep",
                "w-2",
                chan_server::WindowKind::Terminal,
            ));
            tmux_store
                .lock()
                .unwrap()
                .push(chan_server::TmuxConnectionRecord {
                    connection: "term/wake".into(),
                    library_id: "lib-sleep".into(),
                    origin: chan_server::TmuxOrigin {
                        program: "tmux".into(),
                        command: Some("tmux -CC".into()),
                        local: true,
                    },
                    version: "3.4".into(),
                    session: None,
                    windows: Vec::new(),
                    window_cap: 8,
                    errors: Vec::new(),
                    control_window: "w-ctrl".into(),
                });

            let wait_recovered = notify.notified();
            tokio::pin!(wait_recovered);
            wait_recovered.as_mut().enable();
            mobile_auth::complete_foreground_resume(app.handle(), &state, None).await;
            tokio::time::timeout(std::time::Duration::from_secs(1), wait_recovered)
                .await
                .expect("complete_foreground_resume must resync devserver poll without waiting 5s");

            assert!(!state.devserver_feed.is_down(&synth_id));
            assert!(!reg.list()[0].rows_hidden);
            assert_eq!(state.devserver_feed.workspaces().len(), 2);
            assert_eq!(state.devserver_feed.windows().len(), 2);
            assert_eq!(state.devserver_feed.tmux_connections().len(), 1);

            teardown_devserver_connection(app.handle(), &state, &synth_id).await;
        })
        .await;

        auth::test_gateway_pats()
            .lock()
            .unwrap()
            .remove(&identity_origin);
        server.abort();
    }

    #[tokio::test]
    async fn rostered_devserver_window_feed_closes_watch_on_invalidation() {
        use axum::extract::ws::{Message as AxumWsMessage, WebSocketUpgrade};
        use chan_server::DevserverRegistry;

        let (watch_closed_tx, mut watch_closed_rx) = tokio::sync::mpsc::unbounded_channel();
        let (watch_open_tx, mut watch_open_rx) = tokio::sync::mpsc::unbounded_channel();
        let ds64 = "7".repeat(64);
        let owner_user_id = uuid::Uuid::from_u128(777);
        let peer_port_cell = Arc::new(std::sync::OnceLock::<u16>::new());

        let ds64_entry = ds64.clone();
        let router = axum::Router::new()
            .route(
                "/mobile/v1/devserver/entry",
                axum::routing::post({
                    let peer_port_cell = Arc::clone(&peer_port_cell);
                    move || {
                        let port = *peer_port_cell.get().unwrap();
                        let ds64 = ds64_entry.clone();
                        let proxy_origin =
                            format!("http://alice--777777777777.p1.localtest.me:{port}");
                        async move {
                            axum::Json(serde_json::json!({
                                "owner_user_id": owner_user_id,
                                "username": "alice",
                                "devserver_id": ds64,
                                "proxy_origin": proxy_origin,
                                "entry_exchange_url": format!("{proxy_origin}/_chan/entry"),
                                "entry_credential": "cred-health",
                            }))
                        }
                    }
                }),
            )
            .route(
                "/_chan/entry",
                axum::routing::post(|| async {
                    axum::http::Response::builder()
                        .status(axum::http::StatusCode::SEE_OTHER)
                        .header("location", "/")
                        .header(
                            "set-cookie",
                            "__Host-devserver_gate=gate-health; Path=/; Max-Age=120; HttpOnly",
                        )
                        .header(
                            "set-cookie",
                            "__Host-devserver_csrf=csrf-health; Path=/; Max-Age=120",
                        )
                        .body(axum::body::Body::empty())
                        .unwrap()
                }),
            )
            .route(
                "/api/library/workspaces",
                axum::routing::get(|| async {
                    axum::Json(Vec::<chan_server::LauncherWorkspace>::new())
                }),
            )
            .route(
                "/api/library/windows",
                axum::routing::get(|| async {
                    axum::Json(vec![sample_remote_record(
                        "lib-health",
                        "w-health",
                        chan_server::WindowKind::Terminal,
                    )])
                }),
            )
            .route(
                "/api/library/windows/watch",
                axum::routing::get({
                    let watch_closed_tx = watch_closed_tx.clone();
                    let watch_open_tx = watch_open_tx.clone();
                    move |headers: axum::http::HeaderMap, ws: WebSocketUpgrade| {
                        let watch_closed_tx = watch_closed_tx.clone();
                        let watch_open_tx = watch_open_tx.clone();
                        async move {
                            let cookie = headers
                                .get(axum::http::header::COOKIE)
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("")
                                .to_string();
                            assert!(cookie.contains("__Host-devserver_gate=gate-health"));
                            ws.on_upgrade(|mut socket| async move {
                                let _ = watch_open_tx.send(());
                                let win = sample_remote_record(
                                    "lib-health",
                                    "w-health",
                                    chan_server::WindowKind::Terminal,
                                );
                                let initial = serde_json::json!({
                                    "windows": [win],
                                    "tmux_connections": [],
                                })
                                .to_string();
                                if socket
                                    .send(AxumWsMessage::Text(initial.into()))
                                    .await
                                    .is_err()
                                {
                                    return;
                                }
                                while let Some(Ok(msg)) = socket.recv().await {
                                    if let AxumWsMessage::Text(text) = msg {
                                        if text.as_str() == r#"{"type":"ping"}"#
                                            && socket
                                                .send(AxumWsMessage::Text(
                                                    r#"{"type":"pong"}"#.into(),
                                                ))
                                                .await
                                                .is_err()
                                        {
                                            return;
                                        }
                                    }
                                }
                                let _ = watch_closed_tx.send(());
                            })
                        }
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        peer_port_cell.set(addr.port()).unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let (_dir, state) = test_state();
        let gateway_id = "gw-health";
        let identity_origin = format!("http://id.p1.localtest.me:{}", addr.port());
        let proxy_apex = format!("http://localtest.me:{}", addr.port());
        {
            let mut guard = state.store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            cfg.gateways.push(
                serde_json::from_value(serde_json::json!({
                    "id": gateway_id,
                    "url": identity_origin,
                }))
                .unwrap(),
            );
            guard.save(&cfg).unwrap();
        }
        state.gateway_manager.seed_test_runtime(
            gateway_id,
            devserver::GatewayDiscovery {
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
            vec![gateway::RosterDevserver {
                owner_user_id,
                owner: "alice".into(),
                devserver_id: ds64.clone(),
                label: "health-box".into(),
                online: true,
                shared: false,
                proxy_origin: Some(format!(
                    "http://alice--777777777777.p1.localtest.me:{}",
                    addr.port()
                )),
            }],
        );
        auth::test_gateway_pats().lock().unwrap().insert(
            identity_origin.clone(),
            auth::StoredPat {
                id: "pat-health".into(),
                secret: "secret-health".into(),
                label: "health".into(),
                expires_at: String::new(),
            },
        );
        let (_lib_home, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        let reg = config::DevserverConfigRegistry::new(
            Arc::clone(&state.store),
            Arc::clone(&state.devserver_remove_hook),
            Arc::clone(&state.devservers),
            Arc::clone(&state.devserver_connecting),
            Arc::clone(&state.devserver_feed),
            Arc::clone(&state.gateway_manager),
        );

        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let main =
            tauri::WebviewWindowBuilder::new(&app, "main", tauri::WebviewUrl::External(home))
                .build()
                .unwrap();
        let synth_id = gateway::synthesized_row_id(gateway_id, "alice", &ds64);
        let loopback_fabric = wireguard::tests::fabric().await;

        devserver::with_test_wireguard_http(loopback_fabric.address(), async {
            connect_devserver(app.handle().clone(), Arc::clone(&state), synth_id.clone())
                .await
                .expect("connect rostered devserver");

            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
            loop {
                let rows = reg.list();
                if let Some(health) = rows[0].connection_health.as_ref() {
                    if health.face == chan_server::ConnectionFace::Healthy
                        && !health.samples.is_empty()
                    {
                        break;
                    }
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "rostered devserver did not reach Healthy with a sample: {:?}",
                    reg.list()[0].connection_health
                );
                tokio::time::sleep(std::time::Duration::from_millis(15)).await;
            }

            // Returning to Computers nudges an immediate ping without waiting out the 3 s cadence.
            mobile_auth::navigate_main_to_launcher(&main, &state).unwrap();
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
            loop {
                let rows = reg.list();
                if rows[0]
                    .connection_health
                    .as_ref()
                    .is_some_and(|h| h.samples.len() >= 2 && h.samples.iter().all(Option::is_some))
                {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "navigate_main_to_launcher did not nudge a fresh ping: {:?}",
                    reg.list()[0].connection_health
                );
                tokio::time::sleep(std::time::Duration::from_millis(15)).await;
            }

            teardown_devserver_connection(app.handle(), &state, &synth_id).await;
            tokio::time::timeout(std::time::Duration::from_secs(2), watch_closed_rx.recv())
                .await
                .expect("plain teardown closes the watch socket")
                .expect("plain teardown watch socket closed signal");
            assert_eq!(reg.list()[0].connection_health, None);

            connect_devserver(app.handle().clone(), Arc::clone(&state), synth_id.clone())
                .await
                .expect("reconnect before invalidation");
            tokio::time::timeout(std::time::Duration::from_secs(2), watch_open_rx.recv())
                .await
                .expect("first watch opened")
                .expect("first watch open signal");
            tokio::time::timeout(std::time::Duration::from_secs(2), watch_open_rx.recv())
                .await
                .expect("reconnected watch opened")
                .expect("reconnected watch open signal");
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
            while reg.list()[0].connection_health.is_none() {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "reconnected health did not appear"
                );
                tokio::time::sleep(std::time::Duration::from_millis(15)).await;
            }

            state.bump_native_policy_generation(&synth_id);
            wireguard::invalidate_native(app.handle(), &state, gateway_id);
            tokio::time::timeout(std::time::Duration::from_secs(2), watch_closed_rx.recv())
                .await
                .expect("invalidation closes the watch socket")
                .expect("watch socket closed signal");
            assert_eq!(reg.list()[0].connection_health, None);
        })
        .await;

        auth::test_gateway_pats()
            .lock()
            .unwrap()
            .remove(&identity_origin);
        server.abort();
    }

    #[tokio::test]
    async fn request_close_window_discards_remote_window_and_returns_to_launcher() {
        let deleted = Arc::new(Mutex::new(Vec::<String>::new()));
        let deleted_h = Arc::clone(&deleted);
        let windows = Arc::new(Mutex::new(vec![sample_remote_record(
            "lib-close",
            "w-close-1",
            chan_server::WindowKind::Workspace,
        )]));
        let windows_get = Arc::clone(&windows);
        let windows_del = Arc::clone(&windows);
        let fail_delete = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let fail_delete_h = Arc::clone(&fail_delete);

        let router = axum::Router::new()
            .route(
                "/api/library/windows",
                axum::routing::get(move || {
                    let list = windows_get.lock().unwrap().clone();
                    async move { axum::Json(list) }
                }),
            )
            .route(
                "/api/library/windows/{id}",
                axum::routing::delete(
                    move |axum::extract::Path(id): axum::extract::Path<String>| {
                        let deleted = Arc::clone(&deleted_h);
                        let windows = Arc::clone(&windows_del);
                        let fail = fail_delete_h.load(std::sync::atomic::Ordering::SeqCst);
                        async move {
                            deleted.lock().unwrap().push(id.clone());
                            if fail {
                                return axum::http::StatusCode::INTERNAL_SERVER_ERROR;
                            }
                            windows.lock().unwrap().retain(|w| w.window_id != id);
                            axum::http::StatusCode::NO_CONTENT
                        }
                    },
                ),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let (_dir, state) = test_state();
        let (_lib_home, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        let exact_origin = format!("http://127.0.0.1:{}", addr.port());
        let gateway = devserver::GatewayConn::new(
            exact_origin.clone(),
            format!("{exact_origin}/mobile/v1/devserver/entry"),
            exact_origin.clone(),
            "pat-close".into(),
        );
        gateway.seed_fresh_session_for_test("csrf-close");
        let conn = devserver::DevserverConn {
            https: false,
            host: "127.0.0.1".into(),
            port: addr.port(),
            token: "tok-close".into(),
            name: "close-box".into(),
            gateway: Some(Box::new(gateway)),
        };
        state.devservers.set("gw:close".into(), conn.clone());
        state
            .devserver_feed
            .register_windows("gw:close".into(), Arc::new(Mutex::new(Default::default())));
        refresh_devserver_windows(&state, "gw:close", &conn)
            .await
            .unwrap();
        assert!(state
            .devserver_feed
            .record_for_window_id("w-close-1")
            .is_some());

        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let main = runtime_capability::tests::window_at(&app, "main", home.as_str());

        assert_eq!(close_window_refusal(), None);

        // No-op when already on the loopback launcher.
        request_close_window_impl(&main, &state).await.unwrap();
        assert!(deleted.lock().unwrap().is_empty());

        // Remote window close deletes the window on the devserver, refreshes the feed,
        // clears WireGuard/remote tracking, and returns main to the loopback launcher.
        let remote_url = format!("{exact_origin}/notes/index.html?w=w-close-1&lib=lib-close");
        main.navigate(remote_url.parse().unwrap()).unwrap();
        wireguard::select_for_test(&state, "gw:close", &exact_origin);
        *state.last_remote_origin.lock().unwrap() =
            Some((exact_origin.clone(), "gw:close".to_string()));

        request_close_window_impl(&main, &state).await.unwrap();
        assert_eq!(deleted.lock().unwrap().as_slice(), ["w-close-1"]);
        assert!(state
            .devserver_feed
            .record_for_window_id("w-close-1")
            .is_none());
        assert!(same_page(&main.url().unwrap(), &home));
        assert!(state.selected_wireguard.lock().unwrap().is_none());
        assert!(state.last_remote_origin.lock().unwrap().is_none());

        // A page with no connected origin cannot use its library hint to
        // discard a window owned by a second, connected devserver.
        windows.lock().unwrap().push(sample_remote_record(
            "lib-foreign",
            "w-foreign",
            chan_server::WindowKind::Workspace,
        ));
        let foreign_origin = format!("http://localhost:{}", addr.port());
        let foreign_gateway = devserver::GatewayConn::new(
            foreign_origin.clone(),
            format!("{foreign_origin}/mobile/v1/devserver/entry"),
            foreign_origin,
            "pat-foreign".into(),
        );
        foreign_gateway.seed_fresh_session_for_test("csrf-foreign");
        let mut foreign_conn = conn.clone();
        foreign_conn.gateway = Some(Box::new(foreign_gateway));
        state
            .devservers
            .set("gw:foreign".into(), foreign_conn.clone());
        state.devserver_feed.register_windows(
            "gw:foreign".into(),
            Arc::new(Mutex::new(Default::default())),
        );
        refresh_devserver_windows(&state, "gw:foreign", &foreign_conn)
            .await
            .unwrap();
        assert!(state
            .devserver_feed
            .record_for_window_id("w-foreign")
            .is_some());
        main.navigate(
            "https://unconnected.example/notes?w=w-foreign&lib=lib-foreign"
                .parse()
                .unwrap(),
        )
        .unwrap();
        request_close_window_impl(&main, &state).await.unwrap();
        assert_eq!(deleted.lock().unwrap().as_slice(), ["w-close-1"]);
        assert!(state
            .devserver_feed
            .record_for_window_id("w-foreign")
            .is_some());
        assert!(same_page(&main.url().unwrap(), &home));

        // A failed discard of a window owned by this page's feed still
        // returns to Computers, leaving that feed entry intact.
        windows.lock().unwrap().push(sample_remote_record(
            "lib-close",
            "w-offline",
            chan_server::WindowKind::Workspace,
        ));
        refresh_devserver_windows(&state, "gw:close", &conn)
            .await
            .unwrap();
        fail_delete.store(true, std::sync::atomic::Ordering::SeqCst);
        let offline_url = format!("{exact_origin}/notes/index.html?w=w-offline&lib=lib-close");
        main.navigate(offline_url.parse().unwrap()).unwrap();
        request_close_window_impl(&main, &state).await.unwrap();
        assert_eq!(
            deleted.lock().unwrap().as_slice(),
            ["w-close-1", "w-offline"]
        );
        assert!(same_page(&main.url().unwrap(), &home));

        server.abort();
    }

    /// A devserver on loopback answering the direct connect's requests, the
    /// health probe unauthenticated and the rest only to `Bearer tok`.
    async fn fake_direct_devserver(
        protocol: u32,
    ) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        fake_direct_devserver_accepting(protocol, Arc::new(Mutex::new("tok".to_string()))).await
    }

    /// A fake direct devserver whose bearer token is `accepted`, which the
    /// test can change to play a rotation.
    async fn fake_direct_devserver_accepting(
        protocol: u32,
        accepted: Arc<Mutex<String>>,
    ) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        use axum::http::{HeaderMap, StatusCode};
        let authed = move |headers: &HeaderMap| -> Result<(), StatusCode> {
            let expected = format!("Bearer {}", accepted.lock().unwrap());
            match headers.get(axum::http::header::AUTHORIZATION) {
                Some(value) if value == expected.as_str() => Ok(()),
                _ => Err(StatusCode::UNAUTHORIZED),
            }
        };
        let router = axum::Router::new()
            .route(
                "/api/devserver/info",
                axum::routing::get(move |headers: HeaderMap| async move {
                    assert!(
                        headers.get(axum::http::header::AUTHORIZATION).is_none(),
                        "the health probe goes out before the token"
                    );
                    axum::Json(serde_json::json!({
                        "devserver_version": "0.0.0",
                        "protocol": protocol,
                        "host_label": "devbox",
                        "library_id": "lib-0123456789abcdef",
                        "os": "linux",
                        "pretty_name": "Debian GNU/Linux 13",
                    }))
                }),
            )
            .route(
                "/api/devserver/workspaces",
                axum::routing::get({
                    let authed = authed.clone();
                    move |headers: HeaderMap| async move {
                        authed(&headers)?;
                        Ok::<_, StatusCode>(axum::Json(serde_json::json!([{
                            "prefix": "/notes-1a2b",
                            "path": "/home/dev/notes",
                            "label": "notes",
                            "on": true,
                            "token": "ws-tok",
                        }])))
                    }
                }),
            )
            .route(
                "/api/library/windows",
                axum::routing::get({
                    let authed = authed.clone();
                    move |headers: HeaderMap| async move {
                        authed(&headers)?;
                        Ok::<_, StatusCode>(axum::Json(serde_json::json!([])))
                    }
                }),
            )
            .route(
                "/api/library/tmux",
                axum::routing::get({
                    let authed = authed.clone();
                    move |headers: HeaderMap| async move {
                        authed(&headers)?;
                        Ok::<_, StatusCode>(axum::Json(serde_json::json!([])))
                    }
                }),
            )
            .route(
                "/api/library/local-color",
                axum::routing::get({
                    let authed = authed.clone();
                    move |headers: HeaderMap| async move {
                        authed(&headers)?;
                        Ok::<_, StatusCode>(axum::Json(serde_json::json!({ "color": "#336699" })))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        (addr, task)
    }

    /// Let the connects of `state` reach the fake devserver, which a host
    /// test can serve only over plain http on this machine.
    fn admit_loopback_direct(state: &AppState) {
        state
            .admit_loopback_direct_for_test
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    fn save_direct_devserver(state: &AppState, url: &str, token: &str) -> String {
        let mut store = state.store.lock().unwrap();
        let mut cfg = store.get().unwrap();
        let id = "direct-1".to_string();
        cfg.devservers.push(config::Devserver {
            id: id.clone(),
            url: url.into(),
            script: String::new(),
            label: String::new(),
            token: token.into(),
            added_at: 0,
            auto_hide_control: false,
            gateway_owner: None,
            gateway_devserver_id: None,
        });
        store.save(&cfg).unwrap();
        id
    }

    #[tokio::test]
    async fn direct_devserver_connects_at_its_saved_address() {
        use chan_server::DevserverFeedSource;
        let (_dir, state) = test_state();
        let (addr, server) =
            fake_direct_devserver(chan_server::devserver_api::DEVSERVER_API_PROTOCOL).await;
        let id = save_direct_devserver(&state, &format!("http://{addr}"), "tok");
        admit_loopback_direct(&state);
        let app = runtime_capability::tests::mock_mobile_app();

        connect_devserver(app.handle().clone(), Arc::clone(&state), id.clone())
            .await
            .expect("a direct devserver connects");

        let conn = state.devservers.get(&id).expect("connected");
        assert!(conn.gateway.is_none());
        assert_eq!(conn.name, "devbox", "the health probe names the devserver");
        assert_eq!(
            state.devserver_feed.library_id_of(&id).as_deref(),
            Some("lib-0123456789abcdef")
        );
        let workspaces = state.devserver_feed.workspaces();
        assert_eq!(workspaces.len(), 1);
        assert!(!state.devserver_connecting.lock().unwrap().contains(&id));
        assert_eq!(
            state
                .devservers
                .entry_for_origin(&format!("http://{addr}"))
                .map(|(id, _)| id),
            Some(id.clone()),
            "native commands from its pages find this connection"
        );
        assert_eq!(
            runtime_capability::mint_exact_origin_grant(app.handle(), &format!("http://{addr}")),
            Ok(true),
            "a plain-http devserver's pages were granted native commands at connect"
        );

        teardown_devserver_connection(app.handle(), &state, &id).await;
        assert!(state.devservers.get(&id).is_none());
        server.abort();
    }

    #[tokio::test]
    async fn a_direct_devserver_disconnected_mid_connect_stays_disconnected() {
        let (_dir, state) = test_state();
        let (addr, server) =
            fake_direct_devserver(chan_server::devserver_api::DEVSERVER_API_PROTOCOL).await;
        let id = save_direct_devserver(&state, &format!("http://{addr}"), "tok");
        admit_loopback_direct(&state);
        let app = runtime_capability::tests::mock_mobile_app();
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        *state.connect_before_commit.lock().unwrap() =
            Some((Arc::clone(&entered), Arc::clone(&release)));
        let connecting = tokio::spawn(connect_devserver(
            app.handle().clone(),
            Arc::clone(&state),
            id.clone(),
        ));
        tokio::time::timeout(std::time::Duration::from_secs(30), entered.notified())
            .await
            .expect("the connect reached its commit");

        disconnect_devserver(app.handle(), &state, &id).await;
        release.notify_one();

        let outcome = tokio::time::timeout(std::time::Duration::from_secs(30), connecting)
            .await
            .expect("the connect settled")
            .expect("the connect did not panic");
        assert!(
            outcome.is_err(),
            "a connect overtaken by a disconnect must not commit"
        );
        assert!(!state.devservers.is_connected(&id));
        assert!(state.devservers.get(&id).is_none());
        assert!(!state.devserver_connecting.lock().unwrap().contains(&id));
        server.abort();
    }

    #[tokio::test]
    async fn direct_devserver_refuses_without_a_token_or_a_matching_protocol() {
        let (_dir, state) = test_state();
        let (addr, server) =
            fake_direct_devserver(chan_server::devserver_api::DEVSERVER_API_PROTOCOL + 1).await;
        admit_loopback_direct(&state);
        let app = runtime_capability::tests::mock_mobile_app();

        let id = save_direct_devserver(&state, &format!("http://{addr}"), "");
        let err = connect_devserver(app.handle().clone(), Arc::clone(&state), id.clone())
            .await
            .unwrap_err();
        assert!(err.contains("has no token"), "{err}");
        assert!(state.devservers.get(&id).is_none());

        {
            let mut store = state.store.lock().unwrap();
            let mut cfg = store.get().unwrap();
            cfg.devservers[0].token = "tok".into();
            store.save(&cfg).unwrap();
        }
        let err = connect_devserver(app.handle().clone(), Arc::clone(&state), id.clone())
            .await
            .unwrap_err();
        assert!(err.contains("management protocol"), "{err}");
        assert!(state.devservers.get(&id).is_none());
        assert!(!state.devserver_connecting.lock().unwrap().contains(&id));
        server.abort();
    }

    /// A connect refuses a direct address that is this phone or plain http
    /// before it sends anything.
    #[tokio::test]
    async fn a_direct_devserver_on_this_phone_or_plain_http_is_refused_at_connect() {
        let (_dir, state) = test_state();
        let (addr, server) =
            fake_direct_devserver(chan_server::devserver_api::DEVSERVER_API_PROTOCOL).await;
        let app = runtime_capability::tests::mock_mobile_app();

        for (url, expected) in [
            (format!("http://{addr}"), "is this phone"),
            (
                format!("https://localhost:{}", addr.port()),
                "is this phone",
            ),
            ("http://100.101.102.103:8787".to_string(), "over https only"),
        ] {
            let id = save_direct_devserver(&state, &url, "tok");
            let err = connect_devserver(app.handle().clone(), Arc::clone(&state), id.clone())
                .await
                .unwrap_err();
            assert!(
                err.contains(expected) && err.contains("tailscale serve --bg "),
                "{url}: {err}"
            );
            assert!(state.devservers.get(&id).is_none(), "{url}");
            assert!(
                !state.devserver_connecting.lock().unwrap().contains(&id),
                "{url}"
            );
            let mut store = state.store.lock().unwrap();
            let mut cfg = store.get().unwrap();
            cfg.devservers.clear();
            store.save(&cfg).unwrap();
        }
        server.abort();
    }

    /// A connect whose token the devserver refuses says so, and how to get
    /// the current one, instead of a bare HTTP 401.
    #[tokio::test]
    async fn a_direct_devserver_that_rejects_the_token_names_the_cause_at_connect() {
        let (_dir, state) = test_state();
        let (addr, server) =
            fake_direct_devserver(chan_server::devserver_api::DEVSERVER_API_PROTOCOL).await;
        let id = save_direct_devserver(&state, &format!("http://{addr}"), "stale");
        admit_loopback_direct(&state);
        let app = runtime_capability::tests::mock_mobile_app();

        let err = connect_devserver(app.handle().clone(), Arc::clone(&state), id.clone())
            .await
            .unwrap_err();
        assert!(
            err.contains(devserver::DIRECT_TOKEN_REJECTED)
                && err.contains("chan devserver rotate-token")
                && err.contains("chan devserver status --url"),
            "{err}"
        );
        assert!(state.devservers.get(&id).is_none());
        server.abort();
    }

    /// When a connected direct devserver starts refusing the token, as it
    /// does once the token rotates, the poll fires the rejected-token hook
    /// once with the message and stops polling with the dead token.
    #[tokio::test]
    async fn a_rotated_token_fires_the_rejection_hook_once_and_stops_the_direct_poll() {
        let (_dir, state) = test_state();
        let accepted = Arc::new(Mutex::new("tok".to_string()));
        let (addr, server) = fake_direct_devserver_accepting(
            chan_server::devserver_api::DEVSERVER_API_PROTOCOL,
            Arc::clone(&accepted),
        )
        .await;
        let id = save_direct_devserver(&state, &format!("http://{addr}"), "tok");
        admit_loopback_direct(&state);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(String, String)>();
        assert!(state
            .devserver_token_rejected_hook
            .set(Arc::new(move |id: &str, message: &str| {
                let _ = tx.send((id.to_string(), message.to_string()));
            }))
            .is_ok());
        let app = runtime_capability::tests::mock_mobile_app();
        connect_devserver(app.handle().clone(), Arc::clone(&state), id.clone())
            .await
            .expect("a direct devserver connects");

        *accepted.lock().unwrap() = "rotated".to_string();
        let processed = state.devserver_poll_processed.notified();
        tokio::pin!(processed);
        processed.as_mut().enable();
        state.devserver_poll_resync.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(5), processed)
            .await
            .expect("the poll processed the refusal");
        let (fired_id, message) = rx.try_recv().expect("the rejected-token hook fired");
        assert_eq!(fired_id, id);
        assert!(devserver::is_direct_token_rejection(&message), "{message}");
        assert!(state.devserver_feed.is_down(&id));

        // The poll has stopped: another resync brings no second refusal.
        state.devserver_poll_resync.notify_one();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(300), rx.recv())
                .await
                .is_err(),
            "the poll kept going with the rejected token"
        );
        server.abort();
    }

    /// The boot's rejected-token hook tells the person, naming the row, and
    /// disconnects it; on the launcher the notice shows at once.
    #[tokio::test]
    async fn rejecting_a_direct_devserver_token_tells_the_person_and_disconnects_the_row() {
        let (_dir, state) = test_state();
        let (_lib_home, _notify) = install_test_embedded(&state).await;
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        *state.main_url.lock().unwrap() = Some(home.clone());
        let (addr, server) =
            fake_direct_devserver(chan_server::devserver_api::DEVSERVER_API_PROTOCOL).await;
        let id = save_direct_devserver(&state, &format!("http://{addr}"), "tok");
        admit_loopback_direct(&state);
        let app = runtime_capability::tests::mock_mobile_app();
        // The launcher shows and its delivery script has run.
        let main = runtime_capability::tests::window_at(&app, "main", home.as_str());
        mobile_deliver_pending_show_card_impl(app.handle(), &main, &state, current_page(&state))
            .unwrap();
        connect_devserver(app.handle().clone(), Arc::clone(&state), id.clone())
            .await
            .expect("a direct devserver connects");
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        app.listen(gateway::LAUNCHER_NOTICE, move |event| {
            let _ = tx.send(event.payload().to_string());
        });

        reject_direct_devserver_token(
            app.handle(),
            &state,
            &id,
            "the devserver rejected this phone's token, test",
        )
        .await;

        let payload = rx.try_recv().expect("rejected-token notice emitted");
        let notice: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(notice["kind"], "error");
        assert_eq!(notice["source"]["type"], "devserver");
        assert_eq!(notice["source"]["id"], id.as_str());
        // Named as the launcher names the row: host:port, with no label.
        assert_eq!(notice["source"]["label"], addr.to_string());
        assert_eq!(notice["title"], "Devserver token rejected");
        assert_eq!(
            notice["message"],
            "the devserver rejected this phone's token, test"
        );
        assert!(state.pending_notices.lock().unwrap().is_empty());
        assert!(
            state.devservers.get(&id).is_none(),
            "the row is still connected"
        );
        server.abort();
    }

    /// A page other than the launcher has no notice listener, so a notice
    /// raised while one shows waits, one per row, for the launcher to load;
    /// a row removed in the meantime gets none.
    #[tokio::test]
    async fn a_rejected_token_notice_waits_for_the_launcher_while_a_page_shows() {
        let (_dir, state) = test_state();
        let (_lib_home, _notify) = install_test_embedded(&state).await;
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        let page: url::Url = "https://box.tail1234.ts.net/notes/index.html?w=w-1"
            .parse()
            .unwrap();
        *state.main_url.lock().unwrap() = Some(page.clone());
        let id = save_direct_devserver(&state, "https://box.tail1234.ts.net", "tok");
        {
            let mut store = state.store.lock().unwrap();
            let mut cfg = store.get().unwrap();
            cfg.devservers[0].label = "Build box".into();
            store.save(&cfg).unwrap();
        }
        let app = tauri::test::mock_app();
        let main =
            tauri::WebviewWindowBuilder::new(&app, "main", tauri::WebviewUrl::External(page))
                .build()
                .unwrap();
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        app.listen(gateway::LAUNCHER_NOTICE, move |event| {
            let _ = tx.send(event.payload().to_string());
        });

        reject_direct_devserver_token(app.handle(), &state, &id, "first").await;
        reject_direct_devserver_token(app.handle(), &state, &id, "second").await;
        reject_direct_devserver_token(app.handle(), &state, "removed-row", "gone").await;
        assert!(rx.try_recv().is_err(), "a page has no notice listener");
        assert_eq!(state.pending_notices.lock().unwrap().len(), 1);
        assert!(
            mobile_deliver_pending_show_card_impl(
                app.handle(),
                &main,
                &state,
                current_page(&state)
            )
            .is_err(),
            "delivery waits for the launcher page"
        );
        assert_eq!(state.pending_notices.lock().unwrap().len(), 1);

        main.navigate(home).unwrap();
        mobile_deliver_pending_show_card_impl(app.handle(), &main, &state, current_page(&state))
            .unwrap();
        let notice: serde_json::Value =
            serde_json::from_str(&rx.try_recv().expect("the waiting notice")).unwrap();
        assert_eq!(notice["source"]["id"], id.as_str());
        assert_eq!(notice["source"]["label"], "Build box");
        assert_eq!(notice["message"], "second");
        assert!(rx.try_recv().is_err(), "one notice per row");
        assert!(state.pending_notices.lock().unwrap().is_empty());
        mobile_deliver_pending_show_card_impl(app.handle(), &main, &state, current_page(&state))
            .unwrap();
        assert!(rx.try_recv().is_err(), "delivered once");
    }

    /// A notice is emitted only to a launcher that is current and has proven
    /// its listener. One raised while the launcher reloads, as the way back
    /// to Computers does after a wake, waits for the new page's delivery; a
    /// late delivery from the page being replaced takes nothing.
    #[tokio::test]
    async fn a_notice_raised_while_the_launcher_loads_waits_for_its_listener() {
        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let main = runtime_capability::tests::window_at(&app, "main", home.as_str());
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        app.listen(gateway::LAUNCHER_NOTICE, move |event| {
            let _ = tx.send(event.payload().to_string());
        });
        let notice = |message: &str| {
            gateway::LauncherNotice::new("error", "devserver", message, "", "t", message)
        };
        let delivered = |rx: &std::sync::mpsc::Receiver<String>| -> Vec<String> {
            rx.try_iter()
                .map(|payload| {
                    let notice: serde_json::Value = serde_json::from_str(&payload).unwrap();
                    notice["message"].as_str().unwrap().to_string()
                })
                .collect()
        };

        notify_launcher(app.handle(), &state, notice("before the launcher loaded"));
        on_main_page_load(main.as_ref(), tauri::webview::PageLoadEvent::Started, &home);
        on_main_page_load(
            main.as_ref(),
            tauri::webview::PageLoadEvent::Finished,
            &home,
        );
        assert!(delivered(&rx).is_empty(), "no delivery has run yet");
        let first = *state.delivery_evals.lock().unwrap().last().unwrap();
        mobile_deliver_pending_show_card_impl(app.handle(), &main, &state, first).unwrap();
        assert_eq!(delivered(&rx), ["before the launcher loaded"]);
        notify_launcher(app.handle(), &state, notice("while it listens"));
        assert_eq!(delivered(&rx), ["while it listens"]);

        mobile_auth::navigate_main_to_launcher(&main, &state).unwrap();
        notify_launcher(app.handle(), &state, notice("while it reloads"));
        assert!(
            delivered(&rx).is_empty(),
            "the reloading launcher has no listener"
        );
        mobile_deliver_pending_show_card_impl(app.handle(), &main, &state, first).unwrap();
        assert!(
            delivered(&rx).is_empty(),
            "the replaced page's late delivery takes nothing"
        );
        on_main_page_load(main.as_ref(), tauri::webview::PageLoadEvent::Started, &home);
        on_main_page_load(
            main.as_ref(),
            tauri::webview::PageLoadEvent::Finished,
            &home,
        );
        let second = *state.delivery_evals.lock().unwrap().last().unwrap();
        assert_ne!(second, first);
        mobile_deliver_pending_show_card_impl(app.handle(), &main, &state, second).unwrap();
        assert_eq!(delivered(&rx), ["while it reloads"]);
        assert!(state.pending_notices.lock().unwrap().is_empty());
    }

    /// A load that finishes after a native navigation's dispatch and before
    /// the next load starts belongs to the page being replaced: a launcher
    /// that finishes late, or Android's Finished for a load it dropped. It
    /// gets no delivery script, so what waits stays for the new launcher.
    #[tokio::test]
    async fn an_outgoing_launchers_late_finish_takes_no_delivery() {
        let (_dir, state) = test_state();
        let (_library, _notify) = install_test_embedded(&state).await;
        state.listeners_proved.store(true, Ordering::Release);
        let home = mobile_auth::mobile_launcher_url(&state).unwrap();
        let app = runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let main = runtime_capability::tests::window_at(&app, "main", home.as_str());
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        app.listen(gateway::LAUNCHER_NOTICE, move |event| {
            let _ = tx.send(event.payload().to_string());
        });
        on_main_page_load(main.as_ref(), tauri::webview::PageLoadEvent::Started, &home);
        on_main_page_load(
            main.as_ref(),
            tauri::webview::PageLoadEvent::Finished,
            &home,
        );
        let first = *state.delivery_evals.lock().unwrap().last().unwrap();
        mobile_deliver_pending_show_card_impl(app.handle(), &main, &state, first).unwrap();

        mobile_auth::navigate_main_to_launcher(&main, &state).unwrap();
        notify_launcher(
            app.handle(),
            &state,
            gateway::LauncherNotice::new("error", "devserver", "row", "", "t", "while it reloads"),
        );
        on_main_page_load(
            main.as_ref(),
            tauri::webview::PageLoadEvent::Finished,
            &home,
        );
        assert_eq!(
            *state.delivery_evals.lock().unwrap(),
            vec![first],
            "the outgoing launcher gets no delivery script"
        );
        assert!(rx.try_recv().is_err());

        on_main_page_load(main.as_ref(), tauri::webview::PageLoadEvent::Started, &home);
        on_main_page_load(
            main.as_ref(),
            tauri::webview::PageLoadEvent::Finished,
            &home,
        );
        let second = *state.delivery_evals.lock().unwrap().last().unwrap();
        mobile_deliver_pending_show_card_impl(app.handle(), &main, &state, second).unwrap();
        let notice: serde_json::Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(notice["message"], "while it reloads");
    }

    /// No more notices wait than the launcher shows at once, so a flush on
    /// its load evicts none of them.
    #[test]
    fn waiting_notices_fit_the_launchers_ring() {
        const NOTICES_TS: &str =
            include_str!("../../../web/packages/launcher/src/state/notices.svelte.ts");
        let ring = NOTICES_TS
            .split_once("const MAX_NOTICES = ")
            .and_then(|(_, rest)| rest.split_once(';'))
            .map(|(n, _)| n.trim().parse::<usize>().unwrap())
            .expect("the launcher's MAX_NOTICES");
        assert_eq!(PENDING_NOTICES_MAX, ring);
    }

    /// A release build of either phone app offers no WebView inspection.
    /// tauri-runtime-wry enables inspection in a release build only through
    /// tauri's `devtools` feature, so no manifest a phone build reads asks
    /// for it outside test dependencies: the workspace's, the shared crate's
    /// and each app's. Debug builds stay inspectable without it.
    #[test]
    fn no_phone_build_asks_tauri_for_devtools() {
        for (name, manifest) in [
            ("Cargo.toml", include_str!("../../../Cargo.toml")),
            ("mobile/common/Cargo.toml", include_str!("../Cargo.toml")),
            (
                "mobile/ios/Cargo.toml",
                include_str!("../../ios/Cargo.toml"),
            ),
            (
                "mobile/android/Cargo.toml",
                include_str!("../../android/Cargo.toml"),
            ),
        ] {
            let mut section = "";
            for line in manifest.lines().map(str::trim) {
                if line.starts_with('[') {
                    section = line;
                    continue;
                }
                if line.starts_with('#') || section.ends_with("dev-dependencies]") {
                    continue;
                }
                assert!(
                    !line.contains("devtools"),
                    "{name} asks for devtools under {section}: {line}"
                );
            }
        }
    }

    /// The launcher keeps the newest notices that wait for it.
    #[tokio::test]
    async fn waiting_launcher_notices_keep_the_newest() {
        let (_dir, state) = test_state();
        let app = tauri::test::mock_app();
        for n in 0..PENDING_NOTICES_MAX + 2 {
            notify_launcher(
                app.handle(),
                &state,
                gateway::LauncherNotice::new(
                    "error",
                    "devserver",
                    &format!("row-{n}"),
                    "",
                    "t",
                    "m",
                ),
            );
        }
        let pending = state.pending_notices.lock().unwrap();
        let ids: Vec<&str> = pending.iter().map(|notice| notice.source_id()).collect();
        let expected: Vec<String> = (2..PENDING_NOTICES_MAX + 2)
            .map(|n| format!("row-{n}"))
            .collect();
        assert_eq!(ids, expected.iter().map(String::as_str).collect::<Vec<_>>());
    }

    /// An https address on another machine earns its pages the native
    /// commands; any other direct address earns nothing.
    #[test]
    fn a_direct_devserver_over_https_on_another_machine_is_granted_native_commands() {
        let app = runtime_capability::tests::mock_mobile_app();
        let accepted =
            devserver::direct_conn("https://grant-test.tail1234.ts.net:8443", "tok").unwrap();
        grant_direct_origin(app.handle(), &accepted).unwrap();
        assert_eq!(
            runtime_capability::mint_exact_origin_grant(
                app.handle(),
                "https://grant-test.tail1234.ts.net:8443"
            ),
            Ok(false),
            "an accepted address was not granted its native commands"
        );
        for url in [
            "http://100.101.102.103:8787",
            "https://localhost:8443",
            "http://127.0.0.1:8787",
        ] {
            let refused = devserver::direct_conn(url, "tok").unwrap();
            grant_direct_origin(app.handle(), &refused).unwrap();
            assert_eq!(
                runtime_capability::mint_exact_origin_grant(
                    app.handle(),
                    &devserver::conn_base_origin(&refused)
                ),
                Ok(true),
                "{url} was granted native commands"
            );
        }
    }
}
