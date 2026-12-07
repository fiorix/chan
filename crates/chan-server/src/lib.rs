//! HTTP + WebSocket surface for chan.
//!
//! Wraps `chan-workspace`'s Library / Workspace handles in axum routes,
//! gates every `/api/*` route behind a persisted bearer token,
//! exposes a watcher WebSocket, and serves the embedded
//! frontend.
//!
//! Auth: every `/api/*` route is gated by a bearer token. A workspace's
//! token is persisted at `~/.chan/workspaces/<metadata_key>/tokens/token`
//! (mode 0600 on Unix) so a `cargo build && chan serve` cycle does not
//! invalidate the browser's cached sessionStorage token. Clients pass it as
//! `?t=TOKEN` query string or `Authorization: Bearer TOKEN` header.
//! Pass `--no-token` to disable; loopback bind is the only check
//! left in that mode (test / desktop-shell only).

#![forbid(unsafe_code)]

mod app_query;
mod atomic_file;
mod auth;
pub mod bulk_transfer;
mod bus;
mod client_connections;
mod collab_sessions;
mod config;
mod config_watch;
mod control_socket;
#[cfg(all(test, unix))]
mod control_socket_diagnostics_tests;
mod devserver;
/// Devserver management-API wire contract (HTTP/JSON), public so a
/// chan-desktop client and the server build against the exact shapes.
pub mod devserver_api;
pub mod devserver_gateway;
/// CLI-to-devserver workspace-registration RPC over per-instance Unix sockets
/// or Windows named pipes in a well-known per-user namespace. Public so the
/// `chan` CLI (client) and the devserver (listener) share it; both depend on
/// chan-server.
pub mod devserver_handoff;
mod disk_echo;
mod doc_sessions;
mod embed_seed;
mod error;
mod extensions;
mod extract;
/// CLI-to-desktop workspace handoff over a well-known per-user Unix socket or Windows named pipe.
/// Public so both the `chan` CLI (client) and `chan-desktop`
/// (listener) consume it; both already depend on chan-server.
pub mod handoff;
mod handover_bus;
#[cfg(all(test, unix))]
mod host_release_test_support;
mod indexer;
#[cfg(unix)]
mod local_socket;
mod mcp_bridge;
pub mod metrics;
mod path_locks;
mod preferences;
#[cfg(test)]
mod refusal_check;
mod round_trip_bus;
#[cfg(test)]
mod route_authority;
mod routes;
mod scene_sessions;
mod self_writes;
mod session_roster;
mod signal;
mod standalone_mutations;
mod standalone_watch;
mod state;
mod static_assets;
mod store;
mod stream_bridge;
mod submit_config;
mod survey;
mod terminal_blob;
mod tunnel_guard;
mod util;
mod window_bus;
mod wireguard_connector;

/// Console-free background helpers for the desktop and in-process server.
pub use chan_library::background_command;
pub use config::ServerConfig;
/// The bounds of `terminal.background_opacity`, for an embedder that writes
/// the file the way `chan config set` does and clamps as the settings route
/// clamps.
pub use config::{TERMINAL_BACKGROUND_OPACITY_MAX, TERMINAL_BACKGROUND_OPACITY_MIN};
pub use config_watch::ServerConfigHook;
// Desktop window-ops, window presence, and the title map live in chan-library.
// chan-desktop depends on chan-server and not on chan-library, so the public
// types are reachable here; the modules are re-exported crate-wide so the
// route layer names them through `crate::`.
pub use chan_library::desktop_window_ops::{
    DesktopBridge, DesktopWindowOp, DesktopWindowSender, NewWindowKind, SetWorkspaceOnOutcome,
    WireguardKeyOutcome, NO_DESKTOP,
};
pub use chan_library::terminal_sessions::TerminalExit;
/// AppImage environment policy for CLI and desktop child commands: host
/// programs get the terminal scrub; new AppImage launches get the hand-down.
pub use chan_library::terminal_sessions::{
    appimage_host_var, clear_appimage_command_env, hand_appimage_host_env, own_appimage,
    own_apprun_value, without_apprun_blocks, without_foreign_apprun_blocks, APPRUN_SEARCH_PATHS,
    CLI_REEXEC_MARKER, GUI_STACK_REEXEC_LIBRARY, GUI_STACK_REEXEC_MARKER, GUI_STACK_REEXEC_MARKERS,
};
pub use chan_library::terminal_sessions::{
    TmuxOrigin, TmuxRequest, TmuxSessionStatus, TmuxWindowStatus,
};
/// Re-export the single-sourced shell resolver so the desktop (which deps
/// chan-server, not chan-library directly) can call `chan_server::user_shell()`
/// for its PATH-harvest helper. Unix-only, matching the chan-library gate.
#[cfg(unix)]
pub use chan_library::user_shell;
pub use chan_library::window_titles::{SharedWindowTitles, WindowMeta, WindowTitles};
pub use chan_library::windows::{
    window_title, window_title_on_machine, CreateWindow, NativeTerminalClaim, NativeTerminalExit,
    TmuxConnectionRecord, TmuxWindowMark, WindowKind, WindowOrigin, WindowRecord, WindowSet,
};
pub use chan_library::TenantProgram;
pub(crate) use chan_library::{
    desktop_window_ops, session_presence, window_presence, window_titles, window_transfers,
};
pub use chan_library::{
    ConnectionFace, ConnectionHealth, DevserverEntry, DevserverFeedSource, DevserverInput,
    DevserverRegistry, DevserverStatus, GatewayEntry, GatewayInput, GatewayRegistry, GatewayStatus,
    HostedWorkspace, LauncherWorkspace, LocalColorStore, LocalThemeStore, PersistedWorkspace,
    WireguardIngressStatus, WorkspaceHost, WorkspaceLifecycleOutcome, WorkspaceOverlay,
    WorkspaceStatus, CONNECTION_SAMPLE_CAP, WIREGUARD_NOT_OFFERED,
};
pub use devserver::{
    persisted_devserver_port, persisted_devserver_token, rotate_persisted_devserver_token,
    run_devserver, spawn_root_health_probe, DevserverConfig, DevserverTunnel, DevserverWireguard,
    DEVSERVER_TOKEN_MARKER, DEVSERVER_TOKEN_MAX_AGE_SECS, ROOT_HEALTH_PROBE_INTERVAL,
    WORKSPACE_MOUNT_TIMEOUT,
};
pub use devserver_gateway::{EnrolledIngress, EnrolledWireguard, PersistedGatewayEnrollment};
pub use doc_sessions::recovery::settle_recovery_records;
pub use error::{mount_timed_out, Error, WORKSPACE_OPEN_ELSEWHERE, WORKSPACE_STILL_RELEASING};
pub use extensions::{ExtensionRuntime, EXTENSION_HANDSHAKE_MARKER};
pub use mcp_bridge::run_stdio_proxy as run_mcp_stdio_proxy;
pub use preferences::{
    BrowserSidePanes, EditorPrefs, EditorTheme, GraphColorMode, GraphColorPrefs, GraphPalette,
    HybridSurfaceThemes, LineSpacing, PaneWidths, ShortcutOverride, SurfaceThemeChoice,
    TerminalColorMode, TerminalColorPrefs, TerminalContrast, TerminalCustomColors, ThemeChoice,
    EDITOR_FONT_SIZE_MAX, EDITOR_FONT_SIZE_MIN,
};
pub use routes::{
    answers_unsaved_text, removal_refusal_sentence, unsaved_text_words, unwritten_text_sentence,
};
pub use routes::{build_fs_graph, FsGraphResponse, FsGraphScope};
/// Build identity for the process. chan-server is a library, so the id belongs
/// to the binary that links it: that binary's build script stamps it and
/// declares it here at startup, and every health surface reports it.
pub use routes::{build_id, set_build_id};

use crate::terminal_sessions::{
    ControlSocketEnv, Registry as TerminalRegistry, RegistryConfig as TerminalRegistryConfig,
    TerminalProfilePrefs, TerminalProfilesResolver,
};
use auth::{auth_middleware, load_or_create_token, load_or_create_token_at, random_token};
use bus::{make_progress_broadcast, make_watch_bridge};
use routes::{
    api_backlinks, api_build_info, api_cloud_workspaces, api_create_diagram, api_create_draft,
    api_create_file, api_create_terminal, api_delete_file, api_delete_session, api_delete_terminal,
    api_discard_draft, api_doc_ws, api_draft_terminal_paths, api_excluded_dirs_get,
    api_excluded_dirs_put, api_extensions, api_fs_graph, api_fs_transfer, api_get_config,
    api_get_contacts, api_get_mentions, api_get_session, api_get_workspace, api_graph,
    api_headings, api_health, api_index_rebuild, api_index_status, api_indexing_state,
    api_inspect_draft, api_inspector, api_language_graph, api_link_targets, api_links,
    api_list_drafts, api_list_files, api_list_sessions, api_list_windows, api_metadata_export,
    api_metadata_import, api_move, api_open, api_patch_config, api_post_attachment,
    api_post_contacts_import, api_preflight, api_preflight_decision, api_promote_draft,
    api_put_session, api_read_file, api_report_dir, api_report_file, api_report_prefix,
    api_reports_disable, api_reports_enable, api_reports_state, api_resolve_link,
    api_resolve_session_conflict, api_restart_terminal, api_scene_ws, api_screensaver_clear_pin,
    api_screensaver_patch, api_screensaver_set_pin, api_screensaver_state, api_screensaver_verify,
    api_search_content, api_search_files, api_search_workspace, api_session_handover_reply,
    api_set_terminal_broadcast, api_storage_reset, api_survey_reply, api_team_config_read,
    api_team_config_write, api_terminal_next_name, api_terminal_shells, api_terminal_tmux_request,
    api_terminal_ws, api_terminals_roster, api_upload_file, api_window_reply,
    api_workspace_bootstrap, api_write_file, extension_response_policy, proxy_extension,
    proxy_extension_root, spawn_roster_broadcaster, ws_upgrade,
};
#[cfg(feature = "embeddings")]
use routes::{
    api_semantic_disable, api_semantic_download, api_semantic_enable, api_semantic_model_patch,
    api_semantic_models, api_semantic_state,
};
use signal::{graceful_serve, now_unix_secs, spawn_idle_watcher};
use state::{AppState, WorkspaceCell};
use static_assets::serve_static;
// The terminal-session registry lives in chan-library. Re-export it at the
// crate root so the route layer reaches it as `crate::terminal_sessions::…`.
pub(crate) use chan_library::terminal_sessions;

use self_writes::SelfWrites;

use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use axum::extract::DefaultBodyLimit;
use axum::middleware;
use axum::routing::{any, delete, get, patch, post, put};
use axum::Router;
use chan_workspace::{
    Library, ProgressCallback, ProgressEvent, ProgressStage, WatchEvent, Workspace,
};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, watch};
use tower_http::compression::CompressionLayer;
use tower_http::trace::TraceLayer;

/// Both tenant routers hide extension path capabilities and query bearers
/// from the request span through the redacting formatter.
fn redacted_request_span(request: &axum::http::Request<axum::body::Body>) -> tracing::Span {
    tracing::debug_span!(
        "request",
        method = %request.method(),
        uri = %crate::routes::loggable_uri(request.uri()),
        version = ?request.version(),
    )
}

// `ServeConfig` / `ServeHandle` / `sanitize_prefix` live in chan-library (the
// host lifecycle + tenant builder take them). Re-exported so the route layer,
// the devserver, and the `chan` binary name them through `crate::` /
// `chan_server::` without depending on chan-library.
//
// `allocate_workspace_prefix` and `registered_workspace_prefix` are re-exported
// for the same reason: chan-desktop depends on chan-server but not on
// chan-library, and it needs the one authoritative `{slug}-{8hex}` computation
// to resolve a workspace id a client sent. Recomputing that string in the shell
// would make a fourth copy of an algorithm that must stay byte-identical, and a
// drift would surface as a workspace that cannot be opened rather than as a
// build failure.
pub use chan_library::{
    allocate_workspace_prefix, registered_workspace_prefix, sanitize_prefix, ServeConfig,
    ServeHandle,
};

/// Combine the `open_browser` config flag with the `BROWSER` env
/// var. Returns false if the flag is off or if `BROWSER` is set to
/// an empty string. The empty-string case is a Unix convention
/// (python's `webbrowser`, several CLIs) for "I have no browser;
/// don't try". A non-empty `BROWSER` falls through to the platform
/// opener, which honors it only if that opener reads `BROWSER`
/// (`open` 5.x ignores it for http/https URLs unless the resolved
/// launcher does, as `xdg-open`'s generic branch does).
fn should_open_browser(open_browser: bool) -> bool {
    if !open_browser {
        return false;
    }
    !matches!(std::env::var("BROWSER"), Ok(v) if v.is_empty())
}

/// Candidate commands that open `url` in the host's browser when `parent`
/// is an AppImage process's environment, each scrubbed to the terminal's
/// host environment; `None` otherwise, in which case callers keep their
/// platform opener. Candidates follow the `open` crate's order (`xdg-open`,
/// then `gio open` and the other fallbacks); callers spawn the first that
/// starts. Linux only: off an AppImage the platform opener runs.
#[cfg(target_os = "linux")]
pub fn appimage_browser_commands(
    url: &str,
    parent: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
) -> Option<Vec<std::process::Command>> {
    use std::os::unix::process::CommandExt as _;
    use std::process::Stdio;

    let parent: Vec<_> = parent.into_iter().collect();
    let is_appimage = ["APPDIR", "APPIMAGE"].iter().all(|name| {
        parent
            .iter()
            .any(|(key, value)| key == name && !value.is_empty())
    });
    if !is_appimage {
        return None;
    }
    let mut commands = open::commands(url);
    for command in &mut commands {
        command.env_clear().envs(parent.iter().cloned());
        clear_appimage_command_env(command, parent.iter().cloned());
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
    }
    Some(commands)
}

/// Open the serve URL in the host's browser: the scrubbed `open`-crate
/// candidates under a Linux AppImage, the platform opener otherwise.
/// Best-effort; the caller logs the error and keeps serving.
#[cfg(target_os = "linux")]
fn open_browser(url: &str) -> Result<(), String> {
    if let Some(commands) = appimage_browser_commands(url, std::env::vars_os()) {
        let mut tried: Vec<String> = Vec::new();
        for mut command in commands {
            tried.push(command.get_program().to_string_lossy().into_owned());
            if let Ok(mut child) = command.spawn() {
                let _ = std::thread::Builder::new().spawn(move || drop(child.wait()));
                return Ok(());
            }
        }
        return Err(format!(
            "could not start browser launcher (tried {})",
            tried.join(", ")
        ));
    }
    open::that_detached(url).map_err(|error| format!("could not open browser: {error}"))
}

/// Open the serve URL in the host's browser: the platform opener.
#[cfg(not(target_os = "linux"))]
fn open_browser(url: &str) -> Result<(), String> {
    open::that_detached(url).map_err(|error| format!("could not open browser: {error}"))
}

#[cfg(all(test, target_os = "linux"))]
mod serve_browser_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;

    fn browser_fixture() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let mount = temp.path().join("mount");
        let bundled_bin = mount.join("usr/bin");
        let host_bin = temp.path().join("host bin");
        std::fs::create_dir_all(&bundled_bin).unwrap();
        std::fs::create_dir_all(&host_bin).unwrap();
        (temp, bundled_bin, host_bin)
    }

    fn write_launcher(directory: &std::path::Path, name: &str, script: &str) {
        let path = directory.join(name);
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn appimage_parent(
        mount: &std::path::Path,
        bundled_bin: &std::path::Path,
        host_bin: &std::path::Path,
    ) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
        use std::ffi::OsString;
        // Reduced from the O*10 E / O*10 H X*10 E blocks the terminal scrub
        // pins in platform.rs (`a_host_command_gets_the_terminal_scrub`,
        // `a_host_command_scrubs_both_apprun_library_shapes`): one mount
        // entry plus a trailing empty entry exercises the same rules here.
        let mut parent: Vec<(OsString, OsString)> = Vec::new();
        parent.push(("APPDIR".into(), mount.as_os_str().to_os_string()));
        parent.push((
            "APPIMAGE".into(),
            mount.with_file_name("Chan.AppImage").into_os_string(),
        ));
        parent.push((
            "PATH".into(),
            std::env::join_paths([bundled_bin, host_bin]).unwrap(),
        ));
        parent.push(("PYTHONHOME".into(), mount.join("usr").into_os_string()));
        parent.push((
            "LD_LIBRARY_PATH".into(),
            format!("{}/usr/lib:", mount.display()).into(),
        ));
        parent.push(("GDK_BACKEND".into(), "x11".into()));
        parent.push((
            "GTK_THEME".into(),
            mount.join("usr/share/themes/Bundle").into_os_string(),
        ));
        parent
    }

    fn own_pgid() -> String {
        let stat = std::fs::read_to_string("/proc/self/stat").expect("read the test process stat");
        let (_, fields) = stat.rsplit_once(") ").expect("stat command field closes");
        let group = fields
            .split_whitespace()
            .nth(2)
            .expect("stat process group");
        assert!(group.parse::<u32>().expect("numeric process group") > 0);
        group.to_string()
    }

    /// Spawn the first candidate that starts, as the serve site does.
    fn spawn_first_available(commands: Vec<std::process::Command>) -> Option<std::process::Output> {
        for mut command in commands {
            if let Ok(output) = command
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output()
            {
                return Some(output);
            }
        }
        None
    }

    #[test]
    fn serve_browser_command_uses_the_terminal_scrub() {
        let (_temp, bundled_bin, host_bin) = browser_fixture();
        let mount = bundled_bin
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        write_launcher(&bundled_bin, "xdg-open", "#!/bin/sh\nexit 91\n");
        write_launcher(
            &host_bin,
            "xdg-open",
            "#!/bin/sh\n[ \"$#\" = 1 ] || exit 92\n[ -z \"${APPDIR+x}${APPIMAGE+x}${PYTHONHOME+x}${LD_LIBRARY_PATH+x}${GDK_BACKEND+x}${GTK_THEME+x}\" ] || exit 93\ntarget=$1;read -r line </proc/self/stat;line=${line#*) };set -- $line\nprintf '%s pgid=%s' \"$target\" \"$3\"\n",
        );
        let url = "https://example.com/path?q=a%20b&other=x#part";
        let parent = appimage_parent(&mount, &bundled_bin, &host_bin);
        let commands =
            appimage_browser_commands(url, parent).expect("AppImage parent yields commands");
        assert_eq!(
            commands
                .first()
                .expect("at least one candidate")
                .get_program(),
            std::ffi::OsStr::new("xdg-open")
        );
        let output = spawn_first_available(commands).expect("a launcher starts");
        assert!(output.status.success(), "{output:?}");
        let printed = String::from_utf8_lossy(&output.stdout);
        let (echoed, pgid) = printed
            .rsplit_once(" pgid=")
            .expect("stand-in prints its process group");
        assert_eq!(echoed, url);
        assert_ne!(
            pgid.trim(),
            own_pgid(),
            "launcher left the test's process group"
        );
        assert!(output.stderr.is_empty());
    }

    #[test]
    fn serve_browser_falls_back_past_a_missing_launcher() {
        let (_temp, bundled_bin, host_bin) = browser_fixture();
        let mount = bundled_bin
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        write_launcher(&bundled_bin, "xdg-open", "#!/bin/sh\nexit 91\n");
        write_launcher(
            &host_bin,
            "gio",
            "#!/bin/sh\nprintf 'gio-open %s %s' \"$1\" \"$2\"\n",
        );
        let url = "https://example.com/";
        let parent = appimage_parent(&mount, &bundled_bin, &host_bin);
        let commands =
            appimage_browser_commands(url, parent).expect("AppImage parent yields commands");
        assert!(commands
            .iter()
            .any(|command| { command.get_program() == std::ffi::OsStr::new("gio") }));
        let output = spawn_first_available(commands).expect("a fallback starts");
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, format!("gio-open open {url}").into_bytes());
    }

    #[test]
    fn serve_browser_is_absent_off_an_appimage() {
        let parent: Vec<(std::ffi::OsString, std::ffi::OsString)> =
            vec![("PATH".into(), "/usr/bin:/bin".into())];
        let url = "https://example.com/";
        assert!(appimage_browser_commands(url, parent).is_none());
    }
}

/// Bundle returned by [`build_tenant_app`]: the prefixed axum app plus the
/// pieces `serve()` needs out-of-band (token for the launch URL,
/// last_activity for the idle watcher). The watch handle and
/// indexer live inside the router's state, so dropping the router
/// drops them; callers do not need to keep a separate handle.
struct AppArtifacts {
    app: Router,
    token: Option<String>,
    last_activity: Arc<AtomicU64>,
    /// Live workspace cell so the serve loop can cancel the current
    /// indexer on shutdown without keeping stale indexer handles
    /// alive across storage reset or metadata import swaps.
    workspace_cell: Arc<crate::state::WorkspaceCellLock>,
    /// Bounded owner for the terminal/session/document/scene background
    /// tasks. Hosted and standalone teardown both await it before the
    /// workspace cell and route state can drop.
    tasks: chan_library::TenantTaskOwner,
    /// The bulk transfer lane's lifecycle owner, held here so the lane
    /// outlives every route that can submit to it. `AppState` deliberately
    /// carries only a tenant handle, so this is the only thing keeping the
    /// workers alive; dropping the last one shuts the lane down and joins
    /// them.
    bulk_transfer: Arc<crate::bulk_transfer::BulkTransferLane>,
    /// The URL prefix injected into the SPA shell as
    /// `<meta name="chan-prefix">`. Immutable, set from `ServeConfig::prefix`
    /// at construction: a devserver tenant serves at its public slug even
    /// when a tunnel connects. Shared with `AppState::prefix` and with
    /// `TenantArtifacts::prefix` when a host mounts the tenant.
    prefix: Arc<str>,
    /// MCP socket bridge handle. Held here (not on AppState) so the
    /// accept-loop closures don't have to keep the AppState alive
    /// past serve() unwind. Drop = abort accept loop + unlink socket.
    /// `None` when the bridge failed to bind (best-effort: agents
    /// fall back to v1 black-box mode).
    mcp_bridge: Option<mcp_bridge::BridgeHandle>,
    /// First-party control socket for local CLI helpers. Held for
    /// the same lifetime as the MCP bridge.
    control_socket: Option<control_socket::ControlHandle>,
    /// Live PTY registry handle. The router's state owns it too; this
    /// copy lets a host (chan-desktop's embedded server) answer
    /// "does window X still have shells?" without going through HTTP
    /// (see `WorkspaceHost::tenant_has_window_sessions`).
    terminal_sessions: Arc<TerminalRegistry>,
    /// The router's state, the same `Arc` the router serves from.
    state: Arc<AppState>,
    /// Shutdown signal sender. Fed by SIGINT/SIGTERM and (optionally)
    /// the idle-timeout watcher. Receivers live on `AppState` and in
    /// `serve()` for the runloop select.
    shutdown_tx: Arc<watch::Sender<bool>>,
}

/// Fan one `ProgressEvent` out to several sinks. Used by [`build_tenant_app`]
/// to tee the indexer's progress to both the WebSocket broadcast (the
/// web UI's indexer pill) and stderr (so a foreground `chan serve` on
/// a large tree isn't silent).
struct TeeProgress(Vec<Arc<dyn ProgressCallback>>);

impl ProgressCallback for TeeProgress {
    fn on_progress(&self, event: ProgressEvent) {
        for sink in &self.0 {
            sink.on_progress(event.clone());
        }
    }
}

/// Don't surface a single stderr line until the initial build has been
/// running this long: a small or already-warm workspace indexes in a
/// blink and should stay silent. Only a genuinely long build (the
/// large-tree case) crosses this threshold and starts streaming.
const STDERR_PROGRESS_MIN_ELAPSED: Duration = Duration::from_millis(800);
/// Minimum spacing between stderr progress lines once they start, so a
/// fast index loop emits a readable trickle rather than a flood.
const STDERR_PROGRESS_INTERVAL: Duration = Duration::from_millis(750);

/// Concise indexing progress on stderr for a cold-start `chan serve`.
/// The launch URL is printed immediately (the server is usable at
/// once); these lines stream underneath it so the user can see what
/// chan is doing on a large tree. Self-gates on elapsed time so fast
/// builds print nothing, and throttles once active.
struct StderrIndexProgress {
    verbose: bool,
    started: Instant,
    last_emit: Mutex<Option<Instant>>,
}

impl ProgressCallback for StderrIndexProgress {
    fn on_progress(&self, event: ProgressEvent) {
        let now = Instant::now();
        if now.duration_since(self.started) < STDERR_PROGRESS_MIN_ELAPSED {
            return;
        }
        {
            let mut last = self.last_emit.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(prev) = *last {
                if now.duration_since(prev) < STDERR_PROGRESS_INTERVAL {
                    return;
                }
            }
            *last = Some(now);
        }
        eprintln!("{}", format_index_progress(&event, self.verbose));
    }
}

/// One concise stderr line for an indexing `ProgressEvent`. Phase +
/// counts (+ percent / ETA when known); `--verbose` appends the
/// current item label.
fn format_index_progress(event: &ProgressEvent, verbose: bool) -> String {
    let pct = match event.current.saturating_mul(100).checked_div(event.total) {
        Some(p) => format!(" ({p}%)"),
        None => String::new(),
    };
    let mut line = match event.stage {
        ProgressStage::GraphRebuild => {
            format!(
                "chan: building graph {}/{}{pct}",
                event.current, event.total
            )
        }
        ProgressStage::IndexFile => {
            format!(
                "chan: indexing {}/{} files{pct}",
                event.current, event.total
            )
        }
        ProgressStage::EmbedBatch => format!("chan: embedding ({} chunks)", event.current),
        ProgressStage::ModelLoad => "chan: loading embedding model".to_string(),
        ProgressStage::Heartbeat => {
            format!("chan: {}", event.label.as_deref().unwrap_or("indexing"))
        }
        ProgressStage::RenameRewrite => {
            format!("chan: rewriting links {}/{}", event.current, event.total)
        }
        ProgressStage::Import => format!("chan: importing {}/{}", event.current, event.total),
        ProgressStage::Reset => {
            format!("chan: resetting {}", event.label.as_deref().unwrap_or(""))
        }
    };
    if let Some(secs) = event.eta_secs {
        line.push_str(&format!(", ~{secs}s left"));
    }
    if verbose {
        if let Some(label) = &event.label {
            line.push_str("  ");
            line.push_str(label);
        }
    }
    line
}

/// Prime shell-profile discovery on a blocking task at server-build time so command discovery cannot block an async request worker. Also prime the default-shell cache on Windows, where resolution may spawn a process. Shell-profile priming is scheduled on every platform.
fn prime_terminal_shell() {
    // Detached on purpose: the blocking prime runs to completion on the
    // blocking pool regardless of the dropped handle (spawn_blocking is not
    // cancellable), and we never need its result -- the warm cache is read
    // later through the `OnceLock`. `drop` rather than `let _` keeps clippy's
    // `let_underscore_future` happy.

    // Shell-profile discovery shells out to `where`/`reg`/`git` on Windows and
    // is empty elsewhere, so the block-the-tokio-worker hazard is Windows-only
    // -- but the prime stays unconditional: the cost off Windows is one
    // immediately-returning task, and a platform gate here would be a second
    // place to keep in step with `shell_profiles::discover`.
    drop(tokio::task::spawn_blocking(
        crate::terminal_sessions::shell_profiles::prime_shell_profiles,
    ));
    #[cfg(windows)]
    {
        drop(tokio::task::spawn_blocking(
            crate::terminal_sessions::prime_windows_shell,
        ));
    }
}

/// Bind the tenant's control socket: a path stable across server restarts
/// (with the no-clobber takeover) when the host installed a control identity
/// (the devserver), else the pid-scoped fresh-per-process path. A bind
/// failure supplies its diagnostic to new shells instead of a socket path,
/// without failing the tenant.
fn start_control_socket(
    control_identity: Option<&str>,
    prefix: &str,
    ctx: control_socket::ControlSocketCtx,
) -> (ControlSocketEnv, Option<control_socket::ControlHandle>) {
    let (path, bound) = match control_identity {
        Some(identity) => {
            let path = control_socket::stable_socket_path(identity, prefix);
            let bound = control_socket::start_stable(path.clone(), ctx);
            (path, bound)
        }
        None => {
            let path = control_socket::pick_socket_path();
            let bound = control_socket::start(path.clone(), ctx);
            (path, bound)
        }
    };
    match bound {
        Ok(handle) => {
            if handle.socket_path().to_str().is_none() {
                tracing::warn!(
                    "control socket bound at {:?}, which is not UTF-8 and cannot be exported; \
                     this tenant's terminals get no CHAN_CONTROL_SOCKET; cs cannot reach this server",
                    handle.socket_path(),
                );
            }
            (
                ControlSocketEnv::Bound(handle.socket_path().to_path_buf()),
                Some(handle),
            )
        }
        Err(e) => {
            let detail = format!(
                "control socket bind failed at {}{}: {e}",
                path.display(),
                control_socket::socket_path_length_hint(&path, &e),
            );
            tracing::warn!(
                "{detail}; this tenant's terminals get no \
                 CHAN_CONTROL_SOCKET; cs cannot reach this server"
            );
            (ControlSocketEnv::Failed(detail), None)
        }
    }
}

/// Tenant-specific capabilities and their backing stores.
enum TenantKind {
    Workspace {
        workspace: Arc<Workspace>,
        extension_catalog: Arc<extensions::ExtensionCatalog>,
    },
    /// The workspace-less tenant behind standalone terminal windows: the
    /// library's shared terminal tenant (the desktop mounts it at
    /// `/terminal`, the devserver at `/api/terminal`), whose windows load the
    /// SPA in `?kind=terminal` mode, and the desktop's control terminals. It
    /// omits the watcher, indexer and MCP bridge, since there is no workspace
    /// to watch, index or expose, and its PTYs start in the tenant root
    /// (`cwd`, else the user's home directory) rather than a workspace root.
    /// The slim router mounts no
    /// workspace-content route, so a workspace-only request (`/api/graph`,
    /// `/api/index/status`, ...) 404s instead of reaching the empty
    /// `workspace_cell`. It still binds a control socket so `cs` works inside
    /// its terminals: terminal, pane, survey and window commands run, and
    /// workspace commands refuse with the standalone-terminal message.
    /// `session_dir` is the durable layout store of a shared terminal, which
    /// is also what lets it serve Files where the platform supports the
    /// surface and its construction succeeds; `None` keeps layouts in memory
    /// and serves terminals only. `cwd` is where the PTYs start (a
    /// default-terminal launch's `--dir`); `None` is the home directory.
    /// `token_file` persists the tenant's bearer across restarts, as a
    /// workspace's token directory does; `None` mints one per build.
    Terminal {
        session_dir: Option<PathBuf>,
        drafts_store_root: Option<PathBuf>,
        cwd: Option<PathBuf>,
        token_file: Option<PathBuf>,
    },
}

/// Inputs shared by workspace and terminal tenant construction. Named fields
/// distinguish the host handles and optional control identity at call sites.
struct TenantBuild {
    client_sessions: Arc<chan_library::client_sessions::ClientSessions>,
    library: Library,
    tenant: TenantKind,
    desktop: crate::desktop_window_ops::DesktopBridge,
    unserve: chan_library::UnserveMode,
    control_identity: Option<String>,
    /// The process lane this tenant admits bulk transfers against. Passed in
    /// rather than created here so every tenant in a hosted process shares one
    /// allocation and one bound.
    bulk_transfer: Arc<crate::bulk_transfer::BulkTransferLane>,
}

#[cfg(test)]
async fn build_app(
    library: Library,
    workspace: Arc<Workspace>,
    config: &ServeConfig,
    desktop: crate::desktop_window_ops::DesktopBridge,
    unserve: chan_library::UnserveMode,
    control_identity: Option<String>,
) -> Result<AppArtifacts, Error> {
    build_tenant_app(
        TenantBuild {
            library,
            tenant: TenantKind::Workspace {
                workspace,
                extension_catalog: extensions::empty_catalog(),
            },
            desktop,
            unserve,
            control_identity,
            bulk_transfer: crate::bulk_transfer::BulkTransferLane::new(),
            client_sessions: chan_library::client_sessions::ClientSessions::new(),
        },
        config,
    )
    .await
}

fn load_editor_prefs() -> EditorPrefs {
    EditorPrefs::load().unwrap_or_else(|e| {
        tracing::warn!("malformed editor preferences, falling back to defaults: {e}");
        EditorPrefs::default()
    })
}

/// Build the tenant's state, owned tasks, local sockets and prefixed router.
/// Workspace tenants own indexing and editor authorities; terminal tenants
/// serve the standalone terminal and optional Files surface. Shared by
/// `serve()` and the `RouteLayer` tenant builder, through which the devserver
/// and chan-desktop mount their tenants, so every path serves byte-identical
/// request handling.
async fn build_tenant_app(build: TenantBuild, config: &ServeConfig) -> Result<AppArtifacts, Error> {
    let TenantBuild {
        client_sessions,
        library,
        tenant,
        desktop,
        unserve,
        control_identity,
        bulk_transfer,
    } = build;
    let token = if config.no_token {
        None
    } else {
        Some(match &tenant {
            TenantKind::Workspace { workspace, .. } => load_or_create_token(workspace.paths())?,
            // The devserver mounts this tenant before it serves anything, so
            // a token file it cannot use must not fail the start: the tenant
            // then serves a token that ends with this process, as one without
            // a file does.
            TenantKind::Terminal {
                token_file: Some(path),
                ..
            } => load_or_create_token_at(path).unwrap_or_else(|error| {
                tracing::warn!(
                    path = %path.display(),
                    %error,
                    "terminal tenant token file unusable; serving a token that ends with this process"
                );
                random_token()
            }),
            TenantKind::Terminal {
                token_file: None, ..
            } => random_token(),
        })
    };

    // Seed the per-machine model cache from the embedded bundle when this
    // build ships one (`--features embed-model`). Cheap on every launch:
    // skipped once the default model is laid out at the target. Default
    // builds compile it out and rely on the chan-workspace runtime resolver
    // and the model download flow instead. Workspace tenants only: the model
    // backs the search index, and a terminal spawns no indexer.
    #[cfg(feature = "embed-model")]
    if matches!(tenant, TenantKind::Workspace { .. }) {
        embed_seed::seed_models_from_bundle();
    }

    // The indexer consumes the server's resource profile at boot.
    let server_config = ServerConfig::load().unwrap_or_else(|e| {
        tracing::warn!("malformed server config, falling back to defaults: {e}");
        ServerConfig::default()
    });
    // Install any per-agent submit-chord overrides from `submit.toml` in the
    // chan home (`$CHAN_HOME`, default `~/.chan`) into chan-shell, so a client
    // changing its submit behavior is a config edit, not a rebuild. A missing
    // or malformed file installs nothing, so the overrides already installed
    // in this process stand (the built-in defaults until a build installs some);
    // `CHAN_SUBMIT_<AGENT>` still wins at chord-application time.
    // Workspace-independent, so both kinds install it.
    submit_config::install();
    // Editor preferences (theme, fonts, pane widths, line spacing, date
    // format) join `ServerConfig` in the unified view over `/api/workspace`
    // and `/api/config`, and the terminal router mounts `/api/config` too, so
    // both kinds load them with the same fall-back policy. Workspace
    // preferences load after indexer startup; terminals load them before
    // constructing their event channels and standalone file surface.
    let terminal_prefs = matches!(tenant, TenantKind::Terminal { .. }).then(load_editor_prefs);

    // Unified event stream: every /ws subscriber gets watcher and
    // progress events from the same channel. Producers serialize to
    // JSON strings (with a `type` field as the discriminator); the WS
    // pump just forwards strings as text frames. Buffer of 256 is
    // enough headroom for typical bursts (mass rename, reindex
    // progress); slow subscribers see Lagged and skip ahead rather
    // than blocking the sender.
    let (events_tx, _) = broadcast::channel::<String>(256);
    // Indexer feed: raw WatchEvent for the background indexer
    // task. Larger buffer than the JSON channel because the
    // indexer's debounce loop drains every 200ms; bursts during
    // git pull / mass rsync land here without lagging. A terminal tenant
    // wires no producer to it; the feed exists so `AppState` keeps one shape
    // for both kinds.
    let (index_events_tx, _) = broadcast::channel::<WatchEvent>(1024);
    // Shared dedupe queue: server writes note their path here, the
    // watcher bridge consults it before forwarding so save->reload
    // echoes don't fire spurious external-edit prompts in the
    // editor. Indexer is NOT subject to this gate; in-app saves
    // must reindex.
    let self_writes = Arc::new(SelfWrites::new());
    // The scoped pub/sub registry is created here so the watcher
    // bridge can route scoped `fs` frames into it; the same
    // Arc is stored on AppState for the /ws handler and survives a
    // storage reset (the rebuilt bridge re-references it).
    let scope_registry = Arc::new(bus::ScopeRegistry::new());
    let workspace_setup = if let TenantKind::Workspace { workspace, .. } = &tenant {
        let search_aggression = server_config.effective_search_aggression(config.search_aggression);
        // Detect a cold (empty) index before the potentially slow pre-URL work
        // (the watcher registration on a large tree). On a cold start, print one
        // heads-up line here so a foreground `chan serve` on a large tree shows a
        // sign of life instead of a silent gap before the URL. A warm restart
        // leaves the index non-empty and stays quiet. The same flag gates the
        // stderr progress tee below.
        let cold_index = workspace.num_indexed().map(|n| n == 0).unwrap_or(false);
        if cold_index {
            eprintln!(
                "chan: first run on this workspace; the search index builds in the \
                     background after the URL below, so the editor and terminal are \
                     usable right away even on a large tree."
            );
        }
        // The watch bridge fans filesystem events onto the /ws broadcast and the
        // indexer feed. Registering the watcher is the one repo-size-scaling step on
        // the boot path: `notify`'s recursive registration walks the whole tree, and
        // on Linux inotify has no native recursive watch, so it installs one watch
        // per directory. The report's content scan, the larger cost, stays off this
        // path (it runs lazily on the first report query). Registration runs just
        // below, after the cell exists.
        let bridge = make_watch_bridge(
            &events_tx,
            &index_events_tx,
            &self_writes,
            &scope_registry,
            workspace.root().to_path_buf(),
        );
        let workspace_root = workspace.root().to_path_buf();
        // Background indexer: subscribes to index_events_tx, runs the
        // initial build if the index is empty, debounces incremental
        // reindexes 1s per path. Lives for the server's lifetime.
        // Progress fan-out: every `Workspace::reindex_with` tick (per-file
        // index, graph rebuild, embed batch) lands on the same /ws
        // stream as watch + LLM frames, with `type: "progress"`. The
        // status bar in the web app subscribes to drive the live
        // indexer pill. On a cold start we also tee that progress to stderr
        // so the background build isn't silent in the terminal.
        let broadcast_sink = make_progress_broadcast(&events_tx);
        let progress_sink: Arc<dyn ProgressCallback> = if cold_index {
            Arc::new(TeeProgress(vec![
                broadcast_sink,
                Arc::new(StderrIndexProgress {
                    verbose: config.verbose,
                    started: Instant::now(),
                    last_emit: Mutex::new(None),
                }),
            ]))
        } else {
            broadcast_sink
        };
        let indexer = Arc::new(indexer::Indexer::spawn(
            workspace.clone(),
            index_events_tx.subscribe(),
            true,
            search_aggression,
            progress_sink,
            events_tx.clone(),
        ));
        Some((workspace.clone(), workspace_root, bridge, indexer))
    } else {
        None
    };
    let editor_prefs = terminal_prefs.unwrap_or_else(load_editor_prefs);
    // Files belongs only to a durable shared terminal tenant. Capability
    // advertisement follows successful construction, including on platforms
    // where the file surface cannot be served.
    let standalone_files = match &tenant {
        TenantKind::Terminal {
            session_dir: Some(_),
            drafts_store_root,
            ..
        } => construct_standalone_files(&library, &scope_registry, drafts_store_root.as_deref()),
        _ => None,
    };
    let last_activity = Arc::new(AtomicU64::new(now_unix_secs()));
    let prefix: Arc<str> = config.prefix.as_str().into();
    // Shutdown channel: sender lives in artifacts so the serve loop
    // can fire it from SIGINT and the idle watcher; receivers live on
    // AppState (for ws_pump et al) and in serve() itself for the
    // graceful-shutdown select.
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let shutdown_tx = Arc::new(shutdown_tx);

    let (workspace_root, workspace_cell, mcp_socket_path, mcp_bridge) =
        if let Some((workspace, workspace_root, bridge, indexer)) = workspace_setup {
            // Try to bring up the MCP socket bridge before building
            // AppState, so the resolved socket path (or `None` on failure)
            // is part of the immutable state every handler observes.
            let socket_path = mcp_bridge::pick_socket_path();
            // Clone the workspace handle for the watcher registration before the cell
            // takes ownership of the original below.
            let watch_workspace = workspace.clone();
            let state_for_bridge: Arc<crate::state::WorkspaceCellLock> =
                Arc::new(tokio::sync::RwLock::new(Some(WorkspaceCell {
                    workspace,
                    // Filled by the registration step immediately below.
                    watch_handle: None,
                    indexer,
                })));
            // Register the filesystem watcher on the blocking pool and await it, so the
            // cell carries a live handle before this function returns and no detached
            // task is left holding a strong workspace handle (and its writer flock)
            // across a later close. This step is the notify registration only: the
            // report's content scan is lazy (first report query), so the awaited work
            // is bounded by `notify`'s recursive directory registration. A registration
            // failure (most often the Linux inotify watch limit,
            // fs.inotify.max_user_watches) leaves the watcher absent and external edits
            // reconcile on demand, rather than failing the boot.
            let watch_cell = state_for_bridge.clone();
            // Boot-timing anchor: on Linux this recursive registration installs one
            // inotify watch per directory, so it is the step most sensitive to tree
            // size.
            let watch_t0 = Instant::now();
            match tokio::task::spawn_blocking(move || watch_workspace.watch(bridge)).await {
                Ok(Ok(handle)) => {
                    tracing::debug!(
                        t_watch_registered_ms = watch_t0.elapsed().as_millis() as u64,
                        "boot: filesystem watcher registered"
                    );
                    if let Some(cell) = watch_cell.write().await.as_mut() {
                        cell.watch_handle = Some(handle);
                    }
                }
                Ok(Err(e)) => {
                    tracing::warn!("filesystem watcher registration failed: {e}");
                    eprintln!(
                        "NOTE: live file-watching is unavailable ({e}); external edits \
                         reconcile on demand. On Linux, raise fs.inotify.max_user_watches \
                         to re-enable it."
                    );
                }
                Err(join_err) => {
                    tracing::warn!("filesystem watcher registration task panicked: {join_err}");
                }
            }
            let bridge_workspace_cell = state_for_bridge.clone();
            // A tool waits for a cell a reset or an import holds, in async
            // code, before its body takes a thread of the blocking pool.
            let bridge = mcp_bridge::start(socket_path.clone(), move || {
                let cell = Arc::clone(&bridge_workspace_cell);
                async move {
                    let cell = cell.read().await;
                    let Some(cell) = cell.as_ref() else {
                        tracing::warn!(
                            "mcp bridge cannot snapshot workspace: workspace_cell missing"
                        );
                        return None;
                    };
                    Some(cell.workspace.clone())
                }
            });
            let (mcp_socket_path, mcp_bridge) = match bridge {
                Ok(handle) => {
                    if handle.socket_path().to_str().is_none() {
                        tracing::warn!(
                            "mcp bridge bound at {:?}, which is not UTF-8 and cannot be exported; \
                         opted-in terminals get no CHAN_MCP_* descriptor; tools cannot discover \
                         this workspace's MCP endpoint through it",
                            handle.socket_path(),
                        );
                    }
                    (Some(handle.socket_path().to_path_buf()), Some(handle))
                }
                Err(e) => {
                    tracing::warn!("mcp bridge bind failed at {}: {e}", socket_path.display());
                    (None, None)
                }
            };
            (
                workspace_root,
                state_for_bridge,
                mcp_socket_path,
                mcp_bridge,
            )
        } else {
            // Standalone terminals start in the tenant root (the mount's cwd,
            // else the user's home directory) and expose no workspace or MCP
            // bridge. The empty cell makes `try_workspace` report `Missing` on
            // any path that reaches it; the control socket refuses workspace
            // commands before that, by tenant kind.
            (
                chan_library::terminal_tenant_root(match &tenant {
                    TenantKind::Terminal { cwd, .. } => cwd.as_deref(),
                    TenantKind::Workspace { .. } => None,
                }),
                Arc::new(tokio::sync::RwLock::new(None)),
                None,
                None,
            )
        };
    // The terminal registry is built below (it needs the resolved control
    // socket path for $CHAN_CONTROL_SOCKET), so the control socket gets an
    // empty cell now and we fill it once the registry exists. Category-2
    // control requests (cs term write / list) read it.
    let terminal_registry_cell: control_socket::TerminalRegistryCell =
        Arc::new(std::sync::OnceLock::new());
    // Survey bus: shared between the control socket (the blocked
    // `cs terminal survey` side) and AppState (the SPA reply route's
    // `complete_survey` side). Created before the control socket so the
    // accept loop can park surveys, and cloned onto AppState below.
    let survey_bus = Arc::new(survey::SurveyBus::new());
    // Window bus: same shape as the survey bus, for the blocked `cs pane`
    // layout query. The control socket parks the query oneshot; the SPA's
    // `POST /api/window/reply` route completes it through AppState below.
    let window_bus = Arc::new(crate::window_bus::WindowBus::new());
    // Handover bus: same shape again, for the blocked `cs session handover`.
    // The requester parks a oneshot here; the leader's answer (the SPA's
    // `POST /api/session/handover/reply` or its own CLI) completes it.
    let handover_bus = Arc::new(handover_bus::HandoverBus::new());
    // Shared by the `/ws` route (presence updates) and the host's window-set
    // assembly (cloned onto AppState below).
    let window_presence = Arc::new(window_presence::WindowPresence::new());
    // Per-window in-flight transfer count; shared with the host's close guard
    // the same way as presence (cloned into TenantArtifacts off AppState below).
    let window_transfers = Arc::new(window_transfers::WindowTransfers::new());
    // The leader/followers session for this tenant; the `/ws` pump joins it per
    // socket and the reaper below ages out disconnected participants.
    let client_sessions = client_sessions.tenant(
        &config.prefix,
        match tenant {
            TenantKind::Workspace { .. } => "workspace",
            TenantKind::Terminal { .. } => "terminal",
        },
    );
    let session_registry = Arc::new(session_presence::SessionRegistry::new());
    let session_reaper = session_roster::spawn_session_reaper(
        session_registry.clone(),
        events_tx.clone(),
        shutdown_rx.clone(),
    );
    // A standalone workspace unserves by exiting the process (its shutdown
    // signal); a hosted tenant asks the host to unmount the workspace tenant
    // serving the named root. A terminal has no workspace to unserve, so a
    // standalone terminal refuses, while a hosted terminal still carries the
    // host handle so a close that lands on its socket can unmount the right
    // workspace tenant by root.
    // The tenant's stop, shared by its task owner, its editor sockets, its
    // flushers' close and a standalone serve's close, which marks it a close.
    let tenant_stop = Arc::new(chan_library::TenantStop::default());
    let unserve_scope = match unserve {
        chan_library::UnserveMode::Standalone if matches!(tenant, TenantKind::Workspace { .. }) => {
            chan_library::UnserveScope::Standalone {
                root: workspace_root.clone(),
                shutdown_tx: shutdown_tx.clone(),
                editors: Arc::new(chan_library::StandaloneEditors::with_stop(Arc::clone(
                    &tenant_stop,
                ))),
            }
        }
        chan_library::UnserveMode::Host(weak) => chan_library::UnserveScope::Host(weak),
        chan_library::UnserveMode::Standalone | chan_library::UnserveMode::Unsupported => {
            chan_library::UnserveScope::Unsupported
        }
    };
    let (control_socket_env, control_socket) = start_control_socket(
        control_identity.as_deref(),
        &config.prefix,
        control_socket::ControlSocketCtx {
            library_id: control_identity.clone(),
            workspace_cell: workspace_cell.clone(),
            events_tx: events_tx.clone(),
            self_writes: self_writes.clone(),
            terminal_registry: terminal_registry_cell.clone(),
            survey_bus: survey_bus.clone(),
            window_bus: window_bus.clone(),
            session_registry: session_registry.clone(),
            client_sessions: client_sessions.clone(),
            handover_bus: handover_bus.clone(),
            desktop: desktop.clone(),
            tenant: match &tenant {
                TenantKind::Workspace { .. } => control_socket::ControlTenant::Workspace,
                TenantKind::Terminal { .. } => control_socket::ControlTenant::TerminalOnly,
            },
            unserve: unserve_scope.clone(),
            standalone_files: standalone_files.clone(),
            tunnel_max_live: server_config.tunnel.max_live(),
        },
    );
    prime_terminal_shell();
    let terminal_sessions = Arc::new(TerminalRegistry::new(TerminalRegistryConfig {
        workspace_root: workspace_root.clone(),
        mcp_socket_path: mcp_socket_path.clone(),
        control_socket: control_socket_env,
        terminal: server_config.terminal.clone(),
    }));
    if let Some(library_id) = control_identity {
        terminal_sessions.install_library_id(library_id);
    }
    // The roster says whether a page holds each session's window, read from
    // the presence the `/ws` route registers into, and is pushed again when a
    // window that holds a session connects or disconnects.
    terminal_sessions.install_window_presence(window_presence.clone());
    if matches!(tenant, TenantKind::Terminal { .. }) {
        // A terminal-only tenant is long-lived but has neither the workspace
        // settings route nor its config-change push path. Pull the user's
        // declared profiles at each PTY spawn instead. Without it this tenant
        // spawns from the boot-time snapshot while `GET /api/terminal/shells`
        // answers from the live config, so the picker offers a profile that
        // clicking it does not open. `ServerConfig::load` reads the same
        // `config::default_path()` that the workspace PATCH persists through
        // `ServerConfig::save`; that path has one authority,
        // `chan_workspace::paths::config_dir()`, including its CHAN_HOME override.
        // A malformed or unreadable store returns None, so the registry keeps its
        // last good value and creation stays available (possibly stale until the
        // store becomes readable again).
        terminal_sessions.install_terminal_profiles_resolver(TerminalProfilesResolver::new(|| {
            ServerConfig::load()
                .ok()
                .map(|config| TerminalProfilePrefs {
                    profiles: config.terminal.profiles,
                    default_profile: config.terminal.default_profile,
                })
        }));
    }
    // Hand the live registry to the control socket so cs term write / list
    // can resolve sessions. Set-once; ignore a second set (never happens).
    let _ = terminal_registry_cell.set(terminal_sessions.clone());
    let session_dir = match &tenant {
        TenantKind::Workspace { .. } => None,
        TenantKind::Terminal { session_dir, .. } => session_dir.clone(),
    };
    // A durable layout store (the launcher's devserver terminal session dir)
    // means this tenant's window layouts live in `terminal_blob`. Wire the blob
    // reaper so an EXPLICIT window discard (cs window rm / a watcher reconcile)
    // drops the window's saved layout too -- the host's reap can't reach this
    // chan-server store directly. Ephemeral / control tenants (`None`) leave it
    // unset; their layout is in-memory and dies with the process.
    if let Some(dir) = session_dir.clone() {
        terminal_sessions.install_blob_reaper(terminal_sessions::BlobReaper::new(
            move |window_id: &str| {
                // A discard is authoritative for the id whichever standalone
                // namespace stored it, so delete defensively from both the
                // ordinary Terminal store and its Files child.
                let _ = crate::terminal_blob::delete(&dir, window_id);
                let _ =
                    crate::terminal_blob::delete(&crate::terminal_blob::files_dir(&dir), window_id);
            },
        ));
    }
    let terminal_sessions_handle = terminal_sessions.clone();
    let terminal_pruner = terminal_sessions.clone().spawn_pruner(shutdown_rx.clone());
    // Drain the per-session `cs terminal write` queues (deliver each next
    // poke when its agent goes idle). Sibling of the pruner.
    let terminal_drainer = terminal_sessions.clone().spawn_drainer(shutdown_rx.clone());
    let terminal_program_sampler = terminal_sessions
        .clone()
        .spawn_program_sampler(shutdown_rx.clone());
    // Push cross-window roster snapshots onto `/ws` on every session change
    // and every presence change of a window that holds a session.
    let terminal_roster_broadcaster = spawn_roster_broadcaster(
        terminal_sessions.clone(),
        events_tx.clone(),
        shutdown_rx.clone(),
    );

    // One lock per path, shared by both editor registries and the files
    // route's disk path.
    let path_locks = Arc::new(path_locks::PathLocks::default());
    let state = Arc::new(AppState {
        // The host's live registry handle, shared by every tenant: a terminal
        // has no workspace of its own, but `/api/config` still joins the
        // library's workspace list and transfer cap into the global view.
        library,
        workspace_root,
        unserve: unserve_scope,
        workspace_cell: workspace_cell.clone(),
        token: token.clone(),
        prefix: prefix.clone(),
        settings_disabled: config.settings_disabled,
        events_tx,
        index_events_tx,
        bulk_transfer: bulk_transfer
            .tenant()
            .with_stall_timeout(server_config.transfer.stall_timeout()),
        transfers: Arc::default(),
        server_config: Mutex::new(server_config),
        editor_prefs: Mutex::new(editor_prefs),
        config_revision: AtomicU64::new(1),
        config_write_serial: Mutex::new(()),
        self_writes,
        last_activity: last_activity.clone(),
        terminal_sessions,
        doc_sessions: Arc::new(doc_sessions::DocRegistry::with_path_locks(
            path_locks.clone(),
        )),
        scene_sessions: Arc::new(scene_sessions::SceneRegistry::with_path_locks(path_locks)),
        shutdown_rx,
        scope_registry,
        survey_bus,
        window_bus,
        handover_bus,
        ephemeral_sessions: Mutex::new(std::collections::HashMap::new()),
        ephemeral_files_sessions: Mutex::new(std::collections::HashMap::new()),
        terminal_session_dir: session_dir,
        window_presence,
        session_registry,
        client_sessions,
        pending_window_commands: Arc::new(Default::default()),
        window_transfers,
        window_titles: desktop.window_titles.clone(),
        instance_id: random_token(),
        standalone_files,
        tenant_stop: Arc::clone(&tenant_stop),
        editor_hold_in_flight: std::sync::atomic::AtomicBool::new(false),
        reopen_owed: std::sync::atomic::AtomicBool::new(false),
    });
    // A standalone serve's close holds this tenant's editors through the
    // cell, as a host's close holds them through the tenant's artifacts.
    if let chan_library::UnserveScope::Standalone { editors, .. } = &state.unserve {
        editors.install(Arc::new(CellHandle {
            cell: state.workspace_cell.clone(),
            state: Arc::downgrade(&state),
        }));
    }
    let mut task_handles = vec![
        terminal_pruner,
        terminal_drainer,
        terminal_program_sampler,
        terminal_roster_broadcaster,
        session_reaper,
    ];
    if matches!(tenant, TenantKind::Workspace { .. }) {
        // Every recovery record a previous process left becomes a session
        // (or a draft) before the tenant serves a request, so no path whose
        // text the file lacks reads as free.
        if let Ok(workspace) = state.try_workspace() {
            routes::load_editor_recoveries(&state, &workspace).await;
        }
        // The shutdown's first step, shared by both flushers: the records
        // of both kinds before either kind's files.
        let records_first = Arc::new(collab_sessions::RecordsFirst::new(
            state.doc_sessions.clone(),
            state.scene_sessions.clone(),
            Arc::clone(&tenant_stop),
        ));
        // Doc-session background tasks: the flusher debounces dirty
        // sessions to atomic CAS disk writes and runs the detach-grace
        // reaper; the reconciler folds raw watcher events back into live
        // sessions as synthetic `$disk` updates. Workspace apps only: the
        // terminal-only app has no workspace, no doc route, nothing to
        // flush.
        let doc_flusher = doc_sessions::spawn_flusher(
            state.doc_sessions.clone(),
            state.workspace_cell.clone(),
            state.self_writes.clone(),
            state.shutdown_rx.clone(),
            Some(Arc::clone(&records_first)),
        );
        let doc_reconciler = doc_sessions::spawn_reconciler(
            state.doc_sessions.clone(),
            state.workspace_cell.clone(),
            state.index_events_tx.subscribe(),
            state.shutdown_rx.clone(),
        );
        // Scene-session background tasks: the same flusher/reconciler shape
        // for the Excalidraw authority (element-level sessions instead of
        // update logs). Workspace apps only, like the doc tasks above.
        let scene_flusher = scene_sessions::spawn_flusher(
            state.scene_sessions.clone(),
            state.workspace_cell.clone(),
            state.self_writes.clone(),
            state.shutdown_rx.clone(),
            Some(records_first),
        );
        let scene_reconciler = scene_sessions::spawn_reconciler(
            state.scene_sessions.clone(),
            state.workspace_cell.clone(),
            state.index_events_tx.subscribe(),
            state.shutdown_rx.clone(),
        );
        task_handles.extend([doc_flusher, doc_reconciler, scene_flusher, scene_reconciler]);
    }
    // Nest under the prefix so `--prefix=/foo` makes every existing
    // route reachable at `/foo<route>` without changing any handler.
    // axum strips the prefix from the inner URI, so handlers continue
    // to see paths starting with `/api`, `/ws`, etc.
    let inner = match tenant {
        TenantKind::Workspace {
            extension_catalog, ..
        } => router_with_extensions(state.clone(), extension_catalog),
        TenantKind::Terminal { .. } => terminal_router(state.clone()),
    };
    let app = if config.prefix.is_empty() {
        inner
    } else {
        Router::new().nest(&config.prefix, inner)
    };
    let tasks =
        chan_library::TenantTaskOwner::with_stop(shutdown_tx.clone(), task_handles, tenant_stop);

    Ok(AppArtifacts {
        app,
        token,
        last_activity,
        workspace_cell,
        tasks,
        bulk_transfer,
        prefix,
        mcp_bridge,
        control_socket,
        terminal_sessions: terminal_sessions_handle,
        state,
        shutdown_tx,
    })
}

/// Whether this host platform can serve the standalone Files application:
/// POSIX with a canonical, UTF-8 `$HOME` directory. Construction is the real
/// gate: `construct_standalone_files` calls this and can still fail after it,
/// and every mint path reads the constructed state, so a `true` here is not a
/// promise.
fn standalone_files_supported() -> bool {
    #[cfg(not(unix))]
    {
        false
    }
    #[cfg(unix)]
    {
        let Some(home) = dirs::home_dir() else {
            return false;
        };
        let Ok(canon) = home.canonicalize() else {
            return false;
        };
        canon.is_absolute() && canon.to_str().is_some() && canon.is_dir()
    }
}

/// Construct the standalone Files bundle for a shared terminal tenant:
/// the `/`-rooted capability with canonical `$HOME` as the start
/// directory, the mutation-attribution bus, the scoped watch manager
/// producing this tenant's `fs` frames, and (when the embedder injected a
/// store root) the per-library draft store. `None` on unsupported
/// platforms or any construction failure; the tenant then serves
/// terminals only. A DRAFTS failure disables drafts alone, never Files.
fn construct_standalone_files(
    library: &Library,
    scope_registry: &Arc<bus::ScopeRegistry>,
    drafts_store_root: Option<&std::path::Path>,
) -> Option<Arc<crate::state::StandaloneFilesState>> {
    if !standalone_files_supported() {
        return None;
    }
    let home = dirs::home_dir()?;
    let fs = match chan_workspace::MiniWorkspace::open(
        std::path::Path::new("/"),
        &home,
        library.transfer_max_bytes(),
    ) {
        Ok(fs) => Arc::new(fs),
        Err(error) => {
            tracing::warn!(%error, "standalone files state unavailable; serving terminals only");
            return None;
        }
    };
    let mutations = Arc::new(crate::standalone_mutations::StandaloneMutationBus::new(
        scope_registry.clone(),
    ));
    let watcher = match crate::standalone_watch::ScopedWatchManager::spawn(
        Arc::new(MiniScopeResolver(fs.clone())),
        scope_registry.clone(),
        mutations.clone(),
    ) {
        Ok(watcher) => watcher,
        Err(error) => {
            tracing::warn!(%error, "standalone files watcher unavailable; serving terminals only");
            return None;
        }
    };
    let drafts = drafts_store_root.and_then(|root| {
        let store = match chan_workspace::DraftStore::open(root) {
            Ok(store) => store,
            Err(error) => {
                tracing::warn!(%error, "draft store unavailable; serving files without drafts");
                return None;
            }
        };
        // The wire prefix is how the SPA reads and edits draft content
        // over the existing /api/fs lanes. A store the capability root
        // cannot express (a symlinked CHAN_HOME, say) must degrade to
        // no-drafts rather than serve paths the symlink-inert facade
        // will refuse.
        let Some(wire_root) = fs.wire_path_from_absolute(store.drafts_dir()) else {
            tracing::warn!(
                store = %store.drafts_dir().display(),
                "draft store is not expressible as a wire path; serving files without drafts"
            );
            return None;
        };
        Some(Arc::new(crate::state::StandaloneDrafts {
            store,
            wire_root,
        }))
    });
    Some(Arc::new(crate::state::StandaloneFilesState {
        fs,
        watcher,
        mutations,
        drafts,
    }))
}

/// Watch-scope validation over the standalone capability root: the
/// registry's raw client strings resolve through `MiniWorkspace` before
/// any OS watch is attached.
pub(crate) struct MiniScopeResolver(pub(crate) Arc<chan_workspace::MiniWorkspace>);

impl crate::standalone_watch::WatchScopeResolver for MiniScopeResolver {
    fn resolve_dir(&self, rel: &str) -> Result<std::path::PathBuf, String> {
        self.0.resolve_directory(rel).map_err(|e| e.to_string())
    }
}

/// Slim sibling of [`router_with_extensions`] for a workspace-less terminal
/// tenant.
///
/// Mounts ONLY the routes a terminal-only SPA needs: the terminal PTY
/// surface (ws + CRUD + restart), the per-window session blob, the
/// event/pane `/ws` bus, build-info / health, and the SPA shell
/// fallback. No file / graph / index / drafts / contacts / inspector /
/// settings route is present (they all require a live workspace), so a stray
/// workspace-content request 404s. Auth + serve_static are layered identically to
/// [`router_with_extensions`] so `/api/*` stays tokened -- a PTY is shell
/// access.
fn terminal_router(state: Arc<AppState>) -> Router {
    let api = Router::new()
        .route("/api/terminal/ws", get(api_terminal_ws))
        // Per-tenant Terminal-N name sequence: standalone terminal windows
        // share this one tenant -> one global sequence. The full router
        // mounts the same route for per-workspace sequences.
        .route("/api/terminal/next-name", get(api_terminal_next_name))
        // Selectable shells. Mounted here as well as on the full router: a
        // terminal-only window is served by THIS one and is the likeliest
        // place to want a profile picker.
        .route("/api/terminal/shells", get(api_terminal_shells))
        // Cross-window roster seed; live updates ride the `/ws` bus.
        .route("/api/terminals/roster", get(api_terminals_roster))
        .route("/api/terminals", post(api_create_terminal))
        .route("/api/terminals/{session}", delete(api_delete_terminal))
        .route(
            "/api/terminals/{session}/restart",
            post(api_restart_terminal),
        )
        // Cross-window broadcast toggle (Group broadcast / per-row, other windows).
        .route(
            "/api/terminals/{session}/broadcast",
            post(api_set_terminal_broadcast),
        )
        .route(
            "/api/terminals/{session}/tmux-request",
            post(api_terminal_tmux_request),
        )
        // Standalone-terminal file transfer: `cs upload` / `cs download` from a
        // workspace-less terminal land here (cwd / shell-uid scoped). The
        // handlers re-root the path at `/` and pre-flight read/write access.
        .route(
            "/api/fs/upload",
            post(crate::routes::transfer::api_terminal_upload_file)
                .layer(DefaultBodyLimit::disable()),
        )
        .route(
            "/api/transfers/cancel",
            post(crate::routes::transfer::api_cancel_transfer),
        )
        .route(
            "/api/fs/{*path}",
            get(crate::routes::transfer::api_terminal_read_file),
        )
        // Standalone Files application over `state.standalone_files`. Every
        // handler snapshots that bundle and answers 404 on a tenant that did
        // not construct it, so the unconditional mounts are safe on control
        // terminals too. The bare-GET read and the `?app=files` upload are
        // NOT mounted here: those paths belong to the transfer handlers
        // above (axum refuses a duplicate method+path at build time), which
        // dispatch into the Files lanes internally.
        .route(
            "/api/fs/context",
            get(crate::routes::standalone_fs::api_standalone_fs_context),
        )
        .route(
            "/api/fs",
            get(crate::routes::standalone_fs::api_standalone_list_files)
                .post(crate::routes::standalone_fs::api_standalone_create_file),
        )
        // The progressive raw-text sink owns the semantic limit
        // (max(existing size, TEXT_WRITE_LIMIT)); a fixed framework cap
        // would reject a valid legacy-file shrink before it reaches that
        // policy, same as the workspace mount.
        .route(
            "/api/fs/{*path}",
            put(crate::routes::standalone_fs::api_standalone_write_file)
                .layer(DefaultBodyLimit::disable()),
        )
        .route(
            "/api/fs/{*path}",
            delete(crate::routes::standalone_fs::api_standalone_delete_file),
        )
        .route(
            "/api/move",
            post(crate::routes::standalone_fs::api_standalone_move),
        )
        .route(
            "/api/fs/transfer",
            post(crate::routes::standalone_fs::api_standalone_fs_transfer),
        )
        // Same attachment cap as the workspace mount so an upload passing
        // the editor's client-side preflight also passes here.
        .route(
            "/api/attachments",
            post(crate::routes::standalone_fs::api_standalone_post_attachment)
                .layer(DefaultBodyLimit::max(50 * 1024 * 1024)),
        )
        // Per-library drafts over `state.standalone_files.drafts`. Same
        // wire shapes as the workspace draft routes; paths are mini wire
        // paths, so draft content rides the `/api/fs` lanes above. Each
        // handler answers 404 on a tenant that serves no drafts, so the
        // unconditional mounts are safe on control terminals too.
        .route(
            "/api/drafts/new",
            post(crate::routes::standalone_drafts::api_standalone_create_draft),
        )
        .route(
            "/api/diagrams/new",
            post(crate::routes::standalone_drafts::api_standalone_create_diagram),
        )
        .route(
            "/api/drafts/inspect",
            post(crate::routes::standalone_drafts::api_standalone_inspect_draft),
        )
        .route(
            "/api/drafts/discard",
            post(crate::routes::standalone_drafts::api_standalone_discard_draft),
        )
        .route(
            "/api/drafts/promote",
            post(crate::routes::standalone_drafts::api_standalone_promote_draft),
        )
        .route("/api/build-info", get(api_build_info))
        .route("/api/metrics", get(crate::routes::metrics::api_metrics))
        .route("/api/health", get(api_health))
        // Global preferences: Settings opens the shared configuration surface,
        // which reads and writes the `terminal` sub-config here. Both handlers
        // are workspace-free (editor_prefs + server_config + the registry
        // view), so they are safe on the slim tenant. PATCH skips the tunnel
        // settings_guard: a terminal window is always a local desktop mount,
        // never a tunnel run.
        .route("/api/config", get(api_get_config).patch(api_patch_config))
        // Per-window layout blob: the terminal SPA persists its split /
        // tab layout here keyed by `?w=<window-label>`, same contract as
        // workspace mode.
        .route(
            "/api/session",
            get(api_get_session)
                .put(api_put_session)
                .delete(api_delete_session),
        )
        .route("/api/sessions", get(api_list_sessions))
        .route("/api/session/resume", post(routes::api_resume_client))
        // Window enumeration (connected / saved), each row stamped with
        // the desktop's OS title. No desktop or web frontend fetches it:
        // the desktop's Window menu and `cs window list` read the
        // library's window records.
        .route("/api/windows", get(api_list_windows))
        // Blocked-CLI reply routes: the SPA completes `cs pane`
        // (window bus) and `cs terminal survey` (survey bus) round
        // trips here. Both buses are workspace-free, and the terminal
        // tenant's control socket parks on the same Arcs. `cs paste`
        // rides the same window bus and its reply carries a base64 image,
        // so the body limit is raised past axum's 2 MiB default to clear
        // a `MAX_CLIPBOARD_BYTES` payload (else a normal photo 413s).
        .route(
            "/api/window/reply",
            post(api_window_reply).layer(DefaultBodyLimit::max(
                chan_shell::MAX_CONTROL_REQUEST_BYTES as usize,
            )),
        )
        .route("/api/survey/reply", post(api_survey_reply))
        // cs session handover reply: the leader accepts/rejects a parked
        // `cs session handover`, unblocking the requester's CLI.
        .route(
            "/api/session/handover/reply",
            post(api_session_handover_reply),
        )
        // Events / broadcast / pane bus.
        .route("/ws", get(ws_upgrade));
    let app = Router::new()
        .merge(api)
        .fallback(serve_static)
        .method_not_allowed_fallback(crate::error::method_not_allowed)
        .layer(TraceLayer::new_for_http().make_span_with(redacted_request_span))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ))
        .with_state(state);
    #[cfg(test)]
    let app = crate::refusal_check::check(app);
    app
}

/// chan-server's implementation of chan-library's tenant-construction boundary.
/// `WorkspaceHost` holds an `Arc<dyn TenantBuilder>` and calls these to mount a
/// tenant; they wrap [`build_tenant_app`] and adapt the
/// route-layer `AppArtifacts` to the host-facing `TenantArtifacts`.
pub(crate) struct RouteLayer {
    client_sessions: Arc<chan_library::client_sessions::ClientSessions>,
    extension_catalog: Arc<extensions::ExtensionCatalog>,
    /// One lane for the whole hosted process, shared into every workspace and
    /// terminal tenant this builder mounts. The bound is process-wide, so a
    /// second mounted workspace must not get a second allocation.
    bulk_transfer: Arc<crate::bulk_transfer::BulkTransferLane>,
    /// One config watch for every tenant this builder mounts, so a settings
    /// write in one tenant's window, or an edit outside chan, reaches the
    /// windows of all of them.
    config_watch: config_watch::ConfigWatch,
}

/// The route layer's tenant constructor, as an `Arc<dyn TenantBuilder>` for a
/// `WorkspaceHost`. Embedders (the devserver, chan-desktop) pass this to
/// `WorkspaceHost::new`/`with_desktop_bridge` so the host builds tenants over
/// chan-server's routes without naming `RouteLayer`.
pub fn route_builder() -> Arc<dyn chan_library::TenantBuilder> {
    Arc::new(RouteLayer {
        extension_catalog: extensions::empty_catalog(),
        bulk_transfer: crate::bulk_transfer::BulkTransferLane::new(),
        client_sessions: chan_library::client_sessions::ClientSessions::new(),
        config_watch: config_watch::ConfigWatch::new(),
    })
}

/// Phone hosts do not construct local workspace or terminal HTTP tenants.
pub fn phone_route_builder() -> Arc<dyn chan_library::TenantBuilder> {
    Arc::new(PhoneRouteBuilder {
        _config_watch: None,
    })
}

/// Keep the host config watch active even though no local tenant is constructed.
pub fn phone_route_builder_with_config_hook(
    hook: ServerConfigHook,
) -> Arc<dyn chan_library::TenantBuilder> {
    Arc::new(PhoneRouteBuilder {
        _config_watch: Some(config_watch::ConfigWatch::with_server_config_hook(hook)),
    })
}

struct PhoneRouteBuilder {
    _config_watch: Option<config_watch::ConfigWatch>,
}

#[async_trait::async_trait]
impl chan_library::TenantBuilder for PhoneRouteBuilder {
    async fn build_workspace(
        &self,
        _library: Library,
        _workspace: Arc<Workspace>,
        _config: &ServeConfig,
        _desktop: DesktopBridge,
        _unserve: chan_library::UnserveMode,
        _control_identity: Option<String>,
    ) -> Result<chan_library::TenantArtifacts, Error> {
        Err(Error::Config(
            "local workspaces are unavailable on mobile".into(),
        ))
    }

    async fn build_terminal(
        &self,
        _library: Library,
        _config: &ServeConfig,
        _desktop: DesktopBridge,
        _unserve: chan_library::UnserveMode,
        _options: chan_library::TerminalTenantOptions,
        _control_identity: Option<String>,
    ) -> Result<chan_library::TenantArtifacts, Error> {
        Err(Error::Config(
            "local terminals are unavailable on mobile".into(),
        ))
    }

    fn settle_recovery_records(&self, store: &chan_workspace::SidecarStore) {
        settle_recovery_records(store);
    }
}

/// Build workspace tenants over one process-owned extension runtime. The
/// devserver and chan-desktop use this form so every mounted workspace sees
/// the same catalog without spawning duplicate subprocesses.
pub fn route_builder_with_extensions(
    runtime: &ExtensionRuntime,
) -> Arc<dyn chan_library::TenantBuilder> {
    Arc::new(RouteLayer {
        extension_catalog: runtime.catalog(),
        bulk_transfer: crate::bulk_transfer::BulkTransferLane::new(),
        client_sessions: chan_library::client_sessions::ClientSessions::new(),
        config_watch: config_watch::ConfigWatch::new(),
    })
}

/// Build tenants as [`route_builder_with_extensions`] does over `runtime`, or
/// as [`route_builder`] does without one, and hand every change of
/// `server.toml` on disk to `hook` as well. The watch starts with the builder
/// rather than with its first tenant, so chan-desktop sees a `chan config
/// set` made before any window is open.
pub fn route_builder_with_config_hook(
    runtime: Option<&ExtensionRuntime>,
    hook: ServerConfigHook,
) -> Arc<dyn chan_library::TenantBuilder> {
    Arc::new(RouteLayer {
        extension_catalog: runtime
            .map(ExtensionRuntime::catalog)
            .unwrap_or_else(extensions::empty_catalog),
        bulk_transfer: crate::bulk_transfer::BulkTransferLane::new(),
        client_sessions: chan_library::client_sessions::ClientSessions::new(),
        config_watch: config_watch::ConfigWatch::with_server_config_hook(hook),
    })
}

/// Install the local-disk library's window registry on chan-desktop's embedded
/// `host`: the persisted window set at `~/.chan/windows.json`, library id
/// `"local"`. The window feed has no data until a registry is installed; this is
/// the desktop's counterpart to the devserver's `~/.chan/devserver/windows.json`.
pub fn install_local_window_registry(host: &WorkspaceHost) {
    // Single chan-home authority so `CHAN_HOME` relocates the local window store.
    let store = chan_workspace::paths::config_dir().join("windows.json");
    host.install_window_registry(
        Arc::new(chan_library::windows::WindowRegistry::open(store)),
        "local".to_string(),
    );
}

/// Install the local-disk library's workspace on/off overlay on chan-desktop's
/// embedded `host`: the persisted on/off set at `~/.chan/workspaces.json`,
/// co-located with the window registry. The desktop's counterpart to the
/// devserver's `~/.chan/devserver/workspaces.json`; the boot path reads it to
/// re-serve the workspaces the user left on.
pub fn install_local_workspace_overlay(host: &WorkspaceHost) {
    // Single chan-home authority so `CHAN_HOME` relocates the local overlay store.
    let store = chan_workspace::paths::config_dir().join("workspaces.json");
    host.install_workspace_overlay(Arc::new(WorkspaceOverlay::open(store)));
}

/// Install the launcher SPA as the host's root fallback: the devserver/library
/// root `/` then serves `web-launcher` (and its `/api/library/*` data surface)
/// instead of 404ing. chan-desktop's loopback (`embedded.rs`) calls this once
/// after wrapping the host in an `Arc`. The headless devserver
/// (`build_devserver_app`) installs the same bundle through
/// `routes::installed_launcher_router`, with the mount admission its stop
/// refuses by, which this install leaves empty. The one launcher is reached on
/// every surface through the existing transparent proxy.
///
/// `bearer` gates `/api/library/*`: the desktop loopback passes its per-window
/// token. The devserver's separate router install passes its rotatable token.
/// Tunnel-origin requests bypass the local bearer only after the gateway proxy
/// authenticates the browser (the request carries a signed gateway assertion).
/// The static SPA shell is always public, so it loads before it holds the token.
///
/// `serve_addr` is the read-only/full discriminator AND the mount enabler for
/// workspace mutation:
///   - `Some(cell)` -- workspace add/on/off/rm is served, and the mount path
///     reads the listen address from the `OnceLock`. The embedder fills it
///     AFTER it binds (the install happens before the bind), so it is read at
///     request time, not install time. The desktop passes this cell here; the
///     devserver's separate router install passes its own cell, shared by its
///     tunnel and loopback callers.
///   - `None` -- a surface with nowhere to mount a workspace: mutation handlers
///     answer 403, and the SPA shell is served with the `readonly` hint so it
///     hides those controls.
pub fn install_launcher_root_fallback(
    host: &Arc<WorkspaceHost>,
    bearer: Option<routes::LauncherBearer>,
    serve_addr: Option<Arc<std::sync::OnceLock<std::net::SocketAddr>>>,
) {
    host.install_root_fallback(routes::installed_launcher_router(
        host, bearer, serve_addr, None, None, None,
    ));
}

/// Install the phone launcher with remote management, no local workspace routes,
/// and a private listener identity key. `proof_addr` follows a phone rebind.
/// Other launchers answer 404 on proof.
pub fn install_phone_launcher_root_fallback(
    host: &Arc<WorkspaceHost>,
    bearer: Option<routes::LauncherBearer>,
    serve_addr: Arc<std::sync::OnceLock<std::net::SocketAddr>>,
    listener_proof: Arc<[u8; 32]>,
    proof_addr: Arc<std::sync::RwLock<Option<std::net::SocketAddr>>>,
) {
    host.install_root_fallback(routes::installed_phone_launcher_router(
        host,
        bearer,
        serve_addr,
        listener_proof,
        proof_addr,
    ));
}

pub use routes::launcher_listener_proof_mac;

/// Request-extension marker inserted by the devserver's tunnel layer on every
/// request that arrived over the gateway tunnel (not the loopback bind). It
/// exists only with the caller devserver-proxy signed with this tunnel's
/// assertion key, and that caller is always a signed-in user: the owner or a
/// grantee, on a gateway session minted for the desktop app, a browser, or a
/// client the gateway did not state.
#[derive(Clone)]
pub(crate) struct TunnelOrigin {
    pub(crate) caller: chan_tunnel_proto::gateway_assertion::Claims,
}

impl TunnelOrigin {
    pub(crate) fn owner(&self) -> bool {
        self.caller.is_owner()
    }

    /// The owner, on a session minted for one of the owner's apps: the
    /// desktop app or a phone app. A client the gateway did not state is
    /// neither.
    pub(crate) fn owner_app(&self) -> bool {
        self.caller.is_owner_app()
    }
}

#[async_trait::async_trait]
impl chan_library::TenantBuilder for RouteLayer {
    async fn build_workspace(
        &self,
        library: Library,
        workspace: Arc<Workspace>,
        config: &ServeConfig,
        desktop: DesktopBridge,
        unserve: chan_library::UnserveMode,
        control_identity: Option<String>,
    ) -> Result<chan_library::TenantArtifacts, Error> {
        let artifacts = build_tenant_app(
            TenantBuild {
                library,
                tenant: TenantKind::Workspace {
                    workspace,
                    extension_catalog: self.extension_catalog.clone(),
                },
                desktop,
                unserve,
                control_identity,
                bulk_transfer: self.bulk_transfer.clone(),
                client_sessions: self.client_sessions.clone(),
            },
            config,
        )
        .await?;
        self.config_watch.add(&artifacts.state);
        Ok(into_tenant_artifacts(artifacts))
    }

    async fn build_terminal(
        &self,
        library: Library,
        config: &ServeConfig,
        desktop: DesktopBridge,
        unserve: chan_library::UnserveMode,
        options: chan_library::TerminalTenantOptions,
        control_identity: Option<String>,
    ) -> Result<chan_library::TenantArtifacts, Error> {
        let chan_library::TerminalTenantOptions {
            program,
            cwd,
            session_dir,
            drafts_store_root,
            token_file,
        } = options;
        let artifacts = build_tenant_app(
            TenantBuild {
                library,
                tenant: TenantKind::Terminal {
                    session_dir,
                    drafts_store_root,
                    cwd,
                    token_file,
                },
                desktop,
                unserve,
                control_identity,
                bulk_transfer: self.bulk_transfer.clone(),
                client_sessions: self.client_sessions.clone(),
            },
            config,
        )
        .await?;
        // The tenant's terminals run `program` (when set) rather than the
        // default shell; applied before the SPA can open the first one.
        artifacts.terminal_sessions.set_default_program(program);
        self.config_watch.add(&artifacts.state);
        Ok(into_tenant_artifacts(artifacts))
    }

    fn settle_recovery_records(&self, store: &chan_workspace::SidecarStore) {
        settle_recovery_records(store);
    }
}

/// Reduce a route-layer `AppArtifacts` to the host-facing `TenantArtifacts`:
/// surface what the host routes / reconciles / tears down with, and stash the
/// rest (MCP bridge, control socket, and the AppState the router owns) in the
/// opaque keepalive. The task owner remains explicit so the host can join it
/// before clearing the workspace cell.
fn into_tenant_artifacts(a: AppArtifacts) -> chan_library::TenantArtifacts {
    let AppArtifacts {
        app,
        token,
        last_activity,
        workspace_cell,
        tasks,
        bulk_transfer,
        prefix,
        mcp_bridge,
        control_socket,
        terminal_sessions,
        state,
        shutdown_tx: _,
    } = a;
    let window_presence = state.window_presence.clone();
    // The SAME Arc the AppState holds, so the `/ws` route's transfer updates
    // and the host's close-guard query read one shared count (mirror presence).
    let window_transfers = state.window_transfers.clone();
    // The SAME registry the `/ws` pump drives, so the host reads this tenant's
    // leader and installs the watch-feed change signal on it (mirror presence).
    let session_registry = state.session_registry.clone();
    // The SAME broadcast channel the `/ws` pump forwards, so the host can send a
    // targeted window_command teardown frame to a window's socket.
    let events_tx = state.events_tx.clone();
    let cell: Arc<dyn chan_library::WorkspaceCellHandle> = Arc::new(CellHandle {
        cell: workspace_cell,
        state: Arc::downgrade(&state),
    });
    chan_library::TenantArtifacts {
        app,
        token,
        terminal_sessions,
        tasks,
        prefix,
        window_presence,
        window_transfers,
        session_registry,
        // The SAME map this tenant's `/ws` handler drains, so a frame parked
        // for a just-minted window reaches the socket that window opens.
        pending_window_commands: state.pending_window_commands.clone(),
        // Installed only by a tenant that constructed a filesystem surface, so
        // its presence is what tells the host this host can route an escaping
        // `cs open` at all.
        standalone_files: state.standalone_files.clone().map(|files| {
            Arc::new(crate::control_socket::StandaloneFilesResolver(files))
                as Arc<dyn chan_library::StandaloneFiles>
        }),
        events_tx,
        cell,
        // `bulk_transfer` rides here as the tenant's lane lifetime: the host
        // drops this box when it unmounts the tenant, which is what releases
        // the hosted process lane once its last tenant is gone.
        keepalive: Box::new((
            last_activity,
            mcp_bridge,
            control_socket,
            state,
            bulk_transfer,
        )),
    }
}

/// Route-layer implementation of chan-library's `WorkspaceCellHandle`: drives a
/// tenant's `WorkspaceCell` (which owns the search indexer) on the host's
/// behalf without exposing the concrete cell type.
///
/// A storage reset or a metadata import holds the cell's write guard for as
/// long as its drain, its operation and its reopen take. The host calls
/// `workspace` and `cancel_reindex` from runtime workers and under its
/// routing map's read guard, so neither waits for the cell.
///
/// It reaches the tenant's editors through `state`, weakly: the host keeps
/// the app state alive through the tenant's keepalive, not through this.
struct CellHandle {
    cell: Arc<crate::state::WorkspaceCellLock>,
    state: Weak<AppState>,
}

impl chan_library::WorkspaceCellHandle for CellHandle {
    /// None beside a held cell, as for a cell that holds no workspace.
    fn workspace(&self) -> Option<Arc<Workspace>> {
        let cell = self.cell.try_read().ok()?;
        Some(cell.as_ref()?.workspace.clone())
    }

    /// Skipped beside a held cell. The host follows each cancel with
    /// `clear`, which waits for the cell and cancels the indexer it then
    /// holds.
    fn cancel_reindex(&self) {
        if let Ok(cell) = self.cell.try_read() {
            if let Some(cell) = cell.as_ref() {
                cell.indexer.cancel();
            }
        }
    }

    /// The tenant's one hold in flight is claimed here, without waiting;
    /// the hold waits for a cell a reset or an import holds within its own
    /// bound.
    fn hold_editors(&self) -> Option<chan_library::PendingHold> {
        let Some(state) = self.state.upgrade() else {
            return Some(Box::pin(async {
                Ok((Box::new(()) as chan_library::EditorHold, Vec::new()))
            }));
        };
        let claim = crate::routes::HoldClaim::take(&state)?;
        Some(Box::pin(async move {
            let _claim = claim;
            let (freeze, unrecorded) = crate::routes::hold_editors(state).await?;
            Ok((Box::new(freeze) as chan_library::EditorHold, unrecorded))
        }))
    }

    /// Waits for a held cell without a thread; the teardown of what the
    /// cell held, which joins the recovery worker and the watcher, is a job
    /// of the blocking pool.
    fn clear(&self) -> chan_library::ClearCell {
        let cell = Arc::clone(&self.cell);
        Box::pin(async move {
            let cell = cell.write().await.take()?;
            tokio::task::spawn_blocking(move || {
                let WorkspaceCell {
                    workspace,
                    watch_handle,
                    indexer,
                } = cell;
                // Hosted shutdown stops tenant tasks and drops socket owners
                // before clearing this cell. Release its strong workspace
                // owners so the subsequent lock-release check can complete.
                indexer.cancel();
                workspace.stop_open_recovery();
                drop(watch_handle);
                drop(indexer);
                // Capture the lock dir before dropping the workspace: the
                // flock-free wait needs it, and the workspace is gone by then.
                let lock_dir = workspace.paths().lock.clone();
                let weak = Arc::downgrade(&workspace);
                drop(workspace);
                (weak, lock_dir)
            })
            .await
            .ok()
        })
    }
}

/// Spawn the listener, build the router, and serve forever.
/// Returns when the server stops (e.g. on SIGINT).
///
/// `library` is held alongside `workspace` so handlers that mutate
/// the registry (rename, etc.) operate against the same state the
/// CLI sees. Both are `Arc`-able and cheap to clone.
pub async fn serve(
    library: Library,
    workspace: Arc<Workspace>,
    config: ServeConfig,
) -> Result<(), Error> {
    // Boot-timing anchor: the listener bind is the first observable step, and
    // the gap from here to the "ready" URL below is the cold-boot latency that
    // a large workspace stresses. Logged so a slow boot can be attributed to
    // the bind vs. the router build vs. the watcher registration.
    let boot_t0 = Instant::now();
    let listener = TcpListener::bind(config.addr).await?;
    let addr = listener.local_addr()?;
    tracing::debug!(
        t_listener_ms = boot_t0.elapsed().as_millis() as u64,
        "boot: listener bound"
    );
    let extension_runtime = ExtensionRuntime::start().await;
    // Standalone `chan serve`: no desktop attached, so no window-ops
    // bridge and an empty (unwritten) title map. No stable control
    // identity either -- a window-spawned serve's control socket dies
    // with the process by design.
    let mut artifacts = build_tenant_app(
        TenantBuild {
            library,
            tenant: TenantKind::Workspace {
                workspace,
                extension_catalog: extension_runtime.catalog(),
            },
            desktop: crate::desktop_window_ops::DesktopBridge::default(),
            unserve: chan_library::UnserveMode::Standalone,
            control_identity: None,
            // A standalone serve is its own process, so it owns its own lane
            // rather than sharing a host's.
            bulk_transfer: crate::bulk_transfer::BulkTransferLane::new(),
            client_sessions: chan_library::client_sessions::ClientSessions::new(),
        },
        &config,
    )
    .await?;
    // External / CLI edits to the per-library config (`chan config`, a
    // hand-edit, a synced dotfile) refresh open windows, on top of the
    // PATCH path's push-on-write. Held for serve()'s lifetime; dropping it
    // stops the watch.
    let config_watch = config_watch::ConfigWatch::new();
    config_watch.add(&artifacts.state);
    let handle = ServeHandle {
        addr,
        prefix: config.prefix.clone(),
        token: artifacts.token.clone(),
    };
    let url = handle.launch_url();
    eprintln!("chan is ready:\n{url}");
    tracing::info!(
        t_url_ms = boot_t0.elapsed().as_millis() as u64,
        "boot: ready, URL printed"
    );
    if should_open_browser(config.open_browser) {
        // Best-effort: on a headless host (no launcher/no display)
        // this returns an error; log a NOTE and keep serving.
        if let Err(e) = open_browser(&url) {
            eprintln!("NOTE: could not open browser ({e}); visit the URL above.");
        }
    }

    let app = metrics::with_metrics(artifacts.app.clone());
    let last_activity = artifacts.last_activity.clone();
    let workspace_cell = artifacts.workspace_cell.clone();

    // Single shutdown channel fed by both the idle-timeout watcher
    // (when --timeout is set) and SIGINT/SIGTERM. axum's
    // with_graceful_shutdown awaits a `changed()` on it, then stops
    // accepting new connections and drains in-flight ones. The
    // channel itself is created inside build_tenant_app so AppState (for
    // ws_pump and other long-lived handlers) shares the same signal.
    let signal_tx = artifacts.shutdown_tx.clone();

    if let Some(timeout) = config.idle_timeout {
        spawn_idle_watcher(timeout, last_activity.clone(), signal_tx.clone());
    }

    tokio::spawn(cancel_reindex_at_shutdown(
        workspace_cell,
        signal_tx.subscribe(),
    ));

    #[cfg(all(test, unix))]
    host_release_test_support::ready(&artifacts, addr);
    // Shared drain: installs the signal watcher and bounds axum's drain.
    // Grace expiry returns to teardown on Unix and exits on Windows.
    let serve_result = graceful_serve(listener, app, signal_tx).await;
    artifacts.tasks.shutdown().await;
    // The editor sockets tell their pages what became of their text before
    // the process ends, within a short bound.
    let told = tokio::time::Instant::now() + chan_library::EDITOR_PAGES_EXIT_BOUND;
    if !artifacts.tasks.stop().pages_told_by(told).await {
        tracing::warn!("an editor socket had not finished telling its page at the exit's bound");
    }
    extension_runtime.shutdown().await;
    #[cfg(all(test, unix))]
    host_release_test_support::teardown();
    release_standalone_lane(artifacts.bulk_transfer, STANDALONE_LANE_RELEASE_BOUND).await;
    serve_result?;
    Ok(())
}

/// After HTTP, tenant and extension shutdown, wait at most `wait` for the
/// standalone lane's final release on a blocking thread. The CLI then exits
/// without waiting for unfinished transfers, which may leave partial files.
/// A panic or a dropped serve future before this call still drops inline;
/// a full blocking pool can keep the release from starting within the bound.
async fn release_standalone_lane(lane: Arc<bulk_transfer::BulkTransferLane>, wait: Duration) {
    #[cfg(all(test, unix))]
    let released = host_release_test_support::take_release_observer();
    let mut release = tokio::task::spawn_blocking(move || {
        drop(lane);
        #[cfg(all(test, unix))]
        if let Some(released) = released {
            let _ = released.send(std::thread::current().id());
        }
    });
    match tokio::time::timeout(wait, &mut release).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            tracing::warn!(%error, ?wait, "standalone transfer release failed; chan exits without waiting for remaining transfers; their destinations may be incomplete");
        }
        Err(_) => {
            tracing::warn!(?wait, "the standalone transfer lane's release did not finish within its bound; chan exits without waiting; a transfer still running may leave its destination incomplete");
        }
    }
}

const STANDALONE_LANE_RELEASE_BOUND: Duration = Duration::from_secs(2);

/// The standalone serve's side task: once the shutdown signal fires,
/// cancel any in-flight reindex of the indexer the cell holds. The flag is
/// checked at per-file boundaries inside `Workspace::reindex`, so the
/// blocking task lands within at most one file's worth of work and the
/// runtime drop can return cleanly.
///
/// It looks into the cell without waiting for it, and while a storage reset
/// or a metadata import holds the cell it looks again every
/// [`CELL_RETRY`](doc_sessions::CELL_RETRY): a wait for the cell would keep
/// a runtime worker for as long as the hold lasts, and a look that gave up
/// would miss the indexer the route plants when it lets the cell go.
///
/// The loop has no bound of its own. It ends when the cell reads, when a
/// holder that panicked poisoned it, or when the runtime drops the task, so
/// it lasts as long as the hold it waits out. A storage reset's waits are
/// each bounded by `RESET_DRAIN_DEADLINE` and a metadata import's by
/// `IMPORT_DRAIN_DEADLINE` (`routes::storage`, `routes::metadata`). A
/// listener's graceful drain has a `SHUTDOWN_GRACE` deadline after the
/// signal (`signal`). This task is dropped when the runtime stops.
async fn cancel_reindex_at_shutdown(
    workspace_cell: Arc<crate::state::WorkspaceCellLock>,
    mut shutdown: watch::Receiver<bool>,
) {
    let _ = shutdown.changed().await;
    loop {
        if let Ok(cell) = workspace_cell.try_read() {
            if let Some(cell) = cell.as_ref() {
                cell.indexer.cancel();
            }
            return;
        }
        tokio::time::sleep(doc_sessions::CELL_RETRY).await;
    }
}

#[cfg(test)]
fn router(state: Arc<AppState>) -> Router {
    router_with_extensions(state, extensions::empty_catalog())
}

fn router_with_extensions(
    state: Arc<AppState>,
    extension_catalog: Arc<extensions::ExtensionCatalog>,
) -> Router {
    let extension_tenant = extensions::ExtensionTenantContext {
        scope: state.instance_id.clone(),
        shutdown_rx: state.shutdown_rx.clone(),
    };
    // ---- Settings-write gate ----------------------------------------
    //
    // Refused with 403 by `tunnel_guard::settings_guard` on a
    // `--no-settings` serve (kiosk / shared workstation). Reads of the
    // same areas stay open via the main router below; the SPA can still
    // populate values in view mode. The middleware runs as a route_layer
    // on this sub-router so it fires before the JSON / query extractors
    // and a malformed body cannot leak the request schema via 422.
    let settings_writes = Router::new()
        .route("/api/config", patch(api_patch_config))
        .route("/api/storage/reset", post(api_storage_reset))
        .route("/api/index/rebuild", post(api_index_rebuild));
    // Per-workspace semantic-search write endpoints. Same
    // settings-gated lane as `/api/index/rebuild` since flipping
    // the workspace's `semantic_enabled` is a settings change and the
    // download path mutates the per-machine model cache.
    #[cfg(feature = "embeddings")]
    let settings_writes = settings_writes
        .route("/api/index/semantic/enable", post(api_semantic_enable))
        .route("/api/index/semantic/disable", post(api_semantic_disable))
        .route("/api/index/semantic/download", post(api_semantic_download))
        .route("/api/index/semantic/model", patch(api_semantic_model_patch));
    // Reports feature toggle endpoints. Mirror the
    // semantic shape but NOT gated on `embeddings`; reports are
    // part of the BM25-only baseline. Settings-writes lane because
    // flipping the toggle is a settings change.
    let settings_writes = settings_writes
        .route("/api/index/reports/enable", post(api_reports_enable))
        .route("/api/index/reports/disable", post(api_reports_disable));
    // Screensaver overlay state + PIN endpoints.
    // PATCH/state, POST/pin, DELETE/pin land in settings-writes.
    // POST/verify is a read-side action (checks the stored hash)
    // so it stays in the unrestricted lane below; non-owners
    // can still trigger the verify path to dismiss the overlay.
    let settings_writes = settings_writes
        .route("/api/screensaver/state", patch(api_screensaver_patch))
        .route("/api/screensaver/pin", post(api_screensaver_set_pin))
        .route("/api/screensaver/pin", delete(api_screensaver_clear_pin));
    let settings_writes = settings_writes.route("/api/metadata/export", post(api_metadata_export));
    let settings_writes = settings_writes.route(
        "/api/metadata/import",
        post(api_metadata_import).layer(DefaultBodyLimit::max(256 * 1024 * 1024)),
    );
    // Before the gate, so the settings gate answers a wrong method first.
    let settings_writes =
        settings_writes.method_not_allowed_fallback(crate::error::method_not_allowed);
    let settings_writes = settings_writes.route_layer(middleware::from_fn_with_state(
        state.clone(),
        tunnel_guard::settings_guard,
    ));

    // ---- Open routes ------------------------------------------------
    //
    // Everything not in the gated sub-router above: read-only
    // endpoints, workspace-content writes (allowed in tunnel mode by
    // design), and per-window session storage.
    let api = Router::new()
        .route("/api/workspace", get(api_get_workspace))
        .route("/api/workspace/bootstrap", get(api_workspace_bootstrap))
        .route("/api/cloud-workspaces", get(api_cloud_workspaces))
        .route("/api/fs", get(api_list_files).post(api_create_file))
        .route(
            "/api/fs/upload",
            post(api_upload_file).layer(DefaultBodyLimit::disable()),
        )
        .route(
            "/api/transfers/cancel",
            post(crate::routes::transfer::api_cancel_transfer),
        )
        // Draft files live in a sidecar root and need a tagged root and
        // lifetime ID for file reads and writes.
        .route("/api/drafts", get(api_list_drafts))
        .route("/api/drafts/new", post(api_create_draft))
        .route("/api/diagrams/new", post(api_create_diagram))
        .route("/api/drafts/inspect", post(api_inspect_draft))
        .route("/api/drafts/discard", post(api_discard_draft))
        .route("/api/drafts/promote", post(api_promote_draft))
        .route("/api/drafts/terminal-paths", post(api_draft_terminal_paths))
        .route(
            "/api/session-conflicts/resolve",
            post(api_resolve_session_conflict),
        )
        // Path-based chan-team.toml read/write for the Team Work
        // dialog's New/Load flow.
        // Deliberately outside the workspace sandbox (user path,
        // default /tmp); see routes/team_config.rs module docs.
        .route("/api/team-config/read", post(api_team_config_read))
        .route("/api/team-config/write", post(api_team_config_write))
        // cs terminal survey reply: completes the parked survey
        // oneshot on the survey bus.
        .route("/api/survey/reply", post(api_survey_reply))
        // cs pane / cs paste reply: completes the parked window-bus oneshot
        // with the SPA's layout snapshot or clipboard payload. The clipboard
        // reply carries a base64 image, so the body limit clears a
        // `MAX_CLIPBOARD_BYTES` payload past axum's 2 MiB default.
        .route(
            "/api/window/reply",
            post(api_window_reply).layer(DefaultBodyLimit::max(
                chan_shell::MAX_CONTROL_REQUEST_BYTES as usize,
            )),
        )
        // Command-launcher Open: `cs open` semantics over HTTP (Contract C).
        // Workspace tenants only (a standalone terminal has no workspace to
        // open into); tunnel-reachable by design, see routes/open.rs.
        .route("/api/open", post(api_open))
        // cs session handover reply: the leader accepts/rejects a parked
        // `cs session handover`, unblocking the requester's CLI.
        .route(
            "/api/session/handover/reply",
            post(api_session_handover_reply),
        )
        .route(
            "/api/fs/{*path}",
            get(api_read_file).delete(api_delete_file),
        )
        // The progressive raw-text sink owns the semantic limit:
        // max(existing size, TEXT_WRITE_LIMIT). Any fixed framework
        // cap would reject a valid legacy-file shrink before it reaches
        // that policy and its atomic cleanup path.
        .route(
            "/api/fs/{*path}",
            put(api_write_file).layer(DefaultBodyLimit::disable()),
        )
        .route("/api/move", post(api_move))
        .route("/api/fs/transfer", post(api_fs_transfer))
        .route("/api/search/files", get(api_search_files))
        .route("/api/search/content", get(api_search_content))
        .route("/api/search/workspace", post(api_search_workspace))
        .route("/api/index/status", get(api_index_status))
        .route("/api/indexing/state", get(api_indexing_state))
        // Per-workspace directory blocklist (additions on top of the global
        // baseline). PUT re-walks off the executor via the indexer.
        .route(
            "/api/index/excluded-dirs",
            get(api_excluded_dirs_get).put(api_excluded_dirs_put),
        )
        // First-boot workspace readiness for the locked OverlayShell:
        // poll the snapshot, submit a step decision.
        .route("/api/preflight", get(api_preflight))
        .route("/api/preflight/decision", post(api_preflight_decision))
        .route("/api/link-targets", get(api_link_targets))
        .route("/api/resolve-link", get(api_resolve_link))
        .route("/api/headings/{*path}", get(api_headings))
        .route("/api/links", get(api_links))
        // The whole workspace's graph is megabytes of JSON that repeats its
        // keys and paths, and a window fetches it again after every change.
        // A client that accepts gzip is sent a small fraction of it.
        .route(
            "/api/graph",
            get(api_graph).layer(CompressionLayer::new().gzip(true)),
        )
        .route("/api/graph/languages", get(api_language_graph))
        .route("/api/fs-graph", get(api_fs_graph))
        .route("/api/inspector", get(api_inspector))
        // Prefix-matched mention completion. Editor
        // queries this to surface `@@<Name>` references across the
        // broader markdown corpus (not just contacts).
        .route("/api/mentions", get(api_get_mentions))
        .route("/api/backlinks/{*path}", get(api_backlinks))
        .route("/api/report/file", get(api_report_file))
        .route("/api/report/prefix", get(api_report_prefix))
        .route("/api/report/dir", get(api_report_dir))
        .route("/api/config", get(api_get_config))
        .route("/api/build-info", get(api_build_info))
        .route("/api/metrics", get(crate::routes::metrics::api_metrics))
        .route("/api/extensions", get(api_extensions))
        // Session blob keyed by window id (?w=<id>). The frontend
        // sends the window id as a query string (path-segment encode
        // would force special-character escaping for free-form ids);
        // the server matches that contract. GET on a missing key
        // returns 204, not 404, since "no session yet" is the normal
        // first-launch state.
        .route(
            "/api/session",
            get(api_get_session)
                .put(api_put_session)
                .delete(api_delete_session),
        )
        .route("/api/sessions", get(api_list_sessions))
        .route("/api/session/resume", post(routes::api_resume_client))
        // Window enumeration (connected / saved), each row stamped with the
        // desktop's OS title. No desktop or web frontend fetches it: the
        // desktop's Window menu and `cs window list` read the library's
        // window records.
        .route("/api/windows", get(api_list_windows))
        .route(
            "/api/attachments",
            // Image attachments cap. Axum's default body limit is
            // 2 MiB, which rejects routine phone photos and
            // screenshots; 50 MiB matches the editor's client-side
            // pre-flight in `imageBubble.ts` so an upload that
            // passes the browser check also passes here.
            post(api_post_attachment).layer(DefaultBodyLimit::max(50 * 1024 * 1024)),
        )
        .route("/api/contacts", get(api_get_contacts))
        // Google Contacts CSV exports run a few hundred KB for normal
        // address books and into the low MB for power users. axum's
        // 2 MB default would silently 413 the larger ones; cap at
        // 32 MiB so we cover the realistic ceiling without inviting
        // accidental DoS via huge uploads.
        .route(
            "/api/contacts/import",
            post(api_post_contacts_import).layer(DefaultBodyLimit::max(32 * 1024 * 1024)),
        )
        .route("/api/health", get(api_health))
        .route("/api/terminal/ws", get(api_terminal_ws))
        // Live co-editing doc sessions: one duplex socket per (editor
        // mount, document). Wire contract pinned in routes/doc.rs.
        .route("/api/doc/ws", get(api_doc_ws))
        // Live Excalidraw scene sessions: one duplex socket per (canvas
        // mount, scene). Wire contract pinned in routes/scene.rs.
        .route("/api/scene/ws", get(api_scene_ws))
        // Per-workspace Terminal-N sequence + cross-window roster seed.
        // Same handlers as the slim terminal router; the per-tenant registry
        // gives each workspace its own name sequence and roster.
        .route("/api/terminal/next-name", get(api_terminal_next_name))
        .route("/api/terminal/shells", get(api_terminal_shells))
        .route("/api/terminals/roster", get(api_terminals_roster))
        .route("/api/terminals", post(api_create_terminal))
        .route("/api/terminals/{session}", delete(api_delete_terminal))
        .route(
            "/api/terminals/{session}/restart",
            post(api_restart_terminal),
        )
        .route(
            "/api/terminals/{session}/broadcast",
            post(api_set_terminal_broadcast),
        )
        .route(
            "/api/terminals/{session}/tmux-request",
            post(api_terminal_tmux_request),
        )
        .route("/ws", get(ws_upgrade));
    // Read-only semantic-search state. Gated on
    // `embeddings` because the SemanticState payload + the
    // `chan-workspace` resolver behind it only exist when the candle
    // stack compiles in. Write routes (`enable` / `disable` /
    // `download`) sit in `settings_writes` and merge below.
    #[cfg(feature = "embeddings")]
    let api = api
        .route("/api/index/semantic/state", get(api_semantic_state))
        .route("/api/index/semantic/models", get(api_semantic_models));
    // Reports state is read-only + not settings-
    // gated (read-only views can land in any lane).
    let api = api.route("/api/index/reports/state", get(api_reports_state));
    // Screensaver state + verify are read-side.
    // /verify is unrestricted so non-owners can still unlock the
    // overlay on shared-machine scenarios.
    let api = api
        .route("/api/screensaver/state", get(api_screensaver_state))
        .route("/api/screensaver/verify", post(api_screensaver_verify));
    let api = api.merge(settings_writes);
    // Extension capability proxy. Over the gateway only the owner and a
    // grantee reach it, as they reach every tenant route: the gateway binds
    // an extension frame's link to the signed-in user who opened it and
    // forwards the frame's requests as that user.
    let extension_proxy = Router::new()
        .route(
            "/_chan/extensions/{id}/{capability}/",
            any(proxy_extension_root),
        )
        .route(
            "/_chan/extensions/{id}/{capability}/{*path}",
            any(proxy_extension),
        )
        // Outermost on the namespace: every response leaving these
        // routes carries the extension response policy so the
        // opaque-origin frame reads true statuses instead of a CORS mask.
        .route_layer(middleware::from_fn(extension_response_policy));
    let api = api.merge(extension_proxy);
    let app = Router::new()
        .merge(api)
        .fallback(serve_static)
        .method_not_allowed_fallback(crate::error::method_not_allowed)
        .layer(axum::Extension(extension_tenant))
        .layer(axum::Extension(extension_catalog))
        .layer(TraceLayer::new_for_http().make_span_with(redacted_request_span))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ))
        .with_state(state);
    #[cfg(test)]
    let app = crate::refusal_check::check(app);
    app
}

#[cfg(test)]
mod reindex_cancel_at_shutdown_tests {
    use super::*;
    use std::sync::mpsc;

    /// How long a hold of the cell lasts when the test does not let it go,
    /// and how long a wait the test ends lasts at most. A green run ends
    /// every such wait by the order of its events, long before this; a run
    /// whose task makes an unbounded wait for the cell on the runtime's only
    /// worker ends here, red and not hung. A bounded wait that then goes on
    /// is read against a control probe timed in the same run instead.
    const HANG_GUARD: Duration = Duration::from_secs(60);

    /// Hold `cell`'s write guard on a thread of its own until the returned
    /// sender is used or dropped, or [`HANG_GUARD`] passes. Joining the
    /// thread answers whether the test let the guard go: false when the hold
    /// ran out by itself, which only an unbounded wait for the cell reaches.
    fn hold_until_let_go(
        cell: &Arc<crate::state::WorkspaceCellLock>,
    ) -> (mpsc::Sender<()>, std::thread::JoinHandle<bool>) {
        let writer_cell = Arc::clone(cell);
        let (ready, held) = mpsc::sync_channel(0);
        let (release, released) = mpsc::channel::<()>();
        let writer = std::thread::spawn(move || {
            let _guard = writer_cell.blocking_write();
            ready.send(()).expect("signal the held write guard");
            !matches!(
                released.recv_timeout(HANG_GUARD),
                Err(mpsc::RecvTimeoutError::Timeout)
            )
        });
        held.recv().expect("the writer holds the workspace cell");
        (release, writer)
    }

    /// A cell over an empty workspace with a live indexer, and that indexer.
    fn bound_cell() -> (
        [tempfile::TempDir; 2],
        Arc<crate::state::WorkspaceCellLock>,
        Arc<indexer::Indexer>,
    ) {
        let cfg = tempfile::tempdir().expect("config dir");
        let root = tempfile::tempdir().expect("workspace root");
        let library = Library::open_at(cfg.path().join("config.toml")).expect("library");
        library
            .register_workspace(root.path())
            .expect("register workspace");
        let workspace = library.open_workspace(root.path()).expect("open workspace");
        let (index_tx, index_rx) = broadcast::channel::<WatchEvent>(1);
        // Keep the channel open for the indexer's lifetime; the test never
        // sends on it.
        std::mem::forget(index_tx);
        let indexer = Arc::new(indexer::Indexer::spawn(
            workspace.clone(),
            index_rx,
            false,
            chan_workspace::SearchAggression::Conservative,
            Arc::new(chan_workspace::NoProgress),
            tokio::sync::broadcast::channel(1).0,
        ));
        let cell = Arc::new(tokio::sync::RwLock::new(Some(WorkspaceCell {
            workspace,
            watch_handle: None,
            indexer: Arc::clone(&indexer),
        })));
        ([cfg, root], cell, indexer)
    }

    /// How many times a pin times its probe beside the held cell, and the
    /// same probe with nothing held; it compares the fastest probe with the
    /// median control.
    const PROBES: usize = 5;

    /// Run `call` on a thread of its own and wait for its answer, at most
    /// [`HANG_GUARD`]: the answer, the time from the spawn to the answer, and
    /// the thread, which the caller joins once nothing it holds can keep the
    /// call waiting.
    fn answered_on_a_thread<T: Send + 'static>(
        call: impl FnOnce() -> T + Send + 'static,
    ) -> (
        Result<T, mpsc::RecvTimeoutError>,
        Duration,
        std::thread::JoinHandle<()>,
    ) {
        let (answered, answer) = mpsc::channel();
        let started = std::time::Instant::now();
        let thread = std::thread::spawn(move || {
            let _ = answered.send(call());
        });
        let answer = answer.recv_timeout(HANG_GUARD);
        (answer, started.elapsed(), thread)
    }

    /// A timer spawned on the runtime behind whatever the caller spawned
    /// before it: how long it took to fire. On a runtime of one worker, a
    /// task ahead of it that waits on the worker holds it back by that wait.
    async fn a_timer_behind() -> Duration {
        let started = std::time::Instant::now();
        let (fired, progress) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            let _ = fired.send(());
        });
        progress.await.expect("the timer task");
        started.elapsed()
    }

    /// The stop's side task over `cell`, its signal already fired, and the
    /// sender that keeps the signal's channel open.
    fn the_stop_over(
        cell: &Arc<crate::state::WorkspaceCellLock>,
    ) -> (watch::Sender<bool>, tokio::task::JoinHandle<()>) {
        let (shutdown, signal) = watch::channel(false);
        shutdown.send(true).expect("signal the stop");
        let stop = tokio::spawn(cancel_reindex_at_shutdown(Arc::clone(cell), signal));
        (shutdown, stop)
    }

    /// The stop's side task beside a cell that a storage reset or a metadata
    /// import holds when the signal fires: it keeps no runtime worker while
    /// it waits, and cancels the reindex once the cell is let go.
    ///
    /// Unrelated async work, a timer behind the stop's task on the
    /// runtime's only worker, runs while the cell is still held, since the
    /// test lets the hold go only after it has, and at the pace of the same
    /// timer behind a stop over a free cell, timed in turn with it. A task
    /// that makes an unbounded wait for the cell on that worker stops the
    /// timer too, so the hold runs out by itself instead, and the test reads
    /// that; one that waits on the worker for a while and then goes on holds
    /// each timer back by that while. Each turn holds a cell of its own and
    /// lets it go, and its stop ends, before the next control runs, so no
    /// stop beside a hold is left to slow a control.
    #[tokio::test(flavor = "current_thread")]
    async fn the_stops_reindex_cancel_beside_a_held_cell_keeps_no_worker_and_cancels_once_let_go() {
        use crate::doc_sessions::held_cell;
        let (_control_dirs, free_cell, _free_indexer) = bound_cell();
        let mut free = Vec::new();
        let mut beside = Vec::new();
        for _ in 0..PROBES {
            let (_shutdown, stop) = the_stop_over(&free_cell);
            free.push(a_timer_behind().await);
            tokio::time::timeout(HANG_GUARD, stop)
                .await
                .expect("fixture: the stop over a free cell did not end")
                .expect("the stop's task");

            let (_dirs, cell, indexer) = bound_cell();
            let (release, writer) = hold_until_let_go(&cell);
            // Scheduled first: a wait for the cell here parks the only
            // worker, and the timer behind it cannot fire.
            let (_shutdown, stop) = the_stop_over(&cell);
            beside.push(a_timer_behind().await);
            let cancelled_while_held = indexer.cancel_requested();
            let _ = release.send(());
            let let_go_by_the_test = writer.join().expect("workspace cell writer");
            assert!(
                let_go_by_the_test,
                "the stop's wait for the workspace cell starved unrelated async progress"
            );
            assert!(
                !cancelled_while_held,
                "fixture: the reindex was cancelled while the cell was held"
            );
            tokio::time::timeout(HANG_GUARD, stop)
                .await
                .expect("the stop's task did not end once the cell was let go")
                .expect("the stop's task");
            assert!(
                indexer.cancel_requested(),
                "the stop did not cancel the reindex once the cell was let go"
            );
        }

        let (free, beside) = (held_cell::median(free), held_cell::fastest(beside));
        assert!(
            held_cell::at_the_controls_pace(beside, free),
            "the stop's wait for a held workspace cell held unrelated async work \
             back: its timer took {beside:?} at the fastest, beside a stop over a free cell {free:?}"
        );
    }

    /// The host's look at a tenant's workspace beside a cell that a storage
    /// reset or a metadata import holds: none at once, and the workspace
    /// once the cell is let go.
    ///
    /// "At once" is read two ways. By order: each look answers while the
    /// hold is still in place, since the test lets go only once it has the
    /// answer. By pace: the looks beside the hold take no longer than looks
    /// at the free cell timed between them, so a look that waits for the
    /// cell for a while and then answers none reds too. Each look runs on a
    /// thread of its own, so one that makes an unbounded wait for the cell
    /// ends this test red at the hang guard and not hung.
    #[tokio::test]
    async fn the_hosts_look_at_a_held_cell_answers_none_at_once_and_the_workspace_once_let_go() {
        use crate::doc_sessions::held_cell;
        use chan_library::WorkspaceCellHandle;
        let (_dirs, cell, _indexer) = bound_cell();
        let handle = Arc::new(CellHandle {
            cell: Arc::clone(&cell),
            state: Weak::new(),
        });
        let look = || {
            let looking = Arc::clone(&handle);
            answered_on_a_thread(move || looking.workspace().is_some())
        };
        let mut free = Vec::new();
        let mut beside = Vec::new();
        for _ in 0..PROBES {
            let (answer, took, thread) = look();
            // Checked before the join: a look at a free cell that never
            // answers reds here rather than holding the join.
            assert_eq!(answer, Ok(true), "fixture: the look at a free cell");
            thread.join().expect("the look's thread");
            free.push(took);
            let hold = held_cell::hold(&cell);
            let (answer, took, thread) = look();
            drop(hold);
            thread.join().expect("the look's thread");
            assert_eq!(
                answer,
                Ok(false),
                "the host's look at a held workspace cell did not answer none while it was held"
            );
            beside.push(took);
        }

        let (free, beside) = (held_cell::median(free), held_cell::fastest(beside));
        assert!(
            held_cell::at_the_controls_pace(beside, free),
            "the host's look at a held workspace cell took {beside:?} at the fastest, past the pace \
             of a look at the free cell, {free:?}: it did not answer none at once"
        );
        assert!(
            handle.workspace().is_some(),
            "the host's look did not answer the workspace once the cell was let go"
        );
    }

    /// The host's reindex cancel beside a held cell returns at once and
    /// reaches no indexer, and cancels once the cell is let go. As with the
    /// look, "at once" is that it returns while the hold is still in place,
    /// and at the pace of a cancel of a free cell timed between; that cell
    /// is another one, since a cancel there reaches its indexer.
    #[tokio::test]
    async fn the_hosts_reindex_cancel_beside_a_held_cell_returns_at_once_and_cancels_once_let_go() {
        use crate::doc_sessions::held_cell;
        use chan_library::WorkspaceCellHandle;
        let (_dirs, cell, indexer) = bound_cell();
        let (_control_dirs, free_cell, _free_indexer) = bound_cell();
        let handle = Arc::new(CellHandle {
            cell: Arc::clone(&cell),
            state: Weak::new(),
        });
        let free_handle = Arc::new(CellHandle {
            cell: free_cell,
            state: Weak::new(),
        });
        let cancel = |handle: &Arc<CellHandle>| {
            let cancelling = Arc::clone(handle);
            answered_on_a_thread(move || cancelling.cancel_reindex())
        };
        let mut free = Vec::new();
        let mut beside = Vec::new();
        for _ in 0..PROBES {
            let (answer, took, thread) = cancel(&free_handle);
            // Checked before the join, as for the look.
            assert_eq!(answer, Ok(()), "fixture: the cancel of a free cell");
            thread.join().expect("the cancel's thread");
            free.push(took);
            let hold = held_cell::hold(&cell);
            let (answer, took, thread) = cancel(&handle);
            let cancelled_while_held = indexer.cancel_requested();
            drop(hold);
            thread.join().expect("the cancel's thread");
            assert_eq!(
                answer,
                Ok(()),
                "the host's reindex cancel waited for a held workspace cell"
            );
            assert!(
                !cancelled_while_held,
                "the host's reindex cancel reached the indexer of a held cell"
            );
            beside.push(took);
        }

        let (free, beside) = (held_cell::median(free), held_cell::fastest(beside));
        assert!(
            held_cell::at_the_controls_pace(beside, free),
            "the host's reindex cancel beside a held workspace cell took {beside:?} at the fastest, \
             past the pace of a cancel of a free cell, {free:?}: it did not return at once"
        );
        handle.cancel_reindex();
        assert!(
            indexer.cancel_requested(),
            "the host's reindex cancel did not cancel once the cell was let go"
        );
    }

    /// The host's calls into the tenant at `stored`, spawned ahead of a
    /// timer on a runtime of one worker: what they answered (the workspace
    /// read mounted, the open handed the mount back), and how long they and
    /// the timer behind them took from the spawn. A call that waits on the
    /// worker holds the timer back with it.
    #[cfg(unix)]
    async fn the_hosts_calls_and_a_timer(
        host: &Arc<chan_library::WorkspaceHost>,
        stored: &std::path::Path,
        config: &ServeConfig,
    ) -> ((bool, bool), Duration) {
        let started = std::time::Instant::now();
        // Scheduled first: a wait for the cell here parks the only worker,
        // and the timer behind it cannot fire.
        let calls = tokio::spawn({
            let host = Arc::clone(host);
            let stored = stored.to_path_buf();
            let config = config.clone();
            async move {
                let mounted = host.is_workspace_mounted_by_key(&stored);
                host.cancel_all_reindex();
                let handed_back = host
                    .open_or_get_registered_workspace(&stored, config)
                    .await
                    .is_ok();
                (mounted, handed_back)
            }
        });
        a_timer_behind().await;
        let answers = tokio::time::timeout(HANG_GUARD, calls)
            .await
            .expect("the host's calls did not answer")
            .expect("the host's calls");
        (answers, started.elapsed())
    }

    /// While a storage reset holds a mounted tenant's cell, the host's calls
    /// into that tenant keep no runtime worker: the workspace reads mounted
    /// by the root its registry row stores, the reindex cancel of every
    /// tenant returns, and an open of the mounted root hands the mount back
    /// without its revalidation.
    ///
    /// The reset is held past its admission by its test gate. The calls
    /// answer, and unrelated async work behind them on the runtime's only
    /// worker runs, while the gate still holds, since the test lets it go
    /// only after both, and at the pace of the same calls into the tenant
    /// before the reset, when its cell was free. Calls that make an
    /// unbounded wait for the cell hold the gate until it runs out by
    /// itself, which the test reads from its release, red and not hung;
    /// calls that wait on the worker for a while and then go on hold the
    /// timer back by that while, past the free cell's pace.
    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn the_hosts_calls_into_a_tenant_whose_cell_a_reset_holds_keep_no_worker() {
        use crate::doc_sessions::held_cell;
        use tower::ServiceExt;
        let cfg = tempfile::tempdir().expect("config dir");
        let root = tempfile::tempdir().expect("workspace root");
        let library = Library::open_at(cfg.path().join("config.toml")).expect("library");
        let stored = library
            .register_workspace(root.path())
            .expect("register workspace")
            .root_path;
        let host = Arc::new(chan_library::WorkspaceHost::new(library, route_builder()));
        let config = ServeConfig {
            addr: "127.0.0.1:0".parse().expect("address"),
            no_token: true,
            prefix: "/held".to_string(),
            idle_timeout: None,
            open_browser: false,
            search_aggression: None,
            settings_disabled: false,
            verbose: false,
        };
        host.open_or_get_registered_workspace(&stored, config.clone())
            .await
            .expect("mount the workspace");
        let mut free = Vec::new();
        for _ in 0..PROBES {
            let (answers, took) = the_hosts_calls_and_a_timer(&host, &stored, &config).await;
            assert_eq!(
                answers,
                (true, true),
                "fixture: the host's calls into the tenant before the reset"
            );
            free.push(took);
        }

        let (entered, held) = tokio::sync::oneshot::channel();
        let (release, released) = mpsc::channel();
        crate::routes::install_test_session_close_gate(&stored, entered, released);
        let reset = axum::http::Request::post("/held/api/storage/reset")
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(r#"{"mode":"workspace"}"#))
            .expect("the reset's request");
        let mut resetting = tokio::spawn(Arc::clone(&host).router().oneshot(reset));
        // Admission and teardown before the gate can take arbitrarily long
        // on a loaded host. Read its arrival, or a reset that ended without
        // arriving, rather than timing that fixture work.
        tokio::select! {
            entered = held => entered.expect("fixture: the reset's gate was dropped"),
            result = &mut resetting => panic!("fixture: the reset ended before its hold: {result:?}"),
        }

        let mut beside = Vec::new();
        let mut answers = Vec::new();
        for _ in 0..PROBES {
            let (answered, took) = the_hosts_calls_and_a_timer(&host, &stored, &config).await;
            answers.push(answered);
            beside.push(took);
        }
        let look_while_held = host.live_workspace(&stored).is_some();
        // A gate that ran out by itself has dropped its receiver.
        let let_go_by_the_test = release.send(()).is_ok();
        assert!(
            let_go_by_the_test,
            "the host's calls or unrelated async progress waited for a held workspace cell: \
             the reset's gate ran out by itself"
        );
        let reset_status = tokio::time::timeout(HANG_GUARD, resetting)
            .await
            .expect("the reset did not answer once its gate was released")
            .expect("the reset's task")
            .expect("the reset's response")
            .status();

        assert!(
            answers.iter().all(|answered| *answered == (true, true)),
            "beside a held cell: (the workspace read mounted, the open handed the mount back) \
             for each call: {answers:?}"
        );
        assert!(
            !look_while_held,
            "fixture: the cell was not held while the host's calls ran"
        );
        let (free, beside) = (held_cell::median(free), held_cell::fastest(beside));
        assert!(
            held_cell::at_the_controls_pace(beside, free),
            "the host's calls into a tenant whose cell a reset holds held unrelated async \
             work back: they and a timer took {beside:?} at the fastest, against {free:?} with the cell free"
        );
        assert_eq!(
            reset_status,
            axum::http::StatusCode::OK,
            "fixture: the reset did not complete"
        );
        assert!(
            host.live_workspace(&stored).is_some(),
            "the host's look did not answer the workspace once the reset let its cell go"
        );
        host.close_workspace("/held", true)
            .await
            .expect("close the workspace");
    }
}

#[cfg(test)]
mod bulk_transfer_construction_tests {
    use super::*;
    use crate::bulk_transfer::{BulkTransferLane, ACTIVE_CAPACITY, WAITING_CAPACITY};

    /// A launcher host ends its route layer's lane with itself. The launcher
    /// router installed as the host's root fallback holds the host; while the
    /// host kept that fallback for its own lifetime it owned itself, its
    /// route layer was never dropped, and the lane's two workers ran until
    /// the process exited. Dropping a lane joins its workers, so a lane that
    /// is gone has none left.
    #[tokio::test]
    async fn a_launcher_host_dropped_with_its_router_ends_its_lane() {
        let dir = tempfile::tempdir().expect("config dir");
        let library = Library::open_at(dir.path().join("config.toml")).expect("library");
        let lane = BulkTransferLane::new();
        let ended = Arc::downgrade(&lane);
        let host = Arc::new(WorkspaceHost::new(
            library,
            Arc::new(RouteLayer {
                extension_catalog: extensions::empty_catalog(),
                bulk_transfer: lane,
                client_sessions: chan_library::client_sessions::ClientSessions::new(),
                config_watch: config_watch::ConfigWatch::new(),
            }),
        ));
        install_launcher_root_fallback(&host, None, None);
        let app = Arc::clone(&host).router();
        assert!(
            ended.upgrade().is_some(),
            "the lane lives while its host serves"
        );

        drop(app);
        drop(host);
        assert!(
            ended.upgrade().is_none(),
            "the host's route layer and its lane outlived the host's last handle and router"
        );
    }

    /// A hosted process holds one `RouteLayer`, and both tenant constructors
    /// mint from its single `bulk_transfer` field. If that field were
    /// allocated per tenant instead, a second mounted workspace would double
    /// the machine's concurrent transfer load, which is the failure the
    /// process-wide bound exists to prevent.
    #[test]
    fn one_route_layer_holds_one_lane_for_every_tenant_it_mounts() {
        let layer = RouteLayer {
            extension_catalog: extensions::empty_catalog(),
            bulk_transfer: BulkTransferLane::new(),
            client_sessions: chan_library::client_sessions::ClientSessions::new(),
            config_watch: config_watch::ConfigWatch::new(),
        };
        // Stand in for the two tenants a hosted process mounts; both come
        // from the same field the real constructors read.
        let workspace_tenant = layer.bulk_transfer.tenant();
        let terminal_tenant = layer.bulk_transfer.tenant();

        // Fill the whole process budget from one tenant, holding every job so
        // nothing drains, then prove the sibling tenant is refused.
        let mut releases = Vec::new();
        let mut held = Vec::new();
        for _ in 0..(ACTIVE_CAPACITY + WAITING_CAPACITY) {
            let (release, park) = std::sync::mpsc::channel::<()>();
            releases.push(release);
            held.push(
                workspace_tenant
                    .submit(move |_| {
                        let _ = park.recv();
                    })
                    .expect("within the process budget"),
            );
        }

        assert!(
            terminal_tenant.submit(|_| ()).is_err(),
            "a second tenant of the same process must not get its own budget"
        );

        drop(releases);
    }
}

#[cfg(test)]
mod tenant_builder_tests {
    use super::*;
    use crate::control_socket::{transport, ControlResponse};
    use crate::route_authority::{
        test_support::mounted_routes, Verb, FALLBACK, TERMINAL_TENANT, WORKSPACE_TENANT,
    };
    use axum::http::StatusCode;
    use std::collections::BTreeSet;
    use tower::ServiceExt;

    /// One line-framed control request and its reply over a built tenant's
    /// own socket. chan-server links chan-shell without its client feature,
    /// so the frame is written by hand, as in the control socket tests.
    async fn control_round_trip(socket: &std::path::Path, request: &str) -> ControlResponse {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        tokio::time::timeout(Duration::from_secs(10), async {
            let client = transport::connect(socket)
                .await
                .expect("connect control socket");
            let (read, mut write) = client.into_split();
            write
                .write_all(format!("{request}\n").as_bytes())
                .await
                .expect("write control request");
            let mut line = String::new();
            BufReader::new(read)
                .read_line(&mut line)
                .await
                .expect("read control reply");
            serde_json::from_str(&line).expect("control response json")
        })
        .await
        .expect("control round trip timed out")
    }

    #[tokio::test]
    async fn tenant_builders_preserve_routes_and_state() {
        const CHILD: &str = "CHAN_TEST_TENANT_BUILDERS_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let caller = std::thread::current()
                .name()
                .expect("libtest caller name")
                .to_owned();
            // Config and shell discovery use process-wide caches and paths.
            let home = tempfile::tempdir().unwrap();
            let output = tokio::time::timeout(
                Duration::from_secs(60),
                tokio::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "tenant_builder_tests::tenant_builders_preserve_routes_and_state",
                        "--nocapture",
                        "--test-threads=2",
                        "--color=never",
                    ])
                    .env(CHILD, "1")
                    .env("CHAN_HOME", home.path())
                    .kill_on_drop(true)
                    .output(),
            )
            .await
            .expect("tenant builder child timed out")
            .unwrap();
            assert!(
                output.status.success(),
                "tenant builder child failed: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                stdout.contains("test result: ok. 1 passed;"),
                "tenant builder child did not run one test:\n{stdout}"
            );
            let passed = format!("test {caller} ... ok");
            assert!(
                stdout.lines().any(|line| line == passed),
                "tenant builder child did not run its caller: {caller}\n{stdout}"
            );
            // The child's markers say which fallback arm ran; surface them.
            eprint!("{}", String::from_utf8_lossy(&output.stderr));
            return;
        }

        let home = PathBuf::from(std::env::var_os("CHAN_HOME").unwrap());
        let root = tempfile::tempdir().unwrap();
        let library = Library::open_at(home.join("library.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let workspace = library.open_workspace(root.path()).unwrap();
        workspace.stop_open_recovery();
        let workspace_root = workspace.root().to_path_buf();
        let persisted_token = load_or_create_token(workspace.paths()).unwrap();
        let config = ServeConfig {
            addr: ([127, 0, 0, 1], 0).into(),
            prefix: "/builder-proof".into(),
            no_token: false,
            idle_timeout: None,
            open_browser: false,
            search_aggression: None,
            settings_disabled: false,
            verbose: false,
        };
        let mut workspace_app = build_app(
            library.clone(),
            workspace,
            &config,
            DesktopBridge::default(),
            chan_library::UnserveMode::Standalone,
            None,
        )
        .await
        .unwrap();
        let mut terminal_app = build_tenant_app(
            TenantBuild {
                library: library.clone(),
                tenant: TenantKind::Terminal {
                    session_dir: None,
                    drafts_store_root: None,
                    cwd: None,
                    token_file: None,
                },
                desktop: DesktopBridge::default(),
                unserve: chan_library::UnserveMode::Standalone,
                control_identity: None,
                bulk_transfer: crate::bulk_transfer::BulkTransferLane::new(),
                client_sessions: chan_library::client_sessions::ClientSessions::new(),
            },
            &config,
        )
        .await
        .unwrap();
        // The durable terminal: the one kind that carries a session store and
        // the Files surface.
        let session_dir = tempfile::tempdir().unwrap();
        let mut files_app = build_tenant_app(
            TenantBuild {
                library,
                tenant: TenantKind::Terminal {
                    session_dir: Some(session_dir.path().to_path_buf()),
                    drafts_store_root: None,
                    cwd: None,
                    token_file: None,
                },
                desktop: DesktopBridge::default(),
                unserve: chan_library::UnserveMode::Standalone,
                control_identity: None,
                bulk_transfer: crate::bulk_transfer::BulkTransferLane::new(),
                client_sessions: chan_library::client_sessions::ClientSessions::new(),
            },
            &config,
        )
        .await
        .unwrap();

        for (artifacts, inner, table) in [
            (
                &workspace_app,
                router(workspace_app.state.clone()),
                WORKSPACE_TENANT,
            ),
            (
                &terminal_app,
                terminal_router(terminal_app.state.clone()),
                TERMINAL_TENANT,
            ),
            (
                &files_app,
                terminal_router(files_app.state.clone()),
                TERMINAL_TENANT,
            ),
        ] {
            let expected: BTreeSet<_> = table
                .iter()
                .map(|(verb, path, _)| (*verb, format!("{}{path}", config.prefix)))
                .collect();
            // The Debug walker sees nested method routes but not the nested
            // fallback. Include that row by walking the tenant's inner router.
            let inner_routes: BTreeSet<_> = mounted_routes(&inner)
                .into_iter()
                .map(|(verb, path)| (verb, format!("{}{path}", config.prefix)))
                .collect();
            assert_eq!(inner_routes, expected);
            let mut nested_expected = expected;
            assert!(nested_expected.remove(&(Verb::Any, format!("{}{FALLBACK}", config.prefix))));
            assert_eq!(mounted_routes(&artifacts.app), nested_expected);
            assert!(artifacts.control_socket.is_some());
            assert!(artifacts.state.token.is_some());
            assert_eq!(artifacts.state.token, artifacts.token);
            // The nested walk drops the fallback row, so ask the built app for
            // a client route: `serve_static` answers with the prefixed shell,
            // or with its refusal on a checkout without a bundle, where axum's
            // own fallback would answer an empty 404.
            let response = artifacts
                .app
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .uri(format!("{}/client/route", config.prefix))
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), 1 << 20)
                .await
                .unwrap();
            let body = std::str::from_utf8(&body).unwrap();
            match status {
                StatusCode::OK => {
                    eprintln!("fallback shell exercised");
                    let meta = format!("<meta name=\"chan-prefix\" content=\"{}\">", config.prefix);
                    assert!(body.contains(&meta), "fallback served no {meta}: {body}");
                }
                StatusCode::NOT_FOUND => {
                    eprintln!("fallback shell not exercised: frontend bundle unavailable");
                    assert_eq!(
                        body,
                        "frontend bundle not built; run `cd web && npm install && npm run build`"
                    );
                }
                other => panic!("fallback answered {other}: {body}"),
            }
        }
        // Client sessions are available on every tenant, including terminals
        // with and without Files. Leadership still needs a workspace.
        let socket = |artifacts: &AppArtifacts| {
            artifacts
                .control_socket
                .as_ref()
                .unwrap()
                .socket_path()
                .to_path_buf()
        };
        match control_round_trip(&socket(&workspace_app), "{\"type\":\"session_list\"}").await {
            ControlResponse::Ok { message } => assert_eq!(message, "[]"),
            other => panic!("workspace tenant did not serve the session list: {other:?}"),
        }
        for terminal in [&terminal_app, &files_app] {
            match control_round_trip(&socket(terminal), "{\"type\":\"session_list\"}").await {
                ControlResponse::Ok { message } => assert_eq!(message, "[]"),
                other => panic!("terminal tenant did not serve the session list: {other:?}"),
            }
            match control_round_trip(
                &socket(terminal),
                "{\"type\":\"session_takeover\",\"window_id\":\"w\"}",
            )
            .await
            {
                ControlResponse::Error { message } => assert_eq!(
                    message,
                    "cs session takeover is only available in a workspace window; this is a \
                     standalone terminal. Standalone terminals have no shared session to lead."
                ),
                other => panic!("terminal tenant did not refuse leadership: {other:?}"),
            }
        }
        // The unserve scope decides what a close landing on this socket does,
        // and only a built tenant shows the choice. A close for a path nothing
        // here serves is refused before any teardown: a standalone workspace
        // names the root it serves instead of firing its shutdown signal, and
        // a standalone terminal has no teardown at all.
        let unserved = session_dir.path().to_path_buf();
        let close = serde_json::json!({ "type": "close", "path": unserved }).to_string();
        match control_round_trip(&socket(&workspace_app), &close).await {
            ControlResponse::Error { message } => assert_eq!(
                message,
                format!(
                    "this server does not serve {} (it serves {})",
                    unserved.display(),
                    workspace_root.display()
                )
            ),
            other => panic!("workspace tenant did not scope the close to its root: {other:?}"),
        }
        for terminal in [&terminal_app, &files_app] {
            match control_round_trip(&socket(terminal), &close).await {
                ControlResponse::Error { message } => assert_eq!(
                    message,
                    format!(
                        "cannot unserve {} from here: this process exposes no control-socket \
                         teardown",
                        unserved.display()
                    )
                ),
                other => panic!("terminal tenant did not refuse the close: {other:?}"),
            }
        }
        // The Files surface handed to the control socket is what lets `cs open
        // PATH` run on a terminal. Without it the request is refused with the
        // `chan serve` guidance before any window is looked at; with it, as on
        // a workspace, the request reaches the connected-window check, which
        // this never-connected window fails. Neither answer touches a window.
        // The Files terminal's answer follows the surface the builder built,
        // so a surface missing on a host that supports one is caught by the
        // state assertion below, which names it, not by this probe.
        let opened = workspace_root.join("builder-proof.md");
        let open = serde_json::json!({
            "type": "open_path",
            "window_id": "builder-proof",
            "path": opened,
        })
        .to_string();
        let not_connected = String::from("window \"builder-proof\" is not connected");
        let guidance = format!(
            "cs open is only available in a workspace window; this is a standalone terminal. \
             Run 'chan serve {}' to load it as a workspace window.",
            opened.display()
        );
        let files_answer = if files_app.state.standalone_files.is_some() {
            &not_connected
        } else {
            &guidance
        };
        for (kind, artifacts, expected) in [
            ("workspace", &workspace_app, &not_connected),
            ("terminal", &terminal_app, &guidance),
            ("files terminal", &files_app, files_answer),
        ] {
            match control_round_trip(&socket(artifacts), &open).await {
                ControlResponse::Error { message } => {
                    assert_eq!(&message, expected, "{kind}: open_path refusal")
                }
                other => panic!("{kind}: open_path probe was not refused: {other:?}"),
            }
        }
        assert!(workspace_app.mcp_bridge.is_some());
        assert!(terminal_app.mcp_bridge.is_none());
        assert!(files_app.mcp_bridge.is_none());
        assert_eq!(workspace_app.state.workspace_root, workspace_root);
        assert_eq!(workspace_app.state.token.as_ref(), Some(&persisted_token));
        assert_eq!(
            terminal_app.state.workspace_root,
            dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"))
        );
        assert_ne!(terminal_app.state.token, workspace_app.state.token);
        assert!(workspace_app
            .state
            .workspace_cell
            .try_read()
            .unwrap()
            .is_some());
        assert!(terminal_app
            .state
            .workspace_cell
            .try_read()
            .unwrap()
            .is_none());
        assert!(files_app.state.workspace_cell.try_read().unwrap().is_none());
        // Only the durable terminal carries its session store and the Files
        // surface, and the surface follows the platform gate the builder
        // applies.
        assert!(workspace_app.state.terminal_session_dir.is_none());
        assert!(workspace_app.state.standalone_files.is_none());
        assert!(terminal_app.state.terminal_session_dir.is_none());
        assert!(terminal_app.state.standalone_files.is_none());
        assert_eq!(
            files_app.state.terminal_session_dir.as_deref(),
            Some(session_dir.path())
        );
        assert_eq!(
            files_app.state.standalone_files.is_some(),
            standalone_files_supported(),
            "the Files surface follows the platform gate: a supported host builds it"
        );
        // The blob reaper is what makes an explicit window discard drop a
        // durable terminal's saved layout, and only the built tenant wires it
        // to its session directory. A layout stored under the window id in
        // both namespaces survives the kinds that install no reaper and is
        // gone once the durable terminal's registry reaps that id. The reap
        // runs the hook inline, so there is nothing to wait for.
        let blob_dir = session_dir.path();
        let files_blob_dir = terminal_blob::files_dir(blob_dir);
        terminal_blob::put(blob_dir, "builder-proof", b"{}").unwrap();
        terminal_blob::put(&files_blob_dir, "builder-proof", b"{}").unwrap();
        workspace_app
            .state
            .terminal_sessions
            .reap_window_layout("builder-proof");
        terminal_app
            .state
            .terminal_sessions
            .reap_window_layout("builder-proof");
        assert!(terminal_blob::get(blob_dir, "builder-proof")
            .unwrap()
            .is_some());
        assert!(terminal_blob::get(&files_blob_dir, "builder-proof")
            .unwrap()
            .is_some());
        files_app
            .state
            .terminal_sessions
            .reap_window_layout("builder-proof");
        assert_eq!(terminal_blob::get(blob_dir, "builder-proof").unwrap(), None);
        assert_eq!(
            terminal_blob::get(&files_blob_dir, "builder-proof").unwrap(),
            None
        );
        // Every owned task is joined on shutdown, so a flusher or reconciler
        // that falls out of the owner's list outlives its tenant.
        assert_eq!(workspace_app.tasks.task_count(), 9);
        assert_eq!(terminal_app.tasks.task_count(), 5);
        assert_eq!(files_app.tasks.task_count(), 5);
        workspace_app.tasks.shutdown().await;
        terminal_app.tasks.shutdown().await;
        files_app.tasks.shutdown().await;
    }
}

#[cfg(test)]
mod terminal_router_tests {
    use super::*;
    use crate::terminal_sessions::{
        AttachHandle, CloseReason, CreateOptions, RestartOverrides, SessionEvent,
    };
    use portable_pty::PtySize;

    const HOSTED_ENGINE_CHILD: &str = "CHAN_TEST_HOSTED_TERMINAL_ENGINE_CHILD";
    const HOSTED_ENGINE_TEST: &str =
        "terminal_router_tests::a_hosted_terminal_spawns_ghostty_over_a_stored_false";

    fn terminal_create_options(command: Option<&str>) -> CreateOptions {
        CreateOptions {
            size: PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            },
            tab_name: None,
            tab_group: None,
            window_id: None,
            mcp_env: false,
            cwd: None,
            command: command.map(str::to_owned),
            env: Default::default(),
            profile: None,
        }
    }

    async fn collect_terminal_output(
        handle: &mut AttachHandle,
        needle: &str,
        timeout: Duration,
    ) -> String {
        let deadline = Instant::now() + timeout;
        let mut out = String::new();
        while !out.contains(needle) && Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(remaining, handle.rx.recv()).await {
                Ok(Ok(SessionEvent::Output(data))) => {
                    out.push_str(&String::from_utf8_lossy(&data));
                }
                Ok(Ok(SessionEvent::Error(message))) => {
                    out.push_str(&format!("\n__ERROR__{message}\n"));
                }
                Ok(Ok(_)) => {}
                Ok(Err(_)) | Err(_) => break,
            }
        }
        out
    }

    #[tokio::test]
    async fn terminal_tenant_cwd_is_its_registry_root() {
        // A terminal tenant mounted with a cwd roots its registry there, which
        // is where its PTYs start; without one the root is the home directory.
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let library = Library::open_at(home.path().join("library.toml")).unwrap();
        let config = ServeConfig {
            addr: "127.0.0.1:0".parse().unwrap(),
            no_token: true,
            prefix: "/terminal-cwd".into(),
            idle_timeout: None,
            open_browser: false,
            search_aggression: None,
            settings_disabled: false,
            verbose: false,
        };
        let artifacts = build_tenant_app(
            TenantBuild {
                library,
                tenant: TenantKind::Terminal {
                    session_dir: None,
                    drafts_store_root: None,
                    cwd: Some(cwd.path().to_path_buf()),
                    token_file: None,
                },
                desktop: DesktopBridge::default(),
                unserve: chan_library::UnserveMode::Unsupported,
                control_identity: None,
                bulk_transfer: crate::bulk_transfer::BulkTransferLane::new(),
                client_sessions: chan_library::client_sessions::ClientSessions::new(),
            },
            &config,
        )
        .await
        .expect("build terminal app");
        assert_eq!(artifacts.state.workspace_root, cwd.path());
        assert_eq!(
            chan_library::terminal_tenant_root(None),
            dirs::home_dir().unwrap_or_else(|| PathBuf::from("/")),
            "no cwd means the home directory"
        );
    }

    /// A terminal tenant with a token file reads its token back on every
    /// build against one chan home, as a workspace tenant does; one without a
    /// file gets a fresh token per build, and `--no-token` serves none and
    /// writes nothing.
    #[tokio::test]
    async fn terminal_tenant_token_file_persists_across_builds() {
        let home = tempfile::tempdir().unwrap();
        let library = Library::open_at(home.path().join("library.toml")).unwrap();
        let token_file = home.path().join("devserver").join("terminal-token");
        let config = |no_token| ServeConfig {
            addr: "127.0.0.1:0".parse().unwrap(),
            no_token,
            prefix: "/terminal-token-file".into(),
            idle_timeout: None,
            open_browser: false,
            search_aggression: None,
            settings_disabled: false,
            verbose: false,
        };
        let build = |token_file: Option<PathBuf>, no_token: bool| {
            let library = library.clone();
            async move {
                let mut artifacts = build_tenant_app(
                    TenantBuild {
                        library,
                        tenant: TenantKind::Terminal {
                            session_dir: None,
                            drafts_store_root: None,
                            cwd: None,
                            token_file,
                        },
                        desktop: DesktopBridge::default(),
                        unserve: chan_library::UnserveMode::Unsupported,
                        control_identity: None,
                        bulk_transfer: crate::bulk_transfer::BulkTransferLane::new(),
                        client_sessions: chan_library::client_sessions::ClientSessions::new(),
                    },
                    &config(no_token),
                )
                .await
                .expect("build terminal app");
                let token = artifacts.token.clone();
                assert_eq!(artifacts.state.token, token);
                artifacts.tasks.shutdown().await;
                token
            }
        };

        assert_eq!(build(Some(token_file.clone()), true).await, None);
        assert!(!token_file.exists(), "--no-token writes no token file");

        let first = build(Some(token_file.clone()), false).await.unwrap();
        assert_eq!(std::fs::read_to_string(&token_file).unwrap(), first);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&token_file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert_eq!(build(Some(token_file.clone()), false).await.unwrap(), first);

        let fresh = build(None, false).await.unwrap();
        assert_ne!(fresh, first);
        assert_ne!(build(None, false).await.unwrap(), fresh);
    }

    /// Read `terminal_roster` frames off `events` until one lists `id` with
    /// `window_live` equal to `want`, panicking with the last entry for `id`
    /// when none does within ten seconds.
    async fn await_roster_liveness(
        events: &mut tokio::sync::broadcast::Receiver<String>,
        id: &str,
        want: bool,
        label: &str,
    ) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut last = None;
        loop {
            let frame = match tokio::time::timeout_at(deadline, events.recv()).await {
                Ok(Ok(frame)) => frame,
                Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(error)) => panic!("{label}: the event bus closed: {error}"),
                Err(_) => panic!(
                    "{label}: no terminal_roster frame listed {id} with window_live={want} \
                     within 10s; {}",
                    match &last {
                        None => "no roster frame arrived".to_string(),
                        Some(entry) => format!("the last one listed it as {entry:?}"),
                    }
                ),
            };
            let Ok(frame) = serde_json::from_str::<serde_json::Value>(&frame) else {
                continue;
            };
            if frame["type"] != "terminal_roster" {
                continue;
            }
            let entry = frame["sessions"]
                .as_array()
                .and_then(|sessions| sessions.iter().find(|entry| entry["id"] == id))
                .cloned();
            if entry
                .as_ref()
                .is_some_and(|entry| entry["window_live"] == want)
            {
                return;
            }
            last = Some(entry);
        }
    }

    /// A tenant as the builder makes it pushes the terminal roster when a
    /// session's window gains its first socket and when it loses its last one,
    /// with the session's `window_live` following, though no session changed.
    #[tokio::test]
    async fn roster_is_pushed_when_a_sessions_window_connects_or_disconnects() {
        let home = tempfile::tempdir().unwrap();
        let library = Library::open_at(home.path().join("library.toml")).unwrap();
        let config = ServeConfig {
            addr: "127.0.0.1:0".parse().unwrap(),
            no_token: true,
            prefix: "/terminal-roster-live".into(),
            idle_timeout: None,
            open_browser: false,
            search_aggression: None,
            settings_disabled: false,
            verbose: false,
        };
        let mut artifacts = build_tenant_app(
            TenantBuild {
                library,
                tenant: TenantKind::Terminal {
                    session_dir: None,
                    drafts_store_root: None,
                    cwd: Some(home.path().to_path_buf()),
                    token_file: None,
                },
                desktop: DesktopBridge::default(),
                unserve: chan_library::UnserveMode::Unsupported,
                control_identity: None,
                bulk_transfer: crate::bulk_transfer::BulkTransferLane::new(),
                client_sessions: chan_library::client_sessions::ClientSessions::new(),
            },
            &config,
        )
        .await
        .expect("build terminal app");
        let mut events = artifacts.state.events_tx.subscribe();
        let registry = artifacts.terminal_sessions.clone();
        let mut options = terminal_create_options(Some("sleep 30"));
        options.window_id = Some("w-roster-live".into());
        let session = registry
            .create(options)
            .expect("create a windowed terminal");
        let id = session.id().to_owned();

        await_roster_liveness(&mut events, &id, false, "after the create").await;
        let page = artifacts
            .state
            .window_presence
            .connect("w-roster-live", None);
        await_roster_liveness(&mut events, &id, true, "after its window connected").await;
        drop(page);
        await_roster_liveness(&mut events, &id, false, "after its window disconnected").await;

        drop(session);
        registry.close(&id, CloseReason::Explicit);
        artifacts.tasks.shutdown().await;
    }

    async fn run_hosted_engine_child() {
        // Match the repository-wide real-PTY/FS timing gate used by the route
        // and workspace tests. This child is its own process, so an in-process
        // mutex would not keep the shell probe out of their critical sections.
        let gate = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(std::env::temp_dir().join("chan-fs-timing-test.gate"))
            .expect("open PTY timing gate");
        gate.lock().expect("acquire PTY timing gate");

        let chan_home = std::env::var_os("CHAN_HOME").expect("isolated CHAN_HOME");
        let chan_home = std::path::PathBuf::from(chan_home);
        assert_eq!(
            crate::config::default_path(),
            chan_home.join("server.toml"),
            "the hosted engine test must use its isolated config store"
        );
        // What an install that chose xterm.js holds; the tenant loads the file
        // at startup and again at each spawn for the declared profiles.
        std::fs::write(
            crate::config::default_path(),
            "[terminal]\nghostty = false\n",
        )
        .expect("store the retired engine choice");

        let library = Library::open_at(chan_home.join("library.toml")).expect("open library");
        let config = ServeConfig {
            addr: "127.0.0.1:0".parse().unwrap(),
            no_token: true,
            prefix: "/terminal-hosted-proof".into(),
            idle_timeout: None,
            open_browser: false,
            search_aggression: None,
            settings_disabled: false,
            verbose: false,
        };
        let mut artifacts = build_tenant_app(
            TenantBuild {
                library,
                tenant: TenantKind::Terminal {
                    session_dir: None,
                    drafts_store_root: None,
                    cwd: None,
                    token_file: None,
                },
                desktop: DesktopBridge::default(),
                unserve: chan_library::UnserveMode::Unsupported,
                control_identity: None,
                bulk_transfer: crate::bulk_transfer::BulkTransferLane::new(),
                client_sessions: chan_library::client_sessions::ClientSessions::new(),
            },
            &config,
        )
        .await
        .expect("build terminal app");
        let registry = artifacts.terminal_sessions.clone();
        let mut original = registry
            .create(terminal_create_options(None))
            .expect("create original hosted terminal");
        let original_id = original.id().to_owned();

        original.send_input(b"printf 'EXISTING=<%s>\\n' \"$CHAN_TERMINAL\"\n");
        let existing =
            collect_terminal_output(&mut original, "EXISTING=<ghostty>", Duration::from_secs(30))
                .await;
        assert!(
            existing.contains("EXISTING=<ghostty>"),
            "a hosted shell does not carry CHAN_TERMINAL=ghostty: {existing:?}"
        );

        let mut created = registry
            .create(terminal_create_options(Some(
                "printf 'CREATED=<%s>\\n' \"$CHAN_TERMINAL\"",
            )))
            .expect("create a second hosted terminal");
        let created_out =
            collect_terminal_output(&mut created, "CREATED=<ghostty>", Duration::from_secs(30))
                .await;
        assert!(
            created_out.contains("CREATED=<ghostty>"),
            "a hosted command does not carry CHAN_TERMINAL=ghostty: {created_out:?}"
        );

        assert!(
            registry
                .restart(&original_id, RestartOverrides::default())
                .expect("restart hosted terminal"),
            "original hosted terminal disappeared before restart"
        );
        let mut restarted = registry
            .attach(&original_id, None)
            .expect("attach restarted hosted terminal");
        restarted.send_input(b"printf 'RESTARTED=<%s>\\n' \"$CHAN_TERMINAL\"\n");
        let restarted_out = collect_terminal_output(
            &mut restarted,
            "RESTARTED=<ghostty>",
            Duration::from_secs(30),
        )
        .await;
        assert!(
            restarted_out.contains("RESTARTED=<ghostty>"),
            "a restarted hosted shell does not carry CHAN_TERMINAL=ghostty: {restarted_out:?}"
        );

        registry.close(created.id(), CloseReason::Explicit);
        registry.close(&original_id, CloseReason::Explicit);
        artifacts.tasks.shutdown().await;
    }

    #[tokio::test]
    async fn a_hosted_terminal_spawns_ghostty_over_a_stored_false() {
        if std::env::var_os(HOSTED_ENGINE_CHILD).is_some() {
            run_hosted_engine_child().await;
            return;
        }

        let caller = std::thread::current()
            .name()
            .expect("libtest caller name")
            .to_owned();

        // CHAN_HOME is process-global. Run the behavioral body in an exact-
        // filtered child test process so the real default-path load/save pair
        // is isolated without racing unrelated tests in this binary.
        let home = tempfile::tempdir().expect("isolated chan home");
        let output = tokio::process::Command::new(std::env::current_exe().expect("test binary"))
            .arg("--exact")
            .arg(HOSTED_ENGINE_TEST)
            .arg("--nocapture")
            .arg("--test-threads=2")
            .arg("--color=never")
            .env(HOSTED_ENGINE_CHILD, "1")
            .env("CHAN_HOME", home.path())
            .output()
            .await
            .expect("run isolated hosted terminal test");
        assert!(
            output.status.success(),
            "isolated hosted terminal proof failed (status={}):\nstdout:\n{}\nstderr:\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains("test result: ok. 1 passed;"),
            "hosted terminal child did not run one test:\n{stdout}"
        );
        let passed = format!("test {caller} ... ok");
        assert!(
            stdout.lines().any(|line| line == passed),
            "hosted terminal child did not run its caller: {caller}\n{stdout}"
        );
    }

    // Constructing the slim terminal router asserts its routes assemble without
    // an axum conflict -- in particular the standalone-transfer pair
    // (`/api/fs/upload` POST + `/api/fs/{*path}` GET) coexisting on this
    // tenant. A conflict panics at build time, which would otherwise only
    // surface when a real standalone-terminal window opens.
    #[tokio::test]
    async fn terminal_router_assembles_with_standalone_transfer_routes() {
        let state = crate::state::test_support::make_test_state(false);
        let _router = terminal_router(state);
    }

    // The terminal tenant's transfer route re-roots its wildcard capture at
    // the filesystem root, so `/api/fs/<abs-path>` must resolve and serve
    // the absolute target. Serving real bytes through the assembled router
    // pins the capture shape the handler depends on.
    #[tokio::test]
    async fn terminal_router_serves_absolute_paths_via_wildcard_capture() {
        use axum::body::to_bytes;
        use tower::ServiceExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("probe.txt");
        std::fs::write(&file, b"wildcard capture probe").expect("write probe");

        let state = crate::state::test_support::make_test_state(false);
        let app = terminal_router(state);
        let response = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri(format!("/api/fs{}?download=1", file.display()))
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 1 << 20).await.expect("body");
        assert_eq!(&bytes[..], b"wildcard capture probe");

        // The removed `/api/files` alias answers 404 like any unknown path.
        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .uri(format!("/api/files{}?download=1", file.display()))
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::NOT_FOUND);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn workspace_and_terminal_routes_report_the_same_unreadable_path() {
        use axum::body::to_bytes;
        use std::os::unix::net::UnixListener;
        use tower::ServiceExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("not-a-readable-file.sock");
        let _listener = UnixListener::bind(&socket).expect("bind socket");
        let state = crate::state::test_support::make_test_state(false);
        let apps = [router(state.clone()), terminal_router(state)];
        let mut refusals = Vec::new();
        for app in apps {
            let response = app
                .oneshot(
                    axum::http::Request::builder()
                        .uri(format!(
                            "/api/fs{}?download=1&root=filesystem",
                            socket.display()
                        ))
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
            refusals.push((status, body));
        }
        assert_eq!(refusals[0], refusals[1]);
        assert_eq!(refusals[0].0, axum::http::StatusCode::BAD_REQUEST);
        assert!(String::from_utf8_lossy(&refusals[0].1).contains("cannot read"));
    }

    #[tokio::test]
    async fn workspace_and_terminal_routes_apply_the_same_directory_ceiling() {
        use axum::body::to_bytes;
        use tower::ServiceExt;

        const CAP: u64 = 4096;
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("over.bin"), vec![b'x'; CAP as usize + 1]).unwrap();
        let state =
            crate::state::test_support::make_test_state_with_transfer_max_bytes(false, Some(CAP));
        let apps = [router(state.clone()), terminal_router(state)];
        let mut refusals = Vec::new();
        for app in apps {
            let response = app
                .oneshot(
                    axum::http::Request::builder()
                        .uri(format!(
                            "/api/fs{}?download=1&root=filesystem",
                            dir.path().display()
                        ))
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
            refusals.push((status, body));
        }
        assert_eq!(refusals[0], refusals[1]);
        assert_eq!(refusals[0].0, axum::http::StatusCode::PAYLOAD_TOO_LARGE);
        assert!(String::from_utf8_lossy(&refusals[0].1).contains("6656 bytes exceeds"));
        assert!(String::from_utf8_lossy(&refusals[0].1).contains("4096"));
    }

    /// The shells endpoint must be reachable from the SLIM terminal router,
    /// not just the full workspace one. A terminal-only window is served by
    /// this router and is the likeliest place to want a profile picker, so a
    /// full-router-only mount would 404 in exactly the case that matters most.
    /// This is a route-wiring assertion, not a discovery one: the profile list
    /// is whatever the host has, and may legitimately be empty.
    #[tokio::test]
    async fn terminal_router_serves_the_shells_endpoint() {
        use axum::body::to_bytes;
        use tower::ServiceExt;

        let state = crate::state::test_support::make_test_state(false);
        let app = terminal_router(state);
        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/api/terminal/shells")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            axum::http::StatusCode::OK,
            "the slim terminal router must mount /api/terminal/shells",
        );
        let bytes = to_bytes(response.into_body(), 1 << 20).await.expect("body");
        let body: serde_json::Value = serde_json::from_slice(&bytes).expect("json body");
        assert!(
            body.get("profiles").and_then(|p| p.as_array()).is_some(),
            "shells response must carry a profiles array, got {body}",
        );
        // Present as a key even when nothing is configured, so the SPA can
        // distinguish "no default" from "field missing on an older server".
        assert!(body.get("default_profile").is_some());
    }
}

#[cfg(test)]
mod wildcard_capture_tests {
    use super::*;

    // api_headings and api_backlinks feed their wildcard capture verbatim
    // into graph lookups keyed by workspace-relative paths WITHOUT a leading
    // slash; a capture that included the slash would silently return empty
    // results instead of erroring. This reflector pins axum's side of that
    // contract: the catch-all capture excludes the slash separating it from
    // the route prefix.
    #[tokio::test]
    async fn wildcard_capture_excludes_the_leading_slash() {
        use tower::ServiceExt;

        let app: Router = Router::new().route(
            "/api/headings/{*path}",
            axum::routing::get(
                |axum::extract::Path(path): axum::extract::Path<String>| async move { path },
            ),
        );
        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/api/headings/notes/a.md")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 16)
            .await
            .expect("body");
        assert_eq!(&bytes[..], b"notes/a.md");
    }
}
