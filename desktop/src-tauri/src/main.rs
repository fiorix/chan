#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod auth;
mod config;
mod connection_health;
mod cs_install;
mod devserver;
mod download;
mod dropped_files;
mod dropped_paths;
mod embedded;
mod external_open;
mod gateway;
mod handoff_registrations;
mod last_window;
mod launch_paths;
mod launcher_panel;
#[cfg(target_os = "linux")]
mod linux_cli_env;
mod linux_gui_stack;
mod native_close;
mod native_dialog;
mod native_transfer;
mod open_events;
mod privacy;
mod raise;
mod registry;
mod remote_workspace;
mod revtunnel;
mod runtime_capability;
mod serve;
mod single_instance;
mod terminal_mode;
mod terminal_opacity;
mod titlebar_tabs;
mod tls;
// Reads the updater plugin's offered update, and FreeBSD builds without
// the plugin (see Cargo.toml), so the module goes with it.
#[cfg(not(target_os = "freebsd"))]
mod update_floor;
mod upload;
// Only macOS observes a wake; the tests run its schedule everywhere.
#[cfg(any(target_os = "macos", test))]
mod wake_repaint;
mod watcher;
mod window_ops;
mod window_watcher;
mod window_watcher_wiring;
mod wireguard;
mod wireguard_keys;

use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use serde::Serialize;
// MenuItemKind and the predefined-menu items are only NAMED by the
// macOS menu surgery (strip-close / About matching); the dynamic
// Window-menu rebuild iterates items without naming the kind, so
// off-macOS those imports are unused and `-D warnings` fails the Linux
// build (caught by CI, not the local macOS gate, which never compiles
// the other cfg branch).
use tauri::menu::{Menu, MenuItemBuilder, Submenu};
#[cfg(target_os = "macos")]
use tauri::menu::{MenuItemKind, PredefinedMenuItem, WINDOW_SUBMENU_ID};
use tauri::{Emitter, Manager, RunEvent, State, WebviewUrl, WebviewWindowBuilder};

use config::{ConfigStore, WindowGeometry};
use handoff_registrations::HandoffRegistrations;
use window_watcher_wiring::DevserverWatcherStop;

const SYSTEM_NOTICE: &str = "system-notice";

/// The commit this binary was built from, stamped by build.rs ("unknown"
/// outside a git checkout). The version string alone cannot identify a
/// build: the version pins bump only at release cut, so a pre-release
/// branch build and the previous release's bundle carry the same version.
/// Shown in About, logged at startup, and advertised by
/// [`native_vocabulary`], the surfaces an acceptance run looks at.
const CHAN_DESKTOP_BUILD_ID: &str = env!("CHAN_DESKTOP_BUILD_ID");
const DESKTOP_UPDATE_READY_EVENT: &str = "desktop-update-ready";

/// What the launcher's update-ready dialog needs: the version, and whether
/// the bytes are already installed on disk (macOS and the Linux AppImage
/// swap the bundle in place, so dismissing the dialog still applies it on
/// the next launch) or only downloaded and staged (Windows, where the NSIS
/// installer is the process exit and runs only when the user restarts from
/// the dialog).
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
#[derive(Debug, Clone, Serialize)]
struct DesktopUpdateReadyPayload {
    version: String,
    installed: bool,
}

/// Windows: an update the on-launch check downloaded and verified, parked
/// until the user restarts from the launcher's dialog. The installer is the
/// exit, so it never runs unasked; a dismissed dialog keeps nothing across
/// launches (the next launch downloads and asks again).
#[cfg(windows)]
pub struct PendingUpdate {
    update: tauri_plugin_updater::Update,
    bytes: Vec<u8>,
    version: String,
}

/// Reconnect hook for a rostered row whose registration moved proxy nodes:
/// fires the normal connect flow ([`connect_devserver_impl`]) for one
/// synthesized row id. Mirror of [`config::DevserverRemoveHook`], filled
/// once Tauri setup runs because gateway.rs cannot see the concrete
/// `AppHandle`.
pub type DevserverReconnectHook = Arc<dyn Fn(&str) + Send + Sync>;

/// Process-wide state. Shared via `Arc` because Tauri commands and
/// background runtime owners need the same state handle.
pub struct AppState {
    /// Shared config handle. An `Arc<Mutex<…>>` (not a bare `Mutex`) so the
    /// launcher's [`DevserverConfigRegistry`](config::DevserverConfigRegistry),
    /// installed into the embedded host, writes the SAME config the desktop's
    /// own commands and the window-config LRU do -- every full-file rewrite
    /// serializes through one lock, so a devserver CRUD can't lose an update to
    /// a concurrent window-config save.
    store: Arc<Mutex<ConfigStore>>,
    /// The embedded local workspaces this desktop mounted, each by the root
    /// its registry row stores.
    serves: Mutex<std::collections::HashSet<String>>,
    retarget_tickets: serve::RetargetTickets,
    native_closes: native_close::NativeCloses,
    gateway_404_counts: Mutex<HashMap<(String, String), u8>>,
    /// In-process chan-server host for normal local workspaces.
    /// Initialized during Tauri setup, after the async runtime is
    /// available for Tokio listener registration.
    embedded: OnceLock<embedded::EmbeddedServer>,
    /// The local window watcher's desktop-local view state,
    /// shared so the close handlers bury and unbury through the watcher. Set
    /// once when the watcher spawns.
    local_watcher_view: OnceLock<Arc<window_watcher::WatcherViewState>>,
    /// Per-live-window zoom level. Tracks the
    /// current zoom for every open webview keyed by window label so
    /// `zoom_in` / `zoom_out` / `zoom_reset` can compute the next
    /// level without spawning a JS eval round-trip to read the
    /// current. Missing entries read as 1.0 (the chan-desktop default).
    pub live_window_zooms: Mutex<HashMap<String, f64>>,
    /// The windows whose title bar hosts their page's tab bar, keyed by
    /// window label (`titlebar_tabs.rs`). Dropped on window destroy.
    pub(crate) titlebar_windows: titlebar_tabs::TitlebarWindows,
    pub(crate) privacy_titles: Mutex<HashMap<String, String>>,
    /// Windows hidden ("buried") by the OS close button, in bury order (most
    /// recent last). Watcher-managed windows close their native surface but keep
    /// their library record; a control terminal stays hidden in place. The
    /// Window menu lists each entry for reopening. Entries leave the list on
    /// unbury or final window destruction.
    pub buried_windows: Mutex<Vec<BuriedWindow>>,
    /// Native labels whose next `CloseRequested` is an explicit launcher or
    /// `cs window hide` gesture. The close handler consumes the one-shot flag and
    /// buries directly instead of showing the red-button confirmation.
    pub silent_hides: Mutex<std::collections::HashSet<String>>,
    /// Live connections to devservers, keyed by `Devserver.id`. A devserver
    /// present here is connected (the launcher polls its workspace list and
    /// can open its tenants); absent means disconnected. In memory only:
    /// the bearer token rotates, so it is re-acquired on each connect.
    pub devservers: Arc<devserver::DevserverConns>,
    /// The launcher's connected-devserver feed source. Installed on the
    /// embedded host; populated on connect and drained on disconnect. The host
    /// reads it when assembling the launcher's window + workspace lists.
    pub devserver_feed: Arc<DevserverFeed>,
    /// Per connected devserver (`Devserver.id`), the stop handle for its window
    /// watcher. Disconnect stops the watcher and closes that devserver's native
    /// windows; `mark_devserver_control_exited` retires the watcher while keeping
    /// ordinary windows for the user's reconnect or abandon decision.
    pub(crate) devserver_watchers:
        Mutex<HashMap<String, tokio::sync::watch::Sender<DevserverWatcherStop>>>,
    /// Per connected devserver (`Devserver.id`), its window-watcher view state,
    /// the devserver analog of `local_watcher_view`. The close handler buries a
    /// devserver window through it so the reconcile CLOSES
    /// the webview (drops the `/ws`) rather than hiding it alive, letting the
    /// launcher dot reflect hidden. Dropped on disconnect with the watcher.
    pub devserver_watcher_views: Mutex<HashMap<String, Arc<window_watcher::WatcherViewState>>>,
    /// Devserver windows whose remote registry DELETE has not yet been observed
    /// absent from an authoritative feed snapshot. Process-local by design: the
    /// close intent survives watcher replacement and suppresses stale records,
    /// but a desktop restart clears it.
    pub(crate) pending_window_deletes: Arc<window_watcher::PendingDeleteState>,
    /// Devserver hides not yet observed hidden or absent in a devserver feed.
    /// Unanswered hides persist beside config.json so a quit while a devserver
    /// is paused or unreachable replays on the next connect.
    pub(crate) pending_window_hides: Arc<window_watcher::PendingHideState>,
    /// Composite native labels (`{library_id}::{window_id}`) of connected-
    /// devserver windows that currently have an in-flight file transfer, as
    /// reported by each devserver's windows feed (`WindowRecord.active_transfer`).
    /// A desktop webview onto a remote devserver sees no remote `/ws` traffic, so
    /// the feed bit is the close guard's only signal that a remote window is
    /// mid-transfer (the local library answers through the embedded host instead).
    /// Volatile: each devserver feed push refreshes its library's slice.
    pub devserver_active_transfers: Mutex<std::collections::HashSet<String>>,
    /// Current scripted control run per devserver. The generation binds the
    /// prefix, watcher, and connect result so a stale run cannot emit against or
    /// overwrite a newer connect attempt.
    pub control_terminal_runs: Mutex<HashMap<String, ControlTerminalRun>>,
    /// Devservers whose control script exited (or whose connect failed) while
    /// the control terminal is still live: the connection is marked down but the
    /// control terminal is KEPT at "process exited" so the user can read the
    /// death reason. Reconnect is BLOCKED for these ids until the control
    /// terminal is closed (`close_devserver_control_terminal` clears the id), so
    /// the user has to see why it ended (or hit Reconnect, whose teardown reaps it).
    pub control_terminal_dead: Mutex<std::collections::HashSet<String>>,
    /// Monotonic generation source for scripted control runs.
    pub control_terminal_generation: std::sync::atomic::AtomicU64,
    /// Devservers with a connect request currently in flight. A second connect
    /// coalesces into the first instead of spawning another control terminal.
    pub devserver_connecting: Arc<Mutex<std::collections::HashSet<String>>>,
    /// Per synthesized row serialization for connect, trust mutation, roster
    /// revocation, and gateway cascades. Holding the async lock makes DELETE
    /// wait for an older connect to settle and then tear it down, while a
    /// connect that starts later observes the revoked policy before any entry
    /// or capability work.
    native_policy_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Monotonic policy generation per synthesized row. Connect captures it
    /// before entry work and rechecks it immediately before registration; trust
    /// revocation and roster invalidation bump it.
    native_policy_generations: Mutex<HashMap<String, u64>>,
    /// Teardown hook the launcher's
    /// [`DevserverConfigRegistry`](config::DevserverConfigRegistry) fires after an
    /// HTTP `DELETE /api/library/devservers/{id}` drops a row, so that path
    /// reaps a live connection/windows through [`teardown_devserver_connection`]
    /// (shared with `disconnect_devserver`). The registry (chan-server side) can't see the `AppHandle`,
    /// so it's installed with this shared cell and the desktop fills it (with a
    /// closure over the `AppHandle`) once Tauri setup runs.
    pub devserver_remove_hook: Arc<OnceLock<config::DevserverRemoveHook>>,
    /// The reconnect analogue of [`devserver_remove_hook`](Self::devserver_remove_hook):
    /// the roster poll (gateway.rs) detects a rostered row's registration
    /// moving proxy nodes but cannot see the concrete `AppHandle` the
    /// connect path needs, so it fires this cell after tearing the old
    /// connection down. Filled once Tauri setup runs.
    pub devserver_reconnect_hook: Arc<OnceLock<DevserverReconnectHook>>,
    /// The gateway analogue of [`devserver_remove_hook`](Self::devserver_remove_hook):
    /// HTTP `DELETE /api/library/gateways/{id}` drops a row, so that path runs
    /// the same cascade teardown the Tauri command does. Filled once Tauri
    /// setup runs.
    pub gateway_remove_hook: Arc<OnceLock<config::GatewayRemoveHook>>,
    /// The managed per-gateway runtime map: connect state, roster cache,
    /// poll handles. Shared with the config registry (its live-state
    /// projection) and every gateway operation.
    pub gateway_manager: Arc<gateway::GatewayManager>,
    /// Plain devserver rows whose raw-dial failure already ran the
    /// is-this-really-a-gateway backstop probe this run, so the probe
    /// never becomes a per-connect cost again.
    pub gateway_backstop_probed: Mutex<std::collections::HashSet<String>>,
    /// The startup legacy-row migration outcome, parked until the first
    /// launcher page load takes it and narrates it as a notice (an emit at
    /// startup would fire before the SPA subscribes). `None` when nothing
    /// migrated or once the notice went out.
    pub gateway_migration: Mutex<Option<config::GatewayMigration>>,
    /// Set when the user confirmed the quit dialog: the re-fired
    /// `ExitRequested` (from `app.exit(0)` in the dialog callback)
    /// must pass instead of prompting again.
    pub quit_confirmed: std::sync::atomic::AtomicBool,
    /// One-shot guard for the awaited embedded-tenant drain that precedes a
    /// normal exit or update restart.
    pub shutdown_started: std::sync::atomic::AtomicBool,
    /// The overlay rows the boot restore has not finished: attempts running
    /// and rows still queued. Only the restore takes a row out once its mount
    /// has published or failed, or admission finds its overlay row off. The
    /// on-set snapshot keeps each pending row on while the overlay does, so
    /// hung roots cannot turn off rows still waiting behind them on quit.
    pub restore_pending: Mutex<Vec<String>>,
    /// The permits `chan serve` handoffs register their paths under.
    handoff_registrations: HandoffRegistrations,
    /// The handoff listener, held for the process's life; a relaunch gives it
    /// up first (`single_instance::release_endpoint`).
    pub(crate) handoff_listener: Mutex<Option<chan_server::handoff::ListenerHandle>>,
    /// The endpoint claim of a handoff listener that failed to start, held in
    /// the listener's place for the process's life: a desktop that let it go
    /// would run without the lock that keeps a second launch from booting
    /// beside it (`single_instance::hold_endpoint`).
    pub(crate) unserved_endpoint: Mutex<Option<chan_server::handoff::EndpointClaim>>,
    /// The workspace window that took focus last, the one a second launch
    /// brings forward (`single_instance::come_forward`).
    pub(crate) last_focused_window: Mutex<Option<String>>,
    /// Set once the boot's restore task has ended, by which time every window
    /// the boot opens is a shown record of the library
    /// (`single_instance::BootSettled`). Until then a second launch's
    /// `Activate` opens no terminal, since the boot's own windows are on
    /// their way.
    pub(crate) boot_settled: std::sync::atomic::AtomicBool,
    /// The files macOS asked this desktop to open that wait for the boot, or
    /// for the task opening those asked for before them (`open_events`).
    pub(crate) open_events: Mutex<open_events::OpenEvents>,
    /// True while the quit-confirmation dialog is showing, so a
    /// repeated Cmd+Q doesn't stack a second dialog.
    pub quit_prompt_open: std::sync::atomic::AtomicBool,
    /// Windows: the downloaded, verified update waiting for the user to
    /// restart from the launcher's dialog (see [`PendingUpdate`]).
    #[cfg(windows)]
    pub pending_update: Mutex<Option<PendingUpdate>>,
    /// Serializes the updater's download/install across its two drivers, the
    /// on-launch check and a handoff `chan upgrade`. Both can run against the
    /// same image at once (a `chan upgrade` that launched the desktop arrives
    /// while the on-launch check is already downloading), and the plugin's
    /// in-place replace of the AppImage / staged installer must not race.
    pub update_gate: tokio::sync::Mutex<()>,
    /// The version the on-launch check already installed on disk (macOS, the
    /// AppImage), so a handoff `chan upgrade` that arrives afterwards relaunches
    /// into it instead of downloading the same payload again.
    pub update_installed_version: Mutex<Option<String>>,
    /// The terminal background opacity the windows were last told, so the
    /// config hook's call for the desktop's own write (already announced by
    /// the command that wrote it) sends nothing again. `None` until the first
    /// announcement; a window reads its first value through the command.
    pub terminal_background_opacity: Mutex<Option<u32>>,
    /// The WireGuard proxy and the tunnels behind it. Held here for the
    /// process: dropping it ends the proxy and every connection through it.
    /// `None` only in tests that build no fabric.
    pub wireguard: Option<Arc<wireguard::WireguardFabric>>,
}

impl AppState {
    /// Fresh process state over a config store: every runtime map empty,
    /// every cell unfilled. The single construction path, shared by the
    /// real app and by tests driving the gateway/devserver flows.
    pub(crate) fn with_store(store: Arc<Mutex<ConfigStore>>) -> Self {
        let pending_hides_path = store.lock().unwrap().pending_window_hides_path();
        Self {
            store,
            serves: Mutex::new(std::collections::HashSet::new()),
            retarget_tickets: serve::RetargetTickets::default(),
            native_closes: native_close::NativeCloses::default(),
            gateway_404_counts: Mutex::new(HashMap::new()),
            embedded: OnceLock::new(),
            local_watcher_view: OnceLock::new(),
            live_window_zooms: Mutex::new(HashMap::new()),
            titlebar_windows: titlebar_tabs::TitlebarWindows::default(),
            privacy_titles: Mutex::new(HashMap::new()),
            buried_windows: Mutex::new(Vec::new()),
            silent_hides: Mutex::new(std::collections::HashSet::new()),
            devservers: Arc::new(devserver::DevserverConns::default()),
            devserver_feed: Arc::new(DevserverFeed::default()),
            devserver_watchers: Mutex::new(HashMap::new()),
            devserver_watcher_views: Mutex::new(HashMap::new()),
            pending_window_deletes: Arc::new(window_watcher::PendingDeleteState::default()),
            pending_window_hides: Arc::new(window_watcher::PendingHideState::open(
                pending_hides_path,
            )),
            devserver_active_transfers: Mutex::new(std::collections::HashSet::new()),
            control_terminal_runs: Mutex::new(HashMap::new()),
            control_terminal_dead: Mutex::new(std::collections::HashSet::new()),
            control_terminal_generation: std::sync::atomic::AtomicU64::new(0),
            devserver_connecting: Arc::new(Mutex::new(std::collections::HashSet::new())),
            native_policy_locks: Mutex::new(HashMap::new()),
            native_policy_generations: Mutex::new(HashMap::new()),
            devserver_remove_hook: Arc::new(OnceLock::new()),
            devserver_reconnect_hook: Arc::new(OnceLock::new()),
            gateway_remove_hook: Arc::new(OnceLock::new()),
            gateway_manager: Arc::new(gateway::GatewayManager::default()),
            gateway_backstop_probed: Mutex::new(std::collections::HashSet::new()),
            gateway_migration: Mutex::new(None),
            quit_confirmed: std::sync::atomic::AtomicBool::new(false),
            shutdown_started: std::sync::atomic::AtomicBool::new(false),
            restore_pending: Mutex::new(Vec::new()),
            handoff_registrations: HandoffRegistrations::default(),
            handoff_listener: Mutex::new(None),
            unserved_endpoint: Mutex::new(None),
            last_focused_window: Mutex::new(None),
            boot_settled: std::sync::atomic::AtomicBool::new(false),
            open_events: Mutex::new(open_events::OpenEvents::awaiting_boot()),
            quit_prompt_open: std::sync::atomic::AtomicBool::new(false),
            #[cfg(windows)]
            pending_update: Mutex::new(None),
            update_gate: tokio::sync::Mutex::new(()),
            update_installed_version: Mutex::new(None),
            terminal_background_opacity: Mutex::new(None),
            wireguard: None,
        }
    }

    /// Hand the state the WireGuard fabric, which the Gateways projection,
    /// the registry's writes and connect reach through the gateway manager.
    pub(crate) fn with_wireguard(mut self, fabric: Arc<wireguard::WireguardFabric>) -> Self {
        if self
            .gateway_manager
            .set_wireguard(Arc::clone(&fabric))
            .is_err()
        {
            tracing::warn!("the WireGuard fabric was recorded twice");
        }
        self.wireguard = Some(fabric);
        self
    }

    fn native_policy_lock(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(
            self.native_policy_locks
                .lock()
                .unwrap()
                .entry(id.to_string())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }

    fn native_policy_generation(&self, id: &str) -> u64 {
        self.native_policy_generations
            .lock()
            .unwrap()
            .get(id)
            .copied()
            .unwrap_or(0)
    }

    fn bump_native_policy_generation(&self, id: &str) -> u64 {
        let mut generations = self.native_policy_generations.lock().unwrap();
        let generation = generations.entry(id.to_string()).or_insert(0);
        *generation = generation.saturating_add(1);
        *generation
    }
}

#[derive(Debug, Clone)]
pub struct ControlTerminalRun {
    pub generation: u64,
    pub prefix: String,
    pub script_based: bool,
}

/// One buried (hidden, not closed) window: see `AppState::buried_windows`.
#[derive(Debug, Clone)]
pub struct BuriedWindow {
    /// Tauri window label. Also the Window-menu item id suffix.
    pub label: String,
    /// The window's title at bury time (`serve::watched_window_title`'s
    /// "local / chan Window 2" behind its machine glyph, or a control
    /// terminal's "Control Terminal - box"), never privacy mode's mask
    /// (`AppState::bury_window`) -- the Window menu's last resort for the
    /// row's text.
    pub title: String,
    /// Wall-clock millis at bury time; diagnostics only (the Vec's
    /// push order is the recency authority).
    pub buried_at: u64,
}

/// Replace `library_id`'s slice of the active-transfer label set: drop every
/// entry under the `{library_id}::` prefix, then insert `active_labels`. Split
/// out as a free function so the per-library refresh is unit-testable without an
/// `AppState`. Each devserver's feed owns its own library prefix, so refreshing
/// one library never disturbs another's entries.
fn refresh_library_transfers(
    set: &mut std::collections::HashSet<String>,
    library_id: &str,
    active_labels: &[String],
) {
    let prefix = format!("{library_id}::");
    set.retain(|l| !l.starts_with(&prefix));
    set.extend(active_labels.iter().cloned());
}

impl AppState {
    /// The embedded local server, once `.setup()` has started it. The
    /// window-watcher wiring reads the library's window feed through this.
    pub(crate) fn embedded(&self) -> Option<&embedded::EmbeddedServer> {
        self.embedded.get()
    }

    /// The persisted devserver registry, built from the same shared handles
    /// the embedded library's registry uses for its HTTP surface.
    pub(crate) fn devserver_registry(&self) -> config::DevserverConfigRegistry {
        config::DevserverConfigRegistry::new(
            Arc::clone(&self.store),
            Arc::clone(&self.devserver_remove_hook),
            Arc::clone(&self.devservers),
            Arc::clone(&self.devserver_connecting),
            Arc::clone(&self.devserver_feed),
            Arc::clone(&self.gateway_manager),
        )
        .with_pending_hides(Arc::clone(&self.pending_window_hides))
    }

    /// The window watcher's view state, once the watcher has
    /// spawned. Close handlers bury/unbury local windows through it.
    pub(crate) fn local_watcher_view(&self) -> Option<&Arc<window_watcher::WatcherViewState>> {
        self.local_watcher_view.get()
    }

    /// Record the watcher's view state so close handlers can reach it. Set once.
    pub(crate) fn set_local_watcher_view(&self, view: Arc<window_watcher::WatcherViewState>) {
        let _ = self.local_watcher_view.set(view);
    }

    /// Refresh the active-transfer labels for one devserver library from a feed
    /// snapshot: drop this library's stale slice and re-add the labels the push
    /// marks `active_transfer`. Volatile per-push state -- the windows feed
    /// re-reports the bit on every change, so each push fully refreshes the slice.
    pub(crate) fn refresh_devserver_active_transfers(
        &self,
        library_id: &str,
        active_labels: &[String],
    ) {
        let mut set = self.devserver_active_transfers.lock().unwrap();
        refresh_library_transfers(&mut set, library_id, active_labels);
    }

    /// True iff the cached feed bit marks this devserver window (a composite
    /// `{library_id}::{window_id}` native label) as having an in-flight transfer.
    /// The local library answers through the embedded host instead.
    pub(crate) fn devserver_window_has_active_transfer(&self, native_label: &str) -> bool {
        self.devserver_active_transfers
            .lock()
            .unwrap()
            .contains(native_label)
    }

    /// Upsert a window's freshly-captured OS geometry into the desktop-local
    /// geometry LRU (see `config::push_window_geometry`). Keyed by the stable
    /// native window label and covers every window class. Best-effort: any I/O
    /// error is logged and dropped.
    pub fn push_window_geometry(&self, label: &str, geom: WindowGeometry) {
        let mut store = self.store.lock().unwrap();
        let mut cfg = match store.get() {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(error = %e, "loading config to push window geometry failed");
                return;
            }
        };
        config::push_window_geometry(&mut cfg, label, geom);
        if let Err(e) = store.save(&cfg) {
            tracing::warn!(error = %e, "persisting window geometry stack failed");
        }
    }

    /// Resolve the geometry to apply for `label` under `current_sig` (see
    /// `config::lookup_window_geometry`): exact-signature restore vs size-only
    /// fallback vs nothing. Read-only; `None` on a config read error (the open
    /// then falls back to the default size).
    pub fn lookup_window_geometry(
        &self,
        label: &str,
        current_sig: &str,
    ) -> Option<config::GeometryMatch> {
        let cfg = match self.store.lock().unwrap().get() {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(error = %e, "loading config to look up window geometry failed");
                return None;
            }
        };
        config::lookup_window_geometry(&cfg, label, current_sig)
    }

    /// Record `label` as buried (most recent). Re-burying a label
    /// drops its older entry first so the list holds one entry per
    /// window and recency stays truthful.
    ///
    /// `title` is what the title bar shows, which privacy mode masks. The
    /// window's own title is kept instead when privacy mode holds one, so
    /// the Window menu row reads right once privacy mode is off, even with
    /// neither the window nor its record left to ask; while privacy mode is
    /// on the menu masks every row itself.
    pub fn bury_window(&self, label: &str, title: &str) {
        let title = self
            .privacy_titles
            .lock()
            .unwrap()
            .get(label)
            .cloned()
            .unwrap_or_else(|| title.to_string());
        let mut buried = self.buried_windows.lock().unwrap();
        buried.retain(|b| b.label != label);
        buried.push(BuriedWindow {
            label: label.to_string(),
            title,
            buried_at: config::now_millis(),
        });
    }

    /// Drop `label` from the buried list (unburied or destroyed).
    /// Returns whether an entry was actually removed, so callers know
    /// if the Window menu needs a rebuild.
    pub fn remove_buried(&self, label: &str) -> bool {
        let mut buried = self.buried_windows.lock().unwrap();
        let before = buried.len();
        buried.retain(|b| b.label != label);
        buried.len() != before
    }

    /// Whether a watcher burial or pending hide keeps a destroyed window listed.
    pub(crate) fn hidden_entry_outlives_destroy(&self, label: &str) -> bool {
        if self.pending_window_hides.contains(label) {
            return true;
        }
        if label.starts_with("lib-") {
            let library_id = label.split("::").next().unwrap_or(label);
            self.devserver_feed
                .devserver_id_for_library(library_id)
                .and_then(|ds_id| {
                    self.devserver_watcher_views
                        .lock()
                        .unwrap()
                        .get(&ds_id)
                        .map(|view| view.is_buried(label))
                })
                .unwrap_or(false)
        } else {
            self.local_watcher_view()
                .map(|view| view.is_buried(label))
                .unwrap_or(false)
        }
    }

    /// Mark `label` so its next close request performs an explicit hide without
    /// the red-button confirmation. Set on the main thread just before
    /// `window.close()`; consumed by the close handler.
    pub fn mark_silent_hide(&self, label: &str) {
        self.silent_hides.lock().unwrap().insert(label.to_string());
    }

    /// Consume the silent-hide flag for `label`. One-shot: a later red-button
    /// close finds no flag and asks for confirmation as usual.
    pub fn take_silent_hide(&self, label: &str) -> bool {
        self.silent_hides.lock().unwrap().remove(label)
    }

    /// (label, title) pairs of every buried window, most recent first
    /// (Window-menu display order).
    pub fn buried_snapshot(&self) -> Vec<(String, String)> {
        self.buried_windows
            .lock()
            .unwrap()
            .iter()
            .rev()
            .map(|b| (b.label.clone(), b.title.clone()))
            .collect()
    }
}

/// The launcher's connected-devserver feed source: aggregates every
/// connected devserver's live window snapshot and cached workspace rows so the
/// embedded host merges them into the local launcher surface (one launcher lists
/// local + remote alike). Installed on the host via
/// `WorkspaceHost::install_devserver_feed`; the desktop registers a devserver on
/// connect ([`connect_devserver_impl`]) and drops it on disconnect
/// ([`teardown_devserver_connection`]). The trait reads are sync: the window
/// snapshots are the SAME `Arc<Mutex<…>>` each devserver window-watcher feed task
/// writes, and the async-fetched workspaces are served from a cache a per-devserver
/// poll task refreshes ([`spawn_devserver_workspace_poll`]).
#[derive(Default)]
pub struct DevserverFeed {
    /// Devserver id -> its live window snapshot (shared with the watcher feed task).
    windows: Mutex<HashMap<String, Arc<Mutex<window_watcher_wiring::DevserverWindowSnapshot>>>>,
    /// Devserver id -> its cached served workspaces (refreshed by the poll task).
    workspaces: Mutex<HashMap<String, Vec<chan_server::LauncherWorkspace>>>,
    /// Devserver id -> its cached pane-highlight colour (its own remote
    /// `LocalColorStore` value, refreshed by the poll task). Absent = no colour
    /// (default accent). Surfaced through `pane_color` so a devserver window's
    /// `?pane=` injects that devserver's own colour.
    colors: Mutex<HashMap<String, String>>,
    /// Devserver id -> its remote `library_id`, cached once learned from a window.
    /// `library_id_of` falls back to this so `entry_from_devserver` (the
    /// launcher's `DevserverEntry`) and the workspace poll still resolve the
    /// library_id when the live window feed is momentarily empty (no windows yet).
    /// Survives disconnect (the same devserver keeps its library_id on reconnect).
    library_ids: Mutex<HashMap<String, String>>,
    /// Devserver id -> its self-reported OS (`os` family, optional `pretty_name`),
    /// cached from the `DevserverInfo` probe at connect so `entry_from_devserver`
    /// resolves the launcher's machine icon. Like `library_ids`, it survives
    /// disconnect (the OS does not change across a reconnect).
    os: Mutex<HashMap<String, (String, Option<String>)>>,
    /// Native labels of devserver windows the desktop has LOCALLY buried.
    /// `windows()` overrides their `connected` to false so the launcher dot
    /// reflects hidden the moment they're hidden -- the desktop's bury state is the
    /// truth for the dot (a workspace window's remote `/ws` push agrees, but a
    /// standalone terminal on the shared `/terminal` tenant never pushes
    /// `connected:false`, so its dot hung without this).
    buried: Mutex<std::collections::HashSet<String>>,
    /// Devserver ids whose connection is DOWN: the control script exited, or
    /// the workspace poll finds the transport unreachable. `windows()` and
    /// `workspaces()` serve NO rows for a down devserver, so the launcher
    /// cannot offer open / hide / manage on workspaces it cannot reach. The
    /// caches stay intact underneath; the rows return the moment the flag
    /// clears (poll recovery or a fresh connect).
    down: Mutex<std::collections::HashSet<String>>,
    /// Devserver ids whose window/color FEED sockets are down (N consecutive
    /// feed reconnect failures) while the connection record still exists -- the
    /// post-sleep half-open zombie. Kept SEPARATE from `down` (the workspace
    /// poll's fresh-TCP set): the poll heals on a fresh dial every 5s and would
    /// fight a watchdog-driven bit, so the feed watchdog owns this flag and
    /// `entry_from_devserver` maps it to `DevserverStatus::Unreachable`.
    unreachable: Mutex<std::collections::HashSet<String>>,
    /// What paces every devserver feed's pings. Each connection's reading of
    /// them rides its window snapshot, so it leaves with `forget`.
    pacer: connection_health::ProbePacer,
}

impl DevserverFeed {
    /// Track a freshly-connected devserver's window snapshot so `windows()` sees
    /// it; the Arc is the one the watcher feed task mutates in place.
    fn register_windows(
        &self,
        id: String,
        snapshot: Arc<Mutex<window_watcher_wiring::DevserverWindowSnapshot>>,
    ) {
        self.windows.lock().unwrap().insert(id, snapshot);
    }

    /// Seed a devserver's remote `library_id` into the cache BEFORE its first
    /// window reaches the snapshot. The connect flow learns the id from
    /// `wait_for_devserver`'s `info` and mints the control row under it; without
    /// this seed, `library_id_of` returns `None` until a later window syncs the
    /// mapping, so the launcher cannot match the control row's `library_id` to this
    /// devserver and lists it apart, in a fallback block. Seeding here makes
    /// `entry_from_devserver` carry the real id from the FIRST render so the control
    /// row groups under its parent devserver immediately. Idempotent; a later
    /// snapshot read re-caches the same value.
    fn seed_library_id(&self, id: String, library_id: String) {
        self.library_ids.lock().unwrap().insert(id, library_id);
    }

    /// Seed a devserver's self-reported OS from the connect probe so the launcher
    /// machine icon resolves from the FIRST render rather than waiting on a later
    /// refetch. Idempotent; a reconnect re-seeds the same value.
    fn seed_os(&self, id: String, os: String, pretty_name: Option<String>) {
        self.os.lock().unwrap().insert(id, (os, pretty_name));
    }

    /// The cached OS (`os` family, optional `pretty_name`) of a devserver, or
    /// `None` before its first connect. Survives disconnect (kept by `forget`).
    fn os_of(&self, id: &str) -> Option<(String, Option<String>)> {
        self.os.lock().unwrap().get(id).cloned()
    }

    /// Drop a disconnected devserver from the per-connection feeds (windows +
    /// workspace + colour). KEEPS `library_ids` (the same
    /// devserver keeps its id on reconnect). Clears its buried-label overrides so
    /// a reconnect doesn't show its reopened windows as hidden. The control
    /// terminal is not a desktop feed record (it is a chan-library registry
    /// row); its reap is `reap_control_window` on the connect-script PTY exit /
    /// teardown, not a `forget` drop.
    fn forget(&self, id: &str) {
        self.windows.lock().unwrap().remove(id);
        self.workspaces.lock().unwrap().remove(id);
        self.colors.lock().unwrap().remove(id);
        self.down.lock().unwrap().remove(id);
        self.unreachable.lock().unwrap().remove(id);
        if let Some(library_id) = self.library_ids.lock().unwrap().get(id).cloned() {
            let prefix = format!("{library_id}::");
            self.buried
                .lock()
                .unwrap()
                .retain(|l| !l.starts_with(&prefix));
        }
    }

    /// Replace a devserver's cached workspace rows (the poll task gates this on a
    /// real change, so this just stores).
    fn set_workspaces(&self, id: String, rows: Vec<chan_server::LauncherWorkspace>) {
        self.workspaces.lock().unwrap().insert(id, rows);
    }

    /// Replace a devserver's cached colour (the colour watch gates its
    /// re-push on this). `None` clears it (the devserver has no colour set →
    /// default accent). Returns whether the stored value CHANGED, so the caller
    /// signals the library only on a real delta (the watch pushes on connect too).
    fn set_color(&self, id: String, color: Option<String>) -> bool {
        let mut colors = self.colors.lock().unwrap();
        if colors.get(&id).cloned() == color {
            return false;
        }
        match color {
            Some(c) => {
                colors.insert(id, c);
            }
            None => {
                colors.remove(&id);
            }
        }
        true
    }

    /// The remote `library_id` of a connected devserver. Learned from the live
    /// window snapshot and cached: on reconnect the snapshot can be empty for
    /// a moment (no windows yet), so fall back to the cached value -- otherwise the
    /// control record (which needs the library_id) wouldn't emit until a later
    /// window arrives.
    fn library_id_of(&self, id: &str) -> Option<String> {
        let from_snapshot = self.windows.lock().unwrap().get(id).and_then(|s| {
            s.lock()
                .unwrap()
                .windows
                .first()
                .map(|r| r.library_id.clone())
        });
        if let Some(lib) = from_snapshot {
            self.library_ids
                .lock()
                .unwrap()
                .insert(id.to_string(), lib.clone());
            return Some(lib);
        }
        self.library_ids.lock().unwrap().get(id).cloned()
    }

    /// Flip a devserver's DOWN state (connection lost / control script exited,
    /// vs recovered / reconnected). Returns whether it changed, so the caller
    /// fires the library-change signal only on a real flip.
    fn set_down(&self, id: &str, down: bool) -> bool {
        let mut set = self.down.lock().unwrap();
        if down {
            set.insert(id.to_string())
        } else {
            set.remove(id)
        }
    }

    /// Whether this devserver is marked down, so `windows()`,
    /// `workspaces()` and `tmux_connections()` serve none of its rows.
    fn is_down(&self, id: &str) -> bool {
        self.down.lock().unwrap().contains(id)
    }

    /// Flip a devserver's UNREACHABLE state (its window/color feed sockets are
    /// down while the connection record still exists). Returns whether it
    /// changed, so the caller fires the attention/library signals only on a real
    /// flip. Read by `entry_from_devserver` to render `DevserverStatus::Unreachable`.
    fn set_unreachable(&self, id: &str, unreachable: bool) -> bool {
        let mut set = self.unreachable.lock().unwrap();
        if unreachable {
            set.insert(id.to_string())
        } else {
            set.remove(id)
        }
    }

    /// Whether this devserver's feed sockets are currently marked unreachable.
    fn is_unreachable(&self, id: &str) -> bool {
        self.unreachable.lock().unwrap().contains(id)
    }

    /// A connected devserver's connection health as its window feed reads it
    /// now, or `None` with no connection registered or no face to show.
    fn connection_health(&self, id: &str) -> Option<chan_server::ConnectionHealth> {
        use connection_health::Clock;
        let snapshot = self.windows.lock().unwrap().get(id).cloned()?;
        let mut snapshot = snapshot.lock().unwrap();
        let now = connection_health::SystemClock.now();
        snapshot.health.health(now)
    }

    /// The pace every devserver feed's pings follow.
    fn probe_pace(&self) -> tokio::sync::watch::Receiver<connection_health::ProbePace> {
        self.pacer.subscribe()
    }

    /// A window of the desktop gained or lost the focus, or went away.
    fn window_focus(&self, label: &str, focused: bool) {
        self.pacer.window_focus(label, focused);
    }

    /// The Computers screen over window `host` gained or lost the keyboard,
    /// or was hidden or dropped.
    fn screen_focus(&self, host: &str, focused: bool) {
        self.pacer.screen_focus(host, focused);
    }

    /// Ask every devserver that answers its feed's ping for one now, so the
    /// Computers screen shows each card's face fresh as it shows.
    fn ping_now(&self) {
        self.pacer.ping_now();
    }

    /// Mark a devserver window LOCALLY buried (or un-buried) so `windows()`
    /// overrides its `connected`. Returns whether it changed, so the caller
    /// fires the library-change signal only on a real flip.
    fn set_buried(&self, label: &str, buried: bool) -> bool {
        let mut set = self.buried.lock().unwrap();
        if buried {
            set.insert(label.to_string())
        } else {
            set.remove(label)
        }
    }

    /// Native labels for the latest connected-devserver window snapshots. This
    /// lets launcher bridge ops resolve a bare `window_id` even when the remote
    /// window is server-hidden and has no live or locally-buried native label.
    fn window_labels(&self) -> Vec<String> {
        self.windows
            .lock()
            .unwrap()
            .values()
            .flat_map(|snapshot| {
                snapshot
                    .lock()
                    .unwrap()
                    .windows
                    .iter()
                    .map(window_watcher::native_label)
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// Current devserver window record for a composite native label, plus the
    /// owning devserver id. Used by native window actions that must rebuild a
    /// watched remote webview from the latest per-window tenant token.
    fn record_for_native_label(&self, label: &str) -> Option<(String, chan_server::WindowRecord)> {
        self.windows.lock().unwrap().iter().find_map(|(id, snap)| {
            snap.lock()
                .unwrap()
                .windows
                .iter()
                .find(|r| window_watcher::native_label(r) == label)
                .cloned()
                .map(|record| (id.clone(), record))
        })
    }

    /// The connection snapshot this native claim request is allowed to update.
    /// Retaining its Arc makes a response from a retired connection harmless.
    fn native_terminal_snapshot(
        &self,
        record: &chan_server::WindowRecord,
    ) -> Result<Arc<Mutex<window_watcher_wiring::DevserverWindowSnapshot>>, String> {
        let label = window_watcher::native_label(record);
        self.windows
            .lock()
            .unwrap()
            .values()
            .find(|snapshot| {
                snapshot
                    .lock()
                    .unwrap()
                    .windows
                    .iter()
                    .any(|row| window_watcher::native_label(row) == label)
            })
            .cloned()
            .ok_or_else(|| "window owner changed".to_string())
    }

    /// Apply an HTTP claim/Keep response without waiting for a watch frame.
    /// A newer claim from the feed wins; a replaced connection or tenant does
    /// not receive the old response. Unrelated row metadata stays untouched.
    fn set_native_terminal(
        &self,
        snapshot: &Arc<Mutex<window_watcher_wiring::DevserverWindowSnapshot>>,
        observed: &chan_server::WindowRecord,
        claim: Option<chan_server::NativeTerminalClaim>,
    ) -> Result<Option<chan_server::NativeTerminalClaim>, String> {
        let connections = self.windows.lock().unwrap();
        if !connections
            .values()
            .any(|current| Arc::ptr_eq(current, snapshot))
        {
            return Err("window owner changed".into());
        }
        let label = window_watcher::native_label(observed);
        let mut snapshot = snapshot.lock().unwrap();
        let current = snapshot
            .windows
            .iter_mut()
            .find(|row| window_watcher::native_label(row) == label)
            .filter(|row| {
                row.prefix == observed.prefix
                    && row.token == observed.token
                    && native_close::eligible_terminal(row)
            })
            .ok_or("native terminal window changed")?;
        if current.native_terminal == observed.native_terminal {
            current.native_terminal = claim;
        }
        Ok(current.native_terminal.clone())
    }

    /// Current devserver window record for a BARE `window_id`, plus the owning
    /// devserver id -- the `cs window rm` resolution, where only the id (no
    /// composite label) crosses the bridge. Window ids are random hex minted
    /// per library, so a cross-library collision is theoretical; the first
    /// match wins.
    fn record_for_window_id(&self, window_id: &str) -> Option<(String, chan_server::WindowRecord)> {
        self.windows.lock().unwrap().iter().find_map(|(id, snap)| {
            snap.lock()
                .unwrap()
                .windows
                .iter()
                .find(|r| r.window_id == window_id)
                .cloned()
                .map(|record| (id.clone(), record))
        })
    }

    /// The devserver id owning `library_id`, learned from live window snapshots
    /// or the cached library id seeded at connect. The reverse of
    /// [`library_id_of`](Self::library_id_of); window-label actions use it so a
    /// disconnect overlay still resolves after the live snapshot is hidden or
    /// retired.
    fn devserver_id_for_library(&self, library_id: &str) -> Option<String> {
        if let Some(id) = self.windows.lock().unwrap().iter().find_map(|(id, snap)| {
            snap.lock()
                .unwrap()
                .windows
                .iter()
                .any(|r| r.library_id == library_id)
                .then(|| id.clone())
        }) {
            return Some(id);
        }
        self.library_ids
            .lock()
            .unwrap()
            .iter()
            .find_map(|(id, cached)| (cached == library_id).then(|| id.clone()))
    }
}

impl chan_server::DevserverFeedSource for DevserverFeed {
    fn tmux_connections(&self) -> Vec<chan_server::TmuxConnectionRecord> {
        let down = self.down.lock().unwrap().clone();
        self.windows
            .lock()
            .unwrap()
            .iter()
            .filter(|(id, _)| !down.contains(*id))
            .flat_map(|(_, snapshot)| snapshot.lock().unwrap().tmux_connections.clone())
            .collect()
    }

    fn windows(&self) -> Vec<chan_server::WindowRecord> {
        // A DOWN devserver (script exited / transport unreachable) serves no
        // window rows at all: every launcher affordance on them (open / hide /
        // focus) needs the connection that is gone.
        let down = self.down.lock().unwrap().clone();
        let mut records: Vec<chan_server::WindowRecord> = self
            .windows
            .lock()
            .unwrap()
            .iter()
            .filter(|(id, _)| !down.contains(*id))
            .flat_map(|(_, snapshot)| snapshot.lock().unwrap().windows.clone())
            .collect();
        // While this desktop has buried a window, report it to the launcher as
        // disconnected with no holder list because the closed webview cannot
        // identify any other client's socket.
        {
            let buried = self.buried.lock().unwrap();
            if !buried.is_empty() {
                for r in records.iter_mut() {
                    if buried.contains(&window_watcher::native_label(r)) {
                        r.connected = false;
                        r.holders = None;
                    }
                }
            }
        }
        // The control terminal is not synthesized here: it is a
        // real chan-library registry row (minted by `mint_control_window` under the
        // devserver's `library_id`, `control:true`), so it already rides the
        // registry snapshot that `assemble_window_records` merges -- no desktop-side
        // append.
        records
    }

    fn workspaces(&self) -> Vec<chan_server::LauncherWorkspace> {
        // Mirror `windows()`: a DOWN devserver serves no workspace rows, so
        // the launcher cannot offer on/off/forget on workspaces it cannot
        // reach. The cache underneath survives for the recovery re-render.
        let down = self.down.lock().unwrap().clone();
        self.workspaces
            .lock()
            .unwrap()
            .iter()
            .filter(|(id, _)| !down.contains(*id))
            .flat_map(|(_, rows)| rows.clone())
            .collect()
    }

    fn pane_color(&self, library_id: &str) -> Option<String> {
        // The colour of the connected devserver owning `library_id` -- its own
        // cached `LocalColorStore` value. `WorkspaceHost::pane_color` delegates
        // here for `lib-<hex>` ids; `None` -> the editor's default accent.
        let id = self.devserver_id_for_library(library_id)?;
        self.colors.lock().unwrap().get(&id).cloned()
    }
}

/// Tag a connected devserver's workspace row as a launcher row: keyed by its
/// remote mount `prefix` and discriminated by `devserver_id` (the field the SPA
/// groups + routes on); `library_id` is the best-effort remote-library tag. The
/// remote prefix is an absolute route path (`/slug`); the `LauncherWorkspace.prefix`
/// contract is the slash-free SLUG (local + devserver alike, pinned by
/// chan-library's doc), so strip the leading slash here. The on/off/forget ops
/// round-trip that slug and [`devserver_route_prefix`] re-adds the slash for the
/// remote management API.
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

/// Refresh one connected devserver's workspace cache immediately after a
/// launcher-driven mutation. The poll loop remains the fallback for missed
/// changes, but the acting launcher should not wait up to five seconds to leave
/// a stale on/off state.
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

/// The launcher addresses a devserver workspace by its slash-free slug (the
/// `LauncherWorkspace.prefix` contract), but the devserver management API
/// (`/api/devserver/workspaces{prefix}/on`, the DELETE) addresses it as an
/// absolute route path. Re-add the leading slash for the remote call; idempotent
/// so an already-absolute prefix passes through unchanged.
fn devserver_route_prefix(slug: &str) -> String {
    if slug.starts_with('/') {
        slug.to_string()
    } else {
        format!("/{slug}")
    }
}

const DEVSERVER_CONTROL_ATTENTION_EVENT: &str = "devserver-control-attention";
const DEVSERVER_CONTROL_RESTORED_EVENT: &str = "devserver-control-restored";

/// Warm a devserver's pane-colour cache before its window watcher opens any
/// window, so a devserver window seeds its `?pane=` colour from the first
/// build instead of flashing blue until the colour watch
/// ([`window_watcher_wiring::spawn_devserver_color_watch`]) pushes its first
/// frame. The cache is keyed by devserver id and read through `pane_color` at
/// mint time; the watch keeps it live afterwards. Best-effort: a failed fetch
/// leaves the cache cold for the watch to fill and logs `failure` at debug, so
/// connect never fails on it. The local library needs no analog, since its
/// `pane_color("local")` reads the persisted desktop config directly.
async fn seed_devserver_color(
    state: &AppState,
    id: &str,
    conn: &devserver::DevserverConn,
    failure: &str,
) {
    match devserver::fetch_local_color(conn).await {
        Ok(color) => {
            state.devserver_feed.set_color(id.to_string(), color);
        }
        Err(e) => {
            tracing::debug!(devserver = %id, error = %e, "{failure}");
        }
    }
}

/// Wire a devserver's freshly spawned window watcher into the launcher: clear
/// any down flag a script death or an outage left so the rows render at once,
/// register the watcher's live window snapshot, seed the workspace list from
/// `rows` when the connect fetched them already, then start the workspace
/// poll and the colour watch on the watcher's `cancel` and keep its view and
/// stop handle, so the close handler buries windows through the view and a
/// disconnect stops the watcher's tasks, the poll and the colour watch with
/// one send. The seed sits after
/// `register_windows`, because `library_id_of` resolves through the registered
/// snapshot, and before the poll starts, so the poll's fresher list is never
/// overwritten by it.
fn wire_devserver_watcher(
    app: &tauri::AppHandle,
    state: &Arc<AppState>,
    id: &str,
    conn: devserver::DevserverConn,
    (cancel, snapshot, view): (
        tokio::sync::watch::Sender<DevserverWatcherStop>,
        Arc<Mutex<window_watcher_wiring::DevserverWindowSnapshot>>,
        Arc<window_watcher::WatcherViewState>,
    ),
    rows: Option<Vec<devserver::DevserverWorkspaceRow>>,
) {
    state.devserver_feed.set_down(id, false);
    state
        .devserver_feed
        .register_windows(id.to_string(), snapshot);
    if let Some(rows) = rows {
        let library_id = state.devserver_feed.library_id_of(id);
        let mapped = rows
            .into_iter()
            .map(|r| to_launcher_workspace(id, library_id.clone(), r))
            .collect();
        state.devserver_feed.set_workspaces(id.to_string(), mapped);
    }
    spawn_devserver_workspace_poll(
        app.clone(),
        Arc::clone(state),
        id.to_string(),
        conn.clone(),
        cancel.subscribe(),
    );
    window_watcher_wiring::spawn_devserver_color_watch(
        Arc::clone(state),
        id.to_string(),
        conn,
        cancel.subscribe(),
    );
    state
        .devserver_watcher_views
        .lock()
        .unwrap()
        .insert(id.to_string(), view);
    state
        .devserver_watchers
        .lock()
        .unwrap()
        .insert(id.to_string(), cancel);
}

/// Poll a connected devserver's served-workspace list into the feed cache so the
/// (sync) [`DevserverFeed::workspaces`] serves it without blocking on HTTP. Fires
/// [`EmbeddedServer::signal_library_change`](embedded::EmbeddedServer::signal_library_change)
/// only when the list actually changes, so the launcher re-pushes on a real
/// delta, not every tick. Stops when `cancel` leaves the running state, the same
/// signal that stops the window watcher.
///
/// The devserver's pane-highlight COLOUR is not polled here: it rides the
/// push-based `/api/library/local-color/watch` feed via
/// [`window_watcher_wiring::spawn_devserver_color_watch`]. There is no
/// `workspaces/watch` endpoint, so the workspace list is polled.
fn spawn_devserver_workspace_poll(
    app: tauri::AppHandle,
    state: Arc<AppState>,
    id: String,
    conn: devserver::DevserverConn,
    mut cancel: tokio::sync::watch::Receiver<DevserverWatcherStop>,
) {
    const POLL: std::time::Duration = std::time::Duration::from_secs(5);
    tauri::async_runtime::spawn(async move {
        let mut last_ws: Option<Vec<devserver::DevserverWorkspaceRow>> = None;
        let mut unreachable = false;
        loop {
            if (*cancel.borrow_and_update()).is_stopped() {
                return;
            }
            let mut changed = false;
            match devserver::fetch_workspaces(&conn).await {
                Ok(rows) => {
                    if unreachable && state.devservers.is_connected(&id) {
                        let _ = app.emit(DEVSERVER_CONTROL_RESTORED_EVENT, id.clone());
                    }
                    unreachable = false;
                    // Recovery: the transport answers again, so the rows the
                    // down flag hid come back in the same push.
                    if state.devserver_feed.set_down(&id, false) {
                        changed = true;
                    }
                    if last_ws.as_ref() != Some(&rows) {
                        let library_id = state.devserver_feed.library_id_of(&id);
                        let mapped = rows
                            .iter()
                            .cloned()
                            .map(|r| to_launcher_workspace(&id, library_id.clone(), r))
                            .collect();
                        state.devserver_feed.set_workspaces(id.clone(), mapped);
                        last_ws = Some(rows);
                        changed = true;
                    }
                }
                Err(e) => {
                    tracing::debug!(devserver = %id, error = %e, "polling devserver workspaces failed");
                    if !unreachable && state.devservers.is_connected(&id) {
                        let _ = app.emit(DEVSERVER_CONTROL_ATTENTION_EVENT, id.clone());
                    }
                    // The transport stopped answering: hide this devserver's
                    // workspace + window rows from the launcher immediately so
                    // the user cannot open / hide / manage windows against a
                    // connection that is gone. The caches stay; the Ok arm
                    // above restores the rows the moment the poll recovers.
                    if state.devserver_feed.set_down(&id, true) {
                        changed = true;
                    }
                    unreachable = true;
                }
            }
            if changed {
                if let Some(embedded) = state.embedded() {
                    embedded.signal_library_change();
                }
            }
            tokio::select! {
                _ = cancel.changed() => return,
                _ = tokio::time::sleep(POLL) => {}
            }
        }
    });
}

/// Register `path` with the shared embedded Library, creating the
/// directory for a fresh path, and answer the root its registry row stores,
/// the key the desktop serves the workspace and stores its windows by. It
/// is not `path` for a root whose path resolves elsewhere since the row was
/// stored, whose row keeps its root, nor for a fresh path whose parent is a
/// symlink, whose new row stores the canonical form. No workspace handle is
/// held when this returns, so the immediately-following `serve::start` can
/// mount the workspace without tripping `WorkspaceAlreadyOpen` against the
/// lifetime flock. Blocking: `register_workspace` writes the registry, so
/// callers invoke it via `spawn_blocking`.
fn register_workspace_path(
    library: &chan_workspace::Library,
    path: &Path,
) -> Result<PathBuf, String> {
    if !path.exists() {
        std::fs::create_dir_all(path)
            .map_err(|e| format!("creating workspace root {}: {e}", path.display()))?;
    }
    library
        .register_workspace(path)
        .map(|row| row.root_path)
        .map_err(|e| registration_refusal(path, &e))
}

/// The words a handoff's notice gives a registration of `path` that the
/// registry refused. `WorkspaceAlreadyOpen` is the answer for a workspace
/// this process has not let go of yet, so it reads as the retry that the
/// desktop's removal refusal reads, not as the error's own sentence, which
/// tells its reader to drop a handle that a `chan serve` user does not hold.
fn registration_refusal(path: &Path, error: &chan_workspace::ChanError) -> String {
    match error {
        chan_workspace::ChanError::WorkspaceAlreadyOpen => format!(
            "registering workspace {}: {}",
            path.display(),
            chan_server::WORKSPACE_STILL_RELEASING
        ),
        other => format!("registering workspace {}: {other}", path.display()),
    }
}

/// Snapshot every currently-mounted local workspace into the library-owned
/// workspace overlay (`~/.chan/workspaces.json`) as `on` rows, so the next boot
/// re-serves them (the boot matrix). Off workspaces are simply absent -- the CLI
/// registry surfaces them off. The handoff close (`chan close`, `chan workspace
/// forget`) and the `RunEvent::Exit` arm call this; a normal quit writes its
/// snapshot through [`snapshot_workspaces`], and a launcher toggle writes its
/// own row through the host. Best-effort: a no-op when the embedded host /
/// overlay is unavailable, never fatal to the close or the exit.
///
/// Once a normal shutdown has begun this writes nothing. Its drain takes every
/// tenant out of the host, so a snapshot taken after it, such as by a `chan
/// close` handed off meanwhile, would record every workspace off and the next
/// boot would re-serve none of them. `begin_normal_shutdown` writes the stop's
/// own snapshot through [`snapshot_workspaces`] before the drain starts.
fn persist_workspaces(state: &AppState) {
    if state
        .shutdown_started
        .load(std::sync::atomic::Ordering::SeqCst)
    {
        return;
    }
    snapshot_workspaces(state);
}

/// [`persist_workspaces`] without the shutdown check, for the snapshot a
/// normal shutdown writes before it drains the tenants.
fn snapshot_workspaces(state: &AppState) {
    let Some(embedded) = state.embedded() else {
        return;
    };
    let Some(overlay) = embedded.workspace_overlay() else {
        return;
    };
    // Reconcile against the host's ACTUAL mounted set (the registered library
    // workspaces filtered by what is mounted right now), mirroring chan-server's
    // devserver `persist_state`: a workspace unmounted out-of-band (a
    // control-socket `chan close`) leaves no desktop-side trace, so reading the
    // live mount is what keeps a closed workspace from being persisted as `on`
    // and resurrected on the next boot. Each row is matched by the root it
    // stores against the keys the host's workspace tenants store, resolving no
    // root: the handoff close, a quit and the exit run this, and one root that
    // stops answering must not hold up any of them. The shared terminal tenant
    // goes by the home directory and counts for no workspace registered there.
    // `overlay.replace` sorts by path on save.
    //
    // Every unfinished boot restore row, whether its attempt is running or
    // still queued, stays on while its overlay row is on. A quit while hung
    // roots hold attempts cannot turn off rows waiting behind them. The
    // pending set is read before the mounted one: a running row leaves after
    // its mount publishes or fails, and a queued row turned off leaves at
    // admission.
    let pending: Vec<String> = state.restore_pending.lock().unwrap().clone();
    let mut rows: Vec<chan_server::PersistedWorkspace> = embedded
        .library()
        .list_workspaces()
        .into_iter()
        .filter(|ws| embedded.is_workspace_mounted_by_key(&ws.root_path))
        .map(|ws| {
            chan_server::PersistedWorkspace::new(ws.root_path.to_string_lossy().into_owned(), true)
        })
        .collect();
    if !pending.is_empty() {
        let on = overlay.on_paths();
        for path in pending {
            if on.contains(&path) && !rows.iter().any(|row| row.path == path) {
                rows.push(chan_server::PersistedWorkspace::new(path, true));
            }
        }
    }
    // Logged after the write: stderr can block, and the reads above and the
    // replace are the window in which a concurrent close is lost.
    let on: Vec<String> = rows.iter().map(|row| row.path.clone()).collect();
    overlay.replace(rows);
    tracing::info!(on = on.len(), paths = ?on, "persisted the on workspace set");
}

fn devserver_url_token(raw: &str) -> Option<String> {
    let parsed = url::Url::parse(raw).ok()?;
    parsed
        .query_pairs()
        .find_map(|(key, value)| (key == "t").then(|| value.trim().to_string()))
        .filter(|token| !token.is_empty())
}

/// Window-menu title for a record with no live webview to read a title from (a
/// hidden watcher window is destroyed, so this is the normal case for the Hidden
/// section).
///
/// It composes what the titlebar would show ([`serve::watched_window_title`]),
/// so a window reads the same whether it is listed under Open or under
/// Hidden. A devserver's record names its machine by `devserver_name`, the
/// live connection's display name (`DevserverConn::name`), which the record
/// does not carry. With no connection to name it, the row reads the library's
/// own title for the window ([`serve::library_window_title`], what
/// `cs window list` prints there) rather than a plausible but different
/// machine; so does a devserver's control row, whose title no naming field
/// composes.
fn record_menu_title(record: &chan_server::WindowRecord, devserver_name: Option<&str>) -> String {
    if record.library_id == "local" {
        return serve::watched_window_title(record, None);
    }
    match devserver_name {
        Some(name) if !record.control => serve::watched_window_title(record, Some(name)),
        _ => serve::library_window_title(record),
    }
}

/// The display name of the connected devserver that owns `library_id`, for a
/// Window-menu row ([`record_menu_title`]); `None` for the local library and
/// for a devserver with no live connection.
fn menu_devserver_name(state: &AppState, library_id: &str) -> Option<String> {
    let devserver_id = state.devserver_feed.devserver_id_for_library(library_id)?;
    state.devservers.get(&devserver_id).map(|conn| conn.name)
}

/// Reap a devserver's control terminal: close its window AND its chan-library
/// registry row + tenant, then drop the prefix tracking so the exit watcher
/// (keyed on it) stops. Closing the control-terminal WINDOW alone doesn't stop
/// the connect script -- its `/control-N` tenant outlives the window -- so
/// `reap_control_window` reaps both (idempotent), killing the script PTY. Used
/// by explicit teardown, by an explicit user close of the control window, and
/// by the PTY-exit path once the script-backed connection has ended.
async fn reap_devserver_control_terminal(app: &tauri::AppHandle, state: &AppState, id: &str) {
    let label = serve::control_terminal_label(id);
    serve::close_window_by_label(app, &label);
    if state.remove_buried(&label) {
        rebuild_window_menu(app);
    }
    state.control_terminal_runs.lock().unwrap().remove(id);
    if let Some(embedded) = state.embedded() {
        embedded.reap_control_window(&label).await;
    }
}

/// Cancel the retarget tickets of a devserver's windows, so an attempt in
/// flight cannot navigate a window kept after its watcher retires. Tickets
/// are keyed by native label, `{library_id}::{window_id}`.
fn cancel_devserver_retargets(state: &AppState, id: &str) {
    if let Some(library_id) = state.devserver_feed.library_id_of(id) {
        state
            .retarget_tickets
            .cancel_prefix(&format!("{library_id}::"));
    }
}

/// Stop a devserver's window watcher and forget its view. The view refuses
/// Reload before the stop is sent, so a Reload from the send on answers "not
/// handled" and the page reloads itself, instead of queueing to a loop that
/// drops it on reading the stop. A Reload holding the view map finishes
/// before the view is stopped.
fn stop_devserver_watcher(state: &AppState, id: &str, stop: DevserverWatcherStop) {
    if let Some(view) = state.devserver_watcher_views.lock().unwrap().remove(id) {
        view.stop();
    }
    if let Some(cancel) = state.devserver_watchers.lock().unwrap().remove(id) {
        let _ = cancel.send(stop);
    }
}

/// Drop a devserver's live connection windows: stop its window watcher and
/// remove its workspace tenants/standalone terminals, then drop it from the
/// launcher feed. Leaves the control terminal to the caller: a live but
/// unreachable connection may keep it for attention, a clean past-grace
/// script exit reaps it through full teardown, and a failing script exit
/// keeps it at "process exited" for the death reason. Idempotent.
fn remove_devserver_windows(app: &tauri::AppHandle, state: &AppState, id: &str) {
    // Cancel the window watcher (it detaches its windows, not reap -- the
    // devserver keeps its set server-side).
    stop_devserver_watcher(state, id, DevserverWatcherStop::CloseWindows);
    // Drop it from the launcher feed and re-push so its windows + workspaces
    // leave the launcher (the watcher/poll already stopped on cancel).
    state.devserver_feed.forget(id);
    refresh_launcher(app, state);
}

/// Error marker for native access that requires an explicit trust grant.
const NATIVE_TRUST_REQUIRED: &str = "native_trust_required";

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
    let cfg = state.store.lock().unwrap().get().map_err(err)?;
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
    if state.native_policy_generation(id) != expected_generation {
        return Err("devserver native trust changed while connecting".to_string());
    }
    require_rostered_native_policy(state, gateway_id, owner, devserver_id)
}

/// Re-push the launcher feed and tell the native windows the serve set
/// changed, the pair every devserver state change ends with.
fn refresh_launcher(app: &tauri::AppHandle, state: &AppState) {
    if let Some(embedded) = state.embedded() {
        embedded.signal_library_change();
    }
    let _ = app.emit(serve::SERVES_CHANGED, ());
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
async fn revoke_devserver_native_trust(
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
    teardown_devserver_connection(app, state, id).await;
    refresh_launcher(app, state);
    Ok(())
}

/// Fully tear down a devserver: drop the connection, remove its workspace
/// windows + stop the watcher, AND reap the control terminal (which kills the
/// connect-script PTY), then refresh the launcher. The full teardown behind the
/// explicit Disconnect button (`DesktopWindowOp::DisconnectDevserver`) and the
/// launcher's HTTP-DELETE remove hook, where the connection is going away for
/// good. Idempotent; safe to call when the devserver is already disconnected.
async fn teardown_devserver_connection(app: &tauri::AppHandle, state: &AppState, id: &str) {
    state.devservers.remove(id);
    // A full teardown reaps the control terminal, so the reconnect block must
    // not outlive it: the block's invariant is that a kept "process exited"
    // terminal exists for the user to close. A stale entry here permanently
    // walls off connect with "close the control terminal ..." pointing at a
    // terminal that no longer exists.
    state.control_terminal_dead.lock().unwrap().remove(id);
    // Reap the control terminal BEFORE remove_devserver_windows fires the
    // launcher refresh, so the refresh already reflects the reaped control row.
    reap_devserver_control_terminal(app, state, id).await;
    remove_devserver_windows(app, state, id);
}

/// A script-backed devserver's control script exited (the script IS the
/// connection), or its connect failed while the control terminal is still live.
/// Mark the connection DOWN but KEEP the control terminal at "process exited" so
/// the user can read the death reason. Workspace windows are the CALLER's call:
/// this function leaves them alone, so the connect error arm keeps them open on
/// the reconnect spinner while the exit watcher closes them (via
/// `remove_devserver_windows`) before marking. Reconnect stays BLOCKED
/// (`control_terminal_dead`) until the user closes the control terminal
/// (`close_devserver_control_terminal` clears it) or hits Reconnect (whose
/// teardown reaps it). This is the counterpart to
/// `teardown_devserver_connection`, which reaps everything, and to the exit
/// watcher's within-grace clean-exit auto-reap, which reaps only the control
/// terminal. Idempotent.
fn mark_devserver_control_exited(app: &tauri::AppHandle, state: &AppState, id: &str) {
    // Keeping requires something to keep: with no current control run (a
    // concurrent close or reconnect reaped it between the caller's currency
    // check and this call) there is no terminal to hold at "process exited",
    // and marking anyway would strand the reconnect block on nothing.
    if !state.control_terminal_runs.lock().unwrap().contains_key(id) {
        return;
    }
    cancel_devserver_retargets(state, id);
    state.devservers.remove(id);
    state
        .control_terminal_dead
        .lock()
        .unwrap()
        .insert(id.to_string());
    // Retire the window watcher + workspace poll, closing tmux windows and
    // keeping ordinary windows here; the caller decides their fate (kept
    // windows drop their own `/ws` to the now-dead transport and show the DisconnectOverlay reconnect
    // spinner). Do NOT forget the feed or reap the control terminal, so the
    // launcher keeps rendering the flashing control row (a `control:true`
    // record under the devserver's `lib-` library) at "process exited".
    stop_devserver_watcher(state, id, DevserverWatcherStop::RetireKeepWindows);
    // Hide the devserver's workspace + window rows from the launcher NOW: the
    // script was the connection, so every affordance on those rows (open /
    // hide / on / off) is a doomed click while it is down. The kept control
    // row is an embedded registry row, not a feed row, so it still renders
    // the death reason; the signal below pushes the trimmed feed.
    state.devserver_feed.set_down(id, true);
    // Flash the launcher's control row. The label ("connection closed" vs "not
    // responding") is the launcher's call, keyed on the devserver's now-`false`
    // connected status; this event only drives the flash.
    let _ = app.emit(DEVSERVER_CONTROL_ATTENTION_EVENT, id.to_string());
    refresh_launcher(app, state);
}

/// The user explicitly closed the control terminal window. This is different
/// from the connect script exiting inside an otherwise open terminal: the row
/// should leave the launcher, not linger flashing for attention.
async fn close_devserver_control_terminal(app: &tauri::AppHandle, state: &AppState, id: &str) {
    let was_connected = state.devservers.is_connected(id);
    if was_connected {
        state.devservers.remove(id);
    }
    // Closing a dead control terminal (the user read the death reason) clears the
    // reconnect block: the devserver is now ready to connect again.
    state.control_terminal_dead.lock().unwrap().remove(id);
    reap_devserver_control_terminal(app, state, id).await;
    if was_connected {
        remove_devserver_windows(app, state, id);
    } else if let Some(embedded) = state.embedded() {
        embedded.signal_library_change();
    }
}

/// Bounded backoff between failed devserver hide posts while the devserver
/// stays connected (covering up to the 90s watch keepalive deadline even on
/// immediate 5xx responses). Reconnects start a fresh round on the first feed
/// frame.
const PENDING_HIDE_RETRY_DELAYS: &[std::time::Duration] = &[
    std::time::Duration::from_secs(1),
    std::time::Duration::from_secs(2),
    std::time::Duration::from_secs(4),
    std::time::Duration::from_secs(5),
    std::time::Duration::from_secs(5),
    std::time::Duration::from_secs(5),
    std::time::Duration::from_secs(5),
    std::time::Duration::from_secs(5),
    std::time::Duration::from_secs(5),
    std::time::Duration::from_secs(5),
    std::time::Duration::from_secs(5),
    std::time::Duration::from_secs(5),
    std::time::Duration::from_secs(5),
    std::time::Duration::from_secs(5),
    std::time::Duration::from_secs(5),
    std::time::Duration::from_secs(5),
    std::time::Duration::from_secs(5),
    std::time::Duration::from_secs(5),
    std::time::Duration::from_secs(5),
    std::time::Duration::from_secs(5),
];

/// Retry an unanswered devserver hide after an initial visibility failure until
/// the devserver accepts it, the intent is cancelled/superseded/settled, the
/// devserver disconnects, or the round's bounded schedule finishes.
async fn retry_pending_window_hide(
    devservers: Arc<devserver::DevserverConns>,
    pending_hides: Arc<window_watcher::PendingHideState>,
    devserver_id: String,
    hide: window_watcher::PendingHide,
    retry_gen: u64,
    retry_delays: &[std::time::Duration],
) {
    for &delay in retry_delays {
        tokio::time::sleep(delay).await;
        if !pending_hides.is_active_retry(&hide.label, retry_gen) {
            return;
        }
        let Some(conn) = devservers.get(&devserver_id) else {
            return;
        };
        if post_devserver_window_visibility(
            &conn,
            &hide.window_id,
            &hide.label,
            true,
            &pending_hides,
            Some(retry_gen),
        )
        .await
        {
            return;
        }
    }
}

/// Post a window's visibility to its devserver. A successful hide marks its
/// pending intent answered (gated on `retry_gen` when provided), which stops
/// later feed retries; a refused post leaves the intent available for the next
/// retry. Returns whether the devserver accepted the request.
async fn post_devserver_window_visibility(
    conn: &devserver::DevserverConn,
    window_id: &str,
    label: &str,
    hidden: bool,
    pending_hides: &window_watcher::PendingHideState,
    retry_gen: Option<u64>,
) -> bool {
    match devserver::set_window_visibility(conn, window_id, hidden).await {
        Ok(()) if hidden => {
            match retry_gen {
                Some(retry_gen) => {
                    pending_hides.mark_answered_for_retry(label, retry_gen);
                }
                None => pending_hides.mark_answered(label),
            }
            true
        }
        Ok(()) => true,
        Err(error) => {
            tracing::debug!(window = %label, %error, "persisting devserver window visibility failed");
            false
        }
    }
}

/// Persist a window's `hidden` visibility to its OWNING
/// registry, routed by the native label's library. Called at the bury
/// (`hidden=true`) and unbury (`hidden=false`) chokepoints -- BOTH the native
/// red-dot close AND the SPA SHOW/HIDE toggle (bridge `/hide`+`/open`) funnel
/// through them -- so a connect MIRRORS the persisted layout. The in-memory
/// `buried` set gives immediate local feedback. A devserver hide also has a
/// persisted pending intent until its feed reads the record hidden or absent,
/// with bounded retries while connected. A successful hide post marks that
/// intent answered to stop later retries.
fn persist_window_hidden(state: &AppState, label: &str, hidden: bool) {
    // Control terminal: its registry row's `window_id` IS the full label
    // (`control_terminal_label`), minted into the LOCAL embedded library.
    if label.starts_with("control-terminal-") {
        if let Some(embedded) = state.embedded() {
            let _ = embedded.set_window_hidden(label, hidden);
        }
        return;
    }
    // LOCAL window: embedded registry, `window_id` = the part after `local::`.
    if let Some(window_id) = label.strip_prefix("local::") {
        if let Some(embedded) = state.embedded() {
            let _ = embedded.set_window_hidden(window_id, hidden);
        }
        return;
    }
    // DEVSERVER window (`lib-<hex>::<window_id>`): the devserver owns its registry,
    // so persist there via its `/visibility` route. Async HTTP, and the bury/
    // unbury chokepoints are sync, so fire-and-forget; the feed round-trip
    // reflects the new visibility.
    if let Some((library_id, window_id)) = label.split_once("::") {
        if let Some(ds_id) = state.devserver_feed.devserver_id_for_library(library_id) {
            if let Some(conn) = state.devservers.get(&ds_id) {
                let window_id = window_id.to_string();
                let label = label.to_string();
                if hidden {
                    let _ = spawn_devserver_hide_with_delays(
                        Arc::clone(&state.devservers),
                        Arc::clone(&state.pending_window_hides),
                        conn,
                        window_watcher::PendingHide { label, window_id },
                        PENDING_HIDE_RETRY_DELAYS,
                    );
                } else {
                    let pending_hides = Arc::clone(&state.pending_window_hides);
                    tauri::async_runtime::spawn(async move {
                        post_devserver_window_visibility(
                            &conn,
                            &window_id,
                            &label,
                            false,
                            &pending_hides,
                            None,
                        )
                        .await;
                    });
                }
            }
        }
    }
}

/// Poll a devserver's info endpoint until it answers or the budget runs out.
/// The connect script may take a moment to bring the devserver up, or prompt
/// for credentials in the control terminal, so the wait is generous; a
/// refused connection fails fast, so most attempts cost only the backoff.
///
/// `abort` is checked before every attempt: for a scripted devserver the
/// caller passes the control-run liveness probe, so the connect attempt fails
/// within one backoff of the script FAILING instead of spinning out the whole
/// budget against a transport that can never come up (the launcher's Connect
/// button rides `devserver_connecting`, so a spun-out wait pins the spinner
/// for the full budget). A clean script return does not abort: a daemonizing
/// script exits 0 with the devserver up, so the dial is the arbiter there.
/// No-script connects pass a probe that never fires.
async fn wait_for_devserver(
    host: &str,
    port: u16,
    abort: impl Fn() -> Option<ConnectDevserverError>,
) -> Result<devserver::DevserverInfo, ConnectDevserverError> {
    const MAX_ATTEMPTS: usize = 20;
    const BACKOFF: std::time::Duration = std::time::Duration::from_millis(1500);
    let mut last_err = String::new();
    for attempt in 1..=MAX_ATTEMPTS {
        if let Some(e) = abort() {
            return Err(e);
        }
        match devserver::fetch_info(host, port).await {
            Ok(info) => return Ok(info),
            Err(e) => {
                last_err = e;
                if attempt < MAX_ATTEMPTS {
                    tokio::time::sleep(BACKOFF).await;
                }
            }
        }
    }
    Err(format!("devserver {host}:{port} did not come up in time ({last_err})").into())
}

#[derive(Debug)]
enum ConnectDevserverError {
    ControlTerminated(String),
    Other(String),
}

impl ConnectDevserverError {
    fn message(self) -> String {
        match self {
            Self::ControlTerminated(message) | Self::Other(message) => message,
        }
    }

    fn control_terminated(&self) -> bool {
        matches!(self, Self::ControlTerminated(_))
    }
}

impl From<String> for ConnectDevserverError {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

impl From<&str> for ConnectDevserverError {
    fn from(message: &str) -> Self {
        Self::Other(message.to_string())
    }
}

/// Poll a control terminal's output until the connect script's devserver
/// prints its `token=` line, or the budget runs out. The script may take a
/// moment, or prompt for credentials in the terminal, so the wait is
/// generous.
async fn scrape_control_terminal_token(
    app: &tauri::AppHandle,
    state: &AppState,
    control_label: &str,
    id: &str,
    generation: u64,
    prefix: &str,
) -> Result<String, ConnectDevserverError> {
    let Some(embedded) = state.embedded() else {
        return Err("embedded local server is unavailable".into());
    };
    const MAX_ATTEMPTS: usize = 40;
    const BACKOFF: std::time::Duration = std::time::Duration::from_millis(1500);
    // `build_workspace_window_with_completion` registers the control window on
    // the main thread AFTER its spawn returns, so the first poll(s) here can run
    // before the window exists. Latch once we've seen it, so a later
    // disappearance reads as a user close (below) rather than the build race.
    let mut window_seen = false;
    for _ in 0..MAX_ATTEMPTS {
        if !control_run_is_current(state, id, generation, prefix) {
            return Err(ConnectDevserverError::ControlTerminated(
                "the control terminal was closed or replaced before the devserver connected".into(),
            ));
        }
        // The scrollback is read BEFORE the exit probe: a daemonizing connect
        // script prints the token and returns inside a single poll window, and
        // a token it already printed must win over the exit that follows it.
        // The exit probe below then only fails scripts that died with no token
        // to show.
        if let Some(token) = devserver::scrape_token(&embedded.read_control_terminal_output(prefix))
        {
            return Ok(token);
        }
        // No token, and the connect script's PTY has exited: a failed
        // connect (bad credentials, script error, a ^C-killed script). Fail fast
        // instead of waiting out the full backoff budget, so the launcher
        // surveys (abandon/edit/retry) promptly rather than sticking on
        // "connecting". The exit status is the tenant's, independent of the
        // control window, so this also catches the script dying in place.
        if let Some(exit) = embedded.control_terminal_exit(prefix) {
            return Err(ConnectDevserverError::ControlTerminated(format!(
                "the devserver connect script exited ({exit}) before the connection was established"
            )));
        }
        // The user closed the control terminal (^W / red button) before it
        // connected. A window close does NOT reap the tenant -- the PTY outlives
        // it (client WS detach keeps it warm), so `control_terminal_exit` above
        // stays None and we'd otherwise strand on "connecting" until the budget
        // runs out. Abort so the SAME failure survey fires at once. Gated on
        // `window_seen` to ride out the build race above.
        match app.get_webview_window(control_label) {
            Some(_) => window_seen = true,
            None if window_seen => {
                return Err(ConnectDevserverError::ControlTerminated(
                    "the control terminal was closed before the devserver connected".to_string(),
                ));
            }
            None => {}
        }
        tokio::time::sleep(BACKOFF).await;
    }
    Err("the devserver did not print its token in the control terminal in time".into())
}

/// Whether the recorded control-terminal run for `id` is still the
/// script-based run this connect attempt started (same generation and
/// prefix), so a replaced attempt stops instead of wiring a stale terminal.
fn control_run_is_current(state: &AppState, id: &str, generation: u64, prefix: &str) -> bool {
    state
        .control_terminal_runs
        .lock()
        .unwrap()
        .get(id)
        .map(|run| run.generation == generation && run.prefix == prefix && run.script_based)
        .unwrap_or(false)
}

/// Whether a control script's exit is CLEAN (status 0). A daemonizing connect
/// script (for example `chan devserver join`) prints the token,
/// detaches the server, and returns 0 on every healthy connect, so a clean
/// exit means "the script finished its job", never "read what failed here".
/// Anything else (a non-zero status, a signal, an unknown status) is a
/// failure.
fn control_script_exit_is_clean(exit: &chan_server::TerminalExit) -> bool {
    matches!(exit, chan_server::TerminalExit::Code { code: 0 })
}

/// Refuse to continue a connect whose control run was replaced or whose
/// connect script exited unclean; a clean exit is a daemonizing script
/// returning, not a death.
fn ensure_control_run_live(
    state: &AppState,
    id: &str,
    generation: u64,
    prefix: &str,
) -> Result<(), ConnectDevserverError> {
    if !control_run_is_current(state, id, generation, prefix) {
        return Err("the devserver connect attempt was replaced".into());
    }
    if let Some(exit) = state
        .embedded()
        .and_then(|e| e.control_terminal_exit(prefix))
    {
        // A clean return is not a death: a daemonizing connect script exits 0
        // once the devserver is detached, while the connect flow is still
        // dialing. Whether the transport survived the script is the dial's
        // call, not this probe's.
        if !control_script_exit_is_clean(&exit) {
            return Err(ConnectDevserverError::ControlTerminated(format!(
                "the devserver connect script exited ({exit})"
            )));
        }
    }
    Ok(())
}

/// Watch a scripted devserver's control-terminal PTY from the moment its prefix
/// is registered. The script IS the connection for a persistent transport
/// (`ssh -N`, `limactl shell ... chan devserver join`), so what its exit
/// means depends on how and when it ended:
///
/// - CLEAN (status 0) while the connect flow is still in flight: healthy vs
///   failed is unknowable until that flow resolves (the startup race: a
///   daemonizing script can return before the connection is recorded), so
///   judgment is deferred.
/// - CLEAN with the connection up, within `CLEAN_EXIT_GRACE` of the
///   connection registering: the daemonize handshake (`chan devserver
///   --service=chan` prints the token, detaches the server, and returns 0 on
///   every healthy connect). A clean exit carries no death reason worth
///   reading, so the control terminal is auto-reaped; the connection, its
///   windows, and reconnect are untouched.
/// - CLEAN with the connection up, past the grace: the script was the
///   transport and its return ends the connection (a ^C forwarded into
///   `limactl shell` kills the remote, which exits 0, relayed as a clean
///   exit), so the whole connection tears down: conn dropped, control
///   terminal reaped, workspace windows closed, launcher shows.
/// - Anything else (a non-zero status, a signal, or a clean exit with no
///   connection to show for it): the connection stops and its workspace
///   windows close, but the control terminal is KEPT at "process exited"
///   (`mark_devserver_control_exited`) so the user can read the death reason;
///   reconnect stays blocked until they close it. A non-responsive but
///   still-running script is handled by the workspace poll attention path
///   instead.
///
/// Stops without firing once this watcher's control terminal is no longer the
/// devserver's current one: a disconnect/forget removes the prefix (and reaps
/// the tenant), and a fresh connect replaces it -- either way that exit is not a
/// surprise THIS watcher owns, so it must not double-emit or fire against a
/// reconnected session.
fn spawn_control_terminal_exit_watcher(
    app: tauri::AppHandle,
    state: Arc<AppState>,
    id: String,
    prefix: String,
    generation: u64,
    script_based: bool,
) {
    tauri::async_runtime::spawn(async move {
        const POLL: std::time::Duration = std::time::Duration::from_millis(1000);
        // A clean exit within this window of the connection registering reads
        // as the daemonize handshake returning; a clean exit past it means the
        // script was the transport and the connection is over.
        const CLEAN_EXIT_GRACE: std::time::Duration = std::time::Duration::from_secs(10);
        loop {
            if !control_run_is_current(&state, &id, generation, &prefix) {
                return;
            }
            let exited = state
                .embedded()
                .and_then(|e| e.control_terminal_exit(&prefix));
            let Some(exit) = exited else {
                tokio::time::sleep(POLL).await;
                continue;
            };
            if !script_based {
                return;
            }
            let clean = control_script_exit_is_clean(&exit);
            // The startup race: a daemonizing script returns cleanly while the
            // connect flow is still recording the connection, so healthy vs
            // failed is unknowable until that flow resolves. Keep polling (the
            // connect's own budgets bound the wait). Checked BEFORE the
            // connected gate below: reaping mid-connect would fail the
            // in-flight attempt's liveness checks and tear down a connect that
            // was about to land.
            if clean && state.devserver_connecting.lock().unwrap().contains(&id) {
                tokio::time::sleep(POLL).await;
                continue;
            }
            if !control_run_is_current(&state, &id, generation, &prefix) {
                return;
            }
            if clean && state.devservers.is_connected(&id) {
                // The registration age tells the two clean endings apart:
                // within the grace this is the daemonize handshake returning
                // (the detached server carries the connection on), past it the
                // script was the transport and its return ends the connection.
                // A conn racing away between the gate above and this read
                // yields None and lands on the (idempotent) full disconnect.
                let within_grace = state
                    .devservers
                    .registered_elapsed(&id)
                    .is_some_and(|age| age <= CLEAN_EXIT_GRACE);
                if within_grace {
                    tracing::info!(
                        devserver = %id,
                        "control script exited cleanly within the connect grace; reaping the control terminal"
                    );
                    reap_devserver_control_terminal(&app, &state, &id).await;
                    refresh_launcher(&app, &state);
                    return;
                }
                tracing::info!(
                    devserver = %id,
                    "control script exited cleanly past the connect grace; disconnecting the devserver"
                );
                teardown_devserver_connection(&app, &state, &id).await;
                return;
            }
            tracing::info!(
                devserver = %id,
                exit = %exit,
                "control script exited without a healthy connection; closing windows, keeping control terminal"
            );
            // Close the workspace windows FIRST, while the window watcher is
            // still registered: the removal closes watcher-driven windows by
            // cancelling that watcher with CloseWindows, and the mark below
            // retires the same watcher KEEPING its windows. Composed the other
            // way round the retire wins and the windows stay open against a
            // dead transport.
            remove_devserver_windows(&app, &state, &id);
            mark_devserver_control_exited(&app, &state, &id);
            return;
        }
    });
}

/// Connect to a configured devserver: run its connect script in a control
/// terminal (when one is set), acquire its bearer token, confirm it answers,
/// record the connection and mirror its windows. The desktop opens no devserver
/// terminal on connect. The control terminal stays open while its script runs
/// and hides on success only when the row's auto-hide option is set. A stored
/// write-only token from the devserver Address wins after the script starts,
/// so a tunnel script can be just `ssh -N`. Without a stored token, scripted
/// connects scrape `CHAN_DEVSERVER_TOKEN=...` from the control terminal;
/// no-script local connects read
/// `~/.chan/devserver/config.json`. Once connected the launcher polls the
/// devserver's workspace list.
///
/// Driven over the desktop bridge: the launcher's Connect button fires
/// `POST /api/library/devservers/{id}/connect` → `DesktopWindowOp::ConnectDevserver`
/// → `window_ops`, which calls this. This connect action has no
/// `#[tauri::command]` wrapper; the launcher also invokes narrow app commands.
async fn connect_devserver_impl(
    app: tauri::AppHandle,
    state: Arc<AppState>,
    id: String,
) -> Result<(), String> {
    // Idempotency: a re-Connect on an already-connected devserver is a
    // no-op, not an error. Without this the second connect re-ran the control
    // terminal + scrape, which raced the live one ("control terminal was closed
    // before the devserver connected").
    if state.devservers.is_connected(&id) {
        return Ok(());
    }
    // A dead control terminal blocks reconnect: the user must close it (read the
    // death reason) first, or use Reconnect (whose teardown reaps it, clearing
    // this before it dials). The block is only honored while its terminal actually
    // exists: a stale entry whose window is gone (any residual race that strands
    // the flag) self-heals here instead of walling off connect with an
    // instruction the user cannot follow.
    if state.control_terminal_dead.lock().unwrap().contains(&id) {
        if app
            .get_webview_window(&serve::control_terminal_label(&id))
            .is_some()
        {
            return Err(
                "close the control terminal to see why the connection ended, then reconnect"
                    .to_string(),
            );
        }
        state.control_terminal_dead.lock().unwrap().remove(&id);
    }
    {
        let mut connecting = state.devserver_connecting.lock().unwrap();
        if !connecting.insert(id.clone()) {
            return Ok(());
        }
    }
    refresh_launcher(&app, &state);
    let result =
        match connect_devserver_impl_inner(app.clone(), Arc::clone(&state), id.clone()).await {
            Ok(()) => Ok(()),
            Err(e) => {
                // A failed raw dial on a plain row may mean "this URL is a
                // gateway" (ruling out offline rows is impossible here);
                // the one-time backstop probe answers that out-of-band.
                if !id.starts_with("gw:") {
                    spawn_gateway_backstop_probe(&app, &state, &id);
                }
                let control_terminated = e.control_terminated();
                let message = e.message();
                // ControlTerminated covers two very different endings, told
                // apart by whether the control WINDOW is still up:
                //   - the user closed the window mid-connect: nothing to keep,
                //     tear the attempt down (the survey offers retry/edit).
                //   - the script exited inside a still-open terminal: keep it
                //     at "process exited". The exit watcher usually marks this
                //     first (its poll outruns the scrape backoff); routing the
                //     scrape's error to teardown here reaped the terminal the
                //     watcher just chose to keep, and left the watcher's
                //     reconnect block pointing at nothing.
                let control_window_live = app
                    .get_webview_window(&serve::control_terminal_label(&id))
                    .is_some();
                if control_terminated && !control_window_live {
                    teardown_devserver_connection(&app, &state, &id).await;
                } else if state
                    .control_terminal_runs
                    .lock()
                    .unwrap()
                    .contains_key(&id)
                {
                    // The control script exited inside a still-open terminal, or
                    // the connect failed with its script still live (for example
                    // `ssh -N` up, but the devserver behind it is a wrong
                    // protocol or slow to answer): keep the control terminal so
                    // the user can read the failure, and block reconnect until
                    // they close it.
                    mark_devserver_control_exited(&app, &state, &id);
                } else {
                    // No control terminal to keep (a no-script devserver, or the
                    // failure predates the control run): drop the conn + windows.
                    state.devservers.remove(&id);
                    remove_devserver_windows(&app, &state, &id);
                }
                Err(message)
            }
        };
    state.devserver_connecting.lock().unwrap().remove(&id);
    refresh_launcher(&app, &state);
    result
}

/// Split the gateway proxy origin into the host and port the tunnel dials.
fn origin_host_port(origin: &str) -> Result<(String, u16), ConnectDevserverError> {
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

/// The name shown for a gateway: its configured label, else the gateway URL's
/// host, else the proxy origin's host, else the raw gateway URL.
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

/// How long a gateway connect waits on the browser sign-in before the row
/// resets. Generous: the user may be creating an account or fishing for a
/// passkey; a re-click any time re-opens the browser and restarts the clock.
const GATEWAY_SIGNIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// A plain devserver row's connect failed: probe once per row per run
/// whether the URL is really a gateway (rows predating the Gateways screen
/// carry no marker and cannot be identified offline). A gateway answer
/// surfaces an info notice pointing at the Gateways screen. Detached from
/// the failure path so the connect error banners immediately; never
/// re-probes, so the probe cannot become a per-connect cost. Deliberately
/// broader than the raw dial itself - ANY failure class on a plain row
/// triggers the one probe - because the one-shot guard and the
/// gateway-positive-only notice make a stray probe free, while classifying
/// dial errors would miss gateways that fail later in the connect.
/// Returns whether this call spawned the probe (false = already probed).
fn spawn_gateway_backstop_probe<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<AppState>,
    id: &str,
) -> bool {
    if !state
        .gateway_backstop_probed
        .lock()
        .unwrap()
        .insert(id.to_string())
    {
        return false;
    }
    let app = app.clone();
    let state = Arc::clone(state);
    let id = id.to_string();
    tauri::async_runtime::spawn(async move {
        let Ok(cfg) = state.store.lock().unwrap().get() else {
            return;
        };
        let Some(row) = cfg.devservers.iter().find(|d| d.id == id) else {
            return;
        };
        let (url, label) = (row.url.clone(), row.label.clone());
        drop(cfg);
        if devserver::discover_gateway(&url).await.is_ok() {
            gateway::emit_notice(
                &app,
                "info",
                "devserver",
                &id,
                if label.is_empty() { &url } else { &label },
                "This URL is a gateway",
                "this address answers as a chan-gateway - add it on the Gateways screen to see all its devservers",
            );
        }
    });
    true
}

/// Take the parked legacy-migration outcome and narrate it as a launcher
/// notice, called from the launcher's first page load. Only converted
/// rows narrate (marker clearing alone changes nothing the user can see).
/// Returns whether a notice was scheduled. The emit rides a 1s grace so
/// the SPA's listener registration (during mount, just after the load
/// event) usually lands first; a launcher taking longer than the grace
/// LOSES the one-shot - accepted, since the migrated gateways are visible
/// on the Gateways screen regardless.
fn narrate_parked_migration<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<AppState>,
) -> bool {
    let Some(migration) = state.gateway_migration.lock().unwrap().take() else {
        return false;
    };
    if migration.converted_rows == 0 {
        return false;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        gateway::emit_notice(
            &app,
            "info",
            "desktop",
            "desktop",
            "chan-desktop",
            "Gateways migrated",
            &format!(
                "{} gateway connection(s) moved from devserver rows to the Gateways screen",
                migration.converted_rows
            ),
        );
    });
    true
}

/// The runtime-independent head of a rostered-devserver connect: mint the
/// entry through the gateway with the explicit (owner, devserver id)
/// target and narrate the failures - a 401 runs the gateway cascade, an
/// offline row emits a clean devserver-sourced notice beside the failed
/// connect. Returns the ready proxy connection for the concrete wiring
/// tail. Generic over the runtime so the narration paths drive under the
/// mock runtime in tests.
async fn rostered_conn<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<AppState>,
    id: &str,
    gateway_id: &str,
    owner: &str,
    devserver_id: &str,
) -> Result<devserver::DevserverConn, ConnectDevserverError> {
    let row = require_rostered_native_policy(state, gateway_id, owner, devserver_id)?;
    let Some(discovery) = state.gateway_manager.discovery(gateway_id) else {
        return Err("connect the gateway first - its roster supplies this devserver".into());
    };
    let row_label = row.label;
    let Some(pat) = auth::load_gateway_pat(&discovery.identity_origin)? else {
        return Err("the gateway sign-in is missing - reconnect the gateway".into());
    };
    let gateway = match devserver::gateway_conn(
        &discovery,
        pat.secret,
        Some(devserver::GatewayEntryTarget {
            owner_user_id: row.owner_user_id,
            owner: owner.to_string(),
            devserver_id: devserver_id.to_string(),
        }),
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
        // The row holds no live tunnel right now (the gateway checks
        // liveness before authorization, so a dark SHARED row answers this
        // too): say so as a clean devserver-sourced notice in addition to
        // failing the connect.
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
            return Err(e.to_string().into());
        }
        // Known reasons (no devserver, denied) surface their own banner
        // strings; Other keeps the raw message. No prefix here: the entry
        // narration IS the failure.
        Err(e) => return Err(e.to_string().into()),
    };
    let (host, port) = origin_host_port(&gateway.proxy_origin)?;
    let name = gateway_display_name(
        &row_label,
        &discovery.identity_origin,
        &gateway.proxy_origin,
    );
    Ok(devserver::DevserverConn {
        host,
        port,
        token: String::new(),
        name,
        gateway: Some(Box::new(gateway)),
    })
}

/// Connect one rostered gateway devserver (a synthesized `gw:` row): mint
/// its entry through the gateway ([`rostered_conn`]), then wire the
/// proxy-backed connection exactly like a raw devserver. The GATEWAY must
/// already be connected - the row only lists while its roster is live -
/// and its account PAT comes from the keyring; sign-in runs at the
/// gateway level, never per row.
async fn connect_rostered_devserver(
    app: tauri::AppHandle,
    state: Arc<AppState>,
    id: String,
    gateway_id: String,
    owner: String,
    devserver_id: String,
) -> Result<(), ConnectDevserverError> {
    let policy_lock = state.native_policy_lock(&id);
    let _policy_guard = policy_lock.lock().await;
    let policy_generation = state.native_policy_generation(&id);
    // Every seam below rechecks the same roster row and policy generation, so
    // a trust revoke that lands mid-connect stops it at the next seam.
    let recheck = || {
        require_rostered_native_policy_generation(
            &state,
            &id,
            &gateway_id,
            &owner,
            &devserver_id,
            policy_generation,
        )
    };
    recheck()?;
    let conn = rostered_conn(&app, &state, &id, &gateway_id, &owner, &devserver_id).await?;

    let proxy_origin = conn
        .gateway
        .as_ref()
        .expect("rostered connections are gateway-backed")
        .proxy_origin
        .clone();
    crate::runtime_capability::mint_exact_origin_grant(&app, &proxy_origin)
        .map_err(|e| format!("granting native access for this devserver failed: {e}"))?;
    recheck()?;
    devserver::install_gateway_webview_session(&app, &conn, None)
        .map_err(|e| format!("installing gateway WebView session: {e}"))?;

    let rows = devserver::fetch_workspaces(&conn)
        .await
        .map_err(|e| format!("authenticating gateway devserver proxy: {e}"))?;
    recheck()?;
    state.devservers.set(id.clone(), conn.clone());

    seed_devserver_color(
        &state,
        &id,
        &conn,
        "eager gateway pane-colour seed failed; the colour watch will fill it",
    )
    .await;

    // Seed the devserver's self-reported OS so the launcher's machine icon
    // renders instead of the neutral globe. The raw-connect path reads it from
    // the `fetch_info` probe, which the gateway proxy never forwards, so the
    // rostered path reads the launcher shell's host-os meta; no `pretty_name`
    // travels that surface (the icon is driven by `os` alone). Best-effort:
    // connect must not fail on a cosmetic seed, the icon just stays neutral.
    match devserver::fetch_gateway_host_os(&conn).await {
        Ok(os) => {
            state.devserver_feed.seed_os(id.clone(), os, None);
        }
        Err(e) => {
            tracing::debug!(
                devserver = %id,
                error = %e,
                "gateway OS seed failed; the machine icon stays neutral",
            );
        }
    }

    if let Err(e) = recheck() {
        state.devservers.remove(&id);
        return Err(e.into());
    }

    let (cancel, snapshot, view) = window_watcher_wiring::spawn_devserver_window_watcher(
        id.clone(),
        app.clone(),
        conn.clone(),
    )
    .await?;
    if let Err(e) = recheck() {
        state.devservers.remove(&id);
        let _ = cancel.send(DevserverWatcherStop::CloseWindows);
        return Err(e.into());
    }
    wire_devserver_watcher(
        &app,
        &state,
        &id,
        conn,
        (cancel, snapshot, view),
        Some(rows),
    );
    refresh_launcher(&app, &state);
    Ok(())
}

/// Connect a devserver by id: a rostered gateway id goes through the gateway
/// manager; a configured row runs its connect script in a control terminal
/// when it has one, acquires the token, waits for the devserver, seeds the
/// feeds and starts the watchers.
async fn connect_devserver_impl_inner(
    app: tauri::AppHandle,
    state: Arc<AppState>,
    id: String,
) -> Result<(), ConnectDevserverError> {
    // Rostered gateway devservers route through the gateway manager's
    // state, never the persisted vec: the synthesized id carries the
    // (gateway, owner, devserver) triple.
    if let Some((gateway_id, owner, devserver_id)) = gateway::parse_synthesized_id(&id) {
        return connect_rostered_devserver(app, state, id, gateway_id, owner, devserver_id).await;
    }
    let (url, script, stored_token, configured_label, auto_hide_control) = {
        let cfg = state.store.lock().unwrap().get().map_err(err)?;
        let ds = cfg
            .devservers
            .iter()
            .find(|d| d.id == id)
            .ok_or_else(|| format!("no devserver {id}"))?;
        (
            ds.url.clone(),
            ds.script.clone(),
            ds.token.trim().to_string(),
            ds.label.trim().to_string(),
            ds.auto_hide_control,
        )
    };
    // Plain rows go straight to the raw dial: gateways are first-class
    // rows with their own connect, so no per-connect discovery probe runs
    // here. A gateway URL still stored as a plain row (predating the
    // Gateways screen, unidentifiable offline) surfaces through the
    // one-time backstop probe when its raw dial fails.
    // Parse the stored URL into the (host, port) the raw-tunnel dial uses
    // (the port defaults from the scheme when omitted).
    let (host, port) = devserver::parse_devserver_url(&url)?;
    let control_title = if configured_label.is_empty() {
        format!("{host}:{port}")
    } else {
        configured_label.clone()
    };
    // A configured script runs in a control terminal that brings the
    // devserver up; with no script the devserver is expected to be running
    // already.
    let control = if script.trim().is_empty() {
        None
    } else {
        reap_devserver_control_terminal(&app, &state, &id).await;
        let ct = serve::spawn_control_terminal_window(
            app.clone(),
            Arc::clone(&state),
            &id,
            script,
            &control_title,
        )
        .await?;
        let generation = state
            .control_terminal_generation
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1;
        state.control_terminal_runs.lock().unwrap().insert(
            id.clone(),
            ControlTerminalRun {
                generation,
                prefix: ct.prefix.clone(),
                script_based: true,
            },
        );
        spawn_control_terminal_exit_watcher(
            app.clone(),
            Arc::clone(&state),
            id.clone(),
            ct.prefix.clone(),
            generation,
            true,
        );
        state.devserver_feed.seed_library_id(id.clone(), id.clone());
        if let Some(embedded) = state.embedded() {
            embedded.mint_control_window(
                serve::control_terminal_label(&id),
                id.clone(),
                ct.prefix.clone(),
            )?;
            embedded.signal_library_change();
        }
        Some((ct, generation))
    };
    let (token, port) = if !stored_token.is_empty() {
        // The script, when present, is transport setup and must already be
        // running before this token is used.
        if let Some((ct, generation)) = &control {
            ensure_control_run_live(&state, &id, *generation, &ct.prefix)?;
        }
        (stored_token, port)
    } else {
        match &control {
            Some((ct, generation)) => {
                let token = scrape_control_terminal_token(
                    &app,
                    &state,
                    &serve::control_terminal_label(&id),
                    &id,
                    *generation,
                    &ct.prefix,
                )
                .await?;
                ensure_control_run_live(&state, &id, *generation, &ct.prefix)?;
                (token, port)
            }
            // Local devserver (no control script, no stored token): read the
            // CURRENT token AND port from its persisted config. The stored URL's
            // port goes stale when a `--port 0` local devserver restarts on a
            // different OS-assigned port; the config carries the live port.
            None => (
                devserver::read_local_token()?,
                devserver::read_local_port().unwrap_or(port),
            ),
        }
    };
    // The wait aborts within one backoff of the control script dying (or the
    // run being replaced): with the script gone the devserver can never come
    // up, and spinning out the full budget pinned the launcher's Connect
    // spinner for ~30s before failing with a misleading "did not come up in
    // time" instead of the script's own death.
    let info = wait_for_devserver(&host, port, || {
        control.as_ref().and_then(|(ct, generation)| {
            ensure_control_run_live(&state, &id, *generation, &ct.prefix).err()
        })
    })
    .await?;
    if let Some((ct, generation)) = &control {
        ensure_control_run_live(&state, &id, *generation, &ct.prefix)?;
    }
    if info.protocol != devserver::DEVSERVER_API_PROTOCOL {
        return Err(format!(
            "devserver speaks management protocol {} but this desktop speaks {}; update whichever is older",
            info.protocol,
            devserver::DEVSERVER_API_PROTOCOL
        )
        .into());
    }
    tracing::info!(
        version = %info.devserver_version,
        label = %info.host_label,
        "connected to devserver"
    );
    // Window-title display name: the server's host_label, else the dialed host
    // (a bare tunnel host like 127.0.0.1 is a poor title, but better than blank).
    let name = if info.host_label.trim().is_empty() {
        host.clone()
    } else {
        info.host_label.clone()
    };
    let conn = devserver::DevserverConn {
        host,
        port,
        token,
        name,
        gateway: None,
    };
    devserver::fetch_workspaces(&conn)
        .await
        .map_err(|e| format!("authenticating devserver management API: {e}"))?;
    state.devservers.set(id.clone(), conn.clone());
    // Seed this devserver's `library_id` into the launcher
    // feed BEFORE the control mint so the launcher resolves the control row's group
    // to the devserver's NAME from the FIRST render, not apart from it. Without it
    // `library_id_of` stays None until a window syncs the mapping, and the launcher
    // (which matches the control row's `library_id` against each devserver's
    // reported id) groups it separately. Non-empty only: `info.library_id` defaults
    // to "" if the devserver omitted it; the launcher's never-blank fallback is
    // only a safety net.
    let control_library_id = if info.library_id.is_empty() {
        id.clone()
    } else {
        info.library_id.clone()
    };
    state
        .devserver_feed
        .seed_library_id(id.clone(), control_library_id.clone());
    // Seed the self-reported OS alongside the library_id so the launcher's
    // machine icon renders from the first feed read. Non-empty only: a devserver
    // too old to report `os` leaves the icon neutral rather than blanking it.
    if !info.os.is_empty() {
        state
            .devserver_feed
            .seed_os(id.clone(), info.os.clone(), info.pretty_name.clone());
    }
    // Mint the connect-script control terminal as a chan-library registry row
    // under this devserver's `library_id`. The native window was
    // already opened imperatively by `spawn_control_terminal_window`;
    // this furnishes only the feed row, so the control terminal rides
    // `/api/library/windows` with a REAL library_id, shows the devserver group on
    // a zero-window connect, survives reload, and is reaped by
    // `reap_control_window` on the connect-script PTY exit. Minted HERE
    // (post-`wait_for_devserver`) because the library_id only arrives with `info`;
    // read-time assembly resolves the row's prefix/token/connected from the tenant.
    if let Some((ct, generation)) = &control {
        ensure_control_run_live(&state, &id, *generation, &ct.prefix)?;
        if let Some(embedded) = state.embedded() {
            embedded.mint_control_window(
                serve::control_terminal_label(&id),
                control_library_id.clone(),
                ct.prefix.clone(),
            )?;
        }
    }
    seed_devserver_color(
        &state,
        &id,
        &conn,
        "eager pane-colour seed failed; the colour watch will fill it",
    )
    .await;
    if let Some((ct, generation)) = &control {
        ensure_control_run_live(&state, &id, *generation, &ct.prefix)?;
    }
    // The window watcher is the SOLE driver of this devserver's native windows:
    // spawn it over the library feed (`/api/library/windows/watch`), and its
    // snapshots reconcile open whatever the devserver persisted. An EMPTY feed is
    // valid (a fresh devserver, or one the user emptied before disconnecting).
    let (cancel, snapshot, view) = window_watcher_wiring::spawn_devserver_window_watcher(
        id.clone(),
        app.clone(),
        conn.clone(),
    )
    .await?;
    if let Some((ct, generation)) = &control {
        ensure_control_run_live(&state, &id, *generation, &ct.prefix)?;
    }
    wire_devserver_watcher(&app, &state, &id, conn, (cancel, snapshot, view), None);
    // The desktop does not mint a boot terminal on connect: the headless
    // devserver runs the library's own first-open rule when it opens (one
    // terminal the very first time, never re-minted once the user closes it), so
    // the desktop just reconciles whatever the feed reports.
    //
    // The control terminal stays open after connect while its script runs. Its
    // exit watcher (started as soon as the prefix was registered, before token
    // scraping) auto-reaps it when the script returns cleanly within the
    // connect grace (the daemonize handshake), disconnects the whole devserver
    // when a clean return comes later (the script was the transport), and
    // keeps it at "process exited" when the script fails.
    // Auto-hide the control terminal on connect success when the devserver's
    // "auto-hide control terminal on success" is set. A PROGRAMMATIC hide → reuse
    // the silent-hide path so it does NOT fire the bury notice (unlike the OS
    // close button); the close handler buries it + flips its launcher dot hidden.
    if auto_hide_control && control.is_some() {
        let label = serve::control_terminal_label(&id);
        let app_for_hide = app.clone();
        let state_for_hide = Arc::clone(&state);
        let _ = app.run_on_main_thread(move || {
            if let Some(w) = app_for_hide.get_webview_window(&label) {
                state_for_hide.mark_silent_hide(&label);
                if w.close().is_err() {
                    state_for_hide.take_silent_hide(&label);
                }
            }
        });
    }
    // Re-push the launcher feed now so the control-terminal record appears
    // immediately. On a FRESH connect the boot terminal's feed push would
    // trigger this, but on RECONNECT the feed can be empty for a beat -- the cached
    // library_id (`library_id_of`) lets `windows()` emit the control record, and
    // this signal makes the launcher pick it up without waiting for a later window.
    refresh_launcher(&app, &state);
    Ok(())
}

/// Open a devserver workspace window by MINTING it on the devserver's library
/// (`POST /api/library/windows {Workspace, path}`). The window watcher then
/// reconciles the new record open, so the window is feed-driven: it persists
/// server-side and reopens on reconnect, and disconnect closes it via the
/// watcher's reconcile-to-empty. The SPA Open button
/// turns the workspace ON first, so the minted record resolves a live token (an
/// off workspace mints an empty token the watcher skips). Reached over the
/// desktop bridge from the launcher's `workspaces/open` route.
pub(crate) async fn open_devserver_workspace_impl(
    state: &Arc<AppState>,
    id: String,
    path: String,
    start_terminal: bool,
) -> Result<(), String> {
    let conn = state
        .devservers
        .get(&id)
        .ok_or_else(|| "devserver is not connected".to_string())?;
    devserver::mint_library_window_with_start(
        &conn,
        chan_server::WindowKind::Workspace,
        Some(path),
        start_terminal,
    )
    .await?;
    Ok(())
}

/// Mint a standalone terminal window on a connected devserver's library (the
/// launcher's per-devserver New Terminal button). The library assigns the window
/// id, persists the record, and fires the watch, so the desktop's window watcher
/// opens it as a `lib-` terminal on the devserver's shared `/terminal` tenant  --
/// the same terminal family as the connect-time boot terminal, not an isolated
/// per-window tenant. Reached over the desktop bridge from the launcher's
/// per-devserver `terminal` route.
pub(crate) async fn open_devserver_terminal_impl(
    state: &Arc<AppState>,
    id: String,
) -> Result<(), String> {
    let conn = state
        .devservers
        .get(&id)
        .ok_or_else(|| format!("devserver {id} is not connected"))?;
    devserver::mint_library_window(&conn, chan_server::WindowKind::Terminal, None).await?;
    Ok(())
}

/// Forget (unmount) a workspace on a connected devserver via its management
/// API. The devserver stops serving that workspace; its files on the box are
/// untouched and it can be re-mounted later. Reached over the desktop bridge
/// from the launcher's `workspaces/{prefix}` DELETE route.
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
                tracing::warn!(devserver = %id, error = %e, "refreshing devserver workspaces after forget failed");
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

/// Set a registered devserver workspace on (mount + mint a fresh tenant token)
/// or off (unmount, keep registered) -- the on/off toggle on a devserver row,
/// distinct from Forget ([`forget_devserver_workspace_impl`]). Reached over the
/// desktop bridge from the launcher's `workspaces/on|off` routes.
/// An unforced off of a workspace with live terminals is NOT an error: it
/// resolves to [`NeedsForce`](chan_server::SetWorkspaceOnOutcome::NeedsForce)
/// with the live-terminal count, so the launcher confirms then retries with
/// `force: true` (which force-offs -> [`Done`](chan_server::SetWorkspaceOnOutcome::Done)).
/// A `Done` for an on carries the devserver's row, tagged as this devserver's
/// launcher row, so that route answers with the workspace's state. An off carries
/// none, because its route has no use for one, and neither does the local
/// best-effort arm below, which has no row to report.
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
                tracing::warn!(devserver = %id, error = %e, "refreshing devserver workspaces after toggle failed");
            }
            // Only an on carries its row up: the off route answers 204, and a
            // row nobody reads is one more thing to keep true.
            let workspace = if on {
                row.map(|row| {
                    to_launcher_workspace(&id, state.devserver_feed.library_id_of(&id), row)
                })
            } else {
                None
            };
            Ok(chan_server::SetWorkspaceOnOutcome::Done { workspace })
        }
        // Live-terminal block is a confirmable outcome, not a failure: round-trip
        // the count so the launcher can offer the force-off.
        Err(devserver::SetWorkspaceOnError::ActiveTerminals { active_terminals }) => {
            Ok(chan_server::SetWorkspaceOnOutcome::NeedsForce { active_terminals })
        }
        // A 409 is the devserver declining this request, local or not: pass it
        // on rather than let the leniency below absorb it into a success.
        Err(devserver::SetWorkspaceOnError::Refused { message }) => Err(message),
        // A LOCAL devserver registers its workspaces over the well-known
        // discovery socket, which is the source of truth; the HTTP toggle is
        // best-effort, so a transport failure (e.g. a stale port after a restart)
        // is non-fatal and must not toast on `chan serve`. A remote devserver
        // (which always has a connect script / ssh tunnel) still surfaces it.
        Err(devserver::SetWorkspaceOnError::Other { message }) => {
            if devserver_is_local(state, &id) {
                tracing::warn!(devserver = %id, "local devserver workspace toggle failed (non-fatal): {message}");
                // This arm matches every failure the toggle reports except a
                // 409, whether or not the request reached the devserver, so
                // there is no row to report: answer done without one rather
                // than assert a state nobody observed.
                Ok(chan_server::SetWorkspaceOnOutcome::Done { workspace: None })
            } else {
                Err(message)
            }
        }
    }
}

/// Whether the connected devserver `id` is LOCAL: configured with no connect
/// script (a remote devserver always has one -- an `ssh -L` tunnel or gateway
/// dial -- even though both resolve to a loopback host, so the host alone can't
/// tell them apart). A local devserver's workspace toggle is best-effort.
fn devserver_is_local(state: &AppState, id: &str) -> bool {
    state
        .store
        .lock()
        .ok()
        .and_then(|store| store.get().ok())
        .and_then(|cfg| {
            cfg.devservers
                .iter()
                .find(|d| d.id == id)
                .map(|d| d.script.trim().is_empty())
        })
        .unwrap_or(false)
}

/// Resolve a `chan devserver connect|disconnect|forget` TARGET (or the
/// `--on TARGET` of the workspace lifecycle verbs) -- a URL or a launcher
/// label -- to one persisted registry row id. Gateway-roster rows are
/// deliberately out of reach: they carry no local config, and the Gateways
/// screen manages them. Ambiguity refuses with the candidates rather than
/// guessing; the pure resolution lives in [`remote_workspace`].
#[cfg(any(unix, windows))]
fn resolve_devserver_target(state: &Arc<AppState>, target: &str) -> Result<String, String> {
    let cfg = state
        .store
        .lock()
        .unwrap()
        .get()
        .map_err(|e| e.to_string())?;
    remote_workspace::resolve_devserver_target_in(&cfg.devservers, target)
}

/// The `chan devserver ls` projection: every registry row (gateway-roster
/// rows included, marked) as a summary the CLI renders.
fn list_devservers_from_handoff(
    state: &Arc<AppState>,
) -> Vec<chan_server::handoff::DevserverSummary> {
    use chan_server::DevserverRegistry;
    let registry = state.devserver_registry();
    registry
        .list()
        .into_iter()
        .map(|e| chan_server::handoff::DevserverSummary {
            // Rows registered by an older desktop may still carry `?t=`.
            url: config::display_devserver_url(&e.url),
            label: e.label,
            status: match e.status {
                chan_server::DevserverStatus::Disconnected => "disconnected",
                chan_server::DevserverStatus::Connecting => "connecting",
                chan_server::DevserverStatus::Connected => "connected",
                chan_server::DevserverStatus::Unreachable => "unreachable",
            }
            .into(),
            gateway: e.gateway_id.is_some(),
        })
        .collect()
}

/// The `chan devserver forget` handoff: remove one registration row. A live
/// (connected or connecting) row refuses without `force`; with it, the
/// registry's remove hook performs the disconnect-and-remove in one stroke.
/// The remote devserver process keeps running either way.
fn forget_devserver_from_handoff(
    state: &Arc<AppState>,
    target: &str,
    force: bool,
) -> Result<(), String> {
    use chan_server::DevserverRegistry;
    let id = resolve_devserver_target(state, target)?;
    let live = state.devservers.is_connected(&id)
        || state.devserver_connecting.lock().unwrap().contains(&id);
    if live && !force {
        return Err(format!(
            "devserver {target:?} is connected; run `chan devserver disconnect {target}` \
             first, or pass --force to disconnect and forget in one step."
        ));
    }
    let registry = state.devserver_registry();
    // `remove` fires the remove hook, which reaps any live connection and
    // windows; `Ok(false)` means the row vanished in a race, which is the
    // goal state either way.
    registry.remove(&id)?;
    // Like the register handoff: a registry mutation with no window mints no
    // feed push, so the launcher needs an explicit signal to re-list.
    if let Some(embedded) = state.embedded() {
        embedded.signal_library_change();
    }
    Ok(())
}

/// The `chan workspace serve WS --on TARGET` handoff: mount WS on a registered,
/// connected devserver through the connection the desktop holds, then refresh
/// the launcher's cache so the new row shows at once. Synchronous by design
/// (the CLI's reply budget covers the server's mount timeout): the CLI reports
/// the prefix or the refusal, never a guess. A registered but disconnected
/// row refuses with a pointer at `chan devserver connect`, since dialing on
/// the CLI's behalf would skip the sign-in and trust prompts the launcher
/// owns.
#[cfg(any(unix, windows))]
async fn serve_remote_workspace_from_handoff(
    state: &Arc<AppState>,
    target: &str,
    workspace_path: &str,
) -> Result<String, String> {
    let id = resolve_devserver_target(state, target)?;
    let connecting = state.devserver_connecting.lock().unwrap().contains(&id);
    let conn =
        remote_workspace::refuse_unless_connected(state.devservers.get(&id), target, connecting)?;
    let prefix = devserver::add_workspace(&conn, workspace_path).await?;
    if let Err(e) = refresh_devserver_workspace_cache(state, &id, &conn).await {
        tracing::warn!(devserver = %id, error = %e, "refreshing devserver workspaces after a remote serve failed");
    }
    Ok(prefix)
}

/// The `chan close WS --on TARGET` (`remove: false`) and `chan workspace forget
/// WS --on TARGET` (`remove: true`) handoffs: resolve WS to one row on the
/// connected devserver (refusing over guessing, listing the rows), then
/// unmount or forget through the devserver's own routes with `force` unset,
/// so its live-terminal guard answers as [`chan_server::SetWorkspaceOnOutcome::NeedsForce`].
/// These call the devserver directly rather than through the launcher's
/// toggle, whose local-devserver leniency reports a failed transport as done.
#[cfg(any(unix, windows))]
async fn close_remote_workspace_from_handoff(
    state: &Arc<AppState>,
    target: &str,
    workspace_path: &str,
    remove: bool,
) -> Result<(chan_server::SetWorkspaceOnOutcome, bool), String> {
    let id = resolve_devserver_target(state, target)?;
    let connecting = state.devserver_connecting.lock().unwrap().contains(&id);
    let conn =
        remote_workspace::refuse_unless_connected(state.devservers.get(&id), target, connecting)?;
    let rows = devserver::fetch_workspaces(&conn).await?;
    let row = remote_workspace::resolve_remote_workspace(&rows, workspace_path, target)?;
    let was_served = row.on;
    let prefix = devserver_route_prefix(&row.prefix);
    let result = if remove {
        devserver::forget_workspace(&conn, &prefix, false).await
    } else {
        // An off; the CLI handoff answers done or refused, never a row.
        devserver::set_workspace_on(&conn, &prefix, false, false)
            .await
            .map(|_| ())
    };
    match result {
        Ok(()) => {
            if let Err(e) = refresh_devserver_workspace_cache(state, &id, &conn).await {
                tracing::warn!(devserver = %id, error = %e, "refreshing devserver workspaces after a remote close failed");
            }
            Ok((
                chan_server::SetWorkspaceOnOutcome::Done { workspace: None },
                was_served,
            ))
        }
        Err(devserver::SetWorkspaceOnError::ActiveTerminals { active_terminals }) => Ok((
            chan_server::SetWorkspaceOnOutcome::NeedsForce { active_terminals },
            was_served,
        )),
        Err(devserver::SetWorkspaceOnError::Refused { message })
        | Err(devserver::SetWorkspaceOnError::Other { message }) => Err(message),
    }
}

/// Register (and persist) a devserver from a `chan serve {url}` CLI handoff.
/// Writes the `{url, name, script}` entry through the same
/// [`DevserverConfigRegistry`](config::DevserverConfigRegistry) the launcher's
/// `/api/library/devservers` routes use (the shared config handle), so the new
/// row shows up in the launcher. A `?t=` URL carries the write-only devserver
/// bearer; otherwise the user can provide a connect script that prints
/// `CHAN_DEVSERVER_TOKEN=...` and connect it from the launcher row.
///
/// This fn stays SYNC and never dials the URL: the CLI blocks ~3s on the
/// `DevserverRegistered` response, so the is-this-really-a-gateway probe
/// rides a detached task spawned here. A gateway-positive answer converts
/// the just-registered row into a gateway entry out-of-band; the launcher
/// picks the swap up over the library feed and the wire stays byte-
/// identical for old and new CLIs alike.
fn register_devserver_from_handoff(
    app: &tauri::AppHandle,
    state: &Arc<AppState>,
    url: String,
    name: Option<String>,
    script: Option<String>,
) -> Result<(), String> {
    use chan_server::{DevserverInput, DevserverRegistry};
    // The handoff carries a URL and the registry's `add` takes host and port,
    // so parse it apart here.
    let (host, port) = devserver::parse_devserver_url(&url)?;
    let token = devserver_url_token(&url);
    let registry = state.devserver_registry();
    // The bearer rides the write-only `token` field; the stored URL never
    // carries it, so listings and the launcher header show the endpoint only.
    let entry = registry.add(DevserverInput {
        url: Some(config::display_devserver_url(&url)),
        host,
        port,
        label: name,
        script,
        token,
        clear_token: false,
        auto_hide_control: false,
    })?;
    // The launcher live-updates its devserver list from the window-watch feed
    // (`refreshDevserversLive`). A registry add mints no window, so this
    // OUT-OF-BAND `chan serve <url>` add fires no feed push and stays invisible
    // until a manual reload. The launcher's own add/edit form self-refreshes
    // (`saveDevserver` re-lists) and removal already pushes via its connection
    // teardown, so this handoff is the one path that needs an explicit signal.
    if let Some(embedded) = state.embedded() {
        embedded.signal_library_change();
    }
    let app = app.clone();
    let state = Arc::clone(state);
    tauri::async_runtime::spawn(async move {
        if devserver::discover_gateway(&entry.url).await.is_err() {
            return;
        }
        match config::convert_devserver_row_to_gateway(&state.store, &entry.id) {
            Ok(Some(gw)) => {
                let label = if gw.label.is_empty() {
                    gw.url.clone()
                } else {
                    gw.label.clone()
                };
                gateway::emit_notice(
                    &app,
                    "info",
                    "gateway",
                    &gw.id,
                    &label,
                    "Gateway added",
                    "chan serve registered a gateway; connect it on the Gateways screen to see all its devservers",
                );
                if let Some(embedded) = state.embedded() {
                    embedded.signal_library_change();
                }
            }
            // The row was removed while the probe ran: nothing to convert.
            Ok(None) => {}
            Err(e) => {
                tracing::warn!(devserver = %entry.id, error = %e, "gateway conversion after handoff failed");
            }
        }
    });
    Ok(())
}

/// Open a workspace in a native window in response to a CLI handoff
/// request (`chan serve <workspace>` while this desktop is running).
///
/// A workspace the embedded host already serves by the path as sent, its
/// canonical root or its registry row's root, gets another window at once:
/// the host answers from the keys it stores and mints the window under the
/// row's root, the path the launcher nests it under, so the answer waits on
/// no workspace root's filesystem. The mint writes the window store under
/// the chan home before it returns.
///
/// Otherwise [`register_workspace_path`] creates the directory for a fresh
/// path and registers it through the shared embedded Library, and
/// `serve::start` mounts it, restores its persisted windows and mints one
/// new window, keyed by the root its registry row stores: the path as sent
/// may resolve elsewhere since the row was stored, or not exist until the
/// registration creates it. The watcher opens the minted window in both
/// cases.
///
/// The registration and the mount run on a spawned task,
/// [`register_and_open_from_handoff`], so the callback returns promptly and
/// the CLI doesn't block on the handshake. The synchronous return therefore
/// reports only that the request was accepted, not that the window is fully
/// up; on a genuine mount failure, or a path that has not answered within
/// the task's bound, the desktop emits a system notice rather than blocking
/// the CLI. Generic over the Tauri runtime so a test can drive it with the
/// mock app.
#[cfg(any(unix, windows))]
fn open_workspace_from_handoff<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: Arc<AppState>,
    path: PathBuf,
) -> Result<(), String> {
    let Some(embedded) = state.embedded() else {
        return Err("embedded local server is unavailable".to_string());
    };
    if embedded.is_workspace_mounted_by_key(&path) {
        return embedded.mint_workspace_window(&path).map(|_| ());
    }

    let library = embedded.library().clone();
    tauri::async_runtime::spawn(register_and_open_from_handoff(app, state, library, path));
    Ok(())
}

/// The part of a `chan serve` handoff that asks the workspace root's
/// filesystem: register `path` through `library`, then mount the workspace
/// and mint its window, with a system notice for whichever of the two fails.
/// A function of its own so a test can run it on a clock it holds.
///
/// The registration and the open share one bound, the devserver mount's
/// ([`chan_server::WORKSPACE_MOUNT_TIMEOUT`]), counted from the start of
/// this task, so the open gets what the registration left of it. A path that
/// stops answering in either is given up at the bound with a notice in
/// [`chan_server::mount_timed_out`]'s words, naming the path as it was sent.
/// The registration's blocking call is not cancelled there and ends when the
/// path answers. It owns the path's permit ([`HandoffRegistrations`]) until
/// then: a later handoff of the path waits for the permit inside its own
/// bound, starting no registration while it waits, and is given up at that
/// bound with the same notice unless the path answers first. An open dropped
/// at the bound gives the root's lock back to a close or a removal. If a
/// window mint fails after `serve::start` first publishes
/// the mount, that function awaits `stop_handle` to close it. This bound can
/// expire during that close; this function then emits the mount-timeout notice
/// without observing the close's result.
#[cfg(any(unix, windows))]
async fn register_and_open_from_handoff<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: Arc<AppState>,
    library: chan_workspace::Library,
    path: PathBuf,
) {
    let deadline = tokio::time::Instant::now() + chan_server::WORKSPACE_MOUNT_TIMEOUT;
    let requested = path.display().to_string();
    let timed_out = chan_server::mount_timed_out(&path);
    let steps = async {
        let registering = path.clone();
        let registered = state
            .handoff_registrations
            .register(&path, move || {
                register_workspace_path(&library, &registering)
            })
            .await;
        let key = match registered {
            Ok(Ok(root)) => root.to_string_lossy().into_owned(),
            Ok(Err(e)) => return Err(format!("Could not open {requested} from chan serve: {e}")),
            Err(e) => return Err(format!("Opening {requested} from chan serve panicked: {e}")),
        };
        // The handoff is an explicit open, so mint after mounting and restoring.
        serve::start(
            app.clone(),
            Arc::clone(&state),
            key.clone(),
            serve::WorkspaceOpenMode::OpenWindow,
        )
        .await
        .map_err(|e| format!("Could not open {key} from chan serve: {e}"))
    };
    let notice = match tokio::time::timeout_at(deadline, steps).await {
        Ok(Ok(())) => return,
        Ok(Err(notice)) => notice,
        Err(_) => format!("Could not open {requested} from chan serve: {timed_out}"),
    };
    emit_system_notice(&app, "warning", notice);
}

/// Name a stored row only when every parent component crosses a plain directory.
fn stored_row_named_by_handoff_forget(
    library: &chan_workspace::Library,
    path: &Path,
) -> Option<PathBuf> {
    // The current CLI checks every popped component before handing off a
    // forget. An older CLI may still send its unresolved original spelling.
    let given = chan_workspace::paths::strip_verbatim_prefix(path);
    let absolute = if given.is_absolute() {
        given
    } else {
        std::env::current_dir().ok()?.join(given)
    };
    let mut walked = PathBuf::new();
    for component in chan_workspace::paths::strip_verbatim_prefix(&absolute).components() {
        match component {
            Component::ParentDir => {
                if !matches!(std::fs::symlink_metadata(&walked), Ok(meta) if meta.file_type().is_dir())
                {
                    return None;
                }
                walked.pop();
            }
            Component::CurDir => {}
            other => walked.push(other.as_os_str()),
        }
    }
    library
        .list_workspaces()
        .into_iter()
        .find(|row| row.root_path == walked)
        .map(|row| row.root_path)
}

/// Tear down a local workspace handed off from `chan close` / `chan workspace forget`
/// (handoff `CloseWorkspace`). Runs through the embedded host's owner operation
/// so live-terminal refusal is reported before anything is unregistered.
/// A mounted workspace is dropped from the desktop's map by the root its
/// registry row stores, which the host reads before the close takes it away.
/// A forget named by a stored root uses that row even if its path now
/// resolves into another workspace. A `..` names a row only when it crosses
/// a plain directory; an unresolved parent path names none. Other paths use
/// the mounted-root lookup and the host's resolved-name rule. `unsaved`
/// decides the workspace's editor recovery records on a removal: the host
/// refuses over them before it lets a mounted workspace go, which stays
/// mounted, and again as it unregisters after the close, unless the CLI's
/// forget discards that text.
/// Generic over the Tauri runtime so a test can drive it with the mock app.
async fn close_workspace_from_handoff<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: Arc<AppState>,
    path: PathBuf,
    remove: bool,
    unsaved: chan_workspace::UnsavedText,
) -> Result<chan_server::WorkspaceLifecycleOutcome, String> {
    let Some(embedded) = state.embedded() else {
        // No embedded host to tear down through: let the CLI fall back to the
        // control-socket path (Error → not HandedOff).
        return Err("embedded local server is unavailable".to_string());
    };
    let exact = if remove {
        stored_row_named_by_handoff_forget(embedded.library(), &path)
    } else {
        None
    };
    let (stored, outcome) = if let Some(stored) = exact {
        let outcome = embedded
            .remove_workspace_root(&stored, false, unsaved)
            .await
            .inspect_err(|_| drop_closed_serve(&app, &state, embedded, &stored))?;
        (stored, outcome)
    } else {
        let key = canonical_key(&path);
        if remove
            && Path::new(&key)
                .components()
                .any(|component| component == Component::ParentDir)
        {
            return Ok(chan_server::WorkspaceLifecycleOutcome::NotFound);
        }
        let stored = embedded
            .mounted_root(Path::new(&key))
            .unwrap_or_else(|| PathBuf::from(&key));
        let outcome = if remove {
            // With the root and registry unchanged during removal, the host's
            // purge matches each window's stored path, lexically normalized,
            // against the name sent here, its removal key and the stored root
            // of any row its close finds. It resolves no window path.
            let named = match embedded.mounted_canonical_root(Path::new(&key)) {
                Some(canonical) if Path::new(&canonical_key(&stored)) != canonical => canonical,
                _ => stored.clone(),
            };
            embedded
                .remove_workspace_root(&named, false, unsaved)
                .await
                .inspect_err(|_| drop_closed_serve(&app, &state, embedded, &stored))?
        } else {
            embedded
                .close_workspace_root(Path::new(&key), false)
                .await
                .inspect_err(|_| drop_closed_serve(&app, &state, embedded, &stored))?
        };
        (stored, outcome)
    };
    match outcome {
        chan_server::WorkspaceLifecycleOutcome::Completed
        | chan_server::WorkspaceLifecycleOutcome::NotFound => {
            state
                .serves
                .lock()
                .unwrap()
                .remove(stored.to_string_lossy().as_ref());
            persist_workspaces(&state);
            let _ = app.emit(serve::SERVES_CHANGED, ());
        }
        chan_server::WorkspaceLifecycleOutcome::Refused { .. } => {}
    }
    Ok(outcome)
}

/// After a close or a removal that failed, drop the serve of `stored` from
/// the desktop's state when the host no longer has the workspace mounted: a
/// removal refused once it had closed the workspace leaves it registered and
/// off, as a close whose teardown outlasted its bound leaves it off, and the
/// desktop must not count it among its serves. One refused before it closed
/// anything leaves the serve as it was.
fn drop_closed_serve<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &Arc<AppState>,
    embedded: &embedded::EmbeddedServer,
    stored: &Path,
) {
    if embedded.is_workspace_mounted_by_key(stored) {
        return;
    }
    let removed = state
        .serves
        .lock()
        .unwrap()
        .remove(stored.to_string_lossy().as_ref());
    if removed {
        persist_workspaces(state);
        let _ = app.emit(serve::SERVES_CHANGED, ());
    }
}

/// The reason this desktop cannot drive `tauri-plugin-updater` for itself,
/// or `None` when it can. macOS always can: the `.app` is the payload. On
/// Linux only the AppImage can: the plugin overwrites the file named by
/// `$APPIMAGE` in place, and any other Linux binary (a `cargo run` build,
/// the Tauri deb/rpm that CI never publishes) would have it rewrite
/// `current_exe()` with AppImage bytes. On Windows only an NSIS-installed
/// `chan-desktop.exe` can: the payload is the installer, which reinstalls
/// over the install it was started from, and a `cargo run` binary would
/// install a second copy under `%LOCALAPPDATA%`. The distro-packaged
/// refusal (`CHAN_PACKAGED`) sits upstream in the CLI, so a COPR/PPA/AUR/Nix
/// desktop never reaches this.
#[cfg(target_os = "macos")]
fn desktop_updater_refusal() -> Option<String> {
    None
}

#[cfg(target_os = "linux")]
fn desktop_updater_refusal() -> Option<String> {
    linux_updater_refusal(cs_install::appimage_path().as_deref())
}

#[cfg(windows)]
fn desktop_updater_refusal() -> Option<String> {
    windows_updater_refusal(cs_install::is_installed_desktop_exe())
}

/// The Windows half of [`desktop_updater_refusal`], keyed on the installed
/// classification so a test can flip it.
#[cfg(any(windows, test))]
fn windows_updater_refusal(installed: bool) -> Option<String> {
    if installed {
        return None;
    }
    Some(
        "desktop self-upgrade on windows is available only for an installed chan-desktop (the \
         NSIS install's own directory, under %LOCALAPPDATA% or Program Files by default); this \
         build does not run from an install"
            .to_string(),
    )
}

/// Windows: a live self-managed devserver daemon (`chan devserver start
/// --service=chan`) runs from the install's own `chan.exe`, which the NSIS
/// installer cannot overwrite while that image is mapped, so both update
/// drivers refuse until it is stopped. Keyed on the pid so a test can flip it.
#[cfg(any(windows, test))]
fn windows_devserver_daemon_refusal(daemon_pid: Option<u32>) -> Option<String> {
    daemon_pid.map(|pid| {
        format!(
            "a self-managed devserver (pid {pid}) is running from this install and holds its \
             chan.exe; stop it with `chan devserver stop`, then retry the update"
        )
    })
}

/// The Linux half of [`desktop_updater_refusal`], keyed on the AppImage path
/// so a test can flip it.
#[cfg(any(target_os = "linux", test))]
fn linux_updater_refusal(appimage: Option<&std::path::Path>) -> Option<String> {
    if appimage.is_some() {
        return None;
    }
    Some(
        "desktop self-upgrade on linux is available only when chan-desktop runs from its \
         AppImage; this build was not started from one"
            .to_string(),
    )
}

/// Drive `tauri-plugin-updater` in response to a `chan upgrade` from the
/// desktop-dispatched `chan` binary (handoff `Upgrade` request).
///
/// With `check_only` we report availability synchronously (the CLI prints
/// it) without installing. Otherwise we kick off check -> download -> install
/// on a background task and return `UpgradeStarted` at once (fire-and-return:
/// the multi-MB download can't be awaited from the CLI socket round-trip);
/// when it finishes we re-affirm the `~/.local/bin` shims and relaunch into
/// the new version.
/// Desktop updater payloads are signed and published for the macOS `.app`,
/// the Linux AppImage, and the Windows NSIS installer. A Linux build that is
/// not running from an AppImage and a Windows build that is not an install
/// return a clear error rather than pretending to upgrade.
#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
async fn desktop_handle_upgrade(
    _app: tauri::AppHandle,
    _check_only: bool,
) -> chan_server::handoff::Response {
    chan_server::handoff::Response::Error {
        message: format!(
            "desktop upgrade over hand-off is not supported on {}",
            std::env::consts::OS
        ),
    }
}

/// The desktop's updater, whose check and download verify chan.app with
/// chan-tls's trust decision, as every other TLS client here verifies a
/// gateway.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn desktop_updater(app: &tauri::AppHandle) -> Result<tauri_plugin_updater::Updater, String> {
    use tauri_plugin_updater::UpdaterExt;

    let tls = chan_tls::client_config().map_err(|e| e.to_string())?;
    app.updater_builder()
        .configure_client(move |builder| crate::tls::updater_client(builder, &tls))
        .build()
        .map_err(|e| e.to_string())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
async fn desktop_handle_upgrade(
    app: tauri::AppHandle,
    check_only: bool,
) -> chan_server::handoff::Response {
    use chan_server::handoff::{Response, CHAN_VERSION};

    if let Some(message) = desktop_updater_refusal() {
        return Response::Error { message };
    }

    let updater = match desktop_updater(&app) {
        Ok(u) => u,
        Err(e) => {
            return Response::Error {
                message: format!("updater unavailable: {e}"),
            }
        }
    };

    match updater.check().await {
        Ok(Some(update)) => {
            let version = update.version.clone();
            if let Some(message) = update_floor::refusal(&update) {
                return Response::Error { message };
            }
            if check_only {
                return Response::UpgradeChecked {
                    desktop_version: CHAN_VERSION.into(),
                    available: Some(version),
                };
            }
            // Fire-and-return: install in the background; the CLI already has
            // its `UpgradeStarted` ack.
            let app_bg = app.clone();
            tauri::async_runtime::spawn(async move {
                let state = Arc::clone(&app_bg.state::<Arc<AppState>>());
                // Serialize with the on-launch check; when it already installed
                // this version, relaunching is all that is left to do.
                let _gate = state.update_gate.lock().await;
                if state.update_installed_version.lock().unwrap().as_deref()
                    == Some(version.as_str())
                {
                    tracing::info!(%version, "update already installed by the on-launch check; relaunching");
                    let _ = begin_normal_shutdown(app_bg, ShutdownAction::Restart);
                    return;
                }
                match update
                    .download_and_install(|_chunk, _total| {}, || {})
                    .await
                {
                    Ok(()) => {
                        // Re-affirm the shims to the (possibly relocated)
                        // binary before relaunching into the new version.
                        match cs_install::install_bin_shims() {
                            Ok(n) => {
                                tracing::info!(shims = n, "re-affirmed bin shims after update")
                            }
                            Err(e) => {
                                tracing::warn!(error = %e, "re-affirming bin shims after update failed")
                            }
                        }
                        *state.update_installed_version.lock().unwrap() = Some(version.clone());
                        tracing::info!(%version, "chan-desktop update installed; relaunching");
                        let _ = begin_normal_shutdown(app_bg, ShutdownAction::Restart);
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "chan-desktop update failed");
                        emit_system_notice(
                            &app_bg,
                            "warning",
                            format!("chan-desktop update failed: {e}"),
                        );
                    }
                }
            });
            Response::UpgradeStarted {
                desktop_version: CHAN_VERSION.into(),
            }
        }
        Ok(None) => Response::UpgradeChecked {
            desktop_version: CHAN_VERSION.into(),
            available: None,
        },
        Err(e) => Response::Error {
            message: format!("update check failed: {e}"),
        },
    }
}

/// The Windows arm of the handoff upgrade. The install IS the exit here:
/// `tauri-plugin-updater` launches the NSIS installer (passive, `/R` so it
/// relaunches the app) and exits the process itself, so the bytes are
/// downloaded and verified first, then the embedded tenants are drained
/// through `begin_normal_shutdown`, and only then is the installer handed
/// the bytes. Fire-and-return like the unix arm: the CLI already has its
/// `UpgradeStarted` ack and its "it will relaunch when done" stays true.
#[cfg(windows)]
async fn desktop_handle_upgrade(
    app: tauri::AppHandle,
    check_only: bool,
) -> chan_server::handoff::Response {
    use chan_server::handoff::{Response, CHAN_VERSION};

    if let Some(message) = desktop_updater_refusal() {
        return Response::Error { message };
    }
    if let Some(message) = windows_devserver_daemon_refusal(chan::self_managed_devserver_pid()) {
        return Response::Error { message };
    }

    let updater = match desktop_updater(&app) {
        Ok(u) => u,
        Err(e) => {
            return Response::Error {
                message: format!("updater unavailable: {e}"),
            }
        }
    };

    match updater.check().await {
        Ok(Some(update)) => {
            let version = update.version.clone();
            if let Some(message) = update_floor::refusal(&update) {
                return Response::Error { message };
            }
            if check_only {
                return Response::UpgradeChecked {
                    desktop_version: CHAN_VERSION.into(),
                    available: Some(version),
                };
            }
            let app_bg = app.clone();
            tauri::async_runtime::spawn(async move {
                let state = Arc::clone(&app_bg.state::<Arc<AppState>>());
                // Serialize with the on-launch check, and reuse the bytes it
                // staged for this same version instead of downloading twice.
                let _gate = state.update_gate.lock().await;
                let staged = state
                    .pending_update
                    .lock()
                    .unwrap()
                    .take_if(|p| p.version == version)
                    .map(|p| p.bytes);
                let bytes = match staged {
                    Some(bytes) => {
                        tracing::info!(%version, "installing the update staged by the on-launch check");
                        Ok(bytes)
                    }
                    None => update.download(|_chunk, _total| {}, || {}).await,
                };
                match bytes {
                    Ok(bytes) => {
                        tracing::info!(%version, "chan-desktop update downloaded; installing and relaunching");
                        if begin_normal_shutdown(
                            app_bg.clone(),
                            ShutdownAction::InstallUpdate {
                                update: Box::new(update),
                                bytes,
                            },
                        )
                        .is_err()
                        {
                            emit_system_notice(
                                &app_bg,
                                "warning",
                                "chan-desktop update not installed: a shutdown was already in progress; relaunch and run `chan upgrade` again",
                            );
                        }
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "chan-desktop update failed");
                        emit_system_notice(
                            &app_bg,
                            "warning",
                            format!("chan-desktop update failed: {e}"),
                        );
                    }
                }
            });
            Response::UpgradeStarted {
                desktop_version: CHAN_VERSION.into(),
            }
        }
        Ok(None) => Response::UpgradeChecked {
            desktop_version: CHAN_VERSION.into(),
            available: None,
        },
        Err(e) => Response::Error {
            message: format!("update check failed: {e}"),
        },
    }
}

/// On-launch background self-update check. The desktop registers
/// `tauri-plugin-updater`, but only the hand `chan upgrade` (the hand-off
/// `desktop_handle_upgrade` path) drives it -- a running desktop never checks on
/// its own, so it stays on its installed version until the user upgrades by
/// hand. Spawn a background check on launch so a stale desktop updates itself.
///
/// Opt-out mirrors the CLI's `CHAN_UPDATE_CHECK=0` (`chan::update` `ENV_DISABLE`)
/// so one env silences both the CLI banner probe and this desktop check. The new
/// bundle is downloaded + installed in the background, then the launcher is
/// notified to show its update-ready dialog. The macOS `.app` and the Linux
/// AppImage have a signed desktop updater payload/feed; a Linux build that is
/// not an AppImage skips the check, and other platforms are explicit no-ops.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn spawn_launch_update_check(app: tauri::AppHandle) {
    // Mirror the CLI opt-out exactly: only the literal "0" disables it.
    if matches!(std::env::var("CHAN_UPDATE_CHECK"), Ok(v) if v == "0") {
        tracing::info!("on-launch update check disabled by CHAN_UPDATE_CHECK=0");
        return;
    }
    if let Some(reason) = desktop_updater_refusal() {
        tracing::info!(%reason, "on-launch update check skipped");
        return;
    }
    tauri::async_runtime::spawn(async move {
        let updater = match desktop_updater(&app) {
            Ok(u) => u,
            Err(e) => {
                tracing::warn!(error = %e, "on-launch update check: updater unavailable");
                return;
            }
        };
        match updater.check().await {
            Ok(Some(update)) => {
                let version = update.version.clone();
                if let Some(reason) = update_floor::refusal(&update) {
                    tracing::warn!(%version, %reason, "on-launch update skipped");
                    return;
                }
                tracing::info!(%version, "on-launch update available; downloading");
                let state = Arc::clone(&app.state::<Arc<AppState>>());
                // Serialize with a handoff `chan upgrade` (see
                // `AppState::update_gate`): only one driver replaces the image.
                let _gate = state.update_gate.lock().await;
                match update
                    .download_and_install(|_chunk, _total| {}, || {})
                    .await
                {
                    Ok(()) => {
                        // Re-affirm the `~/.local/bin` shims to the
                        // (possibly relocated) new binary, mirroring the
                        // `chan upgrade` install path.
                        match cs_install::install_bin_shims() {
                            Ok(n) => {
                                tracing::info!(shims = n, "re-affirmed bin shims after update")
                            }
                            Err(e) => {
                                tracing::warn!(error = %e, "re-affirming bin shims after update failed")
                            }
                        }
                        *state.update_installed_version.lock().unwrap() = Some(version.clone());
                        tracing::info!(%version, "on-launch update installed; notifying launcher");
                        notify_desktop_update_ready(&app, &version, true);
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "on-launch update download/install failed");
                    }
                }
            }
            Ok(None) => tracing::info!("on-launch update check: already up to date"),
            Err(e) => tracing::warn!(error = %e, "on-launch update check failed"),
        }
    });
}

/// The Windows arm of the on-launch check: download and verify in the
/// background, then stage the bytes and ask through the launcher's dialog.
/// Nothing is installed here, because on Windows the install is the exit
/// (the NSIS installer runs and relaunches the app); it runs only when the
/// user restarts from the dialog (`restart_desktop_after_update`).
#[cfg(windows)]
fn spawn_launch_update_check(app: tauri::AppHandle) {
    // Mirror the CLI opt-out exactly: only the literal "0" disables it.
    if matches!(std::env::var("CHAN_UPDATE_CHECK"), Ok(v) if v == "0") {
        tracing::info!("on-launch update check disabled by CHAN_UPDATE_CHECK=0");
        return;
    }
    if let Some(reason) = desktop_updater_refusal() {
        tracing::info!(%reason, "on-launch update check skipped");
        return;
    }
    tauri::async_runtime::spawn(async move {
        let updater = match desktop_updater(&app) {
            Ok(u) => u,
            Err(e) => {
                tracing::warn!(error = %e, "on-launch update check: updater unavailable");
                return;
            }
        };
        match updater.check().await {
            Ok(Some(update)) => {
                let version = update.version.clone();
                if let Some(reason) = update_floor::refusal(&update) {
                    tracing::warn!(%version, %reason, "on-launch update skipped");
                    return;
                }
                tracing::info!(%version, "on-launch update available; downloading");
                let state = Arc::clone(&app.state::<Arc<AppState>>());
                // Serialize with a handoff `chan upgrade` (see
                // `AppState::update_gate`): one driver stages or installs.
                let _gate = state.update_gate.lock().await;
                match update.download(|_chunk, _total| {}, || {}).await {
                    Ok(bytes) => {
                        *state.pending_update.lock().unwrap() = Some(PendingUpdate {
                            update,
                            bytes,
                            version: version.clone(),
                        });
                        tracing::info!(%version, "on-launch update downloaded; notifying launcher");
                        notify_desktop_update_ready(&app, &version, false);
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "on-launch update download failed");
                    }
                }
            }
            Ok(None) => tracing::info!("on-launch update check: already up to date"),
            Err(e) => tracing::warn!(error = %e, "on-launch update check failed"),
        }
    });
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn spawn_launch_update_check(_app: tauri::AppHandle) {
    // No signed desktop updater feed for this platform; nothing to check.
}

/// After an on-launch update lands, show the launcher where the user is
/// looking and let its in-window update dialog ask whether to relaunch now.
/// `installed` says whether the new bundle is already on disk (macOS, the
/// Linux AppImage: dismissing the dialog simply applies it on the next launch)
/// or staged for the installer that runs on restart (Windows). The event is
/// broadcast once the launcher is shown, so a launcher the show had to build
/// has loaded and subscribed; `launcher_panel::install` forwards it to every
/// launcher.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn notify_desktop_update_ready(app: &tauri::AppHandle, version: &str, installed: bool) {
    let app = app.clone();
    let payload = DesktopUpdateReadyPayload {
        version: version.to_string(),
        installed,
    };
    tauri::async_runtime::spawn(async move {
        launcher_panel::show_for_attention(&app).await;
        let _ = app.emit(DESKTOP_UPDATE_READY_EVENT, payload);
    });
}

/// Start this desktop again once a shutdown's drain is done, as Tauri's
/// restart does: under this process's own AppImage
/// ([`cs_install::appimage_path`]), the image with the managed `Env`'s
/// arguments, then exit. Tauri's own restart hands the new process this
/// process's environment, whose search paths name this process's mount, which
/// goes with it; here the new process gets the environment the user had
/// ([`appimage_relaunch_command`]), so its own runtime builds on the user's.
/// Off an AppImage, and when that start fails, Tauri's restart.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn relaunch(app: tauri::AppHandle) {
    #[cfg(target_os = "linux")]
    let appimage =
        cs_install::appimage_path().map(|image| (image.into_os_string(), app.env().args_os));
    #[cfg(not(target_os = "linux"))]
    let appimage = None;
    relaunch_with(
        appimage,
        std::env::vars_os(),
        |mut command| command.spawn().map(drop),
        || app.exit(0),
        || app.restart(),
    );
}

/// [`relaunch`]'s route, with the start of the new process, the exit and
/// Tauri's restart passed in, so a test can drive it without a desktop: an
/// `appimage` (the image and this process's arguments) is started through
/// [`appimage_relaunch_command`] from `parent`, and a start that works is
/// followed by the exit; with no image, or when the start fails, Tauri's
/// restart.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn relaunch_with(
    appimage: Option<(std::ffi::OsString, Vec<std::ffi::OsString>)>,
    parent: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
    spawn: impl FnOnce(std::process::Command) -> std::io::Result<()>,
    exit: impl FnOnce(),
    restart: impl FnOnce(),
) {
    if let Some((image, args)) = appimage {
        match spawn(appimage_relaunch_command(Path::new(&image), &args, parent)) {
            Ok(()) => return exit(),
            Err(error) => tracing::error!(
                %error,
                "relaunching the AppImage failed; falling back to the restart that keeps this \
                 environment"
            ),
        }
    }
    restart()
}

/// The relaunch of an AppImage desktop: the image at `appimage` with `args`
/// past `argv[0]`, as Tauri's restart starts it, handed the environment the
/// user had rather than `parent`, this process's
/// ([`chan_server::hand_appimage_host_env`]).
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn appimage_relaunch_command(
    appimage: &Path,
    args: &[std::ffi::OsString],
    parent: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
) -> std::process::Command {
    let mut command = std::process::Command::new(appimage);
    command.args(args.iter().skip(1));
    chan_server::hand_appimage_host_env(&mut command, parent);
    command
}

/// The launcher update dialog's Restart, answered by the in-window launcher's
/// IPC (launcher_panel.rs).
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn restart_desktop_after_update(app: tauri::AppHandle) -> Result<(), String> {
    let _ = begin_normal_shutdown(app, ShutdownAction::Restart);
    Ok(())
}

/// Windows: the dialog's restart installs the staged update. The drain runs
/// first, then the installer takes the bytes and relaunches the app.
#[cfg(windows)]
fn restart_desktop_after_update(app: tauri::AppHandle) -> Result<(), String> {
    if let Some(message) = windows_devserver_daemon_refusal(chan::self_managed_devserver_pid()) {
        return Err(message);
    }
    let state = Arc::clone(&app.state::<Arc<AppState>>());
    let pending = state.pending_update.lock().unwrap().take();
    let Some(PendingUpdate {
        update,
        bytes,
        version,
    }) = pending
    else {
        return Err(
            "no downloaded update is staged; relaunch chan-desktop to check again".to_string(),
        );
    };
    tracing::info!(%version, "installing the staged update and relaunching");
    match begin_normal_shutdown(
        app,
        ShutdownAction::InstallUpdate {
            update: Box::new(update),
            bytes,
        },
    ) {
        Ok(()) => Ok(()),
        // A quit or an earlier install is already draining: keep the staged
        // bytes so the dialog can retry once it settles, and say so.
        Err(ShutdownAction::InstallUpdate { update, bytes }) => {
            *state.pending_update.lock().unwrap() = Some(PendingUpdate {
                update: *update,
                bytes,
                version,
            });
            Err(
                "chan-desktop is already shutting down; the staged update was not installed, \
                 relaunch and restart again"
                    .to_string(),
            )
        }
        Err(_) => Err("chan-desktop is already shutting down".to_string()),
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn restart_desktop_after_update(_app: tauri::AppHandle) -> Result<(), String> {
    Err(format!(
        "desktop self-upgrade is not supported on {}",
        std::env::consts::OS
    ))
}

/// Result of a reachability probe for the connecting page or an open window
/// retarget. Loopback targets wait on 503 while the devserver restores its
/// tenants. Non-loopback targets also wait on gateway upstream failures (502
/// and 504) and their first 15 consecutive 404s per window and target.
/// `detail` is a short ASCII reason shown in the per-attempt row; `status` is the HTTP code
/// when a response arrived. `tunnel` is the routed tunnel's reason after
/// a failed probe and is absent for reachable targets or no matching route.
#[derive(Debug, Clone, Serialize)]
struct ProbeResult {
    reachable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<u16>,
    detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    tunnel: Option<String>,
}

/// Server-side cap so a black-hole host (packets dropped, no RST) can't
/// hang the probe and stack up overlapping in-flight requests behind the
/// page's retry loop.
const PROBE_TIMEOUT_SECS: u64 = 5;
const GATEWAY_404_PROBE_BOUND: u8 = 15;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeTargetKind {
    Loopback,
    Gateway,
}

fn probe_target_kind(raw_url: &str) -> ProbeTargetKind {
    let Ok(parsed) = url::Url::parse(raw_url) else {
        return ProbeTargetKind::Gateway;
    };
    let loopback = match parsed.host() {
        Some(url::Host::Ipv4(address)) => address.is_loopback(),
        Some(url::Host::Ipv6(address)) => address.is_loopback(),
        Some(url::Host::Domain(domain)) => {
            domain.eq_ignore_ascii_case("localhost")
                || domain
                    .to_ascii_lowercase()
                    .strip_suffix(".localhost")
                    .is_some()
        }
        None => false,
    };
    if loopback {
        ProbeTargetKind::Loopback
    } else {
        ProbeTargetKind::Gateway
    }
}

fn probe_response_reachable(
    target: ProbeTargetKind,
    status: Option<reqwest::StatusCode>,
    gateway_404_count: u8,
) -> bool {
    status.is_some_and(|status| {
        status != reqwest::StatusCode::SERVICE_UNAVAILABLE
            && !(target == ProbeTargetKind::Gateway
                && status == reqwest::StatusCode::NOT_FOUND
                && gateway_404_count <= GATEWAY_404_PROBE_BOUND)
            && (target == ProbeTargetKind::Loopback
                || !matches!(
                    status,
                    reqwest::StatusCode::BAD_GATEWAY | reqwest::StatusCode::GATEWAY_TIMEOUT
                ))
    })
}

fn probe_result_for(
    counts: &Mutex<HashMap<(String, String), u8>>,
    label: &str,
    url: &str,
    status: Option<reqwest::StatusCode>,
    detail: String,
) -> ProbeResult {
    let target = probe_target_kind(url);
    let mut counts = counts.lock().unwrap();
    let key = (label.to_owned(), url.to_owned());
    let count =
        if target == ProbeTargetKind::Gateway && status == Some(reqwest::StatusCode::NOT_FOUND) {
            let count = counts.entry(key).or_default();
            *count = count.saturating_add(1).min(GATEWAY_404_PROBE_BOUND + 1);
            *count
        } else {
            counts.remove(&key);
            0
        };
    drop(counts);
    ProbeResult {
        reachable: probe_response_reachable(target, status, count),
        status: status.map(|status| status.as_u16()),
        detail,
        tunnel: None,
    }
}

pub(crate) fn clear_gateway_404_counts_for_window(
    counts: &Mutex<HashMap<(String, String), u8>>,
    label: &str,
) {
    counts
        .lock()
        .unwrap()
        .retain(|(window, _), _| window != label);
}

/// Read the route after a failed probe: a mapped host is routed without
/// DNS, while any other host follows the proxy's resolved-address rule.
async fn tunnel_reason_for_probe(fabric: &wireguard::WireguardFabric, url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    let host = parsed.host()?;
    let port = parsed.port_or_known_default()?;
    // The proxy matches host maps only for names, never address literals.
    let name = match &host {
        url::Host::Domain(name) => *name,
        url::Host::Ipv4(_) | url::Host::Ipv6(_) => "",
    };
    if let Some(reason) = fabric.reason_for_destination(name, &[]) {
        return reason;
    }
    let addresses: Vec<std::net::IpAddr> = match host {
        url::Host::Ipv4(ip) => vec![ip.into()],
        url::Host::Ipv6(ip) => vec![ip.into()],
        url::Host::Domain(name) => tokio::time::timeout(
            std::time::Duration::from_secs(2),
            tokio::net::lookup_host((name, port)),
        )
        .await
        .ok()?
        .ok()?
        .map(|address| address.ip())
        .collect(),
    };
    fabric.reason_for_destination(name, &addresses).flatten()
}

async fn with_tunnel_reason(
    mut result: ProbeResult,
    fabric: Option<&wireguard::WireguardFabric>,
    url: &str,
) -> ProbeResult {
    if !result.reachable {
        if let Some(fabric) = fabric {
            result.tunnel = tunnel_reason_for_probe(fabric, url).await;
        }
    }
    result
}

/// Reachability probe used by the connecting page and directly by Rust when
/// retargeting an open window. A new devserver window loads the bundled local
/// `connecting.html`, whose retry loop calls this command before navigating.
/// Open-window retargets call it once and keep their page if it is not ready.
/// Runs from Rust because the connecting page's CSP (`default-src 'self'`)
/// blocks cross-origin `fetch`. Authentication cookies for the target origin
/// are copied from the webview when available so the probe can distinguish a
/// registered-but-not-answering gateway devserver from a live one. Gateway 404
/// counts are shared with Rust retargets and cleared when the window is destroyed.
#[tauri::command]
async fn probe_url(window: tauri::WebviewWindow, url: String) -> ProbeResult {
    let state = window.state::<Arc<AppState>>();
    let label = window.label();
    let client = match crate::wireguard::client_builder().and_then(|builder| {
        builder
            .timeout(std::time::Duration::from_secs(PROBE_TIMEOUT_SECS))
            .build()
            .map_err(|e| e.to_string())
    }) {
        Ok(c) => c,
        Err(e) => {
            let result = probe_result_for(
                &state.gateway_404_counts,
                label,
                &url,
                None,
                format!("probe client error: {e}"),
            );
            return with_tunnel_reason(result, state.wireguard.as_deref(), &url).await;
        }
    };
    let mut request = client.get(&url);
    if let Ok(parsed) = url::Url::parse(&url) {
        if let Ok(cookies) = window.cookies_for_url(parsed) {
            let cookie_header = cookies
                .iter()
                .map(|cookie| format!("{}={}", cookie.name(), cookie.value()))
                .collect::<Vec<_>>()
                .join("; ");
            if !cookie_header.is_empty() {
                if let Ok(value) = reqwest::header::HeaderValue::from_str(&cookie_header) {
                    request = request.header(reqwest::header::COOKIE, value);
                }
            }
        }
    }
    let result = match request.send().await {
        Ok(resp) => {
            let status = resp.status();
            probe_result_for(
                &state.gateway_404_counts,
                label,
                &url,
                Some(status),
                status.to_string(),
            )
        }
        Err(e) => probe_result_for(
            &state.gateway_404_counts,
            label,
            &url,
            None,
            probe_error_detail(&e),
        ),
    };
    with_tunnel_reason(result, state.wireguard.as_deref(), &url).await
}

/// Collapse a reqwest error to the transport-failure class the
/// connecting screen's row cares about. reqwest's own Display is verbose
/// and embeds the full URL, so we surface a short ASCII label instead.
fn probe_error_detail(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        "timed out".to_string()
    } else if e.is_connect() {
        "could not connect".to_string()
    } else if e.is_request() {
        "request failed".to_string()
    } else {
        "unreachable".to_string()
    }
}

/// Host OS the desktop shell is running on, as `std::env::consts::OS`
/// (`"macos"`, `"linux"`, `"windows"`, ...), for SPA features that exist
/// on one platform only. Sourced from the compiled-in target triple rather
/// than a `navigator.userAgent` sniff so the answer is exact and cannot be
/// spoofed by a webview UA string.
#[tauri::command]
fn platform_os() -> String {
    std::env::consts::OS.to_string()
}

/// Clipboard text for the terminal's right-click "Paste". Read natively
/// via `arboard` rather than the webview's `navigator.clipboard.readText()`,
/// which pops WKWebView's DOM-paste "Paste" button (a WebKit privacy
/// affordance with no JS opt-out). An empty / non-text clipboard maps
/// to "" so the SPA just treats it as nothing-to-paste; other failures
/// surface as an Err the SPA logs before falling back to the web API.
fn clipboard_read_text() -> Result<String, String> {
    match on_clipboard(|c| optional_content(c.get_text())) {
        Ok(text) => Ok(text.unwrap_or_default()),
        Err(e) => Err(e.to_string()),
    }
}

/// Write clipboard text natively for the terminal's OSC 52 copy. An OSC 52
/// sequence carries no user gesture, which a WKWebView's
/// `navigator.clipboard.writeText()` can reject, so the SPA routes the write
/// here through `arboard`. Any failure surfaces as an Err the SPA logs before
/// falling back to the web API.
fn clipboard_write_text(text: String) -> Result<(), String> {
    on_clipboard(|c| c.set_text(text)).map_err(|e| e.to_string())
}

/// Choose PRIMARY explicitly; arboard's default is CLIPBOARD. The operation
/// is injected so the selection choice and absent-text handling can be tested
/// without connecting to a display server.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn primary_selection_read(
    read: impl FnOnce(arboard::LinuxClipboardKind) -> Result<String, arboard::Error>,
) -> Result<Option<String>, arboard::Error> {
    optional_content(read(arboard::LinuxClipboardKind::Primary))
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn primary_selection_write(
    text: String,
    write: impl FnOnce(arboard::LinuxClipboardKind, String) -> Result<(), arboard::Error>,
) -> Result<(), arboard::Error> {
    write(arboard::LinuxClipboardKind::Primary, text)
}

/// A compositor may support CLIPBOARD without PRIMARY. That refusal must
/// reach the caller without dropping the handle that still owns CLIPBOARD;
/// connection failures keep the cache's usual reconnect-on-next-use rule.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn primary_selection_attempt<T>(
    result: Result<T, arboard::Error>,
) -> Result<Result<T, arboard::Error>, arboard::Error> {
    match result {
        Ok(value) => Ok(Ok(value)),
        Err(e @ arboard::Error::ClipboardNotSupported) => Ok(Err(e)),
        Err(e) => Err(e),
    }
}

/// Read the Linux PRIMARY selection without asking the webview to paste.
/// An absent text representation is None; unsupported platforms refuse.
#[tauri::command]
async fn read_primary_selection() -> Result<Option<String>, String> {
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    {
        use arboard::GetExtLinux;
        run_clipboard_op(|| {
            on_clipboard(|c| {
                primary_selection_attempt(primary_selection_read(|kind| {
                    c.get().clipboard(kind).text()
                }))
            })
            .and_then(|result| result)
            .map_err(|e| e.to_string())
        })
        .await
    }
    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
    Err("PRIMARY selection is not supported on this platform".into())
}

/// Own PRIMARY through the same long-lived handle as CLIPBOARD, without
/// replacing CLIPBOARD. Dropping a temporary owner would lose the selection.
#[tauri::command]
async fn write_primary_selection(text: String) -> Result<(), String> {
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    {
        use arboard::SetExtLinux;
        run_clipboard_op(move || {
            on_clipboard(|c| {
                primary_selection_attempt(primary_selection_write(text, |kind, text| {
                    c.set().clipboard(kind).text(text)
                }))
            })
            .and_then(|result| result)
            .map_err(|e| e.to_string())
        })
        .await
    }
    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
    {
        let _ = text;
        Err("PRIMARY selection is not supported on this platform".into())
    }
}

/// Read a PNG image off the OS clipboard for `cs paste` of an image, bypassing
/// WKWebView's paste button like the text read. arboard returns raw RGBA
/// (`ImageData`), so encode it to PNG (what the terminal deals in). An
/// image-less clipboard maps to `Ok(None)` so the SPA just tries the next
/// representation.
fn clipboard_read_image() -> Result<Option<Vec<u8>>, String> {
    let image = match on_clipboard(|c| optional_content(c.get_image())) {
        Ok(Some(image)) => image,
        Ok(None) => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    let width = u32::try_from(image.width).map_err(|_| "clipboard image too wide".to_string())?;
    let height = u32::try_from(image.height).map_err(|_| "clipboard image too tall".to_string())?;
    let buffer = image::RgbaImage::from_raw(width, height, image.bytes.into_owned())
        .ok_or_else(|| "clipboard image buffer size mismatch".to_string())?;
    let mut png = std::io::Cursor::new(Vec::new());
    buffer
        .write_to(&mut png, image::ImageFormat::Png)
        .map_err(|e| format!("encode clipboard png: {e}"))?;
    Ok(Some(png.into_inner()))
}

/// Allocation/dimension caps for decoding an incoming clipboard PNG. A tiny
/// PNG can declare enormous dimensions (a decompression bomb), so bound the
/// decode instead of letting `w*h*4` OOM the desktop process. The alloc cap is
/// the real guard; the dimension caps reject absurd sizes early.
fn clipboard_image_limits() -> image::Limits {
    let mut limits = image::Limits::no_limits();
    limits.max_image_width = Some(16_384);
    limits.max_image_height = Some(16_384);
    limits.max_alloc = Some(512 * 1024 * 1024);
    limits
}

/// Write a PNG image onto the OS clipboard for `cs copy` of an image. The SPA
/// sends PNG bytes (it normalizes any raster to PNG first); arboard wants raw
/// RGBA, so decode the PNG to RGBA `ImageData` under a bounded decoder (a
/// hostile PNG can declare huge dimensions). Any failure surfaces as an Err the
/// CLI reports.
fn clipboard_write_image(bytes: Vec<u8>) -> Result<(), String> {
    let mut reader = image::ImageReader::with_format(
        std::io::Cursor::new(bytes.as_slice()),
        image::ImageFormat::Png,
    );
    reader.limits(clipboard_image_limits());
    let decoded = reader
        .decode()
        .map_err(|e| format!("decode clipboard png: {e}"))?
        .to_rgba8();
    let (width, height) = (decoded.width() as usize, decoded.height() as usize);
    let image = arboard::ImageData {
        width,
        height,
        bytes: std::borrow::Cow::Owned(decoded.into_raw()),
    };
    on_clipboard(|c| c.set_image(image)).map_err(|e| e.to_string())
}

/// Read HTML off the OS clipboard for `cs paste --html`. An HTML-less clipboard
/// maps to `Ok(None)`. Native arboard read, mirroring [`clipboard_read_text`].
fn clipboard_read_html() -> Result<Option<String>, String> {
    match on_clipboard(|c| optional_content(c.get().html())) {
        Ok(html) => Ok(html),
        Err(e) => Err(e.to_string()),
    }
}

/// Write HTML (with a plain-text fallback) onto the OS clipboard for
/// `cs copy --html`, so a real browser reading the OS clipboard (a paste into
/// Gmail) keeps the formatting. arboard's HTML setter carries the alt text for
/// plain-only targets.
fn clipboard_write_html(html: String, alt_text: String) -> Result<(), String> {
    on_clipboard(|c| c.set().html(html, Some(alt_text))).map_err(|e| e.to_string())
}

/// An absent representation is not a failure: `ContentNotAvailable` means the
/// clipboard holds no such kind, which every read treats as `None`. Classifying
/// it inside the operation keeps `with_cached_clipboard` from mistaking it for a
/// broken connection and discarding the handle that OWNS the selection on Linux.
fn optional_content<T>(result: Result<T, arboard::Error>) -> Result<Option<T>, arboard::Error> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(arboard::Error::ContentNotAvailable) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Acquire the OS clipboard and run one operation on it, off Linux: a fresh
/// handle per operation, which is what every platform did before Linux needed
/// its own lifetime. macOS's NSPasteboard is a server-side clipboard, so the
/// handle's lifetime carries no meaning, and on Windows `Clipboard::new()` OPENS
/// the OLE clipboard, which must be closed promptly or every other app is
/// locked out of it. Errors stay `arboard::Error` so each command maps
/// acquisition and operation failures together.
#[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
fn on_clipboard<T>(
    op: impl FnOnce(&mut arboard::Clipboard) -> Result<T, arboard::Error>,
) -> Result<T, arboard::Error> {
    arboard::Clipboard::new().and_then(|mut clipboard| op(&mut clipboard))
}

/// Acquire the OS clipboard and run one operation on it, on the X11 and Wayland
/// desktops (Linux and FreeBSD): ONE handle for the whole process, connected on
/// first use and reused afterwards.
///
/// X11 and the wlr data-control protocol serve a selection FROM THE OWNING
/// CLIENT -- the bytes live in the owner, not in the display server. A handle
/// created per operation makes chan the owner for microseconds and then drops
/// it, so a `cs copy` is released before the session's clipboard manager can
/// take a copy and the paste target still sees the previous contents (arboard
/// says as much in its own drop-time warning). Keeping the handle alive keeps
/// chan a real owner, which is what arboard documents as the fix.
///
/// Every caller already runs under [`run_clipboard_op`]'s guard, so this lock is
/// uncontended in practice; it is here to own mutable static state safely, not
/// to serialize.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn on_clipboard<T>(
    op: impl FnOnce(&mut arboard::Clipboard) -> Result<T, arboard::Error>,
) -> Result<T, arboard::Error> {
    static CLIPBOARD: OnceLock<Mutex<Option<arboard::Clipboard>>> = OnceLock::new();
    let mut slot = match CLIPBOARD.get_or_init(|| Mutex::new(None)).lock() {
        Ok(slot) => slot,
        // A panic inside an operation leaves the cached handle's state unknown,
        // so recover the lock but reconnect from scratch.
        Err(poisoned) => {
            let mut slot = poisoned.into_inner();
            *slot = None;
            slot
        }
    };
    with_cached_clipboard(&mut slot, arboard::Clipboard::new, op)
}

/// Reuse `slot`'s handle, connecting on first use, and discard it whenever an
/// operation fails so the next one reconnects: a handle whose display-server
/// connection died (the X session restarted under us) would otherwise fail every
/// later operation for the life of the process. Generic over the handle so the
/// reuse and discard rules are testable without a clipboard server.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn with_cached_clipboard<C, T, E>(
    slot: &mut Option<C>,
    connect: impl FnOnce() -> Result<C, E>,
    op: impl FnOnce(&mut C) -> Result<T, E>,
) -> Result<T, E> {
    let handle = match slot {
        Some(handle) => handle,
        None => slot.insert(connect()?),
    };
    let result = op(handle);
    if result.is_err() {
        *slot = None;
    }
    result
}

/// Process-wide serialization for the native clipboard off macOS: one clipboard
/// operation at a time while holding this guard. The X11 selection dance and
/// Windows' OLE clipboard both misbehave when two of them run at once, and
/// async commands run concurrently, so the mutual exclusion must be explicit
/// rather than inherited from a single invoke thread.
#[cfg(not(target_os = "macos"))]
fn clipboard_serial_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// Run one clipboard operation on the blocking pool, serialized against every
/// other one. arboard's X11 backend waits on the selection owner to answer a
/// target, which a dead or uncooperative owner never does, so a synchronous
/// command holds the Tauri invoke thread for seconds and the window cannot even
/// render the `cs paste` request card. The guard is taken INSIDE the blocking
/// closure so a queued operation parks a pool thread, never the async runtime.
#[cfg(not(target_os = "macos"))]
async fn run_clipboard_op<T, F>(op: F) -> Result<T, String>
where
    F: FnOnce() -> Result<T, String> + Send + 'static,
    T: Send + 'static,
{
    let joined = tauri::async_runtime::spawn_blocking(move || {
        let _guard = clipboard_serial_lock()
            .lock()
            .map_err(|_| "clipboard lock poisoned".to_string())?;
        op()
    })
    .await;
    clipboard_join_result(joined)
}

/// Flatten a clipboard blocking task's join result: the operation's own error
/// rides through untouched, and a task that panicked or was cancelled becomes
/// an ordinary command error rather than an unwrap on the invoke path.
#[cfg(not(target_os = "macos"))]
fn clipboard_join_result<T>(joined: tauri::Result<Result<T, String>>) -> Result<T, String> {
    joined.map_err(|e| format!("clipboard task failed: {e}"))?
}

// The six clipboard commands. macOS keeps them synchronous, so each one runs on
// the main thread NSPasteboard expects; every other platform makes them async
// over `run_clipboard_op`, so a stalled clipboard owner cannot hold the invoke
// thread. Same names either way, so the ACL and the SPA see one surface.

/// See [`clipboard_read_text`].
#[cfg(target_os = "macos")]
#[tauri::command]
fn read_clipboard_text() -> Result<String, String> {
    clipboard_read_text()
}

/// See [`clipboard_read_text`].
#[cfg(not(target_os = "macos"))]
#[tauri::command]
async fn read_clipboard_text() -> Result<String, String> {
    run_clipboard_op(clipboard_read_text).await
}

/// See [`clipboard_write_text`].
#[cfg(target_os = "macos")]
#[tauri::command]
fn write_clipboard_text(text: String) -> Result<(), String> {
    clipboard_write_text(text)
}

/// See [`clipboard_write_text`].
#[cfg(not(target_os = "macos"))]
#[tauri::command]
async fn write_clipboard_text(text: String) -> Result<(), String> {
    run_clipboard_op(move || clipboard_write_text(text)).await
}

/// See [`clipboard_read_image`].
#[cfg(target_os = "macos")]
#[tauri::command]
fn read_clipboard_image() -> Result<Option<Vec<u8>>, String> {
    clipboard_read_image()
}

/// See [`clipboard_read_image`].
#[cfg(not(target_os = "macos"))]
#[tauri::command]
async fn read_clipboard_image() -> Result<Option<Vec<u8>>, String> {
    run_clipboard_op(clipboard_read_image).await
}

/// See [`clipboard_write_image`].
#[cfg(target_os = "macos")]
#[tauri::command]
fn write_clipboard_image(bytes: Vec<u8>) -> Result<(), String> {
    clipboard_write_image(bytes)
}

/// See [`clipboard_write_image`].
#[cfg(not(target_os = "macos"))]
#[tauri::command]
async fn write_clipboard_image(bytes: Vec<u8>) -> Result<(), String> {
    run_clipboard_op(move || clipboard_write_image(bytes)).await
}

/// See [`clipboard_read_html`].
#[cfg(target_os = "macos")]
#[tauri::command]
fn read_clipboard_html() -> Result<Option<String>, String> {
    clipboard_read_html()
}

/// See [`clipboard_read_html`].
#[cfg(not(target_os = "macos"))]
#[tauri::command]
async fn read_clipboard_html() -> Result<Option<String>, String> {
    run_clipboard_op(clipboard_read_html).await
}

/// See [`clipboard_write_html`].
#[cfg(target_os = "macos")]
#[tauri::command]
fn write_clipboard_html(html: String, alt_text: String) -> Result<(), String> {
    clipboard_write_html(html, alt_text)
}

/// See [`clipboard_write_html`].
#[cfg(not(target_os = "macos"))]
#[tauri::command]
async fn write_clipboard_html(html: String, alt_text: String) -> Result<(), String> {
    run_clipboard_op(move || clipboard_write_html(html, alt_text)).await
}

/// Raise the window of a Window menu Open row. The section lists minimized
/// windows too, so the row takes the shared raise (`raise.rs`), which
/// restores a minimized window before it shows and focuses it.
fn show_window(app: &tauri::AppHandle, label: &str) -> Result<(), String> {
    if let Some(w) = app.get_webview_window(label) {
        raise::raise_window(&w).map_err(err)?;
    }
    Ok(())
}

/// The devserver library id of a watcher-opened devserver window label
/// (`lib-<id>::<window_id>`); `None` for a local or non-watcher label.
fn devserver_library_id_from_window_label(label: &str) -> Option<&str> {
    label
        .split_once("::")
        .map(|(library_id, _)| library_id)
        .filter(|library_id| library_id.starts_with("lib-"))
}

/// The devserver owning a watcher-opened devserver window, resolved through
/// the feed's library id map.
fn devserver_id_for_window_label(feed: &DevserverFeed, label: &str) -> Option<String> {
    let library_id = devserver_library_id_from_window_label(label)?;
    feed.devserver_id_for_library(library_id)
}

/// The Computers card that Show in Computers brings to the front for the
/// window `label`: its devserver's, named by the devserver's id, which is the
/// card's key on the Computers screen. `Ok(None)` when no devserver holds the
/// window's library any more, where the screen opens at its first card. A
/// window that no devserver serves (a local window, a control terminal) is
/// refused.
fn devserver_card_for_window(feed: &DevserverFeed, label: &str) -> Result<Option<String>, String> {
    let library_id = devserver_library_id_from_window_label(label)
        .ok_or_else(|| format!("{label} is not a devserver window"))?;
    Ok(feed.devserver_id_for_library(library_id))
}

/// Reload the calling webview window. Backs the SPA's tab
/// context-menu "Reload" entry AND the
/// `Cmd+R` accelerator wired in `KEY_BRIDGE_JS`. The accelerator
/// path bypasses the SPA event bus and invokes this command
/// directly so a SPA-side fault (frozen Svelte runtime, JS error
/// in the chord handler) doesn't lock the dev affordance away.
///
/// `token_stored` says whether the page, as it asked, still held its access
/// token in session storage, where an in-page reload looks for it; `None`
/// from a page that does not say. Generic over the runtime so that the mock
/// runtime can invoke it as a page does, by its IPC name and argument keys.
#[tauri::command]
fn reload_window<R: tauri::Runtime>(
    state: State<Arc<AppState>>,
    window: tauri::WebviewWindow<R>,
    token_stored: Option<bool>,
) -> Result<(), String> {
    if route_window_reload(state.inner(), window.label(), token_stored)? {
        return Ok(());
    }
    reload_in_page(&window)
}

/// Reload `window` in page, through the page's own `location.reload()` rather
/// than the webview's native reload, so the page reloads as it would by
/// itself: the same URL with its fragment, and its session storage kept.
pub(crate) fn reload_in_page<R: tauri::Runtime>(
    window: &tauri::WebviewWindow<R>,
) -> Result<(), String> {
    window
        .eval("window.location.reload()")
        .map_err(|e| format!("reloading window: {e}"))
}

/// Hand a Reload of the window `label` to the window watcher that owns it.
/// `token_stored` is the page's reading of its stored token (see
/// [`reload_window`]). `Ok(true)` when a watcher took it and navigates the
/// window to its record's URL; `Ok(false)` leaves the Reload to the page's own
/// `location.reload()`.
fn route_window_reload(
    state: &Arc<AppState>,
    label: &str,
    token_stored: Option<bool>,
) -> Result<bool, String> {
    if reload_local_window_from_feed(state, label, token_stored) {
        return Ok(true);
    }
    reload_devserver_window_from_feed(state, label)
}

/// Ask the local window watcher to navigate this existing native window to
/// its record's URL, token included, when its page says its stored token is
/// gone. The page keeps its token only in session storage, which WebKit can
/// lose with its network process while the page runs on with the token in
/// memory, so its own reload would come back with none; the record carries the
/// serving tenant's live token at every snapshot. A page that still holds its
/// token, or does not say, reloads in page, which keeps what only a reload
/// keeps: its fragment and the state it left in session storage. A desktop
/// whose watcher has not started, a label with no record in the local feed
/// (an off workspace's windows are not in it) and a record with no token (no
/// tenant serves it yet) leave the Reload in page too.
fn reload_local_window_from_feed(
    state: &AppState,
    label: &str,
    token_stored: Option<bool>,
) -> bool {
    if token_stored != Some(false) || !label.starts_with("local::") {
        return false;
    }
    let (Some(view), Some(embedded)) = (state.local_watcher_view(), state.embedded()) else {
        return false;
    };
    let tokened = embedded
        .local_window_records()
        .iter()
        .any(|record| window_watcher::native_label(record) == label && !record.token.is_empty());
    tokened && view.request_reload(label)
}

/// Ask the connection's watcher to retarget this existing native window from
/// its fresh feed snapshot. A not-ready attempt keeps the page and waits for
/// the watcher's next try. Missing connections or absent/stopped watchers leave
/// Reload to the in-page `location.reload()` through `Ok(false)`.
fn reload_devserver_window_from_feed(state: &Arc<AppState>, label: &str) -> Result<bool, String> {
    if !label.starts_with("lib-") {
        return Ok(false);
    }
    let Some((devserver_id, record)) = state.devserver_feed.record_for_native_label(label) else {
        return Ok(false);
    };
    if record.token.is_empty() {
        return Ok(false);
    }
    let connected = state.devservers.get(&devserver_id).is_some();
    let views = state.devserver_watcher_views.lock().unwrap();
    Ok(window_watcher_wiring::request_devserver_reload(
        label,
        connected,
        views.get(&devserver_id).map(Arc::as_ref),
    ))
}

/// Open the DevTools inspector on the calling webview. Mirrors
/// the SPA's "Open Inspector" context-menu entry
/// AND the `Cmd+Opt+I` accelerator in `KEY_BRIDGE_JS`. Requires
/// the `devtools` Cargo feature on the `tauri` crate (enabled in
/// `desktop/src-tauri/Cargo.toml`) so release builds carry the
/// inspector affordance, not just debug builds. Tauri 2 removed
/// the `app.devTools` JSON config key in favour of this
/// compile-time flag.
#[tauri::command]
fn open_devtools(window: tauri::WebviewWindow) {
    window.open_devtools();
}

/// New Window from a menu-less SPA window's key bridge (Ctrl+Shift+N
/// off-mac; also a control terminal's Ctrl+Shift+T, whose New-terminal
/// chord means a standalone terminal). Off macOS only the launcher keeps
/// a menubar, so these windows route the chord over IPC -- focus-proof
/// and live on the connecting screen, where the SPA command bus is dead.
/// The routing mirrors the launcher menu's New Window item but keyed on
/// the INVOKING window's label instead of focus: a workspace-class
/// window (a watcher-opened `local::` or `lib-` window)
/// opens another window of its OWN connection; anything else (a control
/// terminal) spawns a standalone terminal.
#[tauri::command]
fn open_new_window(app: tauri::AppHandle, window: tauri::WebviewWindow) -> Result<(), String> {
    let label = window.label();
    if serve::is_workspace_webview_label(label) {
        open_new_window_for_label(&app, label)
    } else {
        spawn_terminal_window(&app);
        Ok(())
    }
}

/// Quit from a menu-less SPA window's key bridge (Ctrl+Q off-mac): the
/// same confirm-then-quit flow the launcher's Quit menu item runs. The
/// launcher's own Ctrl+Q stays with its native menu item; macOS is
/// untouched (Cmd+Q is the menubar's).
#[tauri::command]
fn request_app_quit(app: tauri::AppHandle) {
    request_quit(&app);
}

#[tauri::command]
fn prepare_window_close(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    occupancy: String,
    terminal_exit: bool,
) -> Result<Option<native_close::Decision>, String> {
    native_close::prepare(&app, window.label(), occupancy, terminal_exit)
}

#[tauri::command]
async fn answer_window_close(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    decision: String,
    occupancy: String,
    close: bool,
    moved: Option<native_close::MovedTerminal>,
) -> Result<native_close::Answer, String> {
    native_close::answer(app, window, &decision, &occupancy, close, moved).await
}

#[tauri::command]
async fn native_terminal_state(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
) -> Result<Option<chan_server::NativeTerminalClaim>, String> {
    let state = Arc::clone(app.state::<Arc<AppState>>().inner());
    let label = window.label();
    if let Some(id) = label.strip_prefix("local::") {
        return Ok(state
            .embedded()
            .and_then(|embedded| embedded.native_terminal_claim(id)));
    }
    let Some((devserver, record)) = state.devserver_feed.record_for_native_label(label) else {
        return Ok(None);
    };
    if !native_close::eligible_terminal(&record) {
        return Ok(None);
    }
    let conn = state
        .devservers
        .get(&devserver)
        .ok_or("window owner disconnected")?;
    let snapshot = state.devserver_feed.native_terminal_snapshot(&record)?;
    let claim =
        devserver::claim_native_terminal(&conn, &record, &state.native_closes.identity(label))
            .await?;
    state
        .devserver_feed
        .set_native_terminal(&snapshot, &record, claim)
}

/// Close-cascade tail. The SPA
/// invokes this when the last tab and then the last empty pane of a
/// workspace window are closed: close the window, and -- only if this
/// was the LAST chan SPA window -- bring the launcher (the
/// native-desktop workspace list) back to the foreground so the user
/// isn't left with no window. The launcher's CloseRequested handler
/// hides rather than destroys it (see the setup hook), so re-showing
/// is instant.
///
/// When OTHER SPA windows remain we must NOT raise the launcher: a
/// cross-window terminal MOVE empties (and thus closes) the source
/// window, and unconditionally focusing the launcher there stole focus
/// from the drop-target window. Leaving the launcher alone lets the OS
/// keep focus on the frontmost remaining window -- the window the user
/// just dropped the terminal into.
#[tauri::command]
async fn request_close_window(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
) -> Result<(), String> {
    if window.label().starts_with("lib-") || window.label().starts_with("control-terminal-") {
        let label = window.label().to_string();
        let reading_app = app.clone();
        let (send, receive) = tokio::sync::oneshot::channel();
        app.run_on_main_thread(move || {
            let page = serve::read_page(&reading_app, &label);
            if label.starts_with("control-terminal-") || page == serve::PageReading::Connecting {
                crate::native_close::request_without_page(&reading_app, &label, page);
                let _ = send.send(None);
            } else {
                let _ = send.send(Some(page));
            }
        })
        .map_err(err)?;
        match receive
            .await
            .map_err(|_| "the main-thread page reading was dropped".to_string())?
        {
            Some(page) => close_window_with_page(app, window, Some(page)).await,
            None => Ok(()),
        }
    } else {
        close_window_with_page(app, window, None).await
    }
}

/// Close `window` as `request_close_window` does. `page` is the page that a
/// route read from the window's webview on the main thread before it runs
/// this close: the command, the close button and the macOS menu for a devserver
/// window. A route without a reading lets `close_devserver_window` read once.
async fn close_window_with_page(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    page: Option<serve::PageReading>,
) -> Result<(), String> {
    let closing = window.label();
    // A control terminal WINDOW close is explicit teardown of that row. The
    // script/PTY-exit watcher is the path that keeps the row and emits launcher
    // attention; once the window itself is closed, reap the row/tenant so it
    // cannot linger flashing in the launcher.
    if let Some(id) = closing.strip_prefix("control-terminal-") {
        let state = app.state::<Arc<AppState>>();
        let id = id.to_string();
        close_devserver_control_terminal(&app, &state, &id).await;
        return Ok(());
    }
    // A watcher-managed local window (`local::<window_id>`) emptied (last
    // pane/tab closed, ^W/^D/Cmd+W): DISCARD its registry record -- which reaps
    // its sessions and fires the feed -- so the watcher reconciles the native
    // window closed. The record is gone, so it can NEVER reopen (the boomerang
    // bug a bare destroy hit: the record stayed live and reconcile reopened it).
    if let Some(window_id) = closing.strip_prefix("local::") {
        if let Some(embedded) = app.state::<Arc<AppState>>().embedded() {
            match embedded.discard_window(window_id) {
                Ok(_) => return Ok(()),
                Err(e) => {
                    tracing::warn!(window = %window_id, error = %e, "discarding an emptied window failed; destroying");
                }
            }
        }
    }
    if closing.starts_with("lib-") {
        return close_devserver_window(&app, &window, page);
    }
    // `destroy()`, not `close()`: this is the SPA's DELIBERATE close-cascade
    // (last tab, then last pane, just closed -- the window is empty). `close()`
    // would fire `CloseRequested`, where the close-on-red-dot handler prompts
    // instead of closing SPA windows; an empty window is worthless buried.
    // Destroy skips the request phase and goes straight to `Destroyed` cleanup.
    window.destroy().map_err(err)
}

/// Close a watcher-managed DEVSERVER window (`lib-<library_id>::<window_id>`).
/// On its connecting page the close hides it and keeps its record. Anywhere
/// else it closes immediately while its registry DELETE runs asynchronously.
/// Record the close intent before destroying the native surface. A stale feed
/// snapshot must keep treating this label as suppressed when the DELETE cannot
/// reach the server; reconnect retries the same intent without reopening it.
/// `page` is the page that the close's route read from the window's webview
/// before it spawned the close; with `None`, the close reads the page itself.
/// Generic over the Tauri runtime so a test can drive it with the mock app.
fn close_devserver_window<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    window: &tauri::WebviewWindow<R>,
    page: Option<serve::PageReading>,
) -> Result<(), String> {
    let state = Arc::clone(app.state::<Arc<AppState>>().inner());
    let label = window.label().to_string();
    match page.unwrap_or_else(|| serve::read_page(app, &label)) {
        // A window still on its connecting page is waiting for its devserver,
        // and its record there holds the window's terminal sessions. A close
        // there stops the wait and hides the window, as the live page's Hide
        // does: the record and its sessions stay. The destroy does not wait
        // for the watcher's reconcile, which closes nothing when the
        // devserver has no view registered. With a view, the window is
        // listed with the hidden windows and reopens from the Window menu.
        // With no view, a pending hide keeps the window in the hidden list.
        // The next connect keeps it closed and retries the hide after its
        // first feed frame.
        serve::PageReading::Connecting => {
            serve::bury_window_now(app, &state, &label);
            return window.destroy().map_err(err);
        }
        // No page was read: the window is gone, as it is for a second close
        // that runs after the first one destroyed it, or its URL cannot be
        // read. Nothing says it left the connecting page, so its record
        // stays. A bury would store the label over the title that the first
        // close kept, so the close changes no list either and destroys what
        // is left of the native window.
        serve::PageReading::Unread => {
            tracing::info!(window = %label, "closed devserver window shows no page; its record stays");
            return window.destroy().map_err(err);
        }
        // Another page: the close discards the window's record.
        serve::PageReading::Other => {}
    }
    if let Some((devserver_id, record)) = state.devserver_feed.record_for_native_label(&label) {
        state.pending_window_deletes.queue(&devserver_id, &record);
        if let Some(view) = state
            .devserver_watcher_views
            .lock()
            .unwrap()
            .get(&devserver_id)
            .cloned()
        {
            // The watcher view closes the surface on any reconcile that
            // races the direct destroy. The process-wide pending state is
            // the durable suppression across watcher replacement.
            view.bury(&label);
        }
        if let Some(conn) = state.devservers.get(&devserver_id) {
            if let Some(attempt) = state.pending_window_deletes.begin(&label) {
                spawn_pending_window_delete_attempt(app.clone(), Arc::clone(&state), conn, attempt);
            }
        }
    } else {
        tracing::warn!(window = %label, "closed devserver window is absent from the feed");
    }
    window.destroy().map_err(err)
}

/// SPA callback for the close-confirm overlay's HIDE choice: bury THIS window
/// (hide it, keep its sessions warm and its record reopenable) instead of
/// destroying it. The red-dot `CloseRequested` handler already `prevent_close`d
/// and evaled `app.window.confirmClose` into the webview; this is the "Hide"
/// answer. Mirrors the launcher Hide action, minus the (now removed) teaching
/// notice. "Close" is the sibling answer and rides `request_close_window`
/// (discard + destroy). Refused with the last shown window guard's sentence,
/// and nothing buried, when this is chan's last shown window and terminals
/// would end with the process.
#[tauri::command]
fn hide_window_from_close_confirm(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
) -> Result<(), String> {
    hide_from_close_confirm(&app, window.label())
}

fn hide_from_close_confirm<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    label: &str,
) -> Result<(), String> {
    last_window::check_window(app, label, last_window::Gesture::Hide)?;
    let state = Arc::clone(app.state::<Arc<AppState>>().inner());
    serve::bury_window_now(app, &state, label);
    Ok(())
}

/// The close-confirm overlay's question before its CLOSE choice: the sentence
/// the last shown window guard refuses closing THIS window with, or `None`.
/// The overlay asks before it discards the window's session, which reaps the
/// window's terminals, so a refused close loses nothing. `request_close_window`
/// does not ask: it also closes a window whose page has already discarded its
/// session, which a refusal would leave open with nothing saved.
#[tauri::command]
fn close_window_refusal(app: tauri::AppHandle, window: tauri::WebviewWindow) -> Option<String> {
    last_window::check_window(&app, window.label(), last_window::Gesture::Close).err()
}

/// Show the Computers screen over the calling devserver window, or keep it
/// shown, with that devserver's card in front and the keyboard on it (the
/// disconnect overlay's Show in Computers). The card is resolved from the
/// window's `<library_id>::<window_id>` label through the feed's cached
/// lookup, as Reconnect resolves its devserver, and the screen opens at its
/// first card when no devserver holds the library any more. It reads the
/// desktop's own state and the launcher's library, nothing of the devserver's,
/// so it works while the devserver does not answer. Refused on a window no
/// devserver serves and when the screen did not show.
#[tauri::command]
async fn show_computers_for_window(
    app: tauri::AppHandle,
    state: State<'_, Arc<AppState>>,
    window: tauri::WebviewWindow,
) -> Result<(), String> {
    let card = devserver_card_for_window(&state.devserver_feed, window.label())?;
    launcher_panel::show_card(&app, window.label(), card.as_deref()).await
}

/// Abandon the devserver backing a workspace window (the disconnect overlay's
/// Abandon button). A devserver window's label is `<library_id>::<window_id>`;
/// resolve it through the same cached label lookup Reconnect uses, then reveal
/// the launcher (it hides, not destroys) and tear the devserver down directly
/// in Rust. Kill-then-act: the teardown's control-terminal reap kills a
/// still-running connect script synchronously before the connection state and
/// workspace windows drop with it. The `devserver-abandon` event still fires so
/// the launcher refreshes its row. Inert on a local window, or when no
/// devserver matches the library.
#[tauri::command]
async fn abandon_devserver_for_window(
    app: tauri::AppHandle,
    state: State<'_, Arc<AppState>>,
    window: tauri::WebviewWindow,
) -> Result<(), String> {
    let devserver_id = devserver_id_for_window_label(&state.devserver_feed, window.label());
    if let Some(id) = devserver_id {
        // Tear down directly in Rust so Abandon works even when the launcher is
        // not listening for the event. The teardown covers every control-run
        // state: reaping the control terminal kills a still-running connect
        // script, and is a no-op on an exited or absent one.
        teardown_devserver_connection(&app, &state, &id).await;
        let _ = app.emit("devserver-abandon", id);
    }
    Ok(())
}

/// Reconnect the devserver backing a workspace window (the disconnect overlay's
/// Reconnect button, desktop-only). Kill-then-act: resolve the owning devserver
/// from the window's `<library_id>::<window_id>` label through the cached
/// lookup, run the disconnect flow (the teardown's control-terminal reap kills
/// a still-running connect script and clears the reconnect block), then run the
/// connect flow, which re-runs the connect script. Tearing down first is what
/// lets Reconnect act on a connection in ANY state: connect's `is_connected`
/// guard would no-op a live-but-unreachable one. A connect already in flight is
/// left alone, so a second Reconnect racing the first cannot tear down the
/// attempt the first one just started. Inert on a local window or when no
/// devserver matches the library.
#[tauri::command]
async fn reconnect_devserver_for_window(
    app: tauri::AppHandle,
    state: State<'_, Arc<AppState>>,
    window: tauri::WebviewWindow,
) -> Result<(), String> {
    let devserver_id = devserver_id_for_window_label(&state.devserver_feed, window.label());
    if let Some(id) = devserver_id {
        let state_arc = Arc::clone(state.inner());
        if state_arc.devserver_connecting.lock().unwrap().contains(&id) {
            return Ok(());
        }
        teardown_devserver_connection(&app, &state_arc, &id).await;
        connect_devserver_impl(app.clone(), state_arc, id).await?;
    }
    Ok(())
}

/// The one library a window is allowed to act on: its own. A watcher-managed
/// window's label is `{library_id}::{window_id}`. Every other label names no
/// library, so the commands below refuse instead of guessing one.
///
/// Deriving this from the caller's own label rather than an argument is what
/// keeps "may cause a native window to open" inside the Tauri capability
/// system: the ACL already binds which windows on which origin may invoke at
/// all, and the label then fixes which library they reach.
fn library_id_for_window_label(label: &str) -> Option<&str> {
    if let Some((library_id, _)) = label.split_once("::") {
        return (library_id == "local" || library_id.starts_with("lib-")).then_some(library_id);
    }
    None
}

/// Resolve the local library's opaque workspace id to its root path. The id is
/// the workspace's slug prefix, so recomputing that prefix per registered root
/// maps it back through the same function the library used to publish it. It
/// hashes the root each row stores rather than resolving it, so a root that has
/// stopped answering holds up no lookup of another. The workspace's CURRENTLY
/// MOUNTED prefix is not the same string on chan-desktop (it mounts local
/// workspaces at `workspace-<hash>`), so this cannot go through
/// `mounted_prefix_for_root`.
fn local_workspace_path(
    embedded: &embedded::EmbeddedServer,
    workspace_id: Option<String>,
) -> Result<String, String> {
    let workspace_id =
        workspace_id.ok_or_else(|| "a workspace window needs a workspace id".to_string())?;
    let wanted = workspace_id.trim_start_matches('/');
    embedded
        .library()
        .list_workspaces()
        .into_iter()
        .map(|workspace| workspace.root_path)
        .find(|root| {
            chan_server::registered_workspace_prefix(root)
                .ok()
                .as_deref()
                .map(|prefix| prefix.trim_start_matches('/'))
                == Some(wanted)
        })
        .map(|root| root.to_string_lossy().into_owned())
        .ok_or_else(|| format!("no workspace {wanted} in this library"))
}

/// Resolve a devserver library's opaque workspace id to the root path that
/// library reports for it. The id is the workspace's slug prefix, so the
/// mapping belongs to the library that owns it; asking the devserver is what
/// lets the command take an id instead of a filesystem path from the page.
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

/// Create a window in the invoking window's library, natively.
///
/// The command deck's browser flow cannot run in chan-desktop. `window.open`
/// returns null in every chan webview, and the scoped HTTP action mints a
/// `WindowOrigin::Browser` record, which the window watcher refuses to open as
/// a native twin, so skipping the popup alone would leave records with no
/// window behind them. The desktop mints with a native origin instead and the
/// watcher reconciles the record into a real OS window, which is the same path
/// every other devserver-driven window already takes.
#[tauri::command]
async fn create_library_window(
    state: State<'_, Arc<AppState>>,
    window: tauri::WebviewWindow,
    kind: chan_server::WindowKind,
    workspace_id: Option<String>,
) -> Result<(), String> {
    let label = window.label().to_string();
    let library_id = library_id_for_window_label(&label)
        .ok_or_else(|| format!("window {label} does not belong to a chan library"))?
        .to_string();
    if library_id == "local" {
        let embedded = state
            .embedded()
            .ok_or_else(|| "the local library is not running".to_string())?;
        let workspace_path = match kind {
            chan_server::WindowKind::Terminal => None,
            chan_server::WindowKind::Workspace => {
                Some(local_workspace_path(embedded, workspace_id)?)
            }
        };
        return embedded.mint_window(kind, workspace_path).map(|_| ());
    }
    let devserver_id = state
        .devserver_feed
        .devserver_id_for_library(&library_id)
        .ok_or_else(|| format!("no devserver is connected for library {library_id}"))?;
    // Clone the connection out of the registry before the first await so no
    // registry guard is held across it.
    let conn = state
        .devservers
        .get(&devserver_id)
        .ok_or_else(|| format!("devserver {devserver_id} is not connected"))?;
    let workspace_path = match kind {
        chan_server::WindowKind::Terminal => None,
        chan_server::WindowKind::Workspace => {
            Some(devserver_workspace_path(&conn, workspace_id).await?)
        }
    };
    devserver::mint_library_window(&conn, kind, workspace_path)
        .await
        .map(|_| ())
}

/// Raise a window of the invoking window's library to the front, un-hiding it
/// first if it was hidden.
///
/// The browser path holds a popup handle and focuses it; chan-desktop has none.
/// [`unbury_window`] is the same raise the launcher's `/open` route drives, and
/// it persists `hidden = false` to the owning registry on the way, so this is
/// one authority rather than a native raise layered over a separate HTTP
/// unhide that could disagree with it.
///
/// The `::` guard is load-bearing, not defensive noise: the native label is
/// `{library_id}::{window_id}`, so a window id carrying `::` would name a
/// window in a different library and defeat the label scoping above.
#[tauri::command]
fn focus_library_window(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    window_id: String,
) -> Result<(), String> {
    let label = window.label().to_string();
    let library_id = library_id_for_window_label(&label)
        .ok_or_else(|| format!("window {label} does not belong to a chan library"))?;
    if window_id.is_empty() || window_id.contains("::") {
        return Err(format!("invalid window id {window_id:?}"));
    }
    let target = format!("{library_id}::{window_id}");
    if unbury_window(&app, &target) {
        Ok(())
    } else {
        Err(format!("window {window_id} is no longer open"))
    }
}

/// What [`native_vocabulary`] answers: the app command vocabulary this build
/// grants to gateway-served `lib-*` windows, with the build identity. Field
/// names are the page-side contract.
#[derive(serde::Serialize)]
struct NativeVocabulary {
    version: String,
    build: &'static str,
    commands: &'static [&'static str],
}

/// Advertise the native command vocabulary and build identity.
///
/// A gateway-served page is delivered by the remote devserver while the ACL
/// gating its invokes belongs to the locally installed app, so the page can
/// name a command this build has never heard of. This query lets the page
/// learn what is available up front and report absence as a version
/// statement, instead of discovering it through a refusal that reads as a
/// capability defect. The answer is the gateway grant's vocabulary
/// ([`runtime_capability::GATEWAY_WINDOW_COMMANDS`]), not recomputed per
/// caller; a locally served caller's grant differs at the edges but cannot
/// skew from its host, which embeds the bundle it serves.
#[tauri::command]
fn native_vocabulary(app: tauri::AppHandle) -> NativeVocabulary {
    NativeVocabulary {
        version: app.package_info().version.to_string(),
        build: CHAN_DESKTOP_BUILD_ID,
        commands: runtime_capability::GATEWAY_WINDOW_COMMANDS,
    }
}

/// Browser-style zoom controls. Step size is
/// 10 % per Cmd++/Cmd+- press; the clamp range matches Tauri's own
/// `zoom_hotkeys_enabled` polyfill semantics (0.25-5.0).
const ZOOM_STEP: f64 = 0.10;
const ZOOM_MIN: f64 = 0.25;
const ZOOM_MAX: f64 = 5.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ZoomAction {
    In,
    Out,
    Reset,
}

impl ZoomAction {
    fn next(self, current: f64) -> f64 {
        match self {
            Self::In => current + ZOOM_STEP,
            Self::Out => current - ZOOM_STEP,
            Self::Reset => 1.0,
        }
        .clamp(ZOOM_MIN, ZOOM_MAX)
    }
}

/// Read the current zoom level for `label` from process state,
/// defaulting to 1.0 (chan-desktop's initial zoom). Pure read; the
/// IPC handlers compute the next level locally and write back.
fn current_zoom(state: &AppState, label: &str) -> f64 {
    state
        .live_window_zooms
        .lock()
        .unwrap()
        .get(label)
        .copied()
        .unwrap_or(1.0)
}

fn apply_zoom(window: &tauri::WebviewWindow, state: &AppState, next: f64) -> Result<(), String> {
    let clamped = next.clamp(ZOOM_MIN, ZOOM_MAX);
    window
        .set_zoom(clamped)
        .map_err(|e| format!("setting webview zoom on {}: {e}", window.label()))?;
    state
        .live_window_zooms
        .lock()
        .unwrap()
        .insert(window.label().to_string(), clamped);
    titlebar_tabs::zoom_changed(window);
    Ok(())
}

/// Zoom the calling webview one step up (Cmd++ / Ctrl++).
#[tauri::command]
fn zoom_in(window: tauri::WebviewWindow, state: State<Arc<AppState>>) -> Result<(), String> {
    let current = current_zoom(&state, window.label());
    apply_zoom(&window, &state, ZoomAction::In.next(current))
}

/// Zoom the calling webview one step down (Cmd+- / Ctrl+-).
#[tauri::command]
fn zoom_out(window: tauri::WebviewWindow, state: State<Arc<AppState>>) -> Result<(), String> {
    let current = current_zoom(&state, window.label());
    apply_zoom(&window, &state, ZoomAction::Out.next(current))
}

/// Reset the calling webview to 100 % (Cmd+0 / Ctrl+0).
#[tauri::command]
fn zoom_reset(window: tauri::WebviewWindow, state: State<Arc<AppState>>) -> Result<(), String> {
    apply_zoom(&window, &state, ZoomAction::Reset.next(1.0))
}

/// The canonical form of `p`, by which a handoff close or a forget not named
/// by an exact stored root finds a mounted workspace. `canonicalize` falls
/// back to the input on error, so a missing path still gives a stable key.
fn canonical_key(p: &Path) -> String {
    // The registry's own normalization: a Windows key never carries the
    // `\\?\` verbatim prefix into the SPA list, a window title, or a log.
    chan_workspace::paths::canonicalize_normalized(p)
        .display()
        .to_string()
}

fn err<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

fn emit_system_notice<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    level: &str,
    message: impl Into<String>,
) {
    let _ = app.emit(
        SYSTEM_NOTICE,
        serde_json::json!({ "level": level, "message": message.into() }),
    );
}

fn init_tracing() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("CHAN_LOG")
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn,chan_desktop=info")),
        )
        .with_writer(std::io::stderr)
        .init();
}

/// `chan-desktop --version` prints the version and build id and EXITS instead
/// of launching the GUI.
///
/// This is the only headless reader of `CHAN_DESKTOP_BUILD_ID`. The id's other
/// consumers are a Tauri IPC command, a `tracing` line emitted once the GUI is
/// up, and the About window, so before this a packaging check with no display
/// could not ask a binary which build it was -- which is the ambiguity the id
/// exists to remove, and it left the Nix package's own id unverifiable.
/// `scripts/smoke-nix-package.sh` is the reader.
///
/// Deliberately runs AFTER the `chan` and `cs` stem probes, so a `bin/chan`
/// symlink at this binary still answers `--version` as the `chan` CLI, with the
/// `chan` crate's own id, rather than being shadowed by this.
///
/// Output matches `chan --version`'s shape so one parser reads either binary.
fn print_version_if_requested() -> bool {
    let mut args = std::env::args_os();
    let _program = args.next();
    let Some(flag) = args.next() else {
        return false;
    };
    if !matches!(flag.to_str(), Some("--version" | "-V")) {
        return false;
    }
    // A GUI-subsystem exe invoked from a terminal starts with null standard
    // handles, and `attach_parent_console_for_cli` attaches only for the
    // `chan` / `cs` stems, so without this the line below is discarded and
    // `chan-desktop.exe --version` prints nothing. Best-effort and idempotent:
    // it leaves everything alone when there is no parent console.
    #[cfg(windows)]
    win_console::attach_parent();
    println!(
        "chan-desktop {} (build {})",
        env!("CARGO_PKG_VERSION"),
        CHAN_DESKTOP_BUILD_ID
    );
    true
}

/// Cross-platform MCP-proxy short-circuit: when chan-desktop is invoked as
/// `<exe> __mcp-proxy <socket>` (the `cs` / `chan` MCP discovery hands this
/// off), bridge stdio to the chan-server MCP socket and EXIT instead of
/// launching the GUI. The transport underneath (`run_mcp_stdio_proxy`) is
/// cross-platform -- a Unix-domain socket on unix, a named pipe on Windows -- so
/// the desktop carries MCP on every platform. Returns `Ok(true)` when it
/// handled the invocation, `Ok(false)` for a normal GUI launch.
fn run_hidden_mcp_proxy_if_requested() -> Result<bool, String> {
    let mut args = std::env::args_os();
    let _program = args.next();
    if args.next().as_deref() != Some(OsStr::new("__mcp-proxy")) {
        return Ok(false);
    }
    let socket = args
        .next()
        .map(PathBuf::from)
        .ok_or_else(|| "__mcp-proxy requires a socket path".to_string())?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("building MCP proxy runtime: {e}"))?;
    rt.block_on(run_mcp_proxy(socket))?;
    Ok(true)
}

/// When chan-desktop is invoked through a `cs` name (a `~/.local/bin/cs`
/// wrapper or symlink, `argv[0]` stem == "cs"), behave as the `cs` control
/// client and EXIT instead of launching the GUI. This is what lets desktop
/// users get `cs` (and the MCP discovery it carries) without a separate
/// `chan` binary on PATH. Mirrors `run_hidden_mcp_proxy_if_requested`: a
/// pre-GUI argv probe that short-circuits `main`. Returns `Ok(true)` when
/// it handled the invocation (caller returns), `Ok(false)` for a normal
/// GUI launch.
fn run_as_cs_if_requested() -> Result<bool, String> {
    // Stem detection prefers `$ARGV0` (see `chan_shell::invoked_arg0`): a
    // packaged AppImage invoked via `exec -a cs "$APPIMAGE"` loses argv[0] to
    // AppRun, so keying on `args_os().next()` alone would launch the GUI
    // instead of dispatching `cs`. The args we PASS keep the real argv (clap
    // ignores the program-name slot).
    if !chan_shell::invoked_as_cs(&chan_shell::invoked_arg0()) {
        return Ok(false);
    }
    // The `cs` client is a single round-trip over the control socket, so a
    // current-thread runtime is enough (matches the `chan` binary's `cs`
    // path). clap parses + dispatches; it prints help/usage and exits on a
    // parse error, so a bad `cs` invocation never falls through to the GUI.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("building cs runtime: {e}"))?;
    rt.block_on(chan_shell::run_cs(std::env::args_os(), chan::dump_skill))
        .map_err(|e| format!("{e:#}"))?;
    Ok(true)
}

/// When chan-desktop is invoked through a `chan` name (a `~/.local/bin/chan`
/// symlink or AppImage wrapper, `argv[0]` stem == "chan"), run the whole `chan`
/// CLI in-process with the Desktop personality and EXIT instead of launching
/// the GUI. This is what makes a desktop install also provide `chan` with no
/// separate download. The `chan-files` and `chan-edit` names run the same CLI
/// under their own usage, and so does a `chan-term` launch that only runs the
/// user's shell, which opens in the running desktop's window as their paths
/// do. Mirrors `run_as_cs_if_requested`: a pre-GUI argv probe that
/// short-circuits `main`. The Desktop personality makes `chan serve`, the two
/// openers and `chan-term` integrate with the running desktop (handoff / GUI
/// launch) and `chan upgrade` drive the desktop updater rather than replacing
/// a CLI tarball. Returns `Ok(true)` when it handled the invocation,
/// `Ok(false)` for a normal GUI launch.
fn run_as_chan_if_requested() -> Result<bool, String> {
    // Stem detection prefers `$ARGV0` (see `chan_shell::invoked_arg0`) so a
    // packaged AppImage invoked via `exec -a chan "$APPIMAGE"` (AppRun drops
    // argv[0]) still dispatches the CLI instead of launching the GUI. The name
    // goes to the CLI's parse with the real argv, since an opener's usage is
    // chosen by it and AppRun's argv[0] is the inner binary.
    let arg0 = chan_shell::invoked_arg0();
    let shell_terminal = chan::term::invoked_as_term(&arg0)
        && chan::term::is_shell_launch(std::env::args_os().skip(1));
    if !chan_shell::invoked_as_chan(&arg0) && !chan::invoked_as_opener(&arg0) && !shell_terminal {
        return Ok(false);
    }
    // `chan serve` needs a multi-threaded runtime; everything else runs fine
    // on it too. shutdown_background() detaches chan-workspace's uncancellable
    // reindex pool on exit, matching the standalone `chan` binary's shim.
    let rt = tokio::runtime::Builder::new_multi_thread()
        // Declared rather than inherited: this runtime serves workspaces and
        // can execute transfer work, and tokio's default blocking pool is
        // large enough that bulk work would expand into the threads
        // interactive work needs.
        .max_blocking_threads(chan_server::bulk_transfer::MAX_BLOCKING_THREADS)
        .enable_all()
        .build()
        .map_err(|e| format!("building chan runtime: {e}"))?;
    let res = rt.block_on(chan::run_invoked_as(
        arg0,
        std::env::args_os(),
        chan::Personality::Desktop,
    ));
    rt.shutdown_background();
    res.map_err(|e| format!("{e:#}"))?;
    Ok(true)
}

async fn run_mcp_proxy(socket: PathBuf) -> Result<(), String> {
    chan_server::run_mcp_stdio_proxy(socket)
        .await
        .map_err(|e| format!("running MCP proxy: {e}"))
}

/// Windows console attach for the `chan` / `cs` CLI dispatch.
///
/// A release `chan-desktop.exe` is built `windows_subsystem = "windows"` (GUI
/// subsystem) so a normal double-click never flashes a console window. The cost:
/// when the SAME exe is invoked through a `chan` / `cs` shim from a terminal and
/// runs as a CLI (see `run_as_chan_if_requested` / `run_as_cs_if_requested`),
/// the process starts with NO console and its standard handles are null, so
/// every `println!` is silently discarded -- `chan --version` "returns empty".
/// Re-attaching to the parent shell's console (and binding any null std handle
/// to it) is what routes the CLI output back to the terminal.
///
/// Gated on the CLI invocation: a normal GUI launch (`argv[0]` stem
/// "chan-desktop") returns early and stays console-free.
#[cfg(windows)]
fn attach_parent_console_for_cli() {
    let arg0 = chan_shell::invoked_arg0();
    if !chan_shell::invoked_as_chan(&arg0)
        && !chan_shell::invoked_as_cs(&arg0)
        && !chan::invoked_as_opener(&arg0)
        && !chan::term::invoked_as_term(&arg0)
    {
        return;
    }
    win_console::attach_parent();
}

/// Win32 console-attach mechanics for the `chan` / `cs` CLI dispatch, kept in
/// one place beside the dispatch probes. Raw FFI (no higher-level wrapper) like
/// `cs_install`'s `WM_SETTINGCHANGE` broadcast.
#[cfg(windows)]
mod win_console {
    use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Console::{
        AttachConsole, GetStdHandle, SetStdHandle, ATTACH_PARENT_PROCESS, STD_ERROR_HANDLE,
        STD_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };

    /// Attach to the parent process's console and bind any unset standard handle
    /// to it so the `chan` / `cs` CLI output reaches the terminal. Best-effort:
    /// `AttachConsole` fails when there is no parent console (a GUI launch from
    /// Explorer) and we leave everything alone. An already-valid std handle (a
    /// shell redirection like `chan ... > out.txt`, or one AttachConsole itself
    /// wired up) is preserved, never clobbered.
    pub(super) fn attach_parent() {
        // SAFETY: standard Win32 console FFI. AttachConsole is guarded on its
        // own return before any handle work; each std handle is validated before
        // use; the CONOUT$/CONIN$ names are valid NUL-terminated UTF-16 buffers
        // that outlive the synchronous CreateFileW call.
        unsafe {
            if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
                return; // no parent console -- a normal GUI launch
            }
            bind(STD_OUTPUT_HANDLE, "CONOUT$", GENERIC_WRITE);
            bind(STD_ERROR_HANDLE, "CONOUT$", GENERIC_WRITE);
            bind(STD_INPUT_HANDLE, "CONIN$", GENERIC_READ);
        }
    }

    /// Bind one standard handle to the console device `dev` (`CONOUT$` /
    /// `CONIN$`) when it is currently unset (null / invalid). A valid handle -- a
    /// shell redirection, or one AttachConsole already populated -- is left
    /// untouched so redirection to a file/pipe still works. Best-effort: a
    /// CreateFileW / SetStdHandle failure is ignored (nothing more we can do).
    unsafe fn bind(std_id: STD_HANDLE, dev: &str, access: u32) {
        let cur = GetStdHandle(std_id);
        if !cur.is_null() && cur != INVALID_HANDLE_VALUE {
            return; // already wired (redirection, or AttachConsole set it)
        }
        let wide: Vec<u16> = dev.encode_utf16().chain(std::iter::once(0)).collect();
        let h = CreateFileW(
            wide.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        );
        if h != INVALID_HANDLE_VALUE {
            SetStdHandle(std_id, h);
        }
    }
}

/// macOS GUI launches (Finder / Dock / Spotlight) inherit a restricted launchd
/// `$PATH` that misses the user's interactive dirs (`~/.local/bin`,
/// `/opt/homebrew/bin`, and custom dirs). Resolve the login+interactive shell's
/// `$PATH` and merge it into this process's `$PATH`, so in-process checks (the
/// `cs` alias detection, which scans `$PATH`) and spawned subprocesses
/// (terminals) see binaries wherever the user actually has them -- the general
/// fix for the launchd restricted-PATH gotcha, not `cs`-specific. Best-effort:
/// any failure leaves the inherited PATH untouched.
#[cfg(target_os = "macos")]
fn fix_macos_login_path() {
    let Some(shell_path) = resolve_login_shell_path() else {
        return;
    };
    let inherited = std::env::var("PATH").unwrap_or_default();
    let merged = merge_path_dirs(&shell_path, &inherited);
    if !merged.is_empty() {
        std::env::set_var("PATH", merged);
    }
}

/// Keep the interactive shell PATH first, then any inherited (launchd) dirs not
/// already present -- deduped, order-stable, empty segments dropped.
#[cfg(target_os = "macos")]
fn merge_path_dirs(shell_path: &str, inherited: &str) -> String {
    let mut seen = std::collections::HashSet::new();
    shell_path
        .split(':')
        .chain(inherited.split(':'))
        .filter(|dir| !dir.is_empty() && seen.insert(dir.to_string()))
        .collect::<Vec<_>>()
        .join(":")
}

/// Run the user's login shell (`$SHELL`) as a login + interactive shell to
/// capture the `$PATH` it exports -- the dirs the user has on their REAL
/// interactive PATH (their profile / rc files), which the GUI launchd PATH
/// lacks. Markers delimit the value so a chatty rc (banners) can't corrupt it;
/// stdin is `/dev/null` so an interactive shell can't block on input, and
/// stderr is discarded. Bounded by a ~3s timeout so a pathological / hanging
/// rc can't block app launch (a hang is worse than the no-op fallback). `None`
/// on any failure, timeout, or empty result.
#[cfg(target_os = "macos")]
fn resolve_login_shell_path() -> Option<String> {
    use std::io::Read;
    use std::time::Duration;
    const MARK: &str = "__CHAN_PATH__";
    const TIMEOUT: Duration = Duration::from_secs(3);
    // Single-source the shell with the interactive terminal: $SHELL, then the
    // passwd entry (pw_shell), then /bin/sh -- validated. The PATH-harvest
    // fallback therefore consults the shell the user actually logs in with.
    // `cfg(target_os = "macos")` is included in `cfg(unix)`, so the unix-gated
    // symbol is in scope.
    let shell = chan_server::user_shell();
    let mut child = std::process::Command::new(shell)
        .args([
            "-l",
            "-i",
            "-c",
            &format!("printf '{MARK}%s{MARK}' \"$PATH\""),
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    // Poll for exit with a timeout; on timeout kill the shell and fall back to
    // the inherited PATH. (stdin=/dev/null already stops the common read-hang;
    // this is belt-and-suspenders for a broken rc.)
    if !wait_for_child(&mut child, TIMEOUT) {
        return None;
    }
    // The output is tiny (a PATH between markers), so the pipe never fills and
    // the child exits before this read.
    let mut out = String::new();
    child.stdout.take()?.read_to_string(&mut out).ok()?;
    let begin = out.find(MARK)? + MARK.len();
    let end = out[begin..].find(MARK)? + begin;
    let path = &out[begin..end];
    (!path.is_empty()).then(|| path.to_string())
}

/// Wait for `child` to exit within `timeout`. Returns `true` if it exited on
/// its own; on timeout, kill + reap it and return `false`. Polls rather than
/// blocking so a broken interactive rc can't hang app launch. Extracted from
/// `resolve_login_shell_path` so the timeout/kill branch is unit-testable
/// without a real login shell.
// Compiled only on macOS: the Linux gate (fmt/clippy/test) never builds this
// block, so changes here need a macOS build to validate.
#[cfg(target_os = "macos")]
fn wait_for_child(child: &mut std::process::Child, timeout: std::time::Duration) -> bool {
    use std::time::{Duration, Instant};
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return true,
            Ok(None) if started.elapsed() > timeout => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(_) => return false,
        }
    }
}

/// The generated tauri context: config, assets, icons, and the ACL manifests
/// from tauri.conf.json and capabilities/. This must stay the crate's ONLY
/// `generate_context!` expansion: on macOS each expansion embeds a
/// `#[no_mangle] _EMBED_INFO_PLIST` static, so a second expansion anywhere in
/// the crate (e.g. a test building from the real context) is a
/// duplicate-symbol compile error in the test binary - and invisible on
/// Linux, where the macro embeds nothing. Generic over the runtime; a static
/// inside a generic fn is emitted exactly once, so the Wry and MockRuntime
/// instantiations share the one symbol.
/// The one IPC command table, shared by the full desktop and the
/// default-terminal mode so a window of either reaches the same commands.
fn app_invoke_handler() -> impl Fn(tauri::ipc::Invoke<tauri::Wry>) -> bool + Send + Sync + 'static {
    tauri::generate_handler![
        platform_os,
        open_external_url,
        read_clipboard_text,
        write_clipboard_text,
        read_primary_selection,
        write_primary_selection,
        read_clipboard_image,
        write_clipboard_image,
        read_clipboard_html,
        write_clipboard_html,
        reload_window,
        open_devtools,
        open_new_window,
        request_app_quit,
        request_close_window,
        hide_window_from_close_confirm,
        close_window_refusal,
        prepare_window_close,
        answer_window_close,
        native_terminal_state,
        abandon_devserver_for_window,
        reconnect_devserver_for_window,
        show_computers_for_window,
        // The command deck's library-window actions. Both resolve the
        // library from the invoking window's own label, so a window reaches
        // only its own; the ACL decides which windows may invoke at all.
        create_library_window,
        focus_library_window,
        // The vocabulary + build-identity advertisement a remotely-served
        // page queries before treating a refusal as a version statement.
        native_vocabulary,
        privacy::privacy_settings,
        privacy::set_privacy_settings,
        // The launcher toggle chord from a window's key bridge.
        launcher_panel::toggle_launcher_panel,
        launcher_panel::set_launcher_focus_color,
        download::download_file_native,
        download::begin_generated_download,
        download::append_generated_download,
        download::finish_generated_download,
        download::cancel_generated_download,
        native_transfer::native_transfer_status,
        native_transfer::cancel_native_transfer,
        // Registered on every platform; returns [] off macOS so the
        // SPA's terminal drop handler needs no platform branching.
        // ACL-scoped to locally-served windows (capabilities/
        // local-drop.json) -- the drag pasteboard is system-wide.
        dropped_paths::read_dropped_paths,
        // The files just dropped on the window from another application, which
        // WebKitGTK keeps from the page: listed by name, read once each.
        dropped_files::dropped_files,
        dropped_files::read_dropped_file,
        // Native upload picker + HTTP stream. Paths and bytes stay in Rust.
        upload::upload_files_native,
        // `cs tunnel` trigger: the SPA forwards the tunnel_open
        // window_command here; the devserver to dial is resolved from the
        // invoking window's own label, never from the payload.
        revtunnel::open_reverse_tunnel,
        zoom_in,
        zoom_out,
        zoom_reset,
        probe_url,
        devserver::gateway_csrf_token,
        // The desktop's terminal background opacity: a page reads it at load
        // and the Settings slider writes it; later changes reach every window
        // as the terminal_opacity::EVENT event.
        terminal_opacity::terminal_background_opacity,
        terminal_opacity::set_terminal_background_opacity,
        // A page's tab bar in the title bar, on macOS and Windows: the page
        // opts in and reads the room the window controls take; on the GTK
        // desktops both answer inactive. On Windows the page draws the window
        // controls and acts through titlebar_window_control, and under the
        // Computers launcher draws the launcher's menus and pops each up
        // through titlebar_menu_popup. The desktop's preference says whether
        // pages opt in, and changes reach every window as the
        // titlebar_tabs::PREFERENCE_EVENT event.
        titlebar_tabs::set_titlebar_tabs,
        titlebar_tabs::titlebar_chrome,
        titlebar_tabs::titlebar_tabs_preference,
        titlebar_tabs::set_titlebar_tabs_preference,
        titlebar_tabs::titlebar_window_control,
        titlebar_tabs::titlebar_menu_popup,
    ]
}

fn app_context<R: tauri::Runtime>() -> tauri::Context<R> {
    tauri::generate_context!()
}

#[cfg(target_os = "linux")]
fn cli_personality_requested(arg0: &OsStr, args: Vec<std::ffi::OsString>) -> bool {
    args.first().is_some_and(|arg| arg == "__mcp-proxy")
        || chan_shell::invoked_as_cs(arg0)
        || chan_shell::invoked_as_chan(arg0)
        || chan::invoked_as_opener(arg0)
        || (chan::term::invoked_as_term(arg0) && chan::term::is_shell_launch(args))
}

fn main() {
    // Windows: a release chan-desktop.exe is GUI-subsystem (no console). When
    // invoked as the `chan` / `cs` CLI through a shim, reattach to the parent
    // shell's console FIRST so the CLI's stdout/stderr reach the terminal
    // instead of vanishing. No-op for a GUI launch and off Windows.
    #[cfg(windows)]
    attach_parent_console_for_cli();

    // Linux AppImage: the inner AppRun chdir'd this process into the mounted
    // AppDir's usr/. Move back to the directory the wrapper shim recorded
    // BEFORE any dispatch, so `chan serve .` / `cs upload .` resolve against
    // the invoking shell's directory instead of the ephemeral mount. No-op
    // off AppImage or when launched without a shim.
    #[cfg(unix)]
    cs_install::restore_caller_cwd();

    chan_tls::install_default_provider();

    #[cfg(target_os = "linux")]
    if let Err(error) = linux_cli_env::prepare(cli_personality_requested(
        &chan_shell::invoked_arg0(),
        std::env::args_os().skip(1).collect(),
    )) {
        eprintln!("{error}");
        std::process::exit(1);
    }

    match run_hidden_mcp_proxy_if_requested() {
        Ok(true) => return,
        Ok(false) => {}
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    }
    // `cs` alias dispatch (argv[0] stem == "cs"): run the control client
    // and exit, before any GUI / runtime / config setup below.
    match run_as_cs_if_requested() {
        Ok(true) => return,
        Ok(false) => {}
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    }
    // `chan` alias dispatch (argv[0] stem == "chan"): run the whole chan CLI
    // in-process with the Desktop personality and exit, before any GUI /
    // runtime / config setup below. Same pre-GUI argv probe as `cs`.
    match run_as_chan_if_requested() {
        Ok(true) => return,
        Ok(false) => {}
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    }
    // `chan-term` (argv[0] stem, `$ARGV0` under an AppImage): read its launch
    // here, so `chan-term --help`, `--version` and a usage error answer before
    // any GUI setup. Its window opens below, after the GUI-stack preference.
    let terminal_launch = terminal_mode::launch_if_invoked();
    // `chan-desktop --version`: print the version and build id and exit. Last
    // of the pre-GUI probes so it cannot shadow `chan --version` reaching the
    // chan CLI above through a `bin/chan` symlink, or `chan-term --version`.
    if terminal_launch.is_none() && print_version_if_requested() {
        return;
    }
    // Linux AppImage only: prefer the host GTK/WebKit/EGL stack over the
    // bundled one and re-exec once before the webview is created, so it does
    // not abort with EGL_BAD_PARAMETER against a rolling-distro Mesa. No-op
    // off Linux/AppImage and once already applied.
    linux_gui_stack::prefer_system_gui_stack();
    // The name the dispatch above read is spent. It goes here, after the
    // GUI-stack re-exec that needs it to dispatch again, so no child of this
    // process inherits it: wherever `$ARGV0` names a process
    // (`chan_shell::shim_argv0`, on Windows always) it outranks `argv[0]` in
    // every chan binary's dispatch, so an inherited `chan-term` (a New Window
    // sibling's) would turn a `cs` typed in its terminal, or a `chan-files` an
    // `xdg-open` runs, into a terminal launch.
    std::env::remove_var("ARGV0");
    init_tracing();
    // The version alone cannot distinguish a branch build from the previous
    // release; the build id can, and this line is where a terminal launch
    // shows it.
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        build = CHAN_DESKTOP_BUILD_ID,
        "chan-desktop starting"
    );
    // A `chan-term` launch with a command, `--hold`, `--app-id` or `--title`
    // is one terminal window in its own process with none of the launcher
    // boot below: no shims, library stores, handoff listener or window
    // watcher, so it leaves a running chan-desktop alone. A shell-only one ran
    // as the CLI above. It opens a webview, so it runs after the GUI-stack
    // preference above.
    if let Some(launch) = terminal_launch {
        terminal_mode::run(launch);
        return;
    }
    // The terminal a `chan-term` that started this desktop asked for, read
    // and dropped before any thread starts. The boot opens it where it would
    // open its first window, and a launch that finds another desktop hands
    // it over, as it hands over its paths.
    let boot_terminal = launch_paths::take_boot_terminal();
    // The paths a GUI launch was given (`chan-desktop PATH...`, the desktop
    // entry's file URIs), read before the endpoint so a launch that hands
    // over hands them over too.
    let launch_paths = match launch_paths::from_args(
        std::env::args_os().skip(1),
        std::env::current_dir().ok().as_deref(),
    ) {
        Ok(launch) => {
            for (arg, why) in &launch.skipped {
                tracing::warn!(%arg, "skipping an argument this desktop cannot open: {why}");
            }
            launch.paths
        }
        Err(e) => {
            eprintln!("chan-desktop: {e}");
            std::process::exit(2);
        }
    };
    // One desktop per user: a GUI launch that finds another desktop serving
    // the handoff endpoint asks it to come forward, or to open the launch's
    // paths, and exits here, before the shims, the config, the WireGuard
    // fabric or any window. The claim it returns is the endpoint the
    // listener serves once setup runs.
    let endpoint_claim = single_instance::guard(&launch_paths, boot_terminal.as_deref());
    // Best-effort on boot: own the `~/.local/bin` shims so a desktop install
    // also provides the `chan` + `cs` CLI (and on unix `chan-files`,
    // `chan-edit` and `chan-term`) without a separate download. Real
    // symlinks / AppImage wrappers / deb-rpm symlinks per package kind,
    // idempotent + marker-guarded + never clobbers a user-written shim. No-op
    // for a dev build / unrecognized layout; never fatal to boot.
    match cs_install::install_bin_shims() {
        Ok(0) => {}
        // Log the dir we ACTUALLY wrote to (CHAN_HOME-aware), not a hardcoded
        // `~/.local/bin` -- the literal misled a `CHAN_HOME` smoke run. Off unix the
        // dir is omitted rather than named wrong.
        Ok(n) => match cs_install::shim_install_dir() {
            Some(dir) => {
                tracing::info!(shims = n, dir = %dir.display(), "installed chan/cs bin shims")
            }
            None => tracing::info!(shims = n, "installed chan/cs bin shims"),
        },
        Err(e) => tracing::warn!(error = %e, "installing bin shims failed"),
    }
    let store = Arc::new(Mutex::new(
        ConfigStore::new().expect("failed to init config store"),
    ));
    // One-shot: devserver rows recorded by the retired pick-one gateway flow
    // become gateway entries, before any registry or connection reads the
    // config. A failure leaves the file untouched; the next startup retries.
    let migration_outcome = match config::migrate_legacy_gateway_rows(&store) {
        Ok(m) if m.changed() => {
            tracing::info!(
                gateways = m.created.len(),
                rows = m.converted_rows,
                "migrated legacy gateway devserver rows"
            );
            Some(m)
        }
        Ok(_) => None,
        Err(e) => {
            tracing::warn!(error = %e, "legacy gateway row migration failed");
            None
        }
    };
    if let Err(error) = config::migrate_wireguard_enrollments(&store) {
        tracing::warn!(%error, "migrating WireGuard enrollment files failed");
    }
    // The WireGuard fabric: the loopback proxy, bound here before any
    // webview or HTTP client exists and whatever the gateways say, and a
    // tunnel per enabled gateway with a file or enrolled parameters. The
    // proxy is process-wide on Windows and HTTP clients pin it at their
    // first build, so the address cannot move later; the tunnels behind it
    // can, and later files join the running proxy.
    let gateways = match store.lock().unwrap().get() {
        Ok(cfg) => cfg.gateways,
        Err(e) => {
            tracing::warn!(error = %e, "reading the gateways for WireGuard failed; no tunnel starts");
            Vec::new()
        }
    };
    let fabric = Arc::new(tauri::async_runtime::block_on(wireguard::start(&gateways)));
    wireguard::install_proxy(fabric.proxy_url().cloned())
        .expect("the WireGuard proxy is decided before any HTTP client is built");
    let state = Arc::new(AppState::with_store(store).with_wireguard(fabric));
    *state.gateway_migration.lock().unwrap() = migration_outcome;
    let state_for_exit = Arc::clone(&state);
    let state_for_setup = Arc::clone(&state);
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(
            tauri_plugin_opener::Builder::new()
                .open_js_links_on_click(false)
                .build(),
        );
    // FreeBSD has no signed updater feed and no updater plugin.
    #[cfg(not(target_os = "freebsd"))]
    let app = app.plugin(tauri_plugin_updater::Builder::new().build());
    let app = app
        .manage(state)
        // An update's relaunch starts the new process without this launch's
        // paths, which the boot below has already opened.
        .manage(launch_paths::relaunch_env())
        // A host page that loads under its shown launcher (a reload, the
        // connecting page reaching its live page) boots without the launcher
        // mark and focuses its terminal: re-mark it and give the launcher
        // the keyboard back.
        .on_page_load(|webview, payload| {
            if matches!(payload.event(), tauri::webview::PageLoadEvent::Finished) {
                launcher_panel::host_page_loaded(webview);
            }
        })
        .setup(move |app| {
            install_app_menu(app.handle())?;
            // The launcher webviews live outside Tauri; this forwards the
            // events the launcher listens to into each of them.
            launcher_panel::install(app.handle());
            // Every window repaints after a display wake (wake_repaint.rs).
            #[cfg(target_os = "macos")]
            wake_repaint::install(app.handle());

            tauri::async_runtime::spawn_blocking(|| {
                let Some(dir) = download::downloads_dir() else {
                    tracing::warn!("could not resolve Downloads directory for orphan reaping");
                    return;
                };
                let reaped = download::reap_orphaned_download_temps(
                    &dir,
                    std::time::SystemTime::now(),
                    std::time::Duration::from_secs(60 * 60),
                );
                tracing::debug!(
                    directory = %dir.display(),
                    reaped,
                    "reaped orphaned generated download temps"
                );
            });

            // Fix the restricted launchd `$PATH` of a macOS GUI launch BEFORE
            // the embedded server starts, so its in-process `cs` detection (and
            // the terminals it spawns) scan the user's real interactive PATH.
            #[cfg(target_os = "macos")]
            fix_macos_login_path();

            // Share the desktop's config handle + devserver-remove hook cell with
            // the embedded host so the launcher's devserver registry persists
            // through the same lock and its HTTP DELETE can reap a live connection.
            let config_store = Arc::clone(&state_for_setup.store);
            let registry_deps = embedded::RegistryDeps {
                config_store,
                devserver_remove_hook: Arc::clone(&state_for_setup.devserver_remove_hook),
                gateway_remove_hook: Arc::clone(&state_for_setup.gateway_remove_hook),
                gateway_manager: Arc::clone(&state_for_setup.gateway_manager),
                devserver_conns: Arc::clone(&state_for_setup.devservers),
                devserver_connecting: Arc::clone(&state_for_setup.devserver_connecting),
                devserver_feed: Arc::clone(&state_for_setup.devserver_feed),
                pending_window_hides: Arc::clone(&state_for_setup.pending_window_hides),
                server_config_hook: terminal_opacity::config_hook(app.handle().clone()),
            };
            match tauri::async_runtime::block_on(embedded::EmbeddedServer::start(registry_deps)) {
                Ok(server) => {
                    if state_for_setup.embedded.set(server).is_err() {
                        tracing::warn!("embedded local server initialized more than once");
                    }
                    // Install the connected-devserver feed source so the
                    // launcher merges remote windows + workspaces. Done after the
                    // host is up; connections (which populate it) only start later.
                    if let Some(embedded) = state_for_setup.embedded() {
                        // Clone the concrete Arc; the call coerces it to
                        // `Arc<dyn DevserverFeedSource>` (unsizing at the arg).
                        let feed = Arc::clone(&state_for_setup.devserver_feed);
                        embedded.install_devserver_feed(feed);
                    }
                    // Fill the registry's remove hook now that the AppHandle
                    // exists: the launcher's HTTP DELETE then reaps a live
                    // devserver's connection/windows via teardown_devserver_connection.
                    // The closure holds only the AppHandle (no Arc cycle) and
                    // resolves the AppState from it at call time.
                    let app_for_teardown = app.handle().clone();
                    let _ = state_for_setup.devserver_remove_hook.set(Arc::new(
                        move |id: &str| {
                            let app = app_for_teardown.clone();
                            let id = id.to_string();
                            tauri::async_runtime::spawn(async move {
                                let state = Arc::clone(&app.state::<Arc<AppState>>());
                                teardown_devserver_connection(&app, &state, &id).await;
                            })
                        },
                    ));
                    // The roster poll's node-move handling fires this after
                    // tearing the old managed connection down: the row
                    // re-enters the normal connect flow, which runs a fresh
                    // authenticated entry and pins the new node origin.
                    let app_for_reconnect = app.handle().clone();
                    let _ = state_for_setup
                        .devserver_reconnect_hook
                        .set(Arc::new(move |id: &str| {
                            let app = app_for_reconnect.clone();
                            let id = id.to_string();
                            tauri::async_runtime::spawn(async move {
                                let state = Arc::clone(&app.state::<Arc<AppState>>());
                                if let Err(e) =
                                    connect_devserver_impl(app, state, id.clone()).await
                                {
                                    tracing::warn!(devserver = %id, error = %e, "reconnect after a proxy node move failed");
                                }
                            });
                        }));
                    // The gateway analogue: the launcher's HTTP DELETE runs
                    // the full cascade (poll stop, rostered-connection
                    // teardown, roster drop). The registry's remove already
                    // dropped the config row, so the cascade only reaps
                    // runtime state.
                    let app_for_gw_remove = app.handle().clone();
                    let _ = state_for_setup.gateway_remove_hook.set(Arc::new(
                        move |id: &str| {
                            let app = app_for_gw_remove.clone();
                            let id = id.to_string();
                            tauri::async_runtime::spawn(async move {
                                let state = Arc::clone(&app.state::<Arc<AppState>>());
                                gateway::cascade_disconnect(
                                    &app,
                                    &state,
                                    &id,
                                    gateway::CascadeReason::Removed,
                                )
                                .await;
                            });
                        },
                    ));
                    // Reconnect enabled gateways from the last run. Never
                    // opens a browser: PAT-less rows park as sign-in
                    // required until the user clicks Connect.
                    gateway::autoconnect_enabled_gateways(
                        app.handle(),
                        &state_for_setup,
                    );
                    // Spawn the `cs window <op>` consumer now that the
                    // AppHandle exists: it owns the bridge receiver and
                    // turns lifecycle requests into Tauri window actions.
                    // The task lives until the channel closes at exit.
                    if let Some(rx) = state_for_setup
                        .embedded()
                        .and_then(|e| e.take_window_ops_rx())
                    {
                        let app_for_ops = app.handle().clone();
                        let state_for_ops = Arc::clone(&state_for_setup);
                        tauri::async_runtime::spawn(window_ops::run(
                            app_for_ops,
                            state_for_ops,
                            rx,
                        ));
                    }
                    // Spawn the local window watcher: native windows become a
                    // pure idempotent reconcile of the local library's window
                    // set, so reconnect / relaunch can never spawn a
                    // duplicate. Inert until a local window is minted (an empty
                    // registry reconciles to nothing); converting the creation
                    // paths to mint makes it the sole driver.
                    window_watcher_wiring::spawn_local_window_watcher(
                        app.handle().clone(),
                        Arc::clone(&state_for_setup),
                    );
                }
                Err(e) => {
                    tracing::warn!(error = %e, "embedded local server disabled");
                }
            }

            // The loopback sign-in callback lands in THIS process on the
            // ephemeral `http://127.0.0.1:<port>/auth/callback` listener
            // that `auth::open_gateway_signin` binds per attempt (see
            // src/auth.rs). There is no OS scheme handler
            // and no second-instance spawn, so the callback needs no setup
            // wiring here.

            // Registry watcher. Leaked: we want it alive for the
            // process lifetime and the inner Watcher type is
            // unnameable through `manage`.
            match watcher::spawn(app.handle().clone(), &registry::path()) {
                Ok(d) => {
                    Box::leak(Box::new(d));
                }
                Err(e) => {
                    tracing::warn!(error = %e, "registry watcher disabled");
                    emit_system_notice(
                        app.handle(),
                        "warning",
                        "Auto-refresh disabled; close and reopen the window after running chan workspace add.",
                    );
                }
            }

            // CLI-to-desktop handoff listener. Serves the well-known
            // per-user endpoint (a UDS on unix, a named pipe on Windows) the
            // start-up guard claimed, so a `chan serve <workspace>` in a
            // terminal hands the workspace to this desktop window instead of
            // failing on the per-workspace flock, and a second desktop launch
            // asks this one to come forward. The handle lives in the app
            // state for the process lifetime; its Drop tears down the
            // listener, which a relaunch does first. A bind failure is
            // non-fatal: the CLI just falls back to its own server, and the
            // app state keeps the claim in the listener's place, so a second
            // launch still meets the endpoint held.
            if let Some(claim) = endpoint_claim {
                let app_for_handoff = app.handle().clone();
                let state_for_handoff = Arc::clone(&state_for_setup);
                // `start_claimed_listener` binds a tokio listener (UnixListener
                // / named-pipe server) and `tokio::spawn`s the accept loop, so
                // it MUST run inside a tokio runtime context. The Tauri `setup` runs
                // on the main thread OUTSIDE any runtime, so calling it
                // directly panics ("there is no reactor running"), which
                // aborts the whole desktop on launch. Enter the Tauri-
                // managed runtime via `block_on` (the same runtime the
                // embedded server above and every `async_runtime::spawn`
                // below use) so the bind + the spawned accept loop attach
                // to it and survive after this returns.
                let listener = tauri::async_runtime::block_on(async {
                    chan_server::handoff::start_claimed_listener(claim, move |req| {
                        let app = app_for_handoff.clone();
                        let state = Arc::clone(&state_for_handoff);
                        async move {
                            use chan_server::handoff::{Capabilities, Request, Response, CHAN_VERSION};
                            match req {
                                Request::OpenWorkspace { workspace_path, .. } => {
                                    match open_workspace_from_handoff(
                                        app,
                                        state,
                                        PathBuf::from(workspace_path),
                                    ) {
                                        Ok(()) => Response::Opened {
                                            desktop_version: CHAN_VERSION.into(),
                                            capabilities: Capabilities {
                                                open_local_workspace: true,
                                            },
                                        },
                                        Err(message) => Response::Error { message },
                                    }
                                }
                                Request::Upgrade { check_only, .. } => {
                                    desktop_handle_upgrade(app, check_only).await
                                }
                                Request::OpenDevserver {
                                    url, name, script, ..
                                } => match register_devserver_from_handoff(
                                    &app, &state, url, name, script,
                                ) {
                                    Ok(()) => {
                                        let _ = app.emit(serve::SERVES_CHANGED, ());
                                        Response::DevserverRegistered {
                                            desktop_version: CHAN_VERSION.into(),
                                        }
                                    }
                                    Err(message) => Response::Error { message },
                                },
                                Request::CloseWorkspace {
                                    workspace_path,
                                    remove,
                                    discard_unsaved,
                                    ..
                                } => Response::from_close_outcome(
                                    close_workspace_from_handoff(
                                        app,
                                        state,
                                        PathBuf::from(workspace_path),
                                        remove,
                                        chan_workspace::UnsavedText::discard_if(discard_unsaved),
                                    )
                                    .await,
                                ),
                                Request::ListDevservers { .. } => Response::Devservers {
                                    desktop_version: CHAN_VERSION.into(),
                                    devservers: list_devservers_from_handoff(&state),
                                },
                                Request::ConnectDevserver { target, .. } => {
                                    match resolve_devserver_target(&state, &target) {
                                        // Fire-and-return, like Upgrade: the dial can
                                        // spend seconds in the control script and token
                                        // scrape, while the handoff client reads one
                                        // line on a short timeout. The launcher owns
                                        // the progress and any sign-in / trust prompt.
                                        Ok(id) => {
                                            let app = app.clone();
                                            let state = Arc::clone(&state);
                                            tauri::async_runtime::spawn(async move {
                                                if let Err(e) =
                                                    connect_devserver_impl(app, state, id).await
                                                {
                                                    tracing::warn!(
                                                        error = %e,
                                                        "handoff devserver connect failed"
                                                    );
                                                }
                                            });
                                            Response::DevserverConnectStarted {
                                                desktop_version: CHAN_VERSION.into(),
                                            }
                                        }
                                        Err(message) => Response::Error { message },
                                    }
                                }
                                Request::DisconnectDevserver { target, .. } => {
                                    match resolve_devserver_target(&state, &target) {
                                        Ok(id) => {
                                            teardown_devserver_connection(&app, &state, &id)
                                                .await;
                                            Response::DevserverDisconnected {
                                                desktop_version: CHAN_VERSION.into(),
                                            }
                                        }
                                        Err(message) => Response::Error { message },
                                    }
                                }
                                Request::ForgetDevserver { target, force, .. } => {
                                    match forget_devserver_from_handoff(&state, &target, force) {
                                        Ok(()) => Response::DevserverForgotten {
                                            desktop_version: CHAN_VERSION.into(),
                                        },
                                        Err(message) => Response::Error { message },
                                    }
                                }
                                Request::ServeRemoteWorkspace {
                                    target,
                                    workspace_path,
                                    ..
                                } => match serve_remote_workspace_from_handoff(
                                    &state,
                                    &target,
                                    &workspace_path,
                                )
                                .await
                                {
                                    Ok(prefix) => Response::RemoteWorkspaceServed {
                                        desktop_version: CHAN_VERSION.into(),
                                        prefix,
                                    },
                                    Err(message) => Response::Error { message },
                                },
                                Request::CloseRemoteWorkspace {
                                    target,
                                    workspace_path,
                                    ..
                                } => match close_remote_workspace_from_handoff(
                                    &state,
                                    &target,
                                    &workspace_path,
                                    false,
                                )
                                .await
                                {
                                    Ok((
                                        chan_server::SetWorkspaceOnOutcome::Done { .. },
                                        was_served,
                                    )) => {
                                        Response::RemoteWorkspaceClosed {
                                            desktop_version: CHAN_VERSION.into(),
                                            was_served,
                                        }
                                    }
                                    Ok((
                                        chan_server::SetWorkspaceOnOutcome::NeedsForce {
                                            active_terminals,
                                        },
                                        _,
                                    )) => Response::CloseRefused {
                                        error: "live_terminals".into(),
                                        active_terminals,
                                    },
                                    Err(message) => Response::Error { message },
                                },
                                Request::ForgetRemoteWorkspace {
                                    target,
                                    workspace_path,
                                    ..
                                } => match close_remote_workspace_from_handoff(
                                    &state,
                                    &target,
                                    &workspace_path,
                                    true,
                                )
                                .await
                                {
                                    Ok((chan_server::SetWorkspaceOnOutcome::Done { .. }, _)) => {
                                        Response::RemoteWorkspaceForgotten {
                                            desktop_version: CHAN_VERSION.into(),
                                        }
                                    }
                                    Ok((
                                        chan_server::SetWorkspaceOnOutcome::NeedsForce {
                                            active_terminals,
                                        },
                                        _,
                                    )) => Response::CloseRefused {
                                        error: "live_terminals".into(),
                                        active_terminals,
                                    },
                                    Err(message) => Response::Error { message },
                                },
                                Request::OpenTerminal { cwd, startup_id, .. } => {
                                    match serve::spawn_throwaway_terminal_window(
                                        Arc::clone(&state),
                                        PathBuf::from(cwd),
                                    )
                                    .await
                                    {
                                        Ok(label) => {
                                            raise_new_terminal_window(app.clone(), state, label, startup_id);
                                            Response::TerminalOpened {
                                                desktop_version: CHAN_VERSION.into(),
                                            }
                                        }
                                        Err(message) => Response::Error { message },
                                    }
                                }
                                Request::Activate { startup_id, .. } => {
                                    single_instance::come_forward(&app, &state, startup_id.as_deref())
                                }
                                Request::OpenPath { path, .. } => {
                                    serve::open_path_in_standalone_window(state, &path).await
                                }
                            }
                        }
                    })
                });
                single_instance::hold_endpoint(&state_for_setup, listener);
            }

            // Boot matrix. Every window is a library registry row, so boot is
            // uniform: mount the shared terminal tenant (so persisted terminal
            // windows resolve a live prefix/token and the watcher reopens them),
            // re-serve the workspaces the user left on (each mount lets the watcher
            // reopen that workspace's persisted windows at their stable window_id),
            // and let the library's first-open rule mint one boot terminal only on
            // a truly fresh library (empty registry, marker unset).
            let handle = app.handle().clone();
            let state_for_restore = Arc::clone(&state_for_setup);
            // Queue the restore before anything mounts: a quit or a handoff
            // close while the terminal tenant mounts then keeps the on rows
            // on, where an empty pending set would write every one of them
            // off.
            let queued = queue_boot_restore(&state_for_restore);
            tauri::async_runtime::spawn(async move {
                // Held to the end of this task, however it ends: until it
                // drops, a second launch's `Activate` opens no terminal
                // beside the windows this boot is about to open.
                let _boot_settled = single_instance::BootSettled::when_dropped(&state_for_restore);
                // Held as long, so a boot that never gets to the files macOS
                // asked to open hands them on rather than leave them waiting.
                let boot_opens = open_events::Opening::boot(&state_for_restore);
                // Mount the shared terminal tenant FIRST so persisted terminal
                // windows resolve and the watcher reopens them on relaunch.
                if let Some(embedded) = state_for_restore.embedded() {
                    if let Err(e) = embedded.open_terminal().await {
                        tracing::warn!(error = %e, "mounting the shared terminal tenant on boot failed");
                    }
                }
                restore_on_workspaces(handle, Arc::clone(&state_for_restore), queued).await;
                // The launch's own paths open before the first-open rule and
                // the boot window, which then find the window the paths opened
                // in rather than open one beside it. A window the restore
                // brought back takes an open only once it has connected, which
                // at boot it has not, so the paths get a window of their own.
                launch_paths::open_at_boot(Arc::clone(&state_for_restore), &launch_paths).await;
                // The terminal a `chan-term` started this desktop for opens
                // next, and stands for the boot window below; a throwaway
                // window still counts as a row, so the first-open rule mints
                // nothing beside it.
                let opened_terminal = launch_paths::open_terminal_at_boot(
                    Arc::clone(&state_for_restore),
                    boot_terminal.as_deref(),
                )
                .await;
                // The files macOS asked to open before the boot got here, the
                // one that launched it among them, open next, beside the
                // launch's own; later ones open as they come.
                boot_opens.open().await;
                // First-open rule (library-owned): the very first time this local
                // library is opened with an empty registry, mint one boot terminal
                // and persist a marker. Once set, an emptied registry never
                // re-mints -- the user who closed their only terminal reopens to
                // none. Persisted windows restore via the watcher independently.
                if let Some(embedded) = state_for_restore.embedded() {
                    if let Err(e) = embedded.ensure_first_open_terminal() {
                        tracing::warn!(error = %e, "ensuring the boot terminal failed");
                    }
                }
                // There is no launcher window, so a boot that opens nothing
                // would leave no window at all; open one standalone terminal
                // then, the window the launcher is toggled in.
                if !opened_terminal {
                    if let Err(e) = ensure_boot_window(Arc::clone(&state_for_restore)).await {
                        tracing::warn!(error = %e, "ensuring a boot window failed");
                    }
                }
            });

            // On-launch self-update check: a running stale desktop updates
            // itself instead of only on a hand `chan upgrade`. Spawns its own
            // background task; honors CHAN_UPDATE_CHECK=0.
            spawn_launch_update_check(app.handle().clone());

            Ok(())
        })
        .invoke_handler(app_invoke_handler())
        .build(app_context())
        .expect("error building tauri application");

    app.run(move |_app, event| {
        match event {
            // Backstop for exit paths that do not come through the
            // chan-quit menu item (which already confirmed via
            // `request_quit`). NOTE this arm alone proved insufficient
            // for Cmd+Q: the macOS PREDEFINED Quit item exits through a
            // flow `prevent_exit` cannot reliably stop, so the menu now
            // carries a custom Quit item that asks BEFORE any exit is
            // requested. Kept for the code-None flows (e.g. last window
            // destroyed) where prevention does work.
            RunEvent::ExitRequested { api, .. } => {
                use std::sync::atomic::Ordering;
                if state_for_exit.quit_confirmed.load(Ordering::SeqCst) {
                    return; // user already confirmed; let the exit run
                }
                if state_for_exit.native_closes.closing() {
                    api.prevent_exit();
                    return;
                }
                let open = _app
                    .webview_windows()
                    .into_keys()
                    .filter(|l| serve::is_workspace_webview_label(l))
                    .count();
                if open == 0 {
                    api.prevent_exit();
                    // A window of the library is on its way: the watcher opens
                    // every shown record, and a tmux connection opens its
                    // windows while the window its tab came from closes, then
                    // shows its control window again when it ends. The process
                    // stays for such a window, and exits shortly after when
                    // none opened.
                    if window_on_its_way(_app) {
                        schedule_exit_when_nothing_opened(_app.clone());
                        return;
                    }
                    let _ = begin_normal_shutdown(_app.clone(), ShutdownAction::Exit(0));
                    return;
                }
                api.prevent_exit();
                request_quit(_app);
            }
            RunEvent::Exit => {
                // Normal exit/restart drained asynchronously before requesting
                // this event. An external/fallback exit cannot await here, but
                // it still snapshots the live overlay; dropping the host then
                // applies the cancel+abort-before-cell-clear fallback.
                let drained = state_for_exit
                    .shutdown_started
                    .load(std::sync::atomic::Ordering::SeqCst);
                if !drained {
                    persist_workspaces(&state_for_exit);
                }
            }
            // macOS: Finder's Open With, a double click once Chan is the
            // default app, or `open -a Chan FILE`, at a launch or later.
            #[cfg(target_os = "macos")]
            RunEvent::Opened { urls } => open_events::deliver(_app, urls),
            // macOS: Dock click or `open -a` while the process is alive
            // with no visible window, because only hidden-in-place windows
            // remain or because the boot has not opened its windows yet. It
            // opens a standalone terminal, the window the launcher is
            // toggled in, unless a window is on its way: a terminal opened
            // during the boot would be one more saved window. The rule is
            // `single_instance::reopen_without_a_window`, built and tested
            // on every target, since this arm is built on macOS alone.
            #[cfg(target_os = "macos")]
            RunEvent::Reopen {
                has_visible_windows: false,
                ..
            } => {
                single_instance::reopen_without_a_window(_app);
            }
            // The feeds ping faster while a window of the desktop has the
            // focus, and once when the desktop gains it.
            RunEvent::WindowEvent {
                label,
                event: tauri::WindowEvent::Focused(focused),
                ..
            } => state_for_exit.devserver_feed.window_focus(&label, focused),
            RunEvent::WindowEvent {
                label,
                event: tauri::WindowEvent::Destroyed,
                ..
            } => state_for_exit.devserver_feed.window_focus(&label, false),
            _ => {}
        }
    });
}

/// Build and install the application menu.
///
/// The View submenu carries Computers (Cmd+P) and the Window submenu
/// New Window / Open in Browser plus the dynamic open and hidden window
/// tail. There is no Settings menu item: the Settings chord is owned by
/// the SPA keymap so user assignments can replace the built-in Comma
/// chord. No native menu accelerator may claim Comma or the keydown never
/// reaches the webview.
///
/// macOS starts from Tauri's `Menu::default` (the system menubar already
/// carries the App menu's About / Quit): ONE global menubar serves every
/// window, so its items route by the focused window's kind. Off macOS the
/// menubar renders per window and only the launcher carries one: there is
/// deliberately no app-wide default, and a window wears the launcher bar
/// (`build_launcher_menu`, attached with `Window::set_menu`) only while its
/// launcher shows (launcher_panel.rs). Windows are otherwise menu-less;
/// their chords ride KEY_BRIDGE_JS (serve.rs).
fn install_app_menu(app: &tauri::AppHandle) -> tauri::Result<()> {
    // macOS: inject the window-nav items into the system menubar's Window
    // submenu. The App menu already owns About <app> and Quit, so File ▸
    // About / Exit are macOS-implicit.
    #[cfg(target_os = "macos")]
    let menu = {
        // View > Computers, Cmd+P. The one global menubar routes it
        // by the focused window (`launcher_panel::toggle_for_menu`): an
        // SPA window shows or hides its launcher, and with nothing to host
        // it a standalone terminal opens. A window's own webview gets Cmd+P
        // first: WKWebView hands a Command chord to the menubar only when the
        // page left its default, so the workspace app never cancels Cmd+P,
        // not even behind a full-window cover (its state/menubarChords.ts).
        let toggle_launcher = MenuItemBuilder::with_id("view-toggle-launcher", "Computers")
            .accelerator("CmdOrCtrl+P")
            .build(app)?;
        // New Window opens another window of the FOCUSED window's
        // connection (open_new_window_for_focused_workspace): local
        // workspace or another standalone terminal window; with nothing
        // focused it opens a standalone terminal window.
        // Convention for future chan-desktop shortcuts: declare a
        // MenuItemBuilder here with the `CmdOrCtrl+<key>` accelerator, add
        // it to its submenu, and add a matching `on_menu_event` branch.
        // `CmdOrCtrl+Shift+N` (not plain Cmd+N) so the
        // SPA's New Draft handler can claim Cmd+N without the menu
        // accelerator intercepting first. Menu label stays "New Window".
        let new_window = MenuItemBuilder::with_id("app-new-window", "New Window")
            .accelerator("CmdOrCtrl+Shift+N")
            .build(app)?;
        // Open the FOCUSED workspace window's contents in the system browser: mints a
        // browser-affinity record for the same workspace (the desktop watcher opens
        // no native window for it) so the browser tab holds its own window_id, then
        // opens the composed URL.
        let open_in_browser =
            MenuItemBuilder::with_id(OPEN_IN_BROWSER_MENU_ID, "Open in Browser").build(app)?;
        // File ▸ New Terminal, Cmd+T. ALWAYS enabled (no dynamic
        // enable/disable: a disabled menu item still swallows the accelerator,
        // so a chord with nothing to route to would dead-end). The single
        // handler routes by the FOCUSED window's kind: nothing focused (or
        // the About window) opens a new standalone terminal window; any
        // watcher-opened SPA window (`local::*` / `lib-*`) gets
        // `app.terminal.toggle` dispatched, after hiding its launcher if it
        // shows, which the SPA interprets per its mode (workspace: toggle a
        // pane terminal; terminal: add a tab).
        let new_terminal = MenuItemBuilder::with_id("app-new-terminal", "New Terminal")
            .accelerator("CmdOrCtrl+T")
            .build(app)?;
        let menu = Menu::default(app)?;
        // Strip muda's predefined "Close Window" from a submenu. We replace it
        // with our own Cmd+W-bound item (see `close_window` below) so a single
        // accelerator can route by the focused window's kind; leaving the
        // predefined one would either double-bind Cmd+W or natively close the
        // window unconditionally. Match by text since muda assigns predefined
        // items an opaque generated id.
        let strip_close = |submenu: &tauri::menu::Submenu<tauri::Wry>| {
            if let Ok(items) = submenu.items() {
                for item in items {
                    if let MenuItemKind::Predefined(p) = &item {
                        if let Ok(text) = p.text() {
                            if text.to_lowercase().contains("close") {
                                let _ = submenu.remove(&item);
                            }
                        }
                    }
                }
            }
        };
        // File ▸ Close Window. A CUSTOM item (not the predefined
        // close_window) carrying Cmd+W, routed by `handle_close_window`: a
        // focused workspace webview closes the active TAB (dispatching the same
        // `app.tab.close` the KEY_BRIDGE_JS KeyW case fires), while the launcher
        // (`main`) and other plain windows close natively. In a workspace
        // webview the KEY_BRIDGE_JS KeyW case claims Cmd+W before the menubar
        // sees it, since WKWebView offers a Command chord to the page first;
        // this item serves the menu click and the windows no bridge runs in
        // (same arrangement as New Terminal's Cmd+T).
        let close_window = MenuItemBuilder::with_id("app-close-window", "Close Window")
            .accelerator("CmdOrCtrl+W")
            .build(app)?;
        // macOS `Menu::default` ALREADY ships a
        // File submenu (carrying the predefined Close Window) alongside App /
        // Edit / View / Window / Help. Reuse it rather than inserting a second
        // one (which produced a duplicate "File" menu): strip the predefined
        // Close Window, then rebuild File as New Terminal, a separator, and our
        // routed Close Window. Match the submenu by title.
        if let Some(file_submenu) = menu.items().ok().and_then(|items| {
            items.into_iter().find_map(|k| {
                k.as_submenu()
                    .filter(|sm| sm.text().ok().as_deref() == Some("File"))
                    .cloned()
            })
        }) {
            strip_close(&file_submenu);
            let sep = PredefinedMenuItem::separator(app)?;
            file_submenu.prepend_items(&[&new_terminal, &sep, &close_window])?;
        }
        // `Menu::default` ships a View submenu (fullscreen); the launcher
        // toggle heads it. Matched by title like File above.
        if let Some(view_submenu) = menu.items().ok().and_then(|items| {
            items.into_iter().find_map(|k| {
                k.as_submenu()
                    .filter(|sm| sm.text().ok().as_deref() == Some("View"))
                    .cloned()
            })
        }) {
            let sep = PredefinedMenuItem::separator(app)?;
            view_submenu.prepend_items(&[&toggle_launcher, &sep])?;
        }
        if let Some(window_submenu) = menu
            .get(WINDOW_SUBMENU_ID)
            .and_then(|k| k.as_submenu().cloned())
        {
            let sep = PredefinedMenuItem::separator(app)?;
            window_submenu.prepend_items(&[&new_window, &open_in_browser, &sep])?;
            // Drop the Window submenu's own Close Window so Cmd+W is owned
            // solely by File's routed item above (no double accelerator).
            strip_close(&window_submenu);
        }
        // Redirect the system "About Chan" item to our bundled About window
        // so macOS shows the same About content as Linux/Windows (the
        // Dashboard About slide). The App menu is the first submenu in the
        // default macOS menubar: prepend a custom (non-predefined) About
        // item routed to `chan-about`, then strip the predefined system
        // About. The Predefined-only match below leaves our custom item.
        //
        // The predefined QUIT is replaced the same way: it exits through
        // a flow `ExitRequested` + `prevent_exit` cannot reliably stop,
        // so a quit confirmation hooked there never shows. Our
        // custom item keeps Cmd+Q but routes through `request_quit`,
        // which asks BEFORE any exit is requested. Appended (not
        // prepended) so Quit stays at the App menu's bottom.
        if let Some(app_submenu) = menu
            .items()
            .ok()
            .and_then(|items| items.into_iter().next())
            .and_then(|k| k.as_submenu().cloned())
        {
            let about = MenuItemBuilder::with_id("chan-about", "About Chan").build(app)?;
            app_submenu.prepend_items(&[&about])?;
            if let Ok(items) = app_submenu.items() {
                for item in items {
                    if let MenuItemKind::Predefined(p) = &item {
                        if let Ok(text) = p.text() {
                            let text = text.to_lowercase();
                            if text.contains("about") || text.contains("quit") {
                                let _ = app_submenu.remove(&item);
                            }
                        }
                    }
                }
            }
            let quit = MenuItemBuilder::with_id("chan-quit", "Quit Chan")
                .accelerator("CmdOrCtrl+Q")
                .build(app)?;
            app_submenu.append(&quit)?;
        }
        menu
    };

    // macOS: install the ONE global menubar. Off macOS there is no
    // app-wide menu at all -- the launcher window gets its bar per-window
    // when it is built (see the setup hook), and every other window is
    // born menu-less.
    #[cfg(target_os = "macos")]
    app.set_menu(menu)?;

    app.on_menu_event(handle_menu_event);
    Ok(())
}

/// The window a title bar menu is popped up for
/// (`titlebar_tabs::titlebar_menu_popup`), held for the menu event its pick
/// sends: the event carries only the item id, and in that window the launcher
/// holds the keyboard, so no window reports the focus. Set before the menu
/// opens; muda queues the pick's event before the popup returns, and the
/// popup then queues a clear behind it, so the next menu event takes the
/// window and a dismissed menu leaves none behind. Main thread.
static MENU_POPUP_HOST: Mutex<Option<String>> = Mutex::new(None);

/// Name the window a title bar menu is popped up for, or clear it. Only
/// Windows draws title bar menus.
#[cfg(any(windows, test))]
pub(crate) fn set_menu_popup_host(host: Option<String>) {
    *MENU_POPUP_HOST.lock().unwrap_or_else(|e| e.into_inner()) = host;
}

/// The window the menu event being handled was popped up for, if any.
fn take_menu_popup_host() -> Option<String> {
    MENU_POPUP_HOST
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
}

/// Route every menubar item click / accelerator. tauri hands every menu
/// event to this one app-wide listener, a click in a popped-up menu as
/// much as one in a menubar, so an item does the same wherever it shows.
fn handle_menu_event(app: &tauri::AppHandle, event: tauri::menu::MenuEvent) {
    let host = take_menu_popup_host();
    run_menu_item(app, event.id().as_ref(), host.as_deref());
}

/// The window a menu item that acts on one window acts on: the window it was
/// invoked for, when its route knows one (a title bar menu, the launcher's
/// chord), else the focused window.
pub(crate) fn menu_window<'a>(
    invoked_for: Option<&'a str>,
    focused: Option<&'a str>,
) -> Option<&'a str> {
    invoked_for.or(focused)
}

/// Run the menu item `id` as a click on it or its accelerator does. Menu
/// events carry only the item id -- never the source window -- so the
/// dynamic Window-menu rows encode their window's label in the id (the
/// `buried:` / `open:` namespaces); routing by `is_focused` is reserved for
/// items that genuinely mean "the focused window" (and for macOS, whose
/// single global menubar has no owning window). Off macOS the static items
/// below fire from the launcher's menubar, from the menus a Windows title
/// bar draws in its place (`titlebar_tabs::titlebar_menu_popup`), and from
/// the launcher key bridge's chords there (launcher_panel.rs). Those two
/// routes pass the window they act for as `invoked_for`, since the launcher
/// holds the keyboard there and no window reports the focus; the items that
/// act on one window (Computers, Close Window) act on it, and on the
/// focused window when it is `None`, as from a menubar.
pub(crate) fn run_menu_item(app: &tauri::AppHandle, id: &str, invoked_for: Option<&str>) {
    // Dynamic Window-menu entries (buried windows) carry their
    // window label in the id; route by prefix before the static
    // match.
    if let Some(label) = id.strip_prefix(BURIED_MENU_ID_PREFIX) {
        if !unbury_window(app, label) {
            tracing::warn!(label, "buried window menu entry pointed at a dead window");
        }
        return;
    }
    if let Some(label) = id.strip_prefix(OPEN_MENU_ID_PREFIX) {
        // An open-window entry just raises the live window to the front.
        if let Err(e) = show_window(app, label) {
            tracing::warn!(label, error = %e, "raising open window from menu failed");
        }
        return;
    }
    match id {
        "view-toggle-launcher" => {
            launcher_panel::toggle_for_menu(app, invoked_for);
        }
        "app-new-window" => {
            if let Err(e) = open_new_window_for_focused_workspace(app) {
                tracing::warn!(error = %e, "open new window for focused workspace failed");
            }
        }
        OPEN_IN_BROWSER_MENU_ID => {
            if let Err(e) = open_focused_window_in_browser(app) {
                tracing::warn!(error = %e, "open focused window in browser failed");
            }
        }
        "app-new-terminal" => {
            // macOS's single global menubar routes New Terminal by the
            // focused window's kind. Off-mac the item lives only in the
            // launcher's File menu, is labelled New Standalone Terminal,
            // and always means a standalone window.
            #[cfg(target_os = "macos")]
            handle_new_terminal(app);
            #[cfg(not(target_os = "macos"))]
            spawn_terminal_window(app);
        }
        "app-close-window" => {
            handle_close_window(app, invoked_for);
        }
        "chan-about" => {
            if let Err(e) = open_about_window(app) {
                tracing::warn!(error = %e, "open about window failed");
            }
        }
        // Cross-platform: the custom Quit item (Cmd/Ctrl+Q) asks
        // BEFORE exiting while SPA windows are open or hidden.
        "chan-quit" => {
            request_quit(app);
        }
        _ => {}
    }
}

/// Window-menu item id namespace for buried-window entries: the id is
/// this prefix + the Tauri window label, so the menu handler recovers
/// the label with a `strip_prefix`. The constant doubles as the marker
/// `rebuild_window_menu` uses to find (and replace) its own entries.
const BURIED_MENU_ID_PREFIX: &str = "buried:";
/// Disabled section header above the buried entries.
const BURIED_MENU_HEADER_ID: &str = "buried-header";
/// Window-menu id namespace for currently-OPEN (visible) windows: the id is
/// this prefix + the Tauri window label, so a click recovers the label and
/// raises the live window. Same prefix+label scheme as `buried:`.
const OPEN_MENU_ID_PREFIX: &str = "open:";
/// Disabled section header above all open-window entries.
const OPEN_MENU_HEADER_ID: &str = "open-header";
/// The Window submenu item the dynamic tail follows.
const OPEN_IN_BROWSER_MENU_ID: &str = "app-open-in-browser";
/// Linux/Windows Window-submenu id (macOS uses the system
/// `WINDOW_SUBMENU_ID` from `Menu::default`). The launcher's menubar --
/// the only off-mac bar -- uses this id for its Window submenu, so the
/// dynamic-tail rebuild can find it by one key.
#[cfg(not(target_os = "macos"))]
const LINUX_WINDOW_SUBMENU_ID: &str = LauncherMenu::Window.id();

/// A top-level menu of the launcher menubar (off macOS), by the stable id
/// its submenu carries. On Windows a window whose title bar holds its page's
/// tab bar wears no menubar, and the bar draws the menus
/// `titlebar_tabs.rs` names, popping each up by this id, so the menubar and
/// the bar show one definition ([`launcher_submenu`]).
#[cfg(any(not(target_os = "macos"), test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LauncherMenu {
    File,
    Edit,
    View,
    Window,
}

#[cfg(any(not(target_os = "macos"), test))]
impl LauncherMenu {
    /// The menubar's menus, in their order.
    pub(crate) const ALL: [Self; 4] = [Self::File, Self::Edit, Self::View, Self::Window];

    /// The id of the menu's submenu.
    pub(crate) const fn id(self) -> &'static str {
        match self {
            Self::File => "chan-file-submenu",
            Self::Edit => "chan-edit-submenu",
            Self::View => "chan-view-submenu",
            Self::Window => "chan-window-submenu",
        }
    }

    /// The menu's title in the menubar.
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::File => "File",
            Self::Edit => "Edit",
            Self::View => "View",
            Self::Window => "Window",
        }
    }
}

/// Launcher menubar (off-mac): File (New Standalone Terminal,
/// Close Window, About, Quit), Edit (the four clipboard items muda
/// implements on GTK), View (Computers), Window (New Window, Open
/// in Browser, then the dynamic tail `rebuild_window_menu` stamps). A
/// window wears this bar only while its launcher shows (attached with
/// `Window::set_menu` by launcher_panel.rs; there is no app-wide default),
/// so its accelerators never shadow a terminal's chords. A window showing
/// its own page is menu-less and gets its chords from KEY_BRIDGE_JS, which
/// is why this bar keeps the Ctrl+Shift+T claim (the launcher webview
/// loads no key bridge, so only a native accelerator can serve the chord
/// there). On Windows a window whose title bar holds its page's tab bar
/// wears no bar; there the page draws File, Edit and View and the
/// launcher's own bridge carries the chords (launcher_panel.rs).
///
/// "About Chan" opens a version dialog that also offers a manual update
/// check - the only manual self-update entry point off macOS (the
/// desktop otherwise auto-checks once per launch). No Help submenu.
///
/// Quit is a CUSTOM item, not PredefinedMenuItem::quit: muda has no GTK
/// handler for the predefined Quit (it is wired only on macOS / Windows),
/// so on Linux the predefined item is silently dropped and File showed no
/// Exit at all. The custom item routes through `request_quit` (confirm
/// while windows exist). Undo/Redo are likewise GTK-unsupported (dropped, and they
/// would orphan a leading separator), so Edit sticks to the four clipboard
/// items muda does implement on GTK.
#[cfg(not(target_os = "macos"))]
fn build_launcher_menu(app: &tauri::AppHandle) -> tauri::Result<Menu<tauri::Wry>> {
    let mut menu = tauri::menu::MenuBuilder::new(app);
    for which in LauncherMenu::ALL {
        menu = menu.item(&launcher_submenu(app, which)?);
    }
    menu.build()
}

/// One menu of the launcher menubar, with its items: what the menubar
/// shows and what a window tab bar pops up in its place. Each item's id is
/// what `handle_menu_event` routes on, wherever the item is clicked.
#[cfg(not(target_os = "macos"))]
pub(crate) fn launcher_submenu(
    app: &tauri::AppHandle,
    which: LauncherMenu,
) -> tauri::Result<Submenu<tauri::Wry>> {
    let submenu = tauri::menu::SubmenuBuilder::with_id(app, which.id(), which.label());
    match which {
        LauncherMenu::File => {
            // File > New Standalone Terminal always opens a fresh standalone
            // terminal window (workspace windows reach their pane-terminal
            // toggle through KEY_BRIDGE_JS instead).
            let new_terminal =
                MenuItemBuilder::with_id("app-new-terminal", "New Standalone Terminal")
                    .accelerator("CmdOrCtrl+Shift+T")
                    .build(app)?;
            let about = MenuItemBuilder::with_id("chan-about", "About Chan").build(app)?;
            let quit = MenuItemBuilder::with_id("chan-quit", "Quit")
                .accelerator("CmdOrCtrl+Q")
                .build(app)?;
            // Close Window on Linux/Windows rides Ctrl+Alt+W (plain
            // Ctrl+W stays a terminal readline chord, and Ctrl+Shift+W is
            // tab close there). The same handler as macOS's Cmd+W item
            // routes it: the SPA's window close in SPA windows, the close
            // button's hide on the connecting screen, native close
            // elsewhere. On the launcher that means the launcher's own
            // hide-on-close. SPA windows claim the same chord inside
            // KEY_BRIDGE_JS, mirroring the macOS menu/bridge shadow pair.
            let close_window = MenuItemBuilder::with_id("app-close-window", "Close Window")
                .accelerator("CmdOrCtrl+Alt+W")
                .build(app)?;
            submenu
                .item(&new_terminal)
                .item(&close_window)
                .separator()
                .item(&about)
                .separator()
                .item(&quit)
                .build()
        }
        LauncherMenu::Edit => submenu.cut().copy().paste().select_all().build(),
        LauncherMenu::View => {
            // View > Computers, Ctrl+Shift+P: the bar shows only with
            // the launcher, so from the bar the item hides it (plain Ctrl+P
            // stays a readline chord in a focused shell, which is why
            // KEY_BRIDGE_JS claims the same Ctrl+Shift+P form to show it).
            let toggle_launcher = MenuItemBuilder::with_id("view-toggle-launcher", "Computers")
                .accelerator("CmdOrCtrl+Shift+P")
                .build(app)?;
            submenu.item(&toggle_launcher).build()
        }
        LauncherMenu::Window => {
            // New Window opens another window of the FOCUSED window's
            // connection (open_new_window_for_focused_workspace): a
            // standalone terminal with nothing focused. `CmdOrCtrl+Shift+N`
            // (not plain Cmd+N) so the SPA's New Draft handler can claim
            // Cmd+N without the menu accelerator intercepting first.
            let new_window = MenuItemBuilder::with_id("app-new-window", "New Window")
                .accelerator("CmdOrCtrl+Shift+N")
                .build(app)?;
            // Open the FOCUSED workspace window's contents in the system
            // browser.
            let open_in_browser =
                MenuItemBuilder::with_id(OPEN_IN_BROWSER_MENU_ID, "Open in Browser").build(app)?;
            submenu.item(&new_window).item(&open_in_browser).build()
        }
    }
}

/// The live Window submenu(s) the dynamic tail is stamped onto. macOS
/// has exactly one (the global menubar); off-mac a window wears the launcher
/// bar only while its launcher shows, so this is those windows' Window
/// submenus. Empty when no launcher shows or if a bar lost the submenu.
fn window_submenus<R: tauri::Runtime>(app: &tauri::AppHandle<R>) -> Vec<Submenu<R>> {
    #[cfg(target_os = "macos")]
    {
        app.menu()
            .and_then(|m| m.get(WINDOW_SUBMENU_ID))
            .and_then(|k| k.as_submenu().cloned())
            .into_iter()
            .collect()
    }
    #[cfg(not(target_os = "macos"))]
    {
        app.webview_windows()
            .into_values()
            .filter_map(|window| window.menu())
            .filter_map(|m| m.get(LINUX_WINDOW_SUBMENU_ID))
            .filter_map(|k| k.as_submenu().cloned())
            .collect()
    }
}

/// Re-sync the Window submenu's dynamic tail: drop every
/// previously-stamped `buried:*` / `open:*` entry (and the section
/// headers), then stamp the current snapshots ([`restamp_window_menu`]).
/// Off-mac the tail lands on the launcher's bar alone (the only menubar).
/// Runs on the main thread -- muda requires menu mutation there on macOS --
/// and is best-effort throughout: a menu glitch must never take down a
/// close/destroy handler.
pub fn rebuild_window_menu(app: &tauri::AppHandle<impl tauri::Runtime>) {
    let app = app.clone();
    let _ = app.clone().run_on_main_thread(move || {
        let submenus = window_submenus(&app);
        if submenus.is_empty() {
            return;
        }
        let state = app.state::<Arc<AppState>>();
        let buried = state.buried_snapshot();
        // The embedded library's assembled window records are the source of
        // truth for both sections: the local rows plus each connected
        // devserver's rows merged in from its feed.
        let records = state
            .embedded()
            .map(|e| e.assemble_window_records())
            .unwrap_or_default();
        // Hidden = the in-session buried set UNION the server-persisted hidden
        // records: a window hidden in a PRIOR session (record.hidden)
        // isn't opened on connect (should_show false) and isn't in the local
        // buried set, so list it here so the user can reopen it. Dedup by label.
        //
        // Title precedence for a hidden row: the live webview when the window
        // still has one (a standalone terminal keeps its native window when
        // buried), else the library record, else the title captured at bury
        // time. The record beats the captured title because the capture freezes
        // the caption as it was when the window was hidden, so a caption edited
        // while hidden would otherwise never show. Buried rows keep their
        // most-recent-first order; server-hidden records follow.
        let records_by_label: HashMap<String, &chan_server::WindowRecord> = records
            .iter()
            .map(|record| (window_watcher::native_label(record), record))
            .collect();
        let menu_title = |record: &chan_server::WindowRecord| {
            record_menu_title(
                record,
                menu_devserver_name(&state, &record.library_id).as_deref(),
            )
        };
        let hidden_title = |label: &str, captured: Option<String>| -> String {
            if let Some(title) = app.get_webview_window(label).and_then(|w| w.title().ok()) {
                return title;
            }
            match records_by_label.get(label) {
                Some(record) => menu_title(record),
                None => captured.unwrap_or_else(|| label.to_string()),
            }
        };
        let mut hidden_rows: Vec<(String, String)> = Vec::new();
        for (label, captured) in buried {
            let title = hidden_title(&label, Some(captured));
            hidden_rows.push((label, title));
        }
        for record in &records {
            if !record.hidden {
                continue;
            }
            let label = window_watcher::native_label(record);
            if hidden_rows.iter().any(|(l, _)| l == &label) {
                continue;
            }
            let title = hidden_title(&label, None);
            hidden_rows.push((label, title));
        }
        // Open = every other window with a native window, so the menu can
        // RAISE a live window as well as reopen a hidden one.
        let open_rows = open_window_rows(
            &records,
            &hidden_rows,
            |label| app.get_webview_window(label).map(|window| window.title()),
            menu_title,
        );

        let tail = window_menu_tail(open_rows, hidden_rows, privacy::enabled(&state));
        // MenuItems can't be shared across menus, so each menubar gets
        // freshly built ones.
        for submenu in &submenus {
            restamp_window_menu(&NativeWindowMenu { app: &app, submenu }, &tail);
        }
    });
}

/// The Window menu's open section: every window record with a native
/// window that the desktop has not hidden itself, titled by that window.
/// What the desktop hid is a persisted `hidden` or a row under Hidden,
/// which lists every window buried this session (each hide gesture goes
/// through `AppState::bury_window`), so the sections never share a window.
/// Whether the OS shows the window does not count: AppKit reports a
/// minimized window, and every window of a hidden app, as not visible,
/// and those are still the user's open windows, listed in AppKit's own
/// window list below. Nothing rebuilds the menu on a minimize, a restore
/// or an app hide, so a rebuild in that state must keep them. A window
/// whose title cannot be read is titled by `record_title`.
fn open_window_rows(
    records: &[chan_server::WindowRecord],
    hidden: &[(String, String)],
    live_title: impl Fn(&str) -> Option<tauri::Result<String>>,
    record_title: impl Fn(&chan_server::WindowRecord) -> String,
) -> Vec<(String, String)> {
    records
        .iter()
        .filter(|record| !record.hidden)
        .filter_map(|record| {
            let label = window_watcher::native_label(record);
            if hidden.iter().any(|(hidden, _)| *hidden == label) {
                return None;
            }
            let title = live_title(&label)?.unwrap_or_else(|_| record_title(record));
            Some((label, title))
        })
        .collect()
}

/// One item of the Window submenu's dynamic tail.
#[derive(Clone, Debug, PartialEq, Eq)]
struct WindowMenuEntry {
    /// A section header's id, or a row's id prefix plus its window label.
    id: String,
    text: String,
    /// Headers are disabled; a row raises or reopens its window.
    enabled: bool,
}

/// The dynamic tail as data: the open windows, then the hidden ones, each
/// section a disabled header over its (window label, title) rows and left
/// out when it has none. While privacy mode is on every row reads as the
/// privacy title, whatever title its window carries.
fn window_menu_tail(
    open: Vec<(String, String)>,
    hidden: Vec<(String, String)>,
    privacy_enabled: bool,
) -> Vec<WindowMenuEntry> {
    let sections = [
        (
            OPEN_MENU_HEADER_ID,
            format!("Open Windows ({})", open.len()),
            OPEN_MENU_ID_PREFIX,
            open,
        ),
        // Count + cost hint in the header: buried webviews stay live (warm
        // layout, running terminals), which is memory the user can't see.
        (
            BURIED_MENU_HEADER_ID,
            format!("Hidden Windows ({}, kept warm in memory)", hidden.len()),
            BURIED_MENU_ID_PREFIX,
            hidden,
        ),
    ];
    let mut tail = Vec::new();
    for (header_id, header, id_prefix, rows) in sections {
        if rows.is_empty() {
            continue;
        }
        tail.push(WindowMenuEntry {
            id: header_id.to_string(),
            text: header,
            enabled: false,
        });
        for (label, title) in rows {
            tail.push(WindowMenuEntry {
                id: format!("{id_prefix}{label}"),
                text: if privacy_enabled {
                    "Chan (privacy mode)".to_string()
                } else {
                    title
                },
                enabled: true,
            });
        }
    }
    tail
}

/// Whether a Window submenu item id belongs to the dynamic tail. The open
/// and hidden headers use exact ids; their rows use the corresponding
/// prefixes.
fn is_window_menu_tail_id(id: &str) -> bool {
    [
        BURIED_MENU_HEADER_ID,
        OPEN_MENU_HEADER_ID,
        BURIED_MENU_ID_PREFIX,
        OPEN_MENU_ID_PREFIX,
    ]
    .iter()
    .any(|prefix| id.starts_with(prefix))
}

/// The calls [`restamp_window_menu`] makes on a Window submenu, so the
/// tail's placement can be checked against a model of the native menu.
trait WindowMenuSurface {
    /// The submenu's item ids, in muda's order.
    fn item_ids(&self) -> Vec<String>;
    fn remove_at(&self, position: usize);
    /// Insert `entry` at `position`, or append it with no position, and
    /// say whether the item went in.
    fn insert(&self, entry: &WindowMenuEntry, position: Option<usize>) -> bool;
}

/// Replace the submenu's dynamic tail with `tail`, stamped right after
/// Open in Browser.
///
/// muda inserts and removes a macOS menu item by its index in muda's own
/// item list, and that index is the item's place in the native menu only
/// while nothing muda does not know sits before it. This submenu is the
/// app's windows menu, which AppKit fills too: its window list at the
/// bottom, and its other items after Zoom. A tail below them is removed by
/// the wrong indices, which deletes AppKit's items and strands the old
/// rows where no later pass can find them, so sections pile up with the
/// titles they were stamped with. Above Minimize the tail's indices hold,
/// since AppKit adds nothing there: the items above Minimize are chan's
/// own, and Tauri builds Minimize and Zoom below them and has muda hand
/// the submenu to AppKit as the windows menu (`setWindowsMenu:`), which
/// AppKit fills after Zoom and at the bottom. Off macOS the submenu ends
/// at Open in Browser and the tail closes it.
fn restamp_window_menu(menu: &impl WindowMenuSurface, tail: &[WindowMenuEntry]) {
    // Back to front, so each removal leaves the positions still to come
    // in place.
    for (position, id) in menu.item_ids().iter().enumerate().rev() {
        if is_window_menu_tail_id(id) {
            menu.remove_at(position);
        }
    }
    // Every Window submenu is built with Open in Browser; one without it
    // would get the tail appended.
    let mut position = menu
        .item_ids()
        .iter()
        .position(|id| id == OPEN_IN_BROWSER_MENU_ID)
        .map(|anchor| anchor + 1);
    for entry in tail {
        if menu.insert(entry, position) {
            position = position.map(|p| p + 1);
        }
    }
}

/// A live Window submenu, with the app that builds its items.
struct NativeWindowMenu<'a, R: tauri::Runtime> {
    app: &'a tauri::AppHandle<R>,
    submenu: &'a Submenu<R>,
}

impl<R: tauri::Runtime> WindowMenuSurface for NativeWindowMenu<'_, R> {
    fn item_ids(&self) -> Vec<String> {
        self.submenu
            .items()
            .map(|items| {
                items
                    .iter()
                    .map(|item| item.id().as_ref().to_string())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn remove_at(&self, position: usize) {
        let _ = self.submenu.remove_at(position);
    }

    fn insert(&self, entry: &WindowMenuEntry, position: Option<usize>) -> bool {
        let item = match MenuItemBuilder::with_id(entry.id.as_str(), entry.text.as_str())
            .enabled(entry.enabled)
            .build(self.app)
        {
            Ok(item) => item,
            Err(e) => {
                tracing::warn!(id = %entry.id, error = %e, "building dynamic window menu item failed");
                return false;
            }
        };
        let inserted = match position {
            Some(position) => self.submenu.insert(&item, position),
            None => self.submenu.append(&item),
        };
        inserted.is_ok()
    }
}

pub fn unbury_window<R: tauri::Runtime>(app: &tauri::AppHandle<R>, label: &str) -> bool {
    let state = app.state::<Arc<AppState>>();
    let removed = state.remove_buried(label);
    // Cancel any pending hide before posting hidden=false so a sleeping retry
    // cannot overtake this reopen.
    state.pending_window_hides.cancel(label);
    // Unbury persists `hidden=false` to the owning registry so the show
    // is durable + mirrored on connect (BOTH the native menu reopen and the SPA
    // `/open` toggle funnel here). Routes by the label's library.
    persist_window_hidden(&state, label, false);
    // A watcher-managed local window: un-bury through the view state. The bury
    // destroyed the native window (the reconcile closed it), so there is nothing
    // to show() -- the reconcile reopens it at its window_id. Counts as shown.
    if label.starts_with("local::") {
        if let Some(embedded) = state.embedded() {
            embedded.request_focus(label.strip_prefix("local::").unwrap_or(label));
        }
        if let Some(view) = state.local_watcher_view() {
            view.unbury(label);
        }
        // A live watcher window needs an explicit raise: unburying its view
        // changes nothing. A buried window has no webview, and the reconcile
        // rebuilds it with the window builder's default focus.
        if let Some(w) = app.get_webview_window(label) {
            let _ = raise::raise_window(&w);
        }
        if removed {
            rebuild_window_menu(app);
        }
        return true;
    }
    // A watcher-managed DEVSERVER window: un-bury through ITS devserver view.
    // The bury destroyed the webview (the reconcile closed it), so there's nothing
    // to show() -- un-burying lets the reconcile reopen it at its window_id.
    if label.starts_with("lib-") {
        let library_id = label.split("::").next().unwrap_or(label);
        if let Some(ds_id) = state.devserver_feed.devserver_id_for_library(library_id) {
            if let Some(view) = state.devserver_watcher_views.lock().unwrap().get(&ds_id) {
                view.unbury(label);
            }
        }
        // Pending hide was already cancelled before persist_window_hidden above.
        // Clear the feed `connected` override and re-push so the dot goes back
        // to shown; the reconcile reopens the webview and the `/ws` reconnects.
        if state.devserver_feed.set_buried(label, false) {
            if let Some(embedded) = state.embedded() {
                embedded.signal_library_change();
            }
        }
        // A live webview needs the raise; a buried one is rebuilt and focused
        // by the reconcile, as in the local watcher branch.
        if let Some(w) = app.get_webview_window(label) {
            let _ = raise::raise_window(&w);
        }
        if removed {
            rebuild_window_menu(app);
        }
        return true;
    }
    let shown = match app.get_webview_window(label) {
        Some(w) => {
            let _ = raise::raise_window(&w);
            true
        }
        None => false,
    };
    // The control terminal's launcher dot reflects PTY-alive (resolved at read
    // time from its chan-library control tenant), uniform with all windows, so
    // there is no desktop-side shown/hidden flip here: shown/hidden returns
    // through the server-persisted hidden path.
    if removed {
        rebuild_window_menu(app);
    }
    shown
}

/// Open the bundled About window. Same content on every platform (mirrors
/// the SPA Dashboard About slide: version, license, links, donation QR, and
/// third-party attributions); the macOS system About panel is redirected
/// here so all platforms share one surface.
/// Singleton: focus an existing About window instead of stacking copies.
/// The desktop version is passed as a query param so `about.html` needs no
/// `app`-plugin capability just to render it.
fn open_about_window(app: &tauri::AppHandle) -> Result<(), String> {
    if let Some(win) = app.get_webview_window("about") {
        let _ = raise::raise_window(&win);
        return Ok(());
    }
    let version = app.package_info().version.to_string();
    let build = CHAN_DESKTOP_BUILD_ID;
    // Inject the launcher's light/dark choice so the About window follows it
    // instead of only the OS media query. `null` follows the OS.
    let theme = app
        .state::<Arc<AppState>>()
        .embedded()
        .and_then(|e| e.local_theme());
    let init = format!(
        "window.__CHAN_THEME__ = {};",
        serde_json::to_string(&theme).unwrap_or_else(|_| "null".to_string())
    );
    // A local page, but on Windows the first webview's proxy is the
    // process's, so this window carries the WireGuard proxy like the rest.
    let win = wireguard::with_webview_proxy(WebviewWindowBuilder::new(
        app,
        "about",
        WebviewUrl::App(format!("about.html?v={version}&b={build}").into()),
    ))
    .title("About Chan Desktop")
    // Tall enough that the content never has to scroll; about.css centers
    // it, so any slack is split evenly above and below rather than piling
    // up under the card. 460 is measured, not guessed: the DOM lays out at
    // 422 (head 67, links 20, Fund card 182, separator 1, credits 36, four
    // 16px gaps, 52px of padding), plus one wrapped line each for the links
    // row and the credits line. Those two are the only rows whose height
    // depends on the platform's font: the Fund card is pinned by its 150px
    // QR and the head by its two fixed lines. Fixed, since the window is
    // non-resizable.
    .inner_size(420.0, 460.0)
    .min_inner_size(420.0, 380.0)
    .resizable(false)
    .initialization_script(&init)
    .build()
    .map_err(|e| format!("building about window: {e}"))?;
    // Off macOS the About window is born menu-less like every window but
    // the launcher (there is no app-wide menu to inherit) -- a File/Edit/
    // Window bar on a fixed-size dialog would be noise. macOS keeps the
    // global menubar -- nothing to do there either.
    let _ = win;
    Ok(())
}

/// Open the FOCUSED workspace window's contents in the system browser. Mints a
/// browser-affinity record for the same workspace (chan-desktop's watcher skips
/// non-native records, so no native twin opens), composes its loopback URL with
/// its own `?w=` / `?lib=`, and hands it to the host link opener. A no-op when the
/// focused window is a launcher or terminal (nothing workspace-shaped to open).
fn open_focused_window_in_browser(app: &tauri::AppHandle) -> Result<(), String> {
    let Some(focused) = app
        .webview_windows()
        .into_values()
        .find(|w| serve::is_workspace_webview_label(w.label()) && w.is_focused().unwrap_or(false))
    else {
        return Ok(());
    };
    let label = focused.label().to_string();
    open_window_in_browser(app, &label)
}

/// Open the workspace shown by the window `label` in the system browser:
/// mints a browser-affinity record for the same workspace (the desktop
/// watcher opens no native window for it) so the browser tab holds its own
/// window_id, then opens
/// the composed URL. No-op for a window without a workspace record
/// (standalone terminals).
fn open_window_in_browser(app: &tauri::AppHandle, label: &str) -> Result<(), String> {
    let state = app.state::<Arc<AppState>>();
    let embedded = state
        .embedded()
        .ok_or_else(|| "embedded local server is unavailable".to_string())?;
    // Resolve the window's record from the live feed; only a workspace
    // window has a workspace to serve in the browser.
    let Some(record) = embedded
        .assemble_window_records()
        .into_iter()
        .find(|r| crate::window_watcher::native_label(r) == label)
    else {
        return Ok(());
    };
    if record.kind != chan_server::WindowKind::Workspace {
        return Ok(());
    }
    // A fresh browser-affinity record for the same workspace: the browser tab
    // gets its own window_id and the desktop never opens a native twin for it.
    let minted = mint_workspace_window_copy(embedded, &record, chan_server::WindowOrigin::Browser)?;
    let url = serve::browser_window_url(app, embedded.addr(), &minted)?;
    external_open::open(app, url.as_str())
}

#[tauri::command]
fn open_external_url(app: tauri::AppHandle, url: String) -> Result<(), String> {
    external_open::open(&app, &url)
}

/// Mint a copy of the local workspace window `source`: a record of its own
/// for the same workspace, stamped `origin`. New Window copies with a native
/// origin, which the watcher opens as a window, and Open in Browser with a
/// browser origin, which it gives no native twin. The host first looks for a
/// workspace runtime that goes by the source's path, by its canonical root or
/// the root it was opened at, and stores the root that runtime was opened at.
/// Otherwise it stores the root of a registry row that goes by the path, or
/// the source path itself when neither does. A source that stores no path
/// names no workspace and is refused.
fn mint_workspace_window_copy(
    embedded: &embedded::EmbeddedServer,
    source: &chan_server::WindowRecord,
    origin: chan_server::WindowOrigin,
) -> Result<chan_server::WindowRecord, String> {
    let path = source
        .workspace_path
        .as_deref()
        .ok_or_else(|| format!("window {} stores no workspace path", source.window_id))?;
    embedded.mint_workspace_window_with_origin(Path::new(path), origin)
}

/// Dispatched into a tmux window's page on New Window: the page asks its tmux
/// connection for a new tmux window with no affinity, so it opens in a chan
/// window of its own, the same request Cmd+T makes with the window as
/// affinity.
const TMUX_NEW_WINDOW_DISPATCH_JS: &str = "window.dispatchEvent(new CustomEvent('chan:command', { detail: { name: 'app.tmux.newWindow' } }));";

/// Open a new window of the workspace that owns the currently
/// focused window (the Cmd/Ctrl+Shift+N "New Window" semantics).
///
/// A watcher-opened window's composite label resolves its library record. The
/// library mints a sibling record of the focused window's kind, and its watcher
/// opens the native window.
///
/// With nothing focused (or the About window), Cmd/Ctrl+Shift+N opens a
/// standalone terminal window instead, as it does when a focused window's
/// backing connection can't be resolved.
fn open_new_window_for_focused_workspace(app: &tauri::AppHandle) -> Result<(), String> {
    let Some(focused) = app
        .webview_windows()
        .into_values()
        .find(|w| serve::is_workspace_webview_label(w.label()) && w.is_focused().unwrap_or(false))
    else {
        // Nothing (or the About window) focused: New Window means a standalone terminal.
        spawn_terminal_window(app);
        return Ok(());
    };
    let label = focused.label().to_string();
    open_new_window_for_label(app, &label)
}

/// What New Window opens for the focused window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NewWindowRoute {
    /// A new tmux window in a chan window of its own, asked of the focused
    /// window's page.
    TmuxWindow,
    /// Another standalone terminal window on this machine.
    StandaloneTerminal,
    /// Another window for the local workspace window's workspace.
    LocalWorkspaceCopy,
    /// Another window of the focused window's kind on its devserver.
    DevserverWindow,
}

/// The New Window route for the window `focused_label`, from the record the
/// label resolves to (`None` when it resolves to none).
///
/// A tmux window, local or a devserver's, asks tmux for a new window, which
/// only its page can do, since the page knows which of its sessions is a
/// pane of the connection. The page sends the request to the server that
/// serves it, so a devserver's tmux window reaches that devserver's tmux.
/// The connection's control window is a terminal, not a tmux window, so it
/// takes the plain routes. A local terminal opens another standalone
/// terminal and a local workspace window another window of its workspace; a
/// Terminal record carries no `workspace_path`, so the kind is the branch
/// key. Any other devserver window mints another window of its kind on its
/// devserver. A label that resolves to no record, or names no
/// watcher-opened window, opens a standalone terminal.
fn new_window_route(
    focused_label: &str,
    record: Option<&chan_server::WindowRecord>,
) -> NewWindowRoute {
    let devserver = focused_label.starts_with("lib-");
    if !devserver && !focused_label.starts_with("local::") {
        return NewWindowRoute::StandaloneTerminal;
    }
    match record {
        Some(r) if r.tmux.as_ref().is_some_and(|mark| !mark.control) => NewWindowRoute::TmuxWindow,
        Some(_) if devserver => NewWindowRoute::DevserverWindow,
        Some(r) if r.kind == chan_server::WindowKind::Terminal => {
            NewWindowRoute::StandaloneTerminal
        }
        Some(_) => NewWindowRoute::LocalWorkspaceCopy,
        None => NewWindowRoute::StandaloneTerminal,
    }
}

/// The record of the watcher-opened window `focused_label`: a local window's
/// (`local::<window_id>`) from the embedded library, a devserver window's
/// (`lib-<library_id>::<window_id>`) from the window feed, which covers
/// persisted-config devservers and gateway-rostered ones alike.
fn focused_window_record(
    state: &AppState,
    focused_label: &str,
) -> Option<chan_server::WindowRecord> {
    if focused_label.starts_with("local::") {
        state.embedded().and_then(|embedded| {
            embedded
                .assemble_window_records()
                .into_iter()
                .find(|r| crate::window_watcher::native_label(r) == focused_label)
        })
    } else if focused_label.starts_with("lib-") {
        state
            .devserver_feed
            .record_for_native_label(focused_label)
            .map(|(_, record)| record)
    } else {
        None
    }
}

/// Open a new window of the connection owning the window `label` (the
/// label-addressed core of the New Window semantics above), by the route
/// [`new_window_route`] reads from its record.
fn open_new_window_for_label(app: &tauri::AppHandle, focused_label: &str) -> Result<(), String> {
    let state = app.state::<Arc<AppState>>();
    let record = focused_window_record(&state, focused_label);
    match new_window_route(focused_label, record.as_ref()) {
        NewWindowRoute::TmuxWindow => {
            let window = app
                .get_webview_window(focused_label)
                .ok_or_else(|| format!("no webview window {focused_label}"))?;
            window
                .eval(TMUX_NEW_WINDOW_DISPATCH_JS)
                .map_err(|e| format!("asking the tmux window for a new window: {e}"))
        }
        NewWindowRoute::StandaloneTerminal => {
            spawn_terminal_window(app);
            Ok(())
        }
        NewWindowRoute::LocalWorkspaceCopy => {
            let (Some(embedded), Some(record)) = (state.embedded(), record.as_ref()) else {
                return Err("embedded local server is unavailable".to_string());
            };
            mint_workspace_window_copy(embedded, record, chan_server::WindowOrigin::Native)
                .map(|_| ())
        }
        NewWindowRoute::DevserverWindow => {
            // Minting is an HTTP round-trip to the devserver, so it runs
            // fire-and-forget: a failure surfaces as a warning, not a blocked
            // menu handler.
            let app = app.clone();
            let focused_label = focused_label.to_string();
            tauri::async_runtime::spawn(async move {
                if let Err(e) = mint_another_devserver_window(&app, &focused_label).await {
                    tracing::warn!(label = %focused_label, error = %e, "Cmd+Shift+N on a devserver window failed");
                }
            });
            Ok(())
        }
    }
}

/// Mint another window for the devserver window that owns `focused_label`
/// (a `lib-<library_id>::<window_id>` watcher window), for Cmd+Shift+N. The
/// owning conn resolves through the window feed (`record_for_native_label`),
/// which covers persisted-config devservers AND gateway-rostered ones (whose
/// synthesized ids never live in `cfg.devservers`); the matching record yields
/// the conn AND the focused window's kind + `workspace_path`. Mint the SAME
/// kind on that conn -- the watcher opens it -- mirroring the `local::`
/// New-Window behavior. A stale window whose devserver is gone falls back to
/// the picker.
async fn mint_another_devserver_window(
    app: &tauri::AppHandle,
    focused_label: &str,
) -> Result<(), String> {
    let state = app.state::<Arc<AppState>>();
    let Some((devserver_id, record)) = state.devserver_feed.record_for_native_label(focused_label)
    else {
        // Stale window for a disconnected/forgotten devserver: open a local
        // terminal, as New Window does with nothing to copy.
        spawn_terminal_window(app);
        return Ok(());
    };
    let Some(conn) = state.devservers.get(&devserver_id) else {
        spawn_terminal_window(app);
        return Ok(());
    };
    // Mirror the focused window's kind. A Terminal record carries no
    // `workspace_path`, so minting a Workspace would make a blank,
    // path-less window; branch on the kind and carry the path only for a
    // Workspace.
    let workspace_path = match record.kind {
        chan_server::WindowKind::Terminal => None,
        chan_server::WindowKind::Workspace => record.workspace_path.clone(),
    };
    devserver::mint_library_window(&conn, record.kind, workspace_path)
        .await
        .map(|_| ())
}

/// Run one bounded attempt for a process-local pending window DELETE. Both the
/// close path and the feed-reconnect driver use this owner so completion and
/// the one terminal notice cannot diverge.
pub(crate) fn spawn_pending_window_delete_attempt(
    app: tauri::AppHandle<impl tauri::Runtime>,
    state: Arc<AppState>,
    conn: devserver::DevserverConn,
    attempt: window_watcher::PendingDeleteAttempt,
) {
    tauri::async_runtime::spawn(async move {
        let result = devserver::discard_library_window(&conn, &attempt.window_id).await;
        let error = result.as_ref().err().cloned();
        if let Some(error) = &error {
            tracing::warn!(
                window = %attempt.label,
                window_name = %attempt.window_name,
                attempt = attempt.attempt,
                error = %error,
                "discarding a closed devserver window failed",
            );
        }
        let finish = state
            .pending_window_deletes
            .finish(&attempt.label, result.is_ok());
        if let Some(window_watcher::PendingDeleteFinish::Exhausted {
            window_id,
            window_name,
            attempts,
        }) = finish
        {
            let error = error.unwrap_or_else(|| "unknown error".to_string());
            emit_system_notice(
                &app,
                "warning",
                format!(
                    "Could not delete closed window \"{window_name}\" ({window_id}) after {attempts} attempts: {error}. It remains closed for this desktop session."
                ),
            );
        }
    });
}

/// Retry a pending devserver hide after a feed connection's first frame.
/// A 2xx marks it answered and stops later retries; the feed settles the
/// pending intent only when its record is hidden or absent.
pub(crate) fn spawn_pending_window_hide_post(
    state: Arc<AppState>,
    conn: devserver::DevserverConn,
    hide: window_watcher::PendingHide,
) {
    let _ = spawn_devserver_hide_with_delays(
        Arc::clone(&state.devservers),
        Arc::clone(&state.pending_window_hides),
        conn,
        hide,
        PENDING_HIDE_RETRY_DELAYS,
    );
}

/// Synchronously claim the retry slot for a pending devserver hide and spawn
/// its initial post plus bounded retry loop. Returns `None` without spawning
/// when the hide is already cancelled, answered, or settled.
fn spawn_devserver_hide_with_delays(
    devservers: Arc<devserver::DevserverConns>,
    pending_hides: Arc<window_watcher::PendingHideState>,
    conn: devserver::DevserverConn,
    hide: window_watcher::PendingHide,
    retry_delays: &'static [std::time::Duration],
) -> Option<tauri::async_runtime::JoinHandle<()>> {
    let slot = pending_hides.begin_retry(&hide.label)?;
    Some(tauri::async_runtime::spawn(run_devserver_hide_with_delays(
        devservers,
        pending_hides,
        conn,
        hide,
        slot,
        retry_delays,
    )))
}

async fn run_devserver_hide_with_delays(
    devservers: Arc<devserver::DevserverConns>,
    pending_hides: Arc<window_watcher::PendingHideState>,
    conn: devserver::DevserverConn,
    hide: window_watcher::PendingHide,
    (devserver_id, retry_gen): (String, u64),
    retry_delays: &'static [std::time::Duration],
) {
    if !pending_hides.is_active_retry(&hide.label, retry_gen) {
        return;
    }
    if post_devserver_window_visibility(
        &conn,
        &hide.window_id,
        &hide.label,
        true,
        &pending_hides,
        Some(retry_gen),
    )
    .await
    {
        return;
    }
    retry_pending_window_hide(
        devservers,
        pending_hides,
        devserver_id,
        hide,
        retry_gen,
        retry_delays,
    )
    .await;
}

/// Discard a devserver window matched by the BARE `window_id` (what
/// `cs window rm` sends) instead of the composite native label -- the cross-host
/// path where a local terminal removes a connected devserver's window, whose
/// registry row lives remote-side and so cannot be reached by the embedded
/// host's own `discard_window`. Resolves the owning conn through the window
/// feed (`record_for_window_id`), covering rostered gateway devservers like
/// the label-matched sibling. Returns whether a connected devserver owned the
/// id (and its row was DELETEd there). The local `--force` guard does not apply
/// on this path: the embedded host cannot see the devserver's terminals, so a
/// devserver window is best managed from one of its own terminals (which routes
/// `cs window rm` to the guarded devserver-side path).
async fn discard_devserver_window_by_id(
    app: &tauri::AppHandle,
    window_id: &str,
) -> Result<bool, String> {
    let state = app.state::<Arc<AppState>>();
    let Some((devserver_id, _)) = state.devserver_feed.record_for_window_id(window_id) else {
        return Ok(false);
    };
    let Some(conn) = state.devservers.get(&devserver_id) else {
        return Ok(false);
    };
    devserver::discard_library_window(&conn, window_id).await?;
    Ok(true)
}

enum ShutdownAction {
    Exit(i32),
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    Restart,
    /// Windows: hand the downloaded, verified installer bytes to
    /// `tauri-plugin-updater` after the drain. The plugin launches the NSIS
    /// installer (passive, `/R`) and exits this process; the installer
    /// relaunches the app.
    #[cfg(windows)]
    InstallUpdate {
        update: Box<tauri_plugin_updater::Update>,
        bytes: Vec<u8>,
    },
}

/// Open one standalone terminal when the boot opens no window. Every window
/// is a library record, so the test is whether any persisted native record
/// is shown and served (its tenant's token is set) once the on workspaces
/// were re-served and the first-open rule ran; a workspace that failed to
/// re-serve leaves its windows unserved, so they count as not opening.
async fn ensure_boot_window(state: Arc<AppState>) -> Result<(), String> {
    let Some(embedded) = state.embedded() else {
        return Ok(());
    };
    let opens = embedded
        .local_window_records()
        .iter()
        .any(|r| r.persisted && r.origin.is_native() && !r.hidden && !r.token.is_empty());
    if opens {
        return Ok(());
    }
    tracing::info!("the boot restored no window; opening a standalone terminal");
    serve::spawn_local_terminal_window(state).await.map(|_| ())
}

/// The overlay's on rows, which the boot restore re-serves, placed in the
/// pending set before the restore starts.
fn queue_boot_restore(state: &AppState) -> Vec<String> {
    let enabled: Vec<String> = state
        .embedded()
        .and_then(|embedded| embedded.workspace_overlay())
        .map(|overlay| overlay.on_paths())
        .unwrap_or_default();
    tracing::info!(
        restoring = enabled.len(),
        paths = ?enabled,
        "restoring the on workspaces from the overlay"
    );
    *state.restore_pending.lock().unwrap() = enabled.clone();
    enabled
}

/// Match the devserver's `STARTUP_RESTORE_CONCURRENCY` of four in-flight
/// startup opens while keeping each workspace inside the mount bound.
const BOOT_RESTORE_CONCURRENCY: usize = 4;

/// Re-serve the on rows queued at boot, admitting each only while its overlay
/// row is still on. A failed mount surfaces a warning notice and leaves its
/// row off at the next clean quit.
async fn restore_on_workspaces<R: tauri::Runtime>(
    handle: tauri::AppHandle<R>,
    state: Arc<AppState>,
    enabled: Vec<String>,
) {
    use futures::{stream::FuturesUnordered, StreamExt};

    let mut queued = enabled.into_iter();
    let mut running = FuturesUnordered::new();
    loop {
        while running.len() < BOOT_RESTORE_CONCURRENCY {
            let Some(key) = queued.next() else {
                break;
            };
            // Re-read the overlay at admission: a queued row may have been
            // turned off or forgotten while other attempts were running.
            let still_on = state
                .embedded()
                .and_then(|embedded| embedded.workspace_overlay())
                .is_some_and(|overlay| overlay.on_paths().contains(&key));
            if !still_on {
                state
                    .restore_pending
                    .lock()
                    .unwrap()
                    .retain(|pending| pending != &key);
                tracing::info!(key = %key, "not restoring a workspace turned off during the restore");
                continue;
            }
            let handle = handle.clone();
            let state = Arc::clone(&state);
            running.push(async move {
                // Boot restores persisted windows only. A workspace whose
                // windows were all closed has no record, so it stays windowless.
                // The watcher keeps hidden records hidden.
                let restored = serve::start(
                    handle.clone(),
                    Arc::clone(&state),
                    key.clone(),
                    serve::WorkspaceOpenMode::RestoreOnly,
                )
                .await;
                // A snapshot finds the row pending until its mount publishes
                // or fails, then finds the mounted row or leaves it off.
                state
                    .restore_pending
                    .lock()
                    .unwrap()
                    .retain(|pending| pending != &key);
                if let Err(e) = restored {
                    tracing::warn!(key = %key, error = %e, "restoring enabled workspace failed");
                    emit_system_notice(
                        &handle,
                        "warning",
                        format!("Could not re-open workspace {key}: {e}"),
                    );
                }
            });
        }
        if running.next().await.is_none() {
            break;
        }
    }
}

/// Whether the embedded library holds a shown record the window watcher has
/// not opened yet (`window_watcher::awaiting_native_window`).
fn window_on_its_way(app: &tauri::AppHandle) -> bool {
    let state = app.state::<Arc<AppState>>();
    let Some(records) = state
        .embedded()
        .map(|embedded| embedded.assemble_window_records())
    else {
        return false;
    };
    let open: std::collections::HashSet<String> = app.webview_windows().into_keys().collect();
    let buried = state
        .devserver_feed
        .buried
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    window_watcher::awaiting_native_window(&records, &open, &buried)
}

/// After an exit held back for a window on its way: give it time to open,
/// then run the normal shutdown when the process still shows nothing, so a
/// window that never opened does not leave a process with no window.
fn schedule_exit_when_nothing_opened(app: tauri::AppHandle) {
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        let open = app
            .webview_windows()
            .into_keys()
            .filter(|l| serve::is_workspace_webview_label(l))
            .count();
        if open == 0 {
            let _ = begin_normal_shutdown(app.clone(), ShutdownAction::Exit(0));
        }
    });
}

/// Start the one normal-exit drain. Snapshot the mounted overlay before any
/// tenant is removed, await every embedded tenant, then perform the process
/// action. Synchronous Tauri hooks call this and return; the async task owns the
/// remaining state. A second request while a drain is in flight is refused and
/// handed back, so a caller holding something valuable (the Windows staged
/// installer) can keep it rather than lose it silently.
fn begin_normal_shutdown(
    app: tauri::AppHandle,
    action: ShutdownAction,
) -> Result<(), ShutdownAction> {
    use std::sync::atomic::Ordering;

    let state = Arc::clone(&app.state::<Arc<AppState>>());
    if state.shutdown_started.swap(true, Ordering::SeqCst) {
        tracing::warn!("shutdown already in progress; a second shutdown request was not applied");
        return Err(action);
    }
    state.quit_confirmed.store(true, Ordering::SeqCst);
    snapshot_workspaces(&state);
    tauri::async_runtime::spawn(async move {
        serve::stop_all(&state).await;
        match action {
            ShutdownAction::Exit(code) => app.exit(code),
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            ShutdownAction::Restart => {
                single_instance::release_endpoint(&state);
                relaunch(app)
            }
            #[cfg(windows)]
            ShutdownAction::InstallUpdate { update, bytes } => {
                tracing::info!(
                    "handing the verified installer to the updater; it runs passively and relaunches \
                     chan-desktop. If nothing relaunches, the staged installer is under %TEMP% in \
                     the updater's Chan-<version> directory; run it by hand"
                );
                if let Err(e) = update.install(bytes) {
                    // The tenants are already drained, so the current version
                    // is relaunched rather than left half-stopped.
                    tracing::error!(
                        error = %e,
                        "installing the downloaded update failed; relaunching the current version"
                    );
                    single_instance::release_endpoint(&state);
                    app.restart();
                }
                // On success the plugin has already exited the process.
                app.exit(0);
            }
        }
    });
    Ok(())
}

/// Quit, asking first while ANY SPA window is alive -- visible or
/// buried (a buried window is a live hidden webview, so one
/// `webview_windows()` scan covers both): quitting silently kills
/// standalone-terminal shells and stops local workspaces. A bare
/// launcher (or About) quits without ceremony.
///
/// The confirmation lives HERE, before any exit is requested, because
/// the macOS predefined Quit item exits through a flow
/// `RunEvent::ExitRequested` + `prevent_exit` cannot reliably stop, so a
/// confirmation hooked there never shows. The custom chan-quit menu item
/// (Cmd/Ctrl+Q) routes here on every platform; on Quit the
/// `quit_confirmed` flag lets the resulting `ExitRequested` pass.
fn request_quit(app: &tauri::AppHandle) {
    use std::sync::atomic::Ordering;
    let state = Arc::clone(&app.state::<Arc<AppState>>());
    let open = app
        .webview_windows()
        .into_keys()
        .filter(|l| serve::is_workspace_webview_label(l))
        .count();
    if open == 0 {
        let _ = begin_normal_shutdown(app.clone(), ShutdownAction::Exit(0));
        return;
    }
    // One dialog at a time: a second Cmd+Q while the ask is up must
    // not stack another.
    if state.quit_prompt_open.swap(true, Ordering::SeqCst) {
        return;
    }
    let hidden = state.buried_windows.lock().unwrap().len();
    let message = if hidden > 0 {
        format!(
            "Chan has {open} window(s) ({hidden} hidden). Quitting stops their terminals and local workspaces; remote servers keep running."
        )
    } else {
        format!(
            "Chan has {open} window(s) open. Quitting stops their terminals and local workspaces; remote servers keep running."
        )
    };
    let app_for_reply = app.clone();
    native_dialog::confirm(app, "Quit Chan?", &message, "Quit", "Cancel", move |quit| {
        state.quit_prompt_open.store(false, Ordering::SeqCst);
        if quit {
            let _ = begin_normal_shutdown(app_for_reply, ShutdownAction::Exit(0));
        }
    });
}

/// Eval a `chan:command` dispatch on `window`'s webview -- the same
/// CustomEvent bridge the SPA's own key chords ride, so a native menu
/// row and its in-app twin cannot drift.
fn eval_chan_command(window: &tauri::WebviewWindow, command: &str) {
    let js = format!(
        "window.dispatchEvent(new CustomEvent('chan:command', {{detail: {{name: {}}}}}));",
        serde_json::to_string(command).unwrap_or_else(|_| "\"\"".into())
    );
    let _ = window.eval(&js);
}

/// Eval a `chan:command` dispatch on the currently-focused workspace
/// webview. macOS-only: the global menubar's items defer to chan's
/// per-workspace behavior by focus; off-mac a window wears a menubar only
/// while its launcher shows, and SPA windows route their chords through
/// KEY_BRIDGE_JS instead. No-op when the focused window isn't a workspace.
#[cfg(target_os = "macos")]
fn dispatch_to_focused_workspace(app: &tauri::AppHandle, command: &str) {
    let Some(w) = app
        .webview_windows()
        .into_values()
        .find(|w| serve::is_workspace_webview_label(w.label()) && w.is_focused().unwrap_or(false))
    else {
        return;
    };
    eval_chan_command(&w, command);
}

/// Route File ▸ New Terminal (Cmd+T) by the focused window's kind:
/// macOS-only, where the single global menubar serves every window (the
/// off-mac shapes carry per-window items that need no focus routing).
///
/// - A watcher-opened SPA window (`local::*` / `lib-*`) gets
///   `app.terminal.toggle` dispatched. The SPA decides
///   what that means: a workspace window toggles a pane terminal (its
///   existing behaviour); a terminal window adds a terminal tab.
/// - Anything else (the About window, or no focused window at all) opens
///   a fresh standalone terminal window.
///
/// A window showing its launcher hides it first, so the terminal opens in
/// sight rather than on the page behind the launcher.
///
/// WKWebView offers a Command chord to the page before the menubar, so in a
/// focused SPA window the KEY_BRIDGE_JS `KeyT` -> `app.terminal.toggle` case
/// claims Cmd+T first; this routing reproduces the same dispatch for a click
/// on the item.
#[cfg(target_os = "macos")]
fn handle_new_terminal(app: &tauri::AppHandle) {
    let focused_spa = app
        .webview_windows()
        .into_values()
        .find(|w| serve::is_workspace_webview_label(w.label()) && w.is_focused().unwrap_or(false));
    if let Some(window) = focused_spa {
        if launcher_panel::panel_is_visible(window.label()) {
            launcher_panel::hide(app, window.label());
        }
        dispatch_to_focused_workspace(app, "app.terminal.toggle");
    } else {
        spawn_terminal_window(app);
    }
}

/// Route File ▸ Close Window by the focused window's kind, mirroring
/// `handle_new_terminal`. macOS binds Cmd+W; Linux/Windows bind Ctrl+Alt+W
/// (plain Ctrl+W stays a terminal readline chord there, and Ctrl+Shift+W
/// is tab close).
///
/// - A focused watcher-opened workspace webview (`local::*` / `lib-*`):
///   on macOS the menu shares Cmd+W with tab-close, so it dispatches
///   `app.tab.close` (the active tab, not the window). Off-mac the menu
///   chord is the registry's window-close (Ctrl+Alt+W; tab-close is
///   Ctrl+Shift+W there), so it dispatches `app.window.close`, the same
///   CustomEvent the KEY_BRIDGE_JS alt KeyW case fires.
/// - Any other focused window (the About window) is closed natively.
///
/// A window showing its launcher hides the launcher instead: the chord
/// closes what is in front, and the page behind it is not in sight. A title
/// bar menu and the launcher's chord name their window (`invoked_for`); a
/// menubar acts on the focused window.
fn handle_close_window(app: &tauri::AppHandle, invoked_for: Option<&str>) {
    let focused = app
        .webview_windows()
        .into_iter()
        .find(|(_, w)| w.is_focused().unwrap_or(false))
        .map(|(label, _)| label);
    let Some(window) = menu_window(invoked_for, focused.as_deref())
        .and_then(|label| app.get_webview_window(label))
    else {
        return;
    };
    if launcher_panel::panel_is_visible(window.label()) {
        launcher_panel::hide(app, window.label());
        return;
    }
    close_spa_or_native_window(app, window);
}

/// Close `window` by its kind: control terminals route through
/// `request_close_window` (reap the control row/tenant, disconnect only
/// if it still owns a live devserver connection); SPA webviews get the
/// close command dispatched, except on the connecting screen, where the
/// window closes as its close button does, on the page read here;
/// anything else (the About window) closes natively.
fn close_spa_or_native_window(app: &tauri::AppHandle, window: tauri::WebviewWindow) {
    if window.label().starts_with("control-terminal-") {
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            let _ = request_close_window(app, window).await;
        });
        return;
    }
    if serve::is_workspace_webview_label(window.label()) {
        // A window still on its connecting page has no tabs to close. The
        // chord closes the window as its close button does, which hides it
        // and keeps its record: a bare destroy leaves the record shown, and
        // the watcher opens the window again. The close is handed the page
        // read here and does not read it again, so a navigation to the live
        // page before the close runs does not discard the record.
        let page = serve::read_page(app, window.label());
        if page == serve::PageReading::Connecting {
            crate::native_close::request_without_page(app, window.label(), page);
            return;
        }
        // macOS Cmd+W is tab-close; off-mac Ctrl+Alt+W is window-close (its
        // tab-close is Ctrl+Shift+W, dispatched from the bridge).
        if cfg!(target_os = "macos") {
            eval_chan_command(&window, "app.tab.close");
        } else {
            eval_chan_command(&window, "app.window.close");
        }
    } else {
        let _ = window.close();
    }
}

/// Open a standalone terminal-only window. Mounting the
/// embedded tenant is async (`EmbeddedServer::open_terminal`), so this
/// hands off to the Tauri async runtime; a failure surfaces as a system
/// notice rather than blocking the menu-event / IPC thread. Mirrors how
/// the IPC commands drive `serve::start`.
fn spawn_terminal_window(app: &tauri::AppHandle) {
    spawn_terminal_window_from_launch(app, None);
}

fn spawn_terminal_window_from_launch(app: &tauri::AppHandle, startup_id: Option<&str>) {
    // A default-terminal launch has no library window registry to mint into:
    // its New Window is a sibling process.
    if let Some(mode) = app.try_state::<Arc<terminal_mode::TerminalMode>>() {
        terminal_mode::spawn_sibling(&mode);
        return;
    }
    let app_for_task = app.clone();
    let state = Arc::clone(&app.state::<Arc<AppState>>());
    let startup_id = startup_id.map(str::to_owned);
    tauri::async_runtime::spawn(async move {
        match serve::spawn_local_terminal_window(Arc::clone(&state)).await {
            Ok(id) => {
                let label = serve::resolve_window_label(&app_for_task, &id);
                raise_new_terminal_window(app_for_task, state, label, startup_id);
            }
            Err(e) => {
                tracing::warn!(error = %e, "opening standalone terminal window failed");
                emit_system_notice(
                    &app_for_task,
                    "error",
                    format!("Could not open terminal: {e}"),
                );
            }
        }
    });
}

/// A launch asks for focus only on its newly minted window. The watcher owns
/// its build, so wait for the native window without holding the handoff reply.
fn raise_new_terminal_window(
    app: tauri::AppHandle,
    state: Arc<AppState>,
    label: String,
    startup_id: Option<String>,
) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    tauri::async_runtime::spawn(async move {
        let Some(embedded) = state.embedded() else {
            return;
        };
        let change = embedded.library_change_notify();
        let ready = raise::wait_for_requested_window(&change, deadline, || {
            if !requested_terminal_is_shown(&state, &label) {
                raise::WindowReady::Cancelled
            } else if app.get_webview_window(&label).is_some() {
                raise::WindowReady::Ready
            } else {
                raise::WindowReady::Waiting
            }
        })
        .await;
        if !ready {
            tracing::debug!(
                %label,
                deadline_expired = tokio::time::Instant::now() >= deadline,
                reason = "window was not ready before the request ended",
                "requested terminal raise wait stopped",
            );
            return;
        }
        let dispatch = app.clone();
        let scheduled = dispatch.run_on_main_thread(move || {
            // A queued callback can outlive both the request and its window.
            if tokio::time::Instant::now() >= deadline
                || !requested_terminal_is_shown(&state, &label)
            {
                if tracing::enabled!(tracing::Level::DEBUG) {
                    let record = state.embedded().and_then(|embedded| {
                        embedded
                            .local_window_records()
                            .into_iter()
                            .find(|record| window_watcher::native_label(record) == label)
                    });
                    // Snapshot fields separately so tracing cannot retain a guard
                    // while another field takes the same lock.
                    let deadline_expired = tokio::time::Instant::now() >= deadline;
                    let shutdown_started = state
                        .shutdown_started
                        .load(std::sync::atomic::Ordering::SeqCst);
                    let hide_pending = state.silent_hides.lock().unwrap().contains(&label);
                    let put_away = last_window::put_away(&state);
                    let buried = state
                        .local_watcher_view()
                        .is_some_and(|view| view.is_buried(&label));
                    let record_present = record.is_some();
                    let record_hidden = record.as_ref().map(|record| record.hidden);
                    let shown = record
                        .as_ref()
                        .is_some_and(|record| window_watcher::should_show(record, &put_away));
                    tracing::debug!(
                        %label,
                        deadline_expired,
                        shutdown_started,
                        buried,
                        hide_pending,
                        record_present,
                        ?record_hidden,
                        shown,
                        reason = "request expired or window no longer shown",
                        "requested terminal raise callback refused",
                    );
                }
                return;
            }
            if let Some(window) = app.get_webview_window(&label) {
                if let Err(error) = raise::raise_window_from_launch(&window, startup_id.as_deref())
                {
                    tracing::warn!(%label, %error, "raising the requested terminal failed");
                }
            }
        });
        if let Err(error) = scheduled {
            tracing::warn!(%error, "scheduling the requested terminal raise failed");
        }
    });
}

fn requested_terminal_is_shown(state: &AppState, label: &str) -> bool {
    if state
        .shutdown_started
        .load(std::sync::atomic::Ordering::SeqCst)
        || state
            .local_watcher_view()
            .is_some_and(|view| view.is_buried(label))
    {
        return false;
    }
    let Some(embedded) = state.embedded() else {
        return false;
    };
    let put_away = last_window::put_away(state);
    embedded.local_window_records().iter().any(|record| {
        window_watcher::native_label(record) == label
            && window_watcher::should_show(record, &put_away)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bounded region of a source-slice pin: from the end of `start` to
    /// the beginning of `end`, with both bounds asserted to occur exactly
    /// once in `src`, so a pin can neither bind a sibling's needle nor
    /// survive a reordering by silently widening. Bound needles must keep
    /// their text out of this module's string literals: a line-start
    /// definition form (leading `\n`) can never match a literal, because a
    /// literal spells the newline as a two-character escape, and a mid-line
    /// needle gets the same property from `concat!`-split parts. A mid-line
    /// needle also names what only its production line holds, such as a
    /// call's argument, because this module's tests build mock apps with the
    /// production builder's own methods.
    fn source_region<'a>(src: &'a str, start: &str, end: &str) -> &'a str {
        for bound in [start, end] {
            assert_eq!(
                src.matches(bound).count(),
                1,
                "pin bound {bound:?} must occur exactly once in the sliced source"
            );
        }
        let (_, after) = src.split_once(start).expect("the start bound is present");
        let stop = after
            .find(end)
            .unwrap_or_else(|| panic!("pin end bound {end:?} must follow start bound {start:?}"));
        &after[..stop]
    }

    /// The launcher menubar's four menus, in order, each under a stable id of
    /// its own, which a window tab bar pops a menu up by.
    #[test]
    fn the_launcher_menus_have_stable_distinct_ids() {
        assert_eq!(
            LauncherMenu::ALL.map(LauncherMenu::label),
            ["File", "Edit", "View", "Window"]
        );
        let ids: std::collections::HashSet<&str> = LauncherMenu::ALL
            .into_iter()
            .map(LauncherMenu::id)
            .collect();
        assert_eq!(
            ids.len(),
            LauncherMenu::ALL.len(),
            "no two menus share an id"
        );
        // The id the Window menu's dynamic tail is found by.
        assert_eq!(LauncherMenu::Window.id(), "chan-window-submenu");
    }

    /// One definition: the menubar is assembled from the per-menu builder,
    /// each submenu carries its menu's id and label, and every menu event,
    /// a popped-up menu's as much as the menubar's, runs the item it names.
    #[test]
    fn the_launcher_menubar_and_its_popups_share_one_definition() {
        let src = include_str!("main.rs");
        let (production, _) = src
            .split_once("\n#[cfg(test)]\nmod tests {")
            .expect("the test module separates the production code");
        let build = source_region(
            production,
            "\nfn build_launcher_menu(",
            "\npub(crate) fn launcher_submenu(",
        );
        assert!(build.contains("for which in LauncherMenu::ALL {"));
        assert!(build.contains("menu = menu.item(&launcher_submenu(app, which)?);"));
        let submenu = source_region(
            production,
            "\npub(crate) fn launcher_submenu(",
            "\n/// The live Window submenu(s) the dynamic tail is stamped onto.",
        );
        assert!(submenu.contains("SubmenuBuilder::with_id(app, which.id(), which.label())"));
        assert!(
            production.contains("const LINUX_WINDOW_SUBMENU_ID: &str = LauncherMenu::Window.id();")
        );
        let handler = source_region(
            production,
            "\nfn handle_menu_event(",
            "\npub(crate) fn run_menu_item(",
        );
        assert!(handler.contains("let host = take_menu_popup_host();"));
        assert!(handler.contains("run_menu_item(app, event.id().as_ref(), host.as_deref());"));
        // The items that act on one window take the window their route
        // names, and only then the focused one.
        let item = source_region(
            production,
            "\npub(crate) fn run_menu_item(",
            "\n/// Window-menu item id namespace for buried-window entries",
        );
        assert!(item.contains("launcher_panel::toggle_for_menu(app, invoked_for);"));
        assert!(item.contains("handle_close_window(app, invoked_for);"));
        let close = source_region(
            production,
            "\nfn handle_close_window(",
            "\n/// Close `window` by its kind",
        );
        let target = close
            .find("menu_window(invoked_for, focused.as_deref())")
            .expect("Close Window picks its window through menu_window");
        let hide = close
            .find("launcher_panel::hide(app, window.label());")
            .expect("and hides that window's launcher");
        assert!(target < hide);
    }

    /// A Window submenu as muda keeps it on macOS, beside the native menu it
    /// drives. muda inserts and removes an item at the index the item has in
    /// muda's own list (`insertItem:atIndex:`, `removeItemAtIndex:`) and
    /// appends with `addItem:`, while AppKit adds items of its own to the same
    /// native menu once the submenu is the app's windows menu.
    #[derive(Default)]
    struct ModelWindowMenu {
        /// muda's item ids.
        items: std::cell::RefCell<Vec<String>>,
        native: std::cell::RefCell<Vec<NativeMenuItem>>,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum NativeMenuItem {
        Muda {
            id: String,
            text: String,
        },
        AppKit(String),
        /// AppKit's window list, its separator included.
        WindowList(String),
    }

    impl ModelWindowMenu {
        fn with_items(items: &[&str]) -> Self {
            let menu = Self::default();
            for id in items {
                menu.items.borrow_mut().push(id.to_string());
                menu.native.borrow_mut().push(NativeMenuItem::Muda {
                    id: id.to_string(),
                    text: id.to_string(),
                });
            }
            menu
        }

        /// The macOS Window submenu as `install_app_menu` leaves it.
        fn macos() -> Self {
            Self::with_items(&[
                "app-new-window",
                OPEN_IN_BROWSER_MENU_ID,
                "separator",
                "minimize",
                "zoom",
                "separator-after-zoom",
            ])
        }

        /// AppKit (re)lists `windows` at the bottom, separated from the
        /// items above, as its windows menu keeps them.
        fn appkit_lists(&self, windows: &[&str]) {
            let mut native = self.native.borrow_mut();
            native.retain(|item| !matches!(item, NativeMenuItem::WindowList(_)));
            native.push(NativeMenuItem::WindowList("separator".into()));
            for window in windows {
                native.push(NativeMenuItem::WindowList(window.to_string()));
            }
        }

        /// AppKit adds `items` after the muda item `after`.
        fn appkit_inserts_after(&self, after: &str, items: &[&str]) {
            let mut native = self.native.borrow_mut();
            let at = native
                .iter()
                .position(|item| matches!(item, NativeMenuItem::Muda { id, .. } if id == after))
                .expect("the anchor item is in the menu")
                + 1;
            for (offset, item) in items.iter().enumerate() {
                native.insert(at + offset, NativeMenuItem::AppKit(item.to_string()));
            }
        }

        /// The muda items the native menu shows, in order.
        fn shown(&self) -> Vec<(String, String)> {
            self.native
                .borrow()
                .iter()
                .filter_map(|item| match item {
                    NativeMenuItem::Muda { id, text } => Some((id.clone(), text.clone())),
                    NativeMenuItem::AppKit(_) | NativeMenuItem::WindowList(_) => None,
                })
                .collect()
        }

        fn appkit_items(&self) -> Vec<String> {
            self.native
                .borrow()
                .iter()
                .filter_map(|item| match item {
                    NativeMenuItem::AppKit(text) | NativeMenuItem::WindowList(text) => {
                        Some(text.clone())
                    }
                    NativeMenuItem::Muda { .. } => None,
                })
                .collect()
        }

        /// The native menu shows muda's items and nothing muda forgot,
        /// holds `tail` once, and keeps every AppKit item.
        fn assert_holds(&self, tail: &[WindowMenuEntry], appkit: &[&str]) {
            let shown = self.shown();
            let ids: Vec<String> = shown.iter().map(|(id, _)| id.clone()).collect();
            assert_eq!(ids, *self.items.borrow(), "the native menu is muda's list");
            let stamped: Vec<(String, String)> = shown
                .into_iter()
                .filter(|(id, _)| is_window_menu_tail_id(id))
                .collect();
            let want: Vec<(String, String)> = tail
                .iter()
                .map(|entry| (entry.id.clone(), entry.text.clone()))
                .collect();
            assert_eq!(stamped, want, "the latest tail, once");
            assert_eq!(self.appkit_items(), appkit, "AppKit's items stay");
        }
    }

    impl WindowMenuSurface for ModelWindowMenu {
        fn item_ids(&self) -> Vec<String> {
            self.items.borrow().clone()
        }

        fn remove_at(&self, position: usize) {
            self.items.borrow_mut().remove(position);
            let mut native = self.native.borrow_mut();
            if position < native.len() {
                native.remove(position);
            }
        }

        fn insert(&self, entry: &WindowMenuEntry, position: Option<usize>) -> bool {
            let item = NativeMenuItem::Muda {
                id: entry.id.clone(),
                text: entry.text.clone(),
            };
            let mut items = self.items.borrow_mut();
            let mut native = self.native.borrow_mut();
            match position {
                Some(position) => {
                    items.insert(position, entry.id.clone());
                    native.insert(position, item);
                }
                None => {
                    items.push(entry.id.clone());
                    native.push(item);
                }
            }
            true
        }
    }

    fn menu_rows(rows: &[(&str, &str)]) -> Vec<(String, String)> {
        rows.iter()
            .map(|(label, title)| (label.to_string(), title.to_string()))
            .collect()
    }

    /// Window A is minimized and window B closed, so B's destroy rebuilds
    /// the menu while AppKit reports A as not visible, as it reports every
    /// window of a hidden app. A stays open: only the windows the desktop
    /// hid itself leave the open section, a buried one whose webview lives
    /// on hidden among them.
    #[test]
    fn the_open_windows_are_the_native_windows_the_desktop_has_not_hidden() {
        let record = |library_id: &str, window_id: &str, hidden: bool| chan_server::WindowRecord {
            window_id: window_id.into(),
            library_id: library_id.into(),
            kind: chan_server::WindowKind::Workspace,
            title: "sdme".into(),
            ordinal: 1,
            label: String::new(),
            workspace_path: None,
            prefix: "/sdme".into(),
            token: "test-token".into(),
            persisted: true,
            connected: true,
            holders: None,
            active_transfer: false,
            control: false,
            tmux: None,
            hidden,
            origin: chan_server::WindowOrigin::Native,
            start_terminal: false,
            native_terminal: None,
        };
        // A is minimized, B closed, C shown, D buried with its webview alive
        // (a devserver window hidden mid-transfer), E hidden in an earlier
        // session, and F's title cannot be read.
        let records = [
            record("lib-a", "w-a", false),
            record("lib-a", "w-b", false),
            record("lib-a", "w-c", false),
            record("lib-a", "w-d", false),
            record("lib-a", "w-e", true),
            record("lib-a", "w-f", false),
        ];
        let hidden = menu_rows(&[("lib-a::w-d", "sdme Window 4"), ("lib-a::w-e", "sdme")]);
        // The native windows, with whether the OS reports each as visible.
        let native = [
            ("lib-a::w-a", Ok("sdme Window 1"), false),
            ("lib-a::w-c", Ok("sdme Window 3"), true),
            ("lib-a::w-d", Ok("sdme Window 4"), false),
            ("lib-a::w-f", Err(()), true),
        ];
        let open = open_window_rows(
            &records,
            &hidden,
            |label| {
                native
                    .iter()
                    .find(|(native, _, _)| *native == label)
                    .map(|(_, title, _)| {
                        title
                            .map(str::to_string)
                            .map_err(|()| tauri::Error::WindowNotFound)
                    })
            },
            |record| record_menu_title(record, Some("sdme")),
        );
        assert_eq!(
            open,
            menu_rows(&[
                ("lib-a::w-a", "sdme Window 1"),
                ("lib-a::w-c", "sdme Window 3"),
                // The title it cannot read is composed from the record.
                ("lib-a::w-f", "\u{2191}\u{FE0E} sdme Window 1"),
            ]),
            "every native window but the hidden ones, the OS's invisible one included",
        );
        assert!(
            native
                .iter()
                .any(|(label, _, visible)| !visible && open.iter().any(|(open, _)| open == label)),
            "the open section holds a window the OS reports as not visible",
        );
    }

    /// A Window-menu row with no live title reads what the titlebar would:
    /// the machine through the one composer for a local record and for a
    /// devserver's with a live connection, else the library's own title,
    /// which a devserver's control row keeps too. The record's `title` from
    /// another release never shows on its own.
    #[test]
    fn a_record_menu_title_names_the_machine_when_it_can() {
        let record = |library_id: &str, kind, path: Option<&str>| chan_server::WindowRecord {
            window_id: "w-1".into(),
            library_id: library_id.into(),
            kind,
            title: "\u{2302} /home/u/chan Window 1".into(),
            ordinal: 1,
            label: "notes".into(),
            workspace_path: path.map(str::to_string),
            prefix: "/chan".into(),
            token: "test-token".into(),
            persisted: true,
            connected: false,
            holders: None,
            active_transfer: false,
            control: false,
            tmux: None,
            hidden: true,
            origin: chan_server::WindowOrigin::Native,
            start_terminal: false,
            native_terminal: None,
        };
        let workspace = chan_server::WindowKind::Workspace;
        let local = record("local", workspace, Some("/home/u/chan"));
        assert_eq!(
            record_menu_title(&local, None),
            "\u{2193}\u{FE0E} local / chan Window 1 [notes]"
        );
        let remote = record("lib-a", workspace, Some("/home/u/chan"));
        assert_eq!(
            record_menu_title(&remote, Some("geekom")),
            "\u{2191}\u{FE0E} geekom / chan Window 1 [notes]"
        );
        assert_eq!(record_menu_title(&remote, None), "chan Window 1 [notes]");
        let mut control = record("lib-a", chan_server::WindowKind::Terminal, None);
        control.control = true;
        control.label = String::new();
        control.title = "Control Terminal".into();
        assert_eq!(
            record_menu_title(&control, Some("geekom")),
            "Control Terminal"
        );
    }

    #[test]
    fn the_window_menu_tail_lists_open_then_hidden_windows() {
        let open = menu_rows(&[("local::w-1", "chan Window 1")]);
        let hidden = menu_rows(&[
            ("control-terminal-a", "Control Terminal"),
            ("lib-b::w-2", "sdme Window 1"),
        ]);
        let entry = |id: &str, text: &str, enabled: bool| WindowMenuEntry {
            id: id.to_string(),
            text: text.to_string(),
            enabled,
        };
        assert_eq!(
            window_menu_tail(open.clone(), hidden.clone(), false),
            vec![
                entry("open-header", "Open Windows (1)", false),
                entry("open:local::w-1", "chan Window 1", true),
                entry(
                    "buried-header",
                    "Hidden Windows (2, kept warm in memory)",
                    false
                ),
                entry("buried:control-terminal-a", "Control Terminal", true),
                entry("buried:lib-b::w-2", "sdme Window 1", true),
            ]
        );
        let private = window_menu_tail(open, hidden, true);
        assert!(private
            .iter()
            .filter(|entry| entry.enabled)
            .all(|entry| entry.text == "Chan (privacy mode)"));
        assert_eq!(private[0].text, "Open Windows (1)");
        assert!(window_menu_tail(Vec::new(), Vec::new(), false).is_empty());
        assert_eq!(
            window_menu_tail(Vec::new(), menu_rows(&[("local::w-3", "x")]), false)[0].id,
            "buried-header"
        );
    }

    /// The Window menu as privacy mode goes on and off: AppKit lists the
    /// windows at the bottom of its windows menu and rebuilds stamp the tail
    /// around it. Each rebuild leaves the latest tail alone, with the titles
    /// it was stamped with, and every AppKit item.
    #[test]
    fn a_rebuild_replaces_the_window_menu_tail_beside_appkits_window_list() {
        let menu = ModelWindowMenu::macos();
        let windows = ["geekom / chan Window 1", "chan Window 1"];
        let mut appkit = vec!["separator"];
        appkit.extend(windows);
        menu.appkit_lists(&windows);
        let open = menu_rows(&[
            ("lib-a::w-1", "geekom / chan Window 1"),
            ("local::w-2", "chan Window 1"),
        ]);
        let hidden = menu_rows(&[
            ("control-terminal-a", "Control Terminal - lima"),
            ("control-terminal-b", "Control Terminal"),
            ("lib-b::w-3", "sdme Window 1"),
        ]);
        let private = window_menu_tail(open.clone(), hidden.clone(), true);
        for _ in 0..2 {
            restamp_window_menu(&menu, &private);
            menu.assert_holds(&private, &appkit);
        }
        let public = window_menu_tail(open, hidden, false);
        for _ in 0..2 {
            restamp_window_menu(&menu, &public);
            menu.assert_holds(&public, &appkit);
            menu.appkit_lists(&windows);
        }
        assert!(menu
            .shown()
            .iter()
            .all(|(_, text)| text != "Chan (privacy mode)"));
    }

    /// The Open in Browser item's id is spelled once, in its constant: the
    /// menus are built with it, the dynamic tail is anchored on it and the
    /// handler matches it, so a rename cannot leave the item without its
    /// action.
    #[test]
    fn the_open_in_browser_item_id_is_spelled_once() {
        const MAIN_RS: &str = include_str!("main.rs");
        let boundary = "\n#[cfg(test)]\nmod tests {";
        let production = &MAIN_RS[..MAIN_RS.find(boundary).expect("the boundary is present")];
        assert_eq!(
            production
                .matches(&format!("\"{OPEN_IN_BROWSER_MENU_ID}\""))
                .count(),
            1,
            "only the constant's definition spells the id"
        );
        let handler = source_region(
            production,
            "\npub(crate) fn run_menu_item(",
            "\n/// Window-menu item id namespace for buried-window entries",
        );
        assert!(handler.contains("OPEN_IN_BROWSER_MENU_ID => {"));
    }

    /// AppKit may add items after Zoom too (the window tiling items) and
    /// relists its windows as they come and go; the tail stays right after
    /// Open in Browser, above all of them. No window tab items come: Tauri
    /// turns automatic window tabbing off for a window built without a
    /// tabbing identifier or a transparent one, chan builds none with an
    /// identifier, and its workspace windows are transparent as well.
    #[test]
    fn the_window_menu_tail_sits_after_open_in_browser_above_appkits_items() {
        let menu = ModelWindowMenu::macos();
        menu.appkit_inserts_after("zoom", &["Fill", "Center"]);
        menu.appkit_lists(&["chan Window 1"]);
        let mut open = vec![("local::w-1".to_string(), "chan Window 1".to_string())];
        for n in 2..5 {
            let tail = window_menu_tail(open.clone(), Vec::new(), false);
            restamp_window_menu(&menu, &tail);
            let titles: Vec<String> = open.iter().map(|(_, title)| title.clone()).collect();
            let mut appkit = vec![
                "Fill".to_string(),
                "Center".to_string(),
                "separator".to_string(),
            ];
            appkit.extend(titles.iter().cloned());
            let appkit: Vec<&str> = appkit.iter().map(String::as_str).collect();
            menu.assert_holds(&tail, &appkit);
            let ids = menu.item_ids();
            assert_eq!(ids[1], OPEN_IN_BROWSER_MENU_ID);
            assert_eq!(
                ids[2], OPEN_MENU_HEADER_ID,
                "the tail follows Open in Browser"
            );
            assert_eq!(
                ids[2 + tail.len()],
                "separator",
                "and the static items follow it"
            );
            open.push((format!("local::w-{n}"), format!("chan Window {n}")));
            let titles: Vec<&str> = open.iter().map(|(_, title)| title.as_str()).collect();
            menu.appkit_lists(&titles);
        }
    }

    /// Off macOS the launcher bar's Window submenu ends at Open in Browser,
    /// so the tail closes it, replaced whole on every rebuild.
    #[test]
    fn the_launcher_window_menu_ends_with_the_tail() {
        let menu = ModelWindowMenu::with_items(&["app-new-window", OPEN_IN_BROWSER_MENU_ID]);
        let first = window_menu_tail(
            menu_rows(&[("local::w-1", "one"), ("local::w-2", "two")]),
            Vec::new(),
            false,
        );
        restamp_window_menu(&menu, &first);
        menu.assert_holds(&first, &[]);
        let second = window_menu_tail(Vec::new(), menu_rows(&[("local::w-1", "one")]), false);
        restamp_window_menu(&menu, &second);
        menu.assert_holds(&second, &[]);
        let mut want = vec![
            "app-new-window".to_string(),
            OPEN_IN_BROWSER_MENU_ID.to_string(),
        ];
        want.extend(second.iter().map(|entry| entry.id.clone()));
        assert_eq!(menu.item_ids(), want);
    }

    /// An item that acts on one window acts on the window its route names
    /// (a title bar menu's, the launcher chord's), where the launcher holds
    /// the keyboard and no window reports the focus; only without one does it
    /// take the focused window, as a menubar click or accelerator does.
    #[test]
    fn a_menu_item_acts_on_the_window_it_was_invoked_for() {
        assert_eq!(
            menu_window(Some("local::w-1"), None),
            Some("local::w-1"),
            "no window reports the focus while the launcher holds the keyboard"
        );
        assert_eq!(
            menu_window(Some("local::w-1"), Some("local::w-2")),
            Some("local::w-1")
        );
        assert_eq!(menu_window(None, Some("local::w-2")), Some("local::w-2"));
        assert_eq!(menu_window(None, None), None);
    }

    /// The window a title bar menu was popped up for reaches the one menu
    /// event that follows, and the clear queued behind a dismissed menu
    /// leaves nothing for a later event.
    #[test]
    fn the_popup_window_reaches_the_next_menu_event_only() {
        set_menu_popup_host(Some("local::w-1".to_string()));
        assert_eq!(take_menu_popup_host().as_deref(), Some("local::w-1"));
        assert_eq!(take_menu_popup_host(), None, "one event takes it");
        set_menu_popup_host(Some("local::w-1".to_string()));
        set_menu_popup_host(None);
        assert_eq!(take_menu_popup_host(), None, "a dismissed menu's clear");
    }

    /// The ceiling is a construction property, so it is pinned at the
    /// construction seam. Counting live threads would prove nothing: tokio
    /// creates blocking threads lazily, so a run that never needs 32 looks
    /// identical to one that is capped at 32.
    ///
    /// Scope matters as much as the value. Only runtimes that can execute
    /// transfer work take the ceiling; the hidden MCP proxy, the
    /// current-thread `cs` client, and Tauri's own GUI runtime must not,
    /// because capping them would throttle work this lane never admits.
    #[test]
    fn production_runtime_blocking_limit() {
        // Only the production half: this test names the same call it checks
        // for, so scanning the whole file would match itself and keep passing
        // after the real call was deleted.
        let src = include_str!("main.rs");
        let boundary = "\n#[cfg(test)]\nmod tests {";
        assert_eq!(
            src.matches(boundary).count(),
            1,
            "one test-module boundary separates the production half"
        );
        let production = &src[..src.find(boundary).expect("the boundary is present")];
        assert!(
            production.contains("fn run_as_chan_if_requested"),
            "the production half must be what was scanned"
        );

        assert_eq!(
            production
                .matches(".max_blocking_threads(chan_server::bulk_transfer::MAX_BLOCKING_THREADS)")
                .count(),
            1,
            "exactly one desktop runtime declares the ceiling"
        );

        // The one that has it is the `chan` CLI runtime, and the excluded
        // builders keep their unbounded defaults.
        let chan_runtime = source_region(
            production,
            "\nfn run_as_chan_if_requested(",
            "\nasync fn run_mcp_proxy(",
        );
        assert!(
            chan_runtime.contains(
                ".max_blocking_threads(chan_server::bulk_transfer::MAX_BLOCKING_THREADS)"
            ),
            "the desktop chan runtime must declare its blocking-thread ceiling"
        );

        for (excluded, next_fn) in [
            (
                "\nfn run_hidden_mcp_proxy_if_requested(",
                "\nfn run_as_cs_if_requested(",
            ),
            (
                "\nfn run_as_cs_if_requested(",
                "\nfn run_as_chan_if_requested(",
            ),
        ] {
            let body = source_region(production, excluded, next_fn);
            assert!(
                !body.contains("max_blocking_threads"),
                "{} must keep tokio's default pool",
                excluded.trim_start()
            );
        }
    }

    /// The clipboard runner must not execute its operation on the thread that
    /// awaits it: a current-thread runtime is the strictest witness, because an
    /// inline call would starve the timer below for the operation's whole life.
    /// A blocked X11 selection read is exactly this shape, and holding the
    /// invoke thread through it is what froze the window.
    #[cfg(not(target_os = "macos"))]
    #[tokio::test(flavor = "current_thread")]
    async fn clipboard_op_leaves_the_awaiting_thread_free() {
        use std::sync::mpsc;
        use std::time::Duration;

        // The fake operation parks until a separate thread releases it ~200ms
        // from now, standing in for a clipboard owner that answers slowly.
        let (release_tx, release_rx) = mpsc::channel::<()>();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            let _ = release_tx.send(());
        });

        let op = run_clipboard_op(move || {
            release_rx
                .recv()
                .map(|()| "released")
                .map_err(|e| e.to_string())
        });
        tokio::pin!(op);
        let timer_won = tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(20)) => true,
            _ = &mut op => false,
        };
        assert!(
            timer_won,
            "the awaiting thread stalled until the clipboard operation finished"
        );
        assert_eq!(op.await, Ok("released"), "the parked operation still lands");
    }

    /// Two clipboard operations must never be inside the guard at once because
    /// X11 selections and Windows OLE both require serialized clipboard access.
    #[cfg(not(target_os = "macos"))]
    #[tokio::test]
    async fn clipboard_ops_never_overlap() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        static IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);
        static PEAK: AtomicUsize = AtomicUsize::new(0);
        static DONE: AtomicUsize = AtomicUsize::new(0);

        fn tracked_op() -> Result<(), String> {
            let now = IN_FLIGHT.fetch_add(1, Ordering::SeqCst) + 1;
            PEAK.fetch_max(now, Ordering::SeqCst);
            // Long enough that a second unserialized operation would be seen
            // inside the window, short enough to keep the test quick.
            std::thread::sleep(Duration::from_millis(20));
            IN_FLIGHT.fetch_sub(1, Ordering::SeqCst);
            DONE.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        let (a, b, c, d) = tokio::join!(
            run_clipboard_op(tracked_op),
            run_clipboard_op(tracked_op),
            run_clipboard_op(tracked_op),
            run_clipboard_op(tracked_op),
        );
        assert_eq!((a, b, c, d), (Ok(()), Ok(()), Ok(()), Ok(())));
        assert_eq!(DONE.load(Ordering::SeqCst), 4, "every operation ran");
        assert_eq!(
            PEAK.load(Ordering::SeqCst),
            1,
            "clipboard operations overlapped"
        );
    }

    #[test]
    fn optional_content_classifies_absent_content_without_hiding_failures() {
        assert_eq!(
            optional_content::<u32>(Ok(7)).expect("present content"),
            Some(7)
        );
        assert_eq!(
            optional_content::<u32>(Err(arboard::Error::ContentNotAvailable))
                .expect("absent content"),
            None
        );
        assert!(matches!(
            optional_content::<u32>(Err(arboard::Error::ClipboardNotSupported)),
            Err(arboard::Error::ClipboardNotSupported)
        ));
    }

    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    #[test]
    fn primary_selection_reads_and_writes_only_primary() {
        use arboard::LinuxClipboardKind;
        let clipboard = "explicit clipboard copy".to_string();
        let mut primary = "another application's selection".to_string();
        let read = primary_selection_read(|kind| match kind {
            LinuxClipboardKind::Primary => Ok(primary.clone()),
            _ => Ok(clipboard.clone()),
        })
        .unwrap();
        assert_eq!(read.as_deref(), Some("another application's selection"));
        let text = "a wrapped command\nwith a hard break";
        primary_selection_write(text.into(), |kind, text| {
            assert!(
                matches!(kind, LinuxClipboardKind::Primary),
                "the write must leave CLIPBOARD alone"
            );
            primary = text;
            Ok(())
        })
        .unwrap();
        assert_eq!(primary, text);
        assert_eq!(clipboard, "explicit clipboard copy");
    }

    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    #[test]
    fn primary_selection_absence_keeps_the_cached_owner() {
        let mut slot = Some(());
        let result = with_cached_clipboard(
            &mut slot,
            || panic!("must reuse the cached owner"),
            |_| primary_selection_read(|_| Err(arboard::Error::ContentNotAvailable)),
        )
        .unwrap();
        assert_eq!(result, None);
        assert!(
            slot.is_some(),
            "a missing PRIMARY must not release CLIPBOARD"
        );
        assert!(matches!(
            primary_selection_read(|_| Err(arboard::Error::ClipboardNotSupported)),
            Err(arboard::Error::ClipboardNotSupported)
        ));
        assert!(matches!(
            primary_selection_write("text".into(), |_, _| Err(
                arboard::Error::ClipboardNotSupported
            )),
            Err(arboard::Error::ClipboardNotSupported)
        ));
    }

    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    #[test]
    fn primary_selection_unsupported_keeps_clipboard_but_connection_failure_reconnects() {
        let mut slot = Some(());
        let result = with_cached_clipboard(
            &mut slot,
            || panic!("must reuse the cached owner"),
            |_| primary_selection_attempt::<()>(Err(arboard::Error::ClipboardNotSupported)),
        )
        .and_then(|result| result);
        assert!(matches!(result, Err(arboard::Error::ClipboardNotSupported)));
        assert!(
            slot.is_some(),
            "unsupported PRIMARY must not release CLIPBOARD"
        );
        let result = with_cached_clipboard(
            &mut slot,
            || panic!("must reuse the cached owner"),
            |_| {
                primary_selection_attempt::<()>(Err(arboard::Error::Unknown {
                    description: "lost display connection".into(),
                }))
            },
        )
        .and_then(|result| result);
        assert!(result.is_err());
        assert!(slot.is_none(), "a broken connection must reconnect");
    }

    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
    #[tokio::test]
    async fn primary_selection_commands_refuse_unsupported_platforms() {
        assert_eq!(
            read_primary_selection().await.unwrap_err(),
            "PRIMARY selection is not supported on this platform"
        );
        assert_eq!(
            write_primary_selection("text".into()).await.unwrap_err(),
            "PRIMARY selection is not supported on this platform"
        );
    }

    /// The read behind the editor's and the Rich Prompt's paste recovery on the
    /// X11 desktop: a PNG another program holds on the CLIPBOARD comes back as
    /// the same pixels. It needs a display and an owner, so it runs on demand
    /// (in the desktop guest, under Xvfb, with the basic-flows clipboard owner
    /// or xclip serving the file `CHAN_DESKTOP_CLIPBOARD_PNG` names), and
    /// without them it fails rather than passing.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs an X display and an owner serving CHAN_DESKTOP_CLIPBOARD_PNG"]
    fn clipboard_read_image_returns_the_pixels_another_program_holds() {
        let fixture = std::env::var_os("CHAN_DESKTOP_CLIPBOARD_PNG")
            .expect("CHAN_DESKTOP_CLIPBOARD_PNG names the PNG the owner serves");
        assert!(
            std::env::var_os("DISPLAY").is_some(),
            "the read needs an X display"
        );
        let expected = image::open(&fixture)
            .expect("the fixture decodes")
            .to_rgba8();
        let png = clipboard_read_image()
            .expect("the clipboard read succeeds")
            .expect("the clipboard holds an image");
        let read = image::load_from_memory_with_format(&png, image::ImageFormat::Png)
            .expect("the read returns a PNG")
            .to_rgba8();
        assert_eq!(read.dimensions(), expected.dimensions());
        assert!(
            read.as_raw() == expected.as_raw(),
            "the clipboard's pixels differ from the fixture's"
        );
    }

    /// An absent representation is a successful read, so the cached Linux
    /// handle remains the selection owner for the next representation probe.
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    #[test]
    fn cached_clipboard_keeps_handle_when_representation_is_absent() {
        struct Handle;

        let mut slot = Some(Handle);
        let result = with_cached_clipboard(
            &mut slot,
            || panic!("a cached handle must not reconnect"),
            |_handle| optional_content::<u32>(Err(arboard::Error::ContentNotAvailable)),
        )
        .expect("an absent representation is not an operation failure");

        assert_eq!(result, None);
        assert!(
            slot.is_some(),
            "an absent representation must keep the cached handle"
        );

        // EVERY production read must classify inside `on_clipboard`; doing it
        // afterwards lets the cache see an error and release the selection.
        // Auto paste probes image first, so the image read is the one an empty
        // clipboard hits before any text read runs.
        let source = include_str!("main.rs");
        let production = source
            .split_once("#[cfg(test)]")
            .expect("main.rs has a test module")
            .0;
        for read in ["c.get_text()", "c.get_image()", "c.get().html()"] {
            let inside_operation = ["on_clipboard(|c| optional_", "content(", read, "))"].concat();
            assert!(
                production.contains(&inside_operation),
                "the {read} read classifies absent content outside the cached operation"
            );
        }
    }

    /// The Linux clipboard handle is connected once and reused, so chan stays
    /// the selection owner and a `cs copy` survives long enough for the
    /// session's clipboard manager to take a copy. A failed operation discards
    /// the handle, so a connection that died with its X session cannot wedge
    /// every later operation.
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    #[test]
    fn cached_clipboard_reuses_one_handle_and_discards_a_broken_one() {
        use std::cell::Cell;

        /// Stands in for `arboard::Clipboard`: numbered, so an operation can
        /// tell whether it was handed the same handle back.
        struct Handle(u32);

        let connects = Cell::new(0u32);
        let connect = || {
            connects.set(connects.get() + 1);
            Ok::<_, String>(Handle(connects.get()))
        };

        let mut slot: Option<Handle> = None;
        let first = with_cached_clipboard(&mut slot, connect, |h| Ok(h.0)).expect("first op");
        let second = with_cached_clipboard(&mut slot, connect, |h| Ok(h.0)).expect("second op");
        assert_eq!(
            (first, second, connects.get()),
            (1, 1, 1),
            "the handle is connected once and reused"
        );

        // The connect closure panics: reaching it at all would disprove reuse.
        let err = with_cached_clipboard(
            &mut slot,
            || panic!("a cached handle must not reconnect"),
            |_h| Err::<u32, String>("dead connection".into()),
        )
        .expect_err("the operation failed");
        assert_eq!(
            err, "dead connection",
            "the operation's error rides through"
        );
        assert!(slot.is_none(), "a failed operation discards the handle");

        let third = with_cached_clipboard(&mut slot, connect, |h| Ok(h.0)).expect("third op");
        assert_eq!(
            (third, connects.get()),
            (2, 2),
            "the next operation reconnects"
        );
    }

    /// A failed connect surfaces as the operation's error and caches nothing,
    /// so a desktop started without a reachable display server retries instead
    /// of pinning the failure for the life of the process.
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    #[test]
    fn cached_clipboard_connect_failure_caches_nothing() {
        struct Handle;

        let mut slot: Option<Handle> = None;
        let err = with_cached_clipboard(
            &mut slot,
            || Err::<Handle, String>("no display server".into()),
            |_h| Ok(0u32),
        )
        .expect_err("connect failed");
        assert_eq!(err, "no display server");
        assert!(slot.is_none(), "a failed connect caches nothing");
    }

    /// An operation's own error is the command's error, verbatim: the runner
    /// adds no wrapping the SPA's fallback logic would have to parse.
    #[cfg(not(target_os = "macos"))]
    #[tokio::test]
    async fn clipboard_op_error_rides_through() {
        assert_eq!(
            run_clipboard_op(|| Err::<(), String>("clipboard is empty".into())).await,
            Err("clipboard is empty".into())
        );
    }

    /// A blocking task that dies (a panic inside arboard, or a cancelled task)
    /// becomes an ordinary command error instead of an unwrap on the invoke
    /// path. The panicking task here deliberately never touches the clipboard
    /// guard, so it cannot poison it for the other tests in this binary.
    #[cfg(not(target_os = "macos"))]
    #[tokio::test]
    async fn clipboard_join_failure_becomes_a_command_error() {
        let joined = tauri::async_runtime::spawn_blocking(|| -> Result<(), String> {
            panic!("blocking clipboard task died")
        })
        .await;
        assert!(joined.is_err(), "a panicking blocking task joins as an Err");
        let err = clipboard_join_result(joined).expect_err("join failure maps to an Err");
        assert!(err.contains("clipboard task failed"), "unexpected: {err}");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn merge_path_dirs_keeps_shell_first_and_dedups() {
        // Shell PATH first, inherited dirs appended once, deduped.
        assert_eq!(merge_path_dirs("/a:/b", "/b:/c"), "/a:/b:/c");
        // Empty segments dropped.
        assert_eq!(merge_path_dirs("/a::/b", ""), "/a:/b");
        assert_eq!(merge_path_dirs("", "/x"), "/x");
        assert_eq!(merge_path_dirs("", ""), "");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn wait_for_child_times_out_and_kills_a_hung_process() {
        use std::time::Duration;
        // A shell that never exits stands in for a broken interactive rc.
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("spawn sleep");
        // 100ms << 30s, so this deterministically takes the timeout branch.
        assert!(!wait_for_child(&mut child, Duration::from_millis(100)));
        // The child was killed + reaped, so its status is already available.
        assert!(matches!(child.try_wait(), Ok(Some(_))));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn wait_for_child_reports_a_fast_exit() {
        use std::time::Duration;
        let mut child = std::process::Command::new("true")
            .spawn()
            .expect("spawn true");
        assert!(wait_for_child(&mut child, Duration::from_secs(5)));
    }

    #[test]
    fn desktop_binary_accepts_hidden_mcp_proxy_command() {
        const MAIN_RS: &str = include_str!("main.rs");
        assert!(MAIN_RS.contains("\"__mcp-proxy\""));
        // The remaining needles appear verbatim in this test's own text, so
        // each is searched in the production region that must hold it rather
        // than in the whole file.
        let boundary = "\n#[cfg(test)]\nmod tests {";
        let production = &MAIN_RS[..MAIN_RS.find(boundary).expect("the boundary is present")];
        let main_body = source_region(
            production,
            "\nfn main() {",
            "linux_gui_stack::prefer_system_gui_stack();",
        );
        assert!(main_body.contains("run_hidden_mcp_proxy_if_requested()"));
        let dispatch = source_region(
            production,
            "\nfn run_hidden_mcp_proxy_if_requested(",
            "\nfn run_as_cs_if_requested(",
        );
        assert!(dispatch.contains("run_mcp_proxy(socket)"));
        let proxy = source_region(
            production,
            "\nasync fn run_mcp_proxy(",
            "\n/// Windows console attach",
        );
        assert!(proxy.contains("chan_server::run_mcp_stdio_proxy"));
    }

    /// The `--version` probe is what makes this binary's build id readable
    /// without a display, and its POSITION is the behaviour. The Nix package
    /// symlinks `bin/chan` at this same binary, so a probe that ran before the
    /// stem dispatch would answer `chan --version` with the desktop id and
    /// hide whether the `chan` crate ever received one. Both ids come from one
    /// derivation and carry the same value, so that substitution is invisible
    /// in the output and would go green on exactly the half-fix the packaging
    /// item exists to prevent.
    #[test]
    fn caller_cwd_restore_runs_before_every_dispatch() {
        // The AppImage's AppRun chdirs into the mount; the restore must run
        // ahead of every dispatch (MCP proxy, cs, chan, --version, the GUI)
        // or a relative CLI path resolves inside the mount again.
        const MAIN_RS: &str = include_str!("main.rs");
        let boundary = "\n#[cfg(test)]\nmod tests {";
        let production = &MAIN_RS[..MAIN_RS.find(boundary).expect("the boundary is present")];
        let main_body = source_region(
            production,
            "\nfn main() {",
            "linux_gui_stack::prefer_system_gui_stack();",
        );
        let restore = main_body
            .find("cs_install::restore_caller_cwd()")
            .expect("main restores the caller's cwd");
        for probe in [
            "run_hidden_mcp_proxy_if_requested()",
            "run_as_cs_if_requested()",
            "run_as_chan_if_requested()",
            "print_version_if_requested()",
        ] {
            let at = main_body
                .find(probe)
                .unwrap_or_else(|| panic!("main dispatches {probe}"));
            assert!(
                restore < at,
                "the caller-cwd restore must run before {probe}"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn appimage_cli_loader_is_prepared_before_any_dispatch() {
        let source = include_str!("main.rs");
        let main = source.split_once("\nfn main() {").unwrap().1;
        let main = main
            .split_once("linux_gui_stack::prefer_system_gui_stack();")
            .unwrap()
            .0;
        let prepare = main
            .find("linux_cli_env::prepare(cli_personality_requested(")
            .expect("CLI loader preparation");
        assert!(
            main[prepare..main.find("run_hidden_mcp_proxy_if_requested()").unwrap()]
                .contains("std::process::exit(1);"),
            "preparation failure stops dispatch"
        );
        assert!(main.find("cs_install::restore_caller_cwd();").unwrap() < prepare);
        for dispatch in [
            "run_hidden_mcp_proxy_if_requested()",
            "run_as_cs_if_requested()",
            "run_as_chan_if_requested()",
        ] {
            assert!(prepare < main.find(dispatch).unwrap(), "before {dispatch}");
        }
        let probe = source
            .split_once("\nfn cli_personality_requested(")
            .expect("shared CLI probe")
            .1;
        let probe = probe.split_once("\n}\n").unwrap().0;
        for predicate in [
            "__mcp-proxy",
            "chan_shell::invoked_as_cs",
            "chan_shell::invoked_as_chan",
            "chan::invoked_as_opener",
            "chan::term::invoked_as_term",
            "chan::term::is_shell_launch",
        ] {
            assert!(probe.contains(predicate), "personality {predicate}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn appimage_cli_personalities_cover_dispatch_and_exclude_gui_launches() {
        for stem in ["cs", "chan", "chan-files", "chan-edit", "chan-term"] {
            assert!(
                cli_personality_requested(OsStr::new(stem), vec![]),
                "{stem}"
            );
        }
        assert!(cli_personality_requested(
            OsStr::new("chan-desktop"),
            vec!["__mcp-proxy".into(), "/tmp/mcp.sock".into()]
        ));
        assert!(cli_personality_requested(
            OsStr::new("chan-term"),
            vec!["--dir=/tmp/a b".into()]
        ));
        for args in [vec![], vec!["--version"], vec!["/tmp/note.md"]] {
            assert!(!cli_personality_requested(
                OsStr::new("chan-desktop"),
                args.into_iter().map(Into::into).collect()
            ));
        }
        for args in [
            vec!["-e", "printf", "ok"],
            vec!["--", "printf"],
            vec!["--hold"],
            vec!["--title=Notes"],
            vec!["--app-id=notes"],
        ] {
            assert!(!cli_personality_requested(
                OsStr::new("chan-term"),
                args.into_iter().map(Into::into).collect()
            ));
        }
    }

    /// `chan-files` and `chan-edit` run the CLI from the probe that runs
    /// `chan`, parsed under the name the probe read. Without the opener check
    /// a link of either name would boot the GUI, which opens its arguments as
    /// launch paths anyway, so only the help and the routing would change,
    /// and nothing else would notice.
    #[test]
    fn the_opener_names_run_the_cli_as_chan_does() {
        const MAIN_RS: &str = include_str!("main.rs");
        let boundary = "\n#[cfg(test)]\nmod tests {";
        let production = &MAIN_RS[..MAIN_RS.find(boundary).expect("the boundary is present")];
        let probe = source_region(
            production,
            "\nfn run_as_chan_if_requested(",
            "\nasync fn run_mcp_proxy(",
        );
        let check = probe
            .find("!chan::invoked_as_opener(&arg0)")
            .expect("the chan probe also takes the opener names");
        let run = probe
            .find("chan::run_invoked_as(\n        arg0,")
            .expect("the CLI parses under the name the probe read");
        assert!(
            check < run,
            "the probe checks the name before it runs the CLI"
        );
        let attach = source_region(
            production,
            "\nfn attach_parent_console_for_cli() {",
            "\n/// Win32 console-attach mechanics",
        );
        assert!(
            attach.contains("!chan::invoked_as_opener(&arg0)"),
            "the openers reattach the parent console on Windows as chan and cs do"
        );
        assert!(
            attach.contains("!chan::term::invoked_as_term(&arg0)"),
            "chan-term reattaches it too, for its help and its usage errors"
        );
    }

    /// A desktop a `chan-term` started opens that terminal in the boot, after
    /// the launch's paths and before the first-open rule, and the terminal
    /// stands for the boot window: one window, not a boot terminal beside it.
    /// A shell-only `chan-term` runs as the CLI, which starts that desktop.
    #[test]
    fn a_launch_terminal_opens_in_place_of_the_boot_window() {
        const MAIN_RS: &str = include_str!("main.rs");
        let boundary = "\n#[cfg(test)]\nmod tests {";
        let production = &MAIN_RS[..MAIN_RS.find(boundary).expect("the boundary is present")];
        let boot = source_region(
            production,
            "let queued = queue_boot_restore(&state_for_restore);",
            "spawn_launch_update_check(app.handle().clone());",
        );
        let order = [
            "launch_paths::open_at_boot(",
            "launch_paths::open_terminal_at_boot(",
            "embedded.ensure_first_open_terminal()",
            "if !opened_terminal {\n                    if let Err(e) = ensure_boot_window(",
        ];
        let at: Vec<usize> = order
            .iter()
            .map(|needle| {
                boot.find(needle)
                    .unwrap_or_else(|| panic!("the boot runs {needle}"))
            })
            .collect();
        assert!(
            at.windows(2).all(|pair| pair[0] < pair[1]),
            "the boot runs {order:?} in that order"
        );
        let probe = source_region(
            production,
            "\nfn run_as_chan_if_requested(",
            "\nasync fn run_mcp_proxy(",
        );
        assert!(probe.contains("chan::term::is_shell_launch(std::env::args_os().skip(1))"));
        assert!(probe.contains("&& !shell_terminal"));
    }

    /// Only the GUI boot refuses a second instance. Every CLI personality
    /// (`__mcp-proxy`, `cs`, `chan`, `--version`) and the `chan-term` launch
    /// returns from `main` before the single-instance guard, so none of them
    /// claims the handoff endpoint or asks a running desktop to come forward,
    /// and the guard runs before the boot touches what a running desktop owns.
    #[test]
    fn cli_personalities_never_reach_the_single_instance_guard() {
        const MAIN_RS: &str = include_str!("main.rs");
        let boundary = "\n#[cfg(test)]\nmod tests {";
        let production = &MAIN_RS[..MAIN_RS.find(boundary).expect("the boundary is present")];
        assert_eq!(
            production.matches("single_instance::guard(").count(),
            1,
            "the guard has one caller"
        );
        let main_body = source_region(production, "\nfn main() {", "\nfn install_app_menu(");
        let guard = main_body
            .find("single_instance::guard(&launch_paths, boot_terminal.as_deref())")
            .expect("main runs the single-instance guard with the launch's paths");
        let paths = main_body
            .find("launch_paths::from_args(")
            .expect("main reads the launch's paths");
        assert!(paths < guard, "the guard hands over the paths it was given");
        // The terminal a `chan-term` started this desktop with is taken after
        // the GUI-stack re-exec, which must carry it in the environment, and
        // before the guard, which hands it to a desktop on its way up and
        // starts the async runtime's threads, so neither a thread nor a child
        // of the desktop finds it there. The guard runs before the app is
        // built (below).
        let reexec = main_body
            .find("linux_gui_stack::prefer_system_gui_stack();")
            .expect("main prefers the system GUI stack");
        let terminal = main_body
            .find("let boot_terminal = launch_paths::take_boot_terminal();")
            .expect("main takes the launch's terminal");
        assert!(
            reexec < terminal && terminal < guard,
            "the launch's terminal is taken after the GUI-stack re-exec and before the guard"
        );
        for personality in [
            "run_hidden_mcp_proxy_if_requested()",
            "run_as_cs_if_requested()",
            "run_as_chan_if_requested()",
            "print_version_if_requested()",
            "terminal_mode::run(launch);",
        ] {
            let at = main_body
                .find(personality)
                .unwrap_or_else(|| panic!("main dispatches {personality}"));
            assert!(
                at < paths,
                "{personality} must return before the launch reads its arguments as paths"
            );
        }
        for boot in [
            "cs_install::install_bin_shims()",
            "ConfigStore::new()",
            "wireguard::start(",
            "tauri::Builder::default()",
        ] {
            let at = main_body
                .find(boot)
                .unwrap_or_else(|| panic!("main boots through {boot}"));
            assert!(
                guard < at,
                "the single-instance guard must run before {boot}"
            );
        }
        assert!(
            !include_str!("terminal_mode.rs").contains("single_instance"),
            "the chan-term launch leaves a running desktop alone"
        );
    }

    /// The Window menu's Open section lists minimized windows, so a click on
    /// a row takes the shared raise, which restores its window before showing
    /// and focusing it (`raise.rs` pins that order). A source pin: it holds
    /// the call, not what the platform then does.
    #[test]
    fn an_open_window_row_takes_the_shared_raise() {
        const MAIN_RS: &str = include_str!("main.rs");
        let boundary = "\n#[cfg(test)]\nmod tests {";
        let production = &MAIN_RS[..MAIN_RS.find(boundary).expect("the boundary is present")];
        let row = source_region(
            production,
            "if let Some(label) = id.strip_prefix(OPEN_MENU_ID_PREFIX) {",
            "match id {",
        );
        assert!(row.contains("show_window(app, label)"));
        let raise = source_region(
            production,
            "\nfn show_window(",
            "\n/// The devserver library id of a watcher-opened devserver window label",
        );
        assert!(
            raise.contains("raise::raise_window(&w).map_err(err)?;"),
            "an open window's row must raise through the shared raise: {raise}"
        );
        for own in ["w.unminimize()", "w.show()", "w.set_focus()"] {
            assert!(
                !raise.contains(own),
                "an open window's row must leave {own} to the shared raise: {raise}"
            );
        }
    }

    /// The GUI app is built with the launch's argv less its paths, the `Env`
    /// Tauri's restart relaunches with, so an update's relaunch does not open
    /// the paths again.
    /// An AppImage desktop relaunches as Tauri's restart starts it, the image
    /// with the arguments past `argv[0]`, but from the user's environment:
    /// none of this process's mount reaches the new one, whose own runtime
    /// adds one block. `relaunch` takes that route before Tauri's restart.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_appimage_relaunch_starts_from_the_users_environment() {
        use std::ffi::{OsStr, OsString};
        let mount = "/tmp/.mount_ChanOLD";
        let ld = [
            "usr/lib/",
            "usr/lib/i386-linux-gnu/",
            "usr/lib/x86_64-linux-gnu/",
            "usr/lib32/",
            "usr/lib64/",
            "lib/",
            "lib/i386-linux-gnu/",
            "lib/x86_64-linux-gnu/",
            "lib32/",
            "lib64/",
        ]
        .map(|entry| format!("{mount}/{entry}"))
        .join(":");
        let parent: Vec<(OsString, OsString)> = [
            ("APPDIR", mount.to_string()),
            ("APPIMAGE", "/home/u/Applications/Chan.AppImage".to_string()),
            (
                "LD_LIBRARY_PATH",
                format!("/usr/lib/x86_64-linux-gnu:{ld}:/opt/a/lib"),
            ),
            ("GTK_PATH", format!("{mount}//usr/lib/gtk-3.0")),
        ]
        .into_iter()
        .map(|(key, value)| (key.into(), value.into()))
        .collect();
        let args: Vec<OsString> = vec![
            format!("{mount}/usr/bin/chan-desktop").into(),
            "--flag".into(),
        ];
        let image = Path::new("/home/u/Applications/Chan.AppImage");
        let command = appimage_relaunch_command(image, &args, parent);
        assert_eq!(command.get_program(), image.as_os_str());
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            [OsStr::new("--flag")]
        );
        let env = |key: &str| {
            command
                .get_envs()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| value.map(OsStr::to_os_string))
        };
        assert_eq!(env("LD_LIBRARY_PATH"), Some(Some("/opt/a/lib".into())));
        for gone in ["APPDIR", "APPIMAGE", "GTK_PATH"] {
            assert_eq!(env(gone), Some(None), "{gone}");
        }
        const MAIN_RS: &str = include_str!("main.rs");
        let boundary = "\n#[cfg(test)]\nmod tests {";
        let production = &MAIN_RS[..MAIN_RS.find(boundary).expect("the boundary is present")];
        let relaunch = source_region(
            production,
            "\nfn relaunch(app: tauri::AppHandle) {",
            "\n/// [`relaunch`]'s route,",
        );
        // The image is this process's own, and the call's arguments are
        // pinned in order: the exit follows a start that worked, Tauri's
        // restart one that failed.
        let wiring = "
    let appimage =
        cs_install::appimage_path().map(|image| (image.into_os_string(), app.env().args_os));
    #[cfg(not(target_os = \"linux\"))]
    let appimage = None;
    relaunch_with(
        appimage,
        std::env::vars_os(),
        |mut command| command.spawn().map(drop),
        || app.exit(0),
        || app.restart(),
    );
}";
        assert!(
            relaunch.trim_end().ends_with(wiring),
            "relaunch passes, in order:{wiring}"
        );
    }

    /// The route itself, driven with stand-ins for the start, the exit and
    /// Tauri's restart: an AppImage relaunch starts the image from the user's
    /// environment and then exits, without Tauri's restart; a start that
    /// fails falls back to that restart and does not exit; with no image it
    /// is Tauri's restart alone.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_relaunch_route_starts_the_image_then_exits_else_restarts() {
        use std::cell::RefCell;
        use std::ffi::OsString;
        let mount = "/tmp/.mount_ChanOLD";
        let parent = || -> Vec<(OsString, OsString)> {
            vec![
                ("APPDIR".into(), mount.into()),
                (
                    "APPIMAGE".into(),
                    "/home/u/Applications/Chan.AppImage".into(),
                ),
                (
                    "GTK_PATH".into(),
                    format!("{mount}//usr/lib/gtk-3.0").into(),
                ),
            ]
        };
        let image = || {
            Some((
                OsString::from("/home/u/Applications/Chan.AppImage"),
                vec![OsString::from("chan-desktop"), OsString::from("--flag")],
            ))
        };
        for spawn_works in [true, false] {
            let events = RefCell::new(Vec::new());
            relaunch_with(
                image(),
                parent(),
                |command| {
                    let gtk_path_removed = command
                        .get_envs()
                        .any(|(key, value)| key == "GTK_PATH" && value.is_none());
                    events.borrow_mut().push(format!(
                        "spawn {} {:?} gtk_path_removed={gtk_path_removed}",
                        command.get_program().to_string_lossy(),
                        command.get_args().collect::<Vec<_>>()
                    ));
                    if spawn_works {
                        Ok(())
                    } else {
                        Err(std::io::ErrorKind::NotFound.into())
                    }
                },
                || events.borrow_mut().push("exit".to_string()),
                || events.borrow_mut().push("restart".to_string()),
            );
            let spawned =
                "spawn /home/u/Applications/Chan.AppImage [\"--flag\"] gtk_path_removed=true";
            let then = if spawn_works { "exit" } else { "restart" };
            assert_eq!(
                events.into_inner(),
                [spawned.to_string(), then.to_string()],
                "spawn_works={spawn_works}"
            );
        }
        let events = RefCell::new(Vec::new());
        relaunch_with(
            None,
            parent(),
            |_| panic!("no image, no start"),
            || events.borrow_mut().push("exit"),
            || events.borrow_mut().push("restart"),
        );
        assert_eq!(events.into_inner(), ["restart"]);
    }

    #[test]
    fn a_relaunch_does_not_replay_the_launch_paths() {
        const MAIN_RS: &str = include_str!("main.rs");
        let boundary = "\n#[cfg(test)]\nmod tests {";
        let production = &MAIN_RS[..MAIN_RS.find(boundary).expect("the boundary is present")];
        let main_body = source_region(production, "\nfn main() {", "\nfn install_app_menu(");
        let builder = main_body
            .find("let app = tauri::Builder::default()")
            .expect("main builds the GUI app");
        let managed = main_body
            .find(".manage(launch_paths::relaunch_env())")
            .expect("the GUI app manages the relaunch Env");
        let setup = builder
            + main_body[builder..]
                .find(".setup(")
                .expect("the GUI app has a setup");
        assert!(
            builder < managed && managed < setup,
            "the Env is managed on the GUI builder, before it is built"
        );
    }

    /// A relaunch gives up the handoff endpoint before it starts the new
    /// process, whose single-instance guard then claims it instead of meeting
    /// it held by the desktop on its way out.
    #[test]
    fn a_relaunch_releases_the_handoff_endpoint_first() {
        const MAIN_RS: &str = include_str!("main.rs");
        let boundary = "\n#[cfg(test)]\nmod tests {";
        let production = &MAIN_RS[..MAIN_RS.find(boundary).expect("the boundary is present")];
        let shutdown = source_region(
            production,
            "\nfn begin_normal_shutdown(",
            "\n/// Quit, asking first",
        );
        let lines: Vec<&str> = shutdown
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect();
        let restarts: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter(|(_, line)| {
                line.starts_with("app.restart()") || line.starts_with("relaunch(app)")
            })
            .map(|(at, _)| at)
            .collect();
        assert_eq!(restarts.len(), 2, "both relaunches are pinned");
        for at in restarts {
            assert_eq!(
                lines[at - 1],
                "single_instance::release_endpoint(&state);",
                "a relaunch must release the endpoint right before it"
            );
        }
    }

    /// A reopen with no visible window, a Dock click on macOS, goes through
    /// the gated answer, which opens no terminal while the boot or a window
    /// is on its way. The arm is built on macOS alone, so it makes that one
    /// call and never opens a terminal itself, and the answer opens one only
    /// for the choice that says so.
    #[test]
    fn a_reopen_with_no_visible_window_goes_through_the_gated_answer() {
        const MAIN_RS: &str = include_str!("main.rs");
        let boundary = "\n#[cfg(test)]\nmod tests {";
        let production = &MAIN_RS[..MAIN_RS.find(boundary).expect("the boundary is present")];
        let arm = source_region(
            production,
            "RunEvent::Reopen {",
            "\n/// Build and install the application menu.",
        );
        assert!(arm.contains("has_visible_windows: false,"));
        assert!(
            arm.contains("single_instance::reopen_without_a_window(_app);"),
            "the reopen arm must make the gated call"
        );
        assert!(
            !arm.contains("spawn_terminal_window("),
            "the reopen arm must not open a terminal itself"
        );
        const SINGLE_INSTANCE_RS: &str = include_str!("single_instance.rs");
        let (answer_source, _) = SINGLE_INSTANCE_RS
            .split_once(boundary)
            .expect("the test module separates the production code");
        let answer = source_region(
            answer_source,
            "\npub(crate) fn reopen_without_a_window(",
            "\n/// The choice for a reopen with no visible window",
        );
        assert!(answer.contains("if reopen_for(app, &state) == Forward::OpenTerminal {"));
        assert_eq!(answer.matches("spawn_terminal_window(").count(), 1);
    }

    /// The boot's restore task takes its settled-guard inside the task and
    /// before its first await, so every way out of the task, its end, an
    /// early return or a panic, marks the boot settled; a boot left pending
    /// would have every later `Activate` open nothing. The guard's drop is
    /// the mark's one writer.
    #[test]
    fn the_boot_restore_task_settles_the_boot_on_every_way_out() {
        const MAIN_RS: &str = include_str!("main.rs");
        let boundary = "\n#[cfg(test)]\nmod tests {";
        let production = &MAIN_RS[..MAIN_RS.find(boundary).expect("the boundary is present")];
        let boot = source_region(
            production,
            "let queued = queue_boot_restore(&state_for_restore);",
            "spawn_launch_update_check(app.handle().clone());",
        );
        let task = boot
            .find("tauri::async_runtime::spawn(async move {")
            .expect("the boot restore runs as a task");
        let first_await = boot
            .find(".await")
            .expect("the restore task awaits its mounts");
        let guard = boot.find(
            "let _boot_settled = single_instance::BootSettled::when_dropped(&state_for_restore);",
        );
        assert!(
            guard.is_some_and(|guard| task < guard && guard < first_await),
            "the restore task must hold the boot's settled-guard from before its first await"
        );
        assert!(boot.contains("ensure_boot_window(Arc::clone(&state_for_restore)).await"));
        const SINGLE_INSTANCE_RS: &str = include_str!("single_instance.rs");
        let (guard_source, _) = SINGLE_INSTANCE_RS
            .split_once(boundary)
            .expect("the test module separates the production code");
        let mark = concat!("boot_settled", ".store(");
        assert_eq!(
            production.matches(mark).count() + guard_source.matches(mark).count(),
            1,
            "only the guard's drop marks the boot settled"
        );
        let drop_body = source_region(
            guard_source,
            "\nimpl Drop for BootSettled {",
            "\n/// Answer a second launch's `Activate`",
        );
        assert!(drop_body.contains("self.0.boot_settled.store(true, Ordering::SeqCst);"));
    }

    #[test]
    fn desktop_version_probe_runs_after_the_cli_stem_probes() {
        const MAIN_RS: &str = include_str!("main.rs");
        let boundary = "\n#[cfg(test)]\nmod tests {";
        let production = &MAIN_RS[..MAIN_RS.find(boundary).expect("the boundary is present")];
        let main_body = source_region(
            production,
            "\nfn main() {",
            "linux_gui_stack::prefer_system_gui_stack();",
        );

        let stem_probe = main_body
            .find("run_as_chan_if_requested()")
            .expect("main dispatches the chan stem before the GUI");
        let version_probe = main_body
            .find("print_version_if_requested()")
            .expect("main probes --version before the GUI");
        assert!(
            version_probe > stem_probe,
            "the --version probe must run after the chan stem probe"
        );

        // It must report the DESKTOP id, not the one the linked-in chan crate
        // carries, and in the shape smoke-nix-package.sh parses.
        let probe = source_region(
            production,
            "\nfn print_version_if_requested()",
            "\n/// Cross-platform MCP-proxy short-circuit",
        );
        assert!(probe.contains("CHAN_DESKTOP_BUILD_ID"));
        assert!(probe.contains("(build {})"));
    }

    #[test]
    fn desktop_setup_reaps_old_generated_download_temps() {
        const MAIN_RS: &str = include_str!("main.rs");
        let setup = source_region(
            MAIN_RS,
            concat!(".setup(move |app|", " {"),
            concat!(".invoke_handler(", "app_invoke_handler())"),
        );
        assert!(setup.contains("tauri::async_runtime::spawn_blocking"));
        assert!(setup.contains("download::reap_orphaned_download_temps("));
        assert!(setup.contains("std::time::Duration::from_secs(60 * 60)"));
    }

    #[test]
    fn control_script_clean_exit_reaps_and_failed_exit_keeps_terminal() {
        const MAIN_RS: &str = include_str!("main.rs");
        let request_close = source_region(
            MAIN_RS,
            "\nasync fn request_close_window(",
            concat!(
                "// A watcher-managed local window",
                " (`local::<window_id>`) emptied"
            ),
        );
        assert!(request_close.contains("close_devserver_control_terminal"));
        assert!(!request_close.contains("devserver-control-closed"));

        // Only a status-0 exit counts as clean, and the post-token liveness
        // probe lets a clean (daemonizing) script return through while still
        // failing everything else.
        let clean = source_region(
            MAIN_RS,
            "\nfn control_script_exit_is_clean(",
            "\nfn ensure_control_run_live(",
        );
        assert!(clean.contains("TerminalExit::Code { code: 0 }"));
        let ensure = source_region(
            MAIN_RS,
            "\nfn ensure_control_run_live(",
            "\n/// Watch a scripted devserver",
        );
        assert!(ensure.contains("control_script_exit_is_clean"));

        // The token scrape reads the scrollback BEFORE the exit probe: a
        // daemonizing script prints the token and returns inside one poll
        // window, and the printed token must win over the exit behind it.
        let scrape = source_region(
            MAIN_RS,
            "\nasync fn scrape_control_terminal_token(",
            "\nfn control_run_is_current(",
        );
        let token_pos = scrape
            .find("scrape_token")
            .expect("scrape reads the scrollback");
        let exit_pos = scrape
            .find("control_terminal_exit")
            .expect("scrape probes the script exit");
        assert!(token_pos < exit_pos);
        assert!(
            scrape
                .find("control_run_is_current(state, id, generation, prefix)")
                .unwrap()
                < token_pos,
            "a reaped attempt must stop polling even before its native window was seen"
        );

        // Exit watcher: a CLEAN exit with the connection up splits on the
        // registration age. Within the handshake grace it is the daemonizing
        // script returning: auto-reap the control terminal, keep the
        // connection (no down-mark, no reconnect block). Past the grace the
        // script WAS the transport, so the whole connection tears down:
        // windows closed, control terminal reaped, launcher shows. A failing
        // or premature exit closes the windows but keeps the control terminal
        // via mark_devserver_control_exited so the user can read the death
        // reason. A clean exit during an in-flight connect defers judgment
        // until the connect resolves, and that deferral must come BEFORE the
        // is_connected gate: reaping mid-connect fails the attempt's own
        // liveness checks.
        let exit_watcher = source_region(
            MAIN_RS,
            "\nfn spawn_control_terminal_exit_watcher(",
            "\n/// Connect to a configured devserver",
        );
        assert!(exit_watcher.contains("control_script_exit_is_clean"));
        assert!(!exit_watcher.contains("control_terminal_dead"));
        assert!(!exit_watcher.contains("devserver-control-closed"));
        let connecting_pos = exit_watcher
            .find("devserver_connecting")
            .expect("watcher defers a clean exit while a connect is in flight");
        let connected_pos = exit_watcher
            .find("devservers.is_connected")
            .expect("watcher gates the clean-exit split on a live connection");
        assert!(connecting_pos < connected_pos);
        // The grace split: the registration-age read gates the two clean
        // endings, the within-grace reap-and-keep before the past-grace full
        // teardown.
        let grace_pos = exit_watcher
            .find("registered_elapsed")
            .expect("watcher reads the registration age");
        let reap_pos = exit_watcher
            .find("reap_devserver_control_terminal")
            .expect("a within-grace clean exit reaps the control terminal");
        let teardown_pos = exit_watcher
            .find("teardown_devserver_connection")
            .expect("a past-grace clean exit tears the connection down");
        assert!(connected_pos < grace_pos);
        assert!(grace_pos < reap_pos);
        assert!(reap_pos < teardown_pos);
        // The failing-exit compose: the windows close THROUGH the still-
        // registered window watcher (CloseWindows) BEFORE the mark retires
        // that watcher keeping its windows; the reverse order leaks the
        // windows open against a dead transport.
        let close_windows_pos = exit_watcher
            .find("remove_devserver_windows")
            .expect("a failing exit closes the workspace windows");
        let mark_pos = exit_watcher
            .find("mark_devserver_control_exited")
            .expect("a failing exit keeps the control terminal");
        assert!(close_windows_pos < mark_pos);
        // The watcher owns script death END-TO-END: it never reconnects and
        // never spawns a replacement control terminal. Only an explicit user
        // Connect runs the script again; the SPA-side wake-recycle guard
        // (recyclePtySocketAfterWake's ui.terminalControl early return)
        // relies on this ownership staying one-sided.
        assert!(!exit_watcher.contains("reconnect_devserver"));
        assert!(!exit_watcher.contains("spawn_control_terminal_window"));

        // mark_devserver_control_exited (the failed-exit keep primitive) keeps
        // the control terminal and does no window closure of its own (the exit
        // watcher composes that ahead of it), retires the watcher KEEPING the
        // workspace windows, and blocks reconnect via control_terminal_dead.
        let mark_exited = source_region(
            MAIN_RS,
            "\nfn mark_devserver_control_exited(",
            "\nasync fn close_devserver_control_terminal(",
        );
        assert!(mark_exited.contains("control_terminal_dead"));
        assert!(mark_exited.contains("RetireKeepWindows"));
        assert!(!mark_exited.contains("reap_devserver_control_terminal"));
        assert!(!mark_exited.contains("remove_devserver_windows"));
        // Marking bails when no current control run exists: keeping requires
        // something to keep, and a stale mark (racing a close/reconnect that
        // reaped the run) must not strand the reconnect block on nothing.
        assert!(mark_exited.contains("control_terminal_runs"));
        // A dead script means no transport: hide the devserver's workspace +
        // window rows from the launcher (the kept control row is a registry
        // row, not a feed row, so it survives to show the death reason).
        assert!(mark_exited.contains("set_down(id, true)"));
        // The connect wait aborts on a FAILING control-script death instead of
        // pinning the launcher's Connect spinner for the full come-up budget
        // (the liveness probe lets a clean return keep dialing).
        let wait = source_region(
            MAIN_RS,
            "\nasync fn wait_for_devserver(",
            "\nenum ConnectDevserverError",
        );
        assert!(wait.contains("if let Some(e) = abort()"));

        // A dead control terminal blocks a plain connect; closing it clears
        // the block.
        let connect = source_region(
            MAIN_RS,
            "\nasync fn connect_devserver_impl(",
            "\nasync fn connect_devserver_impl_inner(",
        );
        assert!(connect.contains("control_terminal_dead"));
        // The block is only honored while its terminal exists; a stranded flag
        // (window gone) self-heals at the connect chokepoint instead of walling
        // off connect with an instruction the user cannot follow.
        assert!(connect.contains("control_terminal_dead.lock().unwrap().remove(&id)"));
        // The connect error arm keeps a still-open control terminal (the exit
        // watcher's choice, which its ControlTerminated error races) and only
        // tears down when the user closed the window mid-connect.
        assert!(connect.contains("control_window_live"));
        // A full teardown clears the reconnect block: the block must never
        // outlive the control terminal it tells the user to close.
        let teardown = source_region(
            MAIN_RS,
            "\nasync fn teardown_devserver_connection(",
            "\nfn mark_devserver_control_exited(",
        );
        assert!(teardown.contains("control_terminal_dead"));
        let close = source_region(
            MAIN_RS,
            "\nasync fn close_devserver_control_terminal(",
            "\nfn persist_window_hidden(",
        );
        assert!(close.contains("control_terminal_dead"));

        // Abandon is kill-then-disconnect: one unconditional teardown, whose
        // control-terminal reap kills a still-running connect script before
        // the connection state and windows drop.
        let abandon = source_region(
            MAIN_RS,
            "\nasync fn abandon_devserver_for_window(",
            "\n/// Reconnect the devserver backing",
        );
        assert!(abandon.contains("teardown_devserver_connection"));

        // Reconnect is kill-then-disconnect-then-connect: an unconditional
        // teardown (killing a running script and clearing connection state so
        // the dial is not no-opped by the is_connected guard) BEFORE the
        // connect, gated only on no connect already being in flight.
        let reconnect = source_region(
            MAIN_RS,
            "\nasync fn reconnect_devserver_for_window(",
            "\nfn library_id_for_window_label(",
        );
        assert!(reconnect.contains("devserver_connecting"));
        assert!(!reconnect.contains("close_devserver_control_terminal"));
        let teardown_pos = reconnect
            .find("teardown_devserver_connection")
            .expect("reconnect tears the connection down first");
        let connect_pos = reconnect
            .find("connect_devserver_impl")
            .expect("reconnect then dials");
        assert!(teardown_pos < connect_pos);
    }

    #[test]
    fn gateway_signin_wait_rides_the_gateway_flow() {
        // The browser hand-off lives at the GATEWAY level: the sign-in leg
        // owns a pending wait whose timeout expires only its own attempt
        // (a re-click's fresh wait survives an old timer).
        const GATEWAY_RS: &str = include_str!("gateway.rs");
        let leg = source_region(
            GATEWAY_RS,
            "\nfn signin_leg",
            "\n/// Resume after a sign-in callback",
        );
        assert!(leg.contains("GATEWAY_SIGNIN_TIMEOUT"));
        // A rostered row's 401 runs the gateway cascade (which clears the
        // dead PAT) instead of opening a per-row sign-in. The start bound is
        // parenless: the definition is generic, so its open paren does not
        // follow the name directly.
        const MAIN_RS: &str = include_str!("main.rs");
        let connect = source_region(
            MAIN_RS,
            "\nasync fn rostered_conn",
            "\nasync fn connect_devserver_impl_inner(",
        );
        assert!(connect.contains("GatewayEntryError::Unauthorized"));
        assert!(connect.contains("cascade_disconnect"));
    }

    #[test]
    fn workspace_poll_emits_control_attention_while_still_connected() {
        const MAIN_RS: &str = include_str!("main.rs");
        let poll = source_region(
            MAIN_RS,
            "\nfn spawn_devserver_workspace_poll(",
            "\n/// Register `path` with the shared embedded Library",
        );
        assert!(poll.contains("DEVSERVER_CONTROL_ATTENTION_EVENT"));
        assert!(poll.contains("DEVSERVER_CONTROL_RESTORED_EVENT"));
        assert!(poll.contains("state.devservers.is_connected(&id)"));
        // A failed poll marks the devserver DOWN (the launcher hides its
        // workspace + window rows immediately); a successful poll clears it.
        assert!(poll.contains("set_down(&id, true)"));
        assert!(poll.contains("set_down(&id, false)"));
    }

    #[test]
    fn devserver_disconnect_closes_its_windows() {
        // A disconnect stops the watcher AND closes the devserver's native
        // windows; only the control-exit path retires the watcher and keeps
        // them (pinned by the control-exit test above).
        const MAIN_RS: &str = include_str!("main.rs");
        let disconnect = source_region(
            MAIN_RS,
            "\nfn remove_devserver_windows(",
            "\n/// Error marker for native access",
        );
        assert!(disconnect.contains("DevserverWatcherStop::CloseWindows"));
    }

    #[test]
    fn retirement_cancels_the_retargets_of_its_library_only() {
        let state = empty_state();
        let record = chan_server::WindowRecord {
            window_id: "w-1".into(),
            library_id: "lib-fed".into(),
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
        state.devserver_feed.register_windows(
            "ds-1".to_string(),
            Arc::new(Mutex::new(vec![record].into())),
        );
        let ours = state.retarget_tickets.begin("lib-fed::w-1");
        let other = state.retarget_tickets.begin("lib-other::w-1");
        cancel_devserver_retargets(&state, "ds-1");
        assert!(
            state.retarget_tickets.with_current(&ours, || ()).is_none(),
            "retirement must cancel the library label prefix, not the connection id"
        );
        assert!(
            state.retarget_tickets.with_current(&other, || ()).is_some(),
            "another library's retargets stay current"
        );
    }

    // No test can observe the order in which retirement cancels its library's
    // retarget tickets and sends the watcher its stop, so the source is
    // asserted: the tickets are cancelled first.
    #[test]
    fn retirement_cancels_its_retargets_before_it_sends_the_stop() {
        const MAIN_RS: &str = include_str!("main.rs");
        let exited = source_region(
            MAIN_RS,
            "\nfn mark_devserver_control_exited(",
            "\n/// The user explicitly closed the control terminal window.",
        );
        let cancel = exited
            .find("cancel_devserver_retargets(state, id);")
            .expect("retirement cancels its library's retargets");
        let stop = exited
            .find("stop_devserver_watcher(state, id, DevserverWatcherStop::RetireKeepWindows);")
            .expect("retirement stops the watcher");
        assert!(
            cancel < stop,
            "retirement cancels the tickets before it sends the stop"
        );
    }

    #[test]
    fn a_reload_after_the_watcher_stop_is_sent_is_not_handled() {
        for stop in [
            DevserverWatcherStop::RetireKeepWindows,
            DevserverWatcherStop::CloseWindows,
        ] {
            let state = empty_state();
            let view = Arc::new(window_watcher::WatcherViewState::default());
            state
                .devserver_watcher_views
                .lock()
                .unwrap()
                .insert("ds-1".to_string(), Arc::clone(&view));
            let (cancel, watcher) = tokio::sync::watch::channel(DevserverWatcherStop::Running);
            state
                .devserver_watchers
                .lock()
                .unwrap()
                .insert("ds-1".to_string(), cancel);
            stop_devserver_watcher(&state, "ds-1", stop);
            assert_eq!(*watcher.borrow(), stop, "the stop is sent");
            assert!(state
                .devserver_watcher_views
                .lock()
                .unwrap()
                .get("ds-1")
                .is_none());
            // The view as a Reload finds it once the stop is sent, before the
            // watch loop reads the stop.
            assert!(
                !window_watcher_wiring::request_devserver_reload("lib-fed::w-1", true, Some(&view)),
                "{stop:?}: a Reload after the stop was sent is not handled"
            );
        }
    }

    /// A devserver window's Reload goes to its connection's watcher whatever
    /// the page says of its stored token: the page's reading decides only a
    /// local window's Reload.
    #[test]
    fn a_devserver_reload_is_routed_whatever_the_page_says_of_its_token() {
        let state = empty_state();
        let record = chan_server::WindowRecord {
            window_id: "w-1".into(),
            library_id: "lib-fed".into(),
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
        state.devserver_feed.register_windows(
            "ds-1".to_string(),
            Arc::new(Mutex::new(vec![record].into())),
        );
        state.devservers.set(
            "ds-1".to_string(),
            devserver::DevserverConn {
                host: "127.0.0.1".into(),
                port: 1,
                token: "ds-token".into(),
                name: "ds".into(),
                gateway: None,
            },
        );
        let view = Arc::new(window_watcher::WatcherViewState::default());
        state
            .devserver_watcher_views
            .lock()
            .unwrap()
            .insert("ds-1".to_string(), Arc::clone(&view));
        for token_stored in [Some(true), None, Some(false)] {
            assert!(
                route_window_reload(&state, "lib-fed::w-1", token_stored).expect("routing"),
                "{token_stored:?}: the devserver's watcher takes the Reload"
            );
            assert_eq!(
                view.take_reload_requests(),
                std::collections::HashSet::from(["lib-fed::w-1".to_string()]),
                "{token_stored:?}: the Reload is queued for that window"
            );
        }
    }

    #[test]
    fn every_devserver_connect_wires_its_watcher_through_one_helper() {
        const MAIN_RS: &str = include_str!("main.rs");
        let (production, _) = MAIN_RS
            .split_once("\n#[cfg(test)]\nmod tests {")
            .expect("the test module separates the production code");
        assert_eq!(
            production.matches("wire_devserver_watcher(").count(),
            3,
            "one definition and two connect calls",
        );
        // Both connect paths share one post-watcher sequence (down flag,
        // snapshot, poll, colour watch, view and stop handle), so each must
        // call the helper and none may register the snapshot on its own.
        for (start, end, seeds_rows) in [
            (
                "\nasync fn connect_rostered_devserver(",
                "\nasync fn connect_devserver_impl_inner(",
                true,
            ),
            (
                "\nasync fn connect_devserver_impl_inner(",
                "\npub(crate) async fn open_devserver_workspace_impl(",
                false,
            ),
        ] {
            let connect = source_region(MAIN_RS, start, end);
            assert!(
                connect.contains("wire_devserver_watcher("),
                "{start:?} wires its watcher through the helper"
            );
            assert!(
                !connect.contains("register_windows("),
                "{start:?} registers no window snapshot on its own"
            );
            assert_eq!(connect.matches("wire_devserver_watcher(").count(), 1);
            let (_, call) = connect.split_once("wire_devserver_watcher(").unwrap();
            let (args, _) = call.split_once(");").expect("the helper call ends");
            assert_eq!(
                args.contains("Some("),
                seeds_rows,
                "only the rostered connect passes workspace rows: {start:?}",
            );
            assert!(args.contains(if seeds_rows { "Some(rows)" } else { "None" }));
        }

        let wiring = source_region(
            MAIN_RS,
            "\nfn wire_devserver_watcher(",
            "\nfn spawn_devserver_workspace_poll(",
        );
        let register = wiring
            .find("register_windows(")
            .expect("register the snapshot");
        let seed = wiring
            .find("set_workspaces(")
            .expect("seed the workspace rows");
        let poll = wiring
            .find("spawn_devserver_workspace_poll(")
            .expect("start the workspace poll");
        assert!(
            register < seed && seed < poll,
            "register the snapshot before seeding rows, and seed before starting the poll",
        );
    }

    #[test]
    fn the_computers_screen_asks_every_devserver_feed_for_one_ping() {
        let feed = DevserverFeed::default();
        let pace = feed.probe_pace();
        feed.ping_now();
        assert_eq!(pace.borrow().nudges, 1);
        assert!(!pace.borrow().focused, "a ping asked for no focus");
    }

    #[test]
    fn seed_library_id_resolves_before_any_window_arrives() {
        // On connect the desktop already knows the
        // devserver's library_id (from `wait_for_devserver`'s info) before any
        // window snapshot exists. Seeding it must make `library_id_of` resolve
        // immediately so the launcher's `DevserverEntry` carries the real id from
        // the FIRST render and groups the control row under its parent devserver  --
        // instead of apart from it until a later window syncs the mapping.
        let feed = DevserverFeed::default();
        // No window snapshot yet → unresolvable without the seed.
        assert_eq!(feed.library_id_of("ds-1"), None);
        feed.seed_library_id("ds-1".to_string(), "lib-abc123".to_string());
        assert_eq!(feed.library_id_of("ds-1"), Some("lib-abc123".to_string()));
        // The seed is per-devserver; an unrelated id stays unresolved.
        assert_eq!(feed.library_id_of("ds-2"), None);
    }

    #[test]
    fn devserver_window_label_lookup_uses_cached_library_id() {
        let feed = DevserverFeed::default();
        feed.seed_library_id("ds-1".to_string(), "lib-fed".to_string());

        assert_eq!(
            devserver_library_id_from_window_label("lib-fed::w-1"),
            Some("lib-fed"),
        );
        assert_eq!(
            devserver_id_for_window_label(&feed, "lib-fed::w-1").as_deref(),
            Some("ds-1"),
        );
        assert_eq!(devserver_id_for_window_label(&feed, "local::w-1"), None);
        assert_eq!(devserver_id_for_window_label(&feed, "lib-fed"), None);
    }

    /// Show in Computers brings the window's devserver card to the front by
    /// the devserver's id, the card's key; a devserver window whose library no
    /// devserver holds any more gets the screen's first card, and a window no
    /// devserver serves is refused rather than shown some other card.
    #[test]
    fn show_in_computers_names_the_windows_devserver_card() {
        let feed = DevserverFeed::default();
        feed.seed_library_id("ds-1".to_string(), "lib-fed".to_string());
        assert_eq!(
            devserver_card_for_window(&feed, "lib-fed::w-1"),
            Ok(Some("ds-1".to_string()))
        );
        assert_eq!(devserver_card_for_window(&feed, "lib-gone::w-1"), Ok(None));
        for label in ["local::w-1", "control-terminal-ds-1", "lib-fed", "about"] {
            assert_eq!(
                devserver_card_for_window(&feed, label),
                Err(format!("{label} is not a devserver window")),
            );
        }
    }

    /// The library-window commands scope every action to the library named by
    /// the CALLER'S OWN label, so this mapping is the authority boundary: a
    /// window that resolves to the wrong library, or to one at all when it
    /// should not, reaches windows that are not its own.
    #[test]
    fn window_label_resolves_only_its_own_library() {
        assert_eq!(library_id_for_window_label("local::w-1"), Some("local"));
        assert_eq!(
            library_id_for_window_label("lib-0a1b::w-1"),
            Some("lib-0a1b")
        );
        // Windows that own no library must resolve to none rather than
        // defaulting into one.
        for label in [
            "main",
            "about",
            "unmanaged-1a2b",
            "terminal-1a2b",
            "control-terminal-1a2b",
            "lib-0a1b",
            "settings",
            // A label whose prefix merely resembles a library id.
            "library::w-1",
            "locals::w-1",
        ] {
            assert_eq!(library_id_for_window_label(label), None, "{label}");
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    #[test]
    fn desktop_update_ready_payload_serializes_version_and_installed() {
        let payload = DesktopUpdateReadyPayload {
            version: "0.66.0".to_string(),
            installed: true,
        };
        assert_eq!(
            serde_json::to_value(payload).expect("payload serializes"),
            serde_json::json!({ "version": "0.66.0", "installed": true }),
        );
        let staged = DesktopUpdateReadyPayload {
            version: "0.66.0".to_string(),
            installed: false,
        };
        assert_eq!(
            serde_json::to_value(staged).expect("payload serializes"),
            serde_json::json!({ "version": "0.66.0", "installed": false }),
        );
    }

    #[test]
    fn windows_updater_refuses_a_build_outside_an_install() {
        assert_eq!(windows_updater_refusal(true), None);
        let reason = windows_updater_refusal(false).expect("a dev build refuses");
        assert!(reason.contains("installed chan-desktop"), "{reason}");
        assert!(!reason.contains("chan upgrade"), "{reason}");
    }

    #[test]
    fn windows_update_refuses_while_a_self_managed_devserver_runs() {
        // The daemon runs from the install's own chan.exe; the installer
        // cannot overwrite a mapped image, so both drivers refuse with the
        // pid and the command that clears it. No daemon: no refusal.
        assert_eq!(windows_devserver_daemon_refusal(None), None);
        let reason = windows_devserver_daemon_refusal(Some(4242)).expect("a live daemon refuses");
        assert!(reason.contains("4242"), "{reason}");
        assert!(reason.contains("chan devserver stop"), "{reason}");
    }

    #[test]
    fn linux_updater_refuses_outside_an_appimage() {
        assert_eq!(
            linux_updater_refusal(Some(std::path::Path::new("/home/u/Chan.AppImage"))),
            None,
        );
        let reason = linux_updater_refusal(None).expect("a non-AppImage build refuses");
        assert!(reason.contains("AppImage"), "{reason}");
        assert!(!reason.contains("chan upgrade"), "{reason}");
    }

    #[test]
    fn connecting_probe_classifies_gateway_and_loopback_responses() {
        use reqwest::StatusCode;

        assert_eq!(
            probe_target_kind("http://127.0.0.1:4000/workspace"),
            ProbeTargetKind::Loopback,
        );
        assert_eq!(
            probe_target_kind("http://[::1]:4000/workspace"),
            ProbeTargetKind::Loopback,
        );
        assert_eq!(
            probe_target_kind("https://alice--0123456789ab.proxy.example/workspace"),
            ProbeTargetKind::Gateway,
        );

        for code in 100..600 {
            let status = StatusCode::from_u16(code).unwrap();
            assert_eq!(
                probe_response_reachable(
                    ProbeTargetKind::Gateway,
                    Some(status),
                    if code == 404 { 16 } else { 0 },
                ),
                !matches!(code, 502..=504),
                "gateway HTTP {code}",
            );
            assert_eq!(
                probe_response_reachable(ProbeTargetKind::Loopback, Some(status), 0),
                code != 503,
                "loopback HTTP {code}",
            );
        }
        assert!(!probe_response_reachable(ProbeTargetKind::Gateway, None, 0));
        assert!(!probe_response_reachable(
            ProbeTargetKind::Loopback,
            None,
            0
        ));
    }

    #[test]
    fn gateway_404_waits_for_fifteen_probes() {
        use reqwest::StatusCode;

        assert!(!probe_response_reachable(
            ProbeTargetKind::Gateway,
            Some(StatusCode::NOT_FOUND),
            1,
        ));
        assert!(probe_response_reachable(
            ProbeTargetKind::Gateway,
            Some(StatusCode::NOT_FOUND),
            16,
        ));
    }

    #[test]
    fn other_probe_answers_keep_their_classification_at_any_count() {
        use reqwest::StatusCode;

        for count in [0, 1, 15, 16] {
            assert!(probe_response_reachable(
                ProbeTargetKind::Gateway,
                Some(StatusCode::OK),
                count,
            ));
            assert!(probe_response_reachable(
                ProbeTargetKind::Loopback,
                Some(StatusCode::NOT_FOUND),
                count,
            ));
            for status in [
                Some(StatusCode::BAD_GATEWAY),
                Some(StatusCode::SERVICE_UNAVAILABLE),
                Some(StatusCode::GATEWAY_TIMEOUT),
                None,
            ] {
                assert!(!probe_response_reachable(
                    ProbeTargetKind::Gateway,
                    status,
                    count,
                ));
            }
        }
    }

    #[test]
    fn probe_result_serializes_tunnel_only_when_present() {
        let counts = Mutex::new(HashMap::new());
        let mut result = probe_result_for(
            &counts,
            "window",
            "http://10.7.0.2/",
            Some(reqwest::StatusCode::BAD_GATEWAY),
            "502 Bad Gateway".into(),
        );
        let absent = serde_json::to_value(&result).unwrap();
        assert!(absent.get("tunnel").is_none(), "{absent}");
        result.tunnel = Some("the tunnel has no session".into());
        let present = serde_json::to_value(&result).unwrap();
        assert_eq!(present["tunnel"], "the tunnel has no session");
    }

    #[test]
    fn gateway_404_counts_are_scoped_to_window_and_target() {
        let counts = Mutex::new(HashMap::new());
        let first = "https://owner--tenant.proxy.example/one";
        let second = "https://owner--tenant.proxy.example/two";
        let probe = |label, url| {
            probe_result_for(
                &counts,
                label,
                url,
                Some(reqwest::StatusCode::NOT_FOUND),
                "404 Not Found".to_string(),
            )
        };

        for _ in 0..15 {
            assert!(!probe("first-window", first).reachable);
        }
        assert!(!probe("second-window", first).reachable);
        assert!(!probe("first-window", second).reachable);
        assert!(probe("first-window", first).reachable);
        assert_eq!(counts.lock().unwrap().len(), 3);
    }

    #[test]
    fn gateway_404_count_resets_on_other_answers() {
        let counts = Mutex::new(HashMap::new());
        let gateway = "https://owner--tenant.proxy.example/workspace";
        for _ in 0..15 {
            assert!(
                !probe_result_for(
                    &counts,
                    "window",
                    gateway,
                    Some(reqwest::StatusCode::NOT_FOUND),
                    String::new(),
                )
                .reachable
            );
        }
        for status in [Some(reqwest::StatusCode::OK), None] {
            let result = probe_result_for(&counts, "window", gateway, status, String::new());
            assert_eq!(result.reachable, status.is_some());
            assert!(
                !probe_result_for(
                    &counts,
                    "window",
                    gateway,
                    Some(reqwest::StatusCode::NOT_FOUND),
                    String::new(),
                )
                .reachable
            );
        }
        assert!(
            probe_result_for(
                &counts,
                "window",
                "http://127.0.0.1:4000/workspace",
                Some(reqwest::StatusCode::NOT_FOUND),
                String::new(),
            )
            .reachable
        );
        assert_eq!(counts.lock().unwrap().len(), 1);
    }

    #[test]
    fn destroyed_window_drops_its_gateway_404_counts() {
        let counts = Mutex::new(HashMap::new());
        let url = "https://owner--tenant.proxy.example/workspace";
        for label in ["closed", "kept"] {
            probe_result_for(
                &counts,
                label,
                url,
                Some(reqwest::StatusCode::NOT_FOUND),
                String::new(),
            );
        }
        clear_gateway_404_counts_for_window(&counts, "closed");
        assert_eq!(counts.lock().unwrap().len(), 1);
        assert!(
            !probe_result_for(
                &counts,
                "closed",
                url,
                Some(reqwest::StatusCode::NOT_FOUND),
                String::new(),
            )
            .reachable
        );
        assert_eq!(
            counts.lock().unwrap().get(&("closed".into(), url.into())),
            Some(&1)
        );
    }

    #[test]
    fn desktop_update_uses_event_and_narrow_restart_command() {
        const MAIN_RS: &str = include_str!("main.rs");
        assert!(
            MAIN_RS.contains("const DESKTOP_UPDATE_READY_EVENT: &str = \"desktop-update-ready\"")
        );
        // These needles are searched in the production half: each appears
        // verbatim in this test's own text, which the whole file includes.
        let (production, _) = MAIN_RS
            .split_once("\n#[cfg(test)]\nmod tests {")
            .expect("the test module separates the production code");
        assert!(production.contains("fn notify_desktop_update_ready"));
        assert!(production.contains("fn restart_desktop_after_update"));
        // The launcher's Restart reaches it through the in-window launcher's
        // own IPC (launcher_panel.rs), not as a Tauri command.
        assert!(!production.contains("            restart_desktop_after_update,\n"));
        const LAUNCHER_PANEL_RS: &str = include_str!("launcher_panel.rs");
        assert!(LAUNCHER_PANEL_RS.contains("crate::restart_desktop_after_update(app.clone())"));
        assert!(
            !MAIN_RS.contains(concat!("prompt_restart", "_for_update")),
            "update-ready prompt must not use the native restart alert path",
        );
    }

    #[test]
    fn pane_color_resolves_once_colour_cached_and_window_seeded() {
        // A devserver window seeds its `?pane=` colour through
        // `pane_color`, which maps library_id -> devserver id via a registered
        // window snapshot, then reads the per-devserver colour cache. On a FRESH
        // connect that cache is cold until the async colour watch pushes its first
        // frame, so the first windows seeded `None` and flashed blue. Connect now warms the
        // cache eagerly on connect (`fetch_local_color` -> `set_color` before the
        // window watcher opens anything); this pins the resolution the seed relies
        // on.
        use chan_server::DevserverFeedSource;
        let feed = DevserverFeed::default();
        let lib = "lib-deadbeef";
        let snapshot = Arc::new(Mutex::new(
            vec![chan_server::WindowRecord {
                window_id: "w-1".into(),
                library_id: lib.into(),
                kind: chan_server::WindowKind::Terminal,
                title: "Terminal".into(),
                ordinal: 1,
                label: String::new(),
                workspace_path: None,
                prefix: "/lib".into(),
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
            }]
            .into(),
        ));
        feed.register_windows("ds-1".to_string(), snapshot);
        // Cache cold during a fresh connect -> the window seeds None (blue).
        assert_eq!(feed.pane_color(lib), None);
        // Eager seed warms the cache -> the first window seeds the colour.
        feed.set_color("ds-1".to_string(), Some("#ff8800".to_string()));
        assert_eq!(feed.pane_color(lib), Some("#ff8800".to_string()));
        // A genuine clear (the devserver dropped its colour) still
        // propagates -- a null push removes the cache so new windows fall
        // back to the accent. The web live-apply side ignores every null and
        // keeps its current colour, but the desktop cache must reflect a real
        // clear, so the eager seed must not blanket-ignore nulls.
        feed.set_color("ds-1".to_string(), None);
        assert_eq!(feed.pane_color(lib), None);
    }

    #[test]
    fn devserver_feed_resolves_current_record_by_native_label() {
        let feed = DevserverFeed::default();
        let snapshot = Arc::new(Mutex::new(
            vec![chan_server::WindowRecord {
                window_id: "w-1".into(),
                library_id: "lib-fed".into(),
                kind: chan_server::WindowKind::Terminal,
                title: "Terminal".into(),
                ordinal: 1,
                label: String::new(),
                workspace_path: None,
                prefix: "/terminal".into(),
                token: "fresh-token".into(),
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
            }]
            .into(),
        ));
        feed.register_windows("ds-1".to_string(), snapshot);

        let (id, record) = feed
            .record_for_native_label("lib-fed::w-1")
            .expect("record by native label");

        assert_eq!(id, "ds-1");
        assert_eq!(record.token, "fresh-token");
        assert!(feed.record_for_native_label("lib-fed::w-9").is_none());
    }

    fn native_terminal_feed_fixture() -> (
        DevserverFeed,
        Arc<Mutex<window_watcher_wiring::DevserverWindowSnapshot>>,
        chan_server::WindowRecord,
        chan_server::NativeTerminalClaim,
    ) {
        let record = chan_server::WindowRecord {
            window_id: "w-1".into(),
            library_id: "lib-fed".into(),
            kind: chan_server::WindowKind::Terminal,
            title: "Terminal".into(),
            ordinal: 1,
            label: String::new(),
            workspace_path: None,
            prefix: "/terminal".into(),
            token: "token".into(),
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
        let claim = chan_server::NativeTerminalClaim {
            native_window: "native-1".into(),
            pending: Some(chan_server::NativeTerminalExit {
                session: "ended".into(),
                generation: 7,
            }),
            active: None,
            kept: false,
        };
        let snapshot = Arc::new(Mutex::new(vec![record.clone()].into()));
        let feed = DevserverFeed::default();
        feed.register_windows("ds-1".into(), Arc::clone(&snapshot));
        (feed, snapshot, record, claim)
    }

    #[test]
    fn devserver_feed_native_terminal_claim_and_keep_do_not_need_a_watch_frame() {
        let (feed, snapshot, record, claim) = native_terminal_feed_fixture();
        // A title update is unrelated to the in-flight claim and must survive it.
        snapshot.lock().unwrap().windows[0].title = "Renamed".into();
        let applied = feed
            .set_native_terminal(&snapshot, &record, Some(claim.clone()))
            .unwrap();
        assert_eq!(applied, Some(claim.clone()));
        let (_, observed) = feed.record_for_native_label("lib-fed::w-1").unwrap();
        assert_eq!(observed.title, "Renamed");
        assert_eq!(observed.native_terminal, Some(claim.clone()));
        let mut kept = claim;
        kept.kept = true;
        feed.set_native_terminal(&snapshot, &observed, Some(kept.clone()))
            .unwrap();
        assert_eq!(
            feed.record_for_native_label("lib-fed::w-1")
                .unwrap()
                .1
                .native_terminal,
            Some(kept)
        );
    }

    #[test]
    fn devserver_feed_native_terminal_late_http_cannot_replace_new_work_or_a_connection() {
        let (feed, snapshot, record, claim) = native_terminal_feed_fixture();
        let mut new_work = claim.clone();
        new_work.active = Some(chan_server::NativeTerminalExit {
            session: "new".into(),
            generation: 8,
        });
        new_work.pending = None;
        snapshot.lock().unwrap().windows[0].native_terminal = Some(new_work.clone());
        assert_eq!(
            feed.set_native_terminal(&snapshot, &record, Some(claim.clone()))
                .unwrap(),
            Some(new_work.clone())
        );
        let (_, observed) = feed.record_for_native_label("lib-fed::w-1").unwrap();
        assert_eq!(observed.native_terminal, Some(new_work.clone()));
        // Keep was requested against the pending exit, then new work arrived
        // before its HTTP acknowledgment. Keep cannot reinstate that old exit.
        let mut pending = record.clone();
        pending.native_terminal = Some(claim.clone());
        let mut kept = claim.clone();
        kept.kept = true;
        assert_eq!(
            feed.set_native_terminal(&snapshot, &pending, Some(kept))
                .unwrap(),
            Some(new_work)
        );

        let replacement = Arc::new(Mutex::new(vec![record.clone()].into()));
        feed.register_windows("ds-1".into(), Arc::clone(&replacement));
        assert!(feed
            .set_native_terminal(&snapshot, &record, Some(claim.clone()))
            .is_err());
        assert!(replacement.lock().unwrap().windows[0]
            .native_terminal
            .is_none());
        // A remounted tenant under the same row id cannot take the old response.
        replacement.lock().unwrap().windows[0].token = "replacement-token".into();
        assert!(feed
            .set_native_terminal(&replacement, &record, Some(claim.clone()))
            .is_err());
        feed.forget("ds-1");
        assert!(feed
            .set_native_terminal(&replacement, &record, Some(claim))
            .is_err());
        assert!(feed.record_for_native_label("lib-fed::w-1").is_none());
    }

    #[test]
    fn devserver_feed_resolves_a_rostered_devserver_for_the_close_discard() {
        // A gateway-rostered devserver registers its conn under a SYNTHESIZED
        // id (`gw:<8hex>:<owner>:<devserver_id>`) that never lives in the
        // persisted `cfg.devservers` vec, so the close/discard paths must
        // resolve the owning conn from the window feed -- where the rostered
        // id is the registration key -- or the DELETE silently never fires and
        // the record reconciles back open as a new window.
        let feed = DevserverFeed::default();
        let rostered = "gw:9f2c1a44:alice:9e314b8e58ea";
        let snapshot = Arc::new(Mutex::new(
            vec![chan_server::WindowRecord {
                window_id: "w-86fd".into(),
                library_id: "lib-f978".into(),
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
            }]
            .into(),
        ));
        feed.register_windows(rostered.to_string(), snapshot);

        // The close-cascade discard matches the composite native label.
        let (id, record) = feed
            .record_for_native_label("lib-f978::w-86fd")
            .expect("rostered record by native label");
        assert_eq!(id, rostered);
        assert_eq!(record.window_id, "w-86fd");

        // The `cs window rm` discard matches the BARE window_id.
        let (id, record) = feed
            .record_for_window_id("w-86fd")
            .expect("rostered record by bare window_id");
        assert_eq!(id, rostered);
        assert_eq!(record.library_id, "lib-f978");
        assert!(feed.record_for_window_id("w-none").is_none());
    }

    #[test]
    fn devserver_close_paths_resolve_conns_from_the_feed_not_the_config() {
        // The persisted `cfg.devservers` vec never carries rostered gateway
        // devservers, so any conn resolution that walks it silently skips
        // them; the close path must resolve through the feed.
        const MAIN_RS: &str = include_str!("main.rs");
        let close = source_region(
            MAIN_RS,
            "\nasync fn request_close_window(",
            "\nfn hide_window_from_close_confirm(",
        );
        assert!(close.contains("record_for_native_label"));
        assert!(!close.contains("cfg.devservers"));
        let by_id = source_region(
            MAIN_RS,
            "\nasync fn discard_devserver_window_by_id(",
            "\nenum ShutdownAction {",
        );
        assert!(by_id.contains("record_for_window_id"));
        assert!(!by_id.contains("cfg.devservers"));
    }

    /// The label of the devserver window the close tests close.
    const CLOSED_LABEL: &str = "lib-close::w-1";

    /// A page of the devserver the window's tenant serves.
    const LIVE_PAGE: &str = "http://127.0.0.1:9/terminal/index.html?w=w-1";

    /// A desktop connected to one devserver, with one window, `CLOSED_LABEL`,
    /// in its feed and in its watcher's view. The devserver's stand-in answers
    /// every request with 204 and records it as `METHOD path`.
    struct ClosingDevserver {
        app: tauri::App<tauri::test::MockRuntime>,
        state: Arc<AppState>,
        view: Arc<window_watcher::WatcherViewState>,
        requests: Arc<Mutex<Vec<String>>>,
        server: tokio::task::JoinHandle<()>,
    }

    impl ClosingDevserver {
        async fn start() -> Self {
            Self::with_visibility_status(axum::http::StatusCode::NO_CONTENT).await
        }

        async fn refusing_visibility() -> Self {
            Self::with_visibility_status(axum::http::StatusCode::SERVICE_UNAVAILABLE).await
        }

        async fn with_visibility_status(visibility_status: axum::http::StatusCode) -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let seen = Arc::clone(&requests);
            let stand_in = axum::Router::new().fallback(move |request: axum::extract::Request| {
                let seen = Arc::clone(&seen);
                async move {
                    seen.lock().unwrap().push(format!(
                        "{} {}",
                        request.method(),
                        request.uri().path()
                    ));
                    if request.method() == axum::http::Method::POST
                        && request.uri().path().ends_with("/visibility")
                    {
                        visibility_status
                    } else {
                        axum::http::StatusCode::NO_CONTENT
                    }
                }
            });
            let server =
                tokio::spawn(async move { axum::serve(listener, stand_in).await.unwrap() });
            let state = empty_state();
            state.devservers.set(
                "ds-close".to_string(),
                devserver::DevserverConn {
                    host: "127.0.0.1".into(),
                    port,
                    token: "devserver-token".into(),
                    name: "test".into(),
                    gateway: None,
                },
            );
            let record = chan_server::WindowRecord {
                window_id: "w-1".into(),
                library_id: "lib-close".into(),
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
                origin: chan_server::WindowOrigin::Native,
                start_terminal: false,
                native_terminal: None,
            };
            state.devserver_feed.register_windows(
                "ds-close".to_string(),
                Arc::new(Mutex::new(vec![record].into())),
            );
            let view = Arc::new(window_watcher::WatcherViewState::with_pending_deletes(
                Arc::clone(&state.pending_window_deletes),
            ));
            state
                .devserver_watcher_views
                .lock()
                .unwrap()
                .insert("ds-close".to_string(), Arc::clone(&view));
            let app = tauri::test::mock_app();
            app.manage(Arc::clone(&state));
            Self {
                app,
                state,
                view,
                requests,
                server,
            }
        }

        /// The window at `url`, as the watcher's build or a navigation left it.
        fn window_at(&self, url: WebviewUrl) -> tauri::WebviewWindow<tauri::test::MockRuntime> {
            WebviewWindowBuilder::new(&self.app, CLOSED_LABEL, url)
                .build()
                .expect("mock webview window")
        }

        /// The requests the stand-in answered, once one of them is `request`.
        async fn requests_through(&self, request: &str) -> Vec<String> {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                let seen = self.requests.lock().unwrap().clone();
                if seen.iter().any(|sent| sent == request) {
                    return seen;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "the devserver was not sent {request} within five seconds: {seen:?}"
                );
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }

        /// The close discarded the window: its delete is queued and sent.
        async fn assert_discarded(&self) {
            assert!(
                self.state.pending_window_deletes.contains(CLOSED_LABEL),
                "the close queued no delete of the window"
            );
            self.requests_through("DELETE /api/library/windows/w-1")
                .await;
        }

        /// The close hid the window and kept its record: it queued and sent
        /// no delete, buried the window in its watcher's view, listed it with
        /// the hidden windows and sent its hidden visibility.
        async fn assert_hidden(&self) {
            assert!(
                !self.state.pending_window_deletes.contains(CLOSED_LABEL),
                "the close queued the window's delete"
            );
            assert!(
                self.view.is_buried(CLOSED_LABEL),
                "the close left the window shown in its watcher's view"
            );
            assert!(
                self.state
                    .buried_snapshot()
                    .iter()
                    .any(|(label, _)| label == CLOSED_LABEL),
                "the close left the window out of the hidden windows"
            );
            let sent = self
                .requests_through("POST /api/library/windows/w-1/visibility")
                .await;
            assert!(
                !sent.iter().any(|request| request.starts_with("DELETE ")),
                "the close sent the window's delete: {sent:?}"
            );
        }
    }

    impl Drop for ClosingDevserver {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    #[tokio::test]
    async fn an_answered_hide_is_not_offered_for_retry() {
        let devserver = ClosingDevserver::start().await;
        devserver
            .state
            .pending_window_hides
            .queue("ds-close", CLOSED_LABEL, "w-1");
        let conn = devserver.state.devservers.get("ds-close").unwrap();
        post_devserver_window_visibility(
            &conn,
            "w-1",
            CLOSED_LABEL,
            true,
            &devserver.state.pending_window_hides,
            None,
        )
        .await;
        devserver
            .requests_through("POST /api/library/windows/w-1/visibility")
            .await;
        assert!(
            devserver
                .state
                .pending_window_hides
                .retry_for_devserver("ds-close")
                .is_empty(),
            "an answered hide was offered for retry"
        );
    }

    #[tokio::test]
    async fn a_refused_hide_is_offered_for_retry() {
        let devserver = ClosingDevserver::refusing_visibility().await;
        devserver
            .state
            .pending_window_hides
            .queue("ds-close", CLOSED_LABEL, "w-1");
        let conn = devserver.state.devservers.get("ds-close").unwrap();
        post_devserver_window_visibility(
            &conn,
            "w-1",
            CLOSED_LABEL,
            true,
            &devserver.state.pending_window_hides,
            None,
        )
        .await;
        devserver
            .requests_through("POST /api/library/windows/w-1/visibility")
            .await;
        assert_eq!(
            devserver
                .state
                .pending_window_hides
                .retry_for_devserver("ds-close")
                .len(),
            1,
            "a refused hide was lost before retry"
        );
    }

    #[tokio::test]
    async fn a_failed_hide_retries_and_succeeds_without_a_feed_reconnect() {
        const SHORT_DELAYS: &[std::time::Duration] = &[
            std::time::Duration::from_millis(10),
            std::time::Duration::from_millis(10),
        ];
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let hides_path = store.lock().unwrap().pending_window_hides_path();
        let state = Arc::new(AppState::with_store(store));

        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempts_route = Arc::clone(&attempts);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let app = axum::Router::new().fallback(move || {
                let attempts = Arc::clone(&attempts_route);
                async move {
                    if attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                        axum::http::StatusCode::SERVICE_UNAVAILABLE
                    } else {
                        axum::http::StatusCode::NO_CONTENT
                    }
                }
            });
            axum::serve(listener, app).await.unwrap();
        });

        let conn = devserver::DevserverConn {
            host: "127.0.0.1".into(),
            port,
            token: "tok".into(),
            name: "test".into(),
            gateway: None,
        };
        state.devservers.set("ds-close".to_string(), conn.clone());
        state
            .pending_window_hides
            .queue("ds-close", CLOSED_LABEL, "w-1");
        assert!(hides_path.exists(), "queued hide was not persisted");
        let handle = spawn_devserver_hide_with_delays(
            Arc::clone(&state.devservers),
            Arc::clone(&state.pending_window_hides),
            conn,
            window_watcher::PendingHide {
                label: CLOSED_LABEL.into(),
                window_id: "w-1".into(),
            },
            SHORT_DELAYS,
        )
        .expect("retry task spawned");
        handle.await.unwrap();

        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert!(
            state
                .pending_window_hides
                .retry_for_devserver("ds-close")
                .is_empty(),
            "succeeded retry was not marked answered"
        );
        assert!(
            !hides_path.exists(),
            "answered hide left its persisted file on disk"
        );
        server.abort();
    }

    #[tokio::test]
    async fn a_stale_hide_response_cannot_clobber_a_newer_hide_or_wipe_disk() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let hides_path = store.lock().unwrap().pending_window_hides_path();
        let state = Arc::new(AppState::with_store(store));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let app = axum::Router::new().fallback(|| async { axum::http::StatusCode::NO_CONTENT });
            axum::serve(listener, app).await.unwrap();
        });
        let conn = devserver::DevserverConn {
            host: "127.0.0.1".into(),
            port,
            token: "tok".into(),
            name: "test".into(),
            gateway: None,
        };

        // Hide #1 claims gen1, then reopen cancels it, then Hide #2 queues and claims gen2.
        state
            .pending_window_hides
            .queue("ds-close", CLOSED_LABEL, "w-1");
        let (_, gen1) = state
            .pending_window_hides
            .begin_retry(CLOSED_LABEL)
            .unwrap();
        assert!(state.pending_window_hides.cancel(CLOSED_LABEL));
        state
            .pending_window_hides
            .queue("ds-close", CLOSED_LABEL, "w-1");
        let (_, gen2) = state
            .pending_window_hides
            .begin_retry(CLOSED_LABEL)
            .unwrap();
        assert_ne!(gen1, gen2);
        assert!(hides_path.exists());

        // Hide #1's delayed 204 arrives carrying Some(gen1): it must NOT mark Hide #2 answered.
        assert!(
            post_devserver_window_visibility(
                &conn,
                "w-1",
                CLOSED_LABEL,
                true,
                &state.pending_window_hides,
                Some(gen1),
            )
            .await
        );
        assert!(
            state
                .pending_window_hides
                .is_active_retry(CLOSED_LABEL, gen2),
            "stale response stopped newer hide's retry"
        );
        assert_eq!(
            state
                .pending_window_hides
                .retry_for_devserver("ds-close")
                .len(),
            1,
            "stale response marked newer hide answered"
        );
        assert!(
            hides_path.exists(),
            "stale response deleted newer hide from disk"
        );

        // Hide #2's own 204 carrying Some(gen2) DOES mark it answered and clears disk.
        assert!(
            post_devserver_window_visibility(
                &conn,
                "w-1",
                CLOSED_LABEL,
                true,
                &state.pending_window_hides,
                Some(gen2),
            )
            .await
        );
        assert!(state
            .pending_window_hides
            .retry_for_devserver("ds-close")
            .is_empty());
        assert!(!hides_path.exists());
        server.abort();
    }

    #[tokio::test]
    async fn a_cancelled_or_disconnected_or_superseded_pending_hide_stops_retrying() {
        const SHORT_DELAYS: &[std::time::Duration] = &[std::time::Duration::from_millis(10)];
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let hides_path = store.lock().unwrap().pending_window_hides_path();
        let state = Arc::new(AppState::with_store(store));

        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_route = Arc::clone(&hits);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let app = axum::Router::new().fallback(move || {
                let hits = Arc::clone(&hits_route);
                async move {
                    hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    axum::http::StatusCode::SERVICE_UNAVAILABLE
                }
            });
            axum::serve(listener, app).await.unwrap();
        });
        let conn = devserver::DevserverConn {
            host: "127.0.0.1".into(),
            port,
            token: "tok".into(),
            name: "test".into(),
            gateway: None,
        };

        // 0. Calling spawn_devserver_hide_with_delays without a queued/unanswered hide spawns nothing.
        assert!(spawn_devserver_hide_with_delays(
            Arc::clone(&state.devservers),
            Arc::clone(&state.pending_window_hides),
            conn.clone(),
            window_watcher::PendingHide {
                label: CLOSED_LABEL.into(),
                window_id: "w-1".into(),
            },
            SHORT_DELAYS,
        )
        .is_none());

        // 1a. Cancel after claiming a retry slot and before the future's first
        // poll sends zero requests (deterministic on the test runtime).
        state.devservers.set("ds-close".to_string(), conn.clone());
        state
            .pending_window_hides
            .queue("ds-close", CLOSED_LABEL, "w-1");
        let slot = state
            .pending_window_hides
            .begin_retry(CLOSED_LABEL)
            .expect("retry slot");
        let hide_fut = run_devserver_hide_with_delays(
            Arc::clone(&state.devservers),
            Arc::clone(&state.pending_window_hides),
            conn.clone(),
            window_watcher::PendingHide {
                label: CLOSED_LABEL.into(),
                window_id: "w-1".into(),
            },
            slot,
            SHORT_DELAYS,
        );
        state.pending_window_hides.cancel(CLOSED_LABEL);
        hide_fut.await;
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);

        // 1b. Cancel before a sleeping retry wakes up sends zero requests.
        state
            .pending_window_hides
            .queue("ds-close", CLOSED_LABEL, "w-1");
        let (ds_id, gen_cancel) = state
            .pending_window_hides
            .begin_retry(CLOSED_LABEL)
            .unwrap();
        state.pending_window_hides.cancel(CLOSED_LABEL);
        retry_pending_window_hide(
            Arc::clone(&state.devservers),
            Arc::clone(&state.pending_window_hides),
            ds_id,
            window_watcher::PendingHide {
                label: CLOSED_LABEL.into(),
                window_id: "w-1".into(),
            },
            gen_cancel,
            SHORT_DELAYS,
        )
        .await;
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);

        // 2. Disconnect stops retries while keeping the persisted hide on disk.
        state
            .pending_window_hides
            .queue("ds-close", CLOSED_LABEL, "w-1");
        let (ds_id, gen2) = state
            .pending_window_hides
            .begin_retry(CLOSED_LABEL)
            .unwrap();
        state.devservers.remove("ds-close");
        retry_pending_window_hide(
            Arc::clone(&state.devservers),
            Arc::clone(&state.pending_window_hides),
            ds_id,
            window_watcher::PendingHide {
                label: CLOSED_LABEL.into(),
                window_id: "w-1".into(),
            },
            gen2,
            SHORT_DELAYS,
        )
        .await;
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(
            hides_path.exists(),
            "disconnect dropped the persisted pending hide"
        );

        // 3. A newer retry generation supersedes the older sleeping loop.
        state.devservers.set("ds-close".to_string(), conn);
        let (ds_id, gen_old) = state
            .pending_window_hides
            .begin_retry(CLOSED_LABEL)
            .unwrap();
        let _ = state
            .pending_window_hides
            .begin_retry(CLOSED_LABEL)
            .unwrap();
        retry_pending_window_hide(
            Arc::clone(&state.devservers),
            Arc::clone(&state.pending_window_hides),
            ds_id,
            window_watcher::PendingHide {
                label: CLOSED_LABEL.into(),
                window_id: "w-1".into(),
            },
            gen_old,
            SHORT_DELAYS,
        )
        .await;
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
        server.abort();
    }

    #[test]
    fn removing_a_devserver_clears_its_persisted_pending_hides() {
        use chan_server::DevserverRegistry;

        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.json");
        let store = Arc::new(Mutex::new(config::ConfigStore::at_path(
            config_path.clone(),
        )));
        let hides_path = store.lock().unwrap().pending_window_hides_path();
        let state = AppState::with_store(store);
        let reg = state.devserver_registry();
        let added = reg
            .add(chan_server::DevserverInput {
                url: Some("http://127.0.0.1:18787".into()),
                label: Some("removable".into()),
                ..Default::default()
            })
            .expect("add devserver");
        state
            .pending_window_hides
            .queue(&added.id, CLOSED_LABEL, "w-1");
        state
            .pending_window_hides
            .queue("ds-other", "lib-other::w-2", "w-2");
        assert!(hides_path.exists());

        assert!(reg.remove(&added.id).expect("remove devserver"));
        assert!(!state.pending_window_hides.contains(CLOSED_LABEL));
        assert!(state.pending_window_hides.contains("lib-other::w-2"));

        let reloaded = AppState::with_store(Arc::new(Mutex::new(config::ConfigStore::at_path(
            config_path,
        ))));
        assert!(!reloaded.pending_window_hides.contains(CLOSED_LABEL));
        assert!(reloaded.pending_window_hides.contains("lib-other::w-2"));
    }

    #[tokio::test]
    async fn removing_a_gateway_clears_its_persisted_pending_hides() {
        use chan_server::GatewayRegistry;

        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.json");
        let store = Arc::new(Mutex::new(config::ConfigStore::at_path(
            config_path.clone(),
        )));
        let state = Arc::new(AppState::with_store(store));
        let gw_reg = config::GatewayConfigRegistry::new(
            Arc::clone(&state.store),
            Arc::clone(&state.gateway_remove_hook),
            Arc::clone(&state.gateway_manager),
        )
        .with_pending_hides(Arc::clone(&state.pending_window_hides));
        let added = gw_reg
            .add(chan_server::GatewayInput {
                url: "https://gw.example.test".into(),
                label: Some("primary".into()),
                wireguard: None,
            })
            .expect("add gateway");
        let hex = added.id.strip_prefix("gw-").expect("gw- prefix");
        let synth_id = format!("gw:{hex}:alice:dev-1");
        let other_gw_id = "gw:ffffffff:bob:dev-2";
        state
            .pending_window_hides
            .queue(&synth_id, "lib-gw1::w-1", "w-1");
        state
            .pending_window_hides
            .queue(other_gw_id, "lib-gw2::w-2", "w-2");
        state
            .pending_window_hides
            .queue("ds-plain", "lib-plain::w-3", "w-3");

        // UserDisconnect preserves pending hides; Removed clears only that gateway.
        let app = tauri::test::mock_app();
        app.manage(Arc::clone(&state));
        gateway::cascade_disconnect(
            app.handle(),
            &state,
            &added.id,
            gateway::CascadeReason::UserDisconnect,
        )
        .await;
        assert!(state.pending_window_hides.contains("lib-gw1::w-1"));

        gateway::cascade_disconnect(
            app.handle(),
            &state,
            &added.id,
            gateway::CascadeReason::Removed,
        )
        .await;
        assert!(!state.pending_window_hides.contains("lib-gw1::w-1"));
        assert!(state.pending_window_hides.contains("lib-gw2::w-2"));
        assert!(state.pending_window_hides.contains("lib-plain::w-3"));

        // GatewayConfigRegistry::remove also clears persisted hides synchronously.
        state
            .pending_window_hides
            .queue(&synth_id, "lib-gw1::w-1", "w-1");
        assert!(gw_reg.remove(&added.id).expect("remove gateway"));
        assert!(!state.pending_window_hides.contains("lib-gw1::w-1"));
        let reloaded = AppState::with_store(Arc::new(Mutex::new(config::ConfigStore::at_path(
            config_path,
        ))));
        assert!(!reloaded.pending_window_hides.contains("lib-gw1::w-1"));
        assert!(reloaded.pending_window_hides.contains("lib-gw2::w-2"));
        assert!(reloaded.pending_window_hides.contains("lib-plain::w-3"));
    }

    #[test]
    fn persist_window_hidden_and_feed_retry_share_the_retry_spawner() {
        const MAIN_RS: &str = include_str!("main.rs");
        let persist = source_region(
            MAIN_RS,
            "\nfn persist_window_hidden(",
            "\n/// Poll a devserver's info endpoint",
        );
        assert!(
            persist.contains("spawn_devserver_hide_with_delays(")
                && persist.contains("PENDING_HIDE_RETRY_DELAYS"),
            "persist_window_hidden did not route devserver hides through the retry spawner"
        );
        let feed_retry = source_region(
            MAIN_RS,
            "\npub(crate) fn spawn_pending_window_hide_post(",
            "\n/// Discard a devserver window",
        );
        assert!(
            feed_retry.contains("spawn_devserver_hide_with_delays(")
                && feed_retry.contains("retry_pending_window_hide(")
                && feed_retry.contains("PENDING_HIDE_RETRY_DELAYS"),
            "spawn_pending_window_hide_post did not route feed retries through the retry spawner"
        );
    }

    #[test]
    fn app_state_reloads_unanswered_pending_hides_across_restart() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.json");
        {
            let store = Arc::new(Mutex::new(config::ConfigStore::at_path(
                config_path.clone(),
            )));
            let first = AppState::with_store(store);
            first
                .pending_window_hides
                .queue("ds-close", CLOSED_LABEL, "w-1");
        }
        let store = Arc::new(Mutex::new(config::ConfigStore::at_path(config_path)));
        let restarted = AppState::with_store(store);
        assert!(restarted.pending_window_hides.contains(CLOSED_LABEL));
        assert_eq!(
            restarted
                .pending_window_hides
                .retry_for_devserver("ds-close"),
            vec![window_watcher::PendingHide {
                label: CLOSED_LABEL.into(),
                window_id: "w-1".into(),
            }]
        );
        let view = window_watcher::WatcherViewState::with_pending(
            Arc::clone(&restarted.pending_window_deletes),
            Arc::clone(&restarted.pending_window_hides),
        );
        assert!(view.is_suppressed(CLOSED_LABEL));
    }

    /// A close of a devserver window still on its connecting page hides it:
    /// the window leaves the screen and is listed for reopening, and its
    /// record, which holds its terminal sessions, stays on the devserver.
    #[tokio::test]
    async fn a_close_on_the_connecting_page_hides_the_window_and_keeps_its_record() {
        let devserver = ClosingDevserver::start().await;
        let window = devserver.window_at(WebviewUrl::App("connecting.html".into()));
        assert!(
            serve::read_page(devserver.app.handle(), CLOSED_LABEL)
                == serve::PageReading::Connecting,
            "fixture: the window is not on the connecting page"
        );

        close_devserver_window(devserver.app.handle(), &window, None).expect("the close");

        assert!(
            !devserver
                .state
                .pending_window_deletes
                .contains(CLOSED_LABEL),
            "a close on the connecting page queued the window's delete"
        );
        assert!(
            devserver.view.is_buried(CLOSED_LABEL),
            "a close on the connecting page left the window shown in its watcher's view"
        );
        assert!(
            devserver
                .state
                .buried_snapshot()
                .iter()
                .any(|(label, _)| label == CLOSED_LABEL),
            "a close on the connecting page left the window out of the hidden windows"
        );
        let sent = devserver
            .requests_through("POST /api/library/windows/w-1/visibility")
            .await;
        assert!(
            !sent.iter().any(|request| request.starts_with("DELETE ")),
            "a close on the connecting page sent the window's delete: {sent:?}"
        );
    }

    #[tokio::test]
    async fn a_hide_the_devserver_refused_outlives_a_disconnect_and_a_connect() {
        let devserver = ClosingDevserver::refusing_visibility().await;
        let window = devserver.window_at(WebviewUrl::App("connecting.html".into()));
        close_devserver_window(devserver.app.handle(), &window, None).expect("the hide");
        devserver
            .requests_through("POST /api/library/windows/w-1/visibility")
            .await;
        stop_devserver_watcher(
            &devserver.state,
            "ds-close",
            DevserverWatcherStop::CloseWindows,
        );
        devserver.state.devserver_feed.forget("ds-close");
        let next_view = window_watcher::WatcherViewState::with_pending(
            Arc::clone(&devserver.state.pending_window_deletes),
            Arc::clone(&devserver.state.pending_window_hides),
        );
        assert!(
            next_view.is_suppressed(CLOSED_LABEL),
            "a new watcher did not suppress the pending hide"
        );
        assert_eq!(
            devserver
                .state
                .buried_snapshot()
                .iter()
                .filter(|(label, _)| label == CLOSED_LABEL)
                .count(),
            1,
            "the hidden windows do not list the label once"
        );
    }

    /// A close of a devserver window on its live page discards it, as the
    /// live page's Close and the page's empty-window cascade ask.
    #[tokio::test]
    async fn a_close_on_the_live_page_discards_the_devserver_window() {
        let devserver = ClosingDevserver::start().await;
        let window = devserver.window_at(WebviewUrl::External(LIVE_PAGE.parse().unwrap()));

        close_devserver_window(devserver.app.handle(), &window, None).expect("the close");

        devserver.assert_discarded().await;
    }

    #[tokio::test]
    async fn a_reopen_from_the_hidden_list_cancels_the_pending_hide() {
        let devserver = ClosingDevserver::refusing_visibility().await;
        let window = devserver.window_at(WebviewUrl::App("connecting.html".into()));
        close_devserver_window(devserver.app.handle(), &window, None).expect("the hide");
        devserver
            .requests_through("POST /api/library/windows/w-1/visibility")
            .await;
        assert!(
            devserver.state.pending_window_hides.contains(CLOSED_LABEL),
            "fixture: the hide is not pending"
        );
        assert!(unbury_window(devserver.app.handle(), CLOSED_LABEL));
        assert!(
            !devserver.state.pending_window_hides.contains(CLOSED_LABEL),
            "a reopen left the hide pending"
        );
        let next_view = window_watcher::WatcherViewState::with_pending(
            Arc::clone(&devserver.state.pending_window_deletes),
            Arc::clone(&devserver.state.pending_window_hides),
        );
        assert!(
            !next_view.is_suppressed(CLOSED_LABEL),
            "a reopened window remains suppressed"
        );
    }

    #[tokio::test]
    async fn local_unbury_clears_pending_background_build() {
        if !embedded::in_own_chan_home("tests::local_unbury_clears_pending_background_build") {
            return;
        }
        let library = chan_workspace::Library::open_at(
            chan_workspace::paths::config_dir().join("config.toml"),
        )
        .expect("library");
        let embedded = embedded::EmbeddedServer::for_tests(library).await;
        embedded.install_local_window_registry_for_tests();
        let record = embedded
            .mint_window_with_focus(chan_server::WindowKind::Terminal, None, false)
            .expect("background window");
        let state = empty_state();
        assert!(state.embedded.set(embedded).is_ok(), "fresh state");
        let app = tauri::test::mock_app();
        app.manage(Arc::clone(&state));
        assert!(unbury_window(
            app.handle(),
            &format!("local::{}", record.window_id)
        ));
        assert!(state
            .embedded()
            .expect("embedded")
            .requests_initial_focus(&record.window_id));
    }

    /// A window that left its connecting page for its live page is closed as
    /// a live one: the close reads the page the window shows when it closes.
    #[tokio::test]
    async fn a_close_after_the_connecting_page_navigated_discards_the_devserver_window() {
        let devserver = ClosingDevserver::start().await;
        let window = devserver.window_at(WebviewUrl::App("connecting.html".into()));
        window
            .navigate(LIVE_PAGE.parse().unwrap())
            .expect("navigate to the live page");
        assert!(
            serve::read_page(devserver.app.handle(), CLOSED_LABEL) == serve::PageReading::Other,
            "fixture: the window does not show its live page"
        );

        close_devserver_window(devserver.app.handle(), &window, None).expect("the close");

        devserver.assert_discarded().await;
    }

    #[tokio::test]
    async fn a_window_hidden_with_no_view_stays_in_the_hidden_list() {
        let devserver = ClosingDevserver::start().await;
        devserver
            .state
            .devserver_watcher_views
            .lock()
            .unwrap()
            .remove("ds-close");
        let window = devserver.window_at(WebviewUrl::App("connecting.html".into()));
        close_devserver_window(devserver.app.handle(), &window, None).expect("the hide");
        assert!(
            devserver.state.hidden_entry_outlives_destroy(CLOSED_LABEL),
            "a pending hide with no view was not kept"
        );
        assert_eq!(
            devserver
                .state
                .buried_snapshot()
                .iter()
                .filter(|(label, _)| label == CLOSED_LABEL)
                .count(),
            1,
            "the hidden windows do not list the label once"
        );
    }

    /// A close that reads no page of the window keeps its record. A second
    /// close sent while the first is in flight reads none once the first
    /// close's destroy is handled: the native window is gone from the
    /// manager, and its webview answers no URL. The close queues and sends no
    /// delete, and the hidden windows keep the entry and the title that the
    /// first close stored.
    #[tokio::test]
    async fn a_close_that_reads_no_page_keeps_the_record_and_the_hidden_windows() {
        let devserver = ClosingDevserver::start().await;
        let window = devserver.window_at(WebviewUrl::App("connecting.html".into()));
        close_devserver_window(devserver.app.handle(), &window, None).expect("the first close");
        let hidden = devserver.state.buried_snapshot();
        assert!(
            hidden.iter().any(|(label, _)| label == CLOSED_LABEL),
            "fixture: the first close did not list the window with the hidden windows"
        );
        devserver
            .requests_through("POST /api/library/windows/w-1/visibility")
            .await;
        // The mock keeps a destroyed window under its label, so the second
        // close reads through an app whose manager holds no window there,
        // with the same desktop state.
        let gone = tauri::test::mock_app();
        gone.manage(Arc::clone(&devserver.state));
        assert_eq!(
            serve::read_page(gone.handle(), CLOSED_LABEL),
            serve::PageReading::Unread,
            "fixture: the second close reads a page"
        );
        // Clear the first close's intent to isolate the unread repeat.
        devserver.state.pending_window_hides.cancel(CLOSED_LABEL);

        close_devserver_window(gone.handle(), &window, None).expect("the second close");

        assert!(
            !devserver.state.pending_window_hides.contains(CLOSED_LABEL),
            "a close that read no page queued the window's hide"
        );
        assert!(
            !devserver
                .state
                .pending_window_deletes
                .contains(CLOSED_LABEL),
            "a close that read no page queued the window's delete"
        );
        assert_eq!(
            devserver.state.buried_snapshot(),
            hidden,
            "a close that read no page changed the hidden windows"
        );
        let sent = devserver.requests.lock().unwrap().clone();
        assert!(
            !sent.iter().any(|request| request.starts_with("DELETE ")),
            "a close that read no page sent the window's delete: {sent:?}"
        );
    }

    /// A route that read the connecting page hands that reading to the
    /// close it spawns, and the window reaches its live page before the
    /// close runs: the close hides the window on the route's reading.
    async fn close_on_a_connecting_reading_after_the_navigation() {
        let devserver = ClosingDevserver::start().await;
        let window = devserver.window_at(WebviewUrl::App("connecting.html".into()));
        let page = serve::read_page(devserver.app.handle(), CLOSED_LABEL);
        assert_eq!(
            page,
            serve::PageReading::Connecting,
            "fixture: the route did not read the connecting page"
        );
        window
            .navigate(LIVE_PAGE.parse().unwrap())
            .expect("navigate to the live page");
        assert_eq!(
            serve::read_page(devserver.app.handle(), CLOSED_LABEL),
            serve::PageReading::Other,
            "fixture: the window does not show its live page"
        );

        close_devserver_window(devserver.app.handle(), &window, Some(page)).expect("the close");

        devserver.assert_hidden().await;
    }

    /// The macOS menu's close of a window on its connecting page hides it on
    /// the page that the menu read. The menu reads the page on the main
    /// thread and hands that reading to the close it spawns: in the instant
    /// of the page's navigation to its live page, a second reading would
    /// discard the record. The menu handler reads the focused window, which
    /// a mock window cannot be, so its arm is read as text and the close is
    /// driven with the menu's reading.
    #[tokio::test]
    async fn the_menu_closes_a_connecting_window_on_the_page_it_read() {
        close_on_a_connecting_reading_after_the_navigation().await;
        const MAIN_RS: &str = include_str!("main.rs");
        let close = source_region(
            MAIN_RS,
            "\nfn close_spa_or_native_window(",
            "\nfn spawn_terminal_window(",
        );
        let connecting = close
            .split("if serve::is_workspace_webview_label(window.label()) {")
            .nth(1)
            .expect("the menu's close has an arm for workspace windows")
            .split("return;")
            .next()
            .expect("the connecting arm returns");
        assert!(
            connecting
                .contains("crate::native_close::request_without_page(app, window.label(), page)"),
            "the menu's close of a connecting window does not hand its reading to the close"
        );
        assert!(
            connecting.contains("let page = serve::read_page(app, window.label());"),
            "the menu's close hands on a reading that is not its read of the page"
        );
        assert!(
            !connecting.contains("destroy()"),
            "the menu's close destroys a connecting window itself"
        );
    }

    /// The close button of a devserver window on its connecting page hides
    /// it on the page that its close handler read. The handler reads the
    /// page on the main thread and hands that reading to the close it
    /// spawns, so a navigation in between keeps the record. The handler
    /// takes the Wry types, so its arm is read as text and the close is
    /// driven with its reading.
    #[tokio::test]
    async fn the_close_button_closes_a_connecting_window_on_the_page_it_read() {
        close_on_a_connecting_reading_after_the_navigation().await;
        const SERVE_RS: &str = include_str!("serve.rs");
        let handler = source_region(SERVE_RS, "\nfn on_close_requested(", "\nfn on_destroyed(");
        let connecting = handler
            .split("if !has_spa {")
            .nth(1)
            .expect("the close handler has an arm for a connecting devserver window")
            .split("return;")
            .next()
            .expect("the connecting arm returns");
        assert!(
            connecting.contains("crate::native_close::request_without_page(app, label, page)"),
            "the close button of a connecting window does not hand its reading to the close"
        );
        assert!(
            handler.contains("let page = read_page(app, label);"),
            "the close button hands on a reading that is not its read of the page"
        );
    }

    #[test]
    fn request_close_window_reads_a_devserver_page_on_the_main_thread() {
        const MAIN_RS: &str = include_str!("main.rs");
        let command = source_region(
            MAIN_RS,
            "\nasync fn request_close_window(",
            "\nasync fn close_window_with_page(",
        );
        assert!(
            command.contains("if window.label().starts_with(\"lib-\")"),
            "the command has no devserver page-reading branch"
        );
        assert!(
            command.contains("app.run_on_main_thread"),
            "the command does not read the page on the main thread"
        );
        assert!(
            command.contains("serve::read_page"),
            "the command does not read the devserver page"
        );
        assert!(
            command.contains("close_window_with_page(app, window, Some(page)).await"),
            "the command did not hand on its page reading"
        );
    }

    #[test]
    fn a_devserver_watcher_uses_shared_pending_hides() {
        const WIRING_RS: &str = include_str!("window_watcher_wiring.rs");
        let watcher = source_region(
            WIRING_RS,
            "\npub(crate) async fn spawn_devserver_window_watcher(",
            "\n    let surface = TauriNativeSurface {\n        app,\n        opener: WindowOpener::Remote",
        );
        assert!(
            watcher.contains("WatcherViewState::with_pending("),
            "the production watcher did not build a view with pending hides"
        );
        assert!(
            watcher.contains("        pending_hides,\n    )"),
            "the production watcher did not share its pending hide state"
        );
        assert!(
            watcher.contains("Arc::clone(&state.pending_window_hides)"),
            "the production watcher did not bind the shared hide state"
        );
        assert!(
            watcher.contains("view.set_devserver_id("),
            "the production watcher did not scope pending hides to its devserver id"
        );
    }

    #[test]
    fn a_feed_frame_dispatches_pending_hide_posts() {
        const WIRING_RS: &str = include_str!("window_watcher_wiring.rs");
        let frame = source_region(
            WIRING_RS,
            "\n                let first_snapshot = !saw_snapshot;",
            "\n                feed.write_frame(windows, set.tmux_connections);",
        );
        assert!(
            frame.contains("pending_hide_posts_for_feed_snapshot("),
            "the feed frame did not select pending hide posts"
        );
        assert!(
            frame.contains("crate::spawn_pending_window_hide_post("),
            "the feed frame did not dispatch pending hide posts"
        );
        assert!(
            frame.contains("&state.pending_window_hides,"),
            "the feed frame did not read the shared hide state"
        );
    }

    #[test]
    fn a_pending_hide_retry_posts_hidden_true() {
        const MAIN_RS: &str = include_str!("main.rs");
        let post = source_region(
            MAIN_RS,
            "\npub(crate) fn spawn_pending_window_hide_post(",
            "\n/// Discard a devserver window",
        );
        assert!(
            post.contains("post_devserver_window_visibility(")
                && post.contains("&hide.window_id,")
                && post.contains("true,"),
            "the pending hide post did not ask the devserver to hide the window"
        );
        let shared_post = source_region(
            MAIN_RS,
            "\nasync fn post_devserver_window_visibility(",
            "\n/// Persist a window's `hidden` visibility",
        );
        assert!(
            shared_post.contains("devserver::set_window_visibility(conn, window_id, hidden)"),
            "the shared visibility post did not reach the devserver"
        );
    }

    /// The page's chords, the key bridge's chords and the page's Disconnect
    /// close a devserver window through `request_close_window`, whose close
    /// reaches the one function that decides between hiding the window and
    /// discarding its record. The command takes the Wry types, so the seam is
    /// read as text; the tests above drive the decision.
    #[test]
    fn request_close_window_closes_a_devserver_window_through_its_decision() {
        const MAIN_RS: &str = include_str!("main.rs");
        let command = source_region(
            MAIN_RS,
            "\nasync fn request_close_window(",
            "\nasync fn close_window_with_page(",
        );
        assert!(
            command.contains("close_window_with_page(app, window, Some(page)).await")
                && command.contains("close_window_with_page(app, window, None).await"),
            "request_close_window does not pass the devserver reading to its close"
        );
        let close = source_region(
            MAIN_RS,
            "\nasync fn close_window_with_page(",
            "\nfn close_devserver_window<",
        );
        let devserver_arm = close
            .split("if closing.starts_with(\"lib-\") {")
            .nth(1)
            .expect("the close has an arm for a devserver window")
            .split('}')
            .next()
            .expect("the devserver arm ends");
        assert!(
            devserver_arm.contains("return close_devserver_window(&app, &window, page);"),
            "the close of a devserver window does not reach close_devserver_window"
        );
    }

    #[test]
    fn devserver_window_close_records_pending_delete_before_destroy() {
        const MAIN_RS: &str = include_str!("main.rs");
        let close = source_region(
            MAIN_RS,
            "\nfn close_devserver_window<",
            "\nfn hide_window_from_close_confirm(",
        );
        let lib_branch = close
            .split("record_for_native_label(&label)")
            .nth(1)
            .expect("devserver close branch exists");
        let pending = lib_branch
            .find("pending_window_deletes")
            .expect("records the pending delete");
        let bury = lib_branch
            .find("view.bury(&label)")
            .expect("suppresses a racing reconcile");
        let attempt = lib_branch
            .find("spawn_pending_window_delete_attempt")
            .expect("starts the first delete attempt");
        let destroy = lib_branch
            .find("window.destroy()")
            .expect("destroys the webview");
        assert!(pending < bury);
        assert!(bury < attempt);
        assert!(attempt < destroy);
        assert!(!lib_branch.contains("view.unbury"));

        let runner = source_region(
            MAIN_RS,
            "\npub(crate) fn spawn_pending_window_delete_attempt(",
            "\nasync fn discard_devserver_window_by_id(",
        );
        assert!(runner.contains("PendingDeleteFinish::Exhausted"));
        assert!(runner.contains("It remains closed for this desktop session."));
    }

    #[test]
    fn down_devserver_serves_no_launcher_rows_until_recovery() {
        // A DOWN devserver (control script exited, or the workspace poll finds
        // the transport unreachable) must serve NO workspace or window rows to
        // the launcher: every affordance on them (open / hide / on / off)
        // needs the connection that is gone. The caches survive underneath so
        // recovery restores the rows without a refetch, and bridge label
        // resolution keeps working for the native windows that stay open on
        // the reconnect overlay.
        use chan_server::DevserverFeedSource;
        let feed = DevserverFeed::default();
        let snapshot = Arc::new(Mutex::new(
            vec![chan_server::WindowRecord {
                window_id: "w-1".into(),
                library_id: "lib-fed".into(),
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
            }]
            .into(),
        ));
        feed.register_windows("ds-1".to_string(), snapshot);
        feed.set_workspaces(
            "ds-1".to_string(),
            vec![chan_server::LauncherWorkspace {
                workspace_id: "notes".into(),
                path: "/remote/notes".into(),
                label: "notes".into(),
                on: true,
                library_id: Some("lib-fed".into()),
                devserver_id: Some("ds-1".into()),
                prefix: "notes".into(),
                status: Default::default(),
                error: None,
            }],
        );
        assert_eq!(feed.windows().len(), 1);
        assert_eq!(feed.workspaces().len(), 1);
        // Down hides every launcher row for the devserver...
        assert!(feed.set_down("ds-1", true));
        assert!(feed.windows().is_empty());
        assert!(feed.workspaces().is_empty());
        // ...while bridge ops still resolve the live native labels.
        assert_eq!(feed.window_labels(), vec!["lib-fed::w-1".to_string()]);
        // Recovery restores the cached rows in place.
        assert!(feed.set_down("ds-1", false));
        assert_eq!(feed.windows().len(), 1);
        assert_eq!(feed.workspaces().len(), 1);
        // forget (full teardown) clears the flag so a reconnect starts clean.
        feed.set_down("ds-1", true);
        feed.forget("ds-1");
        assert!(
            !feed.set_down("ds-1", false),
            "forget must clear the down flag",
        );
    }

    #[test]
    fn a_locally_buried_window_cannot_say_who_holds_a_socket() {
        use chan_server::DevserverFeedSource;
        let feed = DevserverFeed::default();
        let buried = chan_server::WindowRecord {
            window_id: "buried".into(),
            library_id: "lib-fed".into(),
            kind: chan_server::WindowKind::Terminal,
            title: "Terminal".into(),
            ordinal: 1,
            label: String::new(),
            workspace_path: None,
            prefix: "/terminal".into(),
            token: "test-token".into(),
            persisted: true,
            connected: true,
            holders: Some(vec!["desktop-a".into()]),
            active_transfer: false,
            control: false,
            tmux: None,
            hidden: false,
            origin: chan_server::WindowOrigin::Native,
            start_terminal: false,
            native_terminal: None,
        };
        let other = chan_server::WindowRecord {
            window_id: "other".into(),
            holders: Some(vec!["desktop-b".into()]),
            ..buried.clone()
        };
        feed.register_windows(
            "ds-1".into(),
            Arc::new(Mutex::new(vec![buried.clone(), other].into())),
        );
        assert!(feed.set_buried(&window_watcher::native_label(&buried), true));
        let rows = feed.windows();
        let buried_row = rows
            .iter()
            .find(|row| row.window_id == "buried")
            .expect("buried row");
        let other_row = rows
            .iter()
            .find(|row| row.window_id == "other")
            .expect("other row");
        assert!(!buried_row.connected, "a local bury clears connected");
        assert_eq!(
            buried_row.holders, None,
            "a local bury cannot say who holds the page"
        );
        assert_eq!(
            other_row.holders,
            Some(vec!["desktop-b".into()]),
            "the other window keeps its holders"
        );
    }

    #[test]
    fn devserver_url_token_reads_t_only() {
        assert_eq!(
            devserver_url_token("http://127.0.0.1:8787/?t=tok_abc").as_deref(),
            Some("tok_abc")
        );
        assert_eq!(
            devserver_url_token("http://127.0.0.1:8787/?token=tok_abc"),
            None
        );
    }

    #[test]
    fn quit_is_gated_behind_a_confirmation_while_windows_exist() {
        // Cmd+Q / Quit must prompt while any SPA window (open or
        // buried) exists. The confirmation runs BEFORE any exit is
        // requested (`request_quit` behind the custom chan-quit item):
        // the macOS PREDEFINED Quit exits through a flow prevent_exit
        // cannot reliably stop, so it must be stripped and replaced.
        // concat! so the pins don't match this test's source.
        const MAIN_RS: &str = include_str!("main.rs");
        // The custom item exists with the Cmd+Q accelerator and routes
        // to request_quit; the predefined one is stripped by text.
        assert!(MAIN_RS.contains(concat!("fn request", "_quit(app: &tauri::AppHandle)")));
        assert!(MAIN_RS.contains(concat!("accelerator(\"CmdOrCtrl", "+Q\")")));
        assert!(MAIN_RS.contains(concat!("text.contains(", "\"quit\")")));
        // The ExitRequested backstop still guards non-menu exit paths.
        assert!(MAIN_RS.contains(concat!("RunEvent::Exit", "Requested { api, .. }")));
        assert!(MAIN_RS.contains(concat!("api.prevent", "_exit();")));
        assert!(MAIN_RS.contains(concat!("quit_", "confirmed.load")));
    }

    #[test]
    fn the_launcher_has_no_window_of_its_own() {
        // The launcher is a webview inside each SPA window, toggled over its
        // content (launcher_panel.rs): no `main` window is built at boot,
        // nothing shows one, and no launcher geometry is captured. concat! so
        // the absence pins don't match this test's own source.
        const MAIN_RS: &str = include_str!("main.rs");
        let (production, _) = MAIN_RS
            .split_once("\n#[cfg(test)]\nmod tests {")
            .expect("the test module separates the production code");
        for gone in [
            concat!("WebviewWindowBuilder::new(app, ", "\"main\""),
            concat!("show_window(", "app, \"main\")"),
            concat!("show_window(", "&app, \"main\")"),
            concat!("show_window(", "_app, \"main\")"),
            concat!("fn capture", "_launcher_geometry"),
            concat!("LAUNCHER_", "WINDOW_TITLE"),
            concat!("fn ", "next_launcher_label"),
        ] {
            assert!(!production.contains(gone), "{gone} must be gone");
        }
        // What replaced it: the View item routes by focus, a Dock click with
        // no visible window opens a terminal, and a boot that restores
        // nothing opens one too.
        assert!(production.contains("\"view-toggle-launcher\" => {"));
        assert!(production.contains("launcher_panel::toggle_for_menu(app, invoked_for);"));
        assert!(production.contains(concat!("accelerator(\"CmdOrCtrl", "+P\")")));
        assert!(production.contains("has_visible_windows: false,"));
        assert!(production.contains("async fn ensure_boot_window(state: Arc<AppState>)"));
        assert!(production.contains("ensure_boot_window(Arc::clone(&state_for_restore)).await"));
        assert!(production.contains("launcher_panel::toggle_launcher_panel,"));
    }

    #[test]
    fn the_last_window_closing_exits_the_desktop() {
        // Tauri requests an exit when the last native window is destroyed;
        // with no launcher window to keep the process alive, the open == 0
        // branch runs the clean shutdown on every platform.
        const MAIN_RS: &str = include_str!("main.rs");
        let (production, _) = MAIN_RS
            .split_once("\n#[cfg(test)]\nmod tests {")
            .expect("the test module separates the production code");
        let exit_arm = source_region(
            production,
            "RunEvent::ExitRequested { api, .. } => {",
            "RunEvent::Exit => {",
        );
        assert!(exit_arm.contains("if open == 0 {"));
        assert!(exit_arm.contains("begin_normal_shutdown(_app.clone(), ShutdownAction::Exit(0))"));
        // A shown record the watcher has not opened yet holds the exit back.
        assert!(exit_arm.contains("if window_on_its_way(_app) {"));
        assert!(exit_arm.contains("schedule_exit_when_nothing_opened(_app.clone());"));
    }

    /// The close prompt's Hide on chan's last shown window, while a hidden
    /// window's terminal lives, answers the guard's sentence and buries
    /// nothing; with another shown window the same Hide buries it.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_close_prompts_hide_of_the_last_shown_window_is_refused_and_buries_nothing() {
        let desk = last_window::tests::Desk::new().await;
        desk.window("local::w-shown");
        let url = desk
            .embedded()
            .open_terminal_with_command("true".into())
            .await
            .unwrap()
            .0;
        desk.embedded()
            .spawn_terminal_for_tests(&url, Some("w-hidden"))
            .await;
        let refused = hide_from_close_confirm(desk.app.handle(), "local::w-shown");
        assert!(
            matches!(&refused, Err(sentence) if sentence.starts_with("this is chan's last shown window: hiding it")),
            "got {refused:?}"
        );
        assert!(
            desk.state.buried_snapshot().is_empty(),
            "a refused hide buried the window"
        );
        assert_eq!(
            last_window::check_window(
                desk.app.handle(),
                "local::w-shown",
                last_window::Gesture::Close
            )
            .err(),
            refused_close_sentence(1),
            "the prompt's Close asks the same guard"
        );

        desk.window("local::w-other");
        assert_eq!(
            hide_from_close_confirm(desk.app.handle(), "local::w-shown"),
            Ok(())
        );
        assert_eq!(
            desk.state
                .buried_snapshot()
                .into_iter()
                .map(|(label, _)| label)
                .collect::<Vec<_>>(),
            ["local::w-shown"]
        );
    }

    fn refused_close_sentence(others: usize) -> Option<String> {
        last_window::refusal(
            last_window::Gesture::Close,
            &last_window::Reading {
                others_shown: 0,
                live: others,
                own: 0,
            },
        )
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn off_mac_the_menubar_lives_on_the_launcher_alone() {
        const MAIN_RS: &str = include_str!("main.rs");
        // The launcher menu item says what it does.
        assert!(MAIN_RS.contains("\"New Standalone Terminal\""));
        // The per-window-kind menu machinery is gone: no workspace
        // hamburger-mirror menu, no owned terminal/control shapes, and no
        // label-encoded id namespaces to route them. concat! so the
        // absence pins don't match this test's own source.
        for gone in [
            concat!("build_workspace", "_menu"),
            concat!("WS_NEW_WINDOW_MENU_ID", "_PREFIX"),
            concat!("WS_CLOSE_WINDOW_MENU_ID", "_PREFIX"),
            concat!("WS_OPEN_IN_BROWSER_MENU_ID", "_PREFIX"),
            concat!("WORKSPACE_CMD_MENU_ID", "_PREFIX"),
            concat!("wsc", "md:"),
            concat!("parse_workspace_cmd_menu", "_id"),
            concat!("dispatch_to_workspace", "_window"),
        ] {
            assert!(!MAIN_RS.contains(gone), "{gone} must be gone");
        }
    }

    #[test]
    fn handoff_registration_responds_before_the_gateway_probe() {
        const MAIN_RS: &str = include_str!("main.rs");
        // The CLI blocks ~3s on DevserverRegistered: the register fn must
        // stay SYNC (the handoff closure builds the response as soon as it
        // returns) with the is-this-a-gateway probe on a detached task.
        // What this pins is that the response can never WAIT on the probe -
        // not a literal happens-before between the write and the task's
        // first poll - which is the property the handoff contract needs.
        assert!(
            !MAIN_RS.contains(concat!("async fn register_devserver", "_from_handoff")),
            "the handoff registration must not become async"
        );
        let reg = source_region(
            MAIN_RS,
            "\nfn register_devserver_from_handoff(",
            "\n/// Open a workspace in a native window",
        );
        assert!(reg.contains("discover_gateway"));
        assert!(reg.contains("convert_devserver_row_to_gateway"));
        // Nothing awaits before the spawn: the probe and the conversion
        // live entirely inside the detached task.
        let spawn = reg
            .find("tauri::async_runtime::spawn")
            .expect("the registration spawns its detached task");
        let before_spawn = &reg[..spawn];
        assert!(!before_spawn.contains(".await"));
        assert!(!before_spawn.contains("discover_gateway"));
    }

    #[test]
    fn synthesized_dispatch_runs_before_the_persisted_row_lookup() {
        const MAIN_RS: &str = include_str!("main.rs");
        // A gw: id must route to the gateway manager BEFORE the persisted
        // vec is consulted: synthesized rows are never in the config, so a
        // lookup-first order would answer "no devserver" for every one.
        let inner = source_region(
            MAIN_RS,
            "\nasync fn connect_devserver_impl_inner(",
            "\npub(crate) async fn open_devserver_workspace_impl(",
        );
        let dispatch = inner
            .find("parse_synthesized_id")
            .expect("gw: dispatch present");
        // Anchor the lookup on its unique error literal (rustfmt splits
        // `cfg.devservers` across lines inside this fn, so the field
        // access itself is not greppable here).
        let lookup = inner
            .find(r#"format!("no devserver {id}")"#)
            .expect("persisted-row lookup present");
        assert!(
            dispatch < lookup,
            "gw: dispatch must precede the persisted-row lookup"
        );
    }

    #[tokio::test]
    async fn gateway_backstop_probe_fires_once_per_row_per_run() {
        // The one-time flag is load-bearing: the probe must never become a
        // per-connect cost (its removal from the connect path is what the
        // dispatch rework bought).
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        {
            let cfg = config::Config {
                devservers: vec![config::Devserver {
                    id: "ds1".to_string(),
                    // An unroutable dial so the detached probe fails fast.
                    url: "http://127.0.0.1:1".to_string(),
                    script: String::new(),
                    label: String::new(),
                    token: String::new(),
                    added_at: 0,
                    auto_hide_control: false,
                    gateway_owner: None,
                    gateway_devserver_id: None,
                }],
                ..Default::default()
            };
            store.lock().unwrap().save(&cfg).unwrap();
        }
        let state = Arc::new(AppState::with_store(store));
        let app = tauri::test::mock_app();
        assert!(
            spawn_gateway_backstop_probe(app.handle(), &state, "ds1"),
            "the first failure spawns the probe"
        );
        assert!(
            !spawn_gateway_backstop_probe(app.handle(), &state, "ds1"),
            "a second failure for the same row never re-probes"
        );
        assert!(
            spawn_gateway_backstop_probe(app.handle(), &state, "ds2"),
            "other rows keep their own one-shot"
        );
    }

    /// The seam neither the route test nor the transport test reaches: the
    /// bridge handler that turns the devserver's answer into this devserver's
    /// launcher row. The route test builds its own row and asserts that literal
    /// back, so a handler that stopped carrying the row up would leave every
    /// other test green while every real turn-on answered 204.
    #[tokio::test]
    async fn set_devserver_workspace_on_impl_carries_the_row_for_an_on_only() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = axum::Router::new().route(
            "/api/devserver/workspaces/{*rest}",
            axum::routing::post(|| async {
                axum::Json(serde_json::json!({
                    "prefix": "/notes",
                    "path": "/home/alice/notes",
                    "label": "notes",
                    "on": true,
                    "status": "unavailable",
                    "error": "root is gone",
                    "token": "tenant-token",
                }))
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let state = empty_state();
        state.devservers.set(
            "ds1".to_string(),
            devserver::DevserverConn {
                host: "127.0.0.1".into(),
                port: addr.port(),
                token: "devserver-token".into(),
                name: "test".into(),
                gateway: None,
            },
        );

        let outcome =
            set_devserver_workspace_on_impl(&state, "ds1".into(), "notes".into(), true, false)
                .await
                .expect("a turn-on against a reachable devserver");
        let chan_server::SetWorkspaceOnOutcome::Done { workspace } = outcome else {
            panic!("a turn-on that mounted is Done");
        };
        let row = workspace.expect("an on carries the devserver's row up");
        assert_eq!(
            row.devserver_id.as_deref(),
            Some("ds1"),
            "tagged with the devserver it came from"
        );
        assert_eq!(row.prefix, "notes", "the launcher slug drops the slash");
        assert_eq!(row.workspace_id, "notes");
        assert!(row.on, "a degraded mount stays on");
        assert_eq!(row.status, chan_server::WorkspaceStatus::Unavailable);
        assert_eq!(row.error.as_deref(), Some("root is gone"));

        // The same devserver answers an off with an entry too; the off route has
        // no use for it, so the bridge must not carry one up.
        let outcome =
            set_devserver_workspace_on_impl(&state, "ds1".into(), "notes".into(), false, true)
                .await
                .expect("a forced off against a reachable devserver");
        let chan_server::SetWorkspaceOnOutcome::Done { workspace } = outcome else {
            panic!("a forced off that unmounted is Done");
        };
        assert!(workspace.is_none(), "an off carries no row");

        server.abort();
    }

    /// The split between a refusal and a failure, which nothing else pins. A
    /// local devserver's toggle is best-effort, so a failure it reports is
    /// absorbed into a success and the route answers 204. A 409 is not a
    /// failure of that kind: the devserver declined this request and said why,
    /// so the sentence has to reach the caller. Folding the refusal arm into
    /// the failure arm below leaves every other test green.
    #[tokio::test]
    async fn a_local_devserver_refusal_is_not_absorbed_into_a_success() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = axum::Router::new().route(
            "/api/devserver/workspaces/{*rest}",
            axum::routing::post(|| async {
                (
                    axum::http::StatusCode::CONFLICT,
                    "workspace is open in another Chan process",
                )
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        {
            let cfg = config::Config {
                devservers: vec![config::Devserver {
                    id: "ds1".to_string(),
                    url: format!("http://127.0.0.1:{}", addr.port()),
                    // No connect script is what makes it local, and local is
                    // what turns a reported failure into a success.
                    script: String::new(),
                    label: String::new(),
                    token: String::new(),
                    added_at: 0,
                    auto_hide_control: false,
                    gateway_owner: None,
                    gateway_devserver_id: None,
                }],
                ..Default::default()
            };
            store.lock().unwrap().save(&cfg).unwrap();
        }
        let state = Arc::new(AppState::with_store(store));
        state.devservers.set(
            "ds1".to_string(),
            devserver::DevserverConn {
                host: "127.0.0.1".into(),
                port: addr.port(),
                token: "devserver-token".into(),
                name: "test".into(),
                gateway: None,
            },
        );
        assert!(
            devserver_is_local(&state, "ds1"),
            "fixture: the leniency only applies to a local devserver"
        );

        let error =
            set_devserver_workspace_on_impl(&state, "ds1".into(), "notes".into(), true, false)
                .await
                .expect_err("a refusal is not a success");
        assert_eq!(error, "workspace is open in another Chan process");

        server.abort();
    }

    fn empty_state() -> Arc<AppState> {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        std::mem::forget(dir);
        Arc::new(AppState::with_store(store))
    }

    #[test]
    fn shared_rostered_policy_requires_exact_persisted_trust() {
        let state = empty_state();
        let gateway_id = "gw-feedface";
        let owner = "bob";
        let devserver_id = "d".repeat(64);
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
                wireguard_enrolled_key: None,
                wireguard_enrollment: None,
                wireguard_cleanup: None,
                wireguard_hosts: Vec::new(),
            });
            store.save(&cfg).unwrap();
        }
        let discovery = devserver::GatewayDiscovery {
            kind: "chan-gateway".into(),
            api_version: 1,
            identity_origin: "https://id.example.test".into(),
            desktop_authorize_url: "https://id.example.test/desktop/authorize".into(),
            desktop_entry_url: "https://id.example.test/desktop/v1/devserver/entry".into(),
            devserver_proxy_origin: "https://devserver.example.test".into(),
            devserver_proxy_host_depth: 2,
            roster_url: Some("https://id.example.test/desktop/v1/devservers".into()),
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
                proxy_origin: Some("https://bob--d.p1.devserver.example.test".into()),
            }],
        );

        assert_eq!(
            require_rostered_native_policy(&state, gateway_id, owner, &devserver_id).unwrap_err(),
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
        assert!(require_rostered_native_policy(&state, gateway_id, owner, &devserver_id).is_ok());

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
        use tauri::Listener;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let stub = axum::Router::new().route(
            "/desktop/v1/devserver/entry",
            axum::routing::post(|| async { axum::http::StatusCode::UNAUTHORIZED }),
        );
        let server = tokio::spawn(async move {
            axum::serve(listener, stub).await.unwrap();
        });
        let state = empty_state();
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
                wireguard_enrolled_key: None,
                wireguard_enrollment: None,
                wireguard_cleanup: None,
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
                desktop_authorize_url: format!("{origin}/desktop/authorize"),
                desktop_entry_url: format!("{origin}/desktop/v1/devserver/entry"),
                devserver_proxy_origin: "https://proxy.chan.app".into(),
                devserver_proxy_host_depth: 2,
                roster_url: Some(format!("{origin}/desktop/v1/devservers")),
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
        // connect_rostered_devserver retains this same row lock across the call.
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
        let message = result
            .unwrap()
            .expect_err("401 refuses the row connect")
            .message();
        assert!(message.contains("sign-in is no longer valid"), "{message}");
        tokio::time::timeout(std::time::Duration::from_secs(5), signals.recv())
            .await
            .expect("401 must start the gateway cascade before the row lock is released")
            .expect("the gateway change listener remains live");
        assert!(
            state.gateway_manager.view(gateway_id).is_none(),
            "401 must invalidate the gateway runtime"
        );
        assert!(
            auth::test_gateway_pats()
                .lock()
                .unwrap()
                .contains_key(&origin),
            "the cascade waits behind the caller's row lock before clearing its PAT"
        );
        drop(guard);
        // The first cascade has invalidated already. This runtime-less cascade
        // joins its teardown, so the assertion observes the first one's clear.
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
        assert!(
            !auth::test_gateway_pats()
                .lock()
                .unwrap()
                .contains_key(&origin),
            "401 must clear the rejected PAT"
        );
        assert!(state.gateway_manager.view(gateway_id).is_none());
        server.abort();
    }

    /// A rostered row whose entry mint answers devserver_offline fails the
    /// connect AND emits a clean devserver-sourced info notice (the gateway
    /// checks liveness before authorization, so dark shared rows land here
    /// too).
    #[tokio::test]
    async fn offline_rostered_row_notices_and_fails_the_connect() {
        use tauri::Listener;
        // A gateway whose entry endpoint always answers the offline reason.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let stub = axum::Router::new().route(
            "/desktop/v1/devserver/entry",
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
        let state = empty_state();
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
                wireguard_enrolled_key: None,
                wireguard_enrollment: None,
                wireguard_cleanup: None,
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
                desktop_authorize_url: format!("{origin}/desktop/authorize"),
                desktop_entry_url: format!("{origin}/desktop/v1/devserver/entry"),
                devserver_proxy_origin: "https://proxy.chan.app".into(),
                devserver_proxy_host_depth: 2,
                roster_url: Some(format!("{origin}/desktop/v1/devservers")),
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
        crate::auth::test_gateway_pats().lock().unwrap().insert(
            origin.clone(),
            crate::auth::StoredPat {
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

        let result = rostered_conn(
            app.handle(),
            &state,
            &format!("gw:feedface:alice:{ds64}"),
            "gw-feedface",
            "alice",
            &ds64,
        )
        .await;
        let message = result
            .expect_err("offline entry fails the connect")
            .message();
        assert!(message.contains("not currently connected"), "{message}");
        // The notice went out synchronously before the Err returned.
        let payload = rx.try_recv().expect("offline notice emitted");
        let notice: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(notice["kind"], "info");
        assert_eq!(notice["source"]["type"], "devserver");
        // No roster label was seeded: the source label falls back to the
        // 12-char devserver-id prefix; the entry body's label ("lap")
        // rides the human message instead.
        assert_eq!(notice["source"]["label"], "dddddddddddd");
        assert_eq!(notice["title"], "Devserver offline");
        assert!(
            notice["message"].as_str().unwrap().contains("lap"),
            "{payload}"
        );
        server.abort();
    }

    /// The legacy-migration summary parks until the first launcher page
    /// load narrates it, once; marker-clearing-only outcomes stay silent.
    #[test]
    fn migration_summary_parks_until_narrated_once() {
        use tauri::Listener;
        let state = empty_state();
        *state.gateway_migration.lock().unwrap() = Some(config::GatewayMigration {
            created: Vec::new(),
            converted_rows: 2,
            cleared_marker_rows: 0,
        });
        let app = tauri::test::mock_app();
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        app.listen(gateway::LAUNCHER_NOTICE, move |event| {
            let _ = tx.send(event.payload().to_string());
        });

        assert!(
            narrate_parked_migration(app.handle(), &state),
            "a converted-rows outcome narrates"
        );
        let payload = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("migration notice emitted after the grace");
        let notice: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(notice["title"], "Gateways migrated");
        assert!(
            notice["message"].as_str().unwrap().starts_with("2 gateway"),
            "{payload}"
        );
        // The park is one-shot.
        assert!(!narrate_parked_migration(app.handle(), &state));

        // Marker clearing alone changes nothing the user can see: silent.
        *state.gateway_migration.lock().unwrap() = Some(config::GatewayMigration {
            created: Vec::new(),
            converted_rows: 0,
            cleared_marker_rows: 1,
        });
        assert!(!narrate_parked_migration(app.handle(), &state));
    }

    /// How many times the host's pace a handoff may take past the CLI's
    /// reply budget. A handoff's own work is a few durable writes and hops,
    /// which the pace times, so on a host whose disk or CPU is slow the
    /// allowance grows with that work; on an idle host it is a few
    /// milliseconds, and a handoff that waits past the budget reds.
    const PACE_FACTOR: u32 = 4;

    /// How long this host takes, at the moment, for what a handoff does
    /// besides any wait on a root: three durable writes through the writer
    /// the registry and the overlay save with (a forget saves those two and
    /// the window records), on a blocking thread reached from a thread of
    /// its own through `runtime`.
    fn reply_pace(runtime: &tokio::runtime::Handle) -> std::time::Duration {
        let dir = tempfile::tempdir().expect("pace dir");
        let path = dir.path().to_path_buf();
        let runtime = runtime.clone();
        let started = std::time::Instant::now();
        std::thread::spawn(move || {
            runtime.block_on(async move {
                tokio::task::spawn_blocking(move || {
                    for name in ["config.toml", "workspaces.json", "windows.json"] {
                        chan_workspace::fs_ops::atomic_write(&path.join(name), b"pace")
                            .expect("a durable write");
                    }
                })
                .await
                .expect("the durable writes")
            })
        })
        .join()
        .expect("the pace thread");
        started.elapsed()
    }

    /// Time `handoff`, with the host's pace taken before and after it and
    /// the slower kept, so a load that changes during the run weighs on the
    /// pace as on the handoff. Answers its output, how long it took and
    /// that pace.
    fn timed_against_the_pace<T>(
        runtime: &tokio::runtime::Handle,
        handoff: impl FnOnce() -> T,
    ) -> (T, std::time::Duration, std::time::Duration) {
        let before = reply_pace(runtime);
        let started = std::time::Instant::now();
        let output = handoff();
        let took = started.elapsed();
        (output, took, before.max(reply_pace(runtime)))
    }

    /// Assert that a handoff that took `took` answered within the CLI's
    /// `budget`, past it by at most [`PACE_FACTOR`] times the host's `pace`.
    #[track_caller]
    fn assert_within_reply_budget(
        what: &str,
        took: std::time::Duration,
        budget: std::time::Duration,
        pace: std::time::Duration,
    ) {
        eprintln!("{what}: took {took:?}; budget {budget:?}; pace {pace:?}");
        assert!(
            took <= budget + pace * PACE_FACTOR,
            "{what} took {took:?}, past the CLI's reply budget of {budget:?} and \
             {PACE_FACTOR} times the host's pace of {pace:?}"
        );
    }

    /// The desktop paths that act on one local workspace while another
    /// registered root's filesystem hangs under
    /// `chan_workspace::paths::root_stall`.
    mod hung_root {
        use super::*;
        use chan_workspace::paths::root_stall;

        const RESTORE_CAP: usize = 4;

        /// How long an operation that needs only healthy roots may take. Far
        /// above any such operation's cost on a loaded host; one that waits on
        /// the hung root never finishes, so the bound only decides how soon the
        /// test reports it.
        const HEALTHY_ROOT_BOUND: std::time::Duration = std::time::Duration::from_secs(30);

        /// A desktop with `other` mounted and `hung` registered after it. The
        /// registry lists the latest registration first, so a walk of the
        /// rows in order meets the hung root first. A workspace overlay is
        /// installed for the on-set snapshot.
        struct HungRootDesktop {
            state: Arc<AppState>,
            /// The roots the two registry rows store.
            hung: PathBuf,
            other: PathBuf,
            _dirs: [tempfile::TempDir; 3],
        }

        impl HungRootDesktop {
            /// The desktop and the runtime its tenant runs on, which the
            /// caller keeps until the desktop is dropped.
            fn new() -> (tokio::runtime::Runtime, Self) {
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                    .expect("test runtime");
                let config = tempfile::tempdir().expect("config dir");
                let hung = tempfile::tempdir().expect("hung root");
                let other = tempfile::tempdir().expect("other root");
                let library = chan_workspace::Library::open_at(config.path().join("config.toml"))
                    .expect("library");
                let other_root = library
                    .register_workspace(other.path())
                    .expect("register the other root")
                    .root_path;
                let embedded =
                    runtime.block_on(embedded::EmbeddedServer::for_tests(library.clone()));
                embedded.install_workspace_overlay_for_tests(config.path().join("workspaces.json"));
                runtime
                    .block_on(embedded.open_workspace(other_root.to_str().expect("utf-8 root")))
                    .expect("mount the other root");
                embedded
                    .workspace_overlay()
                    .expect("the overlay is installed")
                    .set(other_root.to_str().expect("utf-8 root"), true);
                library
                    .register_workspace(hung.path())
                    .expect("register the hung root");
                let stored: Vec<PathBuf> = library
                    .list_workspaces()
                    .into_iter()
                    .map(|row| row.root_path)
                    .collect();
                assert_eq!(
                    stored
                        .iter()
                        .map(|root| root.file_name())
                        .collect::<Vec<_>>(),
                    [hung.path().file_name(), other.path().file_name()],
                    "fixture: the hung root lists first"
                );
                let state = empty_state();
                assert!(state.embedded.set(embedded).is_ok(), "fresh state");
                let desktop = Self {
                    state,
                    hung: stored[0].clone(),
                    other: stored[1].clone(),
                    _dirs: [config, hung, other],
                };
                (runtime, desktop)
            }

            fn on_paths(&self) -> Vec<String> {
                self.state
                    .embedded()
                    .and_then(|embedded| embedded.workspace_overlay())
                    .expect("the overlay is installed")
                    .on_paths()
            }

            fn wait_for_release(&self, runtime: &tokio::runtime::Runtime) {
                let host = self.state.embedded().expect("embedded").host_for_tests();
                let notify = host.library_change_notify();
                runtime.block_on(async {
                    tokio::time::timeout(std::time::Duration::from_secs(60), async {
                        loop {
                            let changed = notify.notified();
                            tokio::pin!(changed);
                            changed.as_mut().enable();
                            if !host.answer_root_still_releasing(&self.other) {
                                break;
                            }
                            changed.await;
                        }
                    })
                    .await
                    .expect("the healthy workspace's teardown never released");
                });
                assert!(!host.is_workspace_mounted_by_key(&self.other));
            }
        }

        /// The on-set snapshot that a toggle, a close and a quit write reads
        /// no root's filesystem: a registered root that hangs holds it up for
        /// no other root and reads off.
        #[test]
        fn the_on_set_snapshot_does_not_wait_on_a_hung_root() {
            let (_runtime, desktop) = HungRootDesktop::new();
            let stall = root_stall::stall(&desktop.hung);
            let state = Arc::clone(&desktop.state);
            stall.finishes_beside("the on-set snapshot", HEALTHY_ROOT_BOUND, move || {
                persist_workspaces(&state)
            });
            assert_eq!(
                desktop.on_paths(),
                [desktop.other.to_string_lossy().into_owned()],
                "the snapshot is not the one mounted root"
            );
        }

        /// A local workspace window's id resolves past a hung root listed
        /// before the workspace it names.
        #[test]
        fn a_workspace_id_resolves_past_a_hung_root_listed_first() {
            let (_runtime, desktop) = HungRootDesktop::new();
            let wanted = chan_server::allocate_workspace_prefix(&desktop.other)
                .expect("the other root's id");
            let stall = root_stall::stall(&desktop.hung);
            let state = Arc::clone(&desktop.state);
            let resolved = stall.finishes_beside(
                "resolving another workspace's id",
                HEALTHY_ROOT_BOUND,
                move || local_workspace_path(state.embedded().expect("embedded"), Some(wanted)),
            );
            assert_eq!(resolved, Ok(desktop.other.to_string_lossy().into_owned()));
        }

        /// How long the CLI waits for the handoff's `Closed` reply: past it,
        /// `chan close` and `chan workspace forget` take the desktop for gone
        /// and fall back to the control socket.
        fn cli_reply_bound() -> std::time::Duration {
            chan_server::handoff::Request::CloseWorkspace {
                protocol: 0,
                cli_version: String::new(),
                workspace_path: String::new(),
                remove: false,
                discard_unsaved: false,
            }
            .reply_budget()
        }

        /// `chan close` of one workspace is answered while another registered
        /// root hangs. The handoff writes its `Closed` reply from what this
        /// returns, within the CLI's wait for it: past that budget by no more
        /// than the host's pace allows, so a loaded host that slows the
        /// close's own writes does not red it. The wall-clock bound only
        /// decides how soon a close that waits on the hung root reports.
        #[test]
        fn closing_a_workspace_answers_while_another_root_hangs() {
            let (runtime, desktop) = HungRootDesktop::new();
            let app = tauri::test::mock_app();
            let stall = root_stall::stall(&desktop.hung);
            let handle = runtime.handle().clone();
            let app_handle = app.handle().clone();
            let state = Arc::clone(&desktop.state);
            let other = desktop.other.clone();
            let (outcome, took, pace) = timed_against_the_pace(runtime.handle(), || {
                stall.finishes_beside("closing another workspace", HEALTHY_ROOT_BOUND, move || {
                    handle.block_on(close_workspace_from_handoff(
                        app_handle,
                        state,
                        other,
                        false,
                        chan_workspace::UnsavedText::Refuse,
                    ))
                })
            });
            let retry = format!(
                "closing {}: {}",
                desktop.other.display(),
                chan_server::WORKSPACE_STILL_RELEASING
            );
            assert!(
                outcome == Ok(chan_server::WorkspaceLifecycleOutcome::Completed)
                    || outcome == Err(retry),
                "the close neither completed nor reported its release in flight: {outcome:?}"
            );
            assert_within_reply_budget("the close", took, cli_reply_bound(), pace);
            assert_eq!(
                desktop.on_paths(),
                Vec::<String>::new(),
                "the closed workspace still reads on"
            );
            desktop.wait_for_release(&runtime);
        }

        #[test]
        fn a_close_reports_retry_until_its_held_workspace_releases() {
            held_workspace_reports_retry_within_the_cli_budget(false);
        }

        #[test]
        fn a_forget_reports_retry_until_its_held_workspace_releases() {
            held_workspace_reports_retry_within_the_cli_budget(true);
        }

        fn held_workspace_reports_retry_within_the_cli_budget(remove: bool) {
            let (runtime, desktop) = HungRootDesktop::new();
            let app = tauri::test::mock_app();
            let host = desktop.state.embedded().expect("embedded").host_for_tests();
            let held = host
                .live_workspace(&desktop.other)
                .expect("mounted workspace");
            let lock_dir = held.paths().lock.clone();
            let released = Arc::downgrade(&held);
            let stall = root_stall::stall(&desktop.hung);
            let handle = runtime.handle().clone();
            let app_handle = app.handle().clone();
            let state = Arc::clone(&desktop.state);
            let other = desktop.other.clone();
            let (outcome, took, pace) = timed_against_the_pace(runtime.handle(), || {
                stall.finishes_beside("closing a held workspace", HEALTHY_ROOT_BOUND, move || {
                    handle.block_on(close_workspace_from_handoff(
                        app_handle,
                        state,
                        other,
                        remove,
                        chan_workspace::UnsavedText::Refuse,
                    ))
                })
            });
            assert_eq!(
                outcome,
                Err(format!(
                    "{} {}: {}",
                    if remove { "removing" } else { "closing" },
                    desktop.other.display(),
                    chan_server::WORKSPACE_STILL_RELEASING
                ))
            );
            assert_within_reply_budget("the held close or forget", took, cli_reply_bound(), pace);
            assert!(host.answer_root_still_releasing(&desktop.other));
            assert!(
                desktop.on_paths().is_empty(),
                "the close must record off before answering retry"
            );
            assert!(!chan_workspace::lock::is_free(&lock_dir));
            drop(held);
            desktop.wait_for_release(&runtime);
            assert_eq!(released.strong_count(), 0);
            assert!(chan_workspace::lock::is_free(&lock_dir));
            assert_eq!(
                runtime.block_on(close_workspace_from_handoff(
                    app.handle().clone(),
                    Arc::clone(&desktop.state),
                    desktop.other.clone(),
                    false,
                    chan_workspace::UnsavedText::Refuse,
                )),
                Ok(chan_server::WorkspaceLifecycleOutcome::NotFound)
            );
        }

        /// `chan workspace forget` of one workspace is answered while another
        /// registered root hangs, and asks that root nothing: the removal
        /// finds the registry row by the path it stores.
        ///
        /// Asking the hung root nothing is what keeps the forget inside the
        /// CLI's reply budget however long that root hangs: none of the
        /// forget's time is the hung root's. A registry lookup of the hung
        /// root starts a probe that enters the stall, so asking it nothing
        /// also means no lookup waited on it. The rest of the forget's time is
        /// the healthy root's teardown and the registry writes, which a loaded
        /// host stretches, so the whole forget must fit the reply budget past
        /// it by no more than the host's pace allows, and the wall-clock bound
        /// only decides how soon a forget that waits on the hung root reports.
        #[test]
        fn forgetting_a_workspace_answers_while_another_root_hangs() {
            let (runtime, desktop) = HungRootDesktop::new();
            let app = tauri::test::mock_app();
            let stall = root_stall::stall(&desktop.hung);
            let handle = runtime.handle().clone();
            let app_handle = app.handle().clone();
            let state = Arc::clone(&desktop.state);
            let other = desktop.other.clone();
            let (outcome, took, pace) = timed_against_the_pace(runtime.handle(), || {
                stall.finishes_beside(
                    "forgetting another workspace",
                    HEALTHY_ROOT_BOUND,
                    move || {
                        handle.block_on(close_workspace_from_handoff(
                            app_handle,
                            state,
                            other,
                            true,
                            chan_workspace::UnsavedText::Refuse,
                        ))
                    },
                )
            });
            assert_eq!(
                outcome,
                Ok(chan_server::WorkspaceLifecycleOutcome::Completed)
            );
            assert_within_reply_budget("the forget", took, cli_reply_bound(), pace);
            assert_eq!(
                stall.entered(),
                Vec::<String>::new(),
                "the forget asked the hung root"
            );
            let registered: Vec<PathBuf> = desktop
                .state
                .embedded()
                .expect("embedded")
                .library()
                .list_workspaces()
                .into_iter()
                .map(|row| row.root_path)
                .collect();
            assert_eq!(
                registered,
                std::slice::from_ref(&desktop.hung),
                "the forget left its row"
            );
        }

        #[test]
        fn the_quit_drain_does_not_await_stalled_open_recovery() {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("runtime");
            let config = tempfile::tempdir().expect("config");
            let root = tempfile::tempdir().expect("root");
            let library = chan_workspace::Library::open_at(config.path().join("config.toml"))
                .expect("library");
            let stored = library
                .register_workspace(root.path())
                .expect("register")
                .root_path;
            let workspace = library.open_workspace(&stored).expect("seed workspace");
            workspace
                .report()
                .expect("persist a report to owe recovery");
            workspace.stop_open_recovery();
            let lock_dir = workspace.paths().lock.clone();
            drop(workspace);
            let (reached, release) =
                chan_workspace::workspace::arm_open_recovery_pause_for_test(stored.clone());
            let embedded = runtime.block_on(embedded::EmbeddedServer::for_tests(library));
            runtime
                .block_on(embedded.open_workspace(stored.to_str().expect("root text")))
                .expect("mount");
            reached
                .recv_timeout(HEALTHY_ROOT_BOUND)
                .expect("recovery reached its pause");
            let state = empty_state();
            assert!(state.embedded.set(embedded).is_ok(), "fresh state");
            let stall = root_stall::stall(&stored);
            release
                .send(())
                .expect("release recovery into the stalled root");
            assert!(
                stall.wait_entered(HEALTHY_ROOT_BOUND),
                "recovery did not reach the root stall"
            );
            state
                .shutdown_started
                .store(true, std::sync::atomic::Ordering::SeqCst);
            snapshot_workspaces(&state);
            let draining = Arc::clone(&state);
            let handle = runtime.handle().clone();
            // Five seconds for tenant tasks, five for teardown, and scheduling slack.
            stall.finishes_beside(
                "the quit drain with stalled open recovery",
                std::time::Duration::from_secs(15),
                move || handle.block_on(serve::stop_all(&draining)),
            );
            // The held writer lock proves quit left the stalled teardown behind.
            assert!(
                !chan_workspace::lock::is_free(&lock_dir),
                "quit awaited the recovery lock"
            );
            drop(stall);
            let deadline = std::time::Instant::now() + HEALTHY_ROOT_BOUND;
            while !chan_workspace::lock::is_free(&lock_dir) {
                assert!(
                    std::time::Instant::now() < deadline,
                    "released recovery kept the workspace lock"
                );
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }

        /// A quit while the boot restore waits on hung roots keeps on every
        /// row it has not finished: the held attempts and the rows still
        /// queued behind them. Nothing says the user wants them off.
        #[test]
        fn a_quit_during_a_restore_held_on_a_hung_root_keeps_its_rows_on() {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("test runtime");
            let config = tempfile::tempdir().expect("config dir");
            let mut dirs = Vec::with_capacity(RESTORE_CAP + 2);
            dirs.push(tempfile::tempdir().expect("first root"));
            for _ in 0..RESTORE_CAP {
                dirs.push(tempfile::tempdir().expect("hung root"));
            }
            dirs.push(tempfile::tempdir().expect("last root"));
            let library = chan_workspace::Library::open_at(config.path().join("config.toml"))
                .expect("library");
            let stored: Vec<String> = dirs
                .iter()
                .map(|dir| {
                    library
                        .register_workspace(dir.path())
                        .expect("register")
                        .root_path
                        .to_string_lossy()
                        .into_owned()
                })
                .collect();
            let embedded = runtime.block_on(embedded::EmbeddedServer::for_tests(library));
            embedded.install_workspace_overlay_for_tests(config.path().join("workspaces.json"));
            let overlay = Arc::clone(
                embedded
                    .workspace_overlay()
                    .expect("the overlay is installed"),
            );
            for path in &stored {
                overlay.set(path, true);
            }
            assert_eq!(overlay.on_paths(), stored, "fixture: the restore order");
            let state = empty_state();
            assert!(state.embedded.set(embedded).is_ok(), "fresh state");

            let stalls: Vec<_> = stored[1..=RESTORE_CAP]
                .iter()
                .map(root_stall::stall)
                .collect();
            let app = tauri::test::mock_app();
            let restoring = {
                let handle = runtime.handle().clone();
                let app_handle = app.handle().clone();
                let state = Arc::clone(&state);
                std::thread::spawn(move || {
                    let queued = queue_boot_restore(&state);
                    handle.block_on(restore_on_workspaces(app_handle, state, queued))
                })
            };
            assert!(
                stalls[0].wait_entered(std::time::Duration::from_secs(10)),
                "fixture: the restore never reached the hung root"
            );
            let embedded = state.embedded().expect("embedded");
            let mount_deadline = std::time::Instant::now() + HEALTHY_ROOT_BOUND;
            while !embedded.is_workspace_mounted_by_key(Path::new(&stored[0]))
                && std::time::Instant::now() < mount_deadline
            {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            assert!(
                embedded.is_workspace_mounted_by_key(Path::new(&stored[0])),
                "fixture: the restore did not mount the first root"
            );

            // What `begin_normal_shutdown` does before its drain task runs.
            state
                .shutdown_started
                .store(true, std::sync::atomic::Ordering::SeqCst);
            snapshot_workspaces(&state);
            let mut on = overlay.on_paths();
            on.sort();
            let mut expected = stored.clone();
            expected.sort();
            assert_eq!(
                on, expected,
                "a quit during the restore turned off the rows it had not finished"
            );

            // The drain, then the root answering: the restore's remaining
            // mounts are refused and it returns.
            runtime.block_on(serve::stop_all(&state));
            drop(stalls);
            restoring.join().expect("the restore thread");
        }

        #[test]
        fn a_row_behind_a_hung_root_is_served_while_it_is_held() {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("test runtime");
            let config = tempfile::tempdir().expect("config dir");
            let dirs = [
                tempfile::tempdir().expect("held root"),
                tempfile::tempdir().expect("healthy root"),
            ];
            let library = chan_workspace::Library::open_at(config.path().join("config.toml"))
                .expect("library");
            let stored: Vec<String> = dirs
                .iter()
                .map(|dir| {
                    library
                        .register_workspace(dir.path())
                        .expect("register")
                        .root_path
                        .to_string_lossy()
                        .into_owned()
                })
                .collect();
            let embedded = runtime.block_on(embedded::EmbeddedServer::for_tests(library));
            embedded.install_workspace_overlay_for_tests(config.path().join("workspaces.json"));
            let overlay = embedded.workspace_overlay().expect("overlay");
            for path in &stored {
                overlay.set(path, true);
            }
            assert_eq!(overlay.on_paths(), stored, "fixture: the restore order");
            let state = empty_state();
            assert!(state.embedded.set(embedded).is_ok(), "fresh state");
            let stall = root_stall::stall(&stored[0]);
            let app = tauri::test::mock_app();
            let restoring = {
                let handle = runtime.handle().clone();
                let app_handle = app.handle().clone();
                let state = Arc::clone(&state);
                std::thread::spawn(move || {
                    let queued = queue_boot_restore(&state);
                    handle.block_on(restore_on_workspaces(app_handle, state, queued))
                })
            };
            assert!(
                stall.wait_entered(std::time::Duration::from_secs(10)),
                "fixture: the restore never reached the held root"
            );
            let embedded = state.embedded().expect("embedded");
            let deadline = std::time::Instant::now() + HEALTHY_ROOT_BOUND;
            while !embedded.is_workspace_mounted_by_key(Path::new(&stored[1]))
                && std::time::Instant::now() < deadline
            {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            assert!(
                embedded.is_workspace_mounted_by_key(Path::new(&stored[1])),
                "the second row was not served while the first was held"
            );
            assert!(
                !embedded.is_workspace_mounted_by_key(Path::new(&stored[0])),
                "fixture: the held root mounted before release"
            );
            assert!(
                state.restore_pending.lock().unwrap().contains(&stored[0]),
                "the held attempt left the pending set"
            );
            drop(stall);
            restoring.join().expect("the restore thread");
        }

        #[test]
        fn four_rows_restore_at_once_and_the_next_when_one_ends() {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("test runtime");
            let config = tempfile::tempdir().expect("config dir");
            let dirs: Vec<_> = (0..RESTORE_CAP + 1)
                .map(|_| tempfile::tempdir().expect("root"))
                .collect();
            let library = chan_workspace::Library::open_at(config.path().join("config.toml"))
                .expect("library");
            let stored: Vec<String> = dirs
                .iter()
                .map(|dir| {
                    library
                        .register_workspace(dir.path())
                        .expect("register")
                        .root_path
                        .to_string_lossy()
                        .into_owned()
                })
                .collect();
            let embedded = runtime.block_on(embedded::EmbeddedServer::for_tests(library));
            embedded.install_workspace_overlay_for_tests(config.path().join("workspaces.json"));
            let overlay = embedded.workspace_overlay().expect("overlay");
            for path in &stored {
                overlay.set(path, true);
            }
            assert_eq!(overlay.on_paths(), stored, "fixture: the restore order");
            let state = empty_state();
            assert!(state.embedded.set(embedded).is_ok(), "fresh state");
            let mut stalls: Vec<_> = stored.iter().map(root_stall::stall).collect();
            let app = tauri::test::mock_app();
            let restoring = {
                let handle = runtime.handle().clone();
                let app_handle = app.handle().clone();
                let state = Arc::clone(&state);
                std::thread::spawn(move || {
                    let queued = queue_boot_restore(&state);
                    handle.block_on(restore_on_workspaces(app_handle, state, queued))
                })
            };
            for stall in stalls.iter().take(RESTORE_CAP) {
                assert!(
                    stall.wait_entered(HEALTHY_ROOT_BOUND),
                    "four rows were not admitted together"
                );
            }
            assert!(
                !stalls[RESTORE_CAP].wait_entered(std::time::Duration::from_secs(1)),
                "a fifth row started before a slot freed"
            );
            drop(stalls.remove(0));
            assert!(
                stalls[RESTORE_CAP - 1].wait_entered(HEALTHY_ROOT_BOUND),
                "the next row did not start when a slot freed"
            );
            for key in &stored[1..RESTORE_CAP] {
                assert!(
                    state.restore_pending.lock().unwrap().contains(key),
                    "another held attempt left the pending set"
                );
            }
            drop(stalls);
            restoring.join().expect("the restore thread");
        }

        /// Relinked and turned-off rows queued behind held roots in the boot
        /// restore. Unix: the relinked root is made with a symlink.
        #[cfg(unix)]
        mod held_restore {
            use super::*;

            /// A boot restore parked on held roots, with two rows queued behind
            /// them: `relinked`, whose root moved under a symlink after it was
            /// registered, and `plain`. Each field holds a row's stored root, the
            /// spelling its overlay on-row uses.
            struct HeldRestore {
                runtime: tokio::runtime::Runtime,
                state: Arc<AppState>,
                hung_roots: Vec<String>,
                relinked: String,
                plain: String,
                /// The path the relinked workspace is found at now.
                relinked_now: PathBuf,
                stalls: Vec<root_stall::RootStall>,
                restoring: Option<std::thread::JoinHandle<()>>,
                app: tauri::App<tauri::test::MockRuntime>,
                _dirs: Vec<tempfile::TempDir>,
            }

            impl HeldRestore {
                fn new() -> Self {
                    use std::os::unix::fs::symlink;

                    let runtime = tokio::runtime::Builder::new_multi_thread()
                        .worker_threads(2)
                        .enable_all()
                        .build()
                        .expect("test runtime");
                    let config = tempfile::tempdir().expect("config dir");
                    let hung_dirs: Vec<_> = (0..RESTORE_CAP)
                        .map(|_| tempfile::tempdir().expect("hung root"))
                        .collect();
                    let plain = tempfile::tempdir().expect("plain root");
                    let holder = tempfile::tempdir().expect("relinked holder");
                    let parent = holder.path().join("parent");
                    std::fs::create_dir_all(parent.join("ws")).expect("relinked root");
                    let library =
                        chan_workspace::Library::open_at(config.path().join("config.toml"))
                            .expect("library");
                    let stored = |root: &Path| {
                        library
                            .register_workspace(root)
                            .expect("register")
                            .root_path
                            .to_string_lossy()
                            .into_owned()
                    };
                    let hung_roots: Vec<_> =
                        hung_dirs.iter().map(|dir| stored(dir.path())).collect();
                    let relinked = stored(&parent.join("ws"));
                    let plain_root = stored(plain.path());
                    let moved = holder.path().join("moved");
                    std::fs::rename(&parent, &moved).expect("move the parent");
                    symlink(&moved, &parent).expect("link the old parent");
                    let embedded = runtime.block_on(embedded::EmbeddedServer::for_tests(library));
                    embedded
                        .install_workspace_overlay_for_tests(config.path().join("workspaces.json"));
                    let overlay = embedded
                        .workspace_overlay()
                        .expect("the overlay is installed");
                    for path in hung_roots.iter().chain([&relinked, &plain_root]) {
                        overlay.set(path, true);
                    }
                    let state = empty_state();
                    assert!(state.embedded.set(embedded).is_ok(), "fresh state");
                    let stalls: Vec<_> = hung_roots.iter().map(root_stall::stall).collect();
                    let app = tauri::test::mock_app();
                    let restoring = {
                        let handle = runtime.handle().clone();
                        let app_handle = app.handle().clone();
                        let state = Arc::clone(&state);
                        std::thread::spawn(move || {
                            let queued = queue_boot_restore(&state);
                            handle.block_on(restore_on_workspaces(app_handle, state, queued))
                        })
                    };
                    assert!(
                        stalls[0].wait_entered(HEALTHY_ROOT_BOUND),
                        "fixture: the restore never reached the hung root"
                    );
                    Self {
                        runtime,
                        state,
                        hung_roots,
                        relinked,
                        plain: plain_root,
                        relinked_now: moved.join("ws"),
                        stalls,
                        restoring: Some(restoring),
                        app,
                        _dirs: std::iter::once(config)
                            .chain(hung_dirs)
                            .chain([plain, holder])
                            .collect(),
                    }
                }

                fn embedded(&self) -> &embedded::EmbeddedServer {
                    self.state.embedded().expect("embedded")
                }

                /// What `begin_normal_shutdown` writes before its drain.
                fn quit(&self) -> Vec<String> {
                    self.state
                        .shutdown_started
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    snapshot_workspaces(&self.state);
                    let mut on = self
                        .embedded()
                        .workspace_overlay()
                        .expect("the overlay is installed")
                        .on_paths();
                    on.sort();
                    on
                }

                /// The launcher's off, which calls the host with the row's stored
                /// root.
                fn launcher_off(&self, stored: &str) {
                    self.runtime
                        .block_on(
                            self.embedded()
                                .close_workspace_root(Path::new(stored), false),
                        )
                        .expect("the launcher's off");
                }

                fn handoff_close(&self, path: &Path, remove: bool) {
                    self.runtime
                        .block_on(close_workspace_from_handoff(
                            self.app.handle().clone(),
                            Arc::clone(&self.state),
                            path.to_path_buf(),
                            remove,
                            chan_workspace::UnsavedText::Refuse,
                        ))
                        .expect("the handoff close");
                }

                /// Let the held roots answer and wait for the restore to return.
                fn release(&mut self) {
                    self.stalls.clear();
                    if let Some(restoring) = self.restoring.take() {
                        restoring.join().expect("the restore thread");
                    }
                }
            }

            impl Drop for HeldRestore {
                /// The restore holds a thread blocked on the runtime until the
                /// held roots answer, so it finishes before the runtime drops.
                fn drop(&mut self) {
                    self.stalls.clear();
                    if let Some(restoring) = self.restoring.take() {
                        let _ = restoring.join();
                    }
                }
            }

            fn sorted(mut paths: Vec<String>) -> Vec<String> {
                paths.sort();
                paths
            }

            /// `chan close` of a relinked workspace queued behind a hung root
            /// holds across a quit: the close's own snapshot and the quit's do
            /// not write it back on under the spelling its on-row used.
            #[test]
            fn a_handoff_close_of_a_queued_relinked_root_reads_off_after_a_quit() {
                let held = HeldRestore::new();
                held.handoff_close(&held.relinked_now, false);
                assert_eq!(
                    held.quit(),
                    sorted(
                        held.hung_roots
                            .iter()
                            .cloned()
                            .chain([held.plain.clone()])
                            .collect()
                    ),
                    "the closed relinked workspace reads on after the quit"
                );
            }

            /// The same for the launcher's off, which does not snapshot.
            #[test]
            fn a_launcher_off_of_a_queued_relinked_root_reads_off_after_a_quit() {
                let held = HeldRestore::new();
                held.launcher_off(&held.relinked);
                assert_eq!(
                    held.quit(),
                    sorted(
                        held.hung_roots
                            .iter()
                            .cloned()
                            .chain([held.plain.clone()])
                            .collect()
                    ),
                    "the relinked workspace turned off reads on after the quit"
                );
            }

            /// `chan workspace forget` of a relinked workspace queued behind a
            /// hung root leaves no on-row, so the next start has nothing of it
            /// to restore or fail to restore.
            #[test]
            fn a_forget_of_a_queued_relinked_root_leaves_no_row_to_restore() {
                let held = HeldRestore::new();
                held.handoff_close(&held.relinked_now, true);
                assert_eq!(
                    held.quit(),
                    sorted(
                        held.hung_roots
                            .iter()
                            .cloned()
                            .chain([held.plain.clone()])
                            .collect()
                    ),
                    "the forgotten relinked workspace is still on"
                );
            }

            /// How many lookups each stall has recorded so far.
            fn lookup_marks(stalls: &[root_stall::RootStall]) -> Vec<usize> {
                stalls
                    .iter()
                    .map(|stall| stall.lookup_waits().len())
                    .collect()
            }

            /// The registry lookups that gave up on any of `stalls` since
            /// `marks`, one entry per lookup however many of the stalls it
            /// gave up on, with the time each waited.
            fn lookups_since(
                stalls: &[root_stall::RootStall],
                marks: &[usize],
            ) -> Vec<(u64, std::time::Duration)> {
                let mut lookups: Vec<(u64, std::time::Duration)> = stalls
                    .iter()
                    .zip(marks)
                    .flat_map(|(stall, mark)| stall.lookup_waits().into_iter().skip(*mark))
                    .collect();
                lookups.sort_by_key(|(lookup, _)| *lookup);
                lookups.dedup_by_key(|(lookup, _)| *lookup);
                lookups
            }

            /// A handoff forget of the moved root makes at most one bounded
            /// registry lookup beside a stalled row, then removes the selected
            /// row and its managed state.
            ///
            /// The forget answers within the CLI's reply budget, past it by no
            /// more than the host's pace allows: the pace times the forget's
            /// own durable writes and a runtime hop on this host before and
            /// after, so a loaded host that slows them stretches the bound
            /// with them, while a wait on the stalled rows or any other wait
            /// that pushes the answer past the budget reds on an idle host.
            /// What the forget's lookups waited on the stalled rows is read
            /// off the clock where they gave up: one lookup, and its wait
            /// inside the budget. The wall-clock bound only decides how soon
            /// a forget that waits on a hung root without a bound reports.
            #[test]
            fn a_relinked_forget_answers_in_the_handoff_reply_budget() {
                let held = HeldRestore::new();
                let row = held
                    .embedded()
                    .library()
                    .list_workspaces()
                    .into_iter()
                    .find(|row| row.root_path == Path::new(&held.relinked))
                    .expect("the relinked row");
                let state_file = held
                    .embedded()
                    .library()
                    .workspace_paths_for_row(&row)
                    .sessions
                    .join("retire-this");
                std::fs::write(&state_file, b"retired workspace state").expect("plant state");
                let app = held.app.handle().clone();
                let state = Arc::clone(&held.state);
                let runtime = held.runtime.handle().clone();
                let path = held.relinked_now.clone();
                let marks = lookup_marks(&held.stalls);
                let (outcome, took, pace) = timed_against_the_pace(held.runtime.handle(), || {
                    held.stalls.first().expect("hung root").finishes_beside(
                        "forgetting the relinked root",
                        HEALTHY_ROOT_BOUND,
                        move || {
                            runtime.block_on(close_workspace_from_handoff(
                                app,
                                state,
                                path,
                                true,
                                chan_workspace::UnsavedText::Refuse,
                            ))
                        },
                    )
                });
                assert_eq!(
                    outcome,
                    Ok(chan_server::WorkspaceLifecycleOutcome::Completed)
                );
                let lookups = lookups_since(&held.stalls, &marks);
                assert!(
                    !lookups.is_empty(),
                    "fixture: the forget's lookup never waited on a stalled row"
                );
                assert_eq!(
                    lookups.len(),
                    1,
                    "the forget made {} registry lookups that gave up beside a stalled row: {lookups:?}",
                    lookups.len()
                );
                let waited: std::time::Duration = lookups.iter().map(|(_, waited)| *waited).sum();
                assert!(
                    waited < cli_reply_bound(),
                    "the forget's lookup waited {waited:?} on the stalled rows, past the reply budget of {:?}",
                    cli_reply_bound()
                );
                assert_within_reply_budget("the relinked forget", took, cli_reply_bound(), pace);
                assert!(
                    held.embedded()
                        .library()
                        .list_workspaces()
                        .iter()
                        .all(|row| row.root_path != Path::new(&held.relinked)),
                    "the relinked row is still registered"
                );
                let on = held.quit();
                assert!(!on.contains(&held.relinked));
                assert!(!state_file.exists(), "the removed row kept managed state");
            }

            /// A queued row turned off while the restore waited on an earlier
            /// root is not mounted when the restore reaches it.
            #[test]
            fn the_restore_skips_a_row_turned_off_while_it_waited() {
                let mut held = HeldRestore::new();
                let plain = held.plain.clone();
                let hung = held.hung_roots.clone();
                held.launcher_off(&plain);
                held.release();
                let embedded = held.embedded();
                for root in &hung {
                    assert!(
                        embedded.is_workspace_mounted_by_key(Path::new(root)),
                        "fixture: a hung root did not mount once it answered"
                    );
                }
                assert!(
                    !embedded.is_workspace_mounted_by_key(Path::new(&plain)),
                    "the restore mounted a row turned off while it waited"
                );
            }
        }
    }

    /// The window a handoff opens, stored under the registry row of the
    /// workspace it serves, the path the launcher nests the window under.
    /// Every test runs in its own chan home, where the local window registry
    /// the desktop mints into is installed.
    pub(crate) mod handoff_row {
        use super::*;
        use chan_workspace::paths::root_stall;

        /// A missing mint reports a hang; registry events order successful mints.
        const WINDOW_MINT_HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(60);

        fn own_home(test: &str) -> bool {
            embedded::in_own_chan_home(&format!("tests::handoff_row::{test}"))
        }

        /// How long a handoff beside a root that hangs may take before the
        /// test reports it. A handoff that asks the root nothing answers far
        /// inside it on a loaded host; one that waits on the root without a
        /// bound never answers, so this only decides how soon that reports.
        const HANDOFF_HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(30);

        /// How long the CLI waits for the handoff's `Opened` reply: past it,
        /// `chan serve` takes the desktop for gone.
        fn cli_reply_bound() -> std::time::Duration {
            chan_server::handoff::Request::OpenWorkspace {
                protocol: 0,
                cli_version: String::new(),
                workspace_path: String::new(),
            }
            .reply_budget()
        }

        /// A desktop over a library in the chan home, with the local window
        /// registry installed, and the runtime its host was built on.
        pub(crate) struct Desktop {
            pub(crate) state: Arc<AppState>,
            pub(crate) runtime: tokio::runtime::Runtime,
            library: chan_workspace::Library,
            pub(crate) app: tauri::App<tauri::test::MockRuntime>,
        }

        impl Desktop {
            pub(crate) fn new() -> Self {
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                    .expect("test runtime");
                let home = chan_workspace::paths::config_dir();
                let library =
                    chan_workspace::Library::open_at(home.join("config.toml")).expect("library");
                let embedded = runtime.block_on(async {
                    let embedded = embedded::EmbeddedServer::for_tests(library.clone()).await;
                    embedded.install_local_window_registry_for_tests();
                    embedded
                });
                let state = empty_state();
                assert!(state.embedded.set(embedded).is_ok(), "fresh state");
                Self {
                    state,
                    runtime,
                    library,
                    app: tauri::test::mock_app(),
                }
            }

            pub(crate) fn embedded(&self) -> &embedded::EmbeddedServer {
                self.state.embedded().expect("embedded")
            }

            /// Register `root` and answer the root its registry row stores.
            pub(crate) fn register(&self, root: &Path) -> PathBuf {
                self.library
                    .register_workspace(root)
                    .expect("register")
                    .root_path
            }

            /// Hand `path` off as `chan serve` does while the desktop runs.
            fn hand_off(&self, path: &Path) -> Result<(), String> {
                open_workspace_from_handoff(
                    self.app.handle().clone(),
                    Arc::clone(&self.state),
                    path.to_path_buf(),
                )
            }

            /// Mount the workspace whose registry row stores `stored` as the
            /// boot's restore does, keyed by that root.
            #[cfg(unix)]
            pub(crate) fn restore(&self, stored: &Path) {
                self.runtime
                    .block_on(serve::start(
                        self.app.handle().clone(),
                        Arc::clone(&self.state),
                        stored.to_string_lossy().into_owned(),
                        serve::WorkspaceOpenMode::RestoreOnly,
                    ))
                    .expect("restore the workspace");
            }

            /// Every workspace window's path in the registry, the ones the
            /// live feed hides included.
            pub(crate) fn window_paths(&self) -> Vec<PathBuf> {
                self.embedded()
                    .workspace_window_paths_for_tests()
                    .into_iter()
                    .map(|(_, path)| PathBuf::from(path))
                    .collect()
            }

            /// Read the registry after each mint, registering before the snapshot
            /// so a window created between the snapshot and the wait is not lost.
            fn wait_for_windows(&self, count: usize) -> Vec<(String, String)> {
                let notify = self
                    .embedded()
                    .host_for_tests()
                    .window_registry()
                    .expect("the local window registry is installed")
                    .change_notify();
                self.runtime.block_on(async {
                    tokio::time::timeout(WINDOW_MINT_HANG_GUARD, async {
                        loop {
                            let changed = notify.notified();
                            tokio::pin!(changed);
                            changed.as_mut().enable();
                            let windows = self.embedded().workspace_window_paths_for_tests();
                            if windows.len() >= count {
                                return windows;
                            }
                            changed.await;
                        }
                    })
                    .await
                    .unwrap_or_else(|_| panic!("the handoff never minted {count} windows"))
                })
            }

            /// The window `window_id` as the live feed serves it, if it does.
            fn in_feed(&self, window_id: &str) -> Option<chan_server::WindowRecord> {
                self.embedded()
                    .local_window_records()
                    .into_iter()
                    .find(|record| record.window_id == window_id)
            }

            #[cfg(unix)]
            fn served_keys(&self) -> Vec<String> {
                self.state.serves.lock().unwrap().iter().cloned().collect()
            }

            /// The registry row that stores `root`, if one does.
            #[cfg(unix)]
            fn row(&self, root: &Path) -> Option<chan_workspace::KnownWorkspace> {
                self.library
                    .list_workspaces()
                    .into_iter()
                    .find(|row| row.root_path == root)
            }

            /// The paths the workspace overlay has on, once
            /// [`RelinkedOnto`] installed it.
            #[cfg(unix)]
            fn on_paths(&self) -> Vec<String> {
                self.embedded()
                    .workspace_overlay()
                    .expect("the overlay is installed")
                    .on_paths()
            }
        }

        /// A root registered at `holder/parent/ws` whose parent then moved
        /// to `holder/moved` and was linked back under its old name, so its
        /// registry row stores a path that resolves elsewhere now.
        #[cfg(unix)]
        pub(crate) struct Relinked {
            /// The root the registry row stores.
            pub(crate) stored: PathBuf,
            /// The path it resolves to now, which `chan serve` sends.
            pub(crate) now: PathBuf,
            _holder: tempfile::TempDir,
        }

        #[cfg(unix)]
        impl Relinked {
            pub(crate) fn register(desktop: &Desktop) -> Self {
                let holder = tempfile::tempdir().expect("holder");
                let parent = holder.path().join("parent");
                std::fs::create_dir_all(parent.join("ws")).expect("root");
                let stored = desktop.register(&parent.join("ws"));
                let moved = holder.path().join("moved");
                std::fs::rename(&parent, &moved).expect("move the parent");
                std::os::unix::fs::symlink(&moved, &parent).expect("link the old parent");
                let now = std::fs::canonicalize(&stored).expect("the stored root resolves");
                assert_ne!(now, stored, "fixture: the stored root resolves to itself");
                Self {
                    stored,
                    now,
                    _holder: holder,
                }
            }
        }

        /// A second workspace, registered, restored, on and with one window,
        /// whose folder the old parent of a mounted [`Relinked`] root is then
        /// pointed at, so the root that root's registry row stores resolves
        /// to the second workspace's folder.
        #[cfg(unix)]
        struct RelinkedOnto {
            other: PathBuf,
            _holder: tempfile::TempDir,
        }

        #[cfg(unix)]
        impl RelinkedOnto {
            fn relink(desktop: &Desktop, root: &Relinked) -> Self {
                desktop.embedded().install_workspace_overlay_for_tests(
                    chan_workspace::paths::config_dir().join("workspaces.json"),
                );
                let holder = tempfile::tempdir().expect("holder of the other workspace");
                std::fs::create_dir_all(holder.path().join("ws")).expect("the other root");
                let other = desktop.register(&holder.path().join("ws"));
                desktop.restore(&other);
                desktop
                    .embedded()
                    .mint_workspace_window(&other)
                    .expect("a window of the other workspace");
                let overlay = desktop.embedded().workspace_overlay().expect("overlay");
                for on in [&root.stored, &other] {
                    overlay.set(&on.to_string_lossy(), true);
                }
                let link = root.stored.parent().expect("the linked parent");
                std::fs::remove_file(link).expect("unlink the old parent");
                std::os::unix::fs::symlink(holder.path(), link)
                    .expect("point the old parent at the other workspace");
                assert_eq!(
                    std::fs::canonicalize(&root.stored).expect("the stored root resolves"),
                    other,
                    "fixture: the stored root resolves to the other workspace"
                );
                Self {
                    other,
                    _holder: holder,
                }
            }

            /// The other workspace is registered, mounted, on and has its
            /// window after the forget that answered `outcome`.
            fn assert_untouched<T: std::fmt::Debug>(&self, desktop: &Desktop, outcome: &T) {
                assert!(
                    desktop.row(&self.other).is_some(),
                    "the forget unregistered another workspace: {outcome:?}"
                );
                assert!(
                    desktop.embedded().is_workspace_mounted_by_key(&self.other),
                    "the forget closed another workspace: {outcome:?}"
                );
                assert!(
                    desktop.window_paths().contains(&self.other),
                    "the forget removed another workspace's window: {outcome:?}"
                );
                assert!(
                    desktop
                        .on_paths()
                        .contains(&self.other.to_string_lossy().into_owned()),
                    "the forget turned another workspace off: {outcome:?}"
                );
            }
        }

        /// A relinked root handed off by the path it resolves to, as `chan
        /// serve` sends it, is served and stored under its registry row's
        /// root, at the prefix derived from that root.
        #[cfg(unix)]
        #[test]
        fn a_relinked_roots_handed_off_window_is_stored_under_its_row() {
            if !own_home("a_relinked_roots_handed_off_window_is_stored_under_its_row") {
                return;
            }
            let desktop = Desktop::new();
            let root = Relinked::register(&desktop);
            desktop
                .hand_off(&root.now)
                .expect("the handoff is accepted");
            let windows = desktop.wait_for_windows(1);
            let (window_id, path) = &windows[0];
            assert_eq!(
                Path::new(path),
                root.stored,
                "the handed-off window is not stored under its registry row"
            );
            let stored = root.stored.to_string_lossy().into_owned();
            assert_eq!(
                desktop.served_keys(),
                std::slice::from_ref(&stored),
                "the desktop does not key the workspace by its registry row"
            );
            let record = desktop
                .in_feed(window_id)
                .expect("the window is in the feed");
            assert_eq!(
                record.prefix,
                format!("/{}", serve::workspace_window_prefix(&stored)),
                "the workspace is not served at the prefix of its registry row"
            );
        }

        /// A handoff of a relinked root the boot restored mints its window
        /// under the row's root before it answers, while the root stops
        /// answering: the host knows the workspace by the path the handoff
        /// names, and nothing asks the root. It answers within the CLI's
        /// reply budget, past it by no more than the host's pace allows; the
        /// wall-clock bound only decides how soon a handoff that waits on the
        /// root reports.
        #[cfg(unix)]
        #[test]
        fn a_restored_relinked_roots_handoff_mints_under_its_row_while_it_hangs() {
            if !own_home("a_restored_relinked_roots_handoff_mints_under_its_row_while_it_hangs") {
                return;
            }
            let desktop = Desktop::new();
            let root = Relinked::register(&desktop);
            desktop.restore(&root.stored);
            let stall = root_stall::stall(&root.stored);
            let app = desktop.app.handle().clone();
            let state = Arc::clone(&desktop.state);
            let path = root.now.clone();
            let (answer, took, pace) = timed_against_the_pace(desktop.runtime.handle(), || {
                stall.finishes_beside(
                    "handing off a mounted root that hangs",
                    HANDOFF_HANG_GUARD,
                    move || open_workspace_from_handoff(app, state, path),
                )
            });
            assert_eq!(answer, Ok(()));
            assert_within_reply_budget("the handoff", took, cli_reply_bound(), pace);
            assert_eq!(
                desktop.window_paths(),
                std::slice::from_ref(&root.stored),
                "the handoff did not mint its window under the registry row before it answered"
            );
        }

        /// A root handed off before it exists, under a symlinked parent, is
        /// created and its window stored under the root its new registry row
        /// stores, which is what the window feed finds it by.
        #[cfg(unix)]
        #[test]
        fn a_root_handed_off_under_a_symlinked_parent_before_it_exists_is_in_the_feed() {
            if !own_home(
                "a_root_handed_off_under_a_symlinked_parent_before_it_exists_is_in_the_feed",
            ) {
                return;
            }
            let desktop = Desktop::new();
            let holder = tempfile::tempdir().expect("holder");
            std::fs::create_dir(holder.path().join("real")).expect("real parent");
            std::os::unix::fs::symlink(holder.path().join("real"), holder.path().join("link"))
                .expect("link the parent");
            let typed = holder.path().join("link").join("new");
            desktop.hand_off(&typed).expect("the handoff is accepted");
            let windows = desktop.wait_for_windows(1);
            let (window_id, path) = &windows[0];
            assert!(
                desktop.in_feed(window_id).is_some(),
                "the window of a root the handoff created is not in the feed; it stores {path}"
            );
            let rows: Vec<PathBuf> = desktop
                .library
                .list_workspaces()
                .into_iter()
                .map(|row| row.root_path)
                .collect();
            assert_eq!(
                rows,
                [PathBuf::from(path)],
                "the window is not stored under its new registry row"
            );
        }

        /// A handoff by another spelling of a mounted root, through a symlink
        /// to its parent, opens one more window under its registry row.
        #[cfg(unix)]
        #[test]
        fn a_handoff_by_another_spelling_of_a_mounted_root_opens_a_window() {
            if !own_home("a_handoff_by_another_spelling_of_a_mounted_root_opens_a_window") {
                return;
            }
            let desktop = Desktop::new();
            let holder = tempfile::tempdir().expect("holder");
            std::fs::create_dir_all(holder.path().join("real").join("ws")).expect("root");
            std::os::unix::fs::symlink(holder.path().join("real"), holder.path().join("alias"))
                .expect("link the parent");
            let stored = desktop.register(&holder.path().join("real").join("ws"));
            desktop
                .hand_off(&stored)
                .expect("the first handoff is accepted");
            desktop.wait_for_windows(1);
            desktop
                .hand_off(&holder.path().join("alias").join("ws"))
                .expect("the second handoff is accepted");
            let paths: Vec<PathBuf> = desktop
                .wait_for_windows(2)
                .into_iter()
                .map(|(_, path)| PathBuf::from(path))
                .collect();
            assert_eq!(
                paths,
                [stored.clone(), stored],
                "a handoff by another spelling did not open a window under the row"
            );
        }

        /// A handoff after the launcher turned the workspace off mounts it
        /// again and opens a window there: the launcher's off goes to the
        /// host and leaves the desktop's own map of what it serves alone.
        #[test]
        fn a_handoff_after_the_launchers_off_mounts_the_workspace_and_opens_a_window() {
            if !own_home(
                "a_handoff_after_the_launchers_off_mounts_the_workspace_and_opens_a_window",
            ) {
                return;
            }
            let desktop = Desktop::new();
            let root = tempfile::tempdir().expect("root");
            let stored = desktop.register(root.path());
            desktop
                .hand_off(&stored)
                .expect("the first handoff is accepted");
            desktop.wait_for_windows(1);
            let off = desktop
                .runtime
                .block_on(desktop.embedded().close_workspace_root(&stored, false))
                .expect("the launcher's off");
            assert!(
                off.completed(),
                "fixture: the launcher's off did not close the workspace: {off:?}"
            );
            desktop
                .hand_off(&stored)
                .expect("the second handoff is accepted");
            let windows = desktop.wait_for_windows(2);
            assert!(
                desktop.embedded().is_root_mounted(&stored),
                "the handoff after the launcher's off did not mount the workspace"
            );
            assert!(
                desktop.in_feed(&windows[1].0).is_some(),
                "the window the handoff opened is not in the feed"
            );
        }

        /// A forget handed to the desktop purges a relinked root's windows
        /// stored under either of its paths: the path it resolves to, where an
        /// earlier build stored them, and its registry row's root.
        #[cfg(unix)]
        #[test]
        fn a_forget_purges_a_relinked_roots_windows_under_both_paths() {
            if !own_home("a_forget_purges_a_relinked_roots_windows_under_both_paths") {
                return;
            }
            let desktop = Desktop::new();
            let root = Relinked::register(&desktop);
            desktop.restore(&root.stored);
            for path in [&root.now, &root.stored] {
                desktop
                    .embedded()
                    .mint_window(
                        chan_server::WindowKind::Workspace,
                        Some(path.to_string_lossy().into_owned()),
                    )
                    .expect("mint a window");
            }
            assert_eq!(
                desktop.window_paths(),
                [root.now.clone(), root.stored.clone()],
                "fixture: one window under each path"
            );
            let outcome = desktop.runtime.block_on(close_workspace_from_handoff(
                desktop.app.handle().clone(),
                Arc::clone(&desktop.state),
                root.now.clone(),
                true,
                chan_workspace::UnsavedText::Refuse,
            ));
            assert_eq!(
                outcome,
                Ok(chan_server::WorkspaceLifecycleOutcome::Completed)
            );
            assert_eq!(
                desktop.window_paths(),
                Vec::<PathBuf>::new(),
                "the forget left windows of the workspace behind"
            );
        }

        /// A forget handed to the desktop by the folder a restored workspace
        /// is mounted from, after the path its registry row stores was pointed
        /// at another registered workspace, leaves that other workspace as it
        /// was and removes the one whose folder it names.
        #[cfg(unix)]
        #[test]
        fn a_forget_of_a_restored_root_relinked_to_another_workspace_leaves_that_workspace() {
            if !own_home(
                "a_forget_of_a_restored_root_relinked_to_another_workspace_leaves_that_workspace",
            ) {
                return;
            }
            let desktop = Desktop::new();
            let root = Relinked::register(&desktop);
            desktop.restore(&root.stored);
            let onto = RelinkedOnto::relink(&desktop, &root);
            assert_eq!(
                desktop
                    .row(&root.stored)
                    .expect("fixture: the root is registered")
                    .cached_canonical_path(),
                root.stored,
                "fixture: a registration resolved the row again after the restore"
            );

            let outcome = desktop.runtime.block_on(close_workspace_from_handoff(
                desktop.app.handle().clone(),
                Arc::clone(&desktop.state),
                root.now.clone(),
                true,
                chan_workspace::UnsavedText::Refuse,
            ));

            onto.assert_untouched(&desktop, &outcome);
            assert!(
                !desktop.embedded().is_workspace_mounted_by_key(&root.now),
                "the forget left the workspace it names mounted: {outcome:?}"
            );
            // The mounted folder identifies the runtime whose stored root
            // selects the row to unregister without resolving that root.
            assert!(
                desktop.row(&root.stored).is_none()
                    && !desktop
                        .on_paths()
                        .contains(&root.stored.to_string_lossy().into_owned()),
                "the forget left the workspace it names registered or on: {outcome:?}"
            );
            assert!(
                !desktop.window_paths().contains(&root.stored),
                "the forget left a window under the workspace's stored root: {outcome:?}"
            );
            assert_eq!(
                outcome,
                Ok(chan_server::WorkspaceLifecycleOutcome::Completed)
            );
        }

        #[cfg(unix)]
        #[test]
        fn a_handoff_forget_by_a_stored_root_relinked_to_another_workspace_keeps_the_other() {
            if !own_home(
                "a_handoff_forget_by_a_stored_root_relinked_to_another_workspace_keeps_the_other",
            ) {
                return;
            }
            let desktop = Desktop::new();
            let root = Relinked::register(&desktop);
            desktop.restore(&root.stored);
            let onto = RelinkedOnto::relink(&desktop, &root);

            let outcome = desktop.runtime.block_on(close_workspace_from_handoff(
                desktop.app.handle().clone(),
                Arc::clone(&desktop.state),
                root.stored.clone(),
                true,
                chan_workspace::UnsavedText::Refuse,
            ));

            onto.assert_untouched(&desktop, &outcome);
            assert!(desktop.row(&root.stored).is_none(), "{outcome:?}");
            assert!(!desktop.embedded().is_workspace_mounted_by_key(&root.now));
            assert_eq!(
                outcome,
                Ok(chan_server::WorkspaceLifecycleOutcome::Completed)
            );
        }

        /// A forget handed to the desktop refuses while the workspace's
        /// editor recovery store holds a record: the workspace stays
        /// registered with its record, and the answer names the store and
        /// the record. One that discards the text, as `chan workspace forget
        /// --discard-unsaved` hands it over, goes ahead.
        #[cfg(unix)]
        #[test]
        fn a_handoff_forget_refuses_over_unsaved_text_unless_it_discards() {
            if !own_home("a_handoff_forget_refuses_over_unsaved_text_unless_it_discards") {
                return;
            }
            let desktop = Desktop::new();
            let root = tempfile::tempdir().expect("root");
            let stored = desktop.register(root.path());
            let store = desktop
                .library
                .workspace_paths_for(&stored)
                .expect("registered")
                .editor_sessions;
            let record = store.join("v1/documents/a.md.json");
            std::fs::create_dir_all(record.parent().unwrap()).expect("record dir");
            std::fs::write(&record, b"recovery record").expect("record");

            let refused = desktop.runtime.block_on(close_workspace_from_handoff(
                desktop.app.handle().clone(),
                Arc::clone(&desktop.state),
                stored.clone(),
                true,
                chan_workspace::UnsavedText::Refuse,
            ));
            match &refused {
                Err(message) => assert!(
                    message.contains(store.to_str().unwrap())
                        && message.contains("v1/documents/a.md.json"),
                    "{message}"
                ),
                other => panic!("the forget over a record answered {other:?}"),
            }
            assert!(record.is_file(), "the refused forget wiped the record");
            assert!(
                desktop.row(&stored).is_some(),
                "the refused forget unregistered"
            );

            let discarded = desktop.runtime.block_on(close_workspace_from_handoff(
                desktop.app.handle().clone(),
                Arc::clone(&desktop.state),
                stored.clone(),
                true,
                chan_workspace::UnsavedText::Discard,
            ));
            assert_eq!(
                discarded,
                Ok(chan_server::WorkspaceLifecycleOutcome::Completed)
            );
            assert!(desktop.row(&stored).is_none());
            assert!(!record.exists(), "the forget that discards kept the record");
        }

        /// A forget handed to the desktop that the host refuses once it has
        /// closed the workspace leaves the workspace closed, so the desktop
        /// no longer counts it among its serves. A record in the store before
        /// the forget refuses it before the close; this one reaches the store
        /// during the removal, past its close and before its wipe, which the
        /// stall of its unregister holds.
        #[cfg(unix)]
        #[test]
        fn a_handoff_forget_refused_after_its_close_drops_the_serve() {
            if !own_home("a_handoff_forget_refused_after_its_close_drops_the_serve") {
                return;
            }
            let desktop = Desktop::new();
            let root = tempfile::tempdir().expect("root");
            let stored = desktop.register(root.path());
            desktop.restore(&stored);
            let key = stored.to_string_lossy().into_owned();
            assert!(
                desktop.served_keys().contains(&key),
                "fixture: the restore serves the workspace"
            );
            let record = desktop
                .library
                .workspace_paths_for(&stored)
                .expect("registered")
                .editor_sessions
                .join("v1/documents/a.md.json");
            let stall = chan_workspace::paths::root_stall::stall_matching(
                &stored,
                &[chan_workspace::paths::root_stall::UNREGISTER_WORKSPACE],
            );
            let forget = desktop.runtime.spawn(close_workspace_from_handoff(
                desktop.app.handle().clone(),
                Arc::clone(&desktop.state),
                stored.clone(),
                true,
                chan_workspace::UnsavedText::Refuse,
            ));
            assert!(
                stall.wait_entered(std::time::Duration::from_secs(10)),
                "fixture: the forget reached its unregister"
            );
            std::fs::create_dir_all(record.parent().unwrap()).expect("record dir");
            std::fs::write(&record, b"recovery record").expect("record");
            // The step asks the root more than once: end the stall whole.
            drop(stall);
            let refused = desktop.runtime.block_on(forget).expect("the forget's task");
            assert!(
                matches!(&refused, Err(message) if chan_server::answers_unsaved_text(message)),
                "the CLI would not read the refusal as one over unsaved text: {refused:?}"
            );
            assert!(record.is_file(), "the refused forget wiped the record");
            assert!(
                !desktop.embedded().is_workspace_mounted_by_key(&stored),
                "fixture: the host closed the workspace before it refused"
            );
            assert!(
                !desktop.served_keys().contains(&key),
                "the desktop still counts a closed workspace among its serves"
            );
        }

        /// A close handed to the desktop that fails once it has taken the
        /// workspace down, as one whose teardown outlasts its bound while
        /// something still holds the workspace, leaves the workspace closed,
        /// so the desktop no longer counts it among its serves, as a removal
        /// that fails after its close does.
        #[cfg(unix)]
        #[test]
        fn a_handoff_close_that_fails_after_its_close_drops_the_serve() {
            if !own_home("a_handoff_close_that_fails_after_its_close_drops_the_serve") {
                return;
            }
            let desktop = Desktop::new();
            let root = tempfile::tempdir().expect("root");
            let stored = desktop.register(root.path());
            desktop.restore(&stored);
            let key = stored.to_string_lossy().into_owned();
            assert!(
                desktop.served_keys().contains(&key),
                "fixture: the restore serves the workspace"
            );
            let held = desktop
                .embedded()
                .host_for_tests()
                .live_workspace(&stored)
                .expect("fixture: the mounted workspace");
            let closed = desktop.runtime.block_on(close_workspace_from_handoff(
                desktop.app.handle().clone(),
                Arc::clone(&desktop.state),
                stored.clone(),
                false,
                chan_workspace::UnsavedText::Refuse,
            ));
            let mounted = desktop.embedded().is_workspace_mounted_by_key(&stored);
            let served = desktop.served_keys().contains(&key);
            drop(held);
            assert!(
                closed.is_err() && !mounted,
                "fixture: the close failed after it took the workspace down: {closed:?}"
            );
            assert!(
                !served,
                "the desktop still counts a closed workspace among its serves"
            );
        }

        #[cfg(unix)]
        #[test]
        fn a_handoff_removal_of_a_workspace_still_open_here_answers_releasing() {
            if !own_home("a_handoff_removal_of_a_workspace_still_open_here_answers_releasing") {
                return;
            }
            let desktop = Desktop::new();
            let root = tempfile::tempdir().expect("root");
            let stored = desktop.register(root.path());
            let held = desktop
                .library
                .open_workspace(&stored)
                .expect("hold the workspace");
            let answer = desktop.runtime.block_on(close_workspace_from_handoff(
                desktop.app.handle().clone(),
                Arc::clone(&desktop.state),
                stored,
                true,
                chan_workspace::UnsavedText::Refuse,
            ));
            assert!(
                matches!(answer, Err(ref message) if message.ends_with(chan_server::WORKSPACE_STILL_RELEASING)),
                "{answer:?}"
            );
            drop(held);
        }

        /// The same forget of a root that a handoff mounted, whose registration
        /// resolved the path the handoff sent, forgets it and leaves the other
        /// workspace as it was.
        #[cfg(unix)]
        #[test]
        fn a_forget_of_a_handed_off_root_relinked_to_another_workspace_forgets_it() {
            if !own_home("a_forget_of_a_handed_off_root_relinked_to_another_workspace_forgets_it") {
                return;
            }
            let desktop = Desktop::new();
            let root = Relinked::register(&desktop);
            desktop
                .hand_off(&root.now)
                .expect("the handoff is accepted");
            desktop.wait_for_windows(1);
            let onto = RelinkedOnto::relink(&desktop, &root);

            let outcome = desktop.runtime.block_on(close_workspace_from_handoff(
                desktop.app.handle().clone(),
                Arc::clone(&desktop.state),
                root.now.clone(),
                true,
                chan_workspace::UnsavedText::Refuse,
            ));

            onto.assert_untouched(&desktop, &outcome);
            assert!(
                !desktop.embedded().is_workspace_mounted_by_key(&root.now),
                "the forget left the workspace it names mounted: {outcome:?}"
            );
            assert!(
                desktop.row(&root.stored).is_none(),
                "the forget left the workspace it names registered: {outcome:?}"
            );
            assert_eq!(
                outcome,
                Ok(chan_server::WorkspaceLifecycleOutcome::Completed)
            );
        }

        /// A missing component cannot be crossed by `..` to name a stored row.
        #[cfg(unix)]
        #[test]
        fn a_forget_past_a_dotdot_over_a_missing_directory_keeps_the_row() {
            if !own_home("a_forget_past_a_dotdot_over_a_missing_directory_keeps_the_row") {
                return;
            }
            let desktop = Desktop::new();
            let holder = tempfile::tempdir().expect("holder");
            let base = std::fs::canonicalize(holder.path()).expect("canonical holder");
            let root = base.join("a/b");
            std::fs::create_dir_all(&root).expect("root");
            let stored = desktop.register(&root);
            desktop.restore(&stored);
            let given = base.join("a/missing/../b");
            assert!(std::fs::canonicalize(&given).is_err(), "fixture resolves");

            let outcome = desktop.runtime.block_on(close_workspace_from_handoff(
                desktop.app.handle().clone(),
                Arc::clone(&desktop.state),
                given,
                true,
                chan_workspace::UnsavedText::Refuse,
            ));

            assert_eq!(
                outcome,
                Ok(chan_server::WorkspaceLifecycleOutcome::NotFound),
                "a missing parent must not name the stored row"
            );
            assert!(desktop.row(&stored).is_some(), "the stored row was removed");
            assert!(
                desktop.embedded().is_workspace_mounted_by_key(&stored),
                "the workspace was unmounted"
            );
        }

        /// A plain directory can be crossed by `..` to name a stored row.
        #[cfg(unix)]
        #[test]
        fn a_forget_past_a_dotdot_over_a_plain_directory_names_the_row() {
            if !own_home("a_forget_past_a_dotdot_over_a_plain_directory_names_the_row") {
                return;
            }
            let desktop = Desktop::new();
            let holder = tempfile::tempdir().expect("holder");
            let base = std::fs::canonicalize(holder.path()).expect("canonical holder");
            let root = base.join("a/b");
            std::fs::create_dir_all(&root).expect("root");
            std::fs::create_dir(base.join("a/plain")).expect("plain parent");
            let stored = desktop.register(&root);
            desktop.restore(&stored);
            let given = base.join("a/plain/../b");
            assert_eq!(std::fs::canonicalize(&given).unwrap(), stored);

            let outcome = desktop.runtime.block_on(close_workspace_from_handoff(
                desktop.app.handle().clone(),
                Arc::clone(&desktop.state),
                given,
                true,
                chan_workspace::UnsavedText::Refuse,
            ));

            assert_eq!(
                outcome,
                Ok(chan_server::WorkspaceLifecycleOutcome::Completed),
                "a plain parent should name the stored row"
            );
            assert!(desktop.row(&stored).is_none(), "the stored row remains");
            assert!(
                !desktop.embedded().is_workspace_mounted_by_key(&stored),
                "the workspace remains mounted"
            );
        }

        /// A forget handed to the desktop of a restored workspace whose stored
        /// root resolves nowhere, named by the folder it is mounted from,
        /// closes the workspace and removes its registry row.
        #[cfg(unix)]
        #[test]
        fn a_forget_of_a_restored_root_that_resolves_nowhere_removes_it() {
            if !own_home("a_forget_of_a_restored_root_that_resolves_nowhere_removes_it") {
                return;
            }
            let desktop = Desktop::new();
            let root = Relinked::register(&desktop);
            desktop.restore(&root.stored);
            let link = root.stored.parent().expect("the linked parent");
            std::fs::remove_file(link).expect("unlink the old parent");
            assert!(
                std::fs::canonicalize(&root.stored).is_err(),
                "fixture: the stored root still resolves"
            );
            assert!(
                desktop.embedded().is_workspace_mounted_by_key(&root.now),
                "fixture: the workspace is not mounted at the folder it resolved to"
            );
            assert_eq!(
                desktop
                    .row(&root.stored)
                    .expect("fixture: the root is registered")
                    .cached_canonical_path(),
                root.stored,
                "fixture: the row's cache is not the root it stores"
            );

            let outcome = desktop.runtime.block_on(close_workspace_from_handoff(
                desktop.app.handle().clone(),
                Arc::clone(&desktop.state),
                root.now.clone(),
                true,
                chan_workspace::UnsavedText::Refuse,
            ));

            assert!(
                !desktop.embedded().is_workspace_mounted_by_key(&root.now),
                "the forget left the workspace it names mounted: {outcome:?}"
            );
            // The runtime's stored root selects the row even when that root
            // resolves nowhere; finding the row asks no filesystem.
            assert!(
                desktop.row(&root.stored).is_none(),
                "the forget left the workspace it names registered: {outcome:?}"
            );
            assert_eq!(
                outcome,
                Ok(chan_server::WorkspaceLifecycleOutcome::Completed)
            );
        }

        /// A close handed to the desktop of a relinked root the boot restored
        /// leaves nothing in the desktop's map of what it serves.
        #[cfg(unix)]
        #[test]
        fn a_close_of_a_restored_relinked_root_leaves_nothing_served() {
            if !own_home("a_close_of_a_restored_relinked_root_leaves_nothing_served") {
                return;
            }
            let desktop = Desktop::new();
            let root = Relinked::register(&desktop);
            desktop.restore(&root.stored);
            assert_eq!(
                desktop.served_keys(),
                [root.stored.to_string_lossy().into_owned()],
                "fixture: the restore serves the row's root"
            );
            let outcome = desktop.runtime.block_on(close_workspace_from_handoff(
                desktop.app.handle().clone(),
                Arc::clone(&desktop.state),
                root.now.clone(),
                false,
                chan_workspace::UnsavedText::Refuse,
            ));
            assert_eq!(
                outcome,
                Ok(chan_server::WorkspaceLifecycleOutcome::Completed)
            );
            assert_eq!(
                desktop.served_keys(),
                Vec::<String>::new(),
                "the close left the workspace in the desktop's map of what it serves"
            );
        }

        /// A handoff of a root that is not mounted answers while that root
        /// stops answering: the arm that registers it runs on a task of its
        /// own, and the handler asks the root nothing. It answers within the
        /// CLI's reply budget, past it by no more than the host's pace
        /// allows. Once the root answers, that arm opens the window under the
        /// registry row.
        #[test]
        fn a_handoff_of_a_root_that_is_not_mounted_answers_while_it_hangs() {
            if !own_home("a_handoff_of_a_root_that_is_not_mounted_answers_while_it_hangs") {
                return;
            }
            let desktop = Desktop::new();
            let root = tempfile::tempdir().expect("root");
            let stored = desktop.register(root.path());
            let stall = root_stall::stall(&stored);
            let app = desktop.app.handle().clone();
            let state = Arc::clone(&desktop.state);
            let path = stored.clone();
            let (answer, took, pace) = timed_against_the_pace(desktop.runtime.handle(), || {
                stall.finishes_beside(
                    "handing off a root that hangs",
                    HANDOFF_HANG_GUARD,
                    move || open_workspace_from_handoff(app, state, path),
                )
            });
            assert_eq!(answer, Ok(()));
            assert_within_reply_budget("the handoff", took, cli_reply_bound(), pace);
            drop(stall);
            let windows = desktop.wait_for_windows(1);
            assert!(
                desktop.in_feed(&windows[0].0).is_some(),
                "the handed-off window is not in the feed once its root answers"
            );
            assert_eq!(
                desktop.window_paths(),
                [stored],
                "the handed-off window is not stored under its registry row"
            );
        }
    }

    /// A handoff's registration refused as already open reads as a retry;
    /// any other refusal keeps the error's own sentence.
    #[test]
    fn a_handoff_registration_refused_as_already_open_reads_as_a_retry() {
        let path = Path::new("/roots/a");
        assert_eq!(
            registration_refusal(path, &chan_workspace::ChanError::WorkspaceAlreadyOpen),
            "registering workspace /roots/a: workspace is still releasing; retry"
        );
        let missing = chan_workspace::ChanError::WorkspaceRootMissing(path.to_path_buf());
        assert_eq!(
            registration_refusal(path, &missing),
            format!("registering workspace /roots/a: {missing}")
        );
    }

    /// The bound on the task of a `chan serve` handoff that registers a path
    /// and mounts it, pinned on a clock the test holds.
    #[cfg(unix)]
    mod handoff_bound {
        use std::time::Duration;

        use chan_workspace::paths::root_stall::{self, RootStall};
        use tauri::Listener;

        use super::*;
        use crate::embedded::paused_clock::{held, on_a_paused_clock, settle};

        /// The bound, written out so that moving it is a deliberate edit here.
        const MOUNT_BOUND: Duration = Duration::from_secs(60);
        const JUST_SHORT: Duration = Duration::from_millis(1);

        /// A library with no workspace, the root a handoff names and their
        /// directories.
        fn unregistered_root() -> (chan_workspace::Library, PathBuf, [tempfile::TempDir; 2]) {
            let config = tempfile::tempdir().expect("config dir");
            let root = tempfile::tempdir().expect("root");
            let library = chan_workspace::Library::open_at(config.path().join("config.toml"))
                .expect("library");
            let requested = root.path().to_path_buf();
            (library, requested, [config, root])
        }

        /// A desktop over `library`, built on the runtime that awaits it.
        async fn desktop_over(library: chan_workspace::Library) -> Arc<AppState> {
            let state = empty_state();
            let embedded = embedded::EmbeddedServer::for_tests(library).await;
            assert!(state.embedded.set(embedded).is_ok(), "fresh state");
            state
        }

        /// The message of every system notice `app` emits from here on.
        fn notices_of(app: &tauri::App<tauri::test::MockRuntime>) -> Arc<Mutex<Vec<String>>> {
            let seen = Arc::new(Mutex::new(Vec::new()));
            let sink = Arc::clone(&seen);
            app.listen(SYSTEM_NOTICE, move |event| {
                let notice: serde_json::Value =
                    serde_json::from_str(event.payload()).expect("a notice is JSON");
                let message = notice["message"].as_str().expect("a notice has a message");
                sink.lock().unwrap().push(message.to_string());
            });
            seen
        }

        fn seen(notices: &Mutex<Vec<String>>) -> Vec<String> {
            notices.lock().unwrap().clone()
        }

        /// The notice of a handoff of `requested` given up at the bound.
        fn timed_out(requested: &Path) -> String {
            let path = requested.display();
            format!(
                "Could not open {path} from chan serve: mount timed out after 60 seconds: \
                 {path} did not answer"
            )
        }

        /// Let the calls `stall` holds go, one round at a time, until the call
        /// it holds is the open's; false when none has come within ten seconds.
        fn release_until_the_open_is_held(stall: &RootStall) -> bool {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            loop {
                let entered = stall.entered();
                if entered
                    .last()
                    .is_some_and(|chain| chain.contains("Library::open_workspace"))
                {
                    return true;
                }
                stall.release_held();
                while stall.entered().len() == entered.len() {
                    if std::time::Instant::now() >= deadline {
                        return false;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }

        /// A handoff whose registration hangs gives its notice at the mount
        /// bound, naming the path as it was sent, and none before it.
        #[test]
        fn a_handoff_whose_registration_hangs_gives_its_notice_at_the_mount_bound() {
            let (library, requested, _dirs) = unregistered_root();
            let stall = Arc::new(root_stall::stall_matching(
                &requested,
                &[root_stall::REGISTER_WORKSPACE],
            ));
            let registration = Arc::clone(&stall);
            let app = tauri::test::mock_app();
            let notices = notices_of(&app);
            let handle = app.handle().clone();
            on_a_paused_clock(stall, "a handoff whose registration hangs", async move {
                let state = desktop_over(library.clone()).await;
                let handoff = tokio::spawn(register_and_open_from_handoff(
                    handle,
                    Arc::clone(&state),
                    library,
                    requested.clone(),
                ));
                held(&registration, "the handoff's registration").await;
                tokio::time::advance(MOUNT_BOUND - JUST_SHORT).await;
                settle().await;
                assert_eq!(
                    seen(&notices),
                    Vec::<String>::new(),
                    "the handoff gave a notice before the mount bound"
                );
                tokio::time::advance(JUST_SHORT).await;
                settle().await;
                assert_eq!(
                    seen(&notices),
                    [timed_out(&requested)],
                    "the handoff's notices at the mount bound"
                );
                assert!(
                    handoff.is_finished(),
                    "the handoff still waits on its registration after its notice"
                );
                let embedded = state.embedded().expect("embedded host");
                assert_eq!(
                    embedded.close_workspace_root(&requested, false).await,
                    Ok(chan_server::WorkspaceLifecycleOutcome::NotFound),
                    "the close waited for a registration the handoff gave up"
                );
                assert_eq!(
                    embedded
                        .remove_workspace_root(
                            &requested,
                            false,
                            chan_workspace::UnsavedText::Refuse
                        )
                        .await,
                    Ok(chan_server::WorkspaceLifecycleOutcome::NotFound),
                    "the removal waited for a registration the handoff gave up"
                );
            });
        }

        /// The registration and the open share one bound, counted from the
        /// start of the handoff's task: here half goes to the registration,
        /// and the open, which hangs, is given up when the other half is spent.
        #[test]
        fn a_handoffs_open_gets_what_its_registration_left_of_the_bound() {
            let (library, requested, _dirs) = unregistered_root();
            let stall = Arc::new(root_stall::stall_matching(
                &requested,
                &[root_stall::REGISTER_WORKSPACE, root_stall::OPEN_WORKSPACE],
            ));
            let steps = Arc::clone(&stall);
            let app = tauri::test::mock_app();
            let notices = notices_of(&app);
            let handle = app.handle().clone();
            on_a_paused_clock(stall, "a handoff whose steps hang", async move {
                let state = desktop_over(library.clone()).await;
                let handoff = tokio::spawn(register_and_open_from_handoff(
                    handle,
                    Arc::clone(&state),
                    library,
                    requested.clone(),
                ));
                held(&steps, "the handoff's registration").await;
                assert!(
                    steps.entered()[0].contains("register_workspace_with_name"),
                    "fixture: the first held call is not the registration: {:#?}",
                    steps.entered()
                );
                tokio::time::advance(MOUNT_BOUND / 2).await;
                let releasing = Arc::clone(&steps);
                assert!(
                    tokio::task::spawn_blocking(move || release_until_the_open_is_held(&releasing))
                        .await
                        .expect("release task"),
                    "fixture: the handoff never reached its open: {:#?}",
                    steps.entered()
                );
                tokio::time::advance(MOUNT_BOUND / 2 - JUST_SHORT).await;
                settle().await;
                assert_eq!(
                    seen(&notices),
                    Vec::<String>::new(),
                    "the handoff gave a notice before the mount bound"
                );
                tokio::time::advance(JUST_SHORT).await;
                settle().await;
                assert_eq!(
                    seen(&notices),
                    [timed_out(&requested)],
                    "the handoff's notices at one mount bound from its start"
                );
                assert!(
                    handoff.is_finished(),
                    "the handoff still waits on its open after its notice"
                );
                let embedded = state.embedded().expect("embedded host");
                assert_eq!(
                    embedded.close_workspace_root(&requested, false).await,
                    Ok(chan_server::WorkspaceLifecycleOutcome::NotFound),
                    "the close waited for an open the handoff gave up"
                );
                assert_eq!(
                    embedded
                        .remove_workspace_root(
                            &requested,
                            false,
                            chan_workspace::UnsavedText::Refuse
                        )
                        .await,
                    Ok(chan_server::WorkspaceLifecycleOutcome::Completed),
                    "the removal waited for an open the handoff gave up"
                );
            });
        }

        /// Let the call `stall` holds go, one round at a time, until
        /// `library` holds a row, which it does once a registration has
        /// returned; false when none has within ten seconds.
        fn release_until_registered(stall: &RootStall, library: &chan_workspace::Library) -> bool {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while library.list_workspaces().is_empty() {
                if std::time::Instant::now() >= deadline {
                    return false;
                }
                stall.release_held();
                std::thread::sleep(Duration::from_millis(1));
            }
            true
        }

        /// However many handoffs give up on a path that hangs in
        /// registration, one call is held on it. A handoff that comes while
        /// that call is held starts no registration, waits inside its own
        /// bound and gives the mount-timeout notice at it; one that comes
        /// once the path has answered registers.
        #[test]
        fn handoffs_of_a_path_that_hangs_in_registration_hold_one_call_on_it() {
            let (library, requested, _dirs) = unregistered_root();
            let stall = Arc::new(root_stall::stall_matching(
                &requested,
                &[root_stall::REGISTER_WORKSPACE],
            ));
            let registration = Arc::clone(&stall);
            let app = tauri::test::mock_app();
            let notices = notices_of(&app);
            let handle = app.handle().clone();
            on_a_paused_clock(
                stall,
                "handoffs of a path whose registration hangs",
                async move {
                    let state = desktop_over(library.clone()).await;
                    let first = tokio::spawn(register_and_open_from_handoff(
                        handle.clone(),
                        Arc::clone(&state),
                        library.clone(),
                        requested.clone(),
                    ));
                    held(&registration, "the first handoff's registration").await;
                    assert_eq!(
                        state.handoff_registrations.dispatched(),
                        1,
                        "fixture: the held call is not the one registration handed over"
                    );
                    tokio::time::advance(MOUNT_BOUND).await;
                    settle().await;
                    assert_eq!(
                        seen(&notices),
                        [timed_out(&requested)],
                        "the first handoff's notices at its bound"
                    );
                    assert!(
                        first.is_finished(),
                        "the first handoff still waits on its registration after its notice"
                    );

                    let second = tokio::spawn(register_and_open_from_handoff(
                        handle.clone(),
                        Arc::clone(&state),
                        library.clone(),
                        requested.clone(),
                    ));
                    // Run the second handoff to its decision, which it makes
                    // in a poll of its own on this thread: it queues behind
                    // the holder of the path's permit, or it hands a
                    // registration to the blocking pool. Either is read as
                    // that poll leaves it, so nothing here waits for a
                    // thread to start; the clock only bounds a handoff that
                    // decides nothing.
                    let registrations = &state.handoff_registrations;
                    let deadline = std::time::Instant::now() + Duration::from_secs(10);
                    while registrations.holding_or_waiting(&requested) < 2
                        && registrations.dispatched() < 2
                    {
                        assert!(
                            std::time::Instant::now() < deadline,
                            "the second handoff neither waited for the path's permit nor registered"
                        );
                        tokio::task::yield_now().await;
                    }
                    assert_eq!(
                        registrations.dispatched(),
                        1,
                        "a second handoff handed another registration of the path to the blocking pool"
                    );
                    assert_eq!(
                        registrations.holding_or_waiting(&requested),
                        2,
                        "the second handoff does not wait for the path's permit beside its holder"
                    );
                    assert_eq!(
                        registration.entered().len(),
                        1,
                        "the path was asked by more calls than were handed over: {:#?}",
                        registration.entered()
                    );
                    tokio::time::advance(MOUNT_BOUND - JUST_SHORT).await;
                    settle().await;
                    assert_eq!(
                        seen(&notices),
                        [timed_out(&requested)],
                        "the waiting handoff gave a notice before its own bound"
                    );
                    tokio::time::advance(JUST_SHORT).await;
                    settle().await;
                    assert_eq!(
                        seen(&notices),
                        [timed_out(&requested), timed_out(&requested)],
                        "the waiting handoff's notice at its own bound"
                    );
                    assert!(
                        second.is_finished(),
                        "the waiting handoff outlived its bound"
                    );
                    assert_eq!(
                        registrations.dispatched(),
                        1,
                        "a handoff given up while it waited handed over a registration"
                    );
                    assert_eq!(
                        registrations.holding_or_waiting(&requested),
                        1,
                        "a handoff given up while it waited still waits for the path's permit"
                    );

                    // The path answers: the held call returns, and its permit
                    // with it.
                    let answering = Arc::clone(&registration);
                    let rows = library.clone();
                    assert!(
                        tokio::task::spawn_blocking(move || release_until_registered(
                            &answering, &rows
                        ))
                        .await
                        .expect("release task"),
                        "fixture: the held registration never returned: {:#?}",
                        registration.entered()
                    );
                    let before = registration.entered().len();
                    let third = tokio::spawn(register_and_open_from_handoff(
                        handle,
                        Arc::clone(&state),
                        library,
                        requested.clone(),
                    ));
                    let deadline = std::time::Instant::now() + Duration::from_secs(10);
                    while registrations.dispatched() < 2 || registration.entered().len() == before {
                        assert!(
                            std::time::Instant::now() < deadline,
                            "a handoff after the path answered never reached registration: \
                             {} handed over, calls on the path: {:#?}",
                            registrations.dispatched(),
                            registration.entered()
                        );
                        tokio::task::yield_now().await;
                    }
                    assert_eq!(
                        registrations.dispatched(),
                        2,
                        "the handoff after the path answered handed over more than its own registration"
                    );
                    assert!(
                        !third.is_finished(),
                        "the handoff after the path answered ended while its registration is held"
                    );
                    assert_eq!(
                        seen(&notices),
                        [timed_out(&requested), timed_out(&requested)],
                        "the handoff after the path answered gave a notice"
                    );
                },
            );
        }

        /// A path that hangs in registration holds up no other path's
        /// handoff: with its own handoff given up and its call still held,
        /// a handoff of another path registers and reaches its open.
        #[test]
        fn a_path_that_hangs_in_registration_holds_up_no_other_paths_handoff() {
            let (library, hung, _dirs) = unregistered_root();
            let other_dir = tempfile::tempdir().expect("other root");
            let other = other_dir.path().to_path_buf();
            let stall = Arc::new(root_stall::stall_matching(
                &hung,
                &[root_stall::REGISTER_WORKSPACE],
            ));
            let registration = Arc::clone(&stall);
            // Held at its open, so the other path's handoff mints no window.
            let opening = Arc::new(root_stall::stall_matching(
                &other,
                &[root_stall::OPEN_WORKSPACE],
            ));
            let app = tauri::test::mock_app();
            let notices = notices_of(&app);
            let handle = app.handle().clone();
            on_a_paused_clock(stall, "a handoff beside a path that hangs", async move {
                let state = desktop_over(library.clone()).await;
                let first = tokio::spawn(register_and_open_from_handoff(
                    handle.clone(),
                    Arc::clone(&state),
                    library.clone(),
                    hung.clone(),
                ));
                held(&registration, "the hung path's registration").await;
                tokio::time::advance(MOUNT_BOUND).await;
                settle().await;
                assert_eq!(
                    seen(&notices),
                    [timed_out(&hung)],
                    "the hung path's handoff's notices at its bound"
                );
                assert!(
                    first.is_finished(),
                    "the hung path's handoff outlived its bound"
                );

                let second = tokio::spawn(register_and_open_from_handoff(
                    handle,
                    Arc::clone(&state),
                    library,
                    other.clone(),
                ));
                let reaching = Arc::clone(&opening);
                assert!(
                    tokio::task::spawn_blocking(move || {
                        reaching.wait_entered(Duration::from_secs(10))
                    })
                    .await
                    .expect("wait task"),
                    "a handoff of another path did not reach its open while one path \
                     hung in registration; calls held on the hung path: {:#?}",
                    registration.entered()
                );
                assert!(
                    opening.entered()[0].contains("Library::open_workspace"),
                    "fixture: the other path's held call is not its open: {:#?}",
                    opening.entered()
                );
                assert_eq!(
                    registration.entered().len(),
                    1,
                    "the hung path's registration did not stay held: {:#?}",
                    registration.entered()
                );
                assert!(
                    !second.is_finished(),
                    "the other path's handoff ended while its open is held"
                );
                assert_eq!(
                    seen(&notices),
                    [timed_out(&hung)],
                    "the other path's handoff gave a notice"
                );
                // Let the held open go before the runtime waits for its
                // blocking tasks; its directory outlives that wait.
                drop(opening);
            });
            drop(other_dir);
        }
    }

    /// The route New Window takes from the window it starts from, read from
    /// the record that window's label resolves to.
    mod new_window_routing {
        use super::*;
        use chan_server::{TmuxWindowMark, WindowKind, WindowRecord};

        /// A window `window_id` of library `library_id` and of `kind`. `tmux`
        /// marks it a window of the tmux connection `conn-1`: its control
        /// window for `Some(true)`, one of its tmux windows for `Some(false)`.
        fn record(
            library_id: &str,
            window_id: &str,
            kind: WindowKind,
            tmux: Option<bool>,
        ) -> WindowRecord {
            WindowRecord {
                window_id: window_id.into(),
                library_id: library_id.into(),
                kind,
                title: "Terminal".into(),
                ordinal: 1,
                label: String::new(),
                workspace_path: (kind == WindowKind::Workspace).then(|| "/home/user/notes".into()),
                prefix: "/terminal".into(),
                token: "tok".into(),
                persisted: true,
                connected: true,
                holders: None,
                active_transfer: false,
                native_terminal: None,
                control: tmux == Some(true),
                tmux: tmux.map(|control| TmuxWindowMark {
                    connection: "conn-1".into(),
                    control,
                    user_label: false,
                }),
                hidden: false,
                origin: chan_server::WindowOrigin::Native,
                start_terminal: false,
            }
        }

        /// A desktop whose window feed holds `records` for one devserver.
        fn feed(records: Vec<WindowRecord>) -> Arc<AppState> {
            let state = empty_state();
            state
                .devserver_feed
                .register_windows("ds-1".to_string(), Arc::new(Mutex::new(records.into())));
            state
        }

        /// The route New Window takes from the window `label` of `state`.
        fn route(state: &AppState, label: &str) -> NewWindowRoute {
            new_window_route(label, focused_window_record(state, label).as_ref())
        }

        /// New Window in a tmux window on a devserver asks tmux, through the
        /// window's page, for a new window in that tmux session, whether the
        /// connection started in a terminal or in a workspace's terminal.
        #[test]
        fn new_window_in_a_devservers_tmux_window_asks_tmux() {
            let state = feed(vec![
                record("lib-ds", "w-term", WindowKind::Terminal, Some(false)),
                record("lib-ds", "w-work", WindowKind::Workspace, Some(false)),
            ]);
            for label in ["lib-ds::w-term", "lib-ds::w-work"] {
                assert_eq!(
                    route(&state, label),
                    NewWindowRoute::TmuxWindow,
                    "New Window in the devserver's tmux window {label}"
                );
            }
        }

        /// A devserver's tmux control terminal is a terminal, not a tmux
        /// window: New Window mints another window of its kind on the
        /// devserver, as from any devserver terminal.
        #[test]
        fn new_window_in_a_devservers_tmux_control_terminal_mints_a_devserver_window() {
            let state = feed(vec![record(
                "lib-ds",
                "w-control",
                WindowKind::Terminal,
                Some(true),
            )]);
            assert_eq!(
                route(&state, "lib-ds::w-control"),
                NewWindowRoute::DevserverWindow
            );
        }

        /// A plain devserver window, a terminal or a workspace window, mints
        /// another window of its kind on its devserver.
        #[test]
        fn new_window_in_a_plain_devserver_window_mints_a_devserver_window() {
            let state = feed(vec![
                record("lib-ds", "w-term", WindowKind::Terminal, None),
                record("lib-ds", "w-work", WindowKind::Workspace, None),
            ]);
            for label in ["lib-ds::w-term", "lib-ds::w-work"] {
                assert_eq!(
                    route(&state, label),
                    NewWindowRoute::DevserverWindow,
                    "New Window in the plain devserver window {label}"
                );
            }
        }

        /// A devserver window the feed no longer holds, as after its
        /// devserver disconnected, opens a standalone terminal, and so does
        /// a label of no watcher-opened window.
        #[test]
        fn new_window_from_a_window_with_no_record_opens_a_standalone_terminal() {
            let state = feed(vec![record(
                "lib-ds",
                "w-term",
                WindowKind::Terminal,
                Some(false),
            )]);
            for label in [
                "lib-ds::w-gone",
                "lib-other::w-term",
                "control-terminal-ds-1",
            ] {
                assert_eq!(
                    route(&state, label),
                    NewWindowRoute::StandaloneTerminal,
                    "New Window from {label}"
                );
            }
        }

        /// A local window: a tmux window asks tmux, its control terminal and
        /// a plain terminal open a standalone terminal, a workspace window
        /// another window of its workspace, and a window with no record a
        /// standalone terminal.
        #[test]
        fn new_window_in_a_local_window_routes_by_its_record() {
            let cases = [
                (
                    Some(record("local", "w-1", WindowKind::Terminal, Some(false))),
                    NewWindowRoute::TmuxWindow,
                ),
                (
                    Some(record("local", "w-1", WindowKind::Workspace, Some(false))),
                    NewWindowRoute::TmuxWindow,
                ),
                (
                    Some(record("local", "w-1", WindowKind::Terminal, Some(true))),
                    NewWindowRoute::StandaloneTerminal,
                ),
                (
                    Some(record("local", "w-1", WindowKind::Terminal, None)),
                    NewWindowRoute::StandaloneTerminal,
                ),
                (
                    Some(record("local", "w-1", WindowKind::Workspace, None)),
                    NewWindowRoute::LocalWorkspaceCopy,
                ),
                (None, NewWindowRoute::StandaloneTerminal),
            ];
            for (record, expected) in cases {
                assert_eq!(
                    new_window_route("local::w-1", record.as_ref()),
                    expected,
                    "New Window in the local window {record:?}"
                );
            }
        }
    }

    /// The record New Window and Open in Browser mint for the workspace of
    /// the window they start from, a copy of that window: where it is stored
    /// and the origin it carries. Every test runs in its own chan home, where
    /// the local window registry the desktop mints into is installed.
    #[cfg(unix)]
    mod window_copy {
        use super::handoff_row::{Desktop, Relinked};
        use super::*;
        use chan_server::WindowOrigin;

        fn own_home(test: &str) -> bool {
            embedded::in_own_chan_home(&format!("tests::window_copy::{test}"))
        }

        /// A desktop with a relinked root mounted as the boot's restore
        /// mounts it, by the root its registry row stores.
        fn restored() -> (Desktop, Relinked) {
            let desktop = Desktop::new();
            let root = Relinked::register(&desktop);
            desktop.restore(&root.stored);
            (desktop, root)
        }

        /// Mint a window of the workspace stored under `source`, then the
        /// copy of it that the command stamping `origin` mints, and hold the
        /// copy to the registry row's root and to that origin, and the source
        /// to the path it was stored under.
        fn assert_a_copy_is_stored_under_the_row(
            desktop: &Desktop,
            root: &Relinked,
            source: &Path,
            origin: WindowOrigin,
        ) {
            let before = desktop.window_paths();
            let window = desktop
                .embedded()
                .mint_window(
                    chan_server::WindowKind::Workspace,
                    Some(source.to_string_lossy().into_owned()),
                )
                .expect("mint the source window");
            let copy = mint_workspace_window_copy(desktop.embedded(), &window, origin)
                .expect("mint the copy");
            assert_eq!(
                copy.workspace_path.as_deref().map(Path::new),
                Some(root.stored.as_path()),
                "the {origin:?} copy of a window stored under {} is not stored under its \
                 registry row",
                source.display()
            );
            assert_eq!(copy.origin, origin, "the origin the copy carries");
            let mut after = before;
            after.extend([source.to_path_buf(), root.stored.clone()]);
            assert_eq!(
                desktop.window_paths(),
                after,
                "the stored windows after the {origin:?} copy: the source keeps its path"
            );
        }

        /// New Window from a window an earlier build stored under the path a
        /// relinked root resolves to mints its window under the row's root.
        #[test]
        fn new_window_from_a_window_under_the_canonical_path_is_stored_under_the_row() {
            if !own_home(
                "new_window_from_a_window_under_the_canonical_path_is_stored_under_the_row",
            ) {
                return;
            }
            let (desktop, root) = restored();
            assert_a_copy_is_stored_under_the_row(&desktop, &root, &root.now, WindowOrigin::Native);
        }

        /// Open in Browser from such a window mints its browser record under
        /// the row's root.
        #[test]
        fn open_in_browser_from_a_window_under_the_canonical_path_is_stored_under_the_row() {
            if !own_home(
                "open_in_browser_from_a_window_under_the_canonical_path_is_stored_under_the_row",
            ) {
                return;
            }
            let (desktop, root) = restored();
            assert_a_copy_is_stored_under_the_row(
                &desktop,
                &root,
                &root.now,
                WindowOrigin::Browser,
            );
        }

        /// A copy of a window stored under the row's root is stored there,
        /// by either command.
        #[test]
        fn a_copy_of_a_window_under_the_row_is_stored_under_the_row() {
            if !own_home("a_copy_of_a_window_under_the_row_is_stored_under_the_row") {
                return;
            }
            let (desktop, root) = restored();
            for origin in [WindowOrigin::Native, WindowOrigin::Browser] {
                assert_a_copy_is_stored_under_the_row(&desktop, &root, &root.stored, origin);
            }
        }
    }

    /// What the on-set snapshot records beside the shared terminal tenant and
    /// after a normal shutdown has drained the tenants.
    mod on_set {
        use super::*;

        /// A desktop over a fresh library with `registered` in its registry,
        /// the `mounted` ones among them mounted, and a workspace overlay
        /// installed.
        fn desktop(
            runtime: &tokio::runtime::Runtime,
            config: &Path,
            registered: &[&Path],
            mounted: &[&Path],
        ) -> Arc<AppState> {
            let library =
                chan_workspace::Library::open_at(config.join("config.toml")).expect("library");
            for root in registered {
                library.register_workspace(root).expect("register");
            }
            let embedded = runtime.block_on(embedded::EmbeddedServer::for_tests(library));
            embedded.install_workspace_overlay_for_tests(config.join("workspaces.json"));
            for root in mounted {
                let stored = chan_workspace::paths::canonicalize_normalized(root);
                runtime
                    .block_on(embedded.open_workspace(stored.to_str().expect("utf-8 root")))
                    .expect("mount");
            }
            let state = empty_state();
            assert!(state.embedded.set(embedded).is_ok(), "fresh state");
            state
        }

        fn on_paths(state: &AppState) -> Vec<String> {
            state
                .embedded()
                .and_then(|embedded| embedded.workspace_overlay())
                .expect("the overlay is installed")
                .on_paths()
        }

        fn runtime() -> tokio::runtime::Runtime {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("test runtime")
        }

        /// The shared terminal tenant goes by the home directory. A workspace
        /// registered there that is off stays out of the snapshot while that
        /// tenant is up: only a workspace tenant counts as the workspace
        /// mounted.
        #[test]
        fn the_terminal_tenant_leaves_a_home_workspace_off() {
            let runtime = runtime();
            let config = tempfile::tempdir().expect("config dir");
            let home = dirs::home_dir().expect("a home directory");
            let state = desktop(&runtime, config.path(), &[&home], &[]);
            // The tenant's layouts and drafts go under the test's own chan
            // home, not the user's.
            runtime
                .block_on(
                    state
                        .embedded()
                        .expect("embedded")
                        .open_terminal_in(config.path().to_path_buf()),
                )
                .expect("the shared terminal tenant");
            persist_workspaces(&state);
            assert_eq!(
                on_paths(&state),
                Vec::<String>::new(),
                "the terminal tenant put the home workspace in the on-set"
            );
        }

        /// A `chan close` handed off after a normal shutdown has drained the
        /// tenants records only that workspace off. The drained host mounts
        /// nothing, so a snapshot then would record every other workspace off
        /// too, and the next start would restore none of them.
        #[test]
        fn a_close_after_the_shutdown_drain_keeps_the_other_workspaces_on() {
            let runtime = runtime();
            let config = tempfile::tempdir().expect("config dir");
            let closed = tempfile::tempdir().expect("root closed during the drain");
            let kept = tempfile::tempdir().expect("root left on");
            let state = desktop(
                &runtime,
                config.path(),
                &[closed.path(), kept.path()],
                &[closed.path(), kept.path()],
            );
            persist_workspaces(&state);
            let at_stop = on_paths(&state);
            assert_eq!(at_stop.len(), 2, "fixture: both roots are on");
            let registered = |dir: &Path| {
                at_stop
                    .iter()
                    .find(|path| Path::new(path).file_name() == dir.file_name())
                    .expect("the root's row")
                    .clone()
            };
            let (closed_path, kept_path) = (registered(closed.path()), registered(kept.path()));

            // What `begin_normal_shutdown` does before its drain task runs.
            state
                .shutdown_started
                .store(true, std::sync::atomic::Ordering::SeqCst);
            runtime.block_on(serve::stop_all(&state));
            let app = tauri::test::mock_app();
            let outcome = runtime.block_on(close_workspace_from_handoff(
                app.handle().clone(),
                Arc::clone(&state),
                PathBuf::from(&closed_path),
                false,
                chan_workspace::UnsavedText::Refuse,
            ));
            assert_eq!(
                outcome,
                Ok(chan_server::WorkspaceLifecycleOutcome::NotFound)
            );
            assert_eq!(
                on_paths(&state),
                [kept_path],
                "a close after the shutdown drain turned another workspace off"
            );
        }
    }

    /// A Reload of a local window goes to the local window watcher, which
    /// navigates the window to its record's URL with the serving tenant's
    /// token, only while the watcher is up and the window's record in the
    /// local feed carries that token. Every other window reloads in page.
    mod local_reload {
        use super::*;
        use chan_server::WindowKind;

        fn own_home(test: &str) -> bool {
            embedded::in_own_chan_home(&format!("tests::local_reload::{test}"))
        }

        /// A desktop over an embedded host with the local window registry
        /// installed, and the runtime its host was built on.
        fn desktop() -> (tokio::runtime::Runtime, Arc<AppState>) {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("test runtime");
            let home = chan_workspace::paths::config_dir();
            let library =
                chan_workspace::Library::open_at(home.join("config.toml")).expect("library");
            let embedded = runtime.block_on(async {
                let embedded = embedded::EmbeddedServer::for_tests(library).await;
                embedded.install_local_window_registry_for_tests();
                embedded
            });
            let state = empty_state();
            assert!(state.embedded.set(embedded).is_ok(), "fresh state");
            (runtime, state)
        }

        fn mount_terminal_tenant(runtime: &tokio::runtime::Runtime, state: &AppState) {
            let embedded = state.embedded().expect("embedded");
            runtime
                .block_on(embedded.open_terminal_in(chan_workspace::paths::config_dir()))
                .expect("mount the shared terminal tenant");
        }

        /// The token of the record the local feed holds for `label`.
        fn fed_token(state: &AppState, label: &str) -> Option<String> {
            state
                .embedded()
                .expect("embedded")
                .local_window_records()
                .into_iter()
                .find(|record| window_watcher::native_label(record) == label)
                .map(|record| record.token)
        }

        fn mint_terminal_window(state: &AppState) -> String {
            let window = state
                .embedded()
                .expect("embedded")
                .mint_window(WindowKind::Terminal, None)
                .expect("mint a terminal window");
            let label = window_watcher::native_label(&window);
            assert!(label.starts_with("local::"), "fixture: {label}");
            label
        }

        #[test]
        fn a_local_window_reloads_in_page_without_a_watcher() {
            if !own_home("a_local_window_reloads_in_page_without_a_watcher") {
                return;
            }
            let (runtime, state) = desktop();
            mount_terminal_tenant(&runtime, &state);
            let label = mint_terminal_window(&state);
            assert!(
                fed_token(&state, &label).is_some_and(|token| !token.is_empty()),
                "fixture: the window's record carries its tenant's token"
            );
            assert!(
                !route_window_reload(&state, &label, Some(false)).expect("routing"),
                "with no local watcher the Reload stays in page"
            );
            runtime
                .block_on(state.embedded().expect("embedded").shutdown_all())
                .expect("shut the tenants down");
        }

        /// Only a page that says its stored token is gone is navigated: one
        /// that still holds it, or does not say, reloads in page, which keeps
        /// what only a reload keeps, with the watcher up and the record
        /// tokened.
        #[test]
        fn a_page_that_holds_its_token_reloads_in_page() {
            if !own_home("a_page_that_holds_its_token_reloads_in_page") {
                return;
            }
            let (runtime, state) = desktop();
            let view = Arc::new(window_watcher::WatcherViewState::default());
            state.set_local_watcher_view(Arc::clone(&view));
            mount_terminal_tenant(&runtime, &state);
            let label = mint_terminal_window(&state);
            assert!(
                fed_token(&state, &label).is_some_and(|token| !token.is_empty()),
                "fixture: the window's record carries its tenant's token"
            );
            for token_stored in [Some(true), None] {
                assert!(
                    !route_window_reload(&state, &label, token_stored).expect("routing"),
                    "{token_stored:?}: the Reload stays in page"
                );
            }
            assert!(
                view.take_reload_requests().is_empty(),
                "a Reload left to the page queues nothing"
            );
            assert!(
                route_window_reload(&state, &label, Some(false)).expect("routing"),
                "fixture: the watcher takes the same window's Reload once its page has lost its token"
            );
            assert_eq!(
                view.take_reload_requests(),
                std::collections::HashSet::from([label.clone()]),
                "fixture: that Reload is queued for the window"
            );
            runtime
                .block_on(state.embedded().expect("embedded").shutdown_all())
                .expect("shut the tenants down");
        }

        #[test]
        fn a_local_window_reloads_through_its_watcher_only_with_a_token() {
            if !own_home("a_local_window_reloads_through_its_watcher_only_with_a_token") {
                return;
            }
            let (runtime, state) = desktop();
            let routed =
                |label: &str| route_window_reload(&state, label, Some(false)).expect("routing");
            let view = Arc::new(window_watcher::WatcherViewState::default());
            state.set_local_watcher_view(Arc::clone(&view));

            // Minted before the shared terminal tenant is up, the window is in
            // the feed with no token: no tenant serves it yet.
            let label = mint_terminal_window(&state);
            assert_eq!(
                fed_token(&state, &label).as_deref(),
                Some(""),
                "fixture: the record has no token before its tenant is up"
            );
            assert!(!routed(&label), "a record with no token reloads in page");
            assert!(
                view.take_reload_requests().is_empty(),
                "a Reload left to the page queues nothing"
            );

            mount_terminal_tenant(&runtime, &state);
            assert!(
                fed_token(&state, &label).is_some_and(|token| !token.is_empty()),
                "fixture: the record carries its tenant's token once it is up"
            );
            assert!(
                routed(&label),
                "the local watcher takes the Reload of a tokened local window"
            );
            assert_eq!(
                view.take_reload_requests(),
                std::collections::HashSet::from([label.clone()]),
                "the Reload is queued for that window alone"
            );

            for other in [
                "local::w-not-in-the-feed",
                "control-terminal-ds-1",
                "launcher",
                "lib-feed::w-1",
            ] {
                assert!(!routed(other), "{other} reloads in page");
            }
            assert!(
                view.take_reload_requests().is_empty(),
                "a Reload left to the page queues nothing"
            );
            runtime
                .block_on(state.embedded().expect("embedded").shutdown_all())
                .expect("shut the tenants down");
        }

        /// The page names the reading `tokenStored` in its invoke, and the
        /// command reads it under the name its parameter takes in IPC. Invoked
        /// through the mock runtime's IPC dispatch from the local window's own
        /// page, past the app's real ACL, the reading decides whether the
        /// Reload reaches the local watcher, and a page that sends none still
        /// reaches the command and reloads in page.
        #[test]
        fn a_page_reports_its_token_to_the_command_by_its_ipc_name() {
            use tauri::ipc::{CallbackFn, InvokeBody};
            use tauri::test::{get_ipc_response, mock_builder, INVOKE_KEY};
            use tauri::webview::InvokeRequest;

            if !own_home("a_page_reports_its_token_to_the_command_by_its_ipc_name") {
                return;
            }
            let (runtime, state) = desktop();
            let view = Arc::new(window_watcher::WatcherViewState::default());
            state.set_local_watcher_view(Arc::clone(&view));
            mount_terminal_tenant(&runtime, &state);
            let label = mint_terminal_window(&state);
            assert!(
                fed_token(&state, &label).is_some_and(|token| !token.is_empty()),
                "fixture: the window's record carries its tenant's token"
            );
            let page: tauri::Url = format!(
                "http://{}/terminal/index.html",
                state.embedded().expect("embedded").addr()
            )
            .parse()
            .expect("page URL");

            let app = mock_builder()
                .invoke_handler(tauri::generate_handler![reload_window])
                .build(crate::app_context())
                .expect("mock app builds from the real context");
            app.manage(Arc::clone(&state));
            // A webview's build creates its data directory, by default the
            // app's own under the user's home; this one goes with the test's
            // own chan home. The mock runtime never opens it.
            let window = tauri::WebviewWindowBuilder::new(
                &app,
                &label,
                tauri::WebviewUrl::External(page.clone()),
            )
            .data_directory(chan_workspace::paths::config_dir().join("webview"))
            .build()
            .expect("mock webview window");
            let invoke = |args: serde_json::Value| {
                get_ipc_response(
                    &window,
                    InvokeRequest {
                        cmd: "reload_window".into(),
                        callback: CallbackFn(0),
                        error: CallbackFn(1),
                        url: page.clone(),
                        body: InvokeBody::Json(args),
                        headers: Default::default(),
                        invoke_key: INVOKE_KEY.to_string(),
                    },
                )
            };

            let held = invoke(serde_json::json!({ "tokenStored": true }));
            assert!(held.is_ok(), "a page that holds its token: {held:?}");
            assert!(
                view.take_reload_requests().is_empty(),
                "a page that holds its token reloads in page"
            );
            // A page of an earlier release sends no reading at all.
            let unstated = invoke(serde_json::json!({}));
            assert!(unstated.is_ok(), "a page that does not say: {unstated:?}");
            assert!(
                view.take_reload_requests().is_empty(),
                "a page that does not say reloads in page"
            );
            let lost = invoke(serde_json::json!({ "tokenStored": false }));
            assert!(lost.is_ok(), "a page that lost its token: {lost:?}");
            assert_eq!(
                view.take_reload_requests(),
                std::collections::HashSet::from([label.clone()]),
                "a page that lost its token has its Reload queued for the local watcher"
            );
            runtime
                .block_on(state.embedded().expect("embedded").shutdown_all())
                .expect("shut the tenants down");
        }
    }
}
