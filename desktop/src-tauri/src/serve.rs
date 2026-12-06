//! Local-workspace runtime and workspace-window helpers.
//!
//! chan-desktop opens local workspaces through the embedded chan-server
//! `WorkspaceHost`. Each workspace this desktop mounts is tracked in
//! `AppState.serves` by the root its registry row stores. chan-desktop links
//! `chan-workspace` and `chan-server` directly; there is no `chan`
//! binary at runtime. Registry mutations and feature toggles run
//! in-process against the embedded host's shared `Library`, and
//! local serving never spawns `chan serve`.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

use chan_server::{WindowKind, WindowRecord, WorkspaceLifecycleOutcome};

use tauri::{
    AppHandle, Emitter, LogicalPosition, LogicalSize, Manager, Runtime, WebviewUrl,
    WebviewWindowBuilder, WindowEvent,
};

use crate::config::{self, WindowGeometry};
use crate::AppState;

/// Tauri event emitted when any local runtime starts or stops. The
/// frontend reacts by re-fetching the workspace list.
pub const SERVES_CHANGED: &str = "serves-changed";

/// Window-title machine glyphs. A watched window's title leads with one of
/// these and the machine's name, so the OS title bar and window switcher say
/// at a glance which machine serves the window. Each carries the U+FE0E
/// text-presentation selector, so a font with an emoji form for the arrow
/// still draws it as monochrome text that stays legible in title-bar fonts.
const ICON_LOCAL: &str = "\u{2193}\u{FE0E}"; // down arrow: this desktop's own library
const ICON_REMOTE: &str = "\u{2191}\u{FE0E}"; // up arrow: a remote devserver

/// The machine name a local window's title carries where a devserver's title
/// carries the devserver's name. Lower case, as a host name reads.
const LOCAL_MACHINE: &str = "local";

/// Whether mounting a workspace should also mint a native window.
///
/// User-requested opens always mint one window, including when persisted
/// windows already exist. Boot restore mounts the workspace without minting so
/// an empty persisted set stays empty.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WorkspaceOpenMode {
    OpenWindow,
    RestoreOnly,
}

impl WorkspaceOpenMode {
    fn should_mint(self) -> bool {
        matches!(self, Self::OpenWindow)
    }
}

/// Open a local workspace through the embedded chan-server host.
///
/// `key` is the root the workspace's registry row stores. A workspace the host
/// already serves is not mounted again.
///
/// [`WorkspaceOpenMode::OpenWindow`] mints one window, even when persisted
/// windows already exist: after mounting, for a workspace the host already
/// serves, and for one whose mount another start published while this one
/// waited for it. [`WorkspaceOpenMode::RestoreOnly`] restores
/// only the persisted set, so a workspace whose windows were all closed stays
/// windowless on boot. A buried or hidden window keeps its record, so the
/// watcher restores it while honoring `should_show`'s `!hidden`.
pub async fn start<R: tauri::Runtime>(
    app: AppHandle<R>,
    state: Arc<AppState>,
    key: String,
    open_mode: WorkspaceOpenMode,
) -> Result<(), String> {
    let Some(embedded) = state.embedded.get() else {
        return Err("embedded local server is unavailable".to_string());
    };
    // The host decides whether the workspace is served: the launcher's on
    // and off, and a close by another spelling of the root, mount and
    // unmount through it and leave `serves` alone.
    if embedded.is_workspace_mounted_by_key(Path::new(&key)) {
        // A user-requested open still mints its one window: a handoff reaches
        // this key through the registry row whatever spelling of the root it
        // was sent. A restore mints nothing.
        if open_mode.should_mint() {
            embedded.mint_workspace_window(Path::new(&key))?;
        }
        return Ok(());
    }
    // An entry the host no longer serves is stale; left in place, the mount
    // below would read as a lost race and open no window.
    state.serves.lock().unwrap().remove(&key);
    embedded.open_workspace(&key).await?;
    let published_first = state.serves.lock().unwrap().insert(key.clone());
    if !published_first {
        // A concurrent `start` for this key won the race across the mount
        // await (the pre-check above guards only the pre-await instant).
        // Both callers are holding the SAME tenant: the prefix is derived
        // from the key alone and `open_or_get_registered_workspace` returns
        // the EXISTING mount for an already-mounted root, so the loser
        // mounted nothing of its own and has nothing to clean up. Closing
        // the shared prefix here would tear down the tenant the winner just
        // published, and a forced close skips the live-terminal refusal, so
        // it would kill the user's running terminals too. The workspace is
        // running, so a user-requested open mints its window as it would
        // for a workspace the host already serves, and a failed mint rolls
        // nothing back: the tenant is the winner's.
        if open_mode.should_mint() {
            embedded.mint_workspace_window(Path::new(&key))?;
        }
        return Ok(());
    }
    let _ = app.emit(SERVES_CHANGED, ());
    // A user-requested open always mints after the mount. Persisted rows became
    // live when the mount fired the library change signal, and the registry
    // orders the fresh row last for this workspace. Boot restore skips this
    // block so an empty persisted set stays empty. The registry remains the
    // sole window-creation authority; there is no imperative window build.
    if open_mode.should_mint() {
        if let Err(e) = embedded.mint_workspace_window(Path::new(&key)) {
            let removed = state.serves.lock().unwrap().remove(&key);
            if removed {
                let _ = stop_handle(None, &state, &key, true).await;
            }
            let _ = app.emit(SERVES_CHANGED, ());
            return Err(e);
        }
    }
    Ok(())
}

/// Drain every embedded tenant on normal process shutdown while preserving the
/// workspace overlay. The host starts all tenant shutdowns together, so shared
/// terminal and control-terminal tenants are included without multiplying the
/// grace period by the tenant count.
pub async fn stop_all(state: &AppState) {
    let count = {
        let mut serves = state.serves.lock().unwrap();
        let count = serves.len();
        serves.clear();
        count
    };
    tracing::info!(
        "shutdown: draining {count} workspace serves and all embedded tenants (overlay preserved)"
    );
    if let Some(embedded) = state.embedded.get() {
        if let Err(error) = embedded.shutdown_all().await {
            tracing::warn!(%error, "embedded tenant shutdown failed");
        }
    }
}

async fn stop_handle(
    app: Option<&AppHandle>,
    state: &AppState,
    key: &str,
    force: bool,
) -> Result<WorkspaceLifecycleOutcome, String> {
    let mut outcome = WorkspaceLifecycleOutcome::NotFound;
    if let Some(embedded) = state.embedded.get() {
        outcome = embedded.close_workspace_root(Path::new(key), force).await?;
    }
    if let Some(app) = app {
        if matches!(
            outcome,
            WorkspaceLifecycleOutcome::Completed | WorkspaceLifecycleOutcome::NotFound
        ) {
            // No imperative window teardown: unmounting fired the library change
            // signal, so the watcher reconciles the now-tenant-less windows closed
            // (their token emptied → not shown) while KEEPING the persisted records,
            // so turning the workspace back on reopens them at the same window_id.
            let _ = app.emit(SERVES_CHANGED, ());
        }
    }
    Ok(outcome)
}

/// Stable Tauri window-label prefix for a local workspace. Used to
/// recognise every window that belongs to the workspace when the user
/// has opened more than one (close-all on serve exit, capability
/// matching). Tauri labels must match `[a-zA-Z0-9_-]+`, and workspace
/// keys are filesystem paths, so we hash the key.
pub fn workspace_window_prefix(key: &str) -> String {
    let mut h = DefaultHasher::new();
    key.hash(&mut h);
    format!("workspace-{:016x}", h.finish())
}

/// The OS title of a watcher-opened window before its caption: the machine's
/// glyph, then the library's machine-neutral title behind the machine's name
/// (`chan_server::window_title_on_machine`), the devserver's name when the
/// window belongs to a connected devserver (`devserver_name`), else `local`.
/// A local window and a remote one read in the same shape, `local / chan
/// Window 1` or `geekom Terminal Window 2` behind their arrows, and each ends
/// with the title `cs window list` prints for it. Composed from the record's
/// naming fields, never from its `title`: a devserver of another release may
/// send that in another form, and it must not reach the title bar. Shared by
/// the open path and the watcher's retitle so both start from the same base.
pub(crate) fn watched_window_base_title(
    record: &WindowRecord,
    devserver_name: Option<&str>,
) -> String {
    let (icon, machine) = match devserver_name {
        Some(name) => (ICON_REMOTE, name),
        None => (ICON_LOCAL, LOCAL_MACHINE),
    };
    let title = chan_server::window_title_on_machine(
        machine,
        record.kind,
        record.ordinal,
        record.workspace_path.as_deref(),
    );
    format!("{icon} {title}")
}

/// The library's own name for `record`, as `cs window list` prints it: the
/// machine-neutral title its naming fields compose, with the caption in
/// brackets. A control row keeps the title its library gave it
/// (`Control Terminal`, a tmux connection's), which no naming field composes.
/// For a surface that cannot name the record's machine, such as a devserver
/// record whose connection has gone.
pub(crate) fn library_window_title(record: &WindowRecord) -> String {
    if record.control {
        return record.title.clone();
    }
    compose_window_title(
        &chan_server::window_title(
            record.kind,
            record.ordinal,
            record.workspace_path.as_deref(),
        ),
        watched_window_kind(record).unwrap_or("workspace"),
        &record.label,
    )
}

/// The SPA boot mode for a watcher-opened window. Never `control`: a control
/// row is not `persisted`, so the reconcile's show test excludes it and the
/// watcher never opens one.
pub(crate) fn watched_window_kind(record: &WindowRecord) -> Option<&'static str> {
    match record.kind {
        WindowKind::Terminal => Some("terminal"),
        WindowKind::Workspace => None,
    }
}

/// The full OS titlebar string a watcher-opened window should currently carry.
/// The retitle path compares against this, so it must reproduce exactly what
/// [`build_workspace_window_with_completion`] composed at open time.
pub(crate) fn watched_window_title(record: &WindowRecord, devserver_name: Option<&str>) -> String {
    compose_window_title(
        &watched_window_base_title(record, devserver_name),
        watched_window_kind(record).unwrap_or("workspace"),
        &record.label,
    )
}

/// The OS titlebar string for a window: its base title, then the user's
/// caption in brackets when there is one (`chan_shell::captioned_window_title`,
/// the composition `cs window list` prints the caption with).
///
/// The one composer for both the build path and the watcher's retitle. They MUST
/// agree byte-for-byte: the retitle compares against the live `window.title()`
/// to decide whether to write, so a second, subtly different formatter would
/// make every reconcile rewrite the title.
///
/// A control terminal keeps its base verbatim and carries no caption -- the
/// label route refuses to set one on a control row.
pub(crate) fn compose_window_title(base: &str, kind: &str, caption: &str) -> String {
    if kind == "control" {
        return base.to_string();
    }
    chan_shell::captioned_window_title(base, caption)
}

/// True when a Tauri label belongs to a watcher-opened SPA webview that accepts
/// the `chan:command` dispatch bridge.
pub fn is_workspace_webview_label(label: &str) -> bool {
    // Watcher-opened local windows carry the composite native label
    // `local::<window_id>`; they host the same embedded SPA.
    label.starts_with("local::")
        // Watcher-opened devserver windows carry `lib-<hex>::<window_id>` -- the
        // same SPA, served by the remote devserver.
        || label.starts_with("lib-")
}

/// The URL of a local window's page: its serving tenant's shell on the
/// embedded loopback server at `addr`, with the record's token for the page to
/// take. The window's build, its system-browser copy and its Reload all start
/// from this string.
fn local_window_url(addr: SocketAddr, record: &WindowRecord) -> String {
    format!(
        "http://{addr}{}/index.html?t={}",
        record.prefix, record.token
    )
}

/// Open (or rebuild-in-place at the same label) a native window for a
/// library-minted local window `record`, driven by the window watcher (the
/// SOLE caller). The Tauri label is the composite native key
/// `{library_id}::{window_id}`; the loaded SPA carries `?w=<window_id>` -- the
/// bare per-library session key, decoupled from the OS-window label. Local
/// tenants are always up, so the tenant URL loads directly (no connecting
/// screen). An off workspace carries an empty token and the SPA turns it on
/// before attaching.
pub(crate) fn open_watched_local_window(
    app: &AppHandle,
    addr: SocketAddr,
    record: &WindowRecord,
    completion: WindowBuildCompletion,
) -> Result<(), String> {
    let label = crate::window_watcher::native_label(record);
    let url = local_window_url(addr, record);
    let title = watched_window_base_title(record, None);
    let kind = watched_window_kind(record);
    build_workspace_window_with_completion(
        app,
        WindowSpec {
            label: &label,
            session_id: &record.window_id,
            library_id: &record.library_id,
            title: &title,
            caption: &record.label,
            url: &url,
            connecting: None,
            kind,
            start_terminal: record.start_terminal,
        },
        completion,
    )
}

/// Navigate the open local window of `record` to its page's URL again, for a
/// Reload. The page keeps its token only in session storage, where an in-page
/// reload looks for it and where WebKit can lose it with its network process;
/// the URL carries the record's token, the serving tenant's live one, which
/// the window watcher shows a window only with. The target is the one the
/// window was built with: its session, kind and seed parameters, this
/// desktop's holder tag and the transparency mark. A window that is not open
/// is gone, and none is built here.
pub(crate) fn reload_watched_local_window<R: Runtime>(
    app: &AppHandle<R>,
    addr: SocketAddr,
    record: &WindowRecord,
) -> Result<RetargetOutcome, String> {
    let label = crate::window_watcher::native_label(record);
    let Some(window) = app.get_webview_window(&label) else {
        return Ok(RetargetOutcome::Gone);
    };
    let mut target = workspace_window_target_url(
        app,
        &label,
        &record.window_id,
        &record.library_id,
        &local_window_url(addr, record),
        watched_window_kind(record),
        WindowTargetOptions {
            holder: desktop_holder_tag(),
            start_terminal: record.start_terminal,
        },
    )?;
    // The window was built transparent; the page it navigates to must know.
    mark_transparent_window(&mut target);
    window
        .navigate(target)
        .map_err(|e| format!("reloading {label}: {e}"))?;
    Ok(RetargetOutcome::Navigated)
}

/// Open a watched REMOTE (devserver) window -- the watcher's analog of
/// [`open_watched_local_window`], but the SPA is served by the remote devserver
/// at `host:port`, so the navigate target is the assembled tenant URL and the
/// window routes through the connecting screen (the remote may be down). The
/// native label is the composite `{library_id}::{window_id}`; `?w=` is the bare
/// `window_id` (decoupled), carried as the SPA session id.
pub(crate) fn open_watched_remote_window(
    app: &AppHandle,
    url: &str,
    devserver_name: &str,
    record: &WindowRecord,
    completion: WindowBuildCompletion,
) -> Result<(), String> {
    let label = crate::window_watcher::native_label(record);
    let title = watched_window_base_title(record, Some(devserver_name));
    let kind = watched_window_kind(record);
    build_workspace_window_with_completion(
        app,
        WindowSpec {
            label: &label,
            session_id: &record.window_id,
            library_id: &record.library_id,
            title: &title,
            caption: &record.label,
            url,
            connecting: Some(url),
            kind,
            start_terminal: record.start_terminal,
        },
        completion,
    )
}

#[derive(Default)]
pub(crate) struct RetargetTickets(Mutex<HashMap<String, Arc<()>>>);

#[derive(Clone)]
pub(crate) struct RetargetTicket {
    label: String,
    identity: Arc<()>,
}

impl RetargetTickets {
    pub(crate) fn begin(&self, label: &str) -> RetargetTicket {
        let identity = Arc::new(());
        self.0
            .lock()
            .unwrap()
            .insert(label.to_string(), Arc::clone(&identity));
        RetargetTicket {
            label: label.to_string(),
            identity,
        }
    }

    pub(crate) fn cancel(&self, label: &str) {
        self.0.lock().unwrap().remove(label);
    }

    pub(crate) fn cancel_prefix(&self, prefix: &str) {
        self.0
            .lock()
            .unwrap()
            .retain(|label, _| !label.starts_with(prefix));
    }

    // Dispatch and navigation share this lock so a new ticket cannot arrive
    // between the currency check and enqueueing the native navigation.
    pub(crate) fn with_current<T>(
        &self,
        ticket: &RetargetTicket,
        action: impl FnOnce() -> T,
    ) -> Option<T> {
        let entries = self.0.lock().unwrap();
        let result = entries
            .get(&ticket.label)
            .filter(|identity| Arc::ptr_eq(identity, &ticket.identity))
            .map(|_| action());
        drop(entries);
        result
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RetargetOutcome {
    Navigated,
    Gone,
    NotReady,
    Superseded,
}

async fn retarget_window<F: std::future::Future<Output = crate::ProbeResult>>(
    mut probe: impl FnMut() -> F,
    exists: impl Fn() -> bool,
    navigate: impl FnOnce() -> Result<RetargetOutcome, String>,
) -> Result<RetargetOutcome, String> {
    if !exists() {
        return Ok(RetargetOutcome::Gone);
    }
    let result = probe().await;
    if !exists() {
        return Ok(RetargetOutcome::Gone);
    }
    if !result.reachable {
        return Ok(RetargetOutcome::NotReady);
    }
    navigate()
}

/// Probe a live watched remote window once and navigate it in place if ready.
/// A not-ready target keeps the current page; the watcher settles its current
/// attempt as waiting for another try. A gone window is never built here, and
/// a superseded ticket cannot navigate. Navigation keeps the native window and
/// its geometry, and `raise` shows the window after it.
pub(crate) async fn retarget_watched_remote_window(
    app: &AppHandle,
    url: &str,
    record: &WindowRecord,
    ticket: &RetargetTicket,
    raise: bool,
) -> Result<RetargetOutcome, String> {
    let label = crate::window_watcher::native_label(record);
    let Some(window) = app.get_webview_window(&label) else {
        return Ok(RetargetOutcome::Gone);
    };
    let kind = watched_window_kind(record);
    let mut target = workspace_window_target_url(
        app,
        &label,
        &record.window_id,
        &record.library_id,
        url,
        kind,
        WindowTargetOptions {
            holder: desktop_holder_tag(),
            start_terminal: record.start_terminal,
        },
    )?;
    // The window was built transparent; the page it navigates to must know.
    mark_transparent_window(&mut target);
    let state = app.state::<Arc<AppState>>();
    retarget_window(
        || crate::probe_url(window.clone(), url.to_string()),
        || app.get_webview_window(&label).is_some(),
        || {
            state
                .retarget_tickets
                .with_current(ticket, || {
                    navigate_in_place(&label, || window.navigate(target), || window.show(), raise)
                })
                .unwrap_or(Ok(RetargetOutcome::Superseded))
        },
    )
    .await
}

/// Navigate a window in place, then show it when its dispatch raises it. A
/// window that fails to show stays navigated; the failure is logged.
fn navigate_in_place(
    label: &str,
    navigate: impl FnOnce() -> tauri::Result<()>,
    show: impl FnOnce() -> tauri::Result<()>,
    raise: bool,
) -> Result<RetargetOutcome, String> {
    navigate().map_err(|e| format!("retargeting {label}: {e}"))?;
    if raise {
        if let Err(e) = show() {
            tracing::warn!(label = %label, error = %e, "showing retargeted devserver window failed");
        }
    }
    Ok(RetargetOutcome::Navigated)
}

/// Mint a standalone terminal window. Like every local window it is a library
/// registry row (`local::<id>`), so it persists and restores across quit/reopen;
/// the watcher opens it (in `?kind=terminal` mode) at the ONE shared `/terminal`
/// tenant, mounted on first use. All terminal windows share that tenant -- so a
/// terminal moved between windows keeps its live PTY -- and it lives for the
/// process lifetime (orphaned PTYs idle-prune). Returns the new window's id
/// as the registry stores it, which is what `cs window new` prints.
pub async fn spawn_local_terminal_window(state: Arc<AppState>) -> Result<String, String> {
    spawn_local_terminal_window_with_focus(state, true).await
}

/// Mint a terminal window with its initial native-focus request set before
/// the watcher is notified of the new row.
pub async fn spawn_local_terminal_window_with_focus(
    state: Arc<AppState>,
    focus: bool,
) -> Result<String, String> {
    let Some(embedded) = state.embedded.get() else {
        return Err("embedded local server is unavailable".to_string());
    };
    // Ensure the shared terminal tenant is mounted (records its prefix so the
    // minted record resolves to it); cached after the first mount.
    embedded.open_terminal().await?;
    // Mint the window; the watcher opens it. The registry is the sole window
    // authority, so the terminal can never be double-opened and it persists.
    let record = embedded.mint_window_with_focus(WindowKind::Terminal, None, focus)?;
    Ok(record.window_id)
}

/// Open a throwaway standalone terminal window whose first terminal starts in
/// `cwd`: a `chan-term` launch handed over by another chan-desktop
/// process. Like [`spawn_local_terminal_window`] the watcher opens it at the
/// shared `/terminal` tenant, but its registry row is never saved, so a
/// relaunch does not restore it. Refused once a shutdown has started: the
/// updater's relaunch starts the new process while this one still holds the
/// handoff socket, and that process must boot rather than hand itself back.
/// Returns the native label because the handoff caller raises the window by label.
pub async fn spawn_throwaway_terminal_window(
    state: Arc<AppState>,
    cwd: std::path::PathBuf,
) -> Result<String, String> {
    if state
        .shutdown_started
        .load(std::sync::atomic::Ordering::SeqCst)
    {
        return Err(crate::single_instance::SHUTTING_DOWN.to_string());
    }
    if !cwd.is_absolute() {
        return Err(format!("{} is not an absolute path", cwd.display()));
    }
    let Some(embedded) = state.embedded.get() else {
        return Err("embedded local server is unavailable".to_string());
    };
    embedded.open_terminal().await?;
    let record = embedded.open_throwaway_terminal_window(&cwd)?;
    Ok(crate::window_watcher::native_label(&record))
}

/// Open `path` in a standalone window as `cs open PATH` does there, reusing
/// or minting the window and raising it: the handoff's `OpenPath`, and the
/// paths a launch that boots this desktop was given. Refused once a shutdown
/// has started, as [`spawn_throwaway_terminal_window`] is, so a launch meeting
/// a desktop on its way out waits for the endpoint and boots.
pub async fn open_path_in_standalone_window(
    state: Arc<AppState>,
    path: &str,
) -> chan_server::handoff::Response {
    use chan_server::handoff::Response;
    if state
        .shutdown_started
        .load(std::sync::atomic::Ordering::SeqCst)
    {
        return Response::Error {
            message: crate::single_instance::SHUTTING_DOWN.to_string(),
        };
    }
    let Some(embedded) = state.embedded.get() else {
        return Response::Error {
            message: "embedded local server is unavailable".to_string(),
        };
    };
    if let Err(message) = embedded.open_terminal().await {
        return Response::Error { message };
    }
    embedded.open_path_in_standalone_window(path).await
}

/// A spawned control terminal: its terminal tenant prefix, used to scrape the
/// token the connect script prints, to mint the control window's chan-library
/// registry row, and to reap the tenant on disconnect. The window is
/// addressed by its deterministic `control_terminal_label`, so the struct doesn't
/// carry the label.
pub struct ControlTerminal {
    pub prefix: String,
}

/// Spawn a control terminal: a standalone terminal window whose PTY runs a
/// devserver's connect script. The script brings the devserver up, possibly
/// over an interactive ssh session whose prompts the user answers in the
/// window. The control terminal stays open while its script runs and hides
/// after a successful connect only when the row's auto-hide option is set.
/// Its label is stable per devserver, so hiding and a later reopen find the
/// same window.
pub async fn spawn_control_terminal_window(
    app: AppHandle,
    state: Arc<AppState>,
    devserver_id: &str,
    script: String,
    display_name: &str,
) -> Result<ControlTerminal, String> {
    let Some(embedded) = state.embedded.get() else {
        return Err("embedded local server is unavailable".to_string());
    };
    let label = control_terminal_label(devserver_id);
    let title = if display_name.trim().is_empty() {
        "Control Terminal".to_string()
    } else {
        format!("Control Terminal - {}", display_name.trim())
    };
    let app_for_build = app.clone();
    let label_for_build = label.clone();
    let control = build_control_terminal(embedded, script, |url| async move {
        let (built_tx, built_rx) = tokio::sync::oneshot::channel();
        build_workspace_window_with_completion(
            &app_for_build,
            WindowSpec {
                label: &label_for_build,
                session_id: &label_for_build,
                // The control terminal runs on the local embedded library's shared
                // terminal tenant, so it belongs to the `local` library.
                library_id: "local",
                title: &title,
                caption: "",
                url: &url,
                connecting: None,
                // `control` (not `terminal`) puts the SPA in the singleton
                // control sub-mode: terminal-only, but with the tab strip / pane
                // chrome hidden and Cmd+T / splits disabled so it never spawns a
                // second tab. It is also the kind `GET /api/windows` reports,
                // keeping it distinct from persisted standalone terminals.
                kind: Some("control"),
                start_terminal: false,
            },
            Box::new(move |result| {
                let _ = built_tx.send(result);
            }),
        )?;
        built_rx
            .await
            .map_err(|_| "control window build was cancelled".to_string())??;
        Ok(())
    })
    .await?;
    raise_new_control_terminal_window(&app, &state, &label);
    Ok(control)
}

/// Raise a newly built control terminal on the main thread through the shared
/// raise path, so an explicit devserver connect (including a Windows CLI
/// handoff that granted foreground permission) brings the window forward
/// instead of leaving it behind the caller.
fn raise_new_control_terminal_window(app: &AppHandle, state: &Arc<AppState>, label: &str) {
    let app_for_raise = app.clone();
    let state_for_raise = Arc::clone(state);
    let label_for_raise = label.to_string();
    if let Err(error) = app.run_on_main_thread(move || {
        if !control_terminal_raise_allowed(&state_for_raise, &label_for_raise) {
            return;
        }
        if let Some(window) = app_for_raise.get_webview_window(&label_for_raise) {
            if let Err(error) = crate::raise::raise_window(&window) {
                tracing::warn!(
                    label = %label_for_raise,
                    %error,
                    "raising the control terminal failed"
                );
            }
        }
    }) {
        tracing::warn!(
            label = %label,
            %error,
            "scheduling the control terminal raise failed"
        );
    }
}

fn control_terminal_raise_allowed(state: &AppState, label: &str) -> bool {
    !state
        .shutdown_started
        .load(std::sync::atomic::Ordering::SeqCst)
        && !crate::last_window::put_away(state).contains(label)
}

/// Keep ownership of the tenant until its native window has been built.
async fn build_control_terminal<F, Fut>(
    embedded: &crate::embedded::EmbeddedServer,
    script: String,
    build: F,
) -> Result<ControlTerminal, String>
where
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    let (url, prefix) = embedded.open_terminal_with_command(script).await?;
    if let Err(error) = build(url).await {
        if let Err(cleanup_error) = embedded.close_terminal_tenant(&prefix).await {
            tracing::warn!(%prefix, %cleanup_error, "closing a failed control window's tenant failed");
        }
        return Err(error);
    }
    Ok(ControlTerminal { prefix })
}

/// Stable window label for a devserver's control terminal.
pub fn control_terminal_label(devserver_id: &str) -> String {
    format!("control-terminal-{devserver_id}")
}

/// Open the one window of a default-terminal launch over its `/exec` tenant
/// at `url`: a `control`-kind window (one PTY, chrome hidden, no redial after
/// the exit frame) under the fixed terminal-mode label. `title` is the OS
/// title verbatim, since `compose_window_title` keeps a control window's base
/// bare and nothing retitles a window the watcher does not own.
pub(crate) async fn spawn_terminal_mode_window(
    app: AppHandle,
    title: &str,
    url: &str,
) -> Result<(), String> {
    let (built_tx, built_rx) = tokio::sync::oneshot::channel();
    build_workspace_window_with_completion(
        &app,
        WindowSpec {
            label: crate::terminal_mode::WINDOW_LABEL,
            session_id: crate::terminal_mode::WINDOW_LABEL,
            // The tenant runs on the local embedded library's host.
            library_id: "local",
            title,
            caption: "",
            url,
            connecting: None,
            kind: Some("control"),
            start_terminal: false,
        },
        Box::new(move |result| {
            let _ = built_tx.send(result);
        }),
    )?;
    built_rx
        .await
        .map_err(|_| "terminal window build was cancelled".to_string())?
}

/// Resolve the id an open/hide op carries to a native window label. The
/// launcher's window affordance sends a BARE library-minted `window_id`
/// (e.g. `w-1a2b`), but a watched window's native label is the composite
/// `{library_id}::{window_id}` ([`crate::window_watcher::native_label`]) -- so a
/// bare id never matches `get_webview_window` directly. `cs window` callers
/// pass the full composite label already, so an id that is itself a live label
/// or already contains `::` is
/// used verbatim. Otherwise match the native window whose label ends with
/// `::{id}` -- among the OPEN windows, the buried list, and the connected
/// devserver feed. A buried WATCHED window (local:: and the devserver
/// `lib-<hex>::` family) has no live webview -- the reconcile destroyed it on
/// bury -- so it can't be found among the open windows; its full composite label
/// lives in the buried list. A server-hidden devserver window from a previous
/// session may not be locally buried either; its composite label still lives in
/// the feed. The view-driven un-bury in [`open_window_by_label`] needs the real
/// `lib-<hex>::` label. Only a bare `w-` id matching none of these falls back to
/// the `local::` composite.
pub(crate) fn resolve_window_label<R: Runtime>(app: &AppHandle<R>, id: &str) -> String {
    // A live window whose exact label IS `id` wins.
    if app.get_webview_window(id).is_some() {
        return id.to_string();
    }
    let mut candidates: Vec<String> = app.webview_windows().into_keys().collect();
    let state = app.state::<Arc<AppState>>();
    candidates.extend(state.buried_snapshot().into_iter().map(|(label, _)| label));
    candidates.extend(state.devserver_feed.window_labels());
    resolve_label_from(id, &candidates)
}

/// Pure resolution core (unit-testable without a live Tauri app): pick the
/// native label for `id` given the candidate native labels (the caller passes the
/// OPEN windows plus the buried list). A composite label (one containing `::`) is
/// used verbatim; a bare `window_id` matches the `{library_id}::{id}` candidate
/// (open or buried -- a buried watched window has no live webview but its composite
/// label is in the buried list). A full `control-terminal-` label is used
/// verbatim. A bare library-minted id (`w-<hex>`) matching no candidate resolves
/// to the `local::` composite as a last resort; any other unknown id stays
/// unchanged so the open path returns its ordinary "isn't open" error.
fn resolve_label_from(id: &str, candidates: &[String]) -> String {
    if id.contains("::") {
        return id.to_string();
    }
    let suffix = format!("::{id}");
    if let Some(label) = candidates.iter().find(|l| l.ends_with(&suffix)) {
        return label.clone();
    }
    // A control terminal has no `{library_id}::` prefix, so its full native
    // label is used verbatim.
    if id.starts_with("control-terminal-") {
        return id.to_string();
    }
    if id.starts_with("w-") {
        format!("local::{id}")
    } else {
        id.to_string()
    }
}

/// `cs window open`: focus a live window or un-hide a buried one. Errors when
/// the id names nothing the desktop can act on.
pub fn open_window_by_label(app: &AppHandle, label: &str) -> Result<(), String> {
    let label = resolve_window_label(app, label);
    let label = label.as_str();
    // A watched window -- LOCAL (`local::`) OR a DEVSERVER (`lib-<hex>::`) -- un-buries
    // through its watcher view: its bury DESTROYED the native window (the reconcile
    // closed it -- `local::` locally, `lib-` via the devserver view), so there
    // is NO webview to `show()`. `unbury_window` flips the right view and the
    // reconcile reopens it at its `window_id`. This must run even when there is no
    // live webview, so it precedes the `get_webview_window` check below; a
    // buried devserver STANDALONE terminal (`lib-<hex>::…`, destroyed webview)
    // reaches its watcher only through the `lib-` arm.
    if label.starts_with("local::") || label.starts_with("lib-") {
        crate::unbury_window(app, label);
        return Ok(());
    }
    if app.get_webview_window(label).is_some() {
        // Live (visible or hidden-alive -- e.g. a devserver window): `unbury_window`
        // shows + focuses, and drops it from the buried list / Window menu if it
        // was hidden.
        crate::unbury_window(app, label);
        return Ok(());
    }
    Err(format!("window {label} isn't open"))
}

/// The live window's OS title, else its label (a window whose webview is gone
/// or whose title cannot be read).
fn window_title_or_label(app: &AppHandle<impl Runtime>, label: &str) -> String {
    app.get_webview_window(label)
        .and_then(|w| w.title().ok())
        .unwrap_or_else(|| label.to_string())
}

/// What the webview of a window shows, as a close of that window reads it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PageReading {
    /// The bundled connecting page, `connecting.html`.
    Connecting,
    /// A page that was read and is not the connecting page.
    Other,
    /// No page was read: no window has the label, or its URL cannot be read.
    Unread,
}

/// Read the page that the webview of the window under `label` shows.
pub(crate) fn read_page(app: &AppHandle<impl Runtime>, label: &str) -> PageReading {
    match webview_url(app, label) {
        Some(url) if on_connecting_page(&url) => PageReading::Connecting,
        Some(_) => PageReading::Other,
        None => PageReading::Unread,
    }
}

/// What a window's webview reports as its own URL, or `None` when there is
/// no such window or its URL cannot be read. Production close routes read
/// on the main thread; a dead webview's `url()` can panic on a nil URL.
pub(crate) fn webview_url(app: &AppHandle<impl Runtime>, label: &str) -> Option<tauri::Url> {
    let window = app.get_webview_window(label)?;
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| window.url()))
        .ok()?
        .ok()
}

fn on_connecting_page(url: &tauri::Url) -> bool {
    url.path().ends_with("connecting.html")
}

/// Inputs for one SPA webview window build: identity (label/title),
/// where to point it, what to restore, and how to load.
struct WindowSpec<'a> {
    /// Unique Tauri window label: the OS-window identity, decoupled from the
    /// SPA session key (`session_id`). For most windows the two are equal; the
    /// window watcher's composite native label (`{library_id}::{window_id}`)
    /// differs from its bare `?w=` (`window_id`).
    label: &'a str,
    /// The `?w=` per-window SPA session key appended to the loaded URL -- what
    /// the SPA keys its session blob / `/ws` presence on. Equals `label`
    /// except for watcher-opened windows, which pass the bare `window_id`.
    session_id: &'a str,
    /// The owning chan-library's id, appended as `?lib=` so the SPA can scope
    /// cross-window tab drag-and-drop to the same library (`local` for the
    /// baked-in local disk library, `lib-<hex>` for a devserver).
    library_id: &'a str,
    /// The title before the caption: a watched window's
    /// [`watched_window_base_title`], whose `Window N` is the library's
    /// ordinal (the `#` `cs window list` prints), or a control window's title
    /// verbatim.
    title: &'a str,
    /// The library record's optional user caption (`WindowRecord::label`),
    /// appended to the composed title in brackets so the OS titlebar and window
    /// switcher name the window the way the launcher does. Empty when the
    /// library record has no caption, including for control terminals.
    caption: &'a str,
    /// The workspace/terminal URL the webview ultimately shows.
    url: &'a str,
    /// Load strategy. `None` (local) loads `url` directly via
    /// `WebviewUrl::External`: that backend is up before the window
    /// opens. `Some(display_url)` (remote) instead loads the bundled
    /// `connecting.html` and hands it the display URL plus the assembled
    /// navigate target through an injected `window.__CHAN_CONNECTING__`;
    /// the page probes the remote via `probe_url` and navigates on
    /// success. A direct External load of a down remote paints a blank white
    /// webview, which is why the connecting screen owns the first load.
    connecting: Option<&'a str>,
    /// `Some("terminal")` makes the SPA boot without a workspace (no
    /// workspace fetch; the file browser and editor ride the same tenant
    /// wherever it serves a filesystem); `Some("control")` is the stricter
    /// singleton control sub-mode (hidden chrome, one PTY); `None` is full
    /// workspace mode. Also the kind `GET /api/windows` reports.
    kind: Option<&'a str>,
    start_terminal: bool,
}

pub(crate) type WindowBuildCompletion = Box<dyn FnOnce(Result<(), String>) + Send>;

/// Mark a window URL as loading in a transparent native window. Every window
/// chan-desktop builds is built transparent, whatever it shows: a window's
/// transparency is fixed when it is built, the terminal background opacity is
/// not, and the page paints every surface but a terminal body opaque, so an
/// opaque window would only pin its terminal tabs at 100 for its lifetime.
/// The page paints a terminal body see-through only when its URL says so,
/// because a see-through page in an opaque window shows the window's own
/// background instead of the desktop; a URL that leaves the desktop (one for
/// a system browser) never carries the flag. Idempotent, so a retarget target
/// built from a URL that already carries the flag keeps one.
fn mark_transparent_window(url: &mut tauri::Url) {
    if url
        .query_pairs()
        .any(|(key, value)| key == "transparent" && value == "1")
    {
        return;
    }
    url.query_pairs_mut().append_pair("transparent", "1");
}

/// Keep the title bar of a macOS window opaque. Every window is built
/// transparent, which clears the native title bar along with the content, so
/// the desktop shows through it; a terminal body is what should. This gives the
/// title bar container an opaque layer in the window background colour,
/// behind the title bar's own material, traffic lights and title, which keep
/// their layout and dragging; the content stays below the title bar. The
/// colour is resolved for the appearance in effect when the window is built,
/// and again when a window's title bar returns from hosting its page's tab
/// bar. Main thread only, like every AppKit call; a no-op elsewhere.
#[cfg(target_os = "macos")]
pub(crate) fn keep_title_bar_opaque(window: &tauri::WebviewWindow) {
    paint_title_bar_backdrop(window, true);
}

/// Take away the layer [`keep_title_bar_opaque`] gives the title bar, while
/// the window's page draws its own tab bar under a transparent title bar
/// (`titlebar_tabs.rs`): the layer sits above the page in that band and would
/// cover the bar. Main thread only; a no-op elsewhere.
#[cfg(target_os = "macos")]
pub(crate) fn clear_title_bar_backdrop(window: &tauri::WebviewWindow) {
    paint_title_bar_backdrop(window, false);
}

/// Paint the title bar container's layer in the window background colour, or
/// clear it. Main thread only.
#[cfg(target_os = "macos")]
fn paint_title_bar_backdrop(window: &tauri::WebviewWindow, opaque: bool) {
    use objc2::encode::{Encoding, RefEncode};
    use objc2::msg_send;
    use objc2::runtime::{AnyClass, AnyObject, Bool};

    /// `CGColorRef`, opaque. Encoded as Core Graphics declares it, so the
    /// message checks objc2 runs in debug builds accept the call.
    #[repr(C)]
    struct CGColor {
        _private: [u8; 0],
    }
    // SAFETY: CGColorRef is a pointer to the CGColor struct, `^{CGColor=}`.
    unsafe impl RefEncode for CGColor {
        const ENCODING_REF: Encoding = Encoding::Pointer(&Encoding::Struct("CGColor", &[]));
    }
    /// `NSWindowCloseButton`.
    const CLOSE_BUTTON: usize = 0;

    if objc2::MainThreadMarker::new().is_none() {
        return;
    }
    let Ok(ns_window) = window.ns_window() else {
        return;
    };
    let Some(color_class) = AnyClass::get(c"NSColor") else {
        return;
    };
    // SAFETY: on the main thread (checked above). `ns_window` is the live
    // NSWindow Tauri owns for this window, and each selector is sent to the
    // AppKit class that declares it, with the argument and return types it
    // declares. Every returned object is borrowed for this call only.
    unsafe {
        let Some(ns_window) = ns_window.cast::<AnyObject>().as_ref() else {
            return;
        };
        let close: *mut AnyObject = msg_send![ns_window, standardWindowButton: CLOSE_BUTTON];
        let Some(close) = close.as_ref() else {
            return;
        };
        // The button sits in the title bar view, which sits in the title bar
        // container: the band across the top of the window.
        let title_bar: *mut AnyObject = msg_send![close, superview];
        let Some(title_bar) = title_bar.as_ref() else {
            return;
        };
        let container: *mut AnyObject = msg_send![title_bar, superview];
        let Some(container) = container.as_ref() else {
            return;
        };
        let _: () = msg_send![container, setWantsLayer: Bool::YES];
        let layer: *mut AnyObject = msg_send![container, layer];
        let Some(layer) = layer.as_ref() else {
            return;
        };
        let cg_color: *const CGColor = if opaque {
            let color: *mut AnyObject = msg_send![color_class, windowBackgroundColor];
            let Some(color) = color.as_ref() else {
                return;
            };
            msg_send![color, CGColor]
        } else {
            std::ptr::null()
        };
        let _: () = msg_send![layer, setBackgroundColor: cg_color];
    }
}

/// The scheduling result does not describe native window creation. Completion
/// runs after the main-thread builder has either installed the window or failed.
fn build_workspace_window_with_completion(
    app: &AppHandle,
    spec: WindowSpec<'_>,
    completion: WindowBuildCompletion,
) -> Result<(), String> {
    let WindowSpec {
        label: window_label,
        session_id,
        library_id,
        title,
        caption,
        url,
        connecting,
        kind,
        start_terminal,
    } = spec;
    app.state::<Arc<AppState>>()
        .native_closes
        .identity(window_label);
    if !library_id.is_empty() {
        let pane = app
            .state::<Arc<AppState>>()
            .embedded()
            .and_then(|embedded| embedded.pane_color(library_id));
        // Diagnostic: log whether `?pane=` is injected at build. A
        // `Some` here proves the desktop injects the colour at mint time (so a
        // new window blue-flashing is the web/ live-null revert, not a missing
        // injection); a `None` means the colour source (local store / devserver
        // colour cache) was empty at build (timing / consume).
        tracing::debug!(
            library_id,
            window = %window_label,
            pane_color = ?pane,
            "build_workspace_window_with_completion: ?pane= injection at mint time",
        );
    }
    let mut parsed = workspace_window_target_url(
        app,
        window_label,
        session_id,
        library_id,
        url,
        kind,
        WindowTargetOptions {
            holder: desktop_holder_tag(),
            start_terminal,
        },
    )?;
    // Before the connecting payload is assembled, so its navigate target
    // carries the flag as a direct load does.
    mark_transparent_window(&mut parsed);
    // The connecting page receives its inputs before any page script runs
    // (same mechanism as KEY_BRIDGE_JS). `target` is the fully-assembled
    // navigate URL (remote + ?w=<label>) so the SPA's per-window state survives
    // the success navigation.
    // The window kind rides the init script the same way so KEY_BRIDGE_JS
    // can route kind-dependent chords -- a control terminal's New-terminal
    // chord spawns a standalone window instead of toggling a tab it does
    // not have -- without scraping the kind off a URL the SPA is free to
    // rewrite.
    let kind_global = format!(
        "window.__CHAN_WINDOW_KIND__ = {};\n",
        serde_json::json!(kind.unwrap_or("workspace"))
    );
    let (webview_url, init_script) = match connecting {
        Some(display_url) => {
            // Follow the launcher's local light/dark choice; null follows the
            // OS. The connecting screen is local desktop chrome.
            let theme = app
                .state::<Arc<AppState>>()
                .embedded()
                .and_then(|e| e.local_theme());
            let payload = serde_json::json!({
                "url": display_url,
                "target": parsed.as_str(),
                "theme": theme,
            });
            let script =
                format!("window.__CHAN_CONNECTING__ = {payload};\n{kind_global}{KEY_BRIDGE_JS}");
            (WebviewUrl::App("connecting.html".into()), script)
        }
        None => (
            WebviewUrl::External(parsed),
            format!("{kind_global}{KEY_BRIDGE_JS}"),
        ),
    };
    let app_owned = app.clone();
    let label_owned = window_label.to_string();
    let title_owned = title.to_string();
    // The SPA's `?w=` session id (= `WindowRecord.window_id` for a watcher
    // window), owned so the 'static close handler can query the active-transfer
    // guard by it -- it diverges from the native label for watcher windows.
    let session_owned = session_id.to_string();
    // The passed kind (`terminal` / `control`) for terminal windows, else
    // "workspace" -- the kind `GET /api/windows` reports.
    // Captured owned so the 'static main-thread closure can hold it.
    let kind_owned = kind.unwrap_or("workspace").to_string();
    let caption_owned = caption.to_string();
    let library_owned = library_id.to_string();
    let res = app.run_on_main_thread(move || {
        // Defensive: window labels are unique-per-instance now, so
        // a collision shouldn't happen. If it ever does (e.g. some
        // future code reusing a stable label), destroy the stale
        // window so `build` doesn't panic.
        if let Some(old) = app_owned.get_webview_window(&label_owned) {
            let _ = old.destroy();
        }
        let state = app_owned.state::<Arc<AppState>>();
        let initial_focus = requested_initial_focus(state.inner(), &library_owned, &session_owned);
        // The composed "{base} [caption]" title. It is registered below once
        // the window builds, so `GET /api/windows` reports what the title bar
        // shows.
        let display_title = compose_window_title(&title_owned, &kind_owned, &caption_owned);
        // Resolve the desktop-local OS geometry to restore for this window
        // (keyed by the native label, matched against the live monitor
        // signature). When we will reposition / resize, the window builds HIDDEN
        // and the physical geometry is applied post-build before it shows
        // (`apply_geometry_plan` in the Ok arm) -- flash-free, and physical
        // desktop coordinates sidestep the builder's logical-pixel cross-DPI
        // ambiguity. A `Default` plan keeps the visible 1200x800 build below.
        let geometry_plan = resolve_geometry_plan(&app_owned, &label_owned);
        // The window reaches a gateway through the WireGuard proxy when the
        // process has one and this platform's webview takes it.
        let builder = crate::wireguard::with_webview_proxy(WebviewWindowBuilder::new(
            &app_owned,
            &label_owned,
            webview_url,
        ))
        .title(crate::privacy::window_title(
            &state,
            &label_owned,
            &display_title,
        ))
        .inner_size(1200.0, 800.0)
        .min_inner_size(640.0, 400.0)
        .resizable(true)
        .initialization_script(crate::privacy::BRIDGE)
        .initialization_script(init_script.as_str())
        // The explicit `zoom_in` / `zoom_out` / `zoom_reset`
        // IPC commands fired from KEY_BRIDGE_JS
        // are the primary path; this Tauri-level polyfill stays
        // on as a mousewheel + pinch fallback (the chord
        // overlap is harmless because KEY_BRIDGE_JS's capture-
        // phase listener calls preventDefault before the
        // polyfill's bubble-phase listener sees the keydown).
        // Requires `core:webview:allow-set-webview-zoom` on SPA windows per
        // capabilities/workspace.json.
        .zoom_hotkeys_enabled(true)
        // Hand HTML5 drag-and-drop to the page -- this must stay
        // disabled. With wry's native handler enabled, WebKit
        // never sees ANY drag on macOS (wry forwards to the OS
        // default only when the handler returns false, and
        // tauri-runtime-wry's handler returns true
        // unconditionally), which kills the editor/file-browser
        // drop zones AND in-page pane-to-pane tab moves. The
        // SPA's window-level drop guard owns the no-takeover
        // guarantee for stray OS file drops, and the terminal
        // path-print reads the drag pasteboard via
        // `read_dropped_paths` (dropped_paths.rs) instead of
        // native drag events. On the GTK desktops the window's
        // own drag signals are observed instead, so a page can
        // read a file dropped on it from another application
        // (dropped_files.rs).
        .disable_drag_drop_handler()
        // A page that hosts its tab bar in the title bar holds that mode for
        // its own origin only: a load from another origin gets the normal
        // title bar back as it starts, and a page of the same origin that does
        // not ask for the mode again soon after it has loaded gets it back
        // then (`titlebar_tabs.rs`).
        .on_page_load(|window, payload| match payload.event() {
            tauri::webview::PageLoadEvent::Started => {
                crate::titlebar_tabs::page_load_started(&window, payload.url());
            }
            tauri::webview::PageLoadEvent::Finished => {
                crate::titlebar_tabs::page_load_finished(&window);
            }
        });
        // Build hidden when restored geometry will be applied, so the window
        // never flashes at the default size/position before it is repositioned.
        let builder = if geometry_plan.builds_hidden() {
            builder.visible(false)
        } else {
            builder
        };
        // Every window, whatever it shows: see `mark_transparent_window`.
        let builder = builder.transparent(true).focused(initial_focus);
        let result = match builder.build() {
            Ok(window) => {
                if library_owned == LOCAL_MACHINE {
                    if let Some(embedded) = state.embedded() {
                        embedded.clear_initial_focus_suppression(&session_owned);
                    }
                }
                #[cfg(target_os = "macos")]
                keep_title_bar_opaque(&window);
                // Apply the restored OS geometry (physical px) and reveal the
                // window at its final size/position before anything else.
                apply_geometry_plan(&window, &label_owned, geometry_plan);
                // Record what other applications drop on the window, for the
                // page that cannot read a dropped file itself.
                crate::dropped_files::observe(&window);
                // The window set changed, so the Window menu's open
                // section is due a rebuild: the one menubar's on macOS,
                // every launcher bar's off it.
                crate::rebuild_window_menu(&app_owned);
                // Register the OS title + kind so `GET /api/windows` reports
                // the title the title bar shows (`cs window list` prints the
                // library's records, not this map). The `Destroyed` arm
                // below drops the entry. No-op without an embedded server
                // (there always is one in the desktop).
                if let Some(embedded) = state.embedded.get() {
                    embedded.window_titles().set(
                        &label_owned,
                        chan_server::WindowMeta {
                            title: display_title.clone(),
                            kind: Some(kind_owned.clone()),
                        },
                    );
                }
                let app_for_close = app_owned.clone();
                let label_for_close = label_owned.clone();
                let session_for_close = session_owned.clone();
                window.on_window_event(move |event| match event {
                    WindowEvent::CloseRequested { api, .. } => on_close_requested(
                        &app_for_close,
                        &label_for_close,
                        &session_for_close,
                        api,
                    ),
                    WindowEvent::Destroyed => on_destroyed(&app_for_close, &label_for_close),
                    WindowEvent::Focused(true) => {
                        crate::single_instance::note_focused(&app_for_close, &label_for_close)
                    }
                    _ => {}
                });
                Ok(())
            }
            Err(e) => {
                // Build failed: forget the title privacy mode recorded for
                // the window, as the destroy path does, so its refresh does
                // not keep it.
                crate::privacy::forget_window_title(
                    &app_owned.state::<Arc<AppState>>(),
                    &label_owned,
                );
                tracing::warn!(label = %label_owned, error = %e, "opening workspace window failed");
                Err(format!("opening workspace window {label_owned}: {e}"))
            }
        };
        completion(result);
    });
    res.map_err(|e| format!("scheduling workspace window for {window_label}: {e}"))
}

pub(crate) fn requested_initial_focus(state: &AppState, library_id: &str, window_id: &str) -> bool {
    if library_id != LOCAL_MACHINE {
        return true;
    }
    state
        .embedded()
        .is_none_or(|embedded| embedded.requests_initial_focus(window_id))
}

/// Hold the OS close request while a live SPA asks its close question. A page
/// without the SPA uses the native last-window decision before closing or
/// hiding. The separate default-terminal window retains its process-owned close.
/// Confirmed closes and owner teardown call `destroy()` and bypass this handler.
fn on_close_requested(
    app: &AppHandle,
    label: &str,
    session_id: &str,
    api: &tauri::CloseRequestApi,
) {
    // A default-terminal window is its whole process: closing it ends the
    // command, so it real-closes with no prompt and no bury.
    if label == crate::terminal_mode::WINDOW_LABEL {
        return;
    }
    let state = app.state::<Arc<AppState>>();
    // A launcher Hide action (or `cs window hide`) routes
    // through this same close path but is an explicit hide
    // gesture, not a red-dot: consume its one-shot flag here
    // and, once the transfer guards below clear, bury directly,
    // skipping the prompt. A genuine red-dot finds no flag and
    // asks. Read (not act) first so the transfer guards below
    // still run for a silent hide -- a hide mid-transfer must
    // not tear the transfer down without the prompt.
    let silent_hide = state.take_silent_hide(label);
    // Active-transfer guard (BEFORE any bury/close path): a
    // window with an in-flight upload/download must never close
    // silently and kill the transfer. A LOCAL window reports its
    // count through the embedded host (keyed on the `?w=` session
    // id), and its red-dot close DESTROYS it -- so the prompt
    // offers "Cancel transfer & close" vs "Keep open". A
    // connected-DEVSERVER window's transfer lives in the remote
    // SPA + server, surfaced via the `active_transfer` feed bit
    // (cached, keyed by composite label); its red-dot close only
    // HIDES it (the transfer keeps running in the live webview),
    // so that prompt is "Hide" vs "Keep open" -- the desktop never
    // cancels a remote transfer (the user does, from the SPA).
    if state
        .embedded
        .get()
        .map(|e| e.window_has_active_transfer(session_id))
        .unwrap_or(false)
    {
        api.prevent_close();
        prompt_transfer_close(app, &state, label);
        return;
    }
    if state.devserver_window_has_active_transfer(label) {
        api.prevent_close();
        prompt_devserver_transfer_close(app, &state, label);
        return;
    }
    // The explicit hide gesture buries directly, no prompt.
    // HOLD the close first: a connected control terminal buries via
    // `window.hide()` and needs the webview alive to reopen. An un-prevented close
    // proceeds to destroy it the moment this handler returns,
    // and the launcher eye's `/open` then 409s on a window
    // that no longer exists. The watcher families bury through
    // their view's reconcile, which closes the native window
    // itself, so holding the OS close is correct for them too.
    if silent_hide {
        api.prevent_close();
        bury_window_now(app, &state, label);
        return;
    }
    let page = read_page(app, label);
    let has_spa = page != PageReading::Connecting
        && if let Some(id) = label.strip_prefix("control-terminal-") {
            state.devservers.is_connected(id)
                && !state.control_terminal_dead.lock().unwrap().contains(id)
        } else {
            label.starts_with("local::") || label.starts_with("lib-")
        };
    if !has_spa {
        api.prevent_close();
        crate::native_close::request_without_page(app, label, page);
        return;
    }
    // A live workspace SPA: hold the OS close and hand the
    // decision to it. `w.eval` dispatches the host-agnostic
    // `chan:command` bridge (origin-agnostic, no ACL -- the same
    // channel the menu chords use); the SPA shows the Hide /
    // Close / Cancel overlay and calls back. Nothing is buried
    // until it does.
    api.prevent_close();
    let Some(window) = app.get_webview_window(label) else {
        return;
    };
    if let Err(e) = crate::raise::raise_window(&window) {
        tracing::warn!(label = %label, error = %e, "raising close-confirm window failed");
    }
    let _ = window.eval(CONFIRM_CLOSE_DISPATCH_JS);
}

/// Cleanup for every destroy path: the separate default-terminal window,
/// confirmed native-window closes, owner teardown, and app exit. Forgets the
/// window's privacy title,
/// drops the zoom entry and the title bar mode, and clears a buried registry
/// entry only when no watcher burial or pending hide keeps it in the hidden
/// windows.
fn on_destroyed(app: &AppHandle, label: &str) {
    // The window's launcher, if it built one, goes with it.
    crate::launcher_panel::forget_host(app, label);
    crate::dropped_files::forget(label);
    let state = app.state::<Arc<AppState>>();
    state.retarget_tickets.cancel(label);
    state.native_closes.forget(label);
    state.take_silent_hide(label);
    crate::clear_gateway_404_counts_for_window(&state.gateway_404_counts, label);
    crate::privacy::forget_window_title(&state, label);
    // Drop the registered OS title so `GET /api/windows`
    // stops reporting one for a window that's gone.
    if let Some(embedded) = state.embedded.get() {
        embedded.window_titles().remove(label);
    }
    state.live_window_zooms.lock().unwrap().remove(label);
    state.titlebar_windows.forget(label);
    let _cleanup = crate::download::drop_generated_downloads_for_window(label);
    // Keep a watcher-buried window or a pending devserver hide in the
    // reopen menu after the native surface is destroyed. Only a teardown
    // with neither view burial nor pending hide drops that entry.
    if !state.hidden_entry_outlives_destroy(label) {
        state.remove_buried(label);
    }
    // A destroyed window leaves the Window menu's open section even when it
    // was never buried.
    crate::rebuild_window_menu(app);
}

/// Compose the browser-facing URL for a freshly minted BROWSER window record:
/// the loopback base for its serving tenant plus the `?w=` / `?lib=` params the
/// SPA keys its per-window session on. The Window menu's "Open in Browser" hands
/// this to the system browser; the record carries browser affinity, so the
/// watcher never opens it as a native window.
pub(crate) fn browser_window_url<R: Runtime>(
    app: &AppHandle<R>,
    addr: SocketAddr,
    record: &WindowRecord,
) -> Result<tauri::Url, String> {
    let label = crate::window_watcher::native_label(record);
    let url = local_window_url(addr, record);
    let kind = watched_window_kind(record);
    workspace_window_target_url(
        app,
        &label,
        &record.window_id,
        &record.library_id,
        &url,
        kind,
        WindowTargetOptions {
            holder: None,
            start_terminal: record.start_terminal,
        },
    )
}

fn append_renderer_signal(url: &mut tauri::Url, webgl_renderer: Option<bool>) {
    let Some(webgl_renderer) = webgl_renderer else {
        if !url.query_pairs().any(|(key, _)| key == "chan-renderer") {
            return;
        }
        let retained = url
            .query_pairs()
            .filter(|(key, _)| key != "chan-renderer")
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect::<Vec<_>>();
        url.set_query(None);
        url.query_pairs_mut().extend_pairs(retained);
        return;
    };
    url.query_pairs_mut().append_pair(
        "chan-renderer",
        if webgl_renderer { "webgl" } else { "dom" },
    );
}

fn append_gpu_signal(url: &mut tauri::Url, gpu_available: bool) {
    url.query_pairs_mut()
        .append_pair("chan-gpu", if gpu_available { "1" } else { "0" });
}

struct WindowTargetOptions<'a> {
    holder: Option<&'a str>,
    start_terminal: bool,
}

fn workspace_window_target_url<R: Runtime>(
    app: &AppHandle<R>,
    window_label: &str,
    session_id: &str,
    library_id: &str,
    url: &str,
    kind: Option<&str>,
    options: WindowTargetOptions<'_>,
) -> Result<tauri::Url, String> {
    let WindowTargetOptions {
        holder,
        start_terminal,
    } = options;
    let Ok(mut parsed) = url.parse::<tauri::Url>() else {
        return Err(format!("bad chan URL for {window_label}: {url}"));
    };
    // Entry URLs cannot choose the desktop's configured name or pass it to
    // a system browser, which has an independent client identity.
    if parsed.query_pairs().any(|(key, _)| key == "client_name") {
        let retained = parsed
            .query_pairs()
            .filter(|(key, _)| key != "client_name")
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect::<Vec<_>>();
        parsed.set_query(None);
        parsed.query_pairs_mut().extend_pairs(retained);
    }
    if holder.is_some() {
        let state = app.state::<Arc<AppState>>();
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
    // The SPA keys its per-window session (panes/tabs, `/ws` presence) on
    // `?w=`; that is the `session_id`, NOT the Tauri label (they diverge only
    // for watcher-opened windows, where the label is the composite native key).
    parsed.query_pairs_mut().append_pair("w", session_id);
    // The page presents this desktop's claim on its event socket. The holder
    // list can then distinguish this webview from another desktop's page.
    if let Some(holder) = holder {
        parsed.query_pairs_mut().append_pair("h", holder);
    }
    // The desktop GUI bootstrap has already decided whether WebKit's
    // accelerated renderer is usable. Carry that one result to whichever
    // tenant serves the shell, including a remote devserver, so the SPA never
    // repeats driver detection or guesses from the operating system.
    append_renderer_signal(
        &mut parsed,
        crate::linux_gui_stack::webgl_renderer_available(),
    );
    append_gpu_signal(&mut parsed, crate::linux_gui_stack::gpu_available());
    // `kind=terminal` / `kind=control` are the SPA's only signal that this
    // window has no workspace (no workspace fetch); `control` additionally
    // selects the singleton control sub-mode. There is no third spelling: what
    // a standalone window can reach beyond its terminals -- the file browser
    // and the editor -- is the serving tenant's answer, declared in the shell
    // it serves. Workspace windows pass `None` and the SPA stays in full
    // workspace mode.
    if let Some(kind) = kind {
        parsed.query_pairs_mut().append_pair("kind", kind);
    }
    if kind.is_none() && start_terminal {
        parsed.query_pairs_mut().append_pair("start", "terminal");
    }
    // `lib=<library_id>` next to `?w=`/`?kind=` tells the SPA which chan-library
    // this window belongs to, so cross-window tab d&d accepts a drop only from
    // the same library. Current builders pass an id, including `local` for
    // control terminals. Keep the empty case as a defensive no-stamp guard.
    if !library_id.is_empty() {
        parsed.query_pairs_mut().append_pair("lib", library_id);
    }
    // `pane=<hex>` is the window's library pane-highlight colour: the
    // host's `pane_color` resolves the two sources behind one call -- local
    // (the installed `LocalColorStore`) vs a devserver (`DevserverEntry.color`
    // matched by `library_id`). The editor reads it on boot to tint the
    // active-pane highlight; absent -> the default accent. v1 = mint-time (no
    // live recolour of already-open windows).
    if !library_id.is_empty() {
        let pane = app
            .state::<Arc<AppState>>()
            .embedded()
            .and_then(|embedded| embedded.pane_color(library_id));
        if let Some(color) = pane {
            parsed.query_pairs_mut().append_pair("pane", &color);
        }
    }
    // `seed=0` tells a standalone window not to open its default terminal: it
    // was minted BY a routed `cs open`, and its content is the frame parked for
    // its first `/ws` attach. Without it the window opens a terminal the user
    // never asked for and the routed tab lands beside it. Deliberately its own
    // parameter rather than a third `kind=`: this is not a different KIND of
    // window, it is the same standalone window told what it will be handed.
    // Absent for every other window, including `cs window new`, which keeps
    // seeding a terminal because that is what it means.
    if !session_id.is_empty() {
        let routed = app
            .state::<Arc<AppState>>()
            .embedded()
            .map(|embedded| embedded.is_routed_mint(session_id))
            .unwrap_or(false);
        if routed {
            parsed.query_pairs_mut().append_pair("seed", "0");
        }
    }
    Ok(parsed)
}

/// A process-wide, non-secret claim identifying this desktop's webview sockets.
/// The sixteen random bytes are minted and cached once as lowercase hex. A
/// failed mint logs once and leaves the desktop untagged, so retry falls back
/// to the window record's connected bit.
pub(crate) fn desktop_holder_tag() -> Option<&'static str> {
    static TAG: OnceLock<Option<String>> = OnceLock::new();
    TAG.get_or_init(|| {
        let mut bytes = [0u8; 16];
        if let Err(error) = getrandom::getrandom(&mut bytes) {
            tracing::warn!(%error, "desktop holder tag could not be minted");
            return None;
        }
        Some(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
    })
    .as_deref()
}

/// Host-to-webview dispatch that asks the live workspace SPA to confirm an OS
/// red-dot close. Rides the same origin-agnostic `chan:command` DOM bridge the
/// menu chords use (`App.svelte`'s `onChanCommand`), so it needs no ACL and
/// reaches loopback and tunnel-served webviews alike. The SPA answers with a
/// Hide / Close / Cancel overlay.
const CONFIRM_CLOSE_DISPATCH_JS: &str = "window.dispatchEvent(new CustomEvent('chan:command', { detail: { name: 'app.window.confirmClose' } }));";

/// Bury an SPA window -- hide it, keep its record warm and reopenable -- WITHOUT
/// asking or teaching. The label prefix selects the mechanism, mirroring the
/// window classes `build_workspace_window_with_completion` mints:
///   - `local::<id>`: bury through the local watcher view (its reconcile closes
///     the native window) plus the legacy buried list; persist hidden=true.
///   - `lib-<hex>::<id>`: bury through the owning devserver's watcher view,
///     override the feed `connected` bit to hidden and re-push; queue a
///     persisted pending hide until its feed reads hidden or absent, then
///     persist. A label with no resolved devserver has no pending hide to retry.
///   - a connected `control-terminal-`: hide the webview in place and persist
///     hidden=true for its registry row.
///
/// Three callers reach here: an explicit hide gesture (`cs window hide` / the
/// launcher Hide action), the SPA's Hide choice from the close-confirm
/// overlay, and the close of a devserver window on its connecting page
/// (`close_devserver_window`). Close is the live page's sibling choice and
/// rides the `request_close_window` discard/destroy cascade.
pub(crate) fn bury_window_now(app: &AppHandle<impl Runtime>, state: &Arc<AppState>, label: &str) {
    // A watcher-managed local window (`local::<id>`): bury it through the
    // watcher view state (should_show false -> the reconcile closes the native
    // window; the record stays, reopenable from the Window menu). Mirror into
    // the legacy buried list so the menu lists it.
    if label.starts_with("local::") {
        // Capture OS geometry while the window is still alive -- the watcher
        // reconcile destroys the native window on bury.
        capture_window_geometry(app, label);
        let title = window_title_or_label(app, label);
        if let Some(view) = state.local_watcher_view() {
            view.bury(label);
        }
        state.bury_window(label, &title);
        // Persist hidden=true so the local window menu's Open/Hidden split and a
        // relaunch mirror it (routes local:: -> embedded).
        crate::persist_window_hidden(state, label, true);
        crate::rebuild_window_menu(app);
        return;
    }
    // A watcher-managed DEVSERVER window (`lib-<hex>::<id>`): bury it through
    // THAT devserver's watcher view (mirror local:: above) so its reconcile
    // CLOSES the webview -- dropping the `/ws`, so the remote pushes
    // `connected:false` and the launcher dot reflects hidden. The record stays,
    // reopenable from the Window menu / the dot.
    if label.starts_with("lib-") {
        // Capture OS geometry before the devserver reconcile closes the webview
        // on bury (a devserver window restoring its own size).
        capture_window_geometry(app, label);
        let title = window_title_or_label(app, label);
        let library_id = label.split("::").next().unwrap_or(label);
        let devserver_id = state.devserver_feed.devserver_id_for_library(library_id);
        if let Some(ds_id) = &devserver_id {
            if let Some(view) = state.devserver_watcher_views.lock().unwrap().get(ds_id) {
                view.bury(label);
            }
        }
        // Override the feed `connected` to hidden and re-push, so the launcher
        // dot flips even for a standalone terminal whose remote `/ws` never
        // reports disconnected.
        if state.devserver_feed.set_buried(label, true) {
            if let Some(embedded) = state.embedded() {
                embedded.signal_library_change();
            }
        }
        state.bury_window(label, &title);
        if let (Some(ds_id), Some((_, window_id))) = (devserver_id, label.split_once("::")) {
            state.pending_window_hides.queue(&ds_id, label, window_id);
        }
        // Persist hidden=true to the owning devserver (routes lib-<hex>:: -> its
        // remote /visibility route) so the next connect mirrors it.
        crate::persist_window_hidden(state, label, true);
        crate::rebuild_window_menu(app);
        return;
    }
    // A connected control terminal is the only non-watcher SPA window. Hide it
    // in place so the live connection endpoint stays warm and reopenable. Its
    // launcher is dropped, so the window shows its own page when it comes
    // back.
    capture_window_geometry(app, label);
    let Some(window) = app.get_webview_window(label) else {
        return;
    };
    let title = window.title().unwrap_or_else(|_| label.to_string());
    crate::launcher_panel::close_for_host(app, label);
    let _ = window.hide();
    state.bury_window(label, &title);
    // Persist hidden=true for the control terminal registry row.
    crate::persist_window_hidden(state, label, true);
    crate::rebuild_window_menu(app);
}

/// The active-transfer close guard's prompt (mirror of the live-shells confirm).
/// The caller has ALREADY `prevent_close`d, so:
/// - "Keep open" (the safe default / Escape) leaves the window untouched and
///   VISIBLE so the user watches the transfer's bubble finish -- a hold, NOT a
///   bury.
/// - "Cancel transfer & close" buries the watcher view (so the reconcile won't
///   reopen it) + keeps it in the Window menu, then DESTROYS the webview now.
///   That teardown triggers the SPA's pagehide cancellation for native and
///   browser transfers (server upload cleanup is already safe -- no
///   orphan/partial); the workspace's terminal PTYs survive server-side, so a
///   later reopen reconnects them with no transfer.
///
/// The result callback runs on the main thread (where the view/menu/destroy
/// mutations are safe); on macOS `native_dialog::confirm` defers the modal to a
/// later main-loop turn so this close handler stays non-blocking.
fn prompt_transfer_close(app: &AppHandle, state: &Arc<AppState>, label: &str) {
    let title = window_title_or_label(app, label);
    let app_cb = app.clone();
    let state_cb = Arc::clone(state);
    let label_cb = label.to_string();
    crate::native_dialog::confirm(
        app,
        "Transfer in progress",
        &format!(
            "\"{title}\" has a file transfer in progress. Cancel it and close the \
             window, or keep the window open until the transfer finishes?"
        ),
        "Cancel transfer & close",
        "Keep open",
        move |cancel_and_close| {
            if !cancel_and_close {
                // Keep open: `prevent_close` already kept it open + visible.
                return;
            }
            if let Err(error) = close_transfer_window(&app_cb, &state_cb, &label_cb) {
                tracing::warn!(%error, "transfer close refused");
                use tauri_plugin_dialog::DialogExt;
                app_cb
                    .dialog()
                    .message(error)
                    .title("Close Window")
                    .show(|_| {});
            }
        },
    );
}

fn close_transfer_window(
    app: &AppHandle<impl Runtime>,
    state: &Arc<AppState>,
    label: &str,
) -> Result<(), String> {
    crate::last_window::check(app, state, label, crate::last_window::Gesture::Hide)?;
    bury_window_now(app, state, label);
    if let Some(window) = app.get_webview_window(label) {
        window.destroy().map_err(|error| error.to_string())?;
    }
    Ok(())
}

/// Active-transfer guard prompt for a CONNECTED-DEVSERVER window. The transfer
/// lives in the remote SPA the webview hosts (and on the remote server), so the
/// desktop can't cancel it cleanly -- and DESTROYING the webview would just make
/// the devserver watcher reopen the window on its next feed push. So the choice
/// is hold vs hide, never "cancel": "Keep open" (default/Escape) stays visible to
/// watch it; "Hide" buries the window the normal devserver way (the webview stays
/// ALIVE and hidden, so the transfer keeps running, reopenable from the Window
/// menu). To actually cancel, the user uses the SPA's transfer bar. The result
/// callback runs on the main thread (where the hide/menu mutations are safe); on
/// macOS `native_dialog::confirm` defers the modal so this handler stays
/// non-blocking.
fn prompt_devserver_transfer_close(app: &AppHandle, state: &Arc<AppState>, label: &str) {
    let title = window_title_or_label(app, label);
    let app_cb = app.clone();
    let state_cb = Arc::clone(state);
    let label_cb = label.to_string();
    crate::native_dialog::confirm(
        app,
        "Transfer in progress",
        &format!(
            "\"{title}\" has a file transfer in progress. Keep the window open to \
             watch it finish, or hide it; the transfer keeps running in the \
             background (cancel it from the transfer bar if you need to)."
        ),
        "Hide window",
        "Keep open",
        move |hide| {
            if !hide {
                // Keep open: `prevent_close` already kept it open + visible.
                return;
            }
            // Hide the normal devserver way: the webview stays alive (so the
            // transfer continues), buried into the Window menu for reopen. Mirrors
            // the `else`-branch bury in the close handler, minus the second bury
            // notice (this prompt already explained the hide).
            if let Some(w) = app_cb.get_webview_window(&label_cb) {
                let t = w.title().unwrap_or_else(|_| label_cb.clone());
                crate::launcher_panel::close_for_host(&app_cb, &label_cb);
                let _ = w.hide();
                state_cb.bury_window(&label_cb, &t);
                crate::rebuild_window_menu(&app_cb);
            }
        },
    );
}

/// Map the live monitors to plain [`config::MonitorDesc`]s (full bounds + scale
/// for the signature; work area for the clamp). Empty on a monitor-query error,
/// which yields the degenerate `"0|"` signature -- a window then restores
/// size-only (no off-screen position) rather than crashing the open.
fn current_monitors(app: &AppHandle<impl Runtime>) -> Vec<config::MonitorDesc> {
    app.available_monitors()
        .unwrap_or_default()
        .iter()
        .map(monitor_desc)
        .collect()
}

/// One `tauri::Monitor` -> the plain descriptor the geometry math consumes.
fn monitor_desc(m: &tauri::Monitor) -> config::MonitorDesc {
    let pos = m.position();
    let size = m.size();
    let area = m.work_area();
    config::MonitorDesc {
        x: pos.x,
        y: pos.y,
        w: size.width,
        h: size.height,
        work_x: area.position.x,
        work_y: area.position.y,
        work_w: area.size.width,
        work_h: area.size.height,
        scale: m.scale_factor(),
    }
}

/// What to do with a window's geometry at build time. `Restore` re-applies a
/// stored rect in LOGICAL points (clamped to the monitor it belongs to, position
/// preserved when on-screen); `Default` leaves the builder's 1200x800 + OS
/// position. A `Restore` builds the window hidden and applies the points geometry
/// post-build (see [`apply_geometry_plan`]). `Debug` is logged in the `WINGEO`
/// diagnostics.
#[derive(Debug)]
pub(crate) enum GeometryPlan {
    Default,
    /// Logical-points restore rect. Points are the global AppKit window space, so
    /// a hidden window whose scale falls back to the main display still lands at
    /// the right size on its own monitor once the value is applied as logical.
    Restore {
        x: i32,
        y: i32,
        w: u32,
        h: u32,
    },
}

impl GeometryPlan {
    /// Whether the builder should start hidden (a `Restore` repositions /
    /// resizes post-build, so the window doesn't flash at the default first).
    pub(crate) fn builds_hidden(&self) -> bool {
        !matches!(self, GeometryPlan::Default)
    }
}

/// Build a `Restore` plan from a stored geometry: clamp it to the WORK area of
/// the monitor the stored rect belongs to (so the position is preserved when
/// on-screen, and the size is bounded to that monitor, not the primary). Falls
/// back to the union work-area box, then to the stored rect verbatim when no
/// monitors are known. Stored geometry is LOGICAL points, so the monitors are
/// converted to points first ([`config::to_points`]): physical monitor bounds
/// overlap across mixed DPI and would misattribute a window on a secondary
/// display to the primary, centering + shrinking it; points tile cleanly and
/// identify the right monitor.
fn plan_for_geometry(mons: &[config::MonitorDesc], g: &WindowGeometry) -> GeometryPlan {
    let pmons: Vec<config::MonitorDesc> = mons.iter().map(config::to_points).collect();
    let bbox = config::monitor_for_rect(&pmons, g.x, g.y, g.w, g.h)
        .map(|i| config::work_area_bbox(&pmons[i]))
        .or_else(|| config::union_work_bbox(&pmons));
    match bbox {
        Some(b) => {
            let (x, y, w, h) = config::clamp_rect_to_bbox(g.x, g.y, g.w, g.h, b);
            GeometryPlan::Restore { x, y, w, h }
        }
        None => GeometryPlan::Restore {
            x: g.x,
            y: g.y,
            w: g.w,
            h: g.h,
        },
    }
}

/// Resolve the geometry to apply for `label` against the CURRENT monitor
/// signature. An exact-signature match and a layout-changed fallback both
/// restore the stored rect clamped to its monitor, never centered and shrunk on
/// the primary (which would misplace a window saved on an external monitor);
/// nothing stored -> default. Desktop-local and read-only -- never blocks the
/// open. Logs a `WINGEO` line so the behaviour can be checked on real
/// multi-monitor hardware.
pub(crate) fn resolve_geometry_plan(app: &AppHandle, label: &str) -> GeometryPlan {
    let mons = current_monitors(app);
    let sig = config::monitor_signature(&mons);
    let state = app.state::<Arc<AppState>>();
    let (matched, stored_sig, plan) = match state.lookup_window_geometry(label, &sig) {
        None => ("none", String::new(), GeometryPlan::Default),
        Some(config::GeometryMatch::Exact(g)) => {
            ("exact", g.monitor_sig.clone(), plan_for_geometry(&mons, &g))
        }
        Some(config::GeometryMatch::Fallback(g)) => (
            "fallback",
            g.monitor_sig.clone(),
            plan_for_geometry(&mons, &g),
        ),
    };
    tracing::info!(
        label = %label,
        current_sig = %sig,
        stored_sig = %stored_sig,
        matched = matched,
        plan = ?plan,
        monitors = ?mons,
        "WINGEO resolve",
    );
    plan
}

/// Apply a resolved [`GeometryPlan`] to a freshly-built (hidden, for a `Restore`)
/// window, then reveal it. Logical points throughout (the stored geometry is
/// points); every step is best-effort so a geometry error degrades to a
/// default-placed visible window rather than a stuck-hidden one. Logs the
/// intended points vs ACTUAL physical geometry (`WINGEO applied`) so the host can
/// see whether macOS placed the window where asked.
pub(crate) fn apply_geometry_plan(window: &tauri::WebviewWindow, label: &str, plan: GeometryPlan) {
    let GeometryPlan::Restore { x, y, w, h } = plan else {
        return;
    };
    // Apply LOGICAL points. A hidden or ordered-out NSWindow has no screen, so
    // tao's scale_factor() falls back to the main display; a physical apply would
    // then be divided by the wrong scale and shrink the window. dpi passes a
    // Logical value through unchanged, so the window lands at the stored points
    // (and thus the right physical size) on its own monitor once shown, and the
    // size / position order does not matter.
    if let Err(e) = window.set_size(LogicalSize::new(w as f64, h as f64)) {
        tracing::warn!(label = %label, error = %e, "restoring window size failed");
    }
    if let Err(e) = window.set_position(LogicalPosition::new(x as f64, y as f64)) {
        tracing::warn!(label = %label, error = %e, "restoring window position failed");
    }
    reveal_window(window, label);
    tracing::info!(
        label = %label,
        want_x = x,
        want_y = y,
        want_w = w,
        want_h = h,
        got_pos = ?window.outer_position().ok(),
        got_size = ?window.inner_size().ok(),
        "WINGEO applied",
    );
}

/// Show + focus a window that was built hidden for geometry restore. Always
/// runs for a `Restore` so the window can never stay invisible.
fn reveal_window(window: &tauri::WebviewWindow, label: &str) {
    if let Err(e) = window.show() {
        tracing::warn!(label = %label, error = %e, "showing restored window failed");
    }
    let _ = window.set_focus();
}

/// Capture a window's CURRENT OS geometry (outer position + inner size) as
/// LOGICAL points under the live monitor signature and upsert it into the
/// desktop-local geometry LRU keyed by `label`. Called at every bury arm BEFORE
/// the window is hidden / destroyed, so a reopen restores the size + position the
/// user left. The window is still shown here, so `scale_factor()` is its real
/// monitor scale; converting the physical OS values to points makes the restore
/// scale-independent. Best-effort: skips on a query error or a degenerate (zero)
/// size; geometry is desktop-owned, so this runs for local and devserver windows
/// alike. Logs a `WINGEO capture` line (signature + points + scale +
/// monitors) for the host.
pub(crate) fn capture_window_geometry(app: &AppHandle<impl Runtime>, label: &str) {
    let Some(window) = app.get_webview_window(label) else {
        return;
    };
    let (Ok(pos), Ok(size), Ok(scale)) = (
        window.outer_position(),
        window.inner_size(),
        window.scale_factor(),
    ) else {
        return;
    };
    if size.width == 0 || size.height == 0 {
        return;
    }
    // Store points, not physical: points tile across mixed-DPI monitors and apply
    // scale-independently, so a window rebuilt hidden on a different-scale display
    // still restores at the right size (see `apply_geometry_plan`).
    let lpos = pos.to_logical::<f64>(scale);
    let lsize = size.to_logical::<f64>(scale);
    // A rebuilt window starts with a normal title bar and restores this size
    // as its content size, while the content of a window whose title bar
    // hosts its page's tab bar runs under the title bar. Storing that taller
    // size would grow the window by the title bar on every hide and rebuild,
    // so the height is stored as the normal title bar would leave it.
    let state = app.state::<Arc<AppState>>();
    let overlap = crate::titlebar_tabs::title_bar_overlap(&window, &state.titlebar_windows);
    let height = crate::titlebar_tabs::normal_inner_height(
        lsize.height,
        overlap,
        window.is_fullscreen().unwrap_or(false),
    );
    let px = lpos.x.round() as i32;
    let py = lpos.y.round() as i32;
    let pw = lsize.width.round() as u32;
    let ph = height.round() as u32;
    let mons = current_monitors(app);
    let monitor_sig = config::monitor_signature(&mons);
    let on_monitor = window
        .current_monitor()
        .ok()
        .flatten()
        .map(|m| (m.name().cloned(), m.scale_factor()));
    tracing::info!(
        label = %label,
        sig = %monitor_sig,
        x = px,
        y = py,
        w = pw,
        h = ph,
        scale = scale,
        on_monitor = ?on_monitor,
        monitors = ?mons,
        "WINGEO capture",
    );
    state.push_window_geometry(
        label,
        WindowGeometry {
            monitor_sig,
            x: px,
            y: py,
            w: pw,
            h: ph,
            saved_at: 0,
        },
    );
}

/// Destroy a window by its exact label, if it exists. Best-effort; used to
/// tear down a devserver's control terminal on disconnect. Window operations
/// run on the main thread.
pub fn close_window_by_label(app: &AppHandle, label: &str) {
    let app_owned = app.clone();
    let label = label.to_string();
    let _ = app.run_on_main_thread(move || {
        if let Some(w) = app_owned.get_webview_window(&label) {
            let _ = w.destroy();
        } else {
            app_owned.state::<Arc<AppState>>().take_silent_hide(&label);
        }
    });
}

/// Native keyboard shortcuts for workspace webviews. Translates chords
/// into the host-agnostic `chan:command` window event that chan's
/// App.svelte listens for. Runs before any page script, in capture
/// phase with stopImmediatePropagation, so this script is the sole
/// authority on every chord it claims, so chan's onWindowKey doesn't
/// fire for these even if its keymap drifts.
///
/// Layout mirrors VS Code; chords that browsers reserve at OS level
/// (Cmd+W, Cmd+N, Cmd+Shift+[/], Cmd+1..9) are bound here because
/// the native webview doesn't have those reservations. chan's web
/// fallbacks (Alt+Shift, Ctrl+Alt) keep working independently.
///
/// Off macOS these windows carry no menubar while they show their own page
/// (a window wears the launcher's bar only while its launcher shows), so the
/// bridge also owns the chords a menubar would own -- New Window
/// (Ctrl+Shift+N), Computers (Ctrl+Shift+P) and Quit (Ctrl+Q), routed
/// over IPC like reload/zoom because the SPA command bus is dead on the
/// connecting screen. The launcher webview never loads this script (it gets
/// `launcher_panel::LAUNCHER_BRIDGE_JS`), and the window's own page has no
/// keyboard while the launcher shows, so the bar's chords can never
/// double-fire against the bridge.
const KEY_BRIDGE_JS: &str = include_str!("key_bridge.js");

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::handoff_row::Desktop;
    use chan_workspace::paths::root_stall;

    #[test]
    fn workspace_open_mode_mints_only_for_explicit_opens() {
        assert!(WorkspaceOpenMode::OpenWindow.should_mint());
        assert!(!WorkspaceOpenMode::RestoreOnly.should_mint());
    }

    #[tokio::test]
    async fn failed_control_window_build_reaps_unregistered_tenant() {
        let config = tempfile::tempdir().expect("config dir");
        let library =
            chan_workspace::Library::open_at(config.path().join("config.toml")).expect("library");
        let embedded = crate::embedded::EmbeddedServer::for_tests(library).await;
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            for build_fails in [true, false] {
                let mut mounted_prefix = String::new();
                let result = build_control_terminal(&embedded, "true".to_string(), |url| {
                    mounted_prefix = url::Url::parse(&url)
                        .expect("launch URL")
                        .path()
                        .strip_suffix("/index.html")
                        .expect("prefixed launch path")
                        .to_string();
                    std::future::ready(if build_fails {
                        Err("injected native build error".to_string())
                    } else {
                        Ok(())
                    })
                })
                .await;
                // The real host returns true only if this test removed a tenant
                // still owned by the failed/successful build. Also clean up the
                // fixture before asserting, including on the failing baseline.
                let retained = embedded
                    .close_terminal_tenant(&mounted_prefix)
                    .await
                    .expect("close fixture tenant");
                if build_fails {
                    assert_eq!(result.err().as_deref(), Some("injected native build error"));
                    assert!(!retained, "failed build retained its unregistered tenant");
                } else {
                    assert_eq!(result.expect("built window").prefix, mounted_prefix);
                    assert!(
                        retained,
                        "successful build must retain its tenant for tracking"
                    );
                }
            }
        })
        .await
        .expect("control tenant lifecycle must finish");
    }

    /// Fresh `AppState` over a throwaway config store. The tempdir is leaked
    /// so the store path outlives the test body.
    fn empty_state() -> Arc<AppState> {
        let dir = tempfile::tempdir().expect("config dir");
        let store = std::sync::Arc::new(std::sync::Mutex::new(config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        std::mem::forget(dir);
        Arc::new(AppState::with_store(store))
    }

    /// Two `start` calls for one key, both past the `serves` pre-check before
    /// either can mount.
    ///
    /// Determinism comes from the library's own in-process guard: while the
    /// test holds an `Arc<Workspace>` for the root, the host polls inside its
    /// one-second release budget while holding that root's lock. Both callers
    /// remain past the pre-check with `serves` empty: one waits for release,
    /// the other for registration. Dropping the handle lets both use one
    /// mount, and whichever inserts second takes the duplicate branch.
    #[tokio::test]
    async fn a_lost_duplicate_open_leaves_the_shared_tenant_live() {
        let config = tempfile::tempdir().expect("config dir");
        let root = tempfile::tempdir().expect("workspace root");
        std::fs::write(root.path().join("note.md"), "# n\n").expect("seed note");
        let library =
            chan_workspace::Library::open_at(config.path().join("config.toml")).expect("library");
        library.register_workspace(root.path()).expect("register");

        let state = empty_state();
        let embedded = crate::embedded::EmbeddedServer::for_tests(library.clone()).await;
        assert!(state.embedded.set(embedded).is_ok(), "fresh state");
        let app = tauri::test::mock_app();
        let key = root.path().to_string_lossy().into_owned();

        // Park the callers at workspace release and serialized registration.
        let blocker = library.open_workspace(root.path()).expect("hold the root");

        let first = tokio::spawn(start(
            app.handle().clone(),
            Arc::clone(&state),
            key.clone(),
            WorkspaceOpenMode::RestoreOnly,
        ));
        let second = tokio::spawn(start(
            app.handle().clone(),
            Arc::clone(&state),
            key.clone(),
            WorkspaceOpenMode::RestoreOnly,
        ));
        // Long enough for both spawned tasks to run their (synchronous)
        // pre-check and reach the host's release wait, within its one-second
        // budget.
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        assert!(
            state.serves.lock().unwrap().is_empty(),
            "neither caller can have published while the root is held",
        );
        drop(blocker);

        first.await.expect("first join").expect("first start");
        second.await.expect("second join").expect("second start");

        let embedded = state.embedded.get().expect("embedded");
        assert!(
            embedded.is_root_mounted(root.path()),
            "the loser must not close the tenant both callers share",
        );
        assert!(
            state.serves.lock().unwrap().contains(&key),
            "serves must agree with the live mount",
        );

        // And the recorded state is usable: a normal close drains the tenant.
        let outcome = stop_handle(None, &state, &key, false).await.expect("stop");
        assert_eq!(outcome, WorkspaceLifecycleOutcome::Completed);
        assert!(!embedded.is_root_mounted(root.path()));
    }

    fn own_home(test: &str) -> bool {
        crate::embedded::in_own_chan_home(&format!("serve::tests::{test}"))
    }

    /// Two opens a user asked for and a restore, all past the host's check
    /// while the first open's mount of the workspace is held, open two
    /// windows: an open that finds the mount another start published first
    /// still mints its window, and the restore mints none.
    #[test]
    fn an_open_that_loses_the_race_to_publish_still_opens_its_window() {
        if !own_home("an_open_that_loses_the_race_to_publish_still_opens_its_window") {
            return;
        }
        let desktop = Desktop::new();
        let root = tempfile::tempdir().expect("root");
        let stored = desktop.register(root.path());
        let key = stored.to_string_lossy().into_owned();
        let open = |mode| {
            start(
                desktop.app.handle().clone(),
                Arc::clone(&desktop.state),
                key.clone(),
                mode,
            )
        };
        let stall = root_stall::stall(&stored);
        let first = desktop.runtime.spawn(open(WorkspaceOpenMode::OpenWindow));
        assert!(
            stall.wait_entered(std::time::Duration::from_secs(10)),
            "the first open never reached its mount"
        );
        let mut later = [
            Box::pin(open(WorkspaceOpenMode::OpenWindow)),
            Box::pin(open(WorkspaceOpenMode::RestoreOnly)),
        ];
        desktop.runtime.block_on(async {
            for waiting in &mut later {
                assert!(
                    futures::poll!(waiting.as_mut()).is_pending(),
                    "a start finished while the first mount was held"
                );
            }
        });
        drop(stall);
        desktop.runtime.block_on(async {
            first
                .await
                .expect("join the first open")
                .expect("the first open");
            for waiting in later {
                waiting.await.expect("a later start");
            }
        });
        assert_eq!(
            desktop.window_paths(),
            [stored.clone(), stored],
            "two opens and a restore of one workspace did not open two windows"
        );
    }

    /// A restore of a workspace the host already serves mints no window: the
    /// boot restores only the persisted set, whoever mounted the workspace.
    #[test]
    fn a_restore_of_a_workspace_the_host_serves_mints_no_window() {
        if !own_home("a_restore_of_a_workspace_the_host_serves_mints_no_window") {
            return;
        }
        let desktop = Desktop::new();
        let root = tempfile::tempdir().expect("root");
        let stored = desktop.register(root.path());
        let key = stored.to_string_lossy().into_owned();
        desktop
            .runtime
            .block_on(desktop.embedded().open_workspace(&key))
            .expect("the host mounts the workspace");
        desktop
            .runtime
            .block_on(start(
                desktop.app.handle().clone(),
                Arc::clone(&desktop.state),
                key,
                WorkspaceOpenMode::RestoreOnly,
            ))
            .expect("restore a workspace the host serves");
        assert_eq!(
            desktop.window_paths(),
            Vec::<std::path::PathBuf>::new(),
            "a restore of a workspace the host serves minted a window"
        );
    }

    #[test]
    fn boot_restore_requests_no_window_mint() {
        const MAIN_RS: &str = include_str!("main.rs");
        let boot = MAIN_RS
            .split("// Boot matrix.")
            .nth(1)
            .expect("boot matrix exists")
            .split("// On-launch self-update check")
            .next()
            .expect("boot matrix ends before update check");
        let restore = MAIN_RS
            .split("async fn restore_on_workspaces")
            .nth(1)
            .expect("the boot restore exists")
            .split("\n}\n")
            .next()
            .expect("the boot restore ends");

        assert!(boot.contains("restore_on_workspaces("));
        // The pending set is filled before the shared terminal tenant mounts,
        // so a quit or a handoff close during that mount keeps the on rows.
        let queued_at = boot
            .find("queue_boot_restore(")
            .expect("the boot matrix queues the restore");
        let terminal_at = boot
            .find("open_terminal()")
            .expect("the boot matrix mounts the terminal tenant");
        assert!(
            queued_at < terminal_at,
            "the restore is queued after the terminal tenant mounts"
        );
        assert!(!boot.contains("serve::WorkspaceOpenMode::OpenWindow"));
        assert!(restore.contains("serve::WorkspaceOpenMode::RestoreOnly"));
        assert!(!restore.contains("serve::WorkspaceOpenMode::OpenWindow"));
    }

    #[test]
    fn renderer_signal_is_appended_for_the_serving_tenant() {
        let mut url: tauri::Url = "https://example.test/workspace/index.html?existing=1"
            .parse()
            .unwrap();
        append_renderer_signal(&mut url, Some(false));
        assert_eq!(
            url.query(),
            Some("existing=1&chan-renderer=dom"),
            "the DOM decision must reach the served shell",
        );

        append_renderer_signal(&mut url, Some(true));
        assert!(url.query().unwrap().ends_with("chan-renderer=webgl"));

        let mut undecided: tauri::Url =
            "https://example.test/workspace/index.html?chan-renderer=webgl&existing=1"
                .parse()
                .unwrap();
        append_renderer_signal(&mut undecided, None);
        assert_eq!(undecided.query(), Some("existing=1"));
    }

    #[test]
    fn gpu_signal_is_appended_last_for_local_and_remote_tenants() {
        for base in [
            "http://127.0.0.1:8000/index.html?existing=1",
            "https://remote.example/workspace/index.html?existing=1&chan-gpu=0",
        ] {
            let mut url: tauri::Url = base.parse().unwrap();
            append_gpu_signal(&mut url, true);
            assert_eq!(
                url.query_pairs()
                    .filter(|(name, _)| name == "chan-gpu")
                    .map(|(_, value)| value.into_owned())
                    .collect::<Vec<_>>()
                    .last()
                    .map(String::as_str),
                Some("1"),
                "{base}"
            );
            assert!(url.query().unwrap().ends_with("chan-gpu=1"), "{base}");
            append_gpu_signal(&mut url, false);
            assert!(url.query().unwrap().ends_with("chan-gpu=0"), "{base}");
            assert!(url.query().unwrap().contains("existing=1"), "{base}");
        }
    }

    #[test]
    fn compose_window_title_appends_the_caption_in_brackets() {
        // The unlabelled shape is what every existing window carries; adding a
        // caption must not disturb it.
        assert_eq!(
            compose_window_title("\u{2193}\u{FE0E} local / notes Window 2", "workspace", ""),
            "\u{2193}\u{FE0E} local / notes Window 2",
        );
        assert_eq!(
            compose_window_title(
                "\u{2193}\u{FE0E} local / notes Window 2",
                "workspace",
                "release checks"
            ),
            "\u{2193}\u{FE0E} local / notes Window 2 [release checks]",
        );
        assert_eq!(
            compose_window_title(
                "\u{2193}\u{FE0E} local Terminal Window 1",
                "terminal",
                "deploy shell"
            ),
            "\u{2193}\u{FE0E} local Terminal Window 1 [deploy shell]",
        );
        // The server trims before persisting, but the desktop composes from
        // whatever the record carries, so whitespace-only must not open an empty
        // pair of brackets.
        assert_eq!(
            compose_window_title(
                "\u{2193}\u{FE0E} local Terminal Window 1",
                "terminal",
                "   "
            ),
            "\u{2193}\u{FE0E} local Terminal Window 1",
        );
        assert_eq!(
            compose_window_title(
                "\u{2193}\u{FE0E} local Terminal Window 1",
                "terminal",
                "  spaced  "
            ),
            "\u{2193}\u{FE0E} local Terminal Window 1 [spaced]",
        );
        // The control-window shape is pinned by
        // `control_terminal_titles_do_not_use_window_number_suffix`.
    }

    #[test]
    fn every_watched_url_reads_the_boot_mode_from_one_switch() {
        // The open, retarget, and open-in-browser paths must agree on a
        // record's `?kind=`: a window that retargeted (token rotation) or
        // opened in the browser through its own copy of the switch would drift
        // from the one the watcher opened it with.
        const SERVE_RS: &str = include_str!("serve.rs");
        for (function, ends_before) in [
            (
                "fn retarget_watched_remote_window",
                "/// Mint a standalone terminal window",
            ),
            ("fn browser_window_url", "fn workspace_window_target_url"),
            (
                "fn reload_watched_local_window",
                "/// Open a watched REMOTE (devserver) window",
            ),
        ] {
            let body = SERVE_RS
                .split(function)
                .nth(1)
                .expect("the function exists")
                .split(ends_before)
                .next()
                .expect("the section ends before the next item");
            assert!(
                body.contains("watched_window_kind(record)"),
                "{function} must read the boot mode from watched_window_kind",
            );
        }
        // The watcher stamps the same projection into the title map, so
        // `GET /api/windows` reports the mode the window actually
        // booted in.
        const WIRING_RS: &str = include_str!("window_watcher_wiring.rs");
        let sync = WIRING_RS
            .split("fn sync_title(&self, record")
            .nth(1)
            .expect("sync_title exists")
            .split("impl NativeSurface")
            .next()
            .expect("sync_title section ends before the surface impl");
        assert!(sync.contains("serve::watched_window_kind(record)"));
    }

    #[test]
    fn client_session_name_projects_only_onto_native_targets() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let app = tauri::test::mock_app();
        app.manage(Arc::new(AppState::with_store(store.clone())));
        for name in [
            "",
            "  Work & home + /\u{e9}  ",
            "   ",
            "bad\n",
            "bad\u{200b}",
        ] {
            let mut cfg = store.lock().unwrap().get().unwrap();
            cfg.client_session_name = name.into();
            store.lock().unwrap().save(&cfg).unwrap();
            for (base, library, kind) in [
                (
                    "http://127.0.0.1:1234/repo/index.html?t=secret",
                    "local",
                    None,
                ),
                (
                    "https://remote.example/repo/index.html?t=direct",
                    "remote",
                    None,
                ),
                (
                    "https://tenant.example/repo/index.html?x=gateway",
                    "gateway",
                    None,
                ),
                (
                    "http://127.0.0.1:1234/terminal/index.html?t=secret",
                    "local",
                    Some("control"),
                ),
            ] {
                for holder in [Some("desktop"), None] {
                    let entry = format!("{base}&client_name=untrusted&client_name=duplicate");
                    let target = workspace_window_target_url(
                        app.handle(),
                        "label",
                        "w",
                        library,
                        &entry,
                        kind,
                        WindowTargetOptions {
                            holder,
                            start_terminal: false,
                        },
                    )
                    .unwrap();
                    let names: Vec<_> = target
                        .query_pairs()
                        .filter(|(key, _)| key == "client_name")
                        .map(|(_, value)| value.into_owned())
                        .collect();
                    let expected: Vec<_> = if holder.is_some() && !name.is_empty() {
                        vec![name]
                    } else {
                        vec![]
                    };
                    assert_eq!(names, expected, "{base}, {holder:?}, {name:?}");
                    let original = tauri::Url::parse(base).unwrap();
                    for (key, value) in original.query_pairs() {
                        assert!(target
                            .query_pairs()
                            .any(|pair| pair == (key.clone(), value.clone())));
                    }
                    assert_eq!(target.path(), original.path());
                    assert!(target
                        .query_pairs()
                        .any(|(key, value)| key == "w" && value == "w"));
                }
            }
        }
    }

    #[test]
    fn client_session_name_preserves_unrelated_query_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let app = tauri::test::mock_app();
        app.manage(Arc::new(AppState::with_store(store.clone())));
        let base =
            "https://remote.example/repo/index.html?flag&path=%2f%20&tilde=~&dup=first&dup=second";
        for name in ["", "Work & home"] {
            let mut cfg = store.lock().unwrap().get().unwrap();
            cfg.client_session_name = name.into();
            store.lock().unwrap().save(&cfg).unwrap();
            for holder in [Some("desktop"), None] {
                let target = workspace_window_target_url(
                    app.handle(),
                    "label",
                    "window",
                    "remote",
                    base,
                    Some("control"),
                    WindowTargetOptions {
                        holder,
                        start_terminal: false,
                    },
                )
                .unwrap();
                let mut expected = tauri::Url::parse(base).unwrap();
                if holder.is_some() && !name.is_empty() {
                    expected.query_pairs_mut().append_pair("client_name", name);
                }
                expected.query_pairs_mut().append_pair("w", "window");
                if let Some(holder) = holder {
                    expected.query_pairs_mut().append_pair("h", holder);
                }
                append_renderer_signal(
                    &mut expected,
                    crate::linux_gui_stack::webgl_renderer_available(),
                );
                append_gpu_signal(&mut expected, crate::linux_gui_stack::gpu_available());
                expected.query_pairs_mut().append_pair("kind", "control");
                expected.query_pairs_mut().append_pair("lib", "remote");
                assert_eq!(target.query(), expected.query(), "{holder:?}, {name:?}");
            }
        }
    }

    #[test]
    fn client_session_name_propagates_config_read_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, "not json").unwrap();
        let store = Arc::new(std::sync::Mutex::new(config::ConfigStore::at_path(path)));
        let expected = store.lock().unwrap().get().unwrap_err().to_string();
        let app = tauri::test::mock_app();
        app.manage(Arc::new(AppState::with_store(store)));
        assert_eq!(
            workspace_window_target_url(
                app.handle(),
                "label",
                "w",
                "",
                "http://localhost/",
                None,
                WindowTargetOptions {
                    holder: Some("desktop"),
                    start_terminal: false
                },
            )
            .unwrap_err(),
            expected
        );
        assert!(workspace_window_target_url(
            app.handle(),
            "label",
            "w",
            "",
            "http://localhost/?client_name=foreign",
            None,
            WindowTargetOptions {
                holder: None,
                start_terminal: false
            },
        )
        .unwrap()
        .query_pairs()
        .all(|(key, _)| key != "client_name"));
    }

    #[test]
    fn a_watched_window_target_carries_this_desktops_holder_tag() {
        let tag = desktop_holder_tag().expect("desktop entropy");
        assert_eq!(tag.len(), 32, "the holder tag is sixteen bytes in hex");
        assert!(
            tag.bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()),
            "the holder tag uses lowercase hex"
        );
        let app = tauri::test::mock_app();
        app.manage(empty_state());
        let url = workspace_window_target_url(
            app.handle(),
            "lib-test::w-1",
            "w-1",
            "lib-test",
            "http://127.0.0.1:1234/terminal/index.html",
            Some("terminal"),
            WindowTargetOptions {
                holder: Some(tag),
                start_terminal: false,
            },
        )
        .expect("watched target");
        let holders = url
            .query_pairs()
            .filter(|(key, _)| key == "h")
            .map(|(_, value)| value.into_owned())
            .collect::<Vec<_>>();
        assert_eq!(holders, [tag], "the watched target carries one holder tag");

        let browser_record = WindowRecord {
            window_id: "w-1".into(),
            library_id: "lib-test".into(),
            kind: chan_server::WindowKind::Terminal,
            title: "Terminal".into(),
            ordinal: 1,
            label: String::new(),
            workspace_path: None,
            prefix: "/terminal".into(),
            token: "tok".into(),
            persisted: true,
            connected: false,
            holders: None,
            active_transfer: false,
            control: false,
            tmux: None,
            hidden: false,
            origin: chan_server::WindowOrigin::Browser,
            start_terminal: false,
            native_terminal: None,
        };
        let browser_url = browser_window_url(
            app.handle(),
            "127.0.0.1:1234".parse().expect("address"),
            &browser_record,
        )
        .expect("browser target");
        assert!(
            !browser_url.query_pairs().any(|(key, _)| key == "h"),
            "the system browser has no desktop holder tag"
        );

        let workspace_record = WindowRecord {
            kind: chan_server::WindowKind::Workspace,
            workspace_path: Some("/notes".into()),
            prefix: "/notes".into(),
            start_terminal: true,
            ..browser_record
        };
        let seeded = browser_window_url(
            app.handle(),
            "127.0.0.1:1234".parse().expect("address"),
            &workspace_record,
        )
        .expect("seeded workspace target");
        assert!(seeded
            .query_pairs()
            .any(|(key, value)| key == "start" && value == "terminal"));

        const SOURCE: &str = include_str!("serve.rs");
        for (start, end) in [
            (
                "pub(crate) async fn retarget_watched_remote_window(",
                "/// Navigate a window in place",
            ),
            (
                "fn build_workspace_window_with_completion(",
                "/// Compose the browser-facing URL",
            ),
            (
                "pub(crate) fn reload_watched_local_window<R: Runtime>(",
                "/// Open a watched REMOTE (devserver) window",
            ),
        ] {
            let body = SOURCE
                .split(start)
                .nth(1)
                .expect("webview caller")
                .split(end)
                .next()
                .unwrap();
            assert!(
                body.contains("desktop_holder_tag()"),
                "{start} passes the desktop holder tag"
            );
        }
    }

    /// A local window's Reload navigates the same webview to the URL its build
    /// loads, so the page gets its token from the URL and not from session
    /// storage, with the window's session, holder tag, kind and transparency
    /// mark; a workspace window minted to start a terminal is told so again. A
    /// window that is not open is gone and nothing is built for it.
    #[test]
    fn a_local_reload_navigates_the_window_to_its_tokened_url() {
        let app = tauri::test::mock_app();
        app.manage(empty_state());
        let addr: SocketAddr = "127.0.0.1:1234".parse().expect("address");
        let tag = desktop_holder_tag().expect("desktop entropy");
        let terminal = WindowRecord {
            window_id: "w-1".into(),
            library_id: "local".into(),
            kind: chan_server::WindowKind::Terminal,
            title: "Terminal".into(),
            ordinal: 1,
            label: String::new(),
            workspace_path: None,
            prefix: "/terminal".into(),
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
        let workspace = WindowRecord {
            window_id: "w-2".into(),
            kind: chan_server::WindowKind::Workspace,
            workspace_path: Some("/notes".into()),
            prefix: "/notes".into(),
            token: "ws-tok".into(),
            start_terminal: true,
            ..terminal.clone()
        };
        for (record, kind, start) in [
            (&terminal, Some("terminal"), None),
            (&workspace, None, Some("terminal")),
        ] {
            let label = crate::window_watcher::native_label(record);
            // The page has taken its token out of the URL, as it does on load.
            let loaded: tauri::Url = format!(
                "http://{addr}{}/index.html?w={}&transparent=1",
                record.prefix, record.window_id
            )
            .parse()
            .expect("the loaded URL");
            let window = WebviewWindowBuilder::new(&app, &label, WebviewUrl::External(loaded))
                .build()
                .expect("a mock window");
            assert_eq!(
                reload_watched_local_window(app.handle(), addr, record),
                Ok(RetargetOutcome::Navigated),
                "{label}: the Reload navigates the open window"
            );
            let navigated = window.url().expect("the navigated URL");
            assert_eq!(
                navigated.path(),
                format!("{}/index.html", record.prefix),
                "{label}: the serving tenant's shell"
            );
            let value = |key: &str| {
                let values = navigated
                    .query_pairs()
                    .filter(|(name, _)| name == key)
                    .map(|(_, value)| value.into_owned())
                    .collect::<Vec<_>>();
                assert!(values.len() <= 1, "{label}: one {key} in {navigated}");
                values.into_iter().next()
            };
            assert_eq!(
                value("t").as_deref(),
                Some(record.token.as_str()),
                "{label}: token"
            );
            assert_eq!(
                value("w").as_deref(),
                Some(record.window_id.as_str()),
                "{label}: session"
            );
            assert_eq!(value("h").as_deref(), Some(tag), "{label}: holder tag");
            assert_eq!(value("kind").as_deref(), kind, "{label}: kind");
            assert_eq!(value("start").as_deref(), start, "{label}: start");
            assert_eq!(value("lib").as_deref(), Some("local"), "{label}: library");
            assert_eq!(
                value("transparent").as_deref(),
                Some("1"),
                "{label}: transparency"
            );
        }

        let closed = WindowRecord {
            window_id: "w-3".into(),
            ..terminal.clone()
        };
        assert_eq!(
            reload_watched_local_window(app.handle(), addr, &closed),
            Ok(RetargetOutcome::Gone),
            "a Reload of a window that is not open navigates nothing"
        );
        assert!(
            app.get_webview_window("local::w-3").is_none(),
            "a Reload builds no window"
        );
    }

    // The native surface holds a Wry `AppHandle`, which no test builds, so what
    // a local window's refresh runs on the surface is read from its source, from
    // the function's first line to the remote arm: title sync, pending-exit
    // notification and the Reload flag handed to `refresh_local_window`, where
    // the mock runtime drives the refresh. Line comments are dropped before
    // the code is compared.
    #[test]
    fn the_local_surface_hands_its_reload_flag_to_the_local_refresh() {
        let wiring = include_str!("window_watcher_wiring.rs");
        let local = source_section(
            wiring,
            "fn refresh(&self, record: &WindowRecord, reload: bool) {",
            "let present = self.app.get_webview_window(&label).is_some();",
        );
        let code = local
            .lines()
            .map(|line| line.split("//").next().unwrap_or_default())
            .flat_map(str::split_whitespace)
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(
            code,
            concat!(
                "self.sync_title(record); ",
                "if record .native_terminal .as_ref() ",
                ".is_some_and(|claim| claim.pending.is_some() && !claim.kept) { ",
                "let label = native_label(record); let app = self.app.clone(); ",
                "let _ = self.app.run_on_main_thread(move || { ",
                "if let Some(window) = app.get_webview_window(&label) { ",
                "let _ = window.eval(\"window.dispatchEvent(new Event('chan:terminal-exit'))\"); ",
                "} }); } ",
                "if let WindowOpener::Local { addr } = &self.opener { ",
                "refresh_local_window(&self.app, *addr, record, reload, reload_in_page_or_log); ",
                "return; } let label = native_label(record);",
            ),
            "a local refresh syncs the title, hands its Reload flag on and never reaches the remote admission"
        );
    }

    #[test]
    fn native_workspace_target_seeds_only_when_requested() {
        let app = tauri::test::mock_app();
        app.manage(empty_state());
        for (start_terminal, expected) in [(true, Some("terminal")), (false, None)] {
            let target = workspace_window_target_url(
                app.handle(),
                "local::w-1",
                "w-1",
                "local",
                "http://127.0.0.1:1234/ws/index.html?t=secret",
                None,
                WindowTargetOptions {
                    holder: Some("desktop"),
                    start_terminal,
                },
            )
            .expect("workspace target");
            let value = target
                .query_pairs()
                .find(|(key, _)| key == "start")
                .map(|(_, value)| value.into_owned());
            assert_eq!(value.as_deref(), expected);
            assert!(target
                .query_pairs()
                .any(|(key, value)| key == "w" && value == "w-1"));
        }
        let control = workspace_window_target_url(
            app.handle(),
            "local::w-2",
            "w-2",
            "local",
            "http://127.0.0.1:1234/terminal/index.html",
            Some("terminal"),
            WindowTargetOptions {
                holder: Some("desktop"),
                start_terminal: true,
            },
        )
        .expect("terminal target");
        assert!(control.query_pairs().all(|(key, _)| key != "start"));
    }

    #[test]
    fn the_build_and_retitle_paths_share_one_title_composer() {
        // The watcher's retitle compares its composed title against the live
        // `window.title()` to decide whether to write. A second formatter that
        // drifted by even a space would make every reconcile rewrite the title
        // (and rebuild the Window menu) forever, so both paths must funnel
        // through `compose_window_title`.
        const SERVE_RS: &str = include_str!("serve.rs");
        const WIRING_RS: &str = include_str!("window_watcher_wiring.rs");
        // Bounded before the test module, or this test's own source would
        // satisfy the assertion.
        let build = SERVE_RS
            .split("fn build_workspace_window_with_completion(")
            .nth(1)
            .expect("build_workspace_window_with_completion exists")
            .split("#[cfg(test)]")
            .next()
            .expect("build section ends before the tests");
        assert!(build.contains("compose_window_title("));
        let sync = WIRING_RS
            .split("fn sync_title(&self, record")
            .nth(1)
            .expect("sync_title exists")
            .split("impl NativeSurface")
            .next()
            .expect("sync_title section ends before the surface impl");
        assert!(sync.contains("serve::watched_window_title("));
        assert!(
            !sync.contains("format!("),
            "sync_title must not compose a title of its own",
        );
    }

    fn test_mon(x: i32, y: i32, w: u32, h: u32, scale: f64) -> config::MonitorDesc {
        // Work area == full bounds so the clamp is a no-op for on-screen rects,
        // isolating these assertions to the monitor identification.
        config::MonitorDesc {
            x,
            y,
            w,
            h,
            work_x: x,
            work_y: y,
            work_w: w,
            work_h: h,
            scale,
        }
    }

    fn test_geom(x: i32, y: i32, w: u32, h: u32) -> WindowGeometry {
        WindowGeometry {
            monitor_sig: String::new(),
            x,
            y,
            w,
            h,
            saved_at: 0,
        }
    }

    #[test]
    fn plan_for_geometry_restores_points_on_the_correct_monitor() {
        // Physical monitors: a 2x built-in main at the origin and a 1x external to
        // its right. In tao's physical space the external's origin lands inside the
        // main's doubled extent, so a naive physical plan would misattribute an
        // external window to the main and shrink it. plan_for_geometry converts to
        // points, where the monitors tile cleanly.
        let mons = [
            test_mon(0, 0, 3024, 1964, 2.0),
            test_mon(1512, 0, 1920, 1080, 1.0),
        ];

        // Points window on the external, fully on-screen: the plan passes the
        // points through unchanged (a physical plan would clamp it to the main).
        let GeometryPlan::Restore { x, y, w, h } =
            plan_for_geometry(&mons, &test_geom(1900, 200, 800, 600))
        else {
            panic!("on-screen rect must produce a Restore plan");
        };
        assert_eq!((x, y, w, h), (1900, 200, 800, 600));

        // Points window on the 2x main stays put too.
        let GeometryPlan::Restore { x, y, w, h } =
            plan_for_geometry(&mons, &test_geom(100, 100, 600, 400))
        else {
            panic!("main-monitor rect must produce a Restore plan");
        };
        assert_eq!((x, y, w, h), (100, 100, 600, 400));
    }

    #[test]
    fn resolve_label_matches_a_bare_window_id_to_its_composite_native_label() {
        // The launcher's window open/hide actions send the BARE library-minted
        // `window_id`; the desktop must resolve it to the composite native label
        // the watcher actually opened (`{library_id}::{window_id}`).
        let open = vec!["local::w-1".to_string(), "lib-abc::w-2".to_string()];
        assert_eq!(resolve_label_from("w-1", &open), "local::w-1");
        assert_eq!(resolve_label_from("w-2", &open), "lib-abc::w-2");
    }

    #[test]
    fn resolve_label_matches_a_bare_id_to_a_buried_devserver_label() {
        // A buried DEVSERVER standalone terminal's webview was destroyed, so it is
        // NOT in the open set. `resolve_window_label` adds the buried list to the
        // candidates, so the bare id resolves to its real `lib-<hex>::` label (not
        // the `local::` fallback), letting the dot-show un-bury via the devserver
        // view instead of falling to the workspace-only path. The buried composite
        // is the only candidate here (no open webview).
        let candidates = vec!["lib-abc::w-7".to_string()];
        assert_eq!(resolve_label_from("w-7", &candidates), "lib-abc::w-7");
    }

    #[test]
    fn resolve_label_matches_a_server_hidden_devserver_feed_label() {
        // A server-hidden devserver window from a previous desktop session may
        // have no live webview and no local buried-menu entry. The devserver
        // window feed is still enough to recover the composite label.
        let candidates = vec!["lib-dev1::w-hidden".to_string()];
        assert_eq!(
            resolve_label_from("w-hidden", &candidates),
            "lib-dev1::w-hidden"
        );
    }

    #[test]
    fn resolve_label_falls_back_to_local_for_an_unmatched_bare_id() {
        // A bare id matching NO candidate (neither an open window nor a buried
        // composite) resolves to the `local::` composite as a last resort -- the
        // local watcher's view-driven un-bury then no-ops gracefully if it names
        // nothing.
        let candidates = vec!["lib-abc::w-9".to_string()];
        assert_eq!(resolve_label_from("w-1", &candidates), "local::w-1");
        assert_eq!(resolve_label_from("w-1", &[]), "local::w-1");
    }

    #[test]
    fn resolve_label_qualifies_only_library_minted_bare_ids() {
        // A control terminal has no `library_id::` prefix, so it is its own
        // native label even with no live candidate.
        assert_eq!(
            resolve_label_from("control-terminal-ds1", &[]),
            "control-terminal-ds1"
        );
        // Unrecognized label families have no parser exception and do not look
        // like library-minted ids. Leaving them unmatched makes open return the
        // ordinary "isn't open" error rather than routing into the local watcher.
        assert_eq!(resolve_label_from("terminal-3", &[]), "terminal-3");
        assert_eq!(
            resolve_label_from("workspace-abc-1", &[]),
            "workspace-abc-1"
        );
        assert_eq!(resolve_label_from("w-1", &[]), "local::w-1");
    }

    #[test]
    fn resolve_label_passes_a_full_composite_label_through_verbatim() {
        // `cs window open/hide` passes the full label already; a composite is used
        // verbatim even when its native window was destroyed (not in the open set),
        // so `cs window open <composite>` reaches the view-driven reopen too.
        let open = vec!["local::w-5".to_string()];
        assert_eq!(resolve_label_from("local::w-1", &open), "local::w-1");
        assert_eq!(resolve_label_from("lib-z::w-3", &[]), "lib-z::w-3");
    }

    #[test]
    fn a_newer_retarget_ticket_supersedes_the_older_one() {
        let tickets = RetargetTickets::default();
        let old = tickets.begin("lib-a::w");
        let new = tickets.begin("lib-a::w");
        assert_eq!(tickets.with_current(&new, || "new"), Some("new"));
        assert_eq!(
            tickets.with_current(&old, || "old"),
            None,
            "an older dispatch cannot navigate or settle after a newer dispatch",
        );
    }

    #[test]
    fn retarget_tickets_of_two_windows_do_not_meet() {
        let tickets = RetargetTickets::default();
        let a = tickets.begin("lib-a::w");
        let b = tickets.begin("lib-b::w");
        assert_eq!(tickets.with_current(&a, || "a"), Some("a"));
        assert_eq!(tickets.with_current(&b, || "b"), Some("b"));
    }

    fn source_section<'a>(source: &'a str, start: &str, end: &str) -> &'a str {
        source
            .split(start)
            .nth(1)
            .expect("section start")
            .split(end)
            .next()
            .expect("section end")
    }

    // The feed task needs a Wry `AppHandle` and the app's state, which no test
    // builds, so only its two calls are asserted here. What each call does is
    // pinned by `the_watcher_reads_a_socket_only_from_a_feed_that_is_up`.
    #[test]
    fn the_feed_task_marks_its_frames_and_the_end_of_its_rounds() {
        let wiring = include_str!("window_watcher_wiring.rs");
        let rounds = source_section(
            wiring,
            "async fn run_devserver_window_feed(",
            "/// Pump a devserver feed WS",
        );
        assert_eq!(rounds.matches("feed.end_round();").count(), 1);
        assert!(
            rounds.contains(concat!(
                "            }\n        }\n        feed.end_round();\n",
                "        if let Some(embedded) = state.embedded() {\n",
                "            embedded.signal_library_change();\n        }\n",
                "        if (*cancel.borrow_and_update()).is_stopped() {"
            )),
            "every completed stream ends its round before the stop check and backoff"
        );
        let frames = source_section(wiring, "async fn stream_window_feed(", "\n}\n");
        assert_eq!(
            frames
                .matches("feed.write_frame(windows, set.tmux_connections);")
                .count(),
            1
        );
        let decoded = source_section(
            frames,
            "if let Some(set) = decode_window_frame(",
            "\n        }\n    })",
        );
        let write = decoded
            .find("feed.write_frame(windows, set.tmux_connections);")
            .unwrap();
        let launcher = decoded.find("embedded.signal_library_change();").unwrap();
        let watcher = decoded.find("feed.change.notify_one();").unwrap();
        assert!(
            write < launcher && launcher < watcher,
            "the decoded frame is stored before either reader is woken"
        );
    }

    #[test]
    fn a_navigation_in_place_shows_its_window_only_when_it_raises() {
        for raise in [false, true] {
            let navigated = std::cell::Cell::new(false);
            let shown = std::cell::Cell::new(false);
            let outcome = navigate_in_place(
                "lib-test::w-1",
                || {
                    navigated.set(true);
                    Ok(())
                },
                || {
                    shown.set(true);
                    Ok(())
                },
                raise,
            );
            assert_eq!(outcome, Ok(RetargetOutcome::Navigated));
            assert!(navigated.get(), "raise={raise}: the window navigates");
            assert_eq!(
                shown.get(),
                raise,
                "raise={raise}: the window shows only when its dispatch raises it"
            );
        }
    }

    // Both hand-offs need a live Tauri window, which no test builds: the
    // raise `run_retarget` computes from the reason reaches
    // `retarget_watched_remote_window`, which hands it to `navigate_in_place`
    // with the window's own navigation and show.
    #[test]
    fn the_raise_reaches_the_native_show() {
        let wiring = include_str!("window_watcher_wiring.rs");
        let dispatch = source_section(wiring, "fn navigate_remote(", "fn sync_title(");
        assert!(dispatch.contains("|url, raise| {"));
        assert!(dispatch.contains("app, &url, record, ticket, raise,"));
        let serve = include_str!("serve.rs");
        let retarget = source_section(
            serve,
            "pub(crate) async fn retarget_watched_remote_window(",
            "/// Navigate a window in place",
        );
        let flat = retarget.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(flat.contains("navigate_in_place("));
        assert!(flat.contains("|| window.navigate(target), || window.show(), raise"));
    }

    #[test]
    fn retarget_tickets_cover_dispatch_navigation_and_window_lifetime() {
        let main = include_str!("main.rs");
        let wiring = include_str!("window_watcher_wiring.rs");
        let serve = include_str!("serve.rs");
        let reload = source_section(
            main,
            "fn reload_devserver_window_from_feed",
            "fn open_devtools",
        );
        let dispatch = source_section(
            wiring,
            "fn navigate_remote",
            "/// Reconcile one live window",
        );
        assert!(reload.contains("request_devserver_reload("));
        assert!(reload.contains("devserver_watcher_views.lock()"));
        assert!(reload.contains("views.get(&devserver_id)"));
        assert!(reload.contains("state.devservers.get(&devserver_id).is_some()"));
        assert!(!reload.contains("async_runtime::spawn"));
        let route = source_section(
            wiring,
            "pub(crate) fn request_devserver_reload",
            "async fn prepare_remote_navigation",
        );
        assert!(route.contains("view.request_reload(label)"));
        let watcher = include_str!("window_watcher.rs");
        let reconcile = source_section(
            watcher,
            "fn reconcile_with_reloads",
            "/// A library's window-set feed",
        );
        assert!(reconcile.contains("surface.refresh(record, reloads.contains(&label))"));
        let refresh = source_section(wiring, "fn refresh(&self, record", "fn close(&self, label");
        assert!(refresh.contains(".admit(record, self.opener.is_gateway(), reload, present)"));
        assert!(refresh.contains("let present = self.app.get_webview_window(&label).is_some();"));
        assert!(
            !refresh.contains("webview_url"),
            "a watcher pass makes no main-thread call for a window's URL"
        );
        assert!(refresh.contains("navigate_remote(record, Some(retarget))"));
        assert!(dispatch.contains("prepare_remote_navigation("));
        assert!(dispatch.contains("window_navigation_url(&conn, &record)"));
        assert!(dispatch.contains("install_gateway_webview_session("));
        assert!(dispatch.contains("Err(e) => return fail(e)"));
        let before_spawn = dispatch.split("async_runtime::spawn").next().unwrap();
        assert!(before_spawn.contains("remote_launches.begin_remote("));
        assert!(dispatch.contains("retarget_watched_remote_window("));
        assert!(dispatch.contains("ticket.as_ref().expect(\"retarget ticket\")"));
        let retarget = source_section(
            serve,
            "pub(crate) async fn retarget_watched_remote_window",
            "/// Mint a standalone terminal window",
        );
        assert!(
            retarget.contains(".with_current(ticket, || {"),
            "native navigation must use the dispatched ticket"
        );
        let guarded = source_section(
            retarget,
            ".with_current(ticket, || {",
            ".unwrap_or(Ok(RetargetOutcome::Superseded))",
        );
        assert!(
            guarded.contains(".navigate(target)"),
            "only the current ticket navigates"
        );
        let destroyed = source_section(
            serve,
            "fn on_destroyed",
            "/// Compose the browser-facing URL",
        );
        assert!(
            destroyed.contains("retarget_tickets.cancel(label)"),
            "destroy cancels a pending retarget before a label can be reused"
        );
    }

    #[test]
    fn a_stale_retarget_leaves_the_remembered_key_alone() {
        let navigator = source_section(
            include_str!("window_watcher_wiring.rs"),
            "impl RemoteLaunches",
            "/// The Tauri native-window surface",
        );
        let failure = source_section(navigator, "fn fail(", "fn finish_retarget(");
        assert!(
            failure.contains(".with_current(ticket, rollback)"),
            "a stale mint or navigation failure cannot erase the newer key"
        );
        let rollback = source_section(failure, "let rollback = || {", "};");
        assert!(
            rollback.contains("self.wait(label, builds)"),
            "failure settlement must be inside the guarded rollback"
        );
        let waiting = source_section(navigator, "fn wait(", "fn fail(");
        assert!(
            waiting.contains("attempt.phase = LaunchPhase::Waiting")
                && waiting.contains("builds.retry()")
        );
        let gone = source_section(
            navigator,
            "Ok(serve::RetargetOutcome::Gone) => {",
            "Ok(serve::RetargetOutcome::Navigated)",
        );
        assert!(
            gone.contains(".with_current("),
            "a vanished stale retarget cannot erase the newer key"
        );
        let gone_guard = source_section(gone, "|| {", "});");
        assert!(
            gone_guard.contains("self.forget(label)") && gone_guard.contains("builds.retry()"),
            "Gone removal and nudge must be inside the currency guard"
        );
        let forgetting = source_section(navigator, "fn forget(", "fn wait(");
        assert!(forgetting.contains(".entries.remove(label)"));
        assert!(navigator.contains("Ok(serve::RetargetOutcome::Superseded) => {}"));
    }

    #[test]
    fn retarget_dispatch_remembers_only_with_a_current_ticket() {
        let navigator = source_section(
            include_str!("window_watcher_wiring.rs"),
            "fn begin_remote",
            "fn forget",
        );
        let remember = navigator;
        assert!(
            remember.contains("let ticket = retarget.then(|| tickets.begin(&label));")
                && remember.contains("if let Some(ticket) = &ticket {")
                && remember.contains(".with_current(ticket, remember)"),
            "dispatch cannot remember an older key after a newer ticket"
        );
        let guarded_write = source_section(remember, "let remember = || {", "};");
        assert!(
            guarded_write
                .split_whitespace()
                .collect::<String>()
                .contains("state.entries.insert("),
            "dispatch must insert the key inside the guarded remember closure"
        );
    }

    #[test]
    fn a_not_ready_retarget_retries_at_debug_level() {
        let navigator = source_section(
            include_str!("window_watcher_wiring.rs"),
            "impl RemoteLaunches",
            "/// The Tauri native-window surface",
        );
        let not_ready = source_section(
            navigator,
            "Ok(serve::RetargetOutcome::NotReady) =>",
            "Ok(serve::RetargetOutcome::Superseded)",
        );
        assert!(
            not_ready.contains("tracing::debug!") && !not_ready.contains("tracing::warn!"),
            "not-ready retargets log below warn"
        );
        let guarded = source_section(not_ready, "|| {", "});");
        assert!(
            guarded.contains("self.wait(label, builds)"),
            "readiness refusal settles inside the currency guard"
        );
        let waiting = source_section(navigator, "fn wait(", "fn fail(");
        assert!(
            waiting.contains("attempt.phase = LaunchPhase::Waiting")
                && waiting.contains("builds.retry()"),
            "readiness refusal retains the attempt and wakes its watcher"
        );
        assert!(
            not_ready.contains(".with_current("),
            "a stale readiness refusal leaves newer work alone"
        );
    }

    fn scripted_probe(reachable: bool) -> crate::ProbeResult {
        crate::ProbeResult {
            reachable,
            status: Some(if reachable { 200 } else { 503 }),
            detail: String::new(),
            tunnel: None,
        }
    }

    #[tokio::test]
    async fn retarget_ready_navigates_once() {
        let probes = std::cell::Cell::new(0);
        let navigations = std::cell::Cell::new(0);
        retarget_window(
            || {
                probes.set(probes.get() + 1);
                std::future::ready(scripted_probe(true))
            },
            || true,
            || {
                navigations.set(navigations.get() + 1);
                Ok(RetargetOutcome::Navigated)
            },
        )
        .await
        .unwrap();
        assert_eq!(probes.get(), 1, "ready retarget probes once");
        assert_eq!(navigations.get(), 1, "ready retarget navigates once");
    }

    #[tokio::test(start_paused = true)]
    async fn retarget_not_ready_keeps_the_page_after_one_probe() {
        let probes = std::cell::Cell::new(0);
        let navigations = std::cell::Cell::new(0);
        retarget_window(
            || {
                probes.set(probes.get() + 1);
                std::future::ready(scripted_probe(probes.get() > 1))
            },
            || true,
            || {
                navigations.set(navigations.get() + 1);
                Ok(RetargetOutcome::Navigated)
            },
        )
        .await
        .unwrap();
        assert_eq!(
            probes.get(),
            1,
            "not-ready retarget returns after one probe"
        );
        assert_eq!(navigations.get(), 0, "not-ready retarget keeps the page");
    }

    #[tokio::test]
    async fn gateway_404_retarget_waits_before_navigation() {
        let counts = std::sync::Mutex::new(std::collections::HashMap::new());
        let url = "https://owner--tenant.proxy.example/workspace";
        let probes = std::cell::Cell::new(0);
        let navigations = std::cell::Cell::new(0);

        for attempt in 1..=16 {
            let outcome = retarget_window(
                || {
                    probes.set(probes.get() + 1);
                    std::future::ready(crate::probe_result_for(
                        &counts,
                        "lib-window",
                        url,
                        Some(reqwest::StatusCode::NOT_FOUND),
                        "404 Not Found".to_string(),
                    ))
                },
                || true,
                || {
                    navigations.set(navigations.get() + 1);
                    Ok(RetargetOutcome::Navigated)
                },
            )
            .await
            .unwrap();
            assert_eq!(probes.get(), attempt, "one probe per retarget");
            assert_eq!(
                outcome,
                if attempt <= 15 {
                    RetargetOutcome::NotReady
                } else {
                    RetargetOutcome::Navigated
                },
                "retarget attempt {attempt}",
            );
        }
        assert_eq!(navigations.get(), 1);
    }

    #[tokio::test]
    async fn retarget_vanished_during_probe_does_not_navigate() {
        let exists = std::cell::Cell::new(true);
        let navigations = std::cell::Cell::new(0);
        retarget_window(
            || {
                exists.set(false);
                std::future::ready(scripted_probe(true))
            },
            || exists.get(),
            || {
                navigations.set(navigations.get() + 1);
                Ok(RetargetOutcome::Navigated)
            },
        )
        .await
        .unwrap();
        assert_eq!(navigations.get(), 0, "a vanished retarget never navigates");
    }

    #[test]
    fn retarget_has_no_wait_loop_or_budget() {
        let source = include_str!("serve.rs");
        let driver = source
            .split("async fn retarget_window")
            .nth(1)
            .unwrap()
            .split("/// Mint a standalone terminal window")
            .next()
            .unwrap();
        assert!(
            !driver.contains("while ")
                && !driver.contains("loop {")
                && !driver.contains("sleep(")
                && !driver.contains("attempts"),
            "the retarget driver must neither wait nor spend an attempt budget",
        );
        let main = include_str!("main.rs");
        assert!(!main.contains("fn retarget_should_navigate"));
    }

    #[test]
    fn devserver_token_refresh_retargets_existing_window_before_rebuild() {
        const SERVE_RS: &str = include_str!("serve.rs");
        const WIRING_RS: &str = include_str!("window_watcher_wiring.rs");
        let retarget = SERVE_RS
            .split("fn retarget_watched_remote_window")
            .nth(1)
            .expect("retarget_watched_remote_window exists")
            .split("/// Mint a standalone terminal window")
            .next()
            .expect("retarget section ends before terminal builder");
        assert!(retarget.contains(".navigate(target)"));
        assert!(
            !retarget.contains(concat!(".", "destroy")),
            "retarget must not destroy the reconnecting webview",
        );

        // The refresh path routes through the async navigator, which
        // retargets in place; a vanished webview mid-gap means a close raced
        // the retarget. That arm never builds a window; authoritative
        // reconciliation decides whether the record should still be open.
        let refresh = WIRING_RS
            .split("fn refresh(&self, record")
            .nth(1)
            .expect("surface refresh exists")
            .split("fn close(&self, label")
            .next()
            .expect("refresh section ends before close");
        assert!(refresh.contains("navigate_remote(record, Some(retarget))"));
        let navigator = WIRING_RS
            .split("fn navigate_remote(&self, record")
            .nth(1)
            .expect("navigate_remote exists")
            .split("impl NativeSurface")
            .next()
            .expect("navigate_remote section ends before the surface impl");
        assert!(navigator.contains("retarget_watched_remote_window"));
        // Dispatch-time remember: reconciles during the mint gap see the
        // intended key and do not spawn duplicate navigate tasks.
        let pre_spawn = navigator
            .split("async_runtime::spawn")
            .next()
            .expect("navigator has a pre-spawn section");
        assert!(pre_spawn.contains("remote_launches.begin_remote("));
        // Open-path cancellation: a close() during the mint removes the
        // in-flight marker and the task must bail instead of building.
        assert!(navigator.contains("remote_launches.build_resolved("));
        let resolved = source_section(WIRING_RS, "    fn build_resolved(", "\n    }\n}");
        assert!(resolved.contains("if !builds.contains(label)"));
        // Vanished-retarget arm bails without a rebuild.
        let settlement = source_section(
            WIRING_RS,
            "fn finish_retarget",
            "/// The Tauri native-window surface",
        );
        assert!(navigator
            .split_whitespace()
            .collect::<String>()
            .contains("remote_launches.run_retarget("));
        let runner = source_section(
            WIRING_RS,
            "    async fn run_retarget",
            "    fn retain_attempts",
        );
        assert!(runner.contains("self.finish_retarget(label, tickets, ticket, builds, outcome)"));
        let vanished = settlement
            .split("Ok(serve::RetargetOutcome::Gone) => {")
            .nth(1)
            .expect("vanished-retarget arm exists")
            .split("Ok(serve::RetargetOutcome::Navigated)")
            .next()
            .expect("vanished arm ends before Navigated");
        assert!(vanished.contains("self.forget(label)"));
        assert!(
            !vanished.contains("open_watched_remote_window"),
            "a vanished retarget must not rebuild (resurrects closed windows)",
        );

        // Reload delegates URL resolution and session installation to the
        // watcher that owns retarget admission and retries.
        const MAIN_RS: &str = include_str!("main.rs");
        let reload = MAIN_RS
            .split("fn reload_devserver_window_from_feed")
            .nth(1)
            .expect("reload_devserver_window_from_feed exists")
            .split("fn open_devtools")
            .next()
            .expect("reload section ends before open_devtools");
        assert!(reload.contains("request_devserver_reload"));
        assert!(!reload.contains("conn_base_origin"));
    }

    #[test]
    fn refresh_library_transfers_replaces_only_that_librarys_slice() {
        use std::collections::HashSet;
        let mut set: HashSet<String> = ["lib-a::w1", "lib-a::w2", "lib-b::w9"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        // A fresh lib-a push: only w3 is transferring now -- its old slice drops,
        // the other library is untouched.
        crate::refresh_library_transfers(&mut set, "lib-a", &["lib-a::w3".to_string()]);
        assert!(set.contains("lib-a::w3"));
        assert!(!set.contains("lib-a::w1"));
        assert!(!set.contains("lib-a::w2"));
        assert!(set.contains("lib-b::w9"));
        // A lib-a push with nothing transferring clears its slice only.
        crate::refresh_library_transfers(&mut set, "lib-a", &[]);
        assert!(!set.iter().any(|l| l.starts_with("lib-a::")));
        assert!(set.contains("lib-b::w9"));
    }

    #[test]
    fn invoke_handler_registers_reload_window_and_open_devtools() {
        // The IPC commands `reload_window` and
        // `open_devtools` MUST be in the `tauri::generate_handler!`
        // list so the SPA's tab context-menu and the
        // accelerator path can reach them. The generate_handler!
        // macro does not catch a missing handler at compile time,
        // so we pin it here against the source file. Tests live in
        // serve.rs because main.rs has no test module today; using
        // `include_str!` keeps the pin source-of-truth-correct.
        const MAIN_RS: &str = include_str!("main.rs");
        assert!(MAIN_RS.contains("reload_window,"));
        assert!(MAIN_RS.contains("open_devtools,"));
        assert!(MAIN_RS.contains("fn reload_window<R: tauri::Runtime>("));
        assert!(MAIN_RS.contains("state: State<Arc<AppState>>"));
        assert!(MAIN_RS.contains("reload_devserver_window_from_feed"));
        assert!(MAIN_RS.contains("fn open_devtools(window: tauri::WebviewWindow)"));
    }

    #[test]
    fn key_bridge_wires_zoom_chords_to_ipc() {
        // Cmd+= / Cmd+- / Cmd+0 (and their
        // Numpad variants) route directly to the chan-desktop
        // zoom IPC commands. Routed BEFORE the shift branch so
        // Cmd+Shift+= (= Cmd++) also zooms in. Capture-phase
        // listener stops the keydown so Tauri's `zoom_hotkeys_enabled`
        // polyfill (still on as a mousewheel + pinch fallback)
        // doesn't double-fire.
        assert!(KEY_BRIDGE_JS.contains("invokeIpc(e, 'zoom_in')"));
        assert!(KEY_BRIDGE_JS.contains("invokeIpc(e, 'zoom_out')"));
        assert!(KEY_BRIDGE_JS.contains("invokeIpc(e, 'zoom_reset')"));
        assert!(KEY_BRIDGE_JS.contains("case 'Equal':"));
        assert!(KEY_BRIDGE_JS.contains("case 'Minus':"));
        assert!(KEY_BRIDGE_JS.contains("case 'Digit0':"));
        assert!(KEY_BRIDGE_JS.contains("case 'NumpadAdd':"));
        assert!(KEY_BRIDGE_JS.contains("case 'NumpadSubtract':"));
        assert!(KEY_BRIDGE_JS.contains("case 'Numpad0':"));
    }

    #[test]
    fn invoke_handler_registers_zoom_commands() {
        // zoom_in / zoom_out / zoom_reset must be
        // in `tauri::generate_handler!` so KEY_BRIDGE_JS's IPC
        // invocations reach a registered command. generate_handler!
        // doesn't catch missing entries at compile time; pin here.
        const MAIN_RS: &str = include_str!("main.rs");
        assert!(MAIN_RS.contains("zoom_in,"));
        assert!(MAIN_RS.contains("zoom_out,"));
        assert!(MAIN_RS.contains("zoom_reset,"));
    }

    #[test]
    fn remote_devserver_windows_load_the_connecting_page_not_the_remote() {
        // A direct WebviewUrl::External(remote) paints white when the remote is
        // down. Remote devserver windows load the
        // bundled connecting page instead, which probes via `probe_url` and
        // navigates on success. Needles are built at runtime so this test's
        // own source text doesn't satisfy the `contains` checks (the
        // bin_status test uses the same trick). The handoff needle is the
        // injecting assignment, searched in the production half: the global's
        // bare name also appears in a production doc comment and in this
        // test's message.
        let serve_rs = include_str!("serve.rs");
        let app_load = format!("WebviewUrl::App({q}connecting.html", q = '"');
        let handoff = format!("window.__CHAN{u}CONNECTING__ = ", u = '_');
        assert!(
            serve_rs.contains(&app_load),
            "remote devserver windows must load connecting.html, not the remote directly",
        );
        let (production, _) = serve_rs
            .split_once("\n#[cfg(test)]\nmod tests {")
            .expect("the test module separates the production code");
        assert!(
            production.contains(&handoff),
            "the connecting page must receive its inputs via window.__CHAN_CONNECTING__",
        );
    }

    #[test]
    fn invoke_handler_registers_probe_url() {
        // The connecting screen's retry loop calls `probe_url` each attempt;
        // it must be in `tauri::generate_handler!` or the IPC denies and the
        // screen never detects a reachable remote. generate_handler! doesn't
        // catch a missing entry at compile time, so pin it here.
        const MAIN_RS: &str = include_str!("main.rs");
        assert!(MAIN_RS.contains("probe_url,"));
        assert!(MAIN_RS.contains("fn probe_url("));
    }

    #[test]
    fn registry_commands_run_in_process_not_via_chan_cli() {
        // chan-desktop runs without a `chan` binary: a registry add
        // writes through the embedded host's shared `Library`, and a
        // remove routes through the embedded host lifecycle.
        // Pin the in-process call shape so a future change can't silently
        // reintroduce a subprocess dependency, and assert the deleted
        // subprocess argument shapes are gone.
        const MAIN_RS: &str = include_str!("main.rs");
        assert!(
            MAIN_RS.contains("embedded.library()"),
            "registry commands must route through the embedded shared Library",
        );
        assert!(
            MAIN_RS.contains("register_workspace") && MAIN_RS.contains("remove_workspace_root"),
            "registry add/remove must use embedded in-process registry operations",
        );
        assert!(
            !MAIN_RS.contains("read_features_via_chan_index_status"),
            "the `chan index status --json` read path must be gone",
        );
        assert!(
            !MAIN_RS.contains("\"--semantic-search\"") && !MAIN_RS.contains("\"enable-semantic\""),
            "no chan CLI feature-flag arguments may remain",
        );
    }

    #[test]
    fn bin_status_machinery_is_gone() {
        // chan-desktop has no bundled-binary preflight or gating
        // (no subprocess paths). Pin the absence so a future change can't
        // quietly re-add a `chan` binary dependency or its gating.
        const MAIN_RS: &str = include_str!("main.rs");
        assert!(
            !MAIN_RS.contains("chan_bin_status"),
            "chan_bin_status command + registration must be gone",
        );
        assert!(
            !MAIN_RS.contains("fn require_bin"),
            "require_bin gating helper must be gone",
        );
        assert!(
            !MAIN_RS.contains("struct BinStatus"),
            "BinStatus struct must be gone",
        );
        // serve.rs must not carry the binary resolver either. Build
        // the needle at runtime so this assertion's own source text
        // doesn't satisfy the `contains` check it performs.
        let serve_rs = include_str!("serve.rs");
        let resolver_sig = format!("fn resolve{}binary", "_chan_");
        assert!(
            !serve_rs.contains(&resolver_sig),
            "binary resolution helpers must be gone from serve.rs",
        );
    }

    #[test]
    fn new_window_accelerator_uses_cmd_shift_n() {
        // The "New Window" menu item binds
        // `CmdOrCtrl+Shift+N`; plain Cmd+N belongs to
        // the SPA's New Draft handler. Pin the
        // chord so a future menu edit can't silently land on
        // plain Cmd+N and clash with the SPA chord.
        const MAIN_RS: &str = include_str!("main.rs");
        assert!(
            MAIN_RS.contains(".accelerator(\"CmdOrCtrl+Shift+N\")"),
            "main.rs must bind the New Window menu item to CmdOrCtrl+Shift+N"
        );
        assert!(
            !MAIN_RS.contains(".accelerator(\"CmdOrCtrl+N\")"),
            "main.rs must NOT bind any menu item to plain CmdOrCtrl+N (reserved for SPA New Draft)"
        );
    }

    #[test]
    fn key_bridge_wires_reload_and_devtools_ipc() {
        // Cmd+R fires the `reload_window` IPC and
        // Cmd+Opt+I fires `open_devtools`, bypassing the SPA event
        // bus so a frozen Svelte runtime can't lock the dev
        // affordances away. The accelerator path goes through
        // `invokeIpc(...)` (not the `chan:command` `fire(...)`
        // bridge), so the contract pin checks both the IPC command
        // names and the case-label they're bound from.
        assert!(KEY_BRIDGE_JS.contains("invokeIpc(e, 'reload_window', reloadArgs())"));
        assert!(KEY_BRIDGE_JS.contains("invokeIpc(e, 'open_devtools')"));
        // Reload is per-OS: Cmd+R (metaKey, no-shift branch) on macOS and
        // Ctrl+Shift+R (!metaKey, shift branch) on Linux/Windows, so plain
        // Ctrl+R is never claimed and reaches the terminal's reverse-search.
        assert!(KEY_BRIDGE_JS
            .contains("case 'KeyR': if (e.metaKey) invokeIpc(e, 'reload_window', reloadArgs())"));
        assert!(KEY_BRIDGE_JS
            .contains("case 'KeyR': if (!e.metaKey) invokeIpc(e, 'reload_window', reloadArgs())"));
        assert!(KEY_BRIDGE_JS.contains("code === 'KeyI'"));
    }

    #[test]
    fn key_bridge_serves_the_retired_menu_chords_off_mac() {
        // With no per-window menubars off-mac, the chords the menus owned
        // move into the bridge. Both leave Command to the macOS menubar;
        // Quit also leaves Control to the page on macOS. New Window / Quit route
        // over IPC (not the SPA bus) so the connecting screen can serve
        // them too; a control terminal's New-terminal chord spawns a
        // standalone window instead of toggling a tab it does not have.
        assert!(
            KEY_BRIDGE_JS.contains("case 'KeyN': if (!e.metaKey) invokeIpc(e, 'open_new_window')")
        );
        assert!(KEY_BRIDGE_JS
            .contains("case 'KeyQ': if (!MAC && !e.metaKey) invokeIpc(e, 'request_app_quit')"));
        assert!(KEY_BRIDGE_JS.contains("window.__CHAN_WINDOW_KIND__ === 'control'"));
        // The kind global is stamped per window at build time, ahead of
        // the bridge in both init-script shapes (direct load and the
        // connecting screen). Searched in the production half, since this
        // test spells the stamp it looks for.
        const SERVE_RS: &str = include_str!("serve.rs");
        let (production, _) = SERVE_RS
            .split_once("\n#[cfg(test)]\nmod tests {")
            .expect("the test module separates the production code");
        assert!(production.contains("window.__CHAN_WINDOW_KIND__ = "));
    }

    #[test]
    fn off_mac_workspace_windows_are_born_menu_less() {
        // Off-mac only the launcher carries a menubar (launcher_panel.rs
        // attaches it to a window with `Window::set_menu` while its launcher
        // shows; there is no app-wide default), so
        // `build_workspace_window_with_completion` must attach NO menu: a
        // window built without one then has no bar at all. concat! so
        // the absence pin doesn't match this test's own source.
        const SERVE_RS: &str = include_str!("serve.rs");
        assert!(
            !SERVE_RS.contains(concat!("builder.", "menu(")),
            "build_workspace_window_with_completion must not attach a per-window menu",
        );
        const LAUNCHER_PANEL_RS: &str = include_str!("launcher_panel.rs");
        assert!(
            LAUNCHER_PANEL_RS.contains("host.set_menu(menu)")
                && LAUNCHER_PANEL_RS.contains("host_window.remove_menu()"),
            "the launcher menu must ride a window only while its launcher shows",
        );
        const MAIN_RS: &str = include_str!("main.rs");
        assert!(
            MAIN_RS.contains("    #[cfg(target_os = \"macos\")]\n    app.set_menu(menu)?;"),
            "the app-wide menu must be installed on macOS alone",
        );
    }

    /// The Window menu lists the open windows on macOS's one menubar as much
    /// as on a launcher bar off it, so building a window rebuilds it on every
    /// platform, and so does destroying one, buried or not.
    #[test]
    fn a_window_built_or_destroyed_rebuilds_the_window_menu() {
        const SERVE_RS: &str = include_str!("serve.rs");
        let (production, _) = SERVE_RS
            .split_once("\n#[cfg(test)]\nmod tests {")
            .expect("the test module separates the production code");
        let (_, built) = production
            .split_once("apply_geometry_plan(&window, &label_owned, geometry_plan);")
            .expect("the build reveals the window");
        let built = &built[..built
            .find("window.on_window_event(")
            .expect("and then wires its events")];
        assert!(built.contains("crate::rebuild_window_menu(&app_owned);"));
        assert!(!built.contains("target_os"), "on every platform");
        let (_, destroyed) = production
            .split_once("\nfn on_destroyed(")
            .expect("one destroy handler");
        // The body, through the newline before its closing brace.
        let destroyed = &destroyed[..=destroyed.find("\n}\n").expect("its body ends")];
        assert!(
            destroyed.contains("\n    crate::rebuild_window_menu(app);\n"),
            "every destroy rebuilds, not only one that drops a hidden entry"
        );
    }

    #[test]
    fn control_terminal_raise_skips_shutdown_buried_and_silent_hide() {
        let state = empty_state();
        let label = control_terminal_label("dev-1");
        let other = control_terminal_label("dev-2");
        assert!(control_terminal_raise_allowed(&state, &label));

        state.bury_window(&other, "Control Terminal - dev-2");
        state.mark_silent_hide(&other);
        assert!(control_terminal_raise_allowed(&state, &label));

        state.bury_window(&label, "Control Terminal - dev-1");
        assert!(!control_terminal_raise_allowed(&state, &label));
        assert!(state.remove_buried(&label));
        assert!(control_terminal_raise_allowed(&state, &label));

        state.mark_silent_hide(&label);
        assert!(!control_terminal_raise_allowed(&state, &label));
        assert!(state.take_silent_hide(&label));
        assert!(control_terminal_raise_allowed(&state, &label));

        state
            .shutdown_started
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(!control_terminal_raise_allowed(&state, &label));
    }

    #[test]
    fn key_bridge_invokes_tauri_ipc_via_core_invoke() {
        // The `invokeIpc` helper calls `window.__TAURI__.core.invoke`,
        // Tauri 2's invoke surface, for the native `reload_window` and
        // `open_devtools` commands. When that surface is missing, the helper
        // returns before swallowing the Cmd+R / Cmd+Opt+I event.
        assert!(KEY_BRIDGE_JS.contains("window.__TAURI__"));
        assert!(KEY_BRIDGE_JS.contains("tauri.core.invoke"));
    }

    #[test]
    fn key_bridge_drops_chords_covered_by_pane_mode() {
        // Chords handled by the SPA keymap or Hybrid Nav stay out of the
        // native bridge so user assignments can replace their defaults.
        // The absences here catch accidental native interception.
        assert!(!KEY_BRIDGE_JS.contains("app.file.new"));
        assert!(!KEY_BRIDGE_JS.contains("Backquote"));
        assert!(!KEY_BRIDGE_JS.contains("app.settings.open"));
        assert!(!KEY_BRIDGE_JS.contains("app.search.toggle"));
        // File Browser, Graph, Team Work, and the broadcast toggle remain
        // command-only or Hybrid Nav driven.
        assert!(!KEY_BRIDGE_JS.contains("app.files.toggle"));
        assert!(!KEY_BRIDGE_JS.contains("app.graph.toggle"));
        assert!(!KEY_BRIDGE_JS.contains("app.terminal.teamWork"));
        assert!(!KEY_BRIDGE_JS.contains("app.terminal.broadcastToggle"));
    }

    #[test]
    fn key_bridge_keeps_independent_chords() {
        // Tab close + reopen + close window + Find on page + tab nav +
        // tab jump + splits are NOT duplicated by Hybrid Nav and must
        // stay reachable through the native bridge. The command-launcher
        // chords stay page-owned (the SPA's inline deck binds them on
        // every surface), so the bridge must never claim them; pin the
        // absence. New terminal is the context-aware spawn chord
        // (Cmd+T on macOS, Ctrl+Shift+T off-mac).
        assert!(!KEY_BRIDGE_JS.contains("open_command_launcher"));
        assert!(!KEY_BRIDGE_JS.contains("function commandLauncherChord"));
        assert!(KEY_BRIDGE_JS.contains("app.terminal.toggle"));
        assert!(KEY_BRIDGE_JS.contains("app.pane.prev"));
        assert!(KEY_BRIDGE_JS.contains("app.pane.next"));
        assert!(KEY_BRIDGE_JS.contains("app.tab.close"));
        assert!(KEY_BRIDGE_JS.contains("app.tab.reopenClosed"));
        assert!(KEY_BRIDGE_JS.contains("app.window.close"));
        assert!(KEY_BRIDGE_JS.contains("app.find.open"));
        assert!(KEY_BRIDGE_JS.contains("app.tab.jump"));
        assert!(KEY_BRIDGE_JS.contains("app.tab.next"));
        assert!(KEY_BRIDGE_JS.contains("app.tab.prev"));
        assert!(KEY_BRIDGE_JS.contains("app.pane.splitRight"));
        assert!(KEY_BRIDGE_JS.contains("app.pane.splitDown"));
        // Cmd+I is reserved for the editor's italic chord, so the native
        // bridge must not map it to Dashboard. Pin the absence so a
        // regression that re-adds the case is caught.
        assert!(!KEY_BRIDGE_JS.contains("app.dashboard.open"));
    }

    #[test]
    fn key_bridge_releases_a_focused_terminals_chords() {
        // Ctrl+F, Ctrl+G, Ctrl+[, Ctrl+] and Ctrl+/ send 0x06, 0x07, 0x1B,
        // 0x1D and 0x1F to a shell, and
        // terminal find belongs to the terminal tab rather than to the page,
        // so the bridge stops claiming them while a terminal holds the
        // keyboard. It reads that from the focused element, which is the one
        // fact the injected script and the SPA already share.
        assert!(KEY_BRIDGE_JS.contains("function terminalHasFocus()"));
        // A document with no focused element is not a focused terminal. An
        // optional chain answers that backwards (`undefined !== null`), so
        // the null test comes first and the chain form must not appear.
        assert!(
            !KEY_BRIDGE_JS.contains("document.activeElement?."),
            "activeElement must not be reached through an optional chain",
        );
        let null_guard = KEY_BRIDGE_JS
            .find("if (!el || typeof el.closest !== 'function') return false;")
            .expect("the predicate rejects a document with no focused element");
        let lookup = KEY_BRIDGE_JS
            .find("el.closest('.terminal-tab')")
            .expect("the predicate looks for a terminal tab ancestor");
        assert!(
            null_guard < lookup,
            "the null test must precede the ancestor lookup",
        );
        // Every terminal tab stays mounted and a background one keeps its
        // renderer, so the matched tab must also be the visible one.
        assert!(KEY_BRIDGE_JS.contains("root.classList.contains('active')"));

        // Find releases both modifier forms: Cmd+F so the tab root's own
        // handler opens terminal find, Ctrl+F so the byte reaches the shell.
        let find_open = KEY_BRIDGE_JS
            .split("case 'KeyF':")
            .nth(1)
            .expect("the unshifted branch handles Find")
            .split("case 'KeyG':")
            .next()
            .expect("Find ends at Find Next");
        assert!(
            find_open.contains("if (terminalHasFocus()) return;"),
            "Find must release to a focused terminal in both modifier forms",
        );
        assert!(
            !find_open.contains("e.metaKey"),
            "Find must not keep its claim on the Cmd form over a terminal",
        );

        // Find Next, pane navigation and Split Right release only the Ctrl
        // form: their Command forms are not shell input, and macOS keeps them.
        for (label, next) in [
            ("case 'KeyG':", "case 'BracketLeft':"),
            ("case 'BracketLeft':", "case 'BracketRight':"),
            ("case 'BracketRight':", "case 'Slash':"),
            ("case 'Slash':", "const m = code.match"),
        ] {
            let arm = KEY_BRIDGE_JS
                .split(label)
                .nth(1)
                .expect("the unshifted branch handles this chord")
                .split(next)
                .next()
                .expect("the arm ends at the next case");
            assert!(
                arm.contains("if (!e.metaKey && terminalHasFocus()) return;"),
                "{label} must release its Ctrl form to a focused terminal",
            );
            // Off macOS pane navigation and the splits are the page's Alt+[ /
            // Alt+] and Ctrl+Alt+/ / Ctrl+Alt+?, so those arms claim neither
            // modifier form there.
            if label != "case 'KeyG':" {
                assert!(
                    arm.contains("if (!MAC) return;"),
                    "{label} must leave both forms to the page off macOS",
                );
            }
        }

        // The focus-dependent release set is exactly those five. Zoom and
        // tab jump are claimed under Ctrl alone on every platform; Quit is
        // claimed under Ctrl alone off macOS. Releasing these by focus would
        // cost Linux and Windows windows their commands over a terminal.
        assert_eq!(
            KEY_BRIDGE_JS.matches("terminalHasFocus()").count(),
            6,
            "one definition and five call sites; a sixth widens the release set",
        );
    }

    /// A watched window's record, as the window feed carries it.
    fn titled_record(kind: WindowKind, workspace: Option<&str>, ordinal: u32) -> WindowRecord {
        WindowRecord {
            window_id: "w-1".into(),
            library_id: "local".into(),
            kind,
            title: "library title".into(),
            ordinal,
            label: String::new(),
            workspace_path: workspace.map(str::to_string),
            prefix: "/w".into(),
            token: "tok".into(),
            persisted: true,
            connected: false,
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

    #[test]
    fn a_local_window_title_names_this_machine_and_the_workspace_folder() {
        let root = "/home/hacker/dev/github.com/fiorix/chan";
        let mut workspace = titled_record(WindowKind::Workspace, Some(root), 1);
        assert_eq!(
            watched_window_title(&workspace, None),
            "\u{2193}\u{FE0E} local / chan Window 1",
        );
        workspace.label = "my own title".into();
        assert_eq!(
            watched_window_title(&workspace, None),
            "\u{2193}\u{FE0E} local / chan Window 1 [my own title]",
        );
        // The folder's name, never the root: no house glyph, no path.
        let title = watched_window_title(&workspace, None);
        assert!(!title.contains("/home"), "{title}");
        assert!(!title.contains('\u{2302}'), "{title}");
        // A root with a trailing slash still names its folder, wherever on
        // disk it lives.
        let scratch = titled_record(WindowKind::Workspace, Some("/tmp/scratch/"), 2);
        assert_eq!(
            watched_window_title(&scratch, None),
            "\u{2193}\u{FE0E} local / scratch Window 2",
        );
        // A record with no root to name keeps the machine.
        let rootless = titled_record(WindowKind::Workspace, None, 1);
        assert_eq!(
            watched_window_title(&rootless, None),
            "\u{2193}\u{FE0E} local Window 1",
        );
    }

    #[test]
    fn a_local_terminal_title_names_this_machine() {
        let mut terminal = titled_record(WindowKind::Terminal, None, 2);
        assert_eq!(
            watched_window_title(&terminal, None),
            "\u{2193}\u{FE0E} local Terminal Window 2",
        );
        terminal.label = "deploy shell".into();
        assert_eq!(
            watched_window_title(&terminal, None),
            "\u{2193}\u{FE0E} local Terminal Window 2 [deploy shell]",
        );
    }

    #[test]
    fn a_remote_window_title_names_the_devserver_and_the_workspace_folder() {
        let mut workspace = titled_record(WindowKind::Workspace, Some("/home/geekom/src/chan"), 1);
        workspace.library_id = "lib-a".into();
        assert_eq!(
            watched_window_title(&workspace, Some("geekom")),
            "\u{2191}\u{FE0E} geekom / chan Window 1",
        );
        workspace.label = "my own title".into();
        assert_eq!(
            watched_window_title(&workspace, Some("geekom")),
            "\u{2191}\u{FE0E} geekom / chan Window 1 [my own title]",
        );
        let mut terminal = titled_record(WindowKind::Terminal, None, 3);
        terminal.library_id = "lib-a".into();
        assert_eq!(
            watched_window_title(&terminal, Some("geekom")),
            "\u{2191}\u{FE0E} geekom Terminal Window 3",
        );
        terminal.label = "logs".into();
        assert_eq!(
            watched_window_title(&terminal, Some("geekom")),
            "\u{2191}\u{FE0E} geekom Terminal Window 3 [logs]",
        );
    }

    #[test]
    fn local_and_remote_titles_differ_only_in_the_glyph_and_the_machine() {
        let mut workspace = titled_record(WindowKind::Workspace, Some("/srv/notes"), 4);
        workspace.label = "release checks".into();
        let terminal = titled_record(WindowKind::Terminal, None, 1);
        for record in [&workspace, &terminal] {
            let local = watched_window_title(record, None);
            let remote = watched_window_title(record, Some("box"));
            let local_rest = local
                .strip_prefix(&format!("{ICON_LOCAL} {LOCAL_MACHINE}"))
                .expect("a local title leads with its machine");
            let remote_rest = remote
                .strip_prefix(&format!("{ICON_REMOTE} box"))
                .expect("a remote title leads with its machine");
            assert_eq!(local_rest, remote_rest);
        }
    }

    /// The glyph alone tells this desktop's window from a devserver's: a
    /// devserver named `local` composes the same machine and the same rest,
    /// so only the arrow can set the two apart.
    #[test]
    fn the_glyph_alone_tells_a_local_title_from_a_devserver_named_local() {
        let record = titled_record(WindowKind::Workspace, Some("/srv/notes"), 1);
        let local = watched_window_title(&record, None);
        let remote = watched_window_title(&record, Some(LOCAL_MACHINE));
        assert_ne!(local, remote, "a local and a remote window read alike");
        let local_rest = local
            .strip_prefix(ICON_LOCAL)
            .expect("a local title leads with its glyph");
        let remote_rest = remote
            .strip_prefix(ICON_REMOTE)
            .expect("a remote title leads with its glyph");
        assert_eq!(local_rest, remote_rest);
    }

    /// `cs window list` prints the library's title with the caption after
    /// it, and every window's OS title ends with exactly that, local or
    /// remote, captioned or not. Asserted against the library's function and
    /// the shared caption composition, not against literals.
    #[test]
    fn an_os_title_ends_with_the_title_cs_window_list_prints() {
        let records = [
            titled_record(WindowKind::Workspace, Some("/home/hacker/src/chan"), 1),
            titled_record(WindowKind::Terminal, None, 2),
            titled_record(WindowKind::Workspace, None, 3),
        ];
        for mut record in records {
            for caption in ["", "my own title"] {
                record.label = caption.into();
                let cs = chan_shell::captioned_window_title(
                    &chan_server::window_title(
                        record.kind,
                        record.ordinal,
                        record.workspace_path.as_deref(),
                    ),
                    &record.label,
                );
                assert_eq!(library_window_title(&record), cs);
                for machine in [None, Some("geekom")] {
                    let os = watched_window_title(&record, machine);
                    assert!(os.ends_with(&cs), "{os:?} does not end with {cs:?}");
                    assert!(os.len() > cs.len(), "{os:?} names no machine");
                }
            }
        }
    }

    /// The OS title is composed from the record's naming fields. A devserver
    /// of another release sends its own title in another form, and none of it
    /// reaches the title bar.
    #[test]
    fn a_record_title_in_another_form_does_not_reach_the_os_title() {
        let mut record = titled_record(WindowKind::Workspace, Some("/home/geekom/chan"), 1);
        record.library_id = "lib-a".into();
        record.title = "\u{2302} /home/geekom/chan Window 1".into();
        let os = watched_window_title(&record, Some("geekom"));
        assert_eq!(os, "\u{2191}\u{FE0E} geekom / chan Window 1");
        assert_eq!(library_window_title(&record), "chan Window 1");
    }

    /// A control row's title is the one its library gave it, which no
    /// naming field composes.
    #[test]
    fn a_control_row_keeps_its_library_title() {
        let mut record = titled_record(WindowKind::Terminal, None, 0);
        record.control = true;
        record.title = "Control Terminal".into();
        assert_eq!(library_window_title(&record), "Control Terminal");
    }

    // The SPA's external links need the app command grant on every window
    // that serves it; the plugin's direct opener would bypass the host scrub.
    const WORKSPACE_CAPABILITY_JSON: &str = include_str!("../capabilities/workspace.json");
    const LOCAL_DROP_CAPABILITY_JSON: &str = include_str!("../capabilities/local-drop.json");
    const ABOUT_CAPABILITY_JSON: &str = include_str!("../capabilities/about.json");
    const LOCAL_UPLOAD_CAPABILITY_JSON: &str = include_str!("../capabilities/local-upload.json");
    const APP_PERMISSIONS_TOML: &str = include_str!("../permissions/app.toml");

    // The SPA side of the IPC bridge: api/desktop.ts is the single
    // tauriInvoke dispatch site (a workspace-app vitest pins that), and
    // editor/external_links.ts carries the one plugin invoke that rides
    // its own thin wrapper. The cross-tree include_str! deliberately ties
    // this crate's tests to the repo layout: the invoke vocabulary must be
    // the shipped SPA source, not a hand-copied list that rots.
    const WORKSPACE_APP_DESKTOP_TS: &str =
        include_str!("../../../web/packages/workspace-app/src/api/desktop.ts");
    const WORKSPACE_APP_EXTERNAL_LINKS_TS: &str =
        include_str!("../../../web/packages/workspace-app/src/editor/external_links.ts");

    fn capability_permissions(raw: &str) -> Vec<String> {
        let v: serde_json::Value = serde_json::from_str(raw).expect("capability JSON parses");
        v["permissions"]
            .as_array()
            .expect("permissions is an array")
            .iter()
            .map(|p| p.as_str().expect("permission is a string").to_string())
            .collect()
    }

    fn capability_windows(raw: &str) -> Vec<String> {
        let v: serde_json::Value = serde_json::from_str(raw).expect("capability JSON parses");
        v["windows"]
            .as_array()
            .expect("windows is an array")
            .iter()
            .map(|w| w.as_str().expect("window glob is a string").to_string())
            .collect()
    }

    fn capability_remote_urls(raw: &str) -> Vec<String> {
        let v: serde_json::Value = serde_json::from_str(raw).expect("capability JSON parses");
        let Some(urls) = v
            .get("remote")
            .and_then(|remote| remote.get("urls"))
            .and_then(serde_json::Value::as_array)
        else {
            return Vec::new();
        };
        urls.iter()
            .map(|u| {
                u.as_str()
                    .expect("remote URL pattern is a string")
                    .to_string()
            })
            .collect()
    }

    fn app_permission_set(id: &str) -> Vec<String> {
        let v: toml::Value = toml::from_str(APP_PERMISSIONS_TOML).expect("app permissions parse");
        v["set"]
            .as_array()
            .expect("permission sets is an array")
            .iter()
            .find(|set| set["identifier"].as_str() == Some(id))
            .unwrap_or_else(|| panic!("missing app permission set {id}"))["permissions"]
            .as_array()
            .expect("permission set entries are an array")
            .iter()
            .map(|p| p.as_str().expect("permission id is a string").to_string())
            .collect()
    }

    /// Every command a permission set grants, resolved through the
    /// `[[permission]]` blocks it references. Panics if the set names a
    /// permission identifier that has no block (also a parity failure).
    fn app_permission_set_commands(set_id: &str) -> Vec<String> {
        let v: toml::Value = toml::from_str(APP_PERMISSIONS_TOML).expect("app permissions parse");
        let blocks = v["permission"].as_array().expect("permission blocks");
        app_permission_set(set_id)
            .iter()
            .flat_map(|id| {
                let block = blocks
                    .iter()
                    .find(|p| p["identifier"].as_str() == Some(id))
                    .unwrap_or_else(|| panic!("set references missing permission {id}"));
                block["commands"]["allow"]
                    .as_array()
                    .expect("commands.allow is an array")
                    .iter()
                    .map(|c| c.as_str().expect("command is a string").to_string())
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// Command identifiers registered in `generate_handler![]`, module paths
    /// stripped (`devserver::gateway_csrf_token` -> `gateway_csrf_token`),
    /// comments and cfg attributes dropped.
    fn invoke_handler_commands(main_rs: &str) -> Vec<String> {
        let marker = "generate_handler![";
        let start = main_rs.find(marker).expect("generate_handler! present") + marker.len();
        // The table is the body of `app_invoke_handler`, so the macro closes
        // with `]` alone on its line; a bare `]` would match a comment's `[]`
        // (e.g. "returns [] off macOS") or a cfg attribute's `)]` first.
        let len = main_rs[start..]
            .find("\n    ]\n")
            .expect("generate_handler! closes");
        main_rs[start..start + len]
            .lines()
            .filter_map(|l| l.split("//").next())
            .collect::<Vec<_>>()
            .join("\n")
            .split(',')
            .map(|t| t.rsplit("::").next().unwrap_or(t).trim().to_string())
            .filter(|t| !t.is_empty() && t.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
            .collect()
    }

    /// Every command any `[[permission]]` block grants (regardless of which
    /// set references it).
    fn all_granted_app_commands() -> Vec<String> {
        let v: toml::Value = toml::from_str(APP_PERMISSIONS_TOML).expect("app permissions parse");
        v["permission"]
            .as_array()
            .expect("permission blocks")
            .iter()
            .flat_map(|p| {
                p["commands"]["allow"]
                    .as_array()
                    .expect("commands.allow is an array")
                    .iter()
                    .map(|c| c.as_str().expect("command is a string").to_string())
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    #[test]
    fn no_capability_grants_the_unscrubbed_link_opener() {
        let directory = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("capabilities");
        let mut capabilities: Vec<(String, String)> = std::fs::read_dir(directory)
            .expect("capability directory")
            .map(|entry| entry.expect("capability entry").path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
            .map(|path| {
                let raw = std::fs::read_to_string(&path).expect("capability JSON");
                (path.display().to_string(), raw)
            })
            .collect();
        assert!(!capabilities.is_empty(), "static capabilities were read");
        capabilities.push((
            "runtime gateway".into(),
            crate::runtime_capability::exact_origin_capability_json(
                "https://alice--0a1b2c3d4e5f.p1.proxy.chan.app",
            )
            .expect("runtime capability"),
        ));
        for (name, raw) in capabilities {
            let cap: serde_json::Value = serde_json::from_str(&raw).expect("valid capability");
            for permission in cap["permissions"].as_array().expect("permissions array") {
                let id = permission
                    .as_str()
                    .or_else(|| permission["identifier"].as_str())
                    .expect("permission identifier");
                assert!(
                    !id.starts_with("opener:"),
                    "{name} bypasses the host opener with {id}",
                );
            }
        }
    }

    #[test]
    fn workspace_and_about_capabilities_grant_the_host_opener() {
        let perms = capability_permissions(WORKSPACE_CAPABILITY_JSON);
        assert!(
            perms.iter().any(|p| p == "workspace-window"),
            "workspace capability must include workspace-window app commands: {perms:?}",
        );
        assert!(
            app_permission_set_commands("workspace-window")
                .iter()
                .any(|command| command == "open_external_url"),
            "workspace windows must reach the host link opener",
        );
        assert!(
            capability_permissions(ABOUT_CAPABILITY_JSON)
                .iter()
                .any(|permission| permission == "allow-open-external-url"),
            "About links must reach the host link opener",
        );
    }

    #[test]
    fn workspace_capability_covers_control_terminal_windows() {
        // A control terminal's window label is `control-terminal-<id>`
        // (`control_terminal_label`). Without this glob the control window has no
        // capability and Tauri denies every IPC from it, including the
        // request_close_window that rules (b)/(c) of the control-terminal dialog
        // (Cmd+W / the not-connected close button) route through. Pin the grant
        // so a glob rename can't silently strand the control window again.
        let windows = capability_windows(WORKSPACE_CAPABILITY_JSON);
        assert!(
            windows.iter().any(|w| w == "control-terminal-*"),
            "workspace capability must target control-terminal-* windows so the connect-script \
             window can request_close_window: {windows:?}",
        );
        let label = control_terminal_label("abc123");
        assert!(
            label.starts_with("control-terminal-"),
            "control terminal label must keep the control-terminal- prefix the glob matches: {label}",
        );
    }

    #[test]
    fn workspace_capability_covers_the_terminal_mode_window() {
        // The default-terminal window has its own label family. Without the
        // grant Tauri denies every IPC from it, including the
        // request_close_window that ends the process after Ctrl+D on an
        // exited tab under --hold.
        let windows = capability_windows(WORKSPACE_CAPABILITY_JSON);
        assert!(
            windows
                .iter()
                .any(|w| w == crate::terminal_mode::WINDOW_LABEL),
            "workspace capability must target the terminal-mode window: {windows:?}",
        );
    }

    #[test]
    fn the_close_handler_real_closes_the_terminal_mode_window() {
        // The red button on a default-terminal window must neither prompt
        // (Hide makes no sense with no launcher to reopen from) nor bury (a
        // hidden window would keep the command alive with no way back), so
        // the label is checked before any hide or prompt logic runs.
        const SERVE_RS: &str = include_str!("serve.rs");
        let (_, rest) = SERVE_RS
            .split_once("\nfn on_close_requested(")
            .expect("on_close_requested exists");
        let (arm, _) = rest
            .split_once("\n}\n")
            .expect("on_close_requested ends at a column-0 brace");
        let real_close = arm
            .find("crate::terminal_mode::WINDOW_LABEL")
            .expect("the terminal-mode label is checked");
        let silent_hide = arm
            .find("let silent_hide = state.take_silent_hide(label);")
            .expect("the silent-hide read");
        assert!(
            real_close < silent_hide,
            "a default-terminal window real-closes before any hide or prompt logic"
        );
    }

    #[test]
    fn mark_transparent_window_appends_the_flag_once() {
        let mut url: tauri::Url = "http://127.0.0.1:1/api/w/index.html?t=tok&w=w-1"
            .parse()
            .unwrap();
        mark_transparent_window(&mut url);
        assert_eq!(
            url.as_str(),
            "http://127.0.0.1:1/api/w/index.html?t=tok&w=w-1&transparent=1"
        );
        // A retarget target built from a marked URL keeps one flag.
        mark_transparent_window(&mut url);
        assert_eq!(
            url.as_str(),
            "http://127.0.0.1:1/api/w/index.html?t=tok&w=w-1&transparent=1"
        );
    }

    /// Every window chan-desktop builds is transparent and its page knows it:
    /// the direct load, the connecting page's navigate target and the retarget
    /// target of a devserver window carry the flag, and no window kind is
    /// exempt. A URL handed to a system browser does not carry it.
    #[test]
    fn every_window_builds_transparent_and_its_url_says_so() {
        const SERVE_RS: &str = include_str!("serve.rs");
        let (production, _) = SERVE_RS
            .split_once("\n#[cfg(test)]\nmod tests {")
            .expect("the test module separates the production code");
        let section = |start: &str| {
            let (_, rest) = production.split_once(start).expect("the function exists");
            let (body, _) = rest
                .split_once("\n}\n")
                .expect("the function ends at a column-0 brace");
            body.to_string()
        };

        let build = section("\nfn build_workspace_window_with_completion(");
        let marked = build
            .find("mark_transparent_window(&mut parsed);")
            .expect("the build marks its URL");
        let connecting = build
            .find("let (webview_url, init_script) = match connecting {")
            .expect("the connecting payload is assembled");
        assert!(
            marked < connecting,
            "the flag is on the URL before the connecting payload copies it as the target"
        );
        assert!(
            build.contains(".transparent(true)"),
            "every window is built transparent"
        );
        assert!(
            build.contains(
                "#[cfg(target_os = \"macos\")]\n                keep_title_bar_opaque(&window);"
            ),
            "the macOS title bar layer is kept for every window"
        );

        let retarget = section("\npub(crate) async fn retarget_watched_remote_window(");
        let marked = retarget
            .find("mark_transparent_window(&mut target);")
            .expect("the retarget marks its target");
        let navigated = retarget
            .find(".navigate(target)")
            .expect("the retarget navigates the target");
        assert!(
            marked < navigated,
            "the target is marked before it is navigated"
        );

        let reload = section("\npub(crate) fn reload_watched_local_window<R: Runtime>(");
        let marked = reload
            .find("mark_transparent_window(&mut target);")
            .expect("the local Reload marks its target");
        let navigated = reload
            .find(".navigate(target)")
            .expect("the local Reload navigates the target");
        assert!(
            marked < navigated,
            "the local Reload marks its target before it navigates"
        );

        let browser = section("\npub(crate) fn browser_window_url<R: Runtime>(");
        assert!(
            !browser.contains("mark_transparent_window"),
            "a system-browser URL never carries the flag"
        );
        assert!(
            !production.contains("fn builds_transparent("),
            "no window kind decides transparency"
        );
    }

    #[test]
    fn control_terminal_titles_do_not_use_window_number_suffix() {
        // A control terminal is a singleton per devserver, so its title is its
        // devserver-specific base verbatim: no " Window N", and no caption
        // either (the label route refuses to set one on a control row).
        assert_eq!(
            compose_window_title("Control Terminal - box", "control", ""),
            "Control Terminal - box",
            "control windows should use their devserver-specific title verbatim",
        );
        assert_eq!(
            compose_window_title("Control Terminal - box", "control", "ignored"),
            "Control Terminal - box",
        );
        // Searched in the production half, since this test's own titles carry
        // the prefix.
        const SERVE_RS: &str = include_str!("serve.rs");
        let (production, _) = SERVE_RS
            .split_once("\n#[cfg(test)]\nmod tests {")
            .expect("the test module separates the production code");
        assert!(
            production.contains("Control Terminal -"),
            "control window titles should include the devserver label/address"
        );
    }

    #[test]
    fn close_requested_arm_prompts_a_buryable_window_and_real_closes_the_rest() {
        const SERVE_RS: &str = include_str!("serve.rs");
        // bury_window_now is the one bury body its three callers (the
        // silent-hide gesture, the SPA Hide callback, the close of a devserver
        // window on its connecting page) share. Its definition is searched in
        // the production half, since this test spells it.
        let (production, _) = SERVE_RS
            .split_once("\n#[cfg(test)]\nmod tests {")
            .expect("the test module separates the production code");
        assert!(
            production.contains("pub(crate) fn bury_window_now("),
            "bury_window_now must exist for the silent-hide, Hide-callback and connecting-page close paths",
        );
        // The host-to-webview confirm dispatch rides the chan:command bridge:
        // the script the arm evaluates names the confirm command.
        assert!(
            CONFIRM_CLOSE_DISPATCH_JS.contains("name: 'app.window.confirmClose'"),
            "the close-confirm eval must dispatch app.window.confirmClose",
        );
        // Isolate on_close_requested, the body of the CloseRequested arm. The
        // slice runs from its signature line to its closing brace at column 0,
        // so it covers that one function and the scoped absence check never
        // self-matches this test module. Both bounds must be found: a missing
        // end would otherwise stretch the slice to the end of the file.
        let (_, rest) = SERVE_RS
            .split_once("\nfn on_close_requested(")
            .expect("on_close_requested exists");
        let (arm, _) = rest
            .split_once("\n}\n")
            .expect("on_close_requested ends at a column-0 brace");
        // The arm must not bury and then show a hidden-window notice: the
        // close-confirm prompt asks before anything is hidden.
        assert!(
            !arm.contains("show_bury_notice"),
            "the CloseRequested arm must not call the removed hidden-window notice",
        );
        // An explicit hide gesture still buries directly, no prompt -- but only
        // after the active-transfer guards run (read the flag, act later).
        assert!(arm.contains("let silent_hide = state.take_silent_hide(label);"));
        assert!(arm.contains("if silent_hide {"));
        assert!(arm.contains("bury_window_now("));
        // The silent-hide bury must HOLD the close before burying. A connected
        // control terminal buries via window.hide(), and an
        // un-prevented close destroys the webview right after the handler
        // returns, leaving the launcher eye pointing at a missing window.
        assert!(
            arm.contains("if silent_hide {\n        api.prevent_close();"),
            "the silent-hide branch must prevent_close before bury_window_now",
        );
        // A live SPA is HELD (prevent_close) and ASKED via the confirm eval;
        // nothing buries here until the SPA calls back.
        assert!(arm.contains("api.prevent_close();"));
        assert!(arm.contains("window.eval(CONFIRM_CLOSE_DISPATCH_JS)"));
        // The prompt owner is raised through the shared raise, which
        // restores, shows and focuses it (`raise.rs` pins that order), before
        // the prompt is asked for.
        let raise = arm
            .find("crate::raise::raise_window(&window)")
            .expect("the prompt owner is raised through the shared raise");
        let eval = arm
            .find("window.eval(CONFIRM_CLOSE_DISPATCH_JS)")
            .expect("the close prompt is evaluated");
        assert!(raise < eval);
        for own in ["window.unminimize()", "window.show()", "window.set_focus()"] {
            assert!(
                !arm.contains(own),
                "the prompt owner's raise must leave {own} to the shared raise"
            );
        }
        // No-SPA pages hold the close and delegate the captured reading to
        // the native question, which owns their final close disposition.
        assert!(arm.contains("if !has_spa {\n        api.prevent_close();"));
        assert!(arm.contains("crate::native_close::request_without_page(app, label, page)"));
        assert!(arm.contains("strip_prefix(\"control-terminal-\")"));
        assert!(arm.contains("read_page(app, label)"));
        // A kept-dead control terminal's red button routes through the same
        // explicit-close cleanup as Cmd+W / the SPA Close, clearing the
        // reconnect block instead of stranding it on a destroyed window.
        assert!(arm.contains("control_terminal_dead"));
        let close_owner = include_str!("main.rs")
            .split("async fn close_window_with_page(")
            .nth(1)
            .unwrap()
            .split("fn close_devserver_window")
            .next()
            .unwrap();
        assert!(close_owner.contains("close_devserver_control_terminal"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn transfer_close_buries_its_row_and_preserves_terminals_or_refuses_last_shown() {
        if !crate::embedded::in_own_chan_home("serve::tests::transfer_close_buries_its_row_and_preserves_terminals_or_refuses_last_shown") {
            return;
        }
        for another_shown in [false, true] {
            let desk = crate::last_window::tests::Desk::new().await;
            desk.embedded().install_local_window_registry_for_tests();
            let windows = desk.embedded().host_for_tests().window_registry().unwrap();
            let row = windows.create(chan_server::WindowKind::Terminal, None);
            let label = format!("local::{}", row.window_id);
            desk.window(&label);
            if another_shown {
                desk.window("local::other");
            }
            let url = desk
                .embedded()
                .open_terminal_with_command(crate::embedded::LONG_RUNNING_TEST_COMMAND.into())
                .await
                .unwrap()
                .0;
            desk.embedded()
                .spawn_terminal_for_tests(&url, Some(&row.window_id))
                .await;
            let result = close_transfer_window(desk.app.handle(), &desk.state, &label);
            let retained = windows
                .snapshot()
                .into_iter()
                .find(|current| current.window_id == row.window_id)
                .expect("transfer close preserves the row");
            assert_eq!(
                desk.embedded().live_terminal_sessions(),
                1,
                "transfer close never reaps the shell"
            );
            assert_eq!(retained.hidden, another_shown);
            assert_eq!(result.is_ok(), another_shown);
        }
    }

    #[test]
    fn transfer_close_dispatches_native_destruction_after_hide_admission() {
        // MockRuntime removes its native window without emitting Destroyed,
        // so Tauri's manager retains the handle. Pin this dispatch separately
        // from the live-shell and registry behavior exercised above.
        let close = source_section(
            include_str!("serve.rs"),
            "fn close_transfer_window(",
            "\n}\n",
        );
        let body = close.split_once(") -> Result<(), String> {").unwrap().1;
        let code = body.split_whitespace().collect::<Vec<_>>().join(" ");
        assert_eq!(
            code,
            concat!(
                "crate::last_window::check(app, state, label, crate::last_window::Gesture::Hide)?; ",
                "bury_window_now(app, state, label); ",
                "if let Some(window) = app.get_webview_window(label) { ",
                "window.destroy().map_err(|error| error.to_string())?; } Ok(())",
            ),
            "transfer close must admit hiding before burying and destroying the native window"
        );
    }

    #[test]
    fn destroyed_window_drops_its_generated_downloads() {
        const SERVE_RS: &str = include_str!("serve.rs");
        // on_destroyed is the body of the Destroyed arm; the slice runs from
        // its signature line to its closing brace at column 0.
        let (_, rest) = SERVE_RS
            .split_once("\nfn on_destroyed(")
            .expect("on_destroyed exists");
        let (arm, _) = rest
            .split_once("\n}\n")
            .expect("on_destroyed ends at a column-0 brace");
        assert!(arm.contains("drop_generated_downloads_for_window("));
    }

    #[test]
    fn destroyed_window_drops_its_probe_counts() {
        const SERVE_RS: &str = include_str!("serve.rs");
        let (_, rest) = SERVE_RS
            .split_once("\nfn on_destroyed(")
            .expect("on_destroyed exists");
        let (arm, _) = rest
            .split_once("\n}\n")
            .expect("on_destroyed ends at a column-0 brace");
        assert!(arm.contains("clear_gateway_404_counts_for_window("));
    }

    #[test]
    fn the_window_event_closure_only_delegates_to_its_handlers() {
        // The closure build_workspace_window_with_completion registers on each
        // window is a dispatch table: the CloseRequested arm is one call into
        // on_close_requested and the Destroyed arm one call into on_destroyed,
        // so the close and destroy behaviour lives entirely in the two
        // functions the other pins slice. An arm that grew a body of its own
        // would sit outside them.
        const SERVE_RS: &str = include_str!("serve.rs");
        let (_, rest) = SERVE_RS
            .split_once("\nfn build_workspace_window_with_completion(")
            .expect("build_workspace_window_with_completion exists");
        let (build, _) = rest
            .split_once("\n}\n")
            .expect("build_workspace_window_with_completion ends at a column-0 brace");
        let (_, rest) = build
            .split_once("window.on_window_event(move |event| match event {")
            .expect("the build function registers the window-event closure");
        let (closure, _) = rest
            .split_once("_ => {}")
            .expect("the closure ends with the fallback arm");
        assert!(closure.contains("WindowEvent::CloseRequested { api, .. } =>"));
        assert!(closure.contains("on_close_requested("));
        assert!(closure.contains("WindowEvent::Destroyed =>"));
        assert!(closure.contains("on_destroyed("));
        for inlined in ["take_silent_hide", "prevent_close", "forget_window_title"] {
            assert!(
                !closure.contains(inlined),
                "the window-event closure must delegate, not carry {inlined} itself",
            );
        }
    }

    #[test]
    fn workspace_capability_covers_watcher_opened_local_windows() {
        // Watcher-opened local windows carry the composite native label
        // `local::<window_id>` (`window_watcher::native_label`), which matches
        // no other current label glob, so without `local::*` a minted window gets
        // no capability and Tauri denies every
        // SPA IPC (the command bridge, opener, drag). Pin the grant so a glob
        // change can't silently strand minted windows.
        let windows = capability_windows(WORKSPACE_CAPABILITY_JSON);
        assert!(
            windows.iter().any(|w| w == "local::*"),
            "workspace capability must target local::* watcher-opened windows: {windows:?}",
        );
    }

    #[test]
    fn workspace_capability_covers_loopback_server_urls() {
        // This capability's two remote URL patterns are the loopback HTTP
        // origins a chan-server serves the SPA on: `control-terminal-*` and
        // `local::*` windows on the embedded server, and a `lib-*` window on a
        // loopback devserver. A remotely served page on any other origin falls
        // outside the capability's remote scope, so Tauri resolves no
        // `workspace-window` command for it and rejects the invoke:
        // `reload_window` and the zoom chords never reach Rust. A gateway-served
        // `lib-*` window carries them through the `gateway-window` set its
        // runtime-minted capability names.
        let remote_urls = capability_remote_urls(WORKSPACE_CAPABILITY_JSON);
        assert!(
            remote_urls.iter().any(|u| u == "http://127.0.0.1:*"),
            "workspace capability must include 127.0.0.1 loopback: {remote_urls:?}",
        );
        assert!(
            remote_urls.iter().any(|u| u == "http://localhost:*"),
            "workspace capability must include localhost loopback: {remote_urls:?}",
        );
    }

    #[test]
    fn local_upload_capability_covers_every_locally_served_window_kind() {
        // cs upload runs wherever a terminal runs: connect-script control
        // terminals and watcher-opened windows (local:: and lib-*). A kind
        // missing from this list silently loses the native picker.
        let windows = capability_windows(LOCAL_UPLOAD_CAPABILITY_JSON);
        for expected in [
            "control-terminal-*",
            "local::*",
            "lib-*",
            crate::terminal_mode::WINDOW_LABEL,
        ] {
            assert!(
                windows.iter().any(|w| w == expected),
                "local-upload capability must cover {expected} windows: {windows:?}",
            );
        }
    }

    #[test]
    fn app_acl_allows_workspace_window_commands() {
        let workspace_set = app_permission_set("workspace-window");
        for expected in [
            "allow-reload-window",
            "allow-open-devtools",
            "allow-zoom-in",
            "allow-zoom-out",
            "allow-zoom-reset",
            // The bundled local connecting screen for remote devserver windows
            // probes the remote through this command; without the ACL grant the
            // IPC denies and the screen never detects a reachable remote.
            "allow-probe-url",
            // `cs tunnel` reaches the desktop through the SPA of a
            // devserver-served window. This set carries the grant to the
            // `control-terminal-*`, `local::*` and `lib-*` windows
            // capabilities/workspace.json covers, on a local app page or on a
            // page served from one of the two origins that file lists; a
            // gateway-served `lib-*` window carries it through the
            // `gateway-window` set its runtime-minted capability names.
            "allow-open-reverse-tunnel",
        ] {
            assert!(
                workspace_set.iter().any(|p| p == expected),
                "workspace-window app permission set must include {expected}: {workspace_set:?}",
            );
        }
    }

    #[test]
    fn app_acl_gateway_window_set_excludes_probe_url() {
        // The gateway-window set is what the runtime-minted exact-origin
        // capability carries. It must not grant probe_url because the connecting
        // screen is a bundled local page, not a gateway-served page.
        let gateway_set = app_permission_set("gateway-window");
        assert!(
            gateway_set.iter().all(|p| p != "allow-probe-url"),
            "gateway-window app permission set must not include allow-probe-url: {gateway_set:?}",
        );
    }

    // Tauri's ACL denies any `generate_handler!` command that no granted
    // permission allows. The gate and the mock smoke both bypass the ACL (unit
    // tests call the Rust fns directly; a mocked Tauri has no ACL), so a
    // registered-but-ungranted command only fails in the real app. These two
    // tests pin the command/ACL parity so drift reds the gate instead.

    #[test]
    fn app_acl_grants_every_registered_command() {
        // Complete coverage: every command in generate_handler! must have an
        // explicit app permission block. Capability-set and origin parity are
        // checked separately below. This catches an overlay-only command just
        // as reliably as a workspace command without pretending both belong in
        // the broad workspace-window set.
        const MAIN_RS: &str = include_str!("main.rs");
        let granted: std::collections::HashSet<String> =
            all_granted_app_commands().into_iter().collect();
        for command in invoke_handler_commands(MAIN_RS) {
            assert!(
                granted.contains(&command),
                "`{command}` is in generate_handler! but granted by no permission set or capability; \
                 the launcher or workspace SPA invokes it and Tauri denies it at runtime",
            );
        }
    }

    #[test]
    fn app_acl_has_no_stale_grants() {
        // Reverse parity: every command app.toml grants must still exist in
        // generate_handler!, so a removed command's grant doesn't linger.
        const MAIN_RS: &str = include_str!("main.rs");
        let registered: std::collections::HashSet<String> =
            invoke_handler_commands(MAIN_RS).into_iter().collect();
        for command in all_granted_app_commands() {
            assert!(
                registered.contains(&command),
                "permissions/app.toml grants `{command}` but it is not in generate_handler! (a stale \
                 grant; remove its permission)",
            );
        }
    }

    #[test]
    fn invoke_handler_registers_read_dropped_paths() {
        // The SPA's terminal drop handler invokes `read_dropped_paths`
        // at DOM drop time; it must be in `tauri::generate_handler!`
        // or the IPC denies and the terminal path-print silently
        // no-ops. generate_handler! doesn't catch missing entries at
        // compile time, so pin it here.
        const MAIN_RS: &str = include_str!("main.rs");
        assert!(MAIN_RS.contains("dropped_paths::read_dropped_paths,"));
        const DROPPED_PATHS_RS: &str = include_str!("dropped_paths.rs");
        assert!(DROPPED_PATHS_RS.contains("pub async fn read_dropped_paths("));
        // NSPasteboard is AppKit state: the read must run on the main
        // thread, not the IPC worker thread.
        assert!(DROPPED_PATHS_RS.contains("run_on_main_thread"));
    }

    #[test]
    fn drag_pasteboard_read_is_scoped_to_locally_served_windows() {
        // The macOS drag pasteboard is system-wide and persists after
        // the drag ends: a devserver-served `lib-*` SPA, whether loopback or
        // gateway, must
        // NOT be able to poll `read_dropped_paths` and harvest paths the
        // user drags around in other applications.
        // The grant therefore lives in its own capability targeting
        // only the locally-served window kinds...
        let windows = capability_windows(LOCAL_DROP_CAPABILITY_JSON);
        assert!(windows.iter().any(|w| w == "local::*"));
        assert!(
            windows.iter().all(|w| w != "lib-*"),
            "local-drop capability must stay off devserver-served windows: {windows:?}",
        );
        let perms = capability_permissions(LOCAL_DROP_CAPABILITY_JSON);
        assert!(
            perms.iter().any(|p| p == "allow-read-dropped-paths"),
            "local-drop capability must grant allow-read-dropped-paths: {perms:?}",
        );
        // ...and must not leak in through capabilities/workspace.json or its
        // `workspace-window` set, which a loopback-served `lib-*` window
        // receives. A gateway-served one receives the `gateway-window` set
        // through its runtime capability instead, and DELIBERATE_EXCLUSIONS
        // pairs both exact-origin classes with `read_dropped_paths`, so
        // `origin_aware_acl_grants_spa_invoke_vocabulary_per_window_class`
        // covers that route.
        let workspace_perms = capability_permissions(WORKSPACE_CAPABILITY_JSON);
        assert!(
            workspace_perms
                .iter()
                .all(|p| p != "allow-read-dropped-paths"),
            "workspace capability must not carry the drag-pasteboard grant: {workspace_perms:?}",
        );
        let workspace_set = app_permission_set("workspace-window");
        assert!(
            workspace_set.iter().all(|p| p != "allow-read-dropped-paths"),
            "workspace-window permission set must not carry the drag-pasteboard grant: {workspace_set:?}",
        );
    }

    #[test]
    fn connecting_screen_windows_close_through_request_close_window() {
        // A window still on connecting.html must be closable. A devserver
        // window's red button closes it as request_close_window does, on the
        // page that its handler read (main.rs's tests hold that arm), and the
        // page invokes request_close_window from Cmd/Ctrl+W, Ctrl+D, and
        // Disconnect.
        const SERVE_RS: &str = include_str!("serve.rs");
        let (_, rest) = SERVE_RS
            .split_once("\nfn on_close_requested(")
            .expect("on_close_requested exists");
        let (close_arm, _) = rest
            .split_once("\n}\n")
            .expect("on_close_requested ends at a column-0 brace");
        assert!(close_arm.contains("let page = read_page(app, label);"));
        assert!(close_arm.contains("page != PageReading::Connecting"));
        assert!(close_arm.contains("crate::native_close::request_without_page(app, label, page)"));
        // KEY_BRIDGE_JS claims the close chord (window capture +
        // stopImmediatePropagation) before BOTH the page's listener and
        // the File-menu accelerator, so the bridge itself must route
        // KeyW to request_close_window while on connecting.html -- a
        // page-level chord alone never sees the key (dead Cmd+W).
        // THREE routings: macOS plain Cmd+W (!shift branch), the
        // Linux/Windows Ctrl+Shift+W (shift branch), and the
        // Linux/Windows Ctrl+Alt+W window close (alt branch).
        assert_eq!(
            KEY_BRIDGE_JS
                .matches("invokeIpc(e, 'request_close_window')")
                .count(),
            3
        );
        // Each of the bridge's three checks for the connecting page closes
        // through request_close_window: the first command it invokes after
        // the check is that one.
        let checks: Vec<&str> = KEY_BRIDGE_JS
            .split("location.pathname.endsWith('/connecting.html')")
            .skip(1)
            .collect();
        assert_eq!(checks.len(), 3);
        for after in checks {
            let command = after
                .split("invokeIpc(e, '")
                .nth(1)
                .expect("the connecting arm invokes a command");
            assert!(
                command.starts_with("request_close_window'"),
                "a close chord on the connecting page invokes another command: {command:.40}"
            );
        }
        const CONNECTING_JS: &str = include_str!("../../src/connecting.js");
        assert!(CONNECTING_JS.contains("key === 'd'"));
        assert!(CONNECTING_JS.contains("key === 'w'"));
        // The page invokes two commands only: the probe, and the close of its
        // chords and its Disconnect button, which is request_close_window.
        let invoked: Vec<&str> = CONNECTING_JS
            .split("invoke('")
            .skip(1)
            .map(|rest| rest.split('\'').next().unwrap_or_default())
            .collect();
        assert!(
            invoked
                .iter()
                .all(|command| ["probe_url", "request_close_window"].contains(command)),
            "the connecting page invokes a command other than the probe and the close: {invoked:?}"
        );
        assert_eq!(
            invoked
                .iter()
                .filter(|command| **command == "request_close_window")
                .count(),
            2,
            "the connecting page's chords and its Disconnect do not both close through request_close_window"
        );
    }

    // ---- origin-aware ACL parity ------------------------------------
    //
    // Tauri resolves a window's effective grants from BOTH its label
    // (capability `windows` globs) and the origin its content loaded from
    // (`remote.urls`): a capability with no matching remote pattern never
    // reaches remotely-served content, and every window that loads the SPA
    // is remotely served, from the embedded loopback server or from a
    // devserver. The bundled connecting and About pages are local app pages
    // instead, which a capability reaches through the `local` grant Tauri
    // defaults on. The ACL itself only exists in the shipped app -- unit
    // tests call the Rust fns directly and a mocked webview has no ACL -- so
    // vocabulary/grant drift shows up as runtime denials unless these tests
    // recompute the per-class grants from the capability files and pin the
    // SPA's invoke vocabulary as a subset.

    /// Every capability file, by name. `capability_walk_covers_every_capability_file`
    /// pins this table against the directory listing so a new capability
    /// cannot land without joining the origin-aware walk.
    const CAPABILITY_FILES: [(&str, &str); 4] = [
        ("about.json", ABOUT_CAPABILITY_JSON),
        ("local-drop.json", LOCAL_DROP_CAPABILITY_JSON),
        ("local-upload.json", LOCAL_UPLOAD_CAPABILITY_JSON),
        ("workspace.json", WORKSPACE_CAPABILITY_JSON),
    ];

    /// The window/origin classes the desktop actually opens for workspace
    /// SPA content. Labels mirror the library minting scheme; origins are the
    /// loopback embedded server and the gateway tunnel entry URL
    /// (`window_navigation_url`).
    const ORIGIN_CLASSES: [(&str, &str, &str); 4] = [
        (
            "loopback local window",
            "local::w-1",
            "http://127.0.0.1:4090",
        ),
        (
            "loopback lib window",
            "lib-0a1b::w-1",
            "http://127.0.0.1:4090",
        ),
        (
            "official exact-origin lib window",
            "lib-0a1b::w-1",
            "https://alice--0a1b2c3d4e5f.p1.proxy.chan.app",
        ),
        (
            "custom exact-origin lib window",
            "lib-0a1b::w-1",
            "https://ws1.proxy.gw-test.example",
        ),
    ];

    /// (class, invoke) pairs the ACL withholds ON PURPOSE. Every entry is
    /// enforced in both directions: the invoke must stay in the SPA
    /// vocabulary-checked set, and if a capability ever grants an excluded
    /// pair the parity test fails, so this table cannot go stale.
    ///
    /// read_dropped_paths: the macOS drag pasteboard is system-wide and
    /// outlives the drag, so the command stays off lib-* windows on EVERY
    /// origin -- local-drop.json's windows list deliberately has no lib-*.
    ///
    /// gateway_csrf_token: only exact-origin gateway lib-* windows receive
    /// the runtime grant. The loopback classes run the same SPA but stay
    /// ungranted, and the handler's label, origin, and live-connection checks
    /// independently refuse callers outside that gateway binding.
    ///
    /// plugin:opener|open_url: the page's older-shell compatibility route.
    /// The current desktop requires the host-environment opener instead.
    const DELIBERATE_EXCLUSIONS: [(&str, &str); 9] = [
        ("loopback local window", "plugin:opener|open_url"),
        ("loopback lib window", "plugin:opener|open_url"),
        ("official exact-origin lib window", "plugin:opener|open_url"),
        ("custom exact-origin lib window", "plugin:opener|open_url"),
        ("loopback local window", "gateway_csrf_token"),
        ("loopback lib window", "gateway_csrf_token"),
        ("loopback lib window", "read_dropped_paths"),
        ("official exact-origin lib window", "read_dropped_paths"),
        ("custom exact-origin lib window", "read_dropped_paths"),
    ];

    /// Minimal window-label glob: `*` matches any run of characters
    /// (labels never contain `/`, so this agrees with Tauri for every
    /// glob in capabilities/); no `*` means exact match.
    fn label_glob_matches(pattern: &str, text: &str) -> bool {
        let mut pieces = pattern.split('*');
        let first = pieces.next().expect("split yields at least one piece");
        let Some(mut rest) = text.strip_prefix(first) else {
            return false;
        };
        let mut middle: Vec<&str> = pieces.collect();
        let Some(last) = middle.pop() else {
            return rest.is_empty();
        };
        for piece in middle {
            if piece.is_empty() {
                continue;
            }
            match rest.find(piece) {
                Some(at) => rest = &rest[at + piece.len()..],
                None => return false,
            }
        }
        rest.ends_with(last)
    }

    /// Minimal remote-URL pattern match for the origins these tests use:
    /// exact scheme, glob host, glob port (a pattern without a port only
    /// matches an origin without one, which is how the tunnel origin's
    /// default https port reads). Not a general URLPattern engine.
    fn remote_url_matches(pattern: &str, origin: &str) -> bool {
        fn parts(url: &str) -> Option<(&str, &str, Option<&str>)> {
            let (scheme, rest) = url.split_once("://")?;
            Some(match rest.split_once(':') {
                Some((host, port)) => (scheme, host, Some(port)),
                None => (scheme, rest, None),
            })
        }
        let Some((pattern_scheme, pattern_host, pattern_port)) = parts(pattern) else {
            return false;
        };
        let Some((origin_scheme, origin_host, origin_port)) = parts(origin) else {
            return false;
        };
        if pattern_scheme != origin_scheme || !label_glob_matches(pattern_host, origin_host) {
            return false;
        }
        match (pattern_port, origin_port) {
            (None, None) => true,
            (Some(port_pattern), Some(port)) => label_glob_matches(port_pattern, port),
            _ => false,
        }
    }

    /// Every `tauriInvoke(` command literal in a SPA module. Tolerates a
    /// generic parameter list (`tauriInvoke<T>(`) and multi-line calls
    /// whose command literal sits on the line after the open paren; call
    /// sites without a leading string literal (the wrapper's own
    /// declaration, template-literal error strings) are skipped.
    fn tauri_invoke_commands(source: &str) -> Vec<String> {
        let mut commands = Vec::new();
        for (idx, _) in source.match_indices("tauriInvoke") {
            let rest = &source[idx + "tauriInvoke".len()..];
            let rest = match rest.strip_prefix('<') {
                Some(generics) => match generics.find(">(") {
                    Some(close) => &generics[close + 1..],
                    None => continue,
                },
                None => rest,
            };
            let Some(args) = rest.strip_prefix('(') else {
                continue;
            };
            let Some(quoted) = args.trim_start().strip_prefix('"') else {
                continue;
            };
            let Some(end) = quoted.find('"') else {
                continue;
            };
            commands.push(quoted[..end].to_string());
        }
        commands
    }

    /// Invokes fired through a module's own thin invoke wrapper.
    fn direct_invoke_commands(source: &str) -> Vec<String> {
        source
            .match_indices("invoke(\"")
            .map(|(idx, _)| {
                let quoted = &source[idx + "invoke(\"".len()..];
                let end = quoted.find('"').expect("invoke literal closes");
                quoted[..end].to_string()
            })
            .collect()
    }

    /// Commands the keyboard and privacy initialization scripts fire from
    /// every desktop-opened window. They run on tunnel origins too and their
    /// invokes face the same origin-aware ACL as the SPA's. Parses the shipped script rather than this file,
    /// whose assertion strings mention the invoke pattern too.
    fn initialization_invoke_commands(script: &str) -> Vec<String> {
        ["invokeIpc(e, '", "core.invoke('"]
            .into_iter()
            .flat_map(|needle| {
                script.match_indices(needle).map(move |(idx, _)| {
                    let quoted = &script[idx + needle.len()..];
                    let end = quoted.find('\'').expect("invoke literal closes");
                    quoted[..end].to_string()
                })
            })
            .collect()
    }

    /// Permission identifiers that grant a given plugin-channel invoke.
    /// app.toml expansion cannot resolve these (they are Tauri core/plugin
    /// permissions, not app commands), so the mapping is explicit; the
    /// parity test fails on any unmapped plugin invoke, so a new plugin
    /// call site cannot bypass the walk.
    fn plugin_permission_candidates(invoke: &str) -> Option<&'static [&'static str]> {
        match invoke {
            "plugin:opener|open_url" => Some(&["opener:default", "opener:allow-open-url"]),
            "plugin:window|set_fullscreen" => Some(&["core:window:allow-set-fullscreen"]),
            // The two invokes Tauri's drag-region script makes, should the
            // page call them itself for its title bar drag space.
            "plugin:window|start_dragging" => Some(&["core:window:allow-start-dragging"]),
            "plugin:window|internal_toggle_maximize" => {
                Some(&["core:window:allow-internal-toggle-maximize"])
            }
            _ => None,
        }
    }

    /// How one capability `permissions` entry lands at the ACL: app.toml
    /// set names and `[[permission]]` identifiers expand to app command
    /// names; anything else is a Tauri core/plugin permission string that
    /// gates plugin invokes rather than app commands.
    enum GrantExpansion {
        AppCommands(Vec<String>),
        PluginPermission(String),
    }

    fn expand_capability_permission(id: &str) -> GrantExpansion {
        let v: toml::Value = toml::from_str(APP_PERMISSIONS_TOML).expect("app permissions parse");
        let is_set = v["set"]
            .as_array()
            .expect("permission sets is an array")
            .iter()
            .any(|s| s["identifier"].as_str() == Some(id));
        if is_set {
            return GrantExpansion::AppCommands(app_permission_set_commands(id));
        }
        let block_commands = v["permission"]
            .as_array()
            .expect("permission blocks")
            .iter()
            .find(|p| p["identifier"].as_str() == Some(id))
            .map(|p| {
                p["commands"]["allow"]
                    .as_array()
                    .expect("commands.allow is an array")
                    .iter()
                    .map(|c| c.as_str().expect("command is a string").to_string())
                    .collect::<Vec<_>>()
            });
        match block_commands {
            Some(commands) => GrantExpansion::AppCommands(commands),
            None => GrantExpansion::PluginPermission(id.to_string()),
        }
    }

    /// Runtime-minted capabilities, produced by the SAME builders the
    /// desktop hands to add_capability, so the walk recomputes exactly
    /// what ships. NEVER files in capabilities/: the dir-pin test keeps
    /// CAPABILITY_FILES pinned to the directory on purpose, and a runtime
    /// capability landing there would get baked statically by tauri_build
    /// too. The origin mirrors ORIGIN_CLASSES' gateway class.
    fn runtime_capabilities() -> Vec<String> {
        [
            "https://alice--0a1b2c3d4e5f.p1.proxy.chan.app",
            "https://ws1.proxy.gw-test.example",
        ]
        .into_iter()
        .map(|origin| {
            crate::runtime_capability::exact_origin_capability_json(origin)
                .expect("exact gateway origin parses")
        })
        .collect()
    }

    /// The app commands + plugin permissions a window with this label,
    /// serving content from this origin, can actually reach - through the
    /// static capability files AND the runtime-minted set.
    fn effective_grants(
        label: &str,
        origin: &str,
    ) -> (
        std::collections::HashSet<String>,
        std::collections::HashSet<String>,
    ) {
        let mut app_commands = std::collections::HashSet::new();
        let mut plugin_permissions = std::collections::HashSet::new();
        let mut raws: Vec<String> = CAPABILITY_FILES
            .iter()
            .map(|(_, raw)| raw.to_string())
            .collect();
        raws.extend(runtime_capabilities());
        for raw in &raws {
            let cap: serde_json::Value = serde_json::from_str(raw).expect("capability JSON parses");
            let windows_match = cap["windows"]
                .as_array()
                .expect("windows is an array")
                .iter()
                .any(|w| label_glob_matches(w.as_str().expect("window glob is a string"), label));
            if !windows_match {
                continue;
            }
            // No remote.urls means the capability never reaches
            // remotely-served content, which is every class here.
            let Some(urls) = cap["remote"]["urls"].as_array() else {
                continue;
            };
            if !urls.iter().any(|u| {
                remote_url_matches(u.as_str().expect("remote URL pattern is a string"), origin)
            }) {
                continue;
            }
            for p in cap["permissions"]
                .as_array()
                .expect("permissions is an array")
            {
                match expand_capability_permission(p.as_str().expect("permission is a string")) {
                    GrantExpansion::AppCommands(commands) => app_commands.extend(commands),
                    GrantExpansion::PluginPermission(id) => {
                        plugin_permissions.insert(id);
                    }
                }
            }
        }
        (app_commands, plugin_permissions)
    }

    #[test]
    fn capability_walk_covers_every_capability_file() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("capabilities");
        let mut on_disk: Vec<String> = std::fs::read_dir(&dir)
            .expect("capabilities dir reads")
            .map(|e| {
                e.expect("dir entry reads")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .filter(|n| n.ends_with(".json"))
            .collect();
        on_disk.sort();
        let mut in_table: Vec<String> = CAPABILITY_FILES
            .iter()
            .map(|(name, _)| name.to_string())
            .collect();
        in_table.sort();
        assert_eq!(
            in_table, on_disk,
            "CAPABILITY_FILES must list exactly the files in capabilities/ so the \
             origin-aware ACL walk cannot silently skip a capability",
        );
    }

    #[test]
    fn no_static_or_runtime_capability_grants_a_gateway_wildcard() {
        for (name, raw) in CAPABILITY_FILES {
            for url in capability_remote_urls(raw) {
                assert!(
                    !url.contains("*.chan.app"),
                    "static capability {name} carries a chan.app wildcard: {url}"
                );
            }
        }
        for raw in runtime_capabilities() {
            let urls = capability_remote_urls(&raw);
            assert_eq!(urls.len(), 1, "each runtime grant has one exact origin");
            assert!(
                !urls[0].contains('*'),
                "runtime capability carries a discovery-apex wildcard: {}",
                urls[0]
            );
        }
    }

    #[test]
    fn label_glob_and_remote_url_matchers_cover_the_capability_patterns() {
        assert!(label_glob_matches("lib-*", "lib-0a1b::w-1"));
        assert!(!label_glob_matches("lib-*", "library"));
        assert!(label_glob_matches("local::*", "local::w-1"));
        assert!(remote_url_matches(
            "http://127.0.0.1:*",
            "http://127.0.0.1:4090"
        ));
        assert!(!remote_url_matches(
            "http://127.0.0.1:*",
            "https://alice--0a1b2c3d4e5f.p1.proxy.chan.app"
        ));
        assert!(remote_url_matches(
            "https://alice--0a1b2c3d4e5f.p1.proxy.chan.app",
            "https://alice--0a1b2c3d4e5f.p1.proxy.chan.app"
        ));
        assert!(!remote_url_matches(
            "https://alice--0a1b2c3d4e5f.p1.proxy.chan.app",
            "https://bob--1a2b3c4d5e6f.p1.proxy.chan.app"
        ));
        assert!(!remote_url_matches(
            "https://alice--0a1b2c3d4e5f.p1.proxy.chan.app",
            "https://p1.proxy.chan.app"
        ));
        assert!(!remote_url_matches(
            "https://alice--0a1b2c3d4e5f.p1.proxy.chan.app",
            "https://evil.example.com"
        ));
    }

    /// The advertisement must equal the gateway grant recomputed from the
    /// capability sources: a page suppresses an affordance because the host
    /// did not advertise the command, so drift in either direction turns
    /// into a wrong version statement on a live page.
    #[test]
    fn native_vocabulary_advertises_the_gateway_window_grant() {
        let (granted, _) = effective_grants(
            "lib-0a1b::w-1",
            "https://alice--0a1b2c3d4e5f.p1.proxy.chan.app",
        );
        let granted: std::collections::BTreeSet<&str> =
            granted.iter().map(String::as_str).collect();
        let advertised: std::collections::BTreeSet<&str> =
            crate::runtime_capability::GATEWAY_WINDOW_COMMANDS
                .iter()
                .copied()
                .collect();
        assert_eq!(
            advertised, granted,
            "GATEWAY_WINDOW_COMMANDS must match the recomputed gateway-window grant",
        );
    }

    /// The reconnecting cover offers Show in Computers only where the
    /// installed desktop advertises its command, so the advertisement names
    /// it, and every devserver window class the desktop opens is granted it.
    #[test]
    fn show_in_computers_is_advertised_and_granted_to_every_devserver_window() {
        assert!(
            crate::runtime_capability::GATEWAY_WINDOW_COMMANDS
                .contains(&"show_computers_for_window"),
            "native_vocabulary must advertise show_computers_for_window"
        );
        for (class, label, origin) in ORIGIN_CLASSES {
            if !label.starts_with("lib-") {
                continue;
            }
            let (app_commands, _) = effective_grants(label, origin);
            assert!(
                app_commands.contains("show_computers_for_window"),
                "{class}: `show_computers_for_window` must be granted"
            );
        }
    }

    /// A page's tab bar in the title bar reaches every window class that
    /// shows the workspace app: the title bar commands, the preference pair,
    /// the window controls and the launcher's menus a page draws on Windows,
    /// and the two window commands Tauri's drag-region script invokes from
    /// the page on a mousedown in the bar's drag space (`start_dragging`) and
    /// on a double click there (`internal_toggle_maximize`). The script is
    /// Tauri's own initialization script, so no SPA source names those
    /// invokes and the vocabulary walk below cannot see them.
    #[test]
    fn title_bar_tabs_reach_every_spa_window_class() {
        for (class, label, origin) in ORIGIN_CLASSES {
            let (app_commands, plugin_permissions) = effective_grants(label, origin);
            for command in [
                "set_titlebar_tabs",
                "titlebar_chrome",
                "titlebar_tabs_preference",
                "set_titlebar_tabs_preference",
                "titlebar_window_control",
                "titlebar_menu_popup",
            ] {
                assert!(
                    app_commands.contains(command),
                    "{class}: `{command}` must be granted"
                );
            }
            for invoke in [
                "plugin:window|start_dragging",
                "plugin:window|internal_toggle_maximize",
            ] {
                let candidates = plugin_permission_candidates(invoke)
                    .unwrap_or_else(|| panic!("{invoke} has a permission mapping"));
                assert!(
                    candidates
                        .iter()
                        .any(|permission| plugin_permissions.contains(*permission)),
                    "{class}: `{invoke}` must be granted"
                );
            }
        }
        // The terminal-mode window shows the workspace app too.
        let (app_commands, plugin_permissions) =
            effective_grants(crate::terminal_mode::WINDOW_LABEL, "http://127.0.0.1:4090");
        assert!(app_commands.contains("set_titlebar_tabs"));
        assert!(app_commands.contains("titlebar_window_control"));
        assert!(app_commands.contains("titlebar_menu_popup"));
        assert!(plugin_permissions.contains("core:window:allow-start-dragging"));
    }

    /// The real regression proof for item-1-class breakage: for every
    /// window/origin class, every command the SPA can invoke must be
    /// granted by some capability, minus mobile-only commands and the
    /// DELIBERATE_EXCLUSIONS.
    #[test]
    fn origin_aware_acl_grants_spa_invoke_vocabulary_per_window_class() {
        const MOBILE_ONLY_COMMANDS: &[&str] = &[
            "list_reverse_tunnels",
            "mobile_back_to_computers",
            "mobile_recover_connection",
            "open_reverse_tunnel_view",
        ];
        const MOBILE_RUNTIME: &str =
            include_str!("../../../mobile/common/src/runtime_capability.rs");
        let mobile_grants = MOBILE_RUNTIME
            .split_once("pub const GATEWAY_WINDOW_COMMANDS: &[&str] = &[")
            .expect("mobile command list exists")
            .1
            .split_once("];")
            .expect("mobile command list closes")
            .0;
        for command in MOBILE_ONLY_COMMANDS {
            assert!(
                mobile_grants
                    .lines()
                    .any(|line| line.trim() == format!("\"{command}\",")),
                "mobile-only command `{command}` is absent from the mobile gateway grant",
            );
        }
        let mut vocabulary: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        vocabulary.extend(tauri_invoke_commands(WORKSPACE_APP_DESKTOP_TS));
        vocabulary.extend(direct_invoke_commands(WORKSPACE_APP_EXTERNAL_LINKS_TS));
        vocabulary.extend(initialization_invoke_commands(KEY_BRIDGE_JS));
        vocabulary.extend(initialization_invoke_commands(crate::privacy::BRIDGE));

        // Parser honesty: the hard forms must have parsed (the generic and
        // multi-line native transfer calls, the plugin channel, a
        // KEY_BRIDGE chord). If any is missing the subset assertion below
        // is hollow, so fail here first.
        for expected in [
            "download_file_native",
            "upload_files_native",
            "native_transfer_status",
            "read_clipboard_text",
            "read_dropped_paths",
            "plugin:window|set_fullscreen",
            "open_external_url",
            "plugin:opener|open_url",
            "zoom_in",
            "privacy_settings",
            "set_privacy_settings",
        ] {
            assert!(
                vocabulary.contains(expected),
                "invoke-vocabulary parser lost `{expected}`; fix the parser before trusting \
                 this test",
            );
        }

        // Every app command in the vocabulary must be a registered
        // handler: catches both parser garbage and SPA calls to commands
        // the desktop does not ship. Mobile-only commands must still exist in
        // the SPA vocabulary and must NOT be registered in the desktop handler.
        const MAIN_RS: &str = include_str!("main.rs");
        let registered: std::collections::HashSet<String> =
            invoke_handler_commands(MAIN_RS).into_iter().collect();
        for command in MOBILE_ONLY_COMMANDS {
            assert!(
                vocabulary.contains(*command),
                "mobile-only command `{command}` is no longer invoked by the SPA; remove the stale entry",
            );
            assert!(
                !registered.contains(*command),
                "mobile-only command `{command}` is registered in desktop generate_handler!; remove it from MOBILE_ONLY_COMMANDS",
            );
        }
        for command in vocabulary
            .iter()
            .filter(|c| !c.starts_with("plugin:") && !MOBILE_ONLY_COMMANDS.contains(&c.as_str()))
        {
            assert!(
                registered.contains(command),
                "SPA invokes `{command}` but generate_handler! does not register it",
            );
        }

        let mut violations: Vec<String> = Vec::new();
        for (class, label, origin) in ORIGIN_CLASSES {
            let (app_commands, plugin_permissions) = effective_grants(label, origin);
            for invoke in &vocabulary {
                if MOBILE_ONLY_COMMANDS.contains(&invoke.as_str()) {
                    continue;
                }
                let granted = match plugin_permission_candidates(invoke.as_str()) {
                    Some(candidates) => candidates
                        .iter()
                        .any(|candidate| plugin_permissions.contains(*candidate)),
                    None if invoke.starts_with("plugin:") => {
                        violations.push(format!(
                            "{class}: `{invoke}` has no plugin_permission_candidates entry; \
                             map it to the permission that grants it",
                        ));
                        continue;
                    }
                    None => app_commands.contains(invoke.as_str()),
                };
                let excluded = DELIBERATE_EXCLUSIONS
                    .iter()
                    .any(|(c, x)| *c == class && *x == invoke.as_str());
                match (excluded, granted) {
                    (true, true) => violations.push(format!(
                        "{class}: `{invoke}` is in DELIBERATE_EXCLUSIONS but a capability \
                         grants it; drop the stale exclusion or the grant",
                    )),
                    (false, false) => violations.push(format!(
                        "{class}: the SPA can invoke `{invoke}` but no capability grants it \
                         on this label/origin",
                    )),
                    _ => {}
                }
            }
        }
        assert!(
            violations.is_empty(),
            "origin-aware ACL parity violations:\n{}",
            violations.join("\n"),
        );
    }
}
