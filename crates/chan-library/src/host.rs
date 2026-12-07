//! Multi-workspace host runtime.
//!
//! `WorkspaceHost` is the in-process owner that chan-desktop can embed
//! instead of spawning one `chan serve` child per local workspace. Each
//! mounted workspace still gets its own `AppState`, watcher, indexer,
//! MCP bridge, control socket, terminal registry, and route prefix.

#[cfg(target_os = "linux")]
use std::collections::HashSet;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::State;
use axum::http::{Request, StatusCode, Uri};
use axum::response::{IntoResponse, Redirect, Response};
use axum::Router;
use chan_workspace::library::{RowSelection, WorkspaceAdmission, WorkspaceClaim, WorkspaceUse};
use chan_workspace::lock::ForeignHolder;
use chan_workspace::{ChanError, Library, UnsavedText, Workspace};
use serde::{Deserialize, Serialize};
use tokio::sync::{Notify, OwnedMutexGuard};
use tower::ServiceExt;

use crate::desktop_window_ops::DesktopBridge;
use crate::prefix::registered_workspace_prefix;
use crate::root_locks::{KeyedLockGuard, RootCall, RootCalls, RootKeys, RootLocks};
#[cfg(test)]
use crate::tenant::TenantTaskOwner;
use crate::tenant::{
    terminal_tenant_root, BrowserWindowTarget, HostControl, MissingPath, OpenOutsideAck,
    TenantArtifacts, TenantBuilder, TenantStop, TerminalTenantOptions, UnserveMode,
    EDITOR_PAGES_EXIT_BOUND,
};
use crate::terminal_sessions::{
    CloseReason, TerminalExit, TmuxConnectionStatus, TmuxControl, TmuxRequest, TmuxWindowHook,
};
#[cfg(target_os = "linux")]
use crate::terminal_sessions::{
    FdStoreManifestEntry, FdStoreParker, FdStoreRestoreReport, FdStoreSessionImport,
    FdStoreSkippedSession,
};
use crate::windows::{
    PersistedWindow, TmuxConnectionRecord, WindowKind, WindowOrigin, WindowRecord, WindowRegistry,
};
use crate::{
    sanitize_prefix, workspace_prefix_for, DevserverRegistry, Error, GatewayRegistry, ServeConfig,
    ServeHandle, WorkspaceOverlay,
};

const WORKSPACE_OPEN_RELEASE_TIMEOUT: Duration = Duration::from_secs(1);
/// Budget from blocking-hop dispatch: a drain and a close of a mounted
/// workspace bound cell teardown and the writer-lock check together by it.
/// A close whose workspace is still held when it runs out answers that the
/// workspace is still releasing and leaves the hop running.
pub const WORKSPACE_SHUTDOWN_RELEASE_TIMEOUT: Duration = Duration::from_secs(5);
/// How often a close's teardown hop looks, past that budget, for its
/// workspace to be let go. Each look opens the writer lock's file under the
/// chan home, and a teardown held on a root that stopped answering looks
/// for as long as the root does not answer.
const WORKSPACE_LATE_RELEASE_POLL_INTERVAL: Duration = Duration::from_millis(250);
/// How long a close waits for each of its blocking hops that may ask the
/// workspace's own filesystem: the hold of a mounted workspace's editors, a
/// removal's and a turn-off's alike, whose flush writes the workspace's
/// files, and a removal's whole unregister, which resolves the root the
/// writer lock names and wipes the index, the graph and the rest of the
/// row's state. Past it the close answers that the workspace is still
/// releasing and leaves the hop to end by itself, so a root that stopped
/// answering never holds a caller, an HTTP one included. Far above either
/// hop's cost on a root that answers; a wipe of a large metadata directory
/// can outlast it, and is then answered still releasing while it finishes.
pub const REMOVAL_HOP_TIMEOUT: Duration = Duration::from_secs(5);
/// How long one health probe tick waits for the mounted roots to answer.
/// The roots are checked at once, each on a thread of its own, so a root
/// that has not answered by then holds up only its own row: the tick
/// reconciles every root that did answer and returns. An lstat of a healthy
/// root answers in microseconds, a network root's in milliseconds; two
/// seconds is far above either and far below the probe's cadence.
const ROOT_HEALTH_PROBE_BUDGET: Duration = Duration::from_secs(2);
/// How many ticks in a row a mounted root's health check may run through the
/// probe budget before its row reads unavailable. One missed budget can be a
/// root that is only slow; a check still running when the next tick's budget
/// runs out, a probe interval later, belongs to a root that has stopped
/// answering.
const ROOT_HEALTH_MISSED_TICKS: u32 = 2;
/// The reason a mounted root's row shows while its health check has run
/// through [`ROOT_HEALTH_MISSED_TICKS`] budgets without answering.
const ROOT_NOT_ANSWERING: &str = "not answering: its health check has not returned";
const WORKSPACE_OPEN_RELEASE_POLL_INTERVAL: Duration = Duration::from_millis(25);
/// The reason the host's lifecycle row for a root shows while an earlier
/// call of this process on that root has not let go: a mount or a
/// revalidation whose caller left, a lookup or an unregister that has not
/// returned, a tenant still being built, a handle of the root this process
/// still holds, or a close's teardown that has not let its workspace go. An
/// open or a removal that meets one answers
/// [`ChanError::WorkspaceAlreadyOpen`] and writes these words under the key
/// it resolved the root to. A retry once it lets go runs anew: it completes,
/// or, behind an unregister that removed the workspace, finds nothing to
/// remove. A close of a mounted workspace whose teardown has not let the
/// workspace go at the close's bound answers the same error, and so does an
/// off or a removal of that root while the teardown still runs; those
/// words stand under the keys the workspace went by until the teardown
/// returns and removes them.
pub const WORKSPACE_STILL_RELEASING: &str = "workspace is still releasing; retry";

#[cfg(test)]
type WorkspaceOpenProbe = Box<dyn FnMut(&mut chan_workspace::Result<Arc<Workspace>>) + Send>;

/// The blocking hops a close or a removal makes, named so a test can hold or
/// fail one.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RemovalHop {
    Lookup,
    Unregister,
}

#[cfg(test)]
type RemovalHopProbe = Arc<dyn Fn(RemovalHop) + Send + Sync>;

/// Runs between a close's read of the registry row of a root no runtime
/// holds and its write of the off, so a test can order a removal's
/// unregister between the two.
#[cfg(test)]
type CloseOffProbe = Arc<dyn Fn() + Send + Sync>;

/// The points of a removal a test runs a step at, on the removal's own
/// thread, so that the step lands between two of the removal's own steps.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RemovalPoint {
    /// The key of the root's lock is resolved and the lock is not taken.
    KeyResolved,
    /// What the removal acts on is named and claimed, and nothing has been
    /// changed.
    Selected,
}

#[cfg(test)]
type RemovalPointProbe = Arc<dyn Fn(RemovalPoint) + Send + Sync>;

/// One workspace mounted into a [`WorkspaceHost`].
#[derive(Debug, Clone)]
pub struct HostedWorkspace {
    /// Workspace root for diagnostics and desktop state correlation.
    pub root: PathBuf,
    /// Canonical route prefix where the workspace is mounted.
    pub prefix: String,
    /// Launch handle for browser/webview clients.
    pub handle: ServeHandle,
    /// Per-publication identity whose flag records that an idempotent open
    /// found this mount for hand-on.
    mount_identity: Arc<std::sync::atomic::AtomicBool>,
}

/// A workspace's live lifecycle state, distinct from the persisted desired
/// `on`. The launcher drives spinners and disables toggles off this REAL
/// backend state instead of an optimistic timer: a row spins while `starting`,
/// settles solid on `running`/`stopped`, and surfaces `error` (with
/// [`LauncherWorkspace::error`]) when a lifecycle operation needs retrying.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum WorkspaceStatus {
    /// Not mounted: desired off, or off and idle. The launcher shows OFF, solid.
    #[default]
    Stopped,
    /// Mount requested / in flight (flock + tenant build not yet complete). The
    /// launcher spins the row and disables the toggle.
    Starting,
    /// Mounted and serving. The launcher shows ON, solid.
    Running,
    /// Held by another Chan writer: the OS reported the writer lock contended
    /// by a holder that is not this process and is not provably dead. The
    /// holder's identity is not always known, because contention is observed
    /// even when its record cannot be read. The launcher shows a disabled
    /// locked control and leaves `on` false for this process.
    Locked,
    /// Whether another Chan writer holds this workspace could not be
    /// determined: the writer lock file could not be opened, as under file
    /// descriptor exhaustion, or the lock could not be tested for a reason
    /// other than contention. [`LauncherWorkspace::error`] carries the reason.
    ///
    /// Distinct from `Locked`, which asserts another process holds the lock,
    /// and from `Stopped`, which asserts none does; the probe established
    /// neither. A consumer must treat it as no more actionable than `Locked`
    /// and must not present it as another process holding the workspace.
    Unknown,
    /// Unmount requested / in flight. The launcher shows a spinner and locks
    /// power/remove controls until the close settles.
    Closing,
    /// Remove requested / in flight. The launcher shows a spinner and locks
    /// power/remove controls until the row disappears or settles.
    Removing,
    /// A mount or removal failed, or the root is still releasing after an
    /// interrupted operation. [`LauncherWorkspace::error`] carries the reason.
    /// The launcher clears the spinner and surfaces the reason.
    Error,
    /// Mounted, but the directory under the root is not usable: a network
    /// mount whose client stalled, died, or is being remounted, or a root
    /// removed or replaced while the tenant held it open.
    ///
    /// Distinct from both `Running` (which claims the workspace works) and
    /// `Error` (which calls for retrying a lifecycle operation). The
    /// tenant stays up and keeps its live state; the health probe clears this
    /// back to `Running` on its own once the root answers again. On unix that
    /// means the directory the tenant opened, because `RootedFs::revalidate`
    /// compares inodes: a remount clears the state and a different directory
    /// at the same path does not. The launcher shows the row as degraded and
    /// keeps the toggle enabled, because turning it off is still a valid thing
    /// to do.
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceLifecycleOutcome {
    Completed,
    NotFound,
    Refused { active_terminals: usize },
}

/// Result of [`WorkspaceHost::drain_terminal_sessions`]. `lingering` pids
/// were still observably running when the bounded wait expired; the
/// response is honest about them rather than claiming completion.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TerminalDrainOutcome {
    /// Sessions drained from the registries.
    pub closed: usize,
    /// Child processes whose pid disappeared within the wait.
    pub dead: usize,
    /// Child pids still running at the deadline.
    pub lingering: Vec<u32>,
}

/// Whether `pid` still has a process-table entry. Drain completion requires the
/// owning controller to reap the child, not merely leave a zombie behind.
#[cfg(target_os = "linux")]
fn child_process_running(pid: u32) -> bool {
    std::fs::metadata(format!("/proc/{pid}")).is_ok()
}

/// Non-Linux Unix best effort: signal-0 observes zombies until their parent waits.
#[cfg(all(unix, not(target_os = "linux")))]
fn child_process_running(pid: u32) -> bool {
    let Ok(raw_pid) = i32::try_from(pid) else {
        return false;
    };
    let Some(pid) = rustix::process::Pid::from_raw(raw_pid) else {
        return false;
    };
    rustix::process::test_kill_process(pid).is_ok()
}

/// Non-Unix: no `/proc` and no `rustix::process`, and the systemd-only
/// drain path that consumes this can never run here. Rather than fabricate
/// a death confirmation (or pull in a platform subsystem for an unreachable
/// verification), report the pid as still running: a hypothetical direct
/// drain call sees its children as `lingering` -- unconfirmed -- which is
/// the honest answer on a target with no probe.
#[cfg(not(unix))]
fn child_process_running(_pid: u32) -> bool {
    true
}

impl WorkspaceLifecycleOutcome {
    pub fn completed(self) -> bool {
        matches!(self, Self::Completed)
    }

    pub fn not_found(self) -> bool {
        matches!(self, Self::NotFound)
    }
}

/// The launcher's workspace row: one registered workspace as the launcher lists
/// it. `workspace_id` is the route prefix without its leading slash -- a single
/// legible segment the launcher addresses by and treats as opaque. `on` =
/// currently mounted/served. No token: the launcher opens a workspace's tenant
/// separately (which carries its own per-tenant token).
///
/// Local rows (the host's own library) carry `devserver_id: None` and route
/// their on/off/remove by `workspace_id` (the by-root path). Rows merged
/// in from a connected devserver via [`DevserverFeedSource::workspaces`] carry
/// `devserver_id: Some(..)` + the remote `library_id`, and the SPA groups them by
/// `devserver_id` and routes their on/off/forget by `prefix`.
///
/// Defined here, not in chan-server's route module, because
/// [`DevserverFeedSource`] returns it and that trait is a chan-library type the
/// host holds; chan-server re-exports it for its route handlers (the same
/// define-in-library / re-export-from-server shape as `DevserverEntry`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LauncherWorkspace {
    /// Route prefix without its leading slash -- the launcher's opaque local key.
    pub workspace_id: String,
    /// Absolute workspace root path (display + the add/open argument).
    pub path: String,
    /// Display label (the directory basename).
    pub label: String,
    /// Currently mounted/served.
    pub on: bool,
    /// Owning library identity: the host's own id (`"local"` for desktop, or a
    /// stable `lib-<hex>` for a headless devserver) for local rows; the remote
    /// `lib-<hex>` for a devserver row. Older local rows may omit it; the SPA
    /// treats absence as the legacy `"local"` id.
    #[serde(default)]
    pub library_id: Option<String>,
    /// `Some(devserver id)` for a row merged in from a connected devserver;
    /// `None` for a local row. The discriminator the SPA groups + routes on.
    #[serde(default)]
    pub devserver_id: Option<String>,
    /// The mounted route prefix, ALWAYS the slash-free slug (leading slash
    /// stripped) -- local AND devserver rows alike. For local rows it equals
    /// `workspace_id`; for devserver rows the feed must strip the remote prefix's
    /// leading slash before tagging so the on/off/forget ops carry a clean slug.
    /// (Prefixes are single-segment `[a-z0-9-]` slugs, so `%2F` never arises;
    /// the devserver workspace ops can safely round-trip `prefix` as a value.)
    #[serde(default)]
    pub prefix: String,
    /// Live lifecycle state, distinct from the persisted desired `on`. The
    /// launcher spins a row while `starting` and surfaces `error`; it reads
    /// `status` directly rather than inferring from `on`. `#[serde(default)]`:
    /// a row without the field reads `stopped`.
    #[serde(default)]
    pub status: WorkspaceStatus,
    /// Short human reason behind `status`: the open failure for `error`, or
    /// what is wrong with the root for `unavailable`. Omitted otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Supplies the launcher's connected-devserver feed: the window records and
/// served workspaces of every devserver the desktop currently holds open, merged
/// into the local launcher surface so one launcher lists local + remote alike.
///
/// Inverted onto [`WorkspaceHost`] like [`DevserverRegistry`] /
/// [`WorkspaceOverlay`]: the connection state lives in chan-desktop (invisible
/// from chan-library), so the desktop installs an `Arc<dyn DevserverFeedSource>`
/// and the host reads it at assembly time. A host that installs none (the
/// headless devserver / plain `chan serve`) merges nothing -- its launcher is
/// local-only. The desktop fires [`WorkspaceHost::signal_library_change`] when
/// its feed changes so the watch feed re-pushes.
pub trait DevserverFeedSource: Send + Sync {
    /// Connected devservers' window records (each carries its remote
    /// `library_id`), appended to the local window set by
    /// [`WorkspaceHost::assemble_window_records`].
    fn windows(&self) -> Vec<WindowRecord>;
    /// Connected devservers' live tmux connections, retaining the owning
    /// `library_id` so requests can reach the same devserver.
    fn tmux_connections(&self) -> Vec<TmuxConnectionRecord>;
    /// Connected devservers' served workspaces, already tagged with their
    /// `devserver_id` + remote `library_id`, appended to the local workspace
    /// rows by the launcher's list-workspaces route. Each row's `prefix` MUST be
    /// the slash-free slug (leading slash stripped), so on/off/forget routes carry
    /// a clean single segment.
    fn workspaces(&self) -> Vec<LauncherWorkspace>;
    /// The pane-highlight colour of the connected devserver whose library is
    /// `library_id` -- its own `LocalColorStore` value, fetched from the devserver
    /// (`GET /api/library/local-color`) and cached desktop-side. `None` when no
    /// such devserver is connected or it has no colour set (default accent).
    /// [`WorkspaceHost::pane_color`] resolves a `lib-<hex>` window through this.
    fn pane_color(&self, library_id: &str) -> Option<String>;
}

/// The local library's pane-highlight colour, injected onto [`WorkspaceHost`]
/// like [`DevserverRegistry`]: the value lives in chan-desktop's config
/// (`<chan_home>/desktop`, invisible from chan-library), so the desktop installs an
/// `Arc<dyn LocalColorStore>` and the launcher's local-color routes read/write it
/// through the host. A host that installs none (the headless devserver / plain
/// `chan serve`) reports `None` (the default accent) and ignores writes -- the
/// local colour belongs to the desktop's own library.
///
/// The colour is a hex string (`#rrggbb`); `None` is the default accent. The
/// desktop injects it per-window at mint time, mirroring a devserver row's
/// [`DevserverEntry::color`](crate::DevserverEntry).
pub trait LocalColorStore: Send + Sync {
    /// The local library's pane-highlight colour, or `None` for the default accent.
    fn get(&self) -> Option<String>;
    /// Persist the local library's pane-highlight colour; `None` clears it back to
    /// the default. `Err` only on a real persist failure.
    fn set(&self, color: Option<String>) -> Result<(), String>;
}

/// The local machine's launcher theme (`"dark"` / `"light"`), or `None` to
/// follow the OS. Like [`LocalColorStore`] it belongs to the desktop's own
/// library and is invisible from chan-library, so the desktop installs an
/// `Arc<dyn LocalThemeStore>` and the launcher's local-theme routes read/write
/// it through the host. A host that installs none (the headless devserver /
/// plain `chan serve`) reports `None` and ignores writes, so a devserver or
/// remote terminal window keeps following the OS.
pub trait LocalThemeStore: Send + Sync {
    /// The launcher's chosen theme, or `None` to follow the OS.
    fn get(&self) -> Option<String>;
    /// Persist the launcher's theme; `None` clears it back to OS-follow. `Err`
    /// only on a real persist failure.
    fn set(&self, theme: Option<String>) -> Result<(), String>;
}

#[cfg(test)]
struct RootCheckProbe {
    entered: tokio::sync::oneshot::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
}

#[cfg(test)]
struct ReuseKeyProbe {
    entered: tokio::sync::oneshot::Sender<()>,
    release: tokio::sync::oneshot::Receiver<()>,
}

/// In-process multi-workspace host.
///
/// This is intentionally a thin owner around the existing per-workspace
/// server runtime. It does not share route state across workspaces:
/// mounting two workspaces builds two independent `AppState` instances
/// and dispatches by URL prefix.
pub struct WorkspaceHost {
    library: Library,
    #[cfg(test)]
    open_thread_probe: std::sync::Mutex<Option<std::sync::mpsc::Sender<std::thread::ThreadId>>>,
    #[cfg(test)]
    revalidate_thread_probe:
        std::sync::Mutex<Option<std::sync::mpsc::Sender<std::thread::ThreadId>>>,
    #[cfg(test)]
    revalidate_probe: std::sync::Mutex<Option<RootCheckProbe>>,
    #[cfg(test)]
    root_health_reconciled: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
    #[cfg(test)]
    blocking_thread_probe: std::sync::Mutex<Option<std::sync::mpsc::Sender<std::thread::ThreadId>>>,
    #[cfg(test)]
    open_release_probe: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    open_attempt_probe: std::sync::Mutex<Option<WorkspaceOpenProbe>>,
    #[cfg(test)]
    late_release_probe: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(any(test, feature = "test-util"))]
    close_mark_detach_probe: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    teardown_wait_probe: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    open_release_budget: std::time::Duration,
    #[cfg(any(test, feature = "test-util"))]
    shutdown_release_budget: Mutex<Option<Duration>>,
    #[cfg(any(test, feature = "test-util"))]
    late_release_poll: OnceLock<Duration>,
    #[cfg(test)]
    root_check_probe: std::sync::Mutex<Option<RootCheckProbe>>,
    #[cfg(test)]
    reuse_key_probe: std::sync::Mutex<Option<ReuseKeyProbe>>,
    #[cfg(test)]
    removal_hop_probe: std::sync::Mutex<Option<RemovalHopProbe>>,
    #[cfg(test)]
    close_off_probe: std::sync::Mutex<Option<CloseOffProbe>>,
    #[cfg(test)]
    removal_point_probe: std::sync::Mutex<Option<RemovalPointProbe>>,
    workspaces: RwLock<HashMap<String, HostedWorkspaceRuntime>>,
    /// Set by [`shutdown_all`](Self::shutdown_all) under the `workspaces`
    /// write guard it drains under, and read under that lock by every
    /// publication into the map, so nothing publishes after the drain: a
    /// mount that outlives it shuts its own runtime down instead.
    publication_closed: std::sync::atomic::AtomicBool,
    /// Desktop integration shared by every tenant this host mounts: the
    /// window-ops channel and the title map. `DesktopBridge::default()`
    /// (no channel, empty map) when the embedder is not chan-desktop.
    desktop: DesktopBridge,
    /// One lock per canonical workspace root, taken by the idempotent
    /// registration, the close by root and the removal, so callers racing
    /// one root serialize and callers of different roots do not. A mount
    /// holds the per-workspace flock from its `Library::open_workspace` but
    /// only lands in `workspaces` after its tenant build; without the lock a
    /// concurrent caller of that root would see neither the flock-free map
    /// nor the not-yet-inserted runtime, so a second mount would fail its
    /// open and a close or removal would act on the gap. Held across the
    /// open, the release budget and the blocking hops, so it is asynchronous;
    /// the lock order is stated on [`RootLocks`].
    root_locks: RootLocks,
    /// The paths held by each removal whose unregister has been dispatched
    /// and has not ended, its caller waiting or gone
    /// ([`OutstandingUnregister`]). A leaf: taken alone, and nothing is
    /// called under it.
    unregisters_outstanding: Arc<Mutex<Vec<PathBuf>>>,
    /// Blocking work admission, independent of caller-owned lifecycle locks.
    /// A releasing answer writes its row while the teardown permit is held,
    /// except that a different close's `Closing` row is left alone.
    root_calls: RootCalls,
    /// The health checks in flight, one per mounted root's canonical key.
    /// A check whose root hangs stays here until the root answers, and
    /// later ticks wait on it instead of starting another, so a hung root
    /// holds one thread however many ticks meet it. Its mutex is a leaf.
    root_probes: Arc<Mutex<HashMap<PathBuf, Arc<RootProbe>>>>,
    /// The key computations the root locks are taken under, one per spelled
    /// root in flight, so a hung root costs one blocking thread however
    /// often its callers retry.
    root_keys: RootKeys,
    /// The route layer's tenant constructor, inverted so the host builds tenants
    /// without depending on chan-server. chan-server's `RouteLayer` implements
    /// it; `open_*` call through it.
    builder: Arc<dyn TenantBuilder>,
    /// The host's own `Arc`, downgraded, registered by
    /// [`install_self`](Self::install_self). A per-tenant control socket
    /// reaches back through it for a `chan close` of a hosted path (unmount
    /// that tenant), and a removal's unregister, which runs on the blocking
    /// pool and outlives a caller that leaves, reaches the host through it
    /// to purge the workspace's window records once the registry has
    /// answered. Empty until an embedder installs it, as the devserver and
    /// the desktop do; a host without it answers `Unserve` with an
    /// "unsupported" message and purges a removal's windows on the caller's
    /// side.
    self_weak: OnceLock<Weak<WorkspaceHost>>,
    /// The library's persisted window registry -- the source of truth for which
    /// windows exist. Installed once via
    /// [`install_window_registry`](Self::install_window_registry); the window
    /// feed (`assemble_window_records`) reads it. Empty on a host that never
    /// installs one (its window set is empty).
    window_registry: OnceLock<Arc<WindowRegistry>>,
    /// The library's persisted workspace on/off overlay -- which registered
    /// workspaces were mounted (`on`) at the last save. Installed once via
    /// [`install_workspace_overlay`](Self::install_workspace_overlay); the boot/
    /// restore path reads it to re-serve, toggles write it. The registry stays
    /// the existence source; this is the on/off overlay over it. Empty on a host
    /// that never installs one (nothing persisted on, so nothing re-serves).
    workspace_overlay: OnceLock<Arc<WorkspaceOverlay>>,
    /// The launcher's devserver registry, inverted like
    /// [`workspace_overlay`](Self::workspace_overlay): the devserver set lives in
    /// chan-desktop's config (invisible from chan-library), so the embedder
    /// installs an `Arc<dyn DevserverRegistry>` and the launcher routes read it at
    /// request time. Empty on the headless devserver / plain `chan serve` -- the
    /// routes then serve an empty devserver list and 404 mutation.
    devserver_registry: OnceLock<Arc<dyn DevserverRegistry>>,
    /// The launcher's gateway registry, inverted like
    /// [`devserver_registry`](Self::devserver_registry): the gateway set lives
    /// in chan-desktop's config, so the embedder installs an
    /// `Arc<dyn GatewayRegistry>` and the launcher's gateway routes read it at
    /// request time. Empty on the headless devserver / plain `chan serve` -- the
    /// routes then serve an empty gateway list and 404 mutation.
    gateway_registry: OnceLock<Arc<dyn GatewayRegistry>>,
    /// The launcher's connected-devserver feed, inverted like
    /// [`devserver_registry`](Self::devserver_registry): chan-desktop installs an
    /// `Arc<dyn DevserverFeedSource>` over its live connections, and
    /// [`assemble_window_records`](Self::assemble_window_records) + the
    /// list-workspaces route merge its windows/workspaces into the local launcher
    /// surface. Empty on the headless devserver / plain `chan serve` -- the launcher
    /// is then local-only.
    devserver_feed: OnceLock<Arc<dyn DevserverFeedSource>>,
    /// The local library's pane-highlight colour store, inverted like
    /// [`devserver_registry`](Self::devserver_registry): the value lives in
    /// chan-desktop's config, so the embedder installs an `Arc<dyn
    /// LocalColorStore>` and the launcher's local-color routes read/write it.
    /// Empty on the headless devserver / plain `chan serve` -- the local colour is
    /// then the default accent and writes are ignored.
    local_color: OnceLock<Arc<dyn LocalColorStore>>,
    /// The local machine's launcher theme store, an analogue of
    /// [`local_color`](Self::local_color) for the light/dark choice. Backs the
    /// launcher's `local-theme` routes: the launcher toggle writes it, and local
    /// standalone terminal windows read + watch it. Empty on the headless
    /// devserver / plain `chan serve`, so those keep following the OS.
    local_theme: OnceLock<Arc<dyn LocalThemeStore>>,
    /// This library's identity: `"local"` for the baked-in local-disk library,
    /// `lib-<hex>` for a devserver. Stamped on every window record. Set with the
    /// registry; defaults to `"local"` when unset.
    library_id: OnceLock<String>,
    /// The control handles of the live tmux connections in this host's
    /// terminal tenants, by connection id, filled through each tenant's
    /// [`TmuxWindowHook`] and read by the library's tmux request route.
    tmux_controls: TmuxControls,
    /// Stable control-socket identity, installed only by a server whose
    /// tenants must stay reachable across restarts (the devserver, via
    /// [`install_control_identity`](Self::install_control_identity)). When
    /// set, every tenant this host mounts binds its control socket at a path
    /// derived from it (plus the tenant prefix) instead of the pid-scoped
    /// path, so `$CHAN_CONTROL_SOCKET` in already-open shells survives a
    /// restart. Unset on window-spawned servers (desktop, `chan serve`),
    /// whose sockets SHOULD die with the process.
    control_identity: OnceLock<String>,
    /// Systemd fd-store parking hook, handed to every tenant terminal
    /// registry at mount (see
    /// [`install_terminal_fd_parker`](Self::install_terminal_fd_parker)).
    /// Set only by a devserver running under systemd notify, BEFORE its
    /// first mount; absent everywhere else.
    #[cfg(target_os = "linux")]
    terminal_fd_parker: OnceLock<FdStoreParker>,
    /// Route prefix of this library's shared terminal tenant -- the one
    /// standalone-terminal tenant mounted via [`open_terminal_session`](
    /// Self::open_terminal_session) that every terminal window attaches to.
    /// Recorded on first mount so [`window_live_state`](Self::window_live_state)
    /// resolves a terminal window's `(prefix, token)` to it (the terminal
    /// analogue of a workspace tenant). Unset until the tenant mounts.
    terminal_tenant_prefix: OnceLock<String>,
    /// The standalone window this host last routed an escaping `cs open` to.
    /// Read before liveness so a burst of opens fills one window instead of
    /// minting one per file, since the first window is still opening when the
    /// second call arrives.
    last_routed_standalone: Mutex<Option<String>>,
    /// Control-terminal window_id → its LOCAL `/control-N` tenant prefix. A
    /// devserver control row runs on its OWN command tenant (not the shared
    /// terminal tenant), so [`control_window_live`](Self::control_window_live)
    /// resolves its `(prefix, token, connected)` through this map. Populated by
    /// [`mint_control_window`](Self::mint_control_window), cleared by
    /// [`reap_control_window`](Self::reap_control_window). In-memory only (the
    /// control row is per-connection).
    control_tenants: RwLock<HashMap<String, String>>,
    /// Fires on any change that affects the window set -- registry mint/discard,
    /// `WindowPresence` connect/disconnect, tenant on/off -- so the watch feed
    /// pushes a fresh snapshot. The aggregate every client's reconcile awaits.
    library_change_notify: Arc<Notify>,
    /// Fires ONLY when the library's pane-highlight colour changes, so
    /// the `local-color/watch` feed re-pushes `{ color }`. Dedicated (not
    /// `library_change_notify`) so a colour watcher never wakes on unrelated
    /// window-set churn, and window watchers never wake on a colour change.
    local_color_notify: Arc<Notify>,
    /// Fires ONLY when the launcher theme changes, so the `local-theme/watch`
    /// feed re-pushes `{ theme }`. Dedicated for the same reason as
    /// [`local_color_notify`](Self::local_color_notify).
    local_theme_notify: Arc<Notify>,
    /// The library root's fallback router, served when no tenant prefix matches
    /// a request (the launcher SPA + its `/api/library/*` surface live here).
    /// Installed via [`install_root_fallback`](Self::install_root_fallback);
    /// chan-library cannot depend on chan-server, so the embedder (devserver /
    /// desktop loopback) builds the launcher router in chan-server and hands it
    /// in. Empty on a host with no root surface, where the root `/` returns 404.
    ///
    /// The launcher router holds this host, so a fallback the host kept for
    /// its own lifetime would keep the host alive for the process's. The
    /// host lets it go when the last of its routers is dropped
    /// ([`RootFallbackLease`]); one installed on a host with no router stays
    /// until then.
    root_fallback: Mutex<Option<Router>>,
    /// The lease every router of this host shares, dead while none exists.
    root_fallback_lease: Mutex<Weak<RootFallbackLease>>,
    hosts_tunnels: bool,
    /// Live reverse tunnels (`cs tunnel`) across every tenant this host
    /// serves. Host-owned because the two desktop-dialed WebSocket legs
    /// terminate on the host's launcher router while the registering
    /// `cs tunnel` runs on a tenant control socket: one shared registry is
    /// where they meet. In-memory only -- a tunnel's lifetime is its
    /// foreground command's.
    tunnels: Arc<chan_revtunnel::server::TunnelRegistry>,
    /// Transient lifecycle overlay keyed by canonical workspace root. The
    /// `workspaces` map is the running source of truth; this records in-flight
    /// operations, retryable failures and root health that it cannot express.
    /// Shared with the removal's unregister hop, which clears its row on the
    /// pool so the clear cannot be separated from the unregister.
    mount_state: Arc<Mutex<HashMap<PathBuf, MountState>>>,
}

/// The transient lifecycle of a workspace root that the `workspaces` map (the
/// running set) cannot express: in-flight operations, retryable failures or
/// an unavailable filesystem.
/// Held in [`WorkspaceHost::mount_state`] and projected into
/// [`WorkspaceStatus`] by [`WorkspaceHost::workspace_status`].
#[derive(Clone)]
enum MountState {
    /// A mount is in flight (flock + tenant build not yet complete).
    Starting,
    /// An unmount is in flight.
    Closing,
    /// A remove/unregister is in flight.
    Removing,
    /// A mount or removal failed, or the root is still releasing after an
    /// interrupted operation. The string is the short human reason.
    Error(String),
    /// Mounted but the directory under the root is not usable; the string is
    /// the reason a row displays. Set and cleared by the root health checks
    /// (the periodic probe and the mount path's pre-check), never by the
    /// outcome of a mount attempt.
    Unavailable(String),
}

/// The reason a degraded launcher row carries for `error`.
///
/// An unreachable mount carries the transport error alone: the errno says the
/// root can come back on its own, and the health check clears the row when it
/// does. Every other condition lacks that promise, so its reason adds the
/// verbs that pick up whatever is at the path now: the launcher's power toggle
/// and `chan close`. `WorkspaceRootMissing` needs them, because the directory
/// the tenant opened is not at that path any more; a plain `Io` error shares
/// the arm and can still clear by itself once the root answers.
fn degraded_root_reason(error: &ChanError) -> String {
    match error {
        ChanError::RootUnavailable { reason, .. } => reason.clone(),
        other => format!(
            "{other}; turn this workspace off and on, or run chan close, \
             to mount that path again"
        ),
    }
}

struct HostedWorkspaceRuntime {
    /// Once dispatched, teardown owns the cell even if shutdown is cancelled.
    clear_started: bool,
    /// Per-publication identity whose flag records that an idempotent open
    /// found this mount for hand-on.
    mount_identity: Arc<std::sync::atomic::AtomicBool>,
    /// Fixed at construction: a workspace cell can be empty during a storage reset.
    holds_workspace: bool,
    /// Registry identity captured when this workspace tenant was published.
    workspace_metadata_key: Option<String>,
    root: PathBuf,
    /// Normalized before publication so by-root lookups do no filesystem work
    /// while holding the shared routing map's lock.
    canonical_root: PathBuf,
    /// Launch handle captured at mount time (addr, prefix, token). Lets the
    /// host hand back the existing mount on an idempotent re-register and
    /// list every tenant without rebuilding one.
    handle: ServeHandle,
    artifacts: TenantArtifacts,
}

impl HostedWorkspaceRuntime {
    /// Whether this is a workspace runtime that `key` names by its canonical
    /// root or the root it was opened at, the registry row's stored root. The two
    /// differ for a root whose path resolves elsewhere since it was
    /// registered, and a caller holding the row asks by the stored one.
    fn found_by(&self, key: &Path) -> bool {
        self.holds_workspace && (self.canonical_root == key || self.root == key)
    }

    fn router(&self) -> Router {
        self.artifacts.app.clone()
    }

    /// The keys a workspace runtime goes by: its canonical root and, when
    /// it differs, the root it was opened at, the registry row's stored
    /// root.
    fn keys(&self) -> Vec<PathBuf> {
        let mut keys = vec![self.canonical_root.clone()];
        if self.root != self.canonical_root {
            keys.push(self.root.clone());
        }
        keys
    }

    /// Tear the tenant down and await its teardown task with no bound; the
    /// lock check inside the task has the budget from its dispatch. The
    /// teardown of a runtime that was never published, or lost its
    /// publication, and of a terminal tenant.
    async fn shutdown(self) {
        self.teardown(None, None).await;
    }

    /// Tear the tenant down, awaiting its teardown task for at most `budget`
    /// from its dispatch and leaving it to run past that: a drain's
    /// teardown.
    async fn shutdown_with_budget(self, budget: Duration) {
        self.teardown(Some(budget), None).await;
    }

    /// Cancel the reindex, give the tenant's tasks their grace, drop the
    /// keepalive, then clear the cell and check that the workspace was let
    /// go, in one task of its own. Answers whether the workspace was let go
    /// by the time this stopped waiting: with a `budget`, the task is
    /// awaited that long from its dispatch and then left running.
    ///
    /// A close hands the task its `hold`. Such a task does not end at its
    /// deadline with the workspace still held: it keeps looking until the
    /// workspace is let go, and only then drops the hold. Without a hold
    /// the task ends at its deadline whatever it reads. A teardown dropped
    /// before the task is dispatched drops the hold with it, and the
    /// runtime's `Drop` clears the cell on a thread that holds no permit.
    /// A panicked task logs its error and counts as let go. The task's
    /// waits, for the cell and for the release, take no thread of the
    /// blocking pool; the cell's own teardown is a job of the pool.
    async fn teardown(mut self, budget: Option<Duration>, hold: Option<TeardownHold>) -> bool {
        // A blocking index pass keeps its workspace handle until the next
        // cancel check. Signal it before stopping the tenant tasks. A cell
        // that a reset or an import holds is not waited for: the clear
        // below cancels the indexer that cell then holds.
        self.artifacts.cell.cancel_reindex();
        self.artifacts.tasks.shutdown().await;
        // Socket owners must end their sessions before the release verifier
        // waits for the workspace handles those sessions hold.
        drop(std::mem::replace(
            &mut self.artifacts.keepalive,
            Box::new(()),
        ));
        let deadline = Instant::now() + budget.unwrap_or(WORKSPACE_SHUTDOWN_RELEASE_TIMEOUT);
        let cell = Arc::clone(&self.artifacts.cell);
        let root = self.root.clone();
        self.clear_started = true;
        // Clear joins both recovery and watcher threads, either of which can
        // be waiting on a filesystem that has stopped answering: that is a
        // job of the blocking pool. The waits for the cell and for the
        // workspace's release take no thread of it, since the owner they
        // wait for may be a job queued for the pool.
        let wait = tokio::spawn(async move {
            let Some((weak, lock_dir)) = cell.clear().await else {
                return true;
            };
            if wait_for_workspace_release(&root, &weak, &lock_dir, deadline).await {
                return true;
            }
            // The close has answered that the workspace is still releasing.
            // The hold, dropped as this task ends, keeps that answer until
            // the workspace is let go.
            if let Some(hold) = &hold {
                wait_for_late_release(&weak, &lock_dir, hold).await;
            }
            false
        });
        // The task measures its deadline in real time. This wait runs for
        // the same budget on the runtime's clock, from the same moment, so a
        // clock that a test has paused and advanced does not end it before
        // the task has had its time.
        let result = match budget {
            Some(budget) => match tokio::time::timeout(budget, wait).await {
                Ok(result) => result,
                Err(_) => {
                    tracing::warn!(root = %self.root.display(), prefix = %self.handle.prefix, "workspace teardown exceeded the shutdown deadline; leaving it in the background");
                    return false;
                }
            },
            None => wait.await,
        };
        match result {
            Ok(released) => released,
            Err(error) => {
                tracing::warn!(%error, "workspace teardown panicked");
                true
            }
        }
    }
}

/// What a close takes after it detaches a workspace runtime and hands to
/// its teardown hop until the workspace is let go: a teardown permit under
/// each key the workspace went by, and what ends the retry state with them.
///
/// Dropping it removes the words `workspace is still releasing; retry` from
/// the rows under those keys, only where a row still reads them, and lets
/// the permits go, in one step under the mount-state mutex, where every
/// take of and look at a teardown permit runs. So no look finds a permit
/// held once the words are gone, and words written from a held permit are
/// always removed. It then tells the feed, which also wakes an open that
/// waits for the teardown to return.
struct TeardownHold {
    keys: Vec<PathBuf>,
    permits: Vec<OwnedMutexGuard<()>>,
    mount_state: Arc<Mutex<HashMap<PathBuf, MountState>>>,
    changed: Arc<Notify>,
    late_poll: Duration,
    #[cfg(test)]
    before_look: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl Drop for TeardownHold {
    fn drop(&mut self) {
        {
            let mut states = self.mount_state.lock().unwrap_or_else(|e| e.into_inner());
            for key in &self.keys {
                if matches!(
                    states.get(key),
                    Some(MountState::Error(reason)) if reason == WORKSPACE_STILL_RELEASING
                ) {
                    states.remove(key);
                }
            }
            self.permits.clear();
        }
        self.changed.notify_waiters();
    }
}

impl Drop for HostedWorkspaceRuntime {
    fn drop(&mut self) {
        if self.clear_started {
            return;
        }
        // Cancellation can precede the teardown task, or the host can drop
        // without a shutdown. Neither path may join a stuck root inline: the
        // clear runs on a thread of its own, under a runtime of that thread's,
        // whose blocking pool takes the cell's teardown.
        self.artifacts.cell.cancel_reindex();
        self.artifacts.tasks.cancel_and_abort();
        let cell = Arc::clone(&self.artifacts.cell);
        let keepalive = std::mem::replace(&mut self.artifacts.keepalive, Box::new(()));
        if let Err(error) = std::thread::Builder::new()
            .name("chan-workspace-teardown".into())
            .spawn(move || {
                drop(keepalive);
                match tokio::runtime::Builder::new_current_thread().build() {
                    Ok(runtime) => drop(runtime.block_on(cell.clear())),
                    Err(error) => {
                        tracing::warn!(%error, "could not start the workspace teardown's runtime")
                    }
                }
            })
        {
            tracing::warn!(%error, "could not start workspace teardown thread");
        }
    }
}

struct WorkspaceCloseGuard<'a> {
    host: &'a WorkspaceHost,
    keys: Vec<PathBuf>,
    armed: bool,
}

impl Drop for WorkspaceCloseGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.host.clear_mount_closing_by_keys(&self.keys);
            self.host.notify_window_change();
        }
    }
}

/// One mounted root's health check in flight, shared by the probe ticks
/// that wait on it.
#[derive(Default)]
struct RootProbe {
    state: Mutex<RootProbeState>,
    answered: std::sync::Condvar,
}

#[derive(Default)]
struct RootProbeState {
    outcome: Option<Result<bool, ChanError>>,
    /// The check has answered, whether or not a tick has taken its outcome.
    done: bool,
    /// Ticks whose budget ran out while the check was still running.
    missed: u32,
    /// Ticks waiting on the check right now.
    waiting: u32,
}

/// What one probe tick learned from a root's health check.
enum RootProbeWait {
    /// The check answered with this outcome.
    Answered(Result<bool, ChanError>),
    /// The tick's budget ran out with the check still running; `missed`
    /// counts the ticks, this one included, whose budget it has run through.
    Overdue { missed: u32 },
    /// The check answered and another tick took its outcome.
    Taken,
}

impl RootProbe {
    /// Hand the check's outcome to a tick waiting on it, or back to the
    /// checking thread when no tick is: an answer that lands after every tick
    /// that joined the check has returned is the thread's to fold in.
    fn answer(&self, outcome: Result<bool, ChanError>) -> Option<Result<bool, ChanError>> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.done = true;
        if state.waiting == 0 {
            return Some(outcome);
        }
        state.outcome = Some(outcome);
        self.answered.notify_all();
        None
    }

    /// Wait until `deadline` for the check's outcome.
    fn wait_until(&self, deadline: Instant) -> RootProbeWait {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.waiting += 1;
        let wait = loop {
            if let Some(outcome) = state.outcome.take() {
                break RootProbeWait::Answered(outcome);
            }
            if state.done {
                break RootProbeWait::Taken;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                state.missed += 1;
                break RootProbeWait::Overdue {
                    missed: state.missed,
                };
            }
            state = self
                .answered
                .wait_timeout(state, remaining)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        };
        state.waiting -= 1;
        wait
    }
}

struct WorkspaceMountGuard<'a> {
    host: &'a WorkspaceHost,
    root: PathBuf,
    armed: bool,
}

struct WorkspaceOpenCancellation(Arc<std::sync::atomic::AtomicBool>);

impl Drop for WorkspaceOpenCancellation {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Release);
    }
}

// A blocking open's answer and the mount permit it carried, until the async
// caller receives both. A caller that leaves once the open has completed
// never receives, and drops the answer on its own thread, a runtime worker in
// the servers. Stopping the workspace's startup recovery joins a worker that
// can be inside a filesystem call on the root, so while the runtime runs an
// unreceived workspace is released on the blocking pool, and the permit goes
// there with it. A runtime that is shutting down takes no new task, and may
// run or drop one already queued. Either way the release is made outside
// the pool's lock: on a thread of the pool, which runs the task or drops
// it, or on the thread that drops the answer.
struct OpenAnswer {
    opened: Option<Result<Arc<Workspace>, ChanError>>,
    permit: Option<OwnedMutexGuard<()>>,
}

impl OpenAnswer {
    fn receive(
        mut self,
    ) -> (
        Result<Arc<Workspace>, ChanError>,
        Option<OwnedMutexGuard<()>>,
    ) {
        let opened = self
            .opened
            .take()
            .expect("an open's answer is received once");
        (opened, self.permit.take())
    }
}

impl Drop for OpenAnswer {
    fn drop(&mut self) {
        let Some(Ok(workspace)) = self.opened.take() else {
            return;
        };
        let unreceived = UnreceivedOpen {
            workspace,
            _permit: self.permit.take(),
        };
        // Outside a runtime there is no pool to hand the release to, and
        // this thread makes it.
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        // The release sits in a slot that the pool's task and this thread
        // both own. The task takes it out and makes it on its pool thread.
        // A runtime that is shutting down refuses a new task, and runs or
        // drops one it had queued. When it refuses the task it does so
        // inside the spawn, holding the pool's own lock, which every
        // blocking spawn of that runtime takes: this thread's owner keeps
        // that drop from being the slot's last, and the release is made
        // below, once the spawn has returned. A thread of its pool that is
        // still working through the queue runs a queued task, and the
        // release is made there. One that has seen the shutdown drains the
        // queue and drops the task, under no lock, and makes the release
        // unless this thread still owns the slot. The pool panics when the
        // OS gives it no thread and it has none, with the task already
        // queued for the first thread it gets. A drop does not unwind, so
        // that is logged and nothing else.
        let slot = Arc::new(Mutex::new(Some(unreceived)));
        let handed = Arc::clone(&slot);
        let spawned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            runtime.spawn_blocking(move || {
                let unreceived = handed.lock().unwrap_or_else(|e| e.into_inner()).take();
                drop(unreceived);
            });
        }));
        if spawned.is_err() {
            tracing::warn!("no blocking thread could start to release an unreceived open");
        }
        drop(slot);
    }
}

// An opened workspace nobody received. Its drop stops and joins the
// workspace's startup recovery, whose worker holds the workspace while it
// runs. The fields then drop in order, so the workspace releases its flock
// before the permit admits the next open, on whichever thread drops this.
struct UnreceivedOpen {
    workspace: Arc<Workspace>,
    _permit: Option<OwnedMutexGuard<()>>,
}

impl Drop for UnreceivedOpen {
    fn drop(&mut self) {
        self.workspace.stop_open_recovery();
    }
}

impl Drop for WorkspaceMountGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.host.settle_interrupted_mount(&self.root);
        }
    }
}

/// Which mount a close takes at its prefix.
#[derive(Clone, Copy)]
enum CloseOf<'a> {
    /// Whatever is mounted there.
    Prefix,
    /// The mount an open returned, while no idempotent open has handed it to
    /// another caller.
    Mount(&'a HostedWorkspace),
    /// The workspace mount a removal named when it claimed its row, by the
    /// identity that mount was published with, whoever was handed it since.
    Named(&'a Arc<std::sync::atomic::AtomicBool>),
}

impl CloseOf<'_> {
    /// Whether `runtime`, found at the close's prefix, is the mount this
    /// close takes. A handle or a removal keeps the identity's allocation
    /// alive, so a newer mount cannot reuse its address while it is
    /// compared.
    fn names(&self, runtime: &HostedWorkspaceRuntime) -> bool {
        match self {
            CloseOf::Prefix => true,
            CloseOf::Mount(expected) => {
                Arc::ptr_eq(&runtime.mount_identity, &expected.mount_identity)
                    && !runtime
                        .mount_identity
                        .load(std::sync::atomic::Ordering::Relaxed)
            }
            CloseOf::Named(identity) => {
                runtime.holds_workspace && Arc::ptr_eq(&runtime.mount_identity, identity)
            }
        }
    }
}

/// What a close's hold on a mounted workspace's editors found, before the
/// close detaches anything ([`WorkspaceHost::hold_editors`]).
enum HeldEditors {
    /// The editors are held, frozen until `hold` drops; nothing to hold for
    /// a tenant with no workspace. `identity` is the identity of the mount
    /// whose editors these are, which the close's detach requires of the
    /// runtime it takes: a mount published at the prefix since is another
    /// mount, whose editors this hold never looked at.
    Held {
        hold: crate::tenant::EditorHold,
        identity: Arc<std::sync::atomic::AtomicBool>,
    },
    /// The mount named is not at the prefix.
    NotFound,
    /// Live terminals refuse a close that is not forced; looked at before
    /// the hold, so nothing was frozen.
    Refused { active_terminals: usize },
}

/// What a close's section of the tenant map did.
enum Detached {
    /// The mount named is not at the prefix: nothing is, or another mount.
    NotFound,
    /// Live terminals refused the close.
    Refused { active_terminals: usize },
    /// The runtime, marked closing and out of the map.
    Taken(Box<HostedWorkspaceRuntime>),
}

/// What a close by root learned of the workspace's registry row.
enum ClosingRow {
    /// The keys the workspace goes by: the root the row stores and the
    /// canonical path it last resolved to, or for a mounted workspace the
    /// root its runtime was opened at and the runtime's canonical root.
    Found { stored: PathBuf, resolved: PathBuf },
    /// No row goes by the root.
    Absent,
    /// The root was not asked: a lookup of it whose caller gave up has not
    /// returned.
    Unasked,
}

impl ClosingRow {
    fn stored(&self) -> Option<&Path> {
        match self {
            ClosingRow::Found { stored, .. } => Some(stored),
            ClosingRow::Absent | ClosingRow::Unasked => None,
        }
    }

    /// Every key the workspace's lifecycle row can be under: `target`, the
    /// key the close resolved, and the keys the workspace goes by. A
    /// devserver marks a mount attempt under the root a row stores.
    fn lifecycle_keys(&self, target: &Path) -> Vec<PathBuf> {
        let mut keys = vec![target.to_path_buf()];
        if let ClosingRow::Found { stored, resolved } = self {
            for key in [stored, resolved] {
                if !keys.contains(key) {
                    keys.push(key.clone());
                }
            }
        }
        keys
    }
}

/// The paths a removal's claim holds, in the host's list of outstanding
/// unregisters for as long as this lives. It is moved into the unregister's
/// closure, so it leaves the list when that closure ends, however it ends,
/// or is dropped unrun, whether or not the removal's caller still waits.
///
/// It leaves the list before that closure lets its share of the claim go,
/// on every path, so a path in the list is a path that removal's claim
/// still holds: nothing else can hold it then, and a removal refused while
/// it is listed was refused by that claim. A removal that meets the claim
/// in the instant after the entry has left is answered as for any other
/// hold, which changes nothing.
struct OutstandingUnregister {
    list: Arc<Mutex<Vec<PathBuf>>>,
    keys: Vec<PathBuf>,
}

impl OutstandingUnregister {
    fn begin(list: &Arc<Mutex<Vec<PathBuf>>>, keys: Vec<PathBuf>) -> Self {
        list.lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend(keys.iter().cloned());
        Self {
            list: Arc::clone(list),
            keys,
        }
    }
}

impl Drop for OutstandingUnregister {
    fn drop(&mut self) {
        let mut list = self.list.lock().unwrap_or_else(|e| e.into_inner());
        for key in &self.keys {
            if let Some(at) = list.iter().position(|listed| listed == key) {
                list.remove(at);
            }
        }
    }
}

struct WorkspaceRemoveGuard<'a> {
    host: &'a WorkspaceHost,
    key: PathBuf,
    error: Option<String>,
    /// Set by the unregister hop, under the mount-state lock, once the
    /// workspace is unregistered and its row cleared.
    unregistered: Arc<std::sync::atomic::AtomicBool>,
    armed: bool,
}

impl WorkspaceRemoveGuard<'_> {
    fn new(host: &WorkspaceHost, key: PathBuf) -> WorkspaceRemoveGuard<'_> {
        WorkspaceRemoveGuard {
            host,
            key,
            error: None,
            unregistered: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            armed: true,
        }
    }
}

impl Drop for WorkspaceRemoveGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let reason = self.error.take().unwrap_or_else(|| {
            if std::thread::panicking() {
                "workspace removal panicked; retry".into()
            } else {
                "workspace removal cancelled; retry".into()
            }
        });
        {
            let mut state = self
                .host
                .mount_state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            // A caller dropped during the unregister hop leaves the hop
            // running. Once it has unregistered the workspace and cleared the
            // row, an error row would name a workspace the launcher can no
            // longer list or retry, so the removal stands as completed.
            if self.unregistered.load(std::sync::atomic::Ordering::SeqCst) {
                return;
            }
            state.insert(self.key.clone(), MountState::Error(reason));
        }
        self.host.notify_window_change();
    }
}

/// How far a prepared removal has gone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemovalProgress {
    /// Nothing of the workspace has been changed.
    Untouched,
    /// The removal took its runtime out of the host, or found none and
    /// took its address. What it records from here on, the off first,
    /// stands whatever it then answers.
    CloseCommitted,
}

/// The workspace mount a removal named.
struct SelectedRuntime {
    prefix: String,
    /// The identity the mount was published with. Held here, its allocation
    /// cannot be the address of a newer mount.
    identity: Arc<std::sync::atomic::AtomicBool>,
}

/// A removal that has named and claimed what it acts on and has changed
/// nothing ([`WorkspaceHost::prepare_workspace_removal`]). It holds the
/// root's lock and its claim until it drops; its unregister, once
/// dispatched, keeps a share of the claim to its own end, also when this
/// drops first.
pub struct PreparedWorkspaceRemoval<'a> {
    host: &'a WorkspaceHost,
    /// The path the removal was asked for, lexically normalized.
    asked: PathBuf,
    /// The key the root's lock is held under.
    target: PathBuf,
    claim: WorkspaceClaim,
    selected: Option<SelectedRuntime>,
    progress: RemovalProgress,
    _root_lock: KeyedLockGuard<'a, PathBuf>,
}

impl PreparedWorkspaceRemoval<'_> {
    /// How far the removal has gone. After an error of
    /// [`execute`](Self::execute), `Untouched` says that nothing of the
    /// workspace was changed, and `CloseCommitted` that it is out of the
    /// host with its off recorded.
    pub fn progress(&self) -> RemovalProgress {
        self.progress
    }

    /// Run the removal: unmount the workspace if it is mounted, unregister
    /// it, then forget its overlay rows and purge its window records, as
    /// [`WorkspaceHost::remove_workspace_for_root`] documents. `unsaved`
    /// decides the editor recovery records the unregister would wipe
    /// ([`WorkspaceHost::remove_workspace_for_root_with`]).
    ///
    /// The runtime it detaches is the one it named, by the identity that
    /// mount was published with, in the close's one section of the tenant
    /// map. A runtime that is gone from its prefix by then, or replaced by
    /// another mount, answers [`ChanError::WorkspaceAlreadyOpen`] with
    /// nothing changed: the removal does not go on as for a workspace that
    /// was never mounted, and does not close what took the prefix.
    ///
    /// With no runtime named, the removal looks at its address and commits
    /// in one write section of the tenant map: a tenant at the prefix its
    /// row derives, or a workspace that goes by a path it holds, answers
    /// the same error with nothing changed. From that section on the claim
    /// refuses a publication of the row, and nothing the removal does is
    /// by prefix, so a terminal tenant that takes the prefix later is left
    /// alone.
    pub async fn execute(
        &mut self,
        force: bool,
        unsaved: UnsavedText,
    ) -> Result<WorkspaceLifecycleOutcome, Error> {
        let host = self.host;
        let held = self.claim.keys();
        let holds = |key: &Path| held.iter().any(|kept| kept == key);
        let stored = self.claim.row().map(|row| row.root_path.clone());
        let resolved = self
            .claim
            .row()
            .map(|row| row.cached_canonical_path().to_path_buf());
        // The key the removal marks itself under and names the writer
        // lock's holder by: the root's key, unless another workspace goes
        // by it, and then the root the row stores.
        let own_key = match &stored {
            Some(stored) if !holds(&self.target) => stored.clone(),
            _ => self.target.clone(),
        };
        // What the removal acts under, each a path its claim holds: the
        // spellings its overlay rows are kept under, the keys its
        // lifecycle row can be under, and the paths its window records
        // store.
        let held_of = |paths: [Option<&PathBuf>; 3]| {
            let mut kept: Vec<PathBuf> = Vec::new();
            for path in paths.into_iter().flatten() {
                if holds(path) && !kept.contains(path) {
                    kept.push(path.clone());
                }
            }
            kept
        };
        let spellings: Vec<String> = held_of([Some(&self.target), stored.as_ref(), None])
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect();
        let lifecycle = held_of([Some(&self.target), stored.as_ref(), resolved.as_ref()]);
        let window_keys = held_of([Some(&self.target), Some(&self.asked), stored.as_ref()]);

        match &self.selected {
            Some(selected) => {
                // Before anything closes, the mounted workspace's editors
                // stop taking edits and write what they hold. Text that
                // reached neither its file nor its record refuses the
                // removal here, with every session open, unless the removal
                // discards it, and so does text in the record store or the
                // drafts, below. The hold keeps the editors frozen through
                // the close, so no edit enters a session between this look
                // and its close.
                let named = CloseOf::Named(&selected.identity);
                let refuse = matches!(unsaved, UnsavedText::Refuse);
                let (_editors, held) = match host
                    .hold_editors(&selected.prefix, named, force, refuse)
                    .await?
                {
                    HeldEditors::Held { hold, identity } => (hold, identity),
                    HeldEditors::NotFound => {
                        return Err(Error::Core(ChanError::WorkspaceAlreadyOpen));
                    }
                    HeldEditors::Refused { active_terminals } => {
                        return Ok(WorkspaceLifecycleOutcome::Refused { active_terminals });
                    }
                };
                // What the unregister's guard would refuse over refuses the
                // removal here, before the workspace is let go, its editors
                // thawed as the hold's own refusal leaves them: a CLI one
                // release behind that hears a refusal unregisters the
                // workspace and deletes its metadata directory itself once
                // the writer lock is free, and stops while it is held. The
                // guard at the wipe still looks, for what reaches the store
                // or the drafts after this look.
                if matches!(unsaved, UnsavedText::Refuse) {
                    if let Some(row) = self.claim.row() {
                        let paths = host.library.workspace_paths_for_row(row);
                        host.off_runtime(move || {
                            chan_workspace::sidecar_store::refuse_over_unsaved_text(
                                &paths.editor_sessions,
                                Some(&paths.drafts),
                            )
                        })
                        .await?
                        .map_err(Error::Core)?;
                    }
                }
                let runtime = match host.detach_runtime(&selected.prefix, force, named, &held)? {
                    Detached::NotFound => {
                        return Err(Error::Core(ChanError::WorkspaceAlreadyOpen));
                    }
                    Detached::Refused { active_terminals } => {
                        return Ok(WorkspaceLifecycleOutcome::Refused { active_terminals });
                    }
                    Detached::Taken(runtime) => runtime,
                };
                self.progress = RemovalProgress::CloseCommitted;
                host.close_detached(*runtime, Some(&own_key)).await?;
                host.clear_workspace_lifecycle_by_keys(&lifecycle);
            }
            None => {
                {
                    let workspaces = host
                        .workspaces
                        .write()
                        .map_err(|_| Error::Config("workspace host lock poisoned".into()))?;
                    let prefix = stored
                        .as_deref()
                        .and_then(|stored| registered_workspace_prefix(stored).ok());
                    let taken = prefix.is_some_and(|prefix| workspaces.contains_key(&prefix))
                        || workspaces.values().any(|runtime| {
                            runtime.holds_workspace && held.iter().any(|key| runtime.found_by(key))
                        });
                    if taken {
                        return Err(Error::Core(ChanError::WorkspaceAlreadyOpen));
                    }
                    self.progress = RemovalProgress::CloseCommitted;
                }
                // A registered workspace is recorded off before its
                // unregister, so one whose unregister is then refused stays
                // registered and off.
                if stored.is_some() {
                    if let Some(overlay) = host.workspace_overlay() {
                        overlay.set_each(&spellings, false);
                    }
                }
                host.clear_workspace_lifecycle_by_keys_except_closing(&lifecycle);
            }
        }

        let mut removing = WorkspaceRemoveGuard::new(host, own_key.clone());
        host.mark_mount_removing_by_key(&own_key);
        // The unregister's permit can be held by an unregister whose caller
        // left and whose registry call has not returned. Wait for it as long
        // as an open waits for its mount permit, then answer as that open
        // does before the unregister, so the root's lock goes back to its
        // other callers. What the close did stands; the unregister that
        // holds the permit forgets its off rows once it returns.
        #[cfg(test)]
        let release_budget = host.open_release_budget;
        #[cfg(not(test))]
        let release_budget = WORKSPACE_OPEN_RELEASE_TIMEOUT;
        let permit = match tokio::time::timeout(
            release_budget,
            host.root_calls
                .lock(&(self.target.clone(), RootCall::RegistryWrite)),
        )
        .await
        {
            Ok(held) => held.into_owned(),
            Err(_) => {
                removing.error = Some(WORKSPACE_STILL_RELEASING.into());
                return Err(Error::Core(ChanError::WorkspaceAlreadyOpen));
            }
        };
        // Nothing keyed by the workspace changes before the unregister has
        // answered: a refused one keeps the overlay rows and the window
        // records of a workspace still registered, and a caller that gives
        // up at any await leaves either that workspace with a retryable row
        // or a removal the hop finishes.
        //
        // The hop runs to its end even when the caller is dropped during it,
        // so it owns a share of the claim, and once the registry has
        // answered it forgets the overlay rows, clears the row and purges
        // the window records itself: no await separates the unregister from
        // the last of its bookkeeping. It takes the overlay's locks, then
        // the mount state's mutex, then the purge's locks, each alone, after
        // the registry's lock is released, and lets its share of the claim
        // go last.
        // From here the unregister runs to its end whether or not this
        // caller waits, holding its share of the claim. A caller that leaves
        // meanwhile leaves the row reading that the workspace is still
        // releasing, which is what a removal, an open or a registration
        // that meets that claim answers; the unregister clears the row when
        // it has removed the workspace. The words are for a reader of the
        // row. What tells a later removal that this one stands in its way
        // is the list below, which the unregister leaves when it ends.
        removing.error = Some(WORKSPACE_STILL_RELEASING.into());
        let outstanding = OutstandingUnregister::begin(&host.unregisters_outstanding, held.clone());
        let (removed, purged) = {
            let claim = self.claim.clone();
            let holder = own_key.clone();
            let weak_host = host.self_weak.get().cloned();
            let keys = lifecycle.clone();
            let window_keys = window_keys.clone();
            let overlay = host.workspace_overlay().cloned();
            let mount_state = Arc::clone(&host.mount_state);
            let changed = Arc::clone(&host.library_change_notify);
            let unregistered = Arc::clone(&removing.unregistered);
            let builder = Arc::clone(&host.builder);
            #[cfg(test)]
            let probe = host.removal_hop_probe.lock().unwrap().clone();
            let hop = host.off_runtime(move || {
                let _permit = permit;
                // Let go before the claim on every path: here it is a
                // local of the body, which an early return drops ahead
                // of the captured claim, and the end of the body drops
                // it by name first.
                let outstanding = outstanding;
                #[cfg(test)]
                if let Some(probe) = probe {
                    probe(RemovalHop::Unregister);
                }
                // The row the removal claimed, by what the claim
                // captured of it: named again by a path, a root that
                // resolves elsewhere since the registry was loaded
                // finds another row or none.
                let removed = unregister_claimed_row(&claim, &holder, unsaved, builder.as_ref())?;
                // Found or not, the removal answers as if the workspace
                // is gone, and an off recorded before this point, by the
                // removal's close, by a removal refused at its permit or
                // by another close, would name a path a devserver's start
                // registers again. A failed unregister returns above and
                // keeps the rows and the windows of a workspace still
                // registered.
                if let Some(overlay) = &overlay {
                    overlay.forget_each(&spellings);
                }
                {
                    let mut state = mount_state.lock().unwrap_or_else(|e| e.into_inner());
                    for key in &keys {
                        state.remove(key);
                    }
                    unregistered.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                changed.notify_waiters();
                // FORGET is the only path that purges the window
                // records: the workspace is gone for good, so its layout
                // goes too. (OFF unmounts and leaves the records,
                // filtered from the live feed until ON restores them.)
                // The host is reached through its own handle, so the
                // purge runs here whether or not the caller still
                // waits; with no handle the caller purges once this has
                // answered.
                let purged = match weak_host.as_ref().and_then(Weak::upgrade) {
                    Some(host) => {
                        host.discard_windows_at(&window_keys);
                        true
                    }
                    None => false,
                };
                drop(outstanding);
                drop(claim);
                Ok::<_, ChanError>((removed, purged))
            });
            // An unregister that does not answer, its root's filesystem
            // holding a call it makes, is left to end by itself: the
            // removal answers that the workspace is still releasing, as a
            // caller that left does, and the row reads those words until the
            // hop ends.
            let Ok(hop) = tokio::time::timeout(host.removal_hop_budget(), hop).await else {
                return Err(Error::Core(ChanError::WorkspaceAlreadyOpen));
            };
            match hop {
                Ok(Ok(answer)) => answer,
                Ok(Err(error)) => {
                    let error = Error::from(error);
                    // A handle of the root that this process still holds is
                    // an earlier call that has not let go, as it is for an
                    // open: the row reads the words a retry answers.
                    removing.error = Some(match &error {
                        Error::Core(ChanError::WorkspaceAlreadyOpen) => {
                            WORKSPACE_STILL_RELEASING.into()
                        }
                        other => other.to_string(),
                    });
                    return Err(error);
                }
                Err(error) => {
                    removing.error = Some(error.to_string());
                    return Err(error);
                }
            }
        };
        if !purged {
            host.discard_windows_at(&window_keys);
        }
        removing.armed = false;
        if removed {
            Ok(WorkspaceLifecycleOutcome::Completed)
        } else {
            Ok(WorkspaceLifecycleOutcome::NotFound)
        }
    }
}

impl WorkspaceHost {
    /// Create an empty host backed by the caller's `Library`, with no
    /// desktop attached (window-lifecycle ops refuse; the title map stays
    /// empty). The standalone and test path.
    pub fn new(library: Library, builder: Arc<dyn TenantBuilder>) -> Self {
        Self::with_desktop_bridge(library, DesktopBridge::default(), builder)
    }

    /// Create a host whose tenants share `desktop` -- chan-desktop passes a
    /// bridge carrying the window-ops channel and the title map so
    /// `cs window <op>` reaches the Tauri app and `GET /api/windows` shows
    /// real titles. `builder` is the route layer's tenant constructor
    /// (chan-server's `RouteLayer`).
    pub fn with_desktop_bridge(
        library: Library,
        desktop: DesktopBridge,
        builder: Arc<dyn TenantBuilder>,
    ) -> Self {
        Self {
            library,
            workspaces: RwLock::new(HashMap::new()),
            publication_closed: std::sync::atomic::AtomicBool::new(false),
            desktop,
            root_locks: RootLocks::default(),
            unregisters_outstanding: Arc::default(),
            root_calls: RootCalls::default(),
            root_probes: Arc::default(),
            root_keys: RootKeys::default(),
            #[cfg(test)]
            open_thread_probe: std::sync::Mutex::new(None),
            #[cfg(test)]
            revalidate_thread_probe: std::sync::Mutex::new(None),
            #[cfg(test)]
            revalidate_probe: std::sync::Mutex::new(None),
            #[cfg(test)]
            root_health_reconciled: std::sync::Mutex::new(None),
            #[cfg(test)]
            blocking_thread_probe: std::sync::Mutex::new(None),
            #[cfg(test)]
            open_release_probe: std::sync::Mutex::new(None),
            #[cfg(test)]
            open_attempt_probe: std::sync::Mutex::new(None),
            #[cfg(test)]
            reuse_key_probe: std::sync::Mutex::new(None),
            #[cfg(test)]
            late_release_probe: std::sync::Mutex::new(None),
            #[cfg(any(test, feature = "test-util"))]
            close_mark_detach_probe: std::sync::Mutex::new(None),
            #[cfg(test)]
            teardown_wait_probe: std::sync::Mutex::new(None),
            #[cfg(test)]
            open_release_budget: WORKSPACE_OPEN_RELEASE_TIMEOUT,
            #[cfg(any(test, feature = "test-util"))]
            shutdown_release_budget: Mutex::new(None),
            #[cfg(any(test, feature = "test-util"))]
            late_release_poll: OnceLock::new(),
            #[cfg(test)]
            root_check_probe: std::sync::Mutex::new(None),
            #[cfg(test)]
            removal_hop_probe: std::sync::Mutex::new(None),
            #[cfg(test)]
            close_off_probe: std::sync::Mutex::new(None),
            #[cfg(test)]
            removal_point_probe: std::sync::Mutex::new(None),
            builder,
            self_weak: OnceLock::new(),
            window_registry: OnceLock::new(),
            workspace_overlay: OnceLock::new(),
            devserver_registry: OnceLock::new(),
            gateway_registry: OnceLock::new(),
            devserver_feed: OnceLock::new(),
            local_color: OnceLock::new(),
            local_theme: OnceLock::new(),
            library_id: OnceLock::new(),
            tmux_controls: Arc::new(Mutex::new(HashMap::new())),
            control_identity: OnceLock::new(),
            #[cfg(target_os = "linux")]
            terminal_fd_parker: OnceLock::new(),
            terminal_tenant_prefix: OnceLock::new(),
            last_routed_standalone: Mutex::new(None),
            control_tenants: RwLock::new(HashMap::new()),
            library_change_notify: Arc::new(Notify::new()),
            local_color_notify: Arc::new(Notify::new()),
            local_theme_notify: Arc::new(Notify::new()),
            root_fallback: Mutex::new(None),
            root_fallback_lease: Mutex::new(Weak::new()),
            hosts_tunnels: true,
            tunnels: chan_revtunnel::server::TunnelRegistry::new(),
            mount_state: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Refuse reverse tunnels on every tenant served by this host.
    pub fn without_tunnels(mut self) -> Self {
        self.hosts_tunnels = false;
        self
    }

    /// The host's reverse-tunnel registry. The launcher router's tunnel
    /// WebSocket routes attach control/data sockets here, and the tenant
    /// control-socket handler registers a tunnel per foreground `cs tunnel`
    /// (through the [`HostControl`] weak).
    pub fn tunnel_registry(&self) -> Arc<chan_revtunnel::server::TunnelRegistry> {
        Arc::clone(&self.tunnels)
    }

    /// Install this library's persisted window registry + its identity
    /// (`"local"` / `lib-<hex>`). Idempotent set-once; the window feed reads the
    /// registry, and `library_id` is stamped on every record. The embedder
    /// (devserver / desktop) builds the registry at its store path and calls
    /// this once after wrapping the host in an `Arc`.
    pub fn install_window_registry(&self, registry: Arc<WindowRegistry>, library_id: String) {
        // Bridge the registry's own change signal (it fires on every
        // create/remove) into the aggregate library notify, so the watch feed
        // pushes on a mint/discard without the caller having to fire it. Skipped
        // outside a tokio runtime (unit tests don't run the feed); the task
        // lives for the host's lifetime.
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let reg_notify = registry.change_notify();
            let lib_notify = Arc::clone(&self.library_change_notify);
            // Arm before spawn so a change before the task's first poll is
            // seen: Notify keeps no permit for notify_waiters.
            let notified = Box::pin(Arc::clone(&reg_notify).notified_owned());
            handle.spawn(async move {
                // Re-arm the registry waiter before fanning out so a change
                // during the fan-out is not dropped (`Notify` keeps no permit
                // for `notify_waiters`).
                let mut notified = notified;
                loop {
                    notified.as_mut().await;
                    notified.set(Arc::clone(&reg_notify).notified_owned());
                    lib_notify.notify_waiters();
                }
            });
        }
        let _ = self.window_registry.set(registry);
        let _ = self.library_id.set(library_id);
    }

    /// Install the stable control-socket identity every tenant of this host
    /// binds under (the devserver's persisted `lib-<hex>`). Idempotent
    /// set-once, called before the first mount. A host that never installs
    /// one keeps pid-scoped control sockets, which is correct for
    /// window-spawned servers: their shells' `$CHAN_CONTROL_SOCKET` going
    /// stale on process death is the truth, not a bug.
    pub fn install_control_identity(&self, identity: String) {
        let _ = self.control_identity.set(identity);
    }

    /// Install the systemd fd-store parking hook. Must run before the first
    /// mount: the hook reaches tenant registries only at their mount wiring,
    /// so an earlier-mounted tenant would never park.
    #[cfg(target_os = "linux")]
    pub fn install_terminal_fd_parker(&self, parker: FdStoreParker) {
        let _ = self.terminal_fd_parker.set(parker);
    }

    /// The installed stable control-socket identity, cloned per mount for the
    /// tenant builder. `None` on hosts that keep pid-scoped sockets.
    fn control_identity(&self) -> Option<String> {
        self.control_identity.get().cloned()
    }

    /// Fire the aggregate window-set change signal that the watch feed awaits.
    /// Called when a tenant mounts/unmounts (a workspace window's liveness in
    /// [`assemble_window_records`](Self::assemble_window_records) shifts);
    /// registry mint/discard fire it via the bridge in
    /// [`install_window_registry`](Self::install_window_registry).
    fn notify_window_change(&self) {
        self.library_change_notify.notify_waiters();
    }

    /// This library's persisted window registry, once installed.
    pub fn window_registry(&self) -> Option<&Arc<WindowRegistry>> {
        self.window_registry.get()
    }

    /// The live tmux control-mode connections in this library's terminals
    /// and connected devservers, as the window feed and
    /// `GET /api/library/tmux` list them.
    pub fn tmux_connections(&self) -> Vec<TmuxConnectionRecord> {
        let mut records = self
            .window_registry()
            .map(|registry| registry.tmux_connections())
            .unwrap_or_default();
        if let Some(feed) = self.devserver_feed() {
            records.extend(feed.tmux_connections());
        }
        records
    }

    /// A client's request of the live tmux connection `connection` (a
    /// control session's id). `false` when no such connection is live, and
    /// nothing was asked.
    pub fn tmux_request(&self, connection: &str, request: TmuxRequest) -> bool {
        let control = self
            .tmux_controls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(connection)
            .cloned();
        control.is_some_and(|control| control.request(request))
    }

    /// Install this library's persisted workspace on/off overlay. Idempotent
    /// set-once; the embedder (devserver / desktop) builds it at its store path
    /// (co-located with the window registry) and calls this once after wrapping
    /// the host in an `Arc`. The boot/restore path reads it to re-serve the
    /// workspaces that were on; toggles write it.
    pub fn install_workspace_overlay(&self, overlay: Arc<WorkspaceOverlay>) {
        let _ = self.workspace_overlay.set(overlay);
    }

    /// This library's persisted workspace on/off overlay, once installed.
    pub fn workspace_overlay(&self) -> Option<&Arc<WorkspaceOverlay>> {
        self.workspace_overlay.get()
    }

    /// Install the launcher's devserver registry. Idempotent set-once; chan-desktop
    /// calls this once (next to [`install_workspace_overlay`](
    /// Self::install_workspace_overlay)) with an impl over its config. A host that
    /// never installs one answers [`devserver_registry`](Self::devserver_registry)
    /// with `None` -- the headless devserver / plain `chan serve`.
    pub fn install_devserver_registry(&self, registry: Arc<dyn DevserverRegistry>) {
        let _ = self.devserver_registry.set(registry);
    }

    /// The launcher's devserver registry, once installed. `None` on a host whose
    /// embedder installed none; the launcher routes then serve an empty devserver
    /// list and 404 mutation.
    pub fn devserver_registry(&self) -> Option<&Arc<dyn DevserverRegistry>> {
        self.devserver_registry.get()
    }

    /// Install the launcher's gateway registry. Idempotent set-once; chan-desktop
    /// calls this once (next to [`install_devserver_registry`](
    /// Self::install_devserver_registry)) with an impl over its config. A host
    /// that never installs one answers [`gateway_registry`](
    /// Self::gateway_registry) with `None` -- the headless devserver / plain
    /// `chan serve`.
    pub fn install_gateway_registry(&self, registry: Arc<dyn GatewayRegistry>) {
        let _ = self.gateway_registry.set(registry);
    }

    /// The launcher's gateway registry, once installed. `None` on a host whose
    /// embedder installed none; the launcher routes then serve an empty gateway
    /// list and 404 mutation.
    pub fn gateway_registry(&self) -> Option<&Arc<dyn GatewayRegistry>> {
        self.gateway_registry.get()
    }

    /// Install the launcher's connected-devserver feed. Idempotent set-once;
    /// chan-desktop calls this once with an impl over its live connections, so the
    /// launcher merges connected devservers' windows + workspaces. A host that
    /// never installs one (headless devserver / plain `chan serve`) merges nothing.
    pub fn install_devserver_feed(&self, feed: Arc<dyn DevserverFeedSource>) {
        let _ = self.devserver_feed.set(feed);
    }

    /// The launcher's connected-devserver feed, once installed. `None` on a host
    /// whose embedder installed none -- the launcher is then local-only.
    pub fn devserver_feed(&self) -> Option<&Arc<dyn DevserverFeedSource>> {
        self.devserver_feed.get()
    }

    /// Install the local library's pane-highlight colour store. Idempotent
    /// set-once; chan-desktop calls this once with an impl over its config. A host
    /// that never installs one reports the default accent and ignores writes.
    pub fn install_local_color_store(&self, store: Arc<dyn LocalColorStore>) {
        let _ = self.local_color.set(store);
    }

    /// The local library's pane-highlight colour store, once installed. `None` on
    /// a host whose embedder installed none (headless devserver / plain
    /// `chan serve`) -- the local colour is then the default accent.
    pub fn local_color_store(&self) -> Option<&Arc<dyn LocalColorStore>> {
        self.local_color.get()
    }

    /// Install the local machine's launcher-theme store. Idempotent set-once;
    /// chan-desktop calls this once with an impl over its config. A host that
    /// never installs one reports OS-follow and ignores writes.
    pub fn install_local_theme_store(&self, store: Arc<dyn LocalThemeStore>) {
        let _ = self.local_theme.set(store);
    }

    /// The launcher-theme store, once installed. `None` on a host whose embedder
    /// installed none (headless devserver / plain `chan serve`); the theme then
    /// follows the OS.
    pub fn local_theme_store(&self) -> Option<&Arc<dyn LocalThemeStore>> {
        self.local_theme.get()
    }

    /// The pane-highlight colour for a window of `library_id`, resolving each
    /// chan-library's own colour behind one accessor so the desktop injects it at
    /// mint time without knowing where each colour lives. `"local"` resolves to
    /// the local-library colour (the installed [`local_color_store`](
    /// Self::local_color_store)); a `lib-<hex>` id resolves to that connected
    /// devserver's own colour -- its remote `LocalColorStore`, fetched + cached by
    /// the desktop and surfaced through [`DevserverFeedSource::pane_color`]. (Each
    /// library's colour lives in THAT library's host, set from a pane's
    /// focus-border menu; there is no desktop-side per-devserver colour.) `None`  --
    /// no source installed, no matching devserver, or an unset colour -- means the
    /// editor falls back to the default accent.
    pub fn pane_color(&self, library_id: &str) -> Option<String> {
        if library_id == "local" {
            return self.local_color_store().and_then(|store| store.get());
        }
        self.devserver_feed()?.pane_color(library_id)
    }

    /// Install the library root's fallback router -- served by `host_dispatch`
    /// when no tenant prefix matches (the launcher SPA + its `/api/library/*`
    /// surface). An install while one is held is ignored. The embedder
    /// (devserver / desktop loopback) builds the launcher router in
    /// chan-server and calls this once after wrapping the host in an `Arc`,
    /// before `router()`. The root `/` returns 404 on a host that never
    /// installs one.
    ///
    /// The host holds the fallback while a router of the host exists and lets
    /// it go when the last one is dropped, so the embedder keeps the router
    /// it serves for as long as it serves. A host whose routers were all
    /// dropped answers 404 at the root until the next install, and that
    /// install takes.
    ///
    /// Only a router's drop lets the fallback go. One installed on a host
    /// that has no router, none built yet or all dropped, stays in the host
    /// until a router is built and dropped; if it holds the host, as the
    /// launcher router does, it keeps the host alive meanwhile, as every
    /// installed fallback did before. The desktop's start can return on an
    /// error between its install and its router, and the host of that
    /// failed start is kept that way.
    pub fn install_root_fallback(&self, router: Router) {
        let mut installed = locked(&self.root_fallback);
        if installed.is_none() {
            *installed = Some(router);
        }
    }

    /// The root fallback this host holds now.
    fn root_fallback(&self) -> Option<Router> {
        locked(&self.root_fallback).clone()
    }

    /// The lease a new router of this host carries: the one its other
    /// routers share, or a first one.
    fn lease_root_fallback(self: &Arc<Self>) -> Arc<RootFallbackLease> {
        let mut shared = locked(&self.root_fallback_lease);
        if let Some(lease) = shared.upgrade() {
            return lease;
        }
        let lease = Arc::new(RootFallbackLease {
            host: Arc::downgrade(self),
        });
        *shared = Arc::downgrade(&lease);
        lease
    }

    /// Let the root fallback go once no router of this host is left. A
    /// router built while the last lease was being dropped holds a new
    /// lease, and the fallback stays for it.
    fn release_root_fallback(&self) {
        let released = {
            let lease = locked(&self.root_fallback_lease);
            // Counted, not upgraded: a handle taken here could be the last
            // one, and its drop under this lock would come back for it.
            if lease.strong_count() > 0 {
                return;
            }
            locked(&self.root_fallback).take()
        };
        // Outside both locks: this drop releases the fallback's handles on
        // the host.
        drop(released);
    }

    /// This library's identity (`"local"` until a devserver installs its own).
    pub fn library_id(&self) -> &str {
        self.library_id.get().map(String::as_str).unwrap_or("local")
    }

    /// Whether a desktop window bridge is attached (chan-desktop embeds this
    /// host with a live `window_ops` channel). Distinguishes the desktop loopback
    /// surface from a headless devserver loopback so the launcher meta can
    /// advertise the right capabilities: a desktop drives native windows through
    /// the bridge, a devserver browser manages its own.
    pub fn has_desktop_bridge(&self) -> bool {
        self.desktop.window_ops.is_some()
    }

    /// The aggregate change signal the window-set watch feed awaits: fires on
    /// registry mint/discard, presence connect/disconnect, and tenant on/off.
    pub fn library_change_notify(&self) -> Arc<Notify> {
        self.library_change_notify.clone()
    }

    /// The colour-change signal the `local-color/watch` feed awaits.
    pub fn local_color_notify(&self) -> Arc<Notify> {
        self.local_color_notify.clone()
    }

    /// Fire the colour-change signal -- called after the local-colour store is
    /// written (`handle_set_local_color`), so every `local-color/watch`
    /// subscriber re-reads + re-applies the new colour.
    pub fn notify_local_color_change(&self) {
        self.local_color_notify.notify_waiters();
    }

    /// The theme-change signal the `local-theme/watch` feed awaits.
    pub fn local_theme_notify(&self) -> Arc<Notify> {
        self.local_theme_notify.clone()
    }

    /// Fire the theme-change signal, called after the launcher-theme store is
    /// written (`handle_set_local_theme`), so every `local-theme/watch`
    /// subscriber re-reads + re-applies the new theme.
    pub fn notify_local_theme_change(&self) {
        self.local_theme_notify.notify_waiters();
    }

    /// Fire the aggregate library-change signal so the window-set watch feed
    /// re-pushes a fresh snapshot. The public entry point chan-desktop calls when
    /// its connected-devserver feed or workspace cache changes (a devserver
    /// connects/disconnects, a remote window appears) -- the merged-in windows and
    /// workspaces shift without any local registry event to drive the push.
    pub fn signal_library_change(&self) {
        self.library_change_notify.notify_waiters();
    }

    /// Register the host's own `Arc`, so that per-tenant control sockets can
    /// reach the host for a `chan close` of a hosted path and a removal's
    /// unregister can purge the workspace's window records for a caller that
    /// has left. Idempotent; an embedder calls this once after wrapping the
    /// host in an `Arc`, as the devserver and the desktop do. A host that
    /// never calls it answers `Unserve` with an "unsupported" message, and a
    /// removal of its whose caller leaves during the unregister keeps the
    /// workspace's window records.
    pub fn install_self(self: &Arc<Self>) {
        let _ = self.self_weak.set(Arc::downgrade(self));
    }

    /// The unserve mode tenants built by this host carry: `Host(weak)` once
    /// [`install_self`](Self::install_self) ran, else `Unsupported`.
    fn unserve_mode(&self) -> UnserveMode {
        match self.self_weak.get() {
            Some(weak) => {
                // Unsized here, so the control socket reaches the host
                // without naming its concrete type.
                let control: Weak<dyn HostControl> = weak.clone();
                UnserveMode::Host(control)
            }
            None => UnserveMode::Unsupported,
        }
    }

    /// Return the shared workspace registry handle.
    pub fn library(&self) -> &Library {
        &self.library
    }

    /// The desktop bridge shared across this host's tenants. chan-desktop
    /// uses it to write window titles as it builds/destroys webviews.
    pub fn desktop_bridge(&self) -> &DesktopBridge {
        &self.desktop
    }

    /// Register `root` with an optional display name, using its canonical
    /// `key` from [`root_key`](Self::root_key) to serialize registry writes.
    ///
    /// Wait at most the open's release budget for a registration or removal
    /// already writing this root, then answer [`ChanError::WorkspaceAlreadyOpen`]
    /// without changing its row. The blocking registration owns the permit
    /// until it returns, including when its caller stops waiting, and holds
    /// no lifecycle lock. A caller that awaits the registration to its end
    /// finds the permit released, so its own open that follows does not wait
    /// for it; an open of the root by anyone else waits for the permit while
    /// the registration runs. Key resolution belongs inside the caller's
    /// request bound.
    pub async fn register_workspace_keyed(
        &self,
        root: &Path,
        key: &Path,
        display_name: Option<String>,
    ) -> Result<chan_workspace::KnownWorkspace, Error> {
        #[cfg(test)]
        let release_budget = self.open_release_budget;
        #[cfg(not(test))]
        let release_budget = WORKSPACE_OPEN_RELEASE_TIMEOUT;
        let permit = tokio::time::timeout(
            release_budget,
            self.root_calls
                .lock(&(key.to_path_buf(), RootCall::RegistryWrite)),
        )
        .await
        .map_err(|_| Error::Core(ChanError::WorkspaceAlreadyOpen))?
        .into_owned();
        let library = self.library.clone();
        let root = root.to_path_buf();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            library.register_workspace_with_name(&root, display_name)
        })
        .await
        .map_err(std::io::Error::other)?
        .map_err(Error::from)
    }

    /// Open a registered workspace path and mount it under
    /// `config.prefix`.
    ///
    /// The path must already be registered with this host's `Library`. This
    /// entry is not idempotent and takes no root lock, so its caller must not
    /// run it beside another open, a close or a removal of the same root.
    /// Beside an open of that root in flight, it answers
    /// `ChanError::WorkspaceAlreadyOpen` after the open's release budget and
    /// leaves the retry state on that open's row until the other open
    /// settles. The idempotent entry is
    /// [`open_or_get_registered_workspace`](Self::open_or_get_registered_workspace).
    pub async fn open_registered_workspace(
        &self,
        root: impl AsRef<Path>,
        config: ServeConfig,
    ) -> Result<HostedWorkspace, Error> {
        let root = root.as_ref();
        let key = self.root_key(root).await?;
        self.open_registered_workspace_keyed(root, key, config, None)
            .await
            .map(|(hosted, _used)| hosted)
    }

    /// Mount a registered root using its already-resolved canonical key for
    /// lifecycle bookkeeping. The caller retains any lifecycle root guard
    /// through this method's settlement. A mount permit follows the filesystem
    /// open, tenant construction and post-build root check, so an abandoned
    /// blocking hop admits no second open until it returns. A later open waits
    /// for that permit at most the open's release budget, then answers
    /// [`ChanError::WorkspaceAlreadyOpen`] as for an owner that has not
    /// released, and the root's row reads "workspace is still releasing;
    /// retry" unless the root is mounted.
    ///
    /// Holding its mount permit, the open waits inside the same budget for a
    /// registry write of the root that is outstanding, a registration or an
    /// unregister whose blocking call has not returned, under the root's key
    /// and the keys its registry row stores (`registry_writes_settled`), and
    /// answers the same way when the budget runs out first. It lets each
    /// registry-write permit go before it dispatches its filesystem open, so
    /// it neither refuses nor delays a later write of the root.
    ///
    /// Inside the same budget it then waits for a close's teardown of the
    /// root that has not let its workspace go, under the same keys, and
    /// answers the same way when the budget runs out first, having asked
    /// the root's filesystem nothing
    /// ([`teardowns_returned`](Self::teardowns_returned)).
    ///
    /// Starting and its success, failure or cancellation settlement share this
    /// body. The raw public entry is non-idempotent; the idempotent entry checks
    /// for an existing runtime under the root lock before entering it. Its
    /// expected metadata key refuses a row that changed while the open ran;
    /// the raw entry has no selected-row expectation.
    async fn open_registered_workspace_keyed(
        &self,
        root: &Path,
        key: PathBuf,
        config: ServeConfig,
        expected_metadata_key: Option<&str>,
    ) -> Result<(HostedWorkspace, WorkspaceUse), Error> {
        #[cfg(test)]
        let release_budget = self.open_release_budget;
        #[cfg(not(test))]
        let release_budget = WORKSPACE_OPEN_RELEASE_TIMEOUT;
        // Declared before the guard. While the permit is back in this frame,
        // through the tenant build and a failed mount's teardown, a caller
        // that leaves settles its row before the permit is released. While
        // the permit is with blocking work, or in a completed result nobody
        // received, it is released with that work instead. Under the
        // idempotent entry the root's lock, released after both, hides the
        // order from every other caller.
        let mut permit;
        // Mark the mount in flight (status `starting`) and fire the watch feed
        // so the launcher spins this row while the mount waits for its permit
        // and builds its tenant. Every registered open funnels through this
        // body, the idempotent open that the launcher, the desktop and the
        // devserver call and the raw registered open alike, so all of them
        // surface `starting`/`error` without routing the lifecycle themselves.
        let mut mounting = WorkspaceMountGuard {
            host: self,
            root: key,
            armed: true,
        };
        self.mark_mount_starting_by_key(&mounting.root);
        // The permit's holder can be a call whose caller left and whose
        // filesystem call has not returned. Wait for it as long as an open
        // waits for an in-process owner to let the workspace go, then answer
        // as for an owner that has not, so an idempotent caller gives its
        // root's lock back to a close or a removal.
        let deadline = tokio::time::Instant::now() + release_budget;
        let result = match tokio::time::timeout_at(
            deadline,
            self.root_calls
                .lock(&(mounting.root.clone(), RootCall::Mount)),
        )
        .await
        {
            Ok(held) => {
                permit = Some(held.into_owned());
                // The filesystem open reads the root's registry row before it
                // holds the writer lock, and a registration or an unregister
                // of the root can be outstanding, its caller gone. Wait for
                // each registry-write permit such a write can hold, inside
                // the same budget, and let it go at once: the open holds it
                // across nothing, so it neither refuses nor delays a later
                // write.
                // A close's teardown of the root that has not let its
                // workspace go keeps the writer lock. Wait for it inside
                // the same budget, taking no permit, before asking the
                // root's filesystem for a workspace it cannot hand out.
                match tokio::time::timeout_at(deadline, async {
                    self.registry_writes_settled(root, &mounting.root).await;
                    self.teardowns_returned(root, &mounting.root).await;
                })
                .await
                {
                    Ok(()) => {
                        self.open_registered_workspace_inner(
                            root,
                            &mut permit,
                            config,
                            release_budget,
                            expected_metadata_key,
                        )
                        .await
                    }
                    Err(_) => Err(Error::Core(ChanError::WorkspaceAlreadyOpen)),
                }
            }
            Err(_) => Err(Error::Core(ChanError::WorkspaceAlreadyOpen)),
        };
        self.settle_mount(&mounting.root, &result);
        mounting.armed = false;
        result
    }

    /// Wait until no registry write of the workspace an open of `root` reads
    /// is outstanding, by taking each registry-write permit such a write can
    /// hold and letting it go at once, one at a time.
    ///
    /// A registration holds its permit under the root's canonical key, `key`.
    /// A removal holds its own under the key of the workspace it names
    /// (`workspace_key`), which for a root that resolves elsewhere than when
    /// its row was written can be the root the row stores or the canonical
    /// path it last resolved to. So the wait covers `key` and both keys of
    /// the row the open reads ([`open_row_keys`](Self::open_row_keys)).
    ///
    /// The wait under `key` comes first, and the row's keys are read on
    /// both sides of it. A registration that finds a relinked row replaces
    /// the cached path the row is found by. So a row that a registration
    /// outstanding under `key` resolves is named, and its stored root
    /// waited under, only once that registration has returned; and the
    /// cached path that registration replaces, under which a removal of a
    /// runtime mounted at it holds its permit, is one the row has only
    /// before. Each key of either reading is waited under once.
    ///
    /// A removal keyed otherwise is not waited for: one whose runtime was
    /// mounted at a resolution its row never recorded, one of a row whose
    /// root resolves elsewhere than the cached path it was found by here,
    /// and one of a relinked row asked here by a path the row does not
    /// store, before any registration has resolved it.
    async fn registry_writes_settled(&self, root: &Path, key: &Path) {
        let mut stored_keys = self.open_row_keys(root, key);
        drop(
            self.root_calls
                .lock(&(key.to_path_buf(), RootCall::RegistryWrite))
                .await,
        );
        for stored in self.open_row_keys(root, key) {
            if !stored_keys.contains(&stored) {
                stored_keys.push(stored);
            }
        }
        for stored in stored_keys {
            drop(
                self.root_calls
                    .lock(&(stored, RootCall::RegistryWrite))
                    .await,
            );
        }
    }

    /// The keys, other than `key`, of the registry row an open of `root`
    /// reads, each once and found without asking any filesystem: the row
    /// whose cached canonical path is `key`, or else the row that stores
    /// `root` as given.
    fn open_row_keys(&self, root: &Path, key: &Path) -> Vec<PathBuf> {
        let given = chan_workspace::paths::lexical_normalize(
            &chan_workspace::paths::strip_verbatim_prefix(root),
        );
        let rows = self.library.list_workspaces();
        let row = rows
            .iter()
            .find(|row| row.cached_canonical_path() == key)
            .or_else(|| rows.iter().find(|row| row.root_path == given));
        let mut keys: Vec<PathBuf> = Vec::new();
        for stored in row.into_iter().flat_map(registry_row_keys) {
            if stored != key && !keys.iter().any(|kept| kept == stored) {
                keys.push(stored.to_path_buf());
            }
        }
        keys
    }

    /// The raw mount: open the per-workspace handle (acquiring the flock) and
    /// mount its tenant. Split from [`open_registered_workspace`](
    /// Self::open_registered_workspace) so the lifecycle bookkeeping wraps a
    /// single fallible body. A selected row's metadata key is checked after
    /// the library open and before tenant publication.
    async fn open_registered_workspace_inner(
        &self,
        root: &Path,
        permit: &mut Option<OwnedMutexGuard<()>>,
        config: ServeConfig,
        release_budget: Duration,
        expected_metadata_key: Option<&str>,
    ) -> Result<(HostedWorkspace, WorkspaceUse), Error> {
        let library = self.library.clone();
        let root = root.to_path_buf();
        #[cfg(test)]
        let probe = self.open_thread_probe.lock().unwrap().take();
        #[cfg(test)]
        let mut release_probe = self.open_release_probe.lock().unwrap().take();
        #[cfg(test)]
        let mut attempt_probe = self.open_attempt_probe.lock().unwrap().take();
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let _cancel_on_drop = WorkspaceOpenCancellation(cancelled.clone());
        let call_permit = permit.take();
        let answer = tokio::task::spawn_blocking(move || {
            let held_permit = call_permit;
            #[cfg(test)]
            if let Some(probe) = probe {
                probe.send(std::thread::current().id()).unwrap();
            }
            let mut release_deadline = None;
            let opened = loop {
                if cancelled.load(std::sync::atomic::Ordering::Acquire) {
                    break Err(ChanError::from(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "workspace open cancelled",
                    )));
                }
                let result = library.open_workspace(&root);
                #[cfg(test)]
                let result = {
                    let mut result = result;
                    if let Some(probe) = attempt_probe.as_mut() {
                        probe(&mut result);
                    }
                    result
                };
                if cancelled.load(std::sync::atomic::Ordering::Acquire) {
                    if let Ok(workspace) = result {
                        workspace.stop_open_recovery();
                    }
                    break Err(ChanError::from(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "workspace open cancelled",
                    )));
                }
                match &result {
                    Err(ChanError::WorkspaceAlreadyOpen) => {}
                    // The lock record is cleared before the flock is released.
                    // Keep waiting if this follows an in-process owner.
                    Err(ChanError::WorkspaceLocked) if release_deadline.is_some() => {}
                    _ => break result,
                }
                #[cfg(test)]
                if let Some(probe) = release_probe.take() {
                    probe();
                }
                let deadline =
                    *release_deadline.get_or_insert_with(|| Instant::now() + release_budget);
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break result;
                }
                // A synchronous retry stays on the blocking pool so the host
                // can keep publishing Starting while an in-process owner exits.
                std::thread::sleep(remaining.min(WORKSPACE_OPEN_RELEASE_POLL_INTERVAL));
            };
            // The answer keeps the permit behind the workspace: an abandoned
            // workspace stops its recovery and releases its flock before the
            // next permit holder can open it. A live caller keeps the permit
            // through settlement.
            OpenAnswer {
                opened: Some(opened),
                permit: held_permit,
            }
        })
        .await
        .map_err(|error| std::io::Error::other(format!("workspace open task failed: {error}")))?;
        let (workspace, returned_permit) = answer.receive();
        *permit = returned_permit;
        let workspace = workspace?;
        if expected_metadata_key.is_some_and(|expected| workspace.metadata_key() != expected) {
            workspace.stop_open_recovery();
            return Err(Error::Core(ChanError::WorkspaceAlreadyOpen));
        }
        self.open_workspace_with_permit(workspace, config, permit)
            .await
    }

    /// Mount the workspace at `root` under `config.prefix`, or return the
    /// existing mount when that root is already mounted.
    ///
    /// Idempotent on a registry row's stored root: a mounted row returns its
    /// existing [`HostedWorkspace`] without re-opening its writer flock,
    /// even when the stored path now resolves elsewhere. Callers of a new
    /// spelling must resolve it to the stored row before entering here.
    /// A different root that collides on `config.prefix` is still an error.
    ///
    /// A mounted row uses its captured canonical lock key. If a close takes
    /// that mount before this open obtains the lock, this call answers the
    /// existing retry refusal instead of opening under the obsolete key.
    /// An unmounted root resolves its current key on the blocking pool and
    /// takes that lock. A distinct root that collides on
    /// `config.prefix` holds a lock of its own, so the two mounts run at
    /// once; [`open_workspace`](Self::open_workspace) checks the prefix and
    /// publishes the runtime under one write guard, and the loser shuts its
    /// tenant down, releasing the workspace it opened, before returning the
    /// duplicate-prefix error.
    ///
    /// An existing mount is revalidated before it is handed back, so a caller
    /// that re-registers a root whose directory has gone away or been replaced
    /// sees that through [`workspace_status`](Self::workspace_status) at once
    /// instead of after the next health probe tick. While a revalidation whose
    /// caller left is still in flight, the mount is handed back without one
    /// and the status is the one last published, so a root that has stopped
    /// answering reads running until the health probe marks it.
    ///
    /// Finding an existing mount marks its identity before revalidation;
    /// cancellation or a later row/key refusal does not clear that mark.
    pub async fn open_or_get_registered_workspace(
        &self,
        root: impl AsRef<Path>,
        config: ServeConfig,
    ) -> Result<HostedWorkspace, Error> {
        self.open_or_get_registered_workspace_used(root.as_ref(), config)
            .await
            .map(|(hosted, _used)| hosted)
    }

    /// [`open_or_get_registered_workspace`](Self::open_or_get_registered_workspace)
    /// that also records the workspace on in the overlay, under the root its
    /// registry row stores, before it answers: the entry of a caller whose
    /// open is a user's turn-on, as the launcher's add and on are.
    ///
    /// The on row is written while the use the mount was published or
    /// handed on under still stands. A removal of the workspace is refused
    /// for as long, and one that follows detaches this mount first, so its
    /// forget of the overlay rows comes after this write: no on row is left
    /// for a workspace a removal dropped. A caller that writes the row
    /// itself, once this host's call has returned, holds nothing by then.
    /// The use ends with this call; it asks no filesystem of the root
    /// while it stands, so it cannot outlast a write under the chan home.
    pub async fn open_or_get_registered_workspace_on(
        &self,
        root: impl AsRef<Path>,
        config: ServeConfig,
    ) -> Result<HostedWorkspace, Error> {
        let (hosted, used) = self
            .open_or_get_registered_workspace_used(root.as_ref(), config)
            .await?;
        if let Some(overlay) = self.workspace_overlay() {
            overlay.set(&hosted.root.to_string_lossy(), true);
        }
        drop(used);
        Ok(hosted)
    }

    /// The idempotent open, answering the mount with the use it was
    /// published or handed on under. The use is a value of this call's
    /// frame and of its caller's: it is never stored with the mount.
    async fn open_or_get_registered_workspace_used(
        &self,
        root: &Path,
        config: ServeConfig,
    ) -> Result<(HostedWorkspace, WorkspaceUse), Error> {
        let given = chan_workspace::paths::lexical_normalize(
            &chan_workspace::paths::strip_verbatim_prefix(root),
        );
        let row = self
            .library
            .list_workspaces()
            .into_iter()
            .find(|row| row.root_path == given);
        let selected = if let Some(row) = row.as_ref() {
            let workspaces = self
                .workspaces
                .read()
                .map_err(|_| Error::Config("workspace host lock poisoned".into()))?;
            workspaces
                .values()
                .find(|runtime| {
                    runtime.holds_workspace
                        && runtime.root == row.root_path
                        && runtime.workspace_metadata_key.as_deref()
                            == Some(row.metadata_key.as_str())
                })
                .map(|runtime| (runtime.canonical_root.clone(), hosted_from_runtime(runtime)))
        } else {
            None
        };
        let key = match selected.as_ref() {
            Some((key, _)) => key.clone(),
            None => self.root_key(root).await?,
        };
        #[cfg(test)]
        if selected.is_some() {
            let probe = self.reuse_key_probe.lock().unwrap().take();
            if let Some(probe) = probe {
                let _ = probe.entered.send(());
                let _ = probe.release.await;
            }
        }
        let _root_lock = self.root_locks.lock(&key).await;
        if let (Some(row), Some((_, captured))) = (row.as_ref(), selected.as_ref()) {
            if !self.same_registered_row(row) {
                return Err(Error::Core(ChanError::WorkspaceAlreadyOpen));
            }
            let Some(existing) = self.hosted_exact_mount(&key, row, captured)? else {
                return Err(Error::Core(ChanError::WorkspaceAlreadyOpen));
            };
            self.revalidate_mounted_root(root, &key).await;
            if let Some(used) = self.use_mount(&existing)? {
                if self.same_registered_row(row) {
                    return Ok((existing, used));
                }
            }
            return Err(Error::Core(ChanError::WorkspaceAlreadyOpen));
        }
        if let Some(row) = row.as_ref() {
            if !self.same_registered_row(row) {
                return Err(Error::Core(ChanError::WorkspaceAlreadyOpen));
            }
            // The stored path may now resolve onto another registered row.
            // Check the library's actual row before handing on its runtime or
            // entering a raw open, whether that other row is mounted or not.
            let expected = self.library.workspace_paths_for_row(row).root;
            let library = self.library.clone();
            let requested = root.to_path_buf();
            let matches_row = self
                .off_runtime(move || {
                    registered_workspace_paths(&library, &requested)
                        .is_some_and(|paths| paths.root == expected)
                })
                .await?;
            if !matches_row || self.root_key(root).await? != key {
                return Err(Error::Core(ChanError::WorkspaceAlreadyOpen));
            }
            if let Some(candidate) = self.hosted_for_key(&key, false)? {
                let Some(existing) = self.hosted_exact_mount(&key, row, &candidate)? else {
                    return Err(Error::Core(ChanError::WorkspaceAlreadyOpen));
                };
                self.revalidate_mounted_root(root, &key).await;
                if let Some(used) = self.use_mount(&existing)? {
                    if self.same_registered_row(row) {
                        return Ok((existing, used));
                    }
                }
                return Err(Error::Core(ChanError::WorkspaceAlreadyOpen));
            }
            if !self.same_registered_row(row) {
                return Err(Error::Core(ChanError::WorkspaceAlreadyOpen));
            }
            return self
                .open_registered_workspace_keyed(root, key, config, Some(&row.metadata_key))
                .await;
        }
        if let Some(existing) = self.hosted_for_key(&key, true)? {
            self.revalidate_mounted_root(root, &key).await;
            // Taken after the root was asked, so the use stands across no
            // call on the root. A mount that left its prefix meanwhile is
            // opened anew below.
            if let Some(used) = self.use_mount(&existing)? {
                return Ok((existing, used));
            }
        }
        self.open_registered_workspace_keyed(root, key, config, None)
            .await
    }

    fn same_registered_row(&self, selected: &chan_workspace::KnownWorkspace) -> bool {
        self.library.list_workspaces().iter().any(|row| {
            row.root_path == selected.root_path
                && row.metadata_key == selected.metadata_key
                && row.created_at == selected.created_at
        })
    }

    /// Return the captured mount only while its row, key and identity still
    /// match; a match marks its identity for hand-on under the host's read lock
    /// before returning.
    fn hosted_exact_mount(
        &self,
        key: &Path,
        row: &chan_workspace::KnownWorkspace,
        captured: &HostedWorkspace,
    ) -> Result<Option<HostedWorkspace>, Error> {
        let workspaces = self
            .workspaces
            .read()
            .map_err(|_| Error::Config("workspace host lock poisoned".into()))?;
        let found = workspaces.get(&captured.prefix).filter(|runtime| {
            runtime.holds_workspace
                && runtime.root == row.root_path
                && runtime.workspace_metadata_key.as_deref() == Some(row.metadata_key.as_str())
                && runtime.canonical_root == key
                && Arc::ptr_eq(&runtime.mount_identity, &captured.mount_identity)
        });
        if let Some(runtime) = found {
            runtime
                .mount_identity
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        Ok(found.map(hosted_from_runtime))
    }

    /// Take a use of the mount `hosted` names, for a caller that is handed
    /// it, while it is still at its prefix. `None` when it is not: nothing
    /// is there, or another mount. A removal that holds the mount's row or
    /// one of its paths answers [`ChanError::WorkspaceAlreadyOpen`]: the
    /// mount is about to be detached, and is not handed on.
    fn use_mount(&self, hosted: &HostedWorkspace) -> Result<Option<WorkspaceUse>, Error> {
        let workspaces = self
            .workspaces
            .read()
            .map_err(|_| Error::Config("workspace host lock poisoned".into()))?;
        let Some(runtime) = workspaces
            .get(&hosted.prefix)
            .filter(|runtime| Arc::ptr_eq(&runtime.mount_identity, &hosted.mount_identity))
        else {
            return Ok(None);
        };
        match self.library.use_row(None, &runtime.keys()) {
            WorkspaceAdmission::Admitted(used) => Ok(Some(used)),
            WorkspaceAdmission::Conflict => Err(Error::Core(ChanError::WorkspaceAlreadyOpen)),
        }
    }

    /// Recheck a mounted workspace and reconcile its root health without
    /// turning a still-mounted tenant into a mount failure.
    ///
    /// The caller owns the lifecycle root lock; the blocking stat owns a
    /// separate revalidation permit. Cancelling the caller releases the root
    /// lock while the stat retains its permit and workspace until it returns,
    /// and its answer is discarded. A later caller that finds the permit held
    /// checks nothing and publishes nothing: a permit held beside a free root
    /// lock says that a caller left, not that the root is dead, and the health
    /// probe owns the verdict on a root that does not answer. A root whose
    /// cell a storage reset or a metadata import holds is not checked
    /// either, and the cell is not waited for.
    ///
    /// The caller's bound limits its wait, not the filesystem operation; this
    /// method supplies no timeout. Join failure leaves the last published
    /// health state unchanged.
    async fn revalidate_mounted_root(&self, root: &Path, key: &Path) {
        let Some(permit) = self
            .root_calls
            .try_lock(&(key.to_path_buf(), RootCall::Revalidate))
        else {
            return;
        };
        let permit = permit.into_owned();
        let Some(workspace) = self.live_workspace_by_key(key) else {
            return;
        };
        #[cfg(test)]
        let probe = self.revalidate_thread_probe.lock().unwrap().take();
        #[cfg(test)]
        let hold = self.revalidate_probe.lock().unwrap().take();
        let joined = tokio::task::spawn_blocking(move || {
            let held_permit = permit;
            let checked_workspace = workspace;
            #[cfg(test)]
            if let Some(probe) = probe {
                let _ = probe.send(std::thread::current().id());
            }
            #[cfg(test)]
            if let Some(hold) = hold {
                let _ = hold.entered.send(());
                let _ = hold
                    .release
                    .recv_timeout(std::time::Duration::from_secs(30));
            }
            let outcome = checked_workspace.revalidate_root();
            drop(checked_workspace);
            (outcome, held_permit)
        })
        .await;
        match joined {
            Ok((outcome, _permit)) => {
                let _ = self.reconcile_root_health(root, key, outcome);
            }
            // A join failure (a panicked blocking task, or a runtime shutting
            // down) says nothing about the root, so the overlay keeps whatever
            // the last health check published.
            Err(error) => tracing::warn!(
                root = %root.display(),
                %error,
                "workspace root revalidation task did not finish",
            ),
        }
    }

    /// The workspace mount whose canonical or opened-at root is `key`, or
    /// `None` when no workspace runtime goes by it. Terminal tenants are
    /// excluded even when their PTY cwd matches. One read lock; the returned
    /// [`HostedWorkspace`] is rebuilt from the handle captured at mount.
    ///
    /// When `hand_on` is true, finding the runtime marks that mount's identity
    /// under the read lock before returning it; the mark is not cleared if the
    /// caller later leaves.
    fn hosted_for_key(&self, key: &Path, hand_on: bool) -> Result<Option<HostedWorkspace>, Error> {
        let workspaces = self
            .workspaces
            .read()
            .map_err(|_| Error::Config("workspace host lock poisoned".into()))?;
        let found = workspaces.values().find(|runtime| runtime.found_by(key));
        if hand_on {
            if let Some(runtime) = found {
                runtime
                    .mount_identity
                    .store(true, std::sync::atomic::Ordering::Relaxed);
            }
        }
        Ok(found.map(hosted_from_runtime))
    }

    /// Mount an already-open workspace under `config.prefix`.
    ///
    /// The root's canonical key is resolved before the tenant is built, so
    /// every failure after the build tears that tenant down. Tenant builds may
    /// overlap for one root. After the build, before dispatching the root
    /// check, wait for the same mount permit as a registered open, and keep it
    /// through the check and publication or result disposal, so an abandoned
    /// check admits no second blocking call for that root.
    ///
    /// That wait has no budget. This caller holds no root lock, so no close or
    /// removal waits behind it, and giving up would mean shutting down the
    /// tenant it has already built.
    pub async fn open_workspace(
        &self,
        workspace: Arc<Workspace>,
        config: ServeConfig,
    ) -> Result<HostedWorkspace, Error> {
        let mut permit = None;
        self.open_workspace_with_permit(workspace, config, &mut permit)
            .await
            .map(|(hosted, _used)| hosted)
    }

    /// Build the tenant of an open workspace and publish it, answering the
    /// mount with the use it was published under.
    ///
    /// The use is taken in the section of the tenant map that publishes
    /// the runtime, by the workspace's metadata key and the runtime's two
    /// keys. A removal that holds the workspace's row or one of those paths
    /// refuses it: the runtime is shut down as one that lost its
    /// publication is, and the open answers
    /// [`ChanError::WorkspaceAlreadyOpen`]. A removal that comes after is
    /// refused while the use stands, which is until this call's caller
    /// lets it go.
    async fn open_workspace_with_permit(
        &self,
        workspace: Arc<Workspace>,
        mut config: ServeConfig,
        permit: &mut Option<OwnedMutexGuard<()>>,
    ) -> Result<(HostedWorkspace, WorkspaceUse), Error> {
        config.prefix = sanitize_prefix(&config.prefix).map_err(Error::Config)?;
        let prefix = config.prefix.clone();
        let root = workspace.root().to_path_buf();
        let metadata_key = workspace.metadata_key().to_string();

        {
            let workspaces = self
                .workspaces
                .read()
                .map_err(|_| Error::Config("workspace host lock poisoned".into()))?;
            if self.publication_is_closed() {
                return Err(shutting_down_error(&root.display().to_string()));
            }
            if workspaces.contains_key(&prefix) {
                return Err(duplicate_prefix_error(&prefix));
            }
            if workspaces
                .values()
                .any(|runtime| runtime.holds_workspace && runtime.root == root)
            {
                return Err(Error::Config(format!(
                    "workspace already mounted: {}",
                    root.display()
                )));
            }
        }
        let key = if permit.is_none() {
            Some(self.root_key(&root).await?)
        } else {
            None
        };

        let artifacts = self
            .builder
            .build_workspace(
                self.library.clone(),
                Arc::clone(&workspace),
                &config,
                self.desktop.clone(),
                self.unserve_mode(),
                self.control_identity(),
            )
            .await?;
        self.wire_tenant_signals(&artifacts);
        // A tmux run in a workspace terminal opens windows of that workspace:
        // their tabs attach to this tenant, where the pane sessions live.
        if let Some(window_registry) = self.window_registry().cloned() {
            artifacts
                .terminal_sessions
                .install_tmux_windows(tmux_window_hook(
                    window_registry,
                    Arc::clone(&self.library_change_notify),
                    WindowKind::Workspace,
                    Some(root.to_string_lossy().into_owned()),
                    TmuxWindowDelivery::from_artifacts(&artifacts),
                    self.library_id().to_owned(),
                    Arc::clone(&self.tmux_controls),
                ));
        }
        let handle = ServeHandle {
            addr: config.addr,
            prefix: prefix.clone(),
            token: artifacts.token.clone(),
        };
        let mount_identity = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hosted = HostedWorkspace {
            root: root.clone(),
            prefix: prefix.clone(),
            handle: handle.clone(),
            mount_identity: Arc::clone(&mount_identity),
        };

        if let Some(key) = key {
            *permit = Some(
                self.root_calls
                    .lock(&(key, RootCall::Mount))
                    .await
                    .into_owned(),
            );
        }
        let call_permit = permit.take();
        #[cfg(test)]
        let probe = self.root_check_probe.lock().unwrap().take();
        // Revalidate after the asynchronous tenant build, without holding the
        // routing map lock across filesystem work, and resolve the key the
        // runtime is found by in the same hop: both ask the root's filesystem.
        let checking_workspace = Arc::clone(&workspace);
        let checking_root = root.clone();
        drop(workspace);
        let (root_available, canonical_root, returned_permit) =
            match tokio::task::spawn_blocking(move || {
                let held_permit = call_permit;
                let workspace = checking_workspace;
                #[cfg(test)]
                if let Some(probe) = probe {
                    probe.entered.send(()).unwrap();
                    probe
                        .release
                        .recv_timeout(std::time::Duration::from_secs(3))
                        .unwrap();
                }
                let result = workspace.ensure_root_available();
                #[cfg(feature = "test-util")]
                let _step = crate::ROOT_CHECK_STEP.open();
                let key = canonical_key(&checking_root);
                drop(workspace);
                (result, key, held_permit)
            })
            .await
            {
                Ok((result, key, permit)) => (result.map_err(Error::from), key, permit),
                Err(error) => (
                    Err(std::io::Error::other(format!(
                        "workspace root check task failed: {error}"
                    ))
                    .into()),
                    root.clone(),
                    None,
                ),
            };
        *permit = returned_permit;
        let runtime = HostedWorkspaceRuntime {
            clear_started: false,
            mount_identity,
            holds_workspace: true,
            workspace_metadata_key: Some(metadata_key.clone()),
            canonical_root,
            root,
            handle,
            artifacts,
        };
        if let Err(error) = root_available {
            runtime.shutdown().await;
            return Err(error);
        }
        let insertion_error = {
            let mut workspaces = self
                .workspaces
                .write()
                .map_err(|_| Error::Config("workspace host lock poisoned".into()))?;
            if self.publication_is_closed() {
                shutting_down_error(&runtime.root.display().to_string())
            } else if workspaces.contains_key(&prefix) {
                duplicate_prefix_error(&prefix)
            } else if workspaces.values().any(|existing| {
                existing.holds_workspace && existing.canonical_root == runtime.canonical_root
            }) {
                Error::Config(format!(
                    "workspace already mounted: {}",
                    runtime.root.display()
                ))
            } else {
                match self.library.use_row(Some(&metadata_key), &runtime.keys()) {
                    WorkspaceAdmission::Admitted(used) => {
                        workspaces.insert(prefix, runtime);
                        drop(workspaces);
                        self.notify_window_change();
                        return Ok((hosted, used));
                    }
                    WorkspaceAdmission::Conflict => Error::Core(ChanError::WorkspaceAlreadyOpen),
                }
            }
        };
        runtime.shutdown().await;
        Err(insertion_error)
    }

    /// Mount the library's shared "terminal-only" tenant, whose terminals
    /// run the user's default interactive shell, with a fresh bearer token.
    /// Shorthand for
    /// [`open_terminal_session_with_token_file`](Self::open_terminal_session_with_token_file)
    /// with no token file.
    pub async fn open_terminal_session(
        &self,
        config: ServeConfig,
        session_dir: Option<PathBuf>,
        drafts_store_root: Option<PathBuf>,
    ) -> Result<HostedWorkspace, Error> {
        self.open_terminal_session_with_token_file(config, session_dir, drafts_store_root, None)
            .await
    }

    /// [`open_terminal_session`](Self::open_terminal_session) with the
    /// tenant's bearer token persisted at `token_file`
    /// ([`TerminalTenantOptions::token_file`]); `None` mints a fresh one.
    pub async fn open_terminal_session_with_token_file(
        &self,
        config: ServeConfig,
        session_dir: Option<PathBuf>,
        drafts_store_root: Option<PathBuf>,
        token_file: Option<PathBuf>,
    ) -> Result<HostedWorkspace, Error> {
        // This is THE library's shared terminal tenant (every standalone
        // terminal window attaches here, sharing its prefix+token). Record its
        // sanitized prefix -- matching the `workspaces` map key -- so
        // `window_live_state(Terminal)` resolves terminal windows to it. With
        // `session_dir = Some(dir)` the tenant persists each window's pane
        // layout on disk, so a standalone terminal window restores its layout on
        // relaunch (with fresh shells -- the PTYs don't survive); `None` keeps
        // layout in-memory (`ephemeral_sessions`). `drafts_store_root` places
        // the tenant's per-library draft store the same embedder-decided way;
        // `None` serves no drafts. Either way the terminal WINDOWS persist as
        // registry rows. Set-once: the shared tenant mounts once per library.
        let prefix = sanitize_prefix(&config.prefix).map_err(Error::Config)?;
        let options = TerminalTenantOptions {
            program: None,
            cwd: None,
            session_dir,
            drafts_store_root,
            token_file,
        };
        let hosted = self.open_terminal_tenant(config, options, true).await?;
        let _ = self.terminal_tenant_prefix.set(prefix);
        Ok(hosted)
    }

    /// Mount a workspace-less "terminal-only" tenant under `config.prefix`
    /// whose PTY runs a shell `command` line through the login shell, so an
    /// interactive script (host-key / password prompts) sees the profile's
    /// PATH and gets a real PTY; `None` keeps the default shell. The
    /// devserver control terminal's front of
    /// [`open_terminal_session_with_program`](Self::open_terminal_session_with_program).
    pub async fn open_terminal_session_with_command(
        &self,
        config: ServeConfig,
        command: Option<String>,
        session_dir: Option<PathBuf>,
    ) -> Result<HostedWorkspace, Error> {
        // Command-carrying and control tenants never serve drafts, so the
        // narrower signature encodes that instead of asking every caller
        // to spell `None`.
        let options = TerminalTenantOptions {
            program: command.map(crate::terminal_sessions::TenantProgram::Shell),
            cwd: None,
            session_dir,
            drafts_store_root: None,
            token_file: None,
        };
        self.open_terminal_tenant(config, options, false).await
    }

    /// Mount a workspace-less "terminal-only" tenant under `config.prefix`
    /// whose PTY runs `program` in `cwd`.
    ///
    /// Calls [`TenantBuilder::build_terminal`] without an `Arc<Workspace>`,
    /// workspace watcher, indexer or MCP bridge. The tenant serves terminal
    /// and window-session routes plus the SPA shell, with a control socket
    /// for the local CLI.
    ///
    /// `program` is the tenant default, so every terminal opened in this
    /// tenant that names no command of its own runs it (a single-purpose
    /// terminal window: a connect script, a default-terminal launch's
    /// command); `None` keeps the default shell. `cwd` is where the PTYs
    /// start and the tenant root; `None` is the home directory. An exec
    /// program with no `argv[0]` and a relative `cwd` are refused before
    /// anything mounts; a directory that does not exist is left to the
    /// spawn, which the caller sees as the session's spawn error.
    ///
    /// The tenant lands in the SAME `workspaces` map as workspace mounts
    /// and is reached by the same `host_dispatch` prefix routing, so the
    /// duplicate-prefix guard and `close_workspace` apply uniformly. The
    /// returned [`HostedWorkspace::root`] is the PTY cwd since there is no
    /// workspace root; `handle.launch_url()` resolves against
    /// `config.addr`/`prefix`/token exactly like a workspace mount.
    pub async fn open_terminal_session_with_program(
        &self,
        config: ServeConfig,
        program: Option<crate::terminal_sessions::TenantProgram>,
        cwd: Option<PathBuf>,
    ) -> Result<HostedWorkspace, Error> {
        if matches!(
            &program,
            Some(crate::terminal_sessions::TenantProgram::Exec(argv)) if argv.is_empty()
        ) {
            return Err(Error::Config(
                "a terminal program needs at least its argv[0]".into(),
            ));
        }
        if cwd.as_deref().is_some_and(|dir| !dir.is_absolute()) {
            return Err(Error::Config(
                "a terminal tenant cwd must be an absolute path".into(),
            ));
        }
        let options = TerminalTenantOptions {
            program,
            cwd,
            session_dir: None,
            drafts_store_root: None,
            token_file: None,
        };
        self.open_terminal_tenant(config, options, false).await
    }

    /// The shared implementation behind the terminal-tenant fronts. `shared`
    /// marks THE library's shared terminal tenant (the one standalone
    /// terminal windows attach to), which alone gets the window-reap hook; a
    /// single-purpose tenant is managed by the desktop's exit watcher. The
    /// caller says which, since a program-less single-purpose tenant (a
    /// default-terminal launch running the shell) looks like the shared one.
    async fn open_terminal_tenant(
        &self,
        mut config: ServeConfig,
        options: TerminalTenantOptions,
        shared: bool,
    ) -> Result<HostedWorkspace, Error> {
        config.prefix = sanitize_prefix(&config.prefix).map_err(Error::Config)?;
        let prefix = config.prefix.clone();

        // Duplicate-prefix guard only: unlike a workspace mount there is
        // no filesystem root to collide on, so two terminal tenants are
        // free to share the home-dir PTY cwd. The check mirrors
        // `open_workspace` so a prefix already serving a workspace can't
        // be shadowed.
        {
            let workspaces = self
                .workspaces
                .read()
                .map_err(|_| Error::Config("workspace host lock poisoned".into()))?;
            if self.publication_is_closed() {
                return Err(shutting_down_error(display_prefix(&prefix)));
            }
            if workspaces.contains_key(&prefix) {
                return Err(duplicate_prefix_error(&prefix));
            }
        }

        let cwd = options.cwd.clone();
        // The builder applies the program as the tenant's default before the
        // SPA can open the first terminal.
        let artifacts = self
            .builder
            .build_terminal(
                self.library.clone(),
                &config,
                self.desktop.clone(),
                self.unserve_mode(),
                options,
                self.control_identity(),
            )
            .await?;
        self.wire_tenant_signals(&artifacts);
        // A standalone terminal window IS its PTY. When the shell exits and
        // no client is attached, the registry's `reap_exited` closes the session;
        // hook it so the window-feed row leaves with it instead of lingering as a
        // ghost. Scoped to the shared terminal tenant + non-control terminal rows
        // (`remove_terminal`), so a workspace window's pane death never closes it.
        if shared {
            if let Some(window_registry) = self.window_registry().cloned() {
                let notify = Arc::clone(&self.library_change_notify);
                let reaper_registry = Arc::clone(&window_registry);
                let active_registry = Arc::clone(&window_registry);
                artifacts.terminal_sessions.install_window_reaper(
                    crate::terminal_sessions::WindowReaper::with_lifecycle(
                        move |window_id, session, generation, source| {
                            if terminal_window_exited(
                                &reaper_registry,
                                window_id,
                                session,
                                generation,
                                source,
                            ) {
                                // Fire the feed change directly too, so the push does
                                // not hinge on the registry-bridge task's scheduling
                                // (mirrors `mint_window`).
                                notify.notify_waiters();
                            }
                        },
                        move |window_id, active| {
                            active_registry.set_native_terminal_session(window_id, active)
                        },
                    ),
                );
                // A tmux run in a standalone terminal window opens terminal
                // windows: their tabs attach to this tenant, where the pane
                // sessions live.
                artifacts
                    .terminal_sessions
                    .install_tmux_windows(tmux_window_hook(
                        window_registry,
                        Arc::clone(&self.library_change_notify),
                        WindowKind::Terminal,
                        None,
                        TmuxWindowDelivery::from_artifacts(&artifacts),
                        self.library_id().to_owned(),
                        Arc::clone(&self.tmux_controls),
                    ));
            }
        }
        // Root reported for diagnostics / desktop correlation: the PTY cwd,
        // resolved the same way as the tenant's registry root.
        let root = terminal_tenant_root(cwd.as_deref());
        let handle = ServeHandle {
            addr: config.addr,
            prefix: prefix.clone(),
            token: artifacts.token.clone(),
        };
        let mount_identity = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hosted = HostedWorkspace {
            root: root.clone(),
            prefix: prefix.clone(),
            handle: handle.clone(),
            mount_identity: Arc::clone(&mount_identity),
        };
        let runtime = HostedWorkspaceRuntime {
            clear_started: false,
            mount_identity,
            holds_workspace: false,
            workspace_metadata_key: None,
            canonical_root: canonical_key(&root),
            root,
            handle,
            artifacts,
        };

        let mut workspaces = self
            .workspaces
            .write()
            .map_err(|_| Error::Config("workspace host lock poisoned".into()))?;
        if self.publication_is_closed() {
            drop(workspaces);
            let refused = shutting_down_error(display_prefix(&prefix));
            runtime.shutdown().await;
            return Err(refused);
        }
        if workspaces.contains_key(&prefix) {
            return Err(duplicate_prefix_error(&prefix));
        }
        workspaces.insert(prefix, runtime);
        drop(workspaces);
        self.notify_window_change();
        Ok(hosted)
    }

    /// True when the tenant mounted at `prefix` has at least one live
    /// terminal session bound to `window_id` (the desktop window label
    /// the SPA forwards from its `?w=` query param).
    ///
    /// chan-desktop's close handler asks this before letting a
    /// standalone terminal window really close: a window whose shells
    /// are still alive gets hidden ("buried") instead, so the PTYs stay
    /// reachable. Sync and cheap (one read lock + a roster snapshot);
    /// safe to call from the Tauri event-loop thread. `false` when no
    /// tenant is mounted at `prefix`.
    pub fn tenant_has_window_sessions(&self, prefix: &str, window_id: &str) -> bool {
        let Ok(prefix) = sanitize_prefix(prefix) else {
            return false;
        };
        let Ok(workspaces) = self.workspaces.read() else {
            return false;
        };
        let Some(runtime) = workspaces.get(&prefix) else {
            return false;
        };
        runtime
            .artifacts
            .terminal_sessions
            .roster()
            .iter()
            .any(|entry| entry.window_id.as_deref() == Some(window_id))
    }

    /// True when the tenant mounted at `prefix` has at least one file
    /// transfer (upload / download) in flight for `window_id`.
    ///
    /// chan-desktop's close handler asks this -- alongside
    /// [`Self::tenant_has_window_sessions`] -- before letting a window close:
    /// a window with a transfer running gets a hold/cancel prompt instead of
    /// closing out from under the transfer. The count is reported by the SPA
    /// over `/ws` and RAII-cleared when the socket drops, so a reloaded
    /// window reads inactive without any client message. Sync and cheap (one
    /// read lock + a map lookup); safe to call from the Tauri event-loop
    /// thread. `false` when no tenant is mounted at `prefix`.
    pub fn tenant_has_active_transfer(&self, prefix: &str, window_id: &str) -> bool {
        let Ok(prefix) = sanitize_prefix(prefix) else {
            return false;
        };
        let Ok(workspaces) = self.workspaces.read() else {
            return false;
        };
        let Some(runtime) = workspaces.get(&prefix) else {
            return false;
        };
        runtime
            .artifacts
            .window_transfers
            .window_has_active_transfer(window_id)
    }

    /// How many live terminal sessions the tenant mounted at `prefix` is
    /// running, or `0` when nothing is mounted there. The reversible
    /// workspace-off path reads this to refuse an unmount that would kill
    /// running terminals unless the caller forces it. Sync and cheap (one read
    /// lock + a roster snapshot), like
    /// [`tenant_has_window_sessions`](Self::tenant_has_window_sessions).
    pub fn tenant_terminal_session_count(&self, prefix: &str) -> usize {
        let Ok(prefix) = sanitize_prefix(prefix) else {
            return 0;
        };
        let Ok(workspaces) = self.workspaces.read() else {
            return 0;
        };
        workspaces
            .get(&prefix)
            .map(|runtime| runtime.artifacts.terminal_sessions.live_count())
            .unwrap_or(0)
    }

    /// Restart manifest content for every parked session across mounted tenants. A park's commit and a debounced rewrite call this under the parker's phase lock; the seal freezes its snapshot outside that lock. This method holds the routing-map read lock and each tenant's session mutex while it compares the kernel-reported cwd with the runtime's stored canonical root; each session's ring mutex is taken to copy its replay tail before that comparison. Only procfs supplies the cwd; no root filesystem is asked under those locks. A root relinked after mount keeps its original comparison until it mounts again. The snapshot's parked fd count is ceilinged by FileDescriptorStoreMax.
    #[cfg(target_os = "linux")]
    pub fn fdstore_manifest_sessions(&self) -> Vec<FdStoreManifestEntry> {
        self.snapshot_fdstore_manifest_sessions(false)
    }

    /// Freeze status mutation admission under each parked session's output lock
    /// while taking its final manifest entry. Call after stopping PTY readers.
    #[cfg(target_os = "linux")]
    pub fn seal_fdstore_manifest_sessions(&self) -> Vec<FdStoreManifestEntry> {
        self.snapshot_fdstore_manifest_sessions(true)
    }

    #[cfg(target_os = "linux")]
    fn snapshot_fdstore_manifest_sessions(&self, seal: bool) -> Vec<FdStoreManifestEntry> {
        let Ok(workspaces) = self.workspaces.read() else {
            return Vec::new();
        };
        workspaces
            .values()
            .flat_map(|runtime| {
                runtime
                    .artifacts
                    .terminal_sessions
                    .fdstore_manifest_sessions_in_root(
                        &runtime.handle.prefix,
                        &runtime.canonical_root,
                        seal,
                    )
            })
            .collect()
    }

    /// `entries`, the snapshot [`Self::fdstore_manifest_sessions`] gave, is
    /// now the committed restart manifest: every tenant's sessions it names
    /// have their generation durable.
    #[cfg(target_os = "linux")]
    pub fn fdstore_manifest_committed(&self, entries: &[FdStoreManifestEntry]) {
        // The same release-before-calling as the reconcile below: the caller
        // may run inside a manifest write, which reads this lock itself.
        let registries: Vec<(String, Arc<crate::terminal_sessions::Registry>)> = {
            let Ok(workspaces) = self.workspaces.read() else {
                return;
            };
            workspaces
                .values()
                .map(|runtime| {
                    (
                        runtime.handle.prefix.clone(),
                        runtime.artifacts.terminal_sessions.clone(),
                    )
                })
                .collect()
        };
        for (prefix, registry) in registries {
            registry.fdstore_manifest_committed(&prefix, entries);
        }
    }

    /// Activation reconcile: park every live windowed unparked session in
    /// every tenant. Covers sessions spawned while the parker was still
    /// disabled during boot.
    #[cfg(target_os = "linux")]
    pub fn park_unparked_windowed_terminal_sessions(&self) {
        // Clone the registry handles and RELEASE the workspaces lock before
        // parking: each park's cap check re-enters
        // `fdstore_manifest_sessions`, and a recursive read on the std
        // RwLock can deadlock once a writer queues between the two reads.
        let registries: Vec<Arc<crate::terminal_sessions::Registry>> = {
            let Ok(workspaces) = self.workspaces.read() else {
                return;
            };
            workspaces
                .values()
                .map(|runtime| runtime.artifacts.terminal_sessions.clone())
                .collect()
        };
        for registry in registries {
            registry.park_unparked_windowed_sessions();
        }
    }

    /// Stops the PTY reader of every parked session in every tenant once it
    /// has read what its PTY already holds, waiting at most `wait` for all of
    /// them. The devserver's graceful-shutdown seal runs this BEFORE its final
    /// manifest write, so that write holds the last output this process takes
    /// from each PTY. Returns how many readers were still running at the bound.
    #[cfg(target_os = "linux")]
    pub fn stop_parked_terminal_readers(&self, wait: std::time::Duration) -> usize {
        let registries: Vec<Arc<crate::terminal_sessions::Registry>> = {
            let Ok(workspaces) = self.workspaces.read() else {
                return 0;
            };
            workspaces
                .values()
                .map(|runtime| runtime.artifacts.terminal_sessions.clone())
                .collect()
        };
        for registry in &registries {
            registry.request_parked_reader_stop();
        }
        let deadline = std::time::Instant::now() + wait;
        registries
            .iter()
            .map(|registry| registry.wait_parked_readers(deadline))
            .sum()
    }

    /// Removes and detaches every parked session in every tenant (no kill,
    /// no unpark). The devserver's graceful-shutdown sweep: runs AFTER the
    /// final manifest write and BEFORE `shutdown_all`, so tenant teardown
    /// finds the preserved sessions already gone and kills only the rest.
    #[cfg(target_os = "linux")]
    pub fn detach_parked_terminal_sessions(&self) -> usize {
        let Ok(workspaces) = self.workspaces.read() else {
            return 0;
        };
        workspaces
            .values()
            .map(|runtime| runtime.artifacts.terminal_sessions.detach_parked_sessions())
            .sum()
    }

    /// Explicitly end every terminal session in every tenant and wait,
    /// bounded, until each child process is observably dead. Backs the
    /// devserver drain endpoint (`chan devserver stop` / `chan devserver
    /// restart --force`): the response must not claim completion before the
    /// children are gone, HUP-immune ones included.
    pub async fn drain_terminal_sessions(&self) -> TerminalDrainOutcome {
        self.drain_terminal_sessions_with(child_process_running, Duration::from_secs(5))
            .await
    }

    /// Liveness- and deadline-injectable body of
    /// [`drain_terminal_sessions`](Self::drain_terminal_sessions), so tests
    /// can force the lingering arm without an unkillable process.
    async fn drain_terminal_sessions_with(
        &self,
        alive: impl Fn(u32) -> bool,
        wait: Duration,
    ) -> TerminalDrainOutcome {
        let (registries, mut pids) = {
            let Ok(workspaces) = self.workspaces.read() else {
                return TerminalDrainOutcome::default();
            };
            let registries: Vec<_> = workspaces
                .values()
                .map(|runtime| runtime.artifacts.terminal_sessions.clone())
                .collect();
            let pids: Vec<u32> = registries
                .iter()
                .flat_map(|registry| registry.live_child_pids())
                .collect();
            (registries, pids)
        };
        let mut closed = 0;
        for registry in registries {
            closed += registry.close_all(CloseReason::Shutdown);
        }
        let total = pids.len();
        let deadline = std::time::Instant::now() + wait;
        loop {
            pids.retain(|pid| alive(*pid));
            if pids.is_empty() || std::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        TerminalDrainOutcome {
            closed,
            dead: total - pids.len(),
            lingering: pids,
        }
    }

    /// Restores inherited fdstore PTYs into their mounted tenants.
    ///
    /// Guardrails are deliberately conservative: a PTY is restored only when its
    /// owning `window_id` is still present in the persisted window registry and
    /// a mounted tenant takes it. That is the tenant at the session's own
    /// prefix. Where no tenant is mounted there, as after a build that derives a
    /// workspace's prefix differently from the one that parked the session, it
    /// is the one workspace runtime the window feed shows the session's window
    /// under, the tenant that window's panes dial.
    /// If `.chan` metadata or a workspace mount disappeared during the restart,
    /// the fd is dropped instead of reviving a session into a layout the client
    /// can no longer reconcile.
    #[cfg(target_os = "linux")]
    pub fn restore_fdstore_terminal_sessions(
        &self,
        imports: Vec<FdStoreSessionImport>,
    ) -> FdStoreRestoreReport {
        let mut report = FdStoreRestoreReport::default();
        let Some(registry) = self.window_registry() else {
            for import in imports {
                report.skip_session(&import.meta, "window registry not installed");
            }
            return report;
        };
        let rows: HashMap<String, PersistedWindow> = registry
            .snapshot()
            .into_iter()
            .map(|row| (row.window_id.clone(), row))
            .collect();
        let mut by_prefix: HashMap<String, Vec<(&PersistedWindow, FdStoreSessionImport)>> =
            HashMap::new();
        for import in imports {
            let Some(window_id) = import.meta.window_id.as_deref() else {
                report.skip_session(&import.meta, "missing window id");
                continue;
            };
            let Some(row) = rows.get(window_id) else {
                report.skip_session(
                    &import.meta,
                    format!("window {window_id} is no longer persisted"),
                );
                continue;
            };
            by_prefix
                .entry(import.meta.tenant_prefix.clone())
                .or_default()
                .push((row, import));
        }

        let Ok(workspaces) = self.workspaces.read() else {
            for (_, import) in by_prefix.into_values().flatten() {
                report.skip_session(&import.meta, "workspace host lock poisoned");
            }
            return report;
        };
        let mut unmounted = Vec::new();
        for (prefix, sessions) in by_prefix {
            let Some(runtime) = workspaces.get(&prefix) else {
                unmounted.extend(sessions);
                continue;
            };
            let imports = sessions.into_iter().map(|(_, import)| import).collect();
            absorb_restore_report(
                &mut report,
                runtime
                    .artifacts
                    .terminal_sessions
                    .restore_fdstore_sessions(imports),
            );
        }
        // Second, so the sessions a tenant parked under its own prefix keep
        // their live names and their places under its session cap.
        let mut by_window_tenant: HashMap<&str, (&HostedWorkspaceRuntime, Vec<_>)> = HashMap::new();
        for (row, import) in unmounted {
            match parked_window_runtime(&workspaces, row) {
                Ok((prefix, runtime)) => {
                    tracing::warn!(
                        session = %import.meta.session_id,
                        manifest_prefix = %import.meta.tenant_prefix,
                        restored_prefix = %prefix,
                        window = %row.window_id,
                        "restoring a parked terminal session in the tenant its window is \
                         shown under: no tenant is mounted at the prefix the restart \
                         manifest names",
                    );
                    by_window_tenant
                        .entry(prefix)
                        .or_insert_with(|| (runtime, Vec::new()))
                        .1
                        .push(import);
                }
                Err(why) => {
                    let reason = format!(
                        "tenant prefix {} is not mounted and its window {} {why}",
                        import.meta.tenant_prefix, row.window_id
                    );
                    report.skip_session(&import.meta, reason);
                }
            }
        }
        for (runtime, imports) in by_window_tenant.into_values() {
            absorb_restore_report(
                &mut report,
                runtime
                    .artifacts
                    .terminal_sessions
                    .restore_fdstore_sessions(imports),
            );
        }
        if report.restored > 0 {
            self.notify_window_change();
        }
        report
    }

    /// Cleans persisted standalone terminal windows whose fdstore PTY could not
    /// be restored. Workspace windows are deliberately not removed here: a lost
    /// pane PTY must not discard the user's workspace window/layout.
    #[cfg(target_os = "linux")]
    pub fn cleanup_skipped_fdstore_sessions(
        &self,
        skipped_sessions: &[FdStoreSkippedSession],
    ) -> Vec<String> {
        let Some(registry) = self.window_registry() else {
            return Vec::new();
        };
        let mut seen = HashSet::new();
        let mut removed = Vec::new();
        for skipped in skipped_sessions {
            let Some(window_id) = skipped.window_id.as_deref() else {
                continue;
            };
            if !seen.insert(window_id.to_string()) {
                continue;
            }
            registry.defer_missing_native_terminal(window_id, Some(&skipped.session_id));
            if registry.remove_terminal(window_id) {
                let reaped = self.reap_discarded_window_state(window_id);
                self.notify_window_change();
                removed.push(format!(
                    "window {window_id}: removed dangling terminal window after fdstore restore skip (reaped {reaped} session(s))"
                ));
            }
        }
        removed
    }

    /// Cleans all standalone terminal window rows after inherited fdstore FDs
    /// arrive without a readable restart manifest. With no trustworthy
    /// session-to-window mapping left, terminal rows are the only safe rows to
    /// reap; workspace and control windows remain under their normal owners.
    #[cfg(target_os = "linux")]
    pub fn cleanup_fdstore_metadata_loss_terminal_windows(&self) -> Vec<String> {
        let Some(registry) = self.window_registry() else {
            return Vec::new();
        };
        let window_ids: Vec<String> = registry
            .snapshot()
            .into_iter()
            .filter(|row| matches!(row.kind, WindowKind::Terminal) && !row.control)
            .map(|row| row.window_id)
            .collect();
        let mut removed = Vec::new();
        for window_id in window_ids {
            registry.defer_missing_native_terminal(&window_id, None);
            if registry.remove_terminal(&window_id) {
                let reaped = self.reap_discarded_window_state(&window_id);
                self.notify_window_change();
                removed.push(format!(
                    "window {window_id}: removed terminal window after fdstore metadata loss (reaped {reaped} session(s))"
                ));
            }
        }
        removed
    }

    /// Whether `accept` matches SOME live tenant's bearer token (workspace,
    /// terminal, or control tenant -- every tenant carries its mint token in its
    /// `ServeHandle`). The caller supplies the comparison so the constant-time
    /// primitive stays in chan-server (where the launcher gate lives) and no
    /// token is cloned out of the host. Used by the local-color routes to admit
    /// a window's OWN per-tenant token (not just the launcher token) -- a window
    /// is served with its tenant token, so a launcher-only gate would 401 every
    /// window's colour GET/PUT/watch.
    pub fn any_tenant_token(&self, accept: impl Fn(&str) -> bool) -> bool {
        let Ok(workspaces) = self.workspaces.read() else {
            return false;
        };
        workspaces
            .values()
            .filter_map(|runtime| runtime.handle.token.as_deref())
            .any(accept)
    }

    /// True when the named tenant currently has a `/ws` presence for
    /// `window_id`. This is the liveness half of the browser command-launcher
    /// capability binding: a scoped capability dies with its invoking window
    /// instead of becoming a reusable library credential.
    pub fn tenant_has_live_window(&self, prefix: &str, window_id: &str) -> bool {
        let Ok(prefix) = sanitize_prefix(prefix) else {
            return false;
        };
        let Ok(workspaces) = self.workspaces.read() else {
            return false;
        };
        workspaces.get(&prefix).is_some_and(|runtime| {
            runtime
                .artifacts
                .window_presence
                .connected_ids()
                .iter()
                .any(|id| id == window_id)
        })
    }

    /// Token-authenticated form of [`tenant_has_live_window`](Self::tenant_has_live_window).
    /// The token never leaves the host; chan-server supplies its constant-time
    /// comparator. Requiring the same tenant to satisfy BOTH token and presence
    /// prevents a valid token for workspace A from minting a capability bound
    /// to a live window in workspace B.
    pub fn tenant_token_has_live_window(
        &self,
        prefix: &str,
        window_id: &str,
        accept: impl Fn(&str) -> bool,
    ) -> bool {
        let Ok(prefix) = sanitize_prefix(prefix) else {
            return false;
        };
        let Ok(workspaces) = self.workspaces.read() else {
            return false;
        };
        workspaces.get(&prefix).is_some_and(|runtime| {
            runtime.handle.token.as_deref().is_some_and(accept)
                && runtime
                    .artifacts
                    .window_presence
                    .connected_ids()
                    .iter()
                    .any(|id| id == window_id)
        })
    }

    /// Test-only stand-in for the tenant `/ws` guard. Route tests use this to
    /// prove that scoped browser authority is born and revoked with one live
    /// invoking window without opening a real network listener.
    #[cfg(any(test, feature = "test-util"))]
    pub fn test_connect_window_presence(
        &self,
        prefix: &str,
        window_id: &str,
    ) -> Option<crate::window_presence::PresenceGuard> {
        let prefix = sanitize_prefix(prefix).ok()?;
        let workspaces = self.workspaces.read().ok()?;
        Some(
            workspaces
                .get(&prefix)?
                .artifacts
                .window_presence
                .connect(window_id, None),
        )
    }

    /// Test-only: take the frames parked for `window_id` on the shared
    /// terminal tenant, as the window's first `/ws` attach would. Lets a test
    /// read what a routed open sent to a window that never connected.
    #[cfg(any(test, feature = "test-util"))]
    pub fn test_take_parked_window_commands(&self, window_id: &str) -> Vec<String> {
        let Some(prefix) = self.terminal_tenant_prefix.get() else {
            return Vec::new();
        };
        let Ok(workspaces) = self.workspaces.read() else {
            return Vec::new();
        };
        workspaces
            .get(prefix)
            .map(|runtime| runtime.artifacts.pending_window_commands.take(window_id))
            .unwrap_or_default()
    }

    /// Whether a persisted window row appears in the LIVE window feed. A workspace
    /// window shows only while its workspace is currently MOUNTED/ON: turning the
    /// workspace OFF leaves the record on disk (so ON restores the same
    /// windows/panes/tabs) but hides it from the live Open-windows, so an off
    /// workspace never shows ghost windows. A terminal window is never
    /// workspace-gated; a workspace row missing its path is included defensively.
    fn window_in_live_feed(&self, row: &PersistedWindow) -> bool {
        match (row.kind, row.workspace_path.as_deref()) {
            (WindowKind::Workspace, Some(path)) => {
                self.is_canonical_root_mounted(&stored_window_key(Path::new(path)))
            }
            _ => true,
        }
    }

    /// The full library window set: the records the launcher, `cs window list`,
    /// and the desktop watcher reconcile to. Joins each persisted registry row
    /// with its serving tenant's live state (prefix/token/`connected`), and
    /// includes a workspace window only while its workspace is mounted (an off
    /// workspace's records are filtered out -- preserved on disk, hidden from the
    /// live feed; see `window_in_live_feed`). Empty
    /// when no registry is installed (a host that never opened one has no windows).
    pub fn assemble_window_records(&self) -> Vec<WindowRecord> {
        let (mut records, fed) = self.window_records_by_source();
        records.extend(fed);
        records
    }

    /// The window set [`assemble_window_records`](Self::assemble_window_records)
    /// answers, in its two parts and from one read of each: the records of
    /// this host's own window registry, then those a connected devserver's
    /// feed lists. A caller that tells the two apart takes both from this
    /// one read, since a window minted between two reads of the registry is
    /// in the second alone.
    pub fn window_records_by_source(&self) -> (Vec<WindowRecord>, Vec<WindowRecord>) {
        let fed = || {
            self.devserver_feed()
                .map(|feed| feed.windows())
                .unwrap_or_default()
        };
        let Some(registry) = self.window_registry() else {
            // No local registry installed: still surface a connected devserver's
            // windows, so a desktop holding only remote connections lists them.
            return (Vec::new(), fed());
        };
        let library_id = self.library_id();
        let records: Vec<WindowRecord> = registry
            .snapshot()
            .into_iter()
            // An OFF workspace's window records stay on disk (so turning it back
            // ON restores them) but are filtered OUT of the live feed -- they must
            // not show as ghosts pointing at an unmounted workspace.
            .filter(|row| self.window_in_live_feed(row))
            .map(|row| {
                let WindowLive {
                    prefix,
                    token,
                    connected,
                    holders,
                } = self.window_live_state(&row);
                // Overlay the volatile transfer bit from the serving tenant: the
                // remote feed is the only channel a desktop webview onto a
                // devserver has to learn a window is mid-transfer.
                let active_transfer = self.tenant_has_active_transfer(&prefix, &row.window_id);
                // A control row carries a FOREIGN library_id (the devserver it
                // groups under); every other row belongs to this host's library.
                let row_library_id = row
                    .library_id
                    .clone()
                    .unwrap_or_else(|| library_id.to_string());
                let mut record = row.to_record(row_library_id, prefix, token, connected, holders);
                record.active_transfer = active_transfer;
                record
            })
            .collect();
        // Connected devservers' windows come after the local set. Each record
        // carries its own remote `library_id`, so the desktop groups them under
        // the right per-library window-menu section.
        (records, fed())
    }

    /// The leader window_id of the tenant that governs an operation on `kind` /
    /// `workspace_path` (mint, discard, visibility), or `None` when that tenant
    /// is unmounted or currently leaderless. A workspace resolves to its mounted
    /// tenant by canonical root; a terminal resolves to the shared terminal
    /// tenant. Honest-client input only: the leader gate compares a CLAIMED
    /// acting window_id against this and is not a security boundary (every window
    /// of a tenant shares the one tenant token, and the mint route sits behind
    /// the shared launcher bearer), so it double-enforces a UI affordance rather
    /// than proving identity.
    pub fn tenant_leader(&self, kind: WindowKind, workspace_path: Option<&str>) -> Option<String> {
        let target = match kind {
            WindowKind::Terminal => None,
            WindowKind::Workspace => Some(stored_window_key(Path::new(workspace_path?))),
        };
        let workspaces = self.workspaces.read().ok()?;
        let runtime = match target {
            None => workspaces.get(self.terminal_tenant_prefix.get()?)?,
            Some(target) => workspaces
                .values()
                .find(|runtime| runtime.found_by(&target))?,
        };
        runtime.artifacts.session_registry.leader()
    }

    /// The per-tenant leaders map the window watch feed publishes: tenant route
    /// `prefix` -> that tenant's leader window_id, for every mounted tenant with
    /// a live leader. Keyed by prefix (the value on each [`WindowRecord::prefix`])
    /// so a launcher correlates `leaders[record.prefix]`; leaderless or unmounted
    /// tenants are simply absent.
    pub fn tenant_leaders(&self) -> BTreeMap<String, String> {
        let mut leaders = BTreeMap::new();
        if let Ok(workspaces) = self.workspaces.read() {
            for (prefix, runtime) in workspaces.iter() {
                if let Some(leader) = runtime.artifacts.session_registry.leader() {
                    leaders.insert(prefix.clone(), leader);
                }
            }
        }
        leaders
    }

    /// The leader window_id of the tenant that governs the EXISTING window
    /// `window_id` (the discard / visibility gate), or `None` when the window is
    /// unknown, its tenant is unmounted, or the tenant is leaderless. Resolves the
    /// window's registry row to its kind + workspace path, then reuses
    /// [`tenant_leader`](Self::tenant_leader). Same honest-client caveat.
    pub fn window_tenant_leader(&self, window_id: &str) -> Option<String> {
        let row = self
            .window_registry()?
            .snapshot()
            .into_iter()
            .find(|w| w.window_id == window_id)?;
        self.tenant_leader(row.kind, row.workspace_path.as_deref())
    }

    /// Mint a NATIVE window: persist a new registry row and return its assembled
    /// [`WindowRecord`] (the same shape the feed serves, so a `POST` handler
    /// returns it directly). The registry's create fires the watch via the
    /// bridge; this also fires it directly so the push does not hinge on the
    /// bridge task's scheduling. Live tenant details attach when a serving
    /// tenant exists; minting a workspace record does not require one.
    /// The desktop's command deck uses this method with a path resolved by
    /// its caller. Desktop serve and CLI handoffs, the desktop's New Window
    /// and Open in Browser for a workspace window, the devserver's serve
    /// handoff, and the launcher's workspace mints use
    /// [`Self::mint_workspace_window`] to resolve a stored root. Other
    /// browser mints use [`Self::mint_window_with_origin`].
    pub fn mint_window(
        &self,
        kind: WindowKind,
        workspace_path: Option<String>,
    ) -> Result<WindowRecord, Error> {
        self.mint_window_with_origin(kind, workspace_path, WindowOrigin::Native)
    }

    /// Mint a window with an explicit client `origin` (stamped at creation).
    /// A `browser` origin marks a browser-tab mint that chan-desktop must not
    /// reconcile into a native twin. Otherwise identical to [`Self::mint_window`].
    pub fn mint_window_with_origin(
        &self,
        kind: WindowKind,
        workspace_path: Option<String>,
        origin: WindowOrigin,
    ) -> Result<WindowRecord, Error> {
        self.mint_window_with_origin_and_start(kind, workspace_path, origin, false)
    }

    /// Mint a window with a first-load terminal request for workspace windows.
    pub fn mint_window_with_origin_and_start(
        &self,
        kind: WindowKind,
        workspace_path: Option<String>,
        origin: WindowOrigin,
        start_terminal: bool,
    ) -> Result<WindowRecord, Error> {
        self.mint_window_with_origin_and_start_focus(
            kind,
            workspace_path,
            origin,
            start_terminal,
            true,
        )
    }

    /// Mint a window with a native initial-focus request for this process.
    pub fn mint_window_with_origin_and_start_focus(
        &self,
        kind: WindowKind,
        workspace_path: Option<String>,
        origin: WindowOrigin,
        start_terminal: bool,
        focus: bool,
    ) -> Result<WindowRecord, Error> {
        let registry = self
            .window_registry()
            .ok_or_else(|| Error::Config("window registry not installed".into()))?;
        let row = registry.create_with_origin_and_start_focus(
            kind,
            workspace_path,
            origin,
            start_terminal,
            focus,
        );
        // A Terminal window's session lives in the shared terminal tenant and is
        // auto-opened by the watcher, so the SPA never PUTs a layout blob to
        // persist it -- without a durable blob it would be orphan-reaped on the
        // first client disconnect (the window shows but loses its session on
        // reconnect). Mark every Terminal window persisted in the shared terminal
        // tenant so the pruner spares its session -- uniformly across libraries
        // (local and devserver both mount the shared terminal tenant). A no-op
        // until that tenant is mounted (its prefix OnceLock is still unset). A
        // workspace window persists through its own workspace tenant's PUT, not
        // here.
        if matches!(row.kind, WindowKind::Terminal) {
            self.persist_terminal_window(&row.window_id);
        }
        self.notify_window_change();
        let library_id = self.library_id().to_string();
        let WindowLive {
            prefix,
            token,
            connected,
            holders,
        } = self.window_live_state(&row);
        Ok(row.to_record(library_id, prefix, token, connected, holders))
    }

    /// Mint a workspace window for the workspace runtime `key` names, by its
    /// canonical root or the root it was opened at, with the client `origin`
    /// stamped at creation. The record stores the root that runtime was
    /// opened at, the registry row's stored root, which is the path the
    /// launcher lists the workspace by and nests its windows under, whichever
    /// of the two keys the caller holds: they differ for a root whose path
    /// resolves elsewhere since it was registered. When no workspace runtime
    /// goes by `key`, as when a mount is still pending, the record stores
    /// the stored root of the registry row that goes by `key`
    /// ([`registry_row_keys`]), found without asking any filesystem, and
    /// `key` itself when no row does; the window feed shows it once a
    /// workspace runtime that goes by that path is mounted.
    pub fn mint_workspace_window(
        &self,
        key: &Path,
        origin: WindowOrigin,
    ) -> Result<WindowRecord, Error> {
        self.mint_workspace_window_with_start(key, origin, false)
    }

    /// Mint a workspace window whose first empty layout opens a terminal.
    pub fn mint_workspace_window_with_start(
        &self,
        key: &Path,
        origin: WindowOrigin,
        start_terminal: bool,
    ) -> Result<WindowRecord, Error> {
        self.mint_workspace_window_with_start_focus(key, origin, start_terminal, true)
    }

    /// Mint a workspace window with a native initial-focus request.
    pub fn mint_workspace_window_with_start_focus(
        &self,
        key: &Path,
        origin: WindowOrigin,
        start_terminal: bool,
        focus: bool,
    ) -> Result<WindowRecord, Error> {
        let root = self
            .mounted_root(key)
            .or_else(|| {
                self.library()
                    .list_workspaces()
                    .into_iter()
                    .find(|row| registry_row_keys(row).contains(&key))
                    .map(|row| row.root_path)
            })
            .unwrap_or_else(|| key.to_path_buf());
        self.mint_window_with_origin_and_start_focus(
            WindowKind::Workspace,
            Some(root.to_string_lossy().into_owned()),
            origin,
            start_terminal,
            focus,
        )
    }

    /// Mint a devserver CONTROL terminal as a real registry row:
    /// `kind = Terminal`, `control = true`, tagged with the FOREIGN devserver
    /// `library_id` so it GROUPS under that devserver, but its session is the
    /// LOCAL command tenant at `control_tenant_prefix` (the connect script). The
    /// desktop supplies `window_id` (the stable native control-window label) so
    /// the launcher hide/open resolves to the live window. Records the
    /// window_id → local-prefix mapping so assembly resolves its live
    /// `(prefix, token, connected)` from that tenant. Returns the assembled
    /// record; reaped by [`reap_control_window`](Self::reap_control_window).
    pub fn mint_control_window(
        &self,
        window_id: String,
        devserver_library_id: String,
        control_tenant_prefix: String,
    ) -> Result<WindowRecord, Error> {
        let registry = self
            .window_registry()
            .ok_or_else(|| Error::Config("window registry not installed".into()))?;
        let row = registry.create_control(window_id.clone(), devserver_library_id.clone());
        if let Ok(mut map) = self.control_tenants.write() {
            map.insert(window_id.clone(), control_tenant_prefix);
        }
        self.notify_window_change();
        let WindowLive {
            prefix,
            token,
            connected,
            holders,
        } = self.control_window_live(&window_id);
        Ok(row.to_record(devserver_library_id, prefix, token, connected, holders))
    }

    /// Set a window's persisted visibility: `hidden=true` buries it,
    /// `false` un-buries. The devserver is the source of truth, so a desktop
    /// connect mirrors the saved layout. Returns whether a row matched (a route
    /// maps `false` to 404). Works on any registry row incl. the control row
    /// (its hidden is in-memory/per-connection, like the row itself). The
    /// registry fires the feed notify on a real change. Every hide sends
    /// `window_hidden` to the record's socket, including a re-hide; a show
    /// sends `window_shown` only when the record was hidden. The frame is sent
    /// after the registry writes and notifies the feed.
    pub fn set_window_hidden(&self, window_id: &str, hidden: bool) -> Result<bool, Error> {
        let registry = self
            .window_registry()
            .ok_or_else(|| Error::Config("window registry not installed".into()))?;
        let changed = registry.set_hidden(window_id, hidden);
        // A re-hide re-shows the cover; a re-show leaves the page alone.
        if let Some(changed) = changed {
            if hidden {
                self.emit_window_teardown(window_id, "window_hidden");
                if let Some(connection) = last_tmux_window_hidden(&registry.snapshot(), window_id) {
                    // The connection's last shown window went: the user is done
                    // with it, so the connection detaches, which brings the
                    // control terminal back as a plain window; tmux keeps the
                    // session for the next attach.
                    self.tmux_request(&connection, TmuxRequest::Detach);
                }
            } else if changed {
                self.emit_window_command(window_id, "window_shown", None);
            }
        }
        Ok(changed.is_some())
    }

    /// Set the separately persisted user caption for one local window. The
    /// route validates that the row is a workspace window and normalizes the
    /// text before this storage operation. Returns false when this host does not
    /// own the row (the desktop route then forwards it to a connected
    /// devserver).
    pub fn set_window_label(&self, window_id: &str, label: String) -> Result<bool, Error> {
        let registry = self
            .window_registry()
            .ok_or_else(|| Error::Config("window registry not installed".into()))?;
        let (matched, shown) = registry.set_label_shown(window_id, label);
        // The window's own SPA names the window from this text (its browser tab
        // title, and its pane tree in title bar tab mode), and it has no view
        // of the window feed (its library access is the short-lived command
        // capability), so tell it directly. A native desktop window's OS title
        // is retitled by the window watcher's reconcile instead. The page is
        // told the label the row shows, which for a tmux window whose caption
        // was cleared is tmux's name for it, and only when that changed.
        if let Some(shown) = shown {
            self.emit_window_command(window_id, "window_labeled", Some(&shown));
        }
        Ok(matched)
    }

    /// Reap a control terminal: drop its registry row, forget its tenant
    /// mapping, and tear down its LOCAL command tenant (kills the connect-script
    /// PTY). The registry remove + `close_terminal_tenant` each fire the change
    /// notify, so the feed drops the row. Returns whether a row existed. Called
    /// on control PTY exit (the server-side reap) and on explicit
    /// disconnect/forget; idempotent.
    pub async fn reap_control_window(&self, window_id: &str) -> bool {
        let prefix = self
            .control_tenants
            .write()
            .ok()
            .and_then(|mut map| map.remove(window_id));
        let removed = self
            .window_registry()
            .map(|registry| registry.remove(window_id))
            .unwrap_or(false);
        if let Some(prefix) = prefix {
            // Best-effort: an already-unmounted tenant returns Ok(false).
            let _ = self.close_terminal_tenant(&prefix).await;
        }
        removed
    }

    /// The library's first-open rule: mint EXACTLY ONE Terminal window the very
    /// first time a library is opened with an empty window registry, then record
    /// it so it never happens again. Returns the minted record, or `None` when
    /// nothing was minted (the registry already has windows, the first-open
    /// marker is already set, or no registry is installed).
    ///
    /// Both the desktop local boot and the headless `run_devserver` open path
    /// route through here, so "opening a chan-library spawns one terminal" is a
    /// property of the library, identical local and remote. Behavior 2 (the user
    /// closes the only terminal, then closes + reopens the library → no terminal)
    /// falls out: once the marker is set, an emptied registry never re-mints. The
    /// marker is persisted BEFORE returning so a crash right after the mint
    /// cannot mint a second terminal on the next boot.
    pub fn ensure_first_open_terminal(&self) -> Result<Option<WindowRecord>, Error> {
        let Some(registry) = self.window_registry() else {
            return Ok(None);
        };
        // The marker is the one-shot floor: once set, an emptied registry never
        // re-mints. The empty check spares a fresh library that already restored
        // persisted windows (a workspace turned on at boot) an extra terminal.
        if registry.first_open_done() || !registry.is_empty() {
            return Ok(None);
        }
        let record = self.mint_window(WindowKind::Terminal, None)?;
        registry.mark_first_open_done();
        Ok(Some(record))
    }

    /// Mark a Terminal `window_id` persisted in the SHARED terminal tenant (its
    /// serving tenant), so the orphan-grace pruner spares its session and it
    /// survives a client disconnect+reconnect with its state. Applies to every
    /// library (local and devserver alike); a no-op until the shared terminal
    /// tenant is mounted (both the desktop boot and `run_devserver` mount it at
    /// startup, before any terminal window is minted, so the prefix is set by
    /// then).
    fn persist_terminal_window(&self, window_id: &str) {
        let Some(prefix) = self.terminal_tenant_prefix.get() else {
            return;
        };
        if let Ok(workspaces) = self.workspaces.read() {
            if let Some(runtime) = workspaces.get(prefix) {
                runtime
                    .artifacts
                    .terminal_sessions
                    .mark_window_persisted(window_id);
            }
        }
    }

    /// Open a throwaway standalone terminal window whose first terminal starts
    /// in `cwd`, an absolute directory: the window a default-terminal launch
    /// hands to a running desktop. Its registry row is never saved
    /// ([`WindowRegistry::create_throwaway_terminal`]), so a relaunch does not
    /// restore it, and it seeds no default terminal: its first tab is the
    /// `open_term_new` frame parked for its first `/ws` attach. The change is
    /// announced only once the window is marked and its frame parked, so the
    /// surface that opens it already reads it as a routed mint. Needs the
    /// shared terminal tenant mounted, with its standalone filesystem.
    pub fn open_throwaway_terminal_window(&self, cwd: &Path) -> Result<WindowRecord, Error> {
        let registry = self
            .window_registry()
            .ok_or_else(|| Error::Config("window registry not installed".into()))?;
        let no_surface = || Error::Config("this host serves no standalone terminal".into());
        // Cloned out so the read guard is dropped before the persist and the
        // assembly below take `self.workspaces` again.
        let (files, pending) = {
            let prefix = self.terminal_tenant_prefix.get().ok_or_else(no_surface)?;
            let workspaces = self
                .workspaces
                .read()
                .map_err(|_| Error::Config("workspace map poisoned".into()))?;
            let runtime = workspaces.get(prefix).ok_or_else(no_surface)?;
            let files = runtime
                .artifacts
                .standalone_files
                .clone()
                .ok_or_else(no_surface)?;
            (files, runtime.artifacts.pending_window_commands.clone())
        };
        let row = registry.create_throwaway_terminal();
        let parked = files
            .term_new_frame(&row.window_id, cwd)
            .and_then(|frame| pending.park(&row.window_id, frame));
        if let Err(message) = parked {
            registry.remove(&row.window_id);
            return Err(Error::BadRequest(message));
        }
        pending.mark_routed(&row.window_id);
        self.persist_terminal_window(&row.window_id);
        registry.change_notify().notify_waiters();
        self.notify_window_change();
        let library_id = self.library_id().to_string();
        let WindowLive {
            prefix,
            token,
            connected,
            holders,
        } = self.window_live_state(&row);
        Ok(row.to_record(library_id, prefix, token, connected, holders))
    }

    /// Open an absolute path that lies OUTSIDE the calling workspace, in a
    /// standalone window of this host. The workspace tenant routes here instead
    /// of refusing; the path is resolved by the tenant that mounted a
    /// filesystem, never here.
    ///
    /// Reuses a live standalone window when there is one and mints one when
    /// there is not, so a loop of opens lands in one window rather than a
    /// window each. A minted window has no socket yet, so its frame is parked
    /// for its first `/ws` attach.
    ///
    /// Lock discipline: every step that follows takes `self.workspaces` again
    /// (window assembly, the mint's persist), so the surface handles are cloned
    /// out and the read guard is dropped before anything else runs. Holding it
    /// across those calls deadlocks against a queued writer from
    /// `open_workspace` / `close_workspace`.
    pub async fn open_outside_workspace(
        &self,
        requested: &Path,
        caller_window_id: &str,
        missing: MissingPath,
        focus: bool,
    ) -> Result<OpenOutsideAck, Error> {
        // A minted window is created by the surface that asked for it: a
        // browser-origin caller gets a browser-origin row, which the desktop
        // watcher deliberately never opens a native twin for, and which the
        // calling page opens as a tab -- the browser's equivalent of a window.
        // A native caller gets a native row, which the watcher opens for it.
        let caller_origin = self
            .assemble_window_records()
            .into_iter()
            .find(|row| row.window_id == caller_window_id)
            .map(|row| row.origin)
            .unwrap_or_default();
        self.open_in_standalone_window_as(requested, caller_origin, missing, focus)
            .await
    }

    /// Open an absolute path in a standalone window of this host for a caller
    /// that has no window: the desktop's handoff open-path request, sent by a
    /// launch given paths. The window it reuses or mints is native, and the
    /// rules are those of [`open_outside_workspace`](Self::open_outside_workspace),
    /// so the path lands as `cs open PATH` typed in that window would.
    pub async fn open_in_standalone_window(
        &self,
        requested: &Path,
    ) -> Result<OpenOutsideAck, Error> {
        self.open_in_standalone_window_as(
            requested,
            WindowOrigin::Native,
            MissingPath::Create,
            true,
        )
        .await
    }

    async fn open_in_standalone_window_as(
        &self,
        requested: &Path,
        caller_origin: WindowOrigin,
        missing: MissingPath,
        focus: bool,
    ) -> Result<OpenOutsideAck, Error> {
        let (files, pending, session_registry, events_tx) =
            {
                let prefix = self.terminal_tenant_prefix.get().ok_or_else(|| {
                    Error::Config("this host serves no standalone filesystem".into())
                })?;
                let workspaces = self
                    .workspaces
                    .read()
                    .map_err(|_| Error::Config("workspace map poisoned".into()))?;
                let runtime = workspaces.get(prefix).ok_or_else(|| {
                    Error::Config("this host serves no standalone filesystem".into())
                })?;
                let files = runtime.artifacts.standalone_files.clone().ok_or_else(|| {
                    Error::Config("this host serves no standalone filesystem".into())
                })?;
                (
                    files,
                    runtime.artifacts.pending_window_commands.clone(),
                    runtime.artifacts.session_registry.clone(),
                    runtime.artifacts.events_tx.clone(),
                )
            };

        let (window_id, minted, browser_target) = match self.select_standalone_window() {
            Some(id) => {
                let target = if caller_origin.is_native() {
                    None
                } else {
                    self.assemble_window_records()
                        .into_iter()
                        .find(|row| row.window_id == id && !row.connected)
                        .map(|row| BrowserWindowTarget {
                            prefix: row.prefix,
                            token: row.token,
                        })
                };
                (id, false, target)
            }
            None => {
                let record = self.mint_window_with_origin_and_start_focus(
                    WindowKind::Terminal,
                    None,
                    caller_origin,
                    false,
                    focus,
                )?;
                // The window seeds no default terminal: its content is the
                // frame parked below, arriving on its first `/ws` attach.
                pending.mark_routed(&record.window_id);
                let target = (!caller_origin.is_native()).then(|| BrowserWindowTarget {
                    prefix: record.prefix.clone(),
                    token: record.token.clone(),
                });
                (record.window_id, true, target)
            }
        };
        let open = match files.open_frame(&window_id, requested, missing, focus) {
            Ok(open) => open,
            Err(message) => {
                // A window minted for a path that cannot be opened would show
                // empty, since it seeds no terminal and its frame never comes.
                if minted {
                    let _ = pending.take(&window_id);
                    let _ = self.discard_window(&window_id);
                }
                return Err(Error::BadRequest(message));
            }
        };
        if focus && !minted {
            if let Some(registry) = self.window_registry() {
                registry.request_focus(&window_id);
            }
        }
        self.remember_routed_standalone(&window_id);

        // Deliver to a live window, or park for the one that is opening. The
        // re-check after the park closes the window between the liveness test
        // and the park, where an attach could drain an empty map and then miss
        // the frame.
        let delivered = session_registry
            .dispatch_if_live(&window_id, || events_tx.send(open.frame.clone()))
            .is_some();
        if !delivered {
            pending
                .park(&window_id, open.frame.clone())
                .map_err(Error::BadRequest)?;
            if session_registry
                .dispatch_if_live(&window_id, || events_tx.send(open.frame.clone()))
                .is_some()
            {
                let _ = pending.take(&window_id);
            }
        }

        // A focused open raises the window that now holds the file when the
        // desktop has already built it. A new window may still be opening.
        if focus {
            let _ = self
                .desktop
                .dispatch(|reply| crate::desktop_window_ops::DesktopWindowOp::Open {
                    id: window_id.clone(),
                    reply,
                })
                .await;
        }

        Ok(OpenOutsideAck {
            path: open.path,
            window_id,
            minted,
            inside_workspace: self.workspace_containing(requested),
            open_in_browser: browser_target,
        })
    }

    /// The standalone window an escaping open should land in: this library's
    /// own (never a connected devserver's, whose rows ride the same feed), not
    /// a control terminal, not hidden. `None` mints.
    ///
    /// The window this host last routed to wins even while it is still
    /// OPENING, which is what keeps `for f in *; do cs open "$f"; done` in one
    /// window: the second call arrives long before the first window's webview
    /// connects, and a liveness-only rule would mint a window per file.
    /// Otherwise the lowest-ordinal connected window takes it, so repeated
    /// opens keep landing in the same place.
    fn select_standalone_window(&self) -> Option<String> {
        let rows: Vec<WindowRecord> = self
            .assemble_window_records()
            .into_iter()
            .filter(|row| {
                row.library_id == self.library_id()
                    && matches!(row.kind, WindowKind::Terminal)
                    && !row.control
                    && !row.hidden
            })
            .collect();
        let sticky = self
            .last_routed_standalone
            .lock()
            .ok()
            .and_then(|last| last.clone());
        if let Some(sticky) = sticky {
            if rows.iter().any(|row| row.window_id == sticky) {
                return Some(sticky);
            }
        }
        let mut connected: Vec<WindowRecord> =
            rows.into_iter().filter(|row| row.connected).collect();
        connected.sort_by_key(|row| row.ordinal);
        connected.into_iter().next().map(|row| row.window_id)
    }

    /// Whether this window was minted by a routed `cs open` and has not yet
    /// been handed its frame, so the surface opening it should not seed a
    /// default terminal. False for every window on a host that serves no
    /// standalone filesystem, and false again once the frame is drained or
    /// expires.
    pub fn is_routed_mint(&self, window_id: &str) -> bool {
        let Some(prefix) = self.terminal_tenant_prefix.get() else {
            return false;
        };
        let Ok(workspaces) = self.workspaces.read() else {
            return false;
        };
        workspaces
            .get(prefix)
            .map(|runtime| {
                runtime
                    .artifacts
                    .pending_window_commands
                    .is_routed(window_id)
            })
            .unwrap_or(false)
    }

    /// Remember the window an escaping open just went to, so the opens that
    /// follow it land there too. Cleared implicitly: a window that leaves the
    /// registry stops matching and the next open picks again.
    fn remember_routed_standalone(&self, window_id: &str) {
        if let Ok(mut last) = self.last_routed_standalone.lock() {
            *last = Some(window_id.to_string());
        }
    }

    /// The registered workspace whose root contains `path`, if any. Named in
    /// the acknowledgement so a user opening a file that belongs to another
    /// workspace learns an indexed view of it exists; the open still lands on
    /// the machine surface, which is the one that can show any path at all.
    fn workspace_containing(&self, path: &Path) -> Option<String> {
        let canonical = path.canonicalize().ok()?;
        self.library
            .list_workspaces()
            .into_iter()
            .filter(|known| {
                known
                    .root_path
                    .canonicalize()
                    .is_ok_and(|root| canonical.starts_with(root))
            })
            // Longest root wins: nested workspaces resolve to the innermost.
            .max_by_key(|known| known.root_path.as_os_str().len())
            .map(|known| {
                known.display_name.clone().unwrap_or_else(|| {
                    known
                        .root_path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|| known.root_path.to_string_lossy().into_owned())
                })
            })
    }

    /// Preserve the moved session before an admitted native close discards
    /// its source row. The terminal registry verifies its current binding.
    pub fn prepare_window_move_close(
        &self,
        window_id: &str,
        session: Option<&str>,
    ) -> Result<(), Error> {
        let registries: Vec<_> = self
            .workspaces
            .read()
            .map_err(|_| Error::Config("workspace host lock poisoned".into()))?
            .values()
            .map(|runtime| runtime.artifacts.terminal_sessions.clone())
            .collect();
        for registry in registries {
            registry.unpersist_window(window_id, session);
        }
        Ok(())
    }

    /// Establish a native terminal's exit owner before its page starts a shell.
    pub fn claim_native_terminal(
        &self,
        window_id: &str,
        native_window: &str,
    ) -> Result<crate::windows::NativeTerminalClaim, Error> {
        let tenants = self
            .workspaces
            .read()
            .map_err(|_| Error::Config("workspace host lock poisoned".into()))?;
        let windows = self
            .window_registry()
            .ok_or_else(|| Error::Config("window registry unavailable".into()))?;
        match self
            .terminal_tenant_prefix
            .get()
            .and_then(|prefix| tenants.get(prefix))
        {
            Some(tenant) => tenant.artifacts.terminal_sessions.claim_native_terminal(
                windows,
                window_id,
                native_window,
            ),
            None => windows.claim_native_terminal(window_id, native_window),
        }
        .map_err(Error::Config)
    }

    /// Apply an answer only while the same row, native incarnation and exited
    /// session still match and no new live work occupies this host's window.
    pub fn answer_native_terminal_exit(
        &self,
        window_id: &str,
        expected: &crate::windows::NativeTerminalClaim,
        keep: bool,
    ) -> Result<bool, Error> {
        // An ordinary standalone terminal is served only by the shared
        // terminal tenant. Hold its host entry against unmount/replacement,
        // then its admission lock through the exact row decision. This avoids
        // locking unrelated workspace registries or depending on map order.
        let tenants = self
            .workspaces
            .read()
            .map_err(|_| Error::Config("workspace host lock poisoned".into()))?;
        let prefix = self
            .terminal_tenant_prefix
            .get()
            .ok_or_else(|| Error::Config("terminal tenant unavailable".into()))?;
        let sessions = &tenants
            .get(prefix)
            .ok_or_else(|| Error::Config("terminal tenant unavailable".into()))?
            .artifacts
            .terminal_sessions;
        let Some(mut idle) = sessions.native_window_idle(window_id) else {
            return Ok(false);
        };
        let registry = self
            .window_registry()
            .ok_or_else(|| Error::Config("window registry unavailable".into()))?;
        if !registry.answer_terminal_exit(window_id, expected, keep) {
            return Ok(false);
        }
        if !keep {
            idle.mark_closed();
        }
        drop(idle);
        drop(tenants);
        if !keep {
            self.reap_discarded_window_state(window_id);
        }
        self.notify_window_change();
        Ok(true)
    }

    /// Check one managed window against this host's local registry and its
    /// serving tenant. Remote feed rows and a control row's display-library
    /// grouping do not establish ownership here.
    pub fn managed_window_exists(
        &self,
        library_id: &str,
        tenant_prefix: &str,
        window_id: &str,
    ) -> Result<bool, Error> {
        let registry = self
            .window_registry()
            .ok_or_else(|| Error::Config("window registry not installed".into()))?;
        let owner_library = self
            .library_id
            .get()
            .ok_or_else(|| Error::Config("window library identity not installed".into()))?;
        if library_id != owner_library {
            return Ok(false);
        }
        let Some(row) = registry.managed_window(window_id)? else {
            return Ok(false);
        };
        let unavailable = || Error::Config("window serving tenant unavailable".into());
        let control_prefix = if row.control && row.tmux.is_none() {
            Some(
                self.control_tenants
                    .read()
                    .map_err(|_| unavailable())?
                    .get(window_id)
                    .cloned()
                    .ok_or_else(unavailable)?,
            )
        } else {
            None
        };
        let workspaces = self.workspaces.read().map_err(|_| unavailable())?;
        let owner = if let Some(prefix) = control_prefix.as_deref() {
            workspaces
                .get_key_value(prefix)
                .map(|(prefix, _)| prefix.as_str())
        } else {
            match row.kind {
                WindowKind::Terminal => self
                    .terminal_tenant_prefix
                    .get()
                    .and_then(|prefix| workspaces.get_key_value(prefix))
                    .map(|(prefix, _)| prefix.as_str()),
                WindowKind::Workspace => {
                    let path = row.workspace_path.as_deref().ok_or_else(unavailable)?;
                    let mut owners = window_path_runtimes(&workspaces, Path::new(path));
                    let owner = owners.next().map(|(prefix, _)| prefix.as_str());
                    if owners.next().is_some() {
                        return Err(unavailable());
                    }
                    owner
                }
            }
        }
        .ok_or_else(unavailable)?;
        Ok(owner == tenant_prefix)
    }

    /// Discard a window: drop its registry row, reap its terminal sessions, and
    /// fire the watch. Returns whether a row existed (a `DELETE` handler maps
    /// `false` to 404). Reaping on discard frees the fds a busy detached session
    /// would otherwise keep alive. A terminal window's sessions reap when the
    /// terminal tenant is wired; without it the reap is a no-op for terminal
    /// windows.
    pub fn discard_window(&self, window_id: &str) -> Result<bool, Error> {
        let registry = self
            .window_registry()
            .ok_or_else(|| Error::Config("window registry not installed".into()))?;
        let removed = registry.remove(window_id);
        if removed {
            self.reap_discarded_window_state(window_id);
            // The record is gone but the window's `/ws` socket outlives it, so
            // tell that socket its window was discarded (a browser follower shows
            // the leader-close overlay; a native window is reconciled away).
            self.emit_window_teardown(window_id, "window_discarded");
            self.notify_window_change();
        }
        Ok(removed)
    }

    /// Broadcast a targeted teardown frame for `window_id`. See
    /// [`Self::emit_window_command`] for the delivery model.
    fn emit_window_teardown(&self, window_id: &str, command: &'static str) {
        self.emit_window_command(window_id, command, None);
    }

    /// Broadcast a targeted `window_command` frame (see
    /// [`window_command_frame`]) for `window_id`. It rides EVERY mounted
    /// tenant's `/ws` channel; each tenant's pump forwards it only to the socket
    /// serving `window_id` and drops it otherwise, so a browser follower hears
    /// about its own window without the host resolving which tenant serves it
    /// (which matters for a discard, where the record is already gone). This is
    /// honest-client courtesy, not enforcement: a native desktop window is torn
    /// down and retitled by the window watcher's reconcile instead, so its page
    /// ignores the teardown frames and takes a caption only to name the window
    /// in its pane tree.
    fn emit_window_command(&self, window_id: &str, command: &'static str, label: Option<&str>) {
        let Some(frame) = window_command_frame(window_id, command, label) else {
            return;
        };
        if let Ok(workspaces) = self.workspaces.read() {
            for runtime in workspaces.values() {
                let _ = runtime.artifacts.events_tx.send(frame.clone());
            }
        }
    }

    /// Discard every persisted window rooted at one of `paths` -- a FORGOTTEN
    /// workspace must not leave ghost windows in the launcher feed (the windows
    /// persist in the registry, so without this they survive the unmount and, on
    /// a devserver, a disconnect→reconnect). Matches each window's stored
    /// `workspace_path` with [`workspace_window_ids`], discarding each via
    /// [`discard_window`](Self::discard_window) so its tenant state is reaped too.
    /// Returns the count discarded; a no-op with no registry or no match. Fires
    /// only on explicit forget (via
    /// [`remove_workspace_for_root`](Self::remove_workspace_for_root)): OFF
    /// keeps the records and filters them from the live feed, and host shutdown
    /// drops runtimes without closing, so windows still restore across a
    /// restart. `paths` are the ones the removal's claim holds among its
    /// canonical key, the path it was asked to remove and the root its
    /// registry row stores.
    ///
    /// The match resolves no record's path, so it waits on no workspace's
    /// filesystem. Each discard saves the window registry and deletes the
    /// window's session blobs under the chan home, so a removal runs the
    /// purge on the blocking pool, in its unregister's closure, once the
    /// registry has answered; a host that holds no handle of its own runs it
    /// on the caller's thread after that answer.
    fn discard_windows_at(&self, paths: &[PathBuf]) -> usize {
        let Some(registry) = self.window_registry() else {
            return 0;
        };
        let ids = workspace_window_ids(registry, paths);
        for id in &ids {
            let _ = self.discard_window(id);
        }
        ids.len()
    }

    /// Reap all state a discarded `window_id` owns across mounted tenants, so a
    /// registry discard is the SINGLE authoritative cleanup -- even a non-SPA
    /// discard (cs-driven, a watcher reconcile, a crashed client) that never
    /// sends the SPA `DELETE /api/session`: the terminal sessions (PTYs + fds)
    /// AND the durable workspace session/layout blob
    /// (`<chan_home>/workspaces/<metadata_key>/sessions/<id>`) AND the standalone terminal window's
    /// layout blob (the chan-server `terminal_blob`, reached via the host-
    /// installed `BlobReaper` hook). The id is library-unique, so only its owning
    /// tenant has anything; the rest are no-ops. Handles are cloned out under the
    /// lock and the reap/delete run after releasing it, so the blocking I/O never
    /// stalls a concurrent tenant mount/unmount. A tenant whose cell a storage
    /// reset or a metadata import holds hands out no workspace and is not
    /// waited for, so this pass leaves that tenant's session blob for the
    /// window. Returns the session count reaped.
    fn reap_discarded_window_state(&self, window_id: &str) -> usize {
        let (registries, workspaces) = {
            let tenants = match self.workspaces.read() {
                Ok(tenants) => tenants,
                Err(_) => return 0,
            };
            let registries: Vec<_> = tenants
                .values()
                .map(|runtime| runtime.artifacts.terminal_sessions.clone())
                .collect();
            let workspaces: Vec<_> = tenants
                .values()
                .filter_map(|runtime| runtime.artifacts.cell.workspace())
                .collect();
            (registries, workspaces)
        };
        let reaped = registries
            .iter()
            .map(|sessions| {
                // Drop this window's durable terminal layout blob too (the
                // chan-server `terminal_blob`, reachable only via the installed
                // hook); a no-op on tenants without one.
                sessions.reap_window_layout(window_id);
                sessions.forget_window(window_id)
            })
            .sum();
        // Delete the durable workspace session/layout blob too (best-effort; a
        // no-op when this window has none), so a non-SPA discard never orphans
        // `<chan_home>/workspaces/<metadata_key>/sessions/<id>`.
        for workspace in workspaces {
            let _ = workspace.delete_session(window_id);
        }
        reaped
    }

    /// Total LIVE terminal sessions owned by `window_id` across this host's
    /// mounted tenants. The read-only basis for the `cs window rm` `--force`
    /// guard; mirrors the tenant iteration in `reap_discarded_window_state`
    /// but counts instead of reaping.
    pub fn live_terminal_count(&self, window_id: &str) -> usize {
        let registries: Vec<_> = {
            let Ok(tenants) = self.workspaces.read() else {
                return 0;
            };
            tenants
                .values()
                .map(|runtime| runtime.artifacts.terminal_sessions.clone())
                .collect()
        };
        registries
            .iter()
            .map(|sessions| sessions.count_for_window(window_id))
            .sum()
    }

    /// Resolve a persisted window's live state, its [`WindowLive`], from its
    /// serving tenant. A terminal window resolves to the library's shared
    /// terminal tenant (via [`terminal_window_live`](Self::terminal_window_live)),
    /// a workspace window through
    /// [`workspace_window_live`](Self::workspace_window_live).
    fn window_live_state(&self, row: &PersistedWindow) -> WindowLive {
        // A control row's session is its OWN command tenant, not the shared
        // terminal tenant -- resolve it through the control-tenant map. (`kind` is
        // still Terminal, so this must precede the kind match.)
        if row.control && row.tmux.is_none() {
            return self.control_window_live(&row.window_id);
        }
        match row.kind {
            WindowKind::Workspace => {
                self.workspace_window_live(row.workspace_path.as_deref(), &row.window_id)
            }
            WindowKind::Terminal => self.terminal_window_live(&row.window_id),
        }
    }

    /// The [`WindowLive`] for a devserver CONTROL window: its LOCAL
    /// command tenant (the connect script), looked up by the window_id → prefix
    /// map [`mint_control_window`](Self::mint_control_window) populated. Mirrors
    /// [`terminal_window_live`](Self::terminal_window_live) but per-control-tenant
    /// (each control window has its own tenant, vs the one shared terminal
    /// tenant). The default when the mapping or tenant is gone (e.g.
    /// mid-reap).
    fn control_window_live(&self, window_id: &str) -> WindowLive {
        let Some(prefix) = self
            .control_tenants
            .read()
            .ok()
            .and_then(|map| map.get(window_id).cloned())
        else {
            return WindowLive::default();
        };
        if let Ok(workspaces) = self.workspaces.read() {
            if let Some(runtime) = workspaces.get(&prefix) {
                return window_live_on(runtime, window_id);
            }
        }
        WindowLive::default()
    }

    /// The [`WindowLive`] for a terminal window: the library's shared
    /// terminal tenant, once mounted. Every terminal window attaches to the
    /// one tenant, so they all share its prefix+token; `connected` and the
    /// holders reflect this `window_id`'s live `/ws` presence. The default
    /// until the tenant is mounted -- boot ordering mounts it before the
    /// watcher reconciles persisted terminal windows, so they resolve and
    /// reopen on relaunch.
    fn terminal_window_live(&self, window_id: &str) -> WindowLive {
        let Some(prefix) = self.terminal_tenant_prefix.get() else {
            return WindowLive::default();
        };
        if let Ok(workspaces) = self.workspaces.read() {
            if let Some(runtime) = workspaces.get(prefix) {
                return window_live_on(runtime, window_id);
            }
        }
        WindowLive::default()
    }

    /// The [`WindowLive`] for a workspace window. A mounted
    /// workspace carries its live tenant's prefix and token plus the window's
    /// `/ws` presence; an off workspace carries its stable derived prefix with
    /// no token, since the client turns it on before attaching.
    fn workspace_window_live(&self, workspace_path: Option<&str>, window_id: &str) -> WindowLive {
        let Some(path) = workspace_path else {
            return WindowLive::default();
        };
        let path = Path::new(path);
        let target = stored_window_key(path);
        if let Ok(workspaces) = self.workspaces.read() {
            if let Some((_, runtime)) = window_path_runtimes(&workspaces, path).next() {
                return window_live_on(runtime, window_id);
            }
        }
        WindowLive {
            prefix: workspace_prefix_for(path, &target).unwrap_or_default(),
            ..WindowLive::default()
        }
    }

    /// Raw replay-ring PTY bytes for the terminal tenant mounted at
    /// `prefix` (empty when none is mounted there). Reaches into that
    /// tenant's terminal registry like [`tenant_has_window_sessions`](
    /// Self::tenant_has_window_sessions). Lets a desktop read a CONTROL
    /// TERMINAL's output to scrape a token a connect script printed, in the
    /// case where that output never reaches the desktop another way.
    pub fn terminal_tenant_scrollback(&self, prefix: &str) -> Vec<u8> {
        let Ok(prefix) = sanitize_prefix(prefix) else {
            return Vec::new();
        };
        let Ok(workspaces) = self.workspaces.read() else {
            return Vec::new();
        };
        workspaces
            .get(&prefix)
            .map(|runtime| runtime.artifacts.terminal_sessions.all_scrollback())
            .unwrap_or_default()
    }

    /// The exit state of the terminal tenant (mounted at `prefix`)'s connect
    /// script once its PTY has exited, or `None` while it runs / when no tenant
    /// is mounted there. Sibling to [`terminal_tenant_scrollback`](
    /// Self::terminal_tenant_scrollback): the desktop polls BOTH while scraping
    /// a control terminal -- a token in the scrollback means connected, a
    /// `Some(exit)` here means the script died, so the scrape can stop at once
    /// (instead of waiting out the full timeout) and a tab closed mid-connect
    /// can survey on a real failure instead of stranding an empty window.
    pub fn terminal_tenant_last_exit(&self, prefix: &str) -> Option<TerminalExit> {
        let prefix = sanitize_prefix(prefix).ok()?;
        let workspaces = self.workspaces.read().ok()?;
        workspaces
            .get(&prefix)
            .and_then(|runtime| runtime.artifacts.terminal_sessions.last_exit())
    }

    /// Close the workspace `root` names, returning a typed lifecycle
    /// outcome. The control-socket `Close` handler uses this to unmount a
    /// workspace by path without disturbing the rest of the host. Shared and
    /// command terminal tenants are excluded even when their PTY cwd matches
    /// the workspace root.
    ///
    /// The close goes by the key `workspace_key` answers, as a removal does:
    /// a path that a registry row stores names that row, as the launcher's
    /// off sends it, so a root pointed at another registered workspace's
    /// folder since it was mounted or registered, or at nothing, closes its
    /// own workspace and leaves the other one, while the root and the
    /// registry stay as they are from the key's computation to the end of
    /// the close. Any other path names the workspace whose canonical root it
    /// resolves to.
    ///
    /// On a successful unmount it also records the workspace OFF in the on/off
    /// overlay, so a devserver restart (which re-mounts from the overlay) does
    /// not bring a just-closed workspace back up. The launcher's in-memory view
    /// already reflects the unmount; this persists it.
    ///
    /// A close of a mounted workspace waits for the tenant tasks' grace,
    /// then without a bound for the tasks aborted at its end, then for the
    /// teardown hop's budget (`WORKSPACE_SHUTDOWN_RELEASE_TIMEOUT`) from its
    /// dispatch. When the workspace is still held then, it answers
    /// [`ChanError::WorkspaceAlreadyOpen`], as a removal does beside a holder
    /// that has not let go: the workspace is out of the host and its off is
    /// recorded, the hop runs on, and the row reads `workspace is still
    /// releasing; retry` until the hop returns. A close of the root while
    /// that teardown runs answers the same error, records nothing more and
    /// clears no row, and asks no filesystem when it is asked by the root
    /// the registry row stores.
    pub async fn close_workspace_for_root(
        &self,
        root: &Path,
        force: bool,
    ) -> Result<WorkspaceLifecycleOutcome, Error> {
        self.close_workspace_for_root_impl(root, force, true).await
    }

    /// Shutdown-flavored close: unmount the workspace at `root` WITHOUT recording
    /// it off in the on/off overlay. The desired-state overlay must survive
    /// teardown so the next boot restores the same on-set. No in-tree caller
    /// uses it outside the tests: the process-shutdown paths drain through
    /// [`shutdown_all`](Self::shutdown_all), which leaves the overlay alone for
    /// the same reason. Every other close is genuine user intent and records
    /// off through [`close_workspace_for_root`](Self::close_workspace_for_root).
    pub async fn close_workspace_for_root_preserving_overlay(
        &self,
        root: &Path,
        force: bool,
    ) -> Result<WorkspaceLifecycleOutcome, Error> {
        self.close_workspace_for_root_impl(root, force, false).await
    }

    /// Run filesystem work on the blocking pool and hand its value back. A
    /// workspace key is a filesystem lookup, and the registry reads and
    /// writes beside it touch the disk too; on a slow or cloud-synced root
    /// they must stall a pool thread, never the runtime worker every tenant
    /// shares, the way `Library::open_workspace` runs for a mount. A caller
    /// holds at most its root's lock across the hop, and the hop that
    /// computes the key choosing that lock runs before any lock is taken.
    /// A closure takes no host guard, except the removal's unregister, which
    /// after the registry call returns takes the overlay's locks, then the
    /// mount-state mutex, then the locks of its window purge (the window
    /// registry's, the tenant map's read lock and each tenant's session
    /// registry), each alone, so no hop adds an edge to the lock order.
    async fn off_runtime<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, Error> {
        #[cfg(test)]
        let probe = self.blocking_thread_probe.lock().unwrap().clone();
        tokio::task::spawn_blocking(move || {
            #[cfg(test)]
            if let Some(probe) = probe {
                let _ = probe.send(std::thread::current().id());
            }
            work()
        })
        .await
        .map_err(|error| {
            Error::from(std::io::Error::other(format!(
                "workspace host blocking task failed: {error}"
            )))
        })
    }

    /// The canonical key of `root`, the one its root lock, mount state and
    /// mounted runtime go by, resolved on the blocking pool.
    ///
    /// Resolving asks the root's filesystem. A caller that asks while a
    /// resolution of the same spelling is in flight waits on that one, so a
    /// root that hangs while its key is resolved holds one blocking thread
    /// for it however many callers ask, and every caller of it waits without
    /// holding a runtime worker. This bound covers key resolution; separate
    /// call permits admit the open, its root check, mounted revalidation, a
    /// close's or removal's registry lookup, registration and a removal's
    /// unregister.
    pub async fn root_key(&self, root: &Path) -> Result<PathBuf, Error> {
        #[cfg(test)]
        let probe = self.blocking_thread_probe.lock().unwrap().clone();
        self.root_keys
            .key(root, move |root| {
                #[cfg(test)]
                if let Some(probe) = probe {
                    let _ = probe.send(std::thread::current().id());
                }
                canonical_key(root)
            })
            .await
            .ok_or_else(|| {
                Error::from(std::io::Error::other(format!(
                    "workspace host blocking task failed: resolving {} ended without an answer",
                    root.display()
                )))
            })
    }

    /// Shared body for the close-by-root variants. `record_off` gates the off
    /// write to the on/off overlay: a user-intent close (`chan close`, the
    /// launcher off-toggle, the control-socket close) records off so a devserver
    /// restart does not bring the just-closed workspace back up; a shutdown close
    /// preserves the overlay so the next boot restores the same on-set.
    ///
    /// Takes the key `workspace_key` answers for `root`, which resolves the
    /// path on the blocking pool unless a runtime opened at a root a row
    /// stores gives it, then holds that key's lock in
    /// [`root_locks`](Self::root_locks) for the whole close, release budget
    /// included, so only callers of the same key wait on it. Before the key
    /// is asked, a root whose earlier close left a teardown running is
    /// refused by the path as given
    /// ([`still_releasing_as_given`](Self::still_releasing_as_given)).
    async fn close_workspace_for_root_impl(
        &self,
        root: &Path,
        force: bool,
        record_off: bool,
    ) -> Result<WorkspaceLifecycleOutcome, Error> {
        if self.still_releasing_as_given(root) {
            return Err(Error::Core(ChanError::WorkspaceAlreadyOpen));
        }
        let target = self.workspace_key(root).await?;
        let _root_lock = self.root_locks.lock(&target).await;
        self.close_workspace_for_root_locked(root, &target, force, record_off)
            .await
            .map(|(outcome, _stored)| outcome)
    }

    /// Close-by-root body while the lock keyed `target` is held. `target` is
    /// the key `workspace_key` answered for `root`, which the caller
    /// computed before taking the lock, resolving nothing on the runtime
    /// thread.
    ///
    /// An open of a root takes the lock keyed by the canonical key the root
    /// resolves to. That is `target`, so a close shares the lock with an
    /// open of the same root and never observes the gap after a mount
    /// starts but before its runtime enters `workspaces`, except for a root
    /// a registry row stores that resolves elsewhere than `target`: one
    /// pointed elsewhere since its runtime was opened, or pointed at another
    /// workspace's folder with no runtime opened at it. A close of such a
    /// root and an open of it do not wait on each other.
    /// `remove_workspace_for_root` also calls this body under the same
    /// guard, so its unregister can race an open of the root in those two
    /// states alone.
    ///
    /// A root no runtime holds reads a mount in flight and clears lifecycle rows other than `Closing` under every key its registry row goes by as well as `target`. A devserver marks a mount attempt under the root a row stores, so that key is included. A `Closing` row another close owns stays in place. A mounted root that the close takes down has its lifecycle cleared under the root its runtime was opened at as well as the runtime's key, for the same reason.
    ///
    /// A mounted root whose close is still held at its bound answers that close's error: keys whose teardown permits are held read the retry words, and no key reads `Closing`. A root with no runtime whose earlier close left a teardown running also answers that error, records no off and clears no row, leaving another close's `Closing` marks in place ([`answer_still_releasing`](Self::answer_still_releasing)): the look comes before the row's lookup can ask the root, and again under the row's own keys once the row is known.
    ///
    /// Also returns what the close learned of the workspace's registry row,
    /// for a removal to forget its overlay rows and clear its lifecycle by.
    /// A root no runtime holds
    /// whose lookup was not asked (see [`closing_row`](Self::closing_row))
    /// closes as a root no row goes by: it answers `NotFound` and records
    /// no off, since it cannot tell under which spelling the row's on-row
    /// is kept.
    async fn close_workspace_for_root_locked(
        &self,
        root: &Path,
        target: &Path,
        force: bool,
        record_off: bool,
    ) -> Result<(WorkspaceLifecycleOutcome, ClosingRow), Error> {
        let mounted = {
            let workspaces = self
                .workspaces
                .read()
                .map_err(|_| Error::Config("workspace host lock poisoned".into()))?;
            workspaces
                .values()
                .find(|runtime| runtime.holds_workspace && runtime.canonical_root == target)
                .map(|runtime| (runtime.handle.prefix.clone(), runtime.root.clone()))
        };
        match mounted {
            Some((prefix, stored)) => {
                let outcome = self
                    .close_workspace_impl(
                        &prefix,
                        force,
                        record_off.then_some(target),
                        CloseOf::Prefix,
                    )
                    .await?;
                if record_off && outcome.not_found() {
                    self.record_off_while_registered(target, &stored);
                }
                let row = ClosingRow::Found {
                    stored,
                    resolved: target.to_path_buf(),
                };
                // A completed close by prefix clears lifecycle marks under the runtime's key and the root it was opened at. A refused close changes nothing; one that found the runtime gone leaves its row to whoever took it down.
                if outcome.completed() {
                    self.clear_workspace_lifecycle_by_keys(&row.lifecycle_keys(target));
                }
                Ok((outcome, row))
            }
            None => {
                // A teardown of this root that runs past its close still
                // holds the workspace: the close before it recorded the
                // off, and this one answers as it did, records nothing and
                // clears no row. Looked for under the key and the path as
                // given before the row's lookup can ask the root, then
                // under the row's own keys.
                let given = chan_workspace::paths::lexical_normalize(
                    &chan_workspace::paths::strip_verbatim_prefix(root),
                );
                let mut looked = vec![target.to_path_buf()];
                if given != target {
                    looked.push(given);
                }
                if self.answer_still_releasing(&looked, None) {
                    return Err(Error::Core(ChanError::WorkspaceAlreadyOpen));
                }
                let row = self.closing_row(root, target).await?;
                let stored = row.stored();
                let registered = stored.is_some();
                let keys = row.lifecycle_keys(target);
                let row_keys: Vec<PathBuf> = keys
                    .iter()
                    .filter(|key| !looked.contains(key))
                    .cloned()
                    .collect();
                if self.answer_still_releasing(&row_keys, None) {
                    return Err(Error::Core(ChanError::WorkspaceAlreadyOpen));
                }
                let starting = {
                    let states = self.mount_state.lock().unwrap_or_else(|e| e.into_inner());
                    keys.iter()
                        .any(|key| matches!(states.get(key), Some(MountState::Starting)))
                };
                if let (true, Some(stored)) = (record_off, stored) {
                    #[cfg(test)]
                    if let Some(probe) = self.close_off_probe.lock().unwrap().clone() {
                        probe();
                    }
                    self.record_off_while_registered(target, stored);
                }
                self.clear_workspace_lifecycle_by_keys_except_closing(&keys);
                let outcome = if registered && starting {
                    WorkspaceLifecycleOutcome::Completed
                } else {
                    WorkspaceLifecycleOutcome::NotFound
                };
                Ok((outcome, row))
            }
        }
    }

    /// Run the step a test installed for `point`, holding no lock of the
    /// host, so the step may call the host.
    #[cfg(test)]
    fn at_removal_point(&self, point: RemovalPoint) {
        let probe = self.removal_point_probe.lock().unwrap().clone();
        if let Some(probe) = probe {
            probe(point);
        }
    }

    /// Record the workspace keyed `target`, whose registry row stores
    /// `stored`, off in the overlay, for a close by root that took no runtime
    /// down itself, and forget what was written when the registry no longer
    /// holds that row.
    ///
    /// Such a close learned of the row before it writes, and an unregister
    /// whose caller has left holds no root lock: it can drop the row and
    /// forget the workspace's overlay rows between the two, after which
    /// nothing would forget this off, and a devserver's start registers every
    /// overlay row the registry lacks. Whichever of the registry's drop and
    /// the read here comes first, a forget follows the write: this one when
    /// the row is gone, the unregister's own when the row is still there.
    fn record_off_while_registered(&self, target: &Path, stored: &Path) {
        let Some(overlay) = self.workspace_overlay() else {
            return;
        };
        let spellings = overlay_spellings(target, Some(stored));
        overlay.set_each(&spellings, false);
        let registered = self
            .library
            .list_workspaces()
            .iter()
            .any(|row| row.root_path == stored);
        if !registered {
            overlay.forget_each(&spellings);
        }
    }

    /// The registry row of `root`, whose canonical key is `target`, for a
    /// close or a removal of a root no runtime holds.
    ///
    /// A row goes by the root it stores and the canonical path it last
    /// resolved to ([`registry_row_keys`]); the first row one of whose keys
    /// is `target` or `root` as given, lexically normalized, is found without
    /// asking any filesystem. Only when none is does the root's filesystem
    /// say which row it is, on the blocking pool: a path no row goes by, or a
    /// root that resolves elsewhere than the root its row stores, asked by
    /// the path it resolves to now, which is what `chan close` and the
    /// desktop's handoff send, unless a registration of this process has
    /// resolved it since the registry was loaded.
    ///
    /// That lookup holds the root's lookup permit, taken without waiting.
    /// Every lookup runs under the root's lock, so a permit held beside that
    /// lock belongs to a lookup whose caller gave up, on a root that has not
    /// answered it; the root is then not asked again, and a root that stops
    /// answering holds one lookup thread however many of its callers give up.
    async fn closing_row(&self, root: &Path, target: &Path) -> Result<ClosingRow, Error> {
        let given = chan_workspace::paths::lexical_normalize(
            &chan_workspace::paths::strip_verbatim_prefix(root),
        );
        if let Some(row) = self.library.list_workspaces().into_iter().find(|row| {
            let keys = registry_row_keys(row);
            keys.contains(&target) || keys.contains(&given.as_path())
        }) {
            return Ok(ClosingRow::Found {
                resolved: row.cached_canonical_path().to_path_buf(),
                stored: row.root_path,
            });
        }
        let Some(permit) = self
            .root_calls
            .try_lock(&(target.to_path_buf(), RootCall::Lookup))
        else {
            return Ok(ClosingRow::Unasked);
        };
        let permit = permit.into_owned();
        let library = self.library.clone();
        let root = root.to_path_buf();
        #[cfg(test)]
        let probe = self.removal_hop_probe.lock().unwrap().clone();
        let stored = self
            .off_runtime(move || {
                let _permit = permit;
                #[cfg(test)]
                if let Some(probe) = probe {
                    probe(RemovalHop::Lookup);
                }
                registered_row_roots(&library, &root)
            })
            .await?;
        Ok(
            stored.map_or(ClosingRow::Absent, |(stored, resolved)| ClosingRow::Found {
                stored,
                resolved,
            }),
        )
    }

    /// The canonical key the workspace `root` names goes by. A path that a
    /// registry row stores, as given and lexically normalized, names that
    /// row. With a workspace runtime opened at that root, the key is that
    /// runtime's canonical root, read without asking any filesystem. With
    /// none, it is the path's canonical key ([`root_key`](Self::root_key)),
    /// unless another workspace goes by that key, and then the canonical
    /// path the row last resolved to. Any other path goes by its canonical
    /// key.
    async fn workspace_key(&self, root: &Path) -> Result<PathBuf, Error> {
        let given = chan_workspace::paths::lexical_normalize(
            &chan_workspace::paths::strip_verbatim_prefix(root),
        );
        let Some(row) = self
            .library
            .list_workspaces()
            .into_iter()
            .find(|row| row.root_path == given)
        else {
            return self.root_key(root).await;
        };
        let opened = {
            let workspaces = self
                .workspaces
                .read()
                .map_err(|_| Error::Config("workspace host lock poisoned".into()))?;
            workspaces
                .values()
                .find(|runtime| runtime.holds_workspace && runtime.root == row.root_path)
                .map(|runtime| runtime.canonical_root.clone())
        };
        if let Some(key) = opened {
            return Ok(key);
        }
        let key = self.root_key(root).await?;
        if self.goes_by_another_workspace(&key, &row.root_path)? {
            Ok(row.cached_canonical_path().to_path_buf())
        } else {
            Ok(key)
        }
    }

    /// Whether a workspace other than the one whose registry row stores
    /// `stored` goes by `key`: another row by a key it stores
    /// ([`registry_row_keys`]), or a workspace runtime opened at another
    /// root by its canonical root, which is the only key of a runtime whose
    /// own root resolves elsewhere since its row was loaded. Asks no
    /// filesystem.
    fn goes_by_another_workspace(&self, key: &Path, stored: &Path) -> Result<bool, Error> {
        if self
            .library
            .list_workspaces()
            .iter()
            .any(|row| row.root_path != stored && registry_row_keys(row).contains(&key))
        {
            return Ok(true);
        }
        let workspaces = self
            .workspaces
            .read()
            .map_err(|_| Error::Config("workspace host lock poisoned".into()))?;
        Ok(workspaces.values().any(|runtime| {
            runtime.holds_workspace && runtime.root != stored && runtime.canonical_root == key
        }))
    }

    /// Remove the workspace at `root`: unmount it if mounted, UNREGISTER it
    /// from the host library, then forget it from the on/off overlay and
    /// purge its window records. The
    /// over-the-control-socket equivalent of the launcher's `DELETE
    /// /api/library/workspaces/{id}` (`handle_remove_workspace`), so `chan close
    /// --remove` / `chan workspace forget` of a workspace this host serves removes
    /// it everywhere -- not just from the caller's local `config.toml`. Runs in
    /// the host process so the host's in-memory library + the persisted overlay
    /// stay consistent (a CLI-side `config.toml` edit alone would leave them
    /// stale, so the workspace lingers in the launcher and survives a restart).
    ///
    /// The removal names its registry row once, claims it in the same step
    /// and acts on that row to the end
    /// ([`prepare_workspace_removal`](Self::prepare_workspace_removal)): the
    /// runtime it detaches is the one mounted at the root the row stores,
    /// by the identity it was published with, and the unregister removes
    /// the claimed row by what the claim captured of it, resolving no path
    /// and looking no row up again. So a root that resolves elsewhere by
    /// then, onto another registered workspace's folder or nowhere, and a
    /// registration that lands while the removal runs, change neither which
    /// workspace is closed nor which row is wiped. The writer lock's holder
    /// is the key the removal goes by. A path no row goes by leaves nothing
    /// to unregister, and the removal answers `NotFound` once it has
    /// forgotten what the overlay and the window records keep under it.
    ///
    /// A path that a registry row stores names that row, as the launcher's
    /// delete and the devserver's forget send it. The removal acts under
    /// the paths its claim holds: the root its row stores, and its key, the
    /// path it was asked and the path the row last resolved to only where
    /// no other row goes by them. So a root pointed at another registered
    /// workspace's folder, whenever that was, removes its own workspace and
    /// leaves the other one's row, state, overlay rows, window records and
    /// mount as they were.
    ///
    /// While the claim stands, a registration, an open or a second removal
    /// that names the row or one of those paths answers
    /// [`ChanError::WorkspaceAlreadyOpen`] and changes nothing, and so does
    /// this removal when it meets another operation's hold: a removal that
    /// has not ended, or a mount of the row whose publication has not
    /// returned to its caller. It answers the same, with nothing changed,
    /// when the runtime it named is gone from its prefix or replaced by the
    /// time it detaches it, and when something is mounted at an unmounted
    /// row's address ([`PreparedWorkspaceRemoval::execute`]).
    ///
    /// Holds the root's lock in the host's `root_locks` from before its
    /// claim through the unregister, keyed by the key `workspace_key`
    /// answers, which a path that no row stores computes on the blocking
    /// pool first, so a mount of the same root cannot slip in between and a
    /// caller of another root never waits on this one. The
    /// shared stores it writes (the overlay, the window registry, the library
    /// registry) serialize their writes under locks of their own, which is
    /// what keeps removals of different roots safe beside each other.
    ///
    /// The overlay and the window records change only once the registry has
    /// answered that it removed the row or held none. An unregister refused
    /// because another process holds the root's writer lock
    /// ([`ChanError::WorkspaceLocked`]), or because this process still holds
    /// a handle of the root, leaves the overlay's rows, the off the close
    /// recorded among them, and the window records as they were, beside the
    /// registration it keeps. After the registry's answer the unregister's
    /// closure forgets the overlay rows, clears the root's lifecycle rows
    /// and purges the window records, reaching the host through the handle
    /// [`install_self`](Self::install_self) registered, so a caller that
    /// leaves during the unregister still ends with a finished removal.
    /// That closure keeps the registry-write permit and a share of the
    /// claim through its purge, so an open, registration or second removal
    /// of the root is refused, at once by the claim or within its release
    /// budget at the permit, until the purge has ended. A host with no
    /// such handle purges on the caller's side once the unregister has
    /// answered, and keeps the window records when that caller has left.
    ///
    /// The unregister holds the root's registry-write permit, which the
    /// removal waits for after its close, at most the open's release
    /// budget. A removal answers
    /// [`ChanError::WorkspaceAlreadyOpen`], as an open beside a holder that
    /// has not let go does, and writes `workspace is still releasing; retry`
    /// under the root's key, at four points, none of which unregisters.
    /// When its close could not ask the root which registry row it is,
    /// because an earlier lookup of that root has not returned, it has
    /// changed nothing but that lifecycle row. When it does not get the
    /// permit in time, its close has recorded the off and taken the
    /// workspace down if it was mounted. When the unregister meets a handle
    /// of the root this process still holds, the same stands and nothing
    /// more: the overlay keeps its rows and the window records stay. When
    /// its close took the
    /// workspace down and found it still held at the close's bound, or an
    /// earlier close's teardown of the root still runs, the off is recorded,
    /// by this removal's close or by that earlier one, and nothing is
    /// forgotten, purged or unregistered; there the words stand under the
    /// keys the workspace went by until that teardown returns.
    ///
    /// The unregister forgets the overlay rows once the registry has
    /// answered it, whether or not it found a row, so an off recorded before
    /// that forget, by this removal's close, by a removal refused at its
    /// permit or by another close, does not outlive the registry's row: a
    /// devserver's start registers every overlay row the registry lacks.
    pub async fn remove_workspace_for_root(
        &self,
        root: &Path,
        force: bool,
    ) -> Result<WorkspaceLifecycleOutcome, Error> {
        self.remove_workspace_for_root_with(root, force, UnsavedText::Refuse)
            .await
    }

    /// [`remove_workspace_for_root`](Self::remove_workspace_for_root), with
    /// `unsaved` deciding the workspace's editor recovery records, text that
    /// may be in no file, which the unregister wipes.
    ///
    /// With [`UnsavedText::Refuse`] a recovery store that holds a record, or
    /// a part of it that cannot be read, or drafts that hold text, refuse
    /// the removal with [`ChanError::UnsavedRecoveryText`], and the removal
    /// looks twice. A mounted workspace's removal looks once its hold has
    /// written every record and flushed every session, before it lets the
    /// workspace go: refused there, the workspace stays mounted, registered
    /// and on, its writer lock held, its editors thawed. A CLI one release
    /// behind that hears a refusal goes on to unregister the workspace and
    /// delete its metadata directory itself once that lock is free, and
    /// stops while it is held. The unregister's wipe looks again under the
    /// row's writer lock, after the close, so a record the close wrote for
    /// text it could not write is seen: refused there, the workspace stays
    /// registered, closed and recorded off, with its records, which its next
    /// open loads. [`UnsavedText::Discard`] wipes them with the rest, for a
    /// person who accepts losing that text.
    pub async fn remove_workspace_for_root_with(
        &self,
        root: &Path,
        force: bool,
        unsaved: UnsavedText,
    ) -> Result<WorkspaceLifecycleOutcome, Error> {
        match self.prepare_workspace_removal(root).await? {
            WorkspaceAdmission::Admitted(mut prepared) => prepared.execute(force, unsaved).await,
            WorkspaceAdmission::Conflict => Err(Error::Core(ChanError::WorkspaceAlreadyOpen)),
        }
    }

    /// Name what a removal of `root` acts on, and claim it, having changed
    /// nothing: the first half of
    /// [`remove_workspace_for_root`](Self::remove_workspace_for_root), for a
    /// caller with a record of its own to settle beside the removal, which
    /// needs to know that the removal will act before it writes that record,
    /// and how far it went when it fails
    /// ([`PreparedWorkspaceRemoval::progress`]).
    ///
    /// The removal takes the root's lock, keyed as `workspace_key` answers,
    /// and then names its registry row and claims it in one step of the
    /// library ([`Library::claim_row`](chan_workspace::Library::claim_row)):
    /// the row that stores the path as given; else the row a workspace
    /// mounted at the key was opened at; else the first row that goes by the
    /// key or the path. Only when none does is the root's filesystem asked
    /// which row it is, as a close by root asks it, and a path no row goes
    /// by is claimed as unregistered. The claim stands to the end of the
    /// unregister, so no registration or open of the row, and no
    /// registration at a path the removal acts under, lands in between.
    ///
    /// The removal acts under the paths its claim holds and no others
    /// ([`WorkspaceClaim::keys`](chan_workspace::library::WorkspaceClaim::keys)):
    /// the root its row stores, always, and of the key, the path as given,
    /// the path the row last resolved to and its runtime's keys, each one
    /// that no other row goes by. A path another row goes by is that row's,
    /// and nothing kept under it is touched.
    ///
    /// The runtime it will detach is the workspace mounted at the root its
    /// row stores, kept by the identity that mount was published with.
    ///
    /// `Conflict` means another operation holds the row or one of those
    /// paths, as a mount being published does: nothing of the workspace was
    /// changed, no lifecycle row was written, and the caller has nothing of
    /// its own to settle.
    ///
    /// One hold is told apart from the rest: an earlier removal whose
    /// unregister has been dispatched and has not ended, its caller gone.
    /// That removal took the workspace out of the host and recorded its
    /// off before its unregister began, and it stays in the host's list of
    /// outstanding unregisters until that unregister is about to let its
    /// claim go ([`PreparedWorkspaceRemoval::execute`]). A removal that meets its
    /// claim and finds it listed under the root's key or the path as given
    /// answers [`ChanError::WorkspaceAlreadyOpen`], the error a removal
    /// refused after its own close answers, and writes nothing. The retry
    /// words that removal leaves on the root's row are for a reader of the
    /// row and are not asked here.
    pub async fn prepare_workspace_removal(
        &self,
        root: &Path,
    ) -> Result<WorkspaceAdmission<PreparedWorkspaceRemoval<'_>>, Error> {
        if self.still_releasing_as_given(root) {
            return Err(Error::Core(ChanError::WorkspaceAlreadyOpen));
        }
        let target = self.workspace_key(root).await?;
        #[cfg(test)]
        self.at_removal_point(RemovalPoint::KeyResolved);
        let root_lock = self.root_locks.lock(&target).await;
        let given = chan_workspace::paths::lexical_normalize(
            &chan_workspace::paths::strip_verbatim_prefix(root),
        );
        let mut asked = vec![target.clone()];
        if given != target {
            asked.push(given.clone());
        }
        // Read before the claim, which runs no code of this host under the
        // registry's lock, and checked again once the row is known.
        let opened_at = {
            let workspaces = self
                .workspaces
                .read()
                .map_err(|_| Error::Config("workspace host lock poisoned".into()))?;
            workspaces
                .values()
                .find(|runtime| runtime.holds_workspace && runtime.canonical_root == target)
                .map(|runtime| runtime.root.clone())
        };
        let named = self.library.claim_row(RowSelection {
            given: &given,
            opened_at: opened_at.as_deref(),
            keys: &asked,
        });
        let claim = match named {
            WorkspaceAdmission::Conflict => return self.refused_by_a_hold(&asked),
            WorkspaceAdmission::Admitted(Some(claim)) => claim,
            WorkspaceAdmission::Admitted(None) => {
                match self.claim_asked_row(root, &target, &asked).await? {
                    WorkspaceAdmission::Conflict => return self.refused_by_a_hold(&asked),
                    WorkspaceAdmission::Admitted(claim) => claim,
                }
            }
        };
        let selected = match claim.row() {
            Some(row) => {
                let workspaces = self
                    .workspaces
                    .read()
                    .map_err(|_| Error::Config("workspace host lock poisoned".into()))?;
                workspaces
                    .values()
                    .find(|runtime| runtime.holds_workspace && runtime.root == row.root_path)
                    .map(|runtime| {
                        (
                            SelectedRuntime {
                                prefix: runtime.handle.prefix.clone(),
                                identity: Arc::clone(&runtime.mount_identity),
                            },
                            runtime.keys(),
                        )
                    })
            }
            None => None,
        };
        let selected = match selected {
            Some((selected, runtime_keys)) => {
                if let WorkspaceAdmission::Conflict = claim.extend(&runtime_keys) {
                    return self.refused_by_a_hold(&asked);
                }
                Some(selected)
            }
            // A teardown of this root that runs past its close still holds
            // the workspace: the close before it recorded the off, and
            // this removal answers as it did, records nothing and clears
            // no row.
            None if self.answer_still_releasing(&claim.keys(), None) => {
                return Err(Error::Core(ChanError::WorkspaceAlreadyOpen));
            }
            None => None,
        };
        #[cfg(test)]
        self.at_removal_point(RemovalPoint::Selected);
        Ok(WorkspaceAdmission::Admitted(PreparedWorkspaceRemoval {
            host: self,
            asked: given,
            target,
            claim,
            selected,
            progress: RemovalProgress::Untouched,
            _root_lock: root_lock,
        }))
    }

    /// What a removal answers when another operation holds its row or one
    /// of its paths. Where an earlier removal's unregister is outstanding
    /// under one of `keys`, the root's key and the path as given, that is
    /// the error. Any other hold is a conflict that changed nothing. It
    /// writes no row.
    ///
    /// It reads the list of outstanding unregisters and not the root's
    /// lifecycle row: the retry words on that row outlive an unregister
    /// that failed after its caller left, and can stand under a key the
    /// workspace no longer goes by.
    fn refused_by_a_hold(
        &self,
        keys: &[PathBuf],
    ) -> Result<WorkspaceAdmission<PreparedWorkspaceRemoval<'_>>, Error> {
        let unregistering = {
            let outstanding = self
                .unregisters_outstanding
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            keys.iter().any(|key| outstanding.contains(key))
        };
        if unregistering {
            return Err(Error::Core(ChanError::WorkspaceAlreadyOpen));
        }
        Ok(WorkspaceAdmission::Conflict)
    }

    /// Claim what a removal acts on when no row goes by the keys it can
    /// name without asking the root: the row the root's filesystem says it
    /// is, asked as a close by root asks it
    /// ([`closing_row`](Self::closing_row)), or, with none, the paths
    /// themselves, as unregistered.
    ///
    /// A teardown that runs past its close under one of `asked` answers
    /// before the root is asked. A lookup of the root whose caller gave up
    /// and that has not returned leaves the row unknown: the removal does
    /// nothing, writes the retry state under the key and answers as an open
    /// beside a holder that has not let go does, since it cannot tell under
    /// which spelling the row's on-row is kept.
    async fn claim_asked_row(
        &self,
        root: &Path,
        target: &Path,
        asked: &[PathBuf],
    ) -> Result<WorkspaceAdmission<WorkspaceClaim>, Error> {
        if self.answer_still_releasing(asked, None) {
            return Err(Error::Core(ChanError::WorkspaceAlreadyOpen));
        }
        let stored = match self.closing_row(root, target).await? {
            ClosingRow::Unasked => {
                self.mark_mount_error_by_key(target, WORKSPACE_STILL_RELEASING.into());
                return Err(Error::Core(ChanError::WorkspaceAlreadyOpen));
            }
            ClosingRow::Found { stored, .. } => Some(stored),
            ClosingRow::Absent => None,
        };
        if let Some(stored) = stored {
            let named = self.library.claim_row(RowSelection {
                given: &stored,
                opened_at: None,
                keys: asked,
            });
            match named {
                WorkspaceAdmission::Conflict => return Ok(WorkspaceAdmission::Conflict),
                WorkspaceAdmission::Admitted(Some(claim)) => {
                    return Ok(WorkspaceAdmission::Admitted(claim))
                }
                // The row left the registry since the root named it.
                WorkspaceAdmission::Admitted(None) => {}
            }
        }
        Ok(self.library.claim_unregistered(asked))
    }

    /// Close the workspace mounted at `prefix`.
    ///
    /// Returns [`WorkspaceLifecycleOutcome::NotFound`] when no workspace is
    /// mounted there. With `force == false`, refuses before teardown when the
    /// tenant owns live terminal sessions. Closing sends the shared shutdown
    /// signal before dropping the runtime, so active WebSockets and terminal
    /// sessions get a clean exit path.
    ///
    /// A workspace tenant's teardown is awaited for the tenant tasks' grace,
    /// then without a bound for the tasks aborted at its end, and then for
    /// the hop's budget from its dispatch. The teardown permits and `Closing`
    /// marks are taken under each key the runtime goes by at detachment. A
    /// workspace still held then answers
    /// [`ChanError::WorkspaceAlreadyOpen`] with the
    /// prefix unmounted and the row reading `workspace is still releasing;
    /// retry` (see [`close_workspace_for_root`](Self::close_workspace_for_root)).
    /// A caller that holds the workspace's key and no path asks
    /// [`answer_root_still_releasing`](Self::answer_root_still_releasing) at its
    /// next close of the prefix, which finds nothing mounted there.
    ///
    /// This does not call the terminal registry's `close_all` directly: the
    /// per-tenant prune task closes it during the joined shutdown. A
    /// terminal-only tenant whose PTY must receive its kill before that joined
    /// task runs -- a control terminal running a connect script -- should be
    /// closed with [`close_terminal_tenant`](Self::close_terminal_tenant).
    pub async fn close_workspace(
        &self,
        prefix: &str,
        force: bool,
    ) -> Result<WorkspaceLifecycleOutcome, Error> {
        self.close_workspace_impl(prefix, force, None, CloseOf::Prefix)
            .await
    }

    /// Close the mount returned by an open only while it is still that mount
    /// and no idempotent open has found and marked it for hand-on. The mark can
    /// remain when that open is cancelled or later refuses the hand-back; this
    /// close then answers `NotFound` and leaves the mount.
    ///
    /// It answers `NotFound` for an absent, replaced or marked mount. `force`
    /// has the same live-terminal meaning as `close_workspace`; this method
    /// takes no root lock and writes no overlay row. Use it for a workspace
    /// mount, not a terminal-only tenant, whose PTY needs the pre-teardown kill
    /// sent by `close_terminal_tenant`.
    pub async fn close_workspace_mount(
        &self,
        hosted: &HostedWorkspace,
        force: bool,
    ) -> Result<WorkspaceLifecycleOutcome, Error> {
        self.close_workspace_impl(&hosted.prefix, force, None, CloseOf::Mount(hosted))
            .await
    }

    /// A turn-off holds the mounted workspace's editors as a removal does
    /// before it closes anything: text that reached neither its file nor its
    /// record refuses it with every session open, whatever `force` says,
    /// since `force` closes over live terminals alone; the hold keeps the
    /// editors frozen through the close. A tenant with no workspace has no
    /// editors to hold.
    ///
    /// The close detaches only the mount whose editors it held. One that
    /// another close took down while this one held, and that an open has
    /// replaced at the prefix since, answers `NotFound`, as a mount that is
    /// gone does, and the new mount is left alone: its editors were never
    /// looked at.
    async fn close_workspace_impl(
        &self,
        prefix: &str,
        force: bool,
        off_path: Option<&Path>,
        of: CloseOf<'_>,
    ) -> Result<WorkspaceLifecycleOutcome, Error> {
        let (_editors, held) = match self.hold_editors(prefix, of, force, true).await? {
            HeldEditors::Held { hold, identity } => (hold, identity),
            HeldEditors::NotFound => return Ok(WorkspaceLifecycleOutcome::NotFound),
            HeldEditors::Refused { active_terminals } => {
                return Ok(WorkspaceLifecycleOutcome::Refused { active_terminals });
            }
        };
        match self.detach_runtime(prefix, force, of, &held)? {
            Detached::NotFound => Ok(WorkspaceLifecycleOutcome::NotFound),
            Detached::Refused { active_terminals } => {
                Ok(WorkspaceLifecycleOutcome::Refused { active_terminals })
            }
            Detached::Taken(runtime) => self.close_detached(*runtime, off_path).await,
        }
    }

    /// A close's one section of the tenant map: find the mount `of` names
    /// at `prefix`, which must be the mount whose editors the close held,
    /// published with `held`, refuse over its live terminals without
    /// `force`, mark it closing and take it out of the map. Mark and detach
    /// share the map's write lock so that only the close that takes this
    /// runtime owns its marks. Nothing is changed for a mount that is not
    /// found, not the one held, or refused. `held` keeps its allocation
    /// alive, so a newer mount cannot reuse its address while it is
    /// compared.
    fn detach_runtime(
        &self,
        prefix: &str,
        force: bool,
        of: CloseOf<'_>,
        held: &Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<Detached, Error> {
        let prefix = sanitize_prefix(prefix).map_err(Error::Config)?;
        let mut workspaces = self
            .workspaces
            .write()
            .map_err(|_| Error::Config("workspace host lock poisoned".into()))?;
        let Some(runtime) = workspaces
            .get(&prefix)
            .filter(|runtime| of.names(runtime) && Arc::ptr_eq(&runtime.mount_identity, held))
        else {
            return Ok(Detached::NotFound);
        };
        let active_terminals = runtime.artifacts.terminal_sessions.roster().len();
        if active_terminals > 0 && !force {
            return Ok(Detached::Refused { active_terminals });
        }
        // The runtime supplies both stored keys for every mount-state edit
        // of its close, so a close never canonicalizes on the runtime
        // thread.
        if runtime.holds_workspace {
            self.mark_mount_closing_by_keys(&runtime.keys());
        }
        let runtime = workspaces
            .remove(&prefix)
            .expect("runtime held by map lock");
        #[cfg(any(test, feature = "test-util"))]
        if let Some(probe) = self.close_mark_detach_probe.lock().unwrap().take() {
            probe();
        }
        Ok(Detached::Taken(Box::new(runtime)))
    }

    /// Finish the close of a runtime [`detach_runtime`](Self::detach_runtime)
    /// took out of the map: record the off under `off_path` and the root the
    /// runtime was opened at, tear the tenant down within the close's bound,
    /// and settle the marks the detach made. The tenant's stop is a close,
    /// so its editor pages hear that their live editing ended.
    async fn close_detached(
        &self,
        runtime: HostedWorkspaceRuntime,
        off_path: Option<&Path>,
    ) -> Result<WorkspaceLifecycleOutcome, Error> {
        runtime.artifacts.tasks.stop().close();
        let keys = runtime.keys();
        let holds_workspace = runtime.holds_workspace;
        let mut closing = WorkspaceCloseGuard {
            host: self,
            keys,
            armed: holds_workspace,
        };
        if holds_workspace {
            self.notify_window_change();
        }
        // Detaching commits the close. Persist user intent before teardown can
        // yield so cancellation cannot restore this workspace on the next boot.
        if let Some(path) = off_path {
            if let Some(overlay) = self.workspace_overlay() {
                overlay.set_each(&overlay_spellings(path, Some(&runtime.root)), false);
            }
        }
        // Turning a workspace OFF (unmount) PRESERVES its persisted window records
        // so turning it back ON restores the same windows/panes/tabs (the PTYs
        // restart). The records are merely filtered out of the LIVE feed while the
        // workspace is off (see `window_in_live_feed`); only FORGET purges them.
        // Tear down explicitly (rather than leaving it to Drop) so tenant
        // tasks finish while the workspace cell is live, then the cell clears
        // and the per-workspace flock is verified released.
        if !holds_workspace {
            runtime.shutdown().await;
            self.notify_window_change();
            return Ok(WorkspaceLifecycleOutcome::Completed);
        }
        let keys = runtime.keys();
        let hold = self.teardown_hold(&keys);
        let holds_permit = hold.is_some();
        let released = runtime
            .teardown(Some(self.shutdown_release_budget()), hold)
            .await;
        if !released {
            if self.answer_still_releasing(&keys, Some(&keys)) {
                // The held permit keeps its retry row until its teardown
                // returns. This close's guard clears its own Closing marks
                // under keys whose permits are free.
                return Err(Error::Core(ChanError::WorkspaceAlreadyOpen));
            }
            if !holds_permit {
                // No teardown holds a permit that would end the retry
                // state, so the guard settles the row as for a caller that
                // left.
                return Err(Error::Core(ChanError::WorkspaceAlreadyOpen));
            }
            // This close's own hop returned as the bound passed, which it
            // does only once the workspace is let go.
        }
        // The close owns these marks until its teardown returns. No feed push
        // here: the notification below covers all of them at once.
        self.clear_mount_closing_by_keys(&keys);
        self.notify_window_change();
        closing.armed = false;
        Ok(WorkspaceLifecycleOutcome::Completed)
    }

    /// Close the terminal-only tenant mounted at `prefix`, reaping its PTYs.
    ///
    /// Returns `Ok(false)` when nothing is mounted there. chan-desktop calls
    /// this on Disconnect AND Forget of a scripted devserver: destroying the
    /// webview window alone leaves the control terminal's connect script
    /// RUNNING on the host, because the tenant (mounted via
    /// [`open_terminal_session_with_command`](Self::open_terminal_session_with_command))
    /// outlives the window that drove it.
    ///
    /// This explicitly `close_all`s the tenant's terminal registry so every
    /// PTY child is sent its `Kill` synchronously -- the script process is
    /// gone by the time this returns -- rather than leaning on the per-tenant
    /// prune task to later observe the shutdown signal. The shared shutdown
    /// signal then stops the accept loops and background tasks before the
    /// runtime drops. The flock-release tail mirrors
    /// [`close_workspace`](Self::close_workspace) so pointing this at a
    /// workspace tenant by mistake still tears it down race-free; a terminal
    /// tenant has no workspace cell, so that wait is skipped.
    pub async fn close_terminal_tenant(&self, prefix: &str) -> Result<bool, Error> {
        let prefix = sanitize_prefix(prefix).map_err(Error::Config)?;
        let runtime = {
            let mut workspaces = self
                .workspaces
                .write()
                .map_err(|_| Error::Config("workspace host lock poisoned".into()))?;
            workspaces.remove(&prefix)
        };
        let Some(runtime) = runtime else {
            return Ok(false);
        };
        // Reap every PTY now: an explicit Disconnect/Forget must stop the
        // connect script's process at once, not whenever the prune task next
        // wakes on the shutdown signal. `close_all` drains the session map
        // and Kills each child; it is idempotent, so the shutdown-driven
        // prune that follows is a no-op.
        runtime
            .artifacts
            .terminal_sessions
            .close_all(CloseReason::Shutdown);
        runtime.shutdown().await;
        self.notify_window_change();
        Ok(true)
    }

    /// Feed a freshly built tenant the host's aggregate change signal and fd
    /// parker. Presence transitions (a window's first socket connecting / last
    /// one dropping) shift its `connected` flag, and a leader change (election,
    /// reaper promotion, handover) shifts the watch feed's per-tenant leaders
    /// map, both with no registry change, so the watch must hear them. fd
    /// parking spans every tenant's registry (workspace panes park exactly like
    /// standalone terminals).
    fn wire_tenant_signals(&self, artifacts: &TenantArtifacts) {
        artifacts
            .window_presence
            .install_change_notify(self.library_change_notify.clone());
        artifacts
            .session_registry
            .install_change_notify(self.library_change_notify.clone());
        #[cfg(target_os = "linux")]
        if let Some(parker) = self.terminal_fd_parker.get() {
            artifacts
                .terminal_sessions
                .install_fd_parker(parker.clone());
        }
    }

    /// Drain every mounted tenant for normal process shutdown without changing
    /// the persisted workspace overlay, and close the host to publication.
    /// This is the last sweep of a host's life: it never reopens.
    ///
    /// A mount still running when the map is drained, from any entry point,
    /// finds publication closed under the lock it publishes under, shuts its
    /// runtime down the way a runtime that loses a publication race does, and
    /// returns an error that says the host is shutting down.
    pub async fn shutdown_all(&self) -> Result<(), Error> {
        self.drain_tenants(true).await
    }

    /// [`shutdown_all`](Self::shutdown_all) that leaves publication open, for
    /// a shutdown that lets work it already accepted publish before its last
    /// sweep: the devserver drains the registrations it accepted beside this
    /// sweep, and its `shutdown_all` then takes whatever they published.
    pub async fn shutdown_mounted(&self) -> Result<(), Error> {
        self.drain_tenants(false).await
    }

    /// Take every runtime out of the map and shut them down together, closing
    /// publication under the same write guard when `close_publication` is set.
    ///
    /// Every runtime starts its shutdown before this method awaits any one of
    /// them, so a stuck tenant cannot multiply the per-tenant grace by the
    /// number of workspace, shared-terminal, or control-terminal tenants; a
    /// task that outlives its abort still holds the drain until it ends,
    /// since the join after the abort has no bound.
    ///
    /// A drain is the process's exit, so its tenants' stops stay exits: their
    /// editor pages dial again once the process is back. Once every tenant
    /// is down, the drain waits at most [`EDITOR_PAGES_EXIT_BOUND`] for their
    /// editor sockets to finish telling their pages what became of their
    /// text, so the process does not end before they have spoken.
    async fn drain_tenants(&self, close_publication: bool) -> Result<(), Error> {
        let runtimes: Vec<HostedWorkspaceRuntime> = {
            let mut workspaces = self
                .workspaces
                .write()
                .map_err(|_| Error::Config("workspace host lock poisoned".into()))?;
            if close_publication {
                self.publication_closed
                    .store(true, std::sync::atomic::Ordering::Release);
            }
            workspaces.drain().map(|(_, runtime)| runtime).collect()
        };
        let stops: Vec<Arc<TenantStop>> = runtimes
            .iter()
            .map(|runtime| Arc::clone(runtime.artifacts.tasks.stop()))
            .collect();
        let budget = self.shutdown_release_budget();
        let mut shutdowns = tokio::task::JoinSet::new();
        for runtime in runtimes {
            shutdowns.spawn(runtime.shutdown_with_budget(budget));
        }
        while let Some(result) = shutdowns.join_next().await {
            if let Err(error) = result {
                if !error.is_cancelled() {
                    tracing::error!(%error, "hosted tenant shutdown panicked");
                }
            }
        }
        let deadline = tokio::time::Instant::now() + EDITOR_PAGES_EXIT_BOUND;
        for stop in &stops {
            if !stop.pages_told_by(deadline).await {
                tracing::warn!(
                    "an editor socket had not finished telling its page at the exit's bound"
                );
                break;
            }
        }
        self.notify_window_change();
        Ok(())
    }

    /// How long a teardown's task is awaited from its dispatch
    /// (`WORKSPACE_SHUTDOWN_RELEASE_TIMEOUT`).
    fn shutdown_release_budget(&self) -> Duration {
        #[cfg(any(test, feature = "test-util"))]
        if let Some(budget) = *self
            .shutdown_release_budget
            .lock()
            .unwrap_or_else(|error| error.into_inner())
        {
            return budget;
        }
        WORKSPACE_SHUTDOWN_RELEASE_TIMEOUT
    }

    /// How long a close waits for each of its blocking hops that may ask
    /// the workspace's filesystem (`REMOVAL_HOP_TIMEOUT`).
    fn removal_hop_budget(&self) -> Duration {
        REMOVAL_HOP_TIMEOUT
    }

    /// The hold a removal or a turn-off keeps on the editors of the mount
    /// `of` names at `prefix`, before it closes it
    /// ([`WorkspaceCellHandle::hold_editors`]), awaited within the close's
    /// hop budget, beside the identity of that mount.
    /// Without `force`, live terminals are looked at first and refuse the
    /// close with nothing frozen. With `refuse`, the text the hold found in
    /// neither its file nor its record is [`Error::UnwrittenText`], with
    /// nothing closed and the editors thawed; without it, which only a
    /// removal that discards that text asks, the close goes ahead over it,
    /// holding the editors through its close. A mount gone from its prefix
    /// is [`HeldEditors::NotFound`]. While another hold of the tenant is in
    /// flight the close answers [`Error::EditorsStillWriting`] at once, with
    /// nothing frozen. A hold that does not answer within the budget, as on
    /// a root that stopped answering or behind another operation that holds
    /// the workspace's cell (a reset, an import), is
    /// [`Error::EditorsStillWriting`] too, with nothing closed: a hold that
    /// waited for the cell gives its share of the freeze back when its own
    /// wait ends, and one whose writes wait keeps the editors frozen until
    /// they end and lets go of its own share only then. No thread of the
    /// blocking pool waits for any of it.
    async fn hold_editors(
        &self,
        prefix: &str,
        of: CloseOf<'_>,
        force: bool,
        refuse: bool,
    ) -> Result<HeldEditors, Error> {
        let prefix = sanitize_prefix(prefix).map_err(Error::Config)?;
        let (pending, identity) = {
            let workspaces = self
                .workspaces
                .read()
                .map_err(|_| Error::Config("workspace host lock poisoned".into()))?;
            let Some(runtime) = workspaces.get(&prefix).filter(|runtime| of.names(runtime)) else {
                return Ok(HeldEditors::NotFound);
            };
            let active_terminals = runtime.artifacts.terminal_sessions.roster().len();
            if active_terminals > 0 && !force {
                return Ok(HeldEditors::Refused { active_terminals });
            }
            let identity = Arc::clone(&runtime.mount_identity);
            if !runtime.holds_workspace {
                return Ok(HeldEditors::Held {
                    hold: Box::new(()),
                    identity,
                });
            }
            let Some(hold) = runtime.artifacts.cell.hold_editors() else {
                return Err(Error::EditorsStillWriting);
            };
            (hold, identity)
        };
        // A task of its own: a hold whose writes outlast the budget still
        // ends, and lets go of its freeze and its claim then.
        let held = tokio::time::timeout(self.removal_hop_budget(), tokio::spawn(pending)).await;
        match held {
            Err(_) => Err(Error::EditorsStillWriting),
            Ok(Err(error)) => Err(Error::from(std::io::Error::other(format!(
                "the hold on the editors failed: {error}"
            )))),
            Ok(Ok(Err(error))) => Err(error),
            Ok(Ok(Ok((_hold, paths)))) if refuse && !paths.is_empty() => {
                Err(Error::UnwrittenText { paths })
            }
            Ok(Ok(Ok((hold, paths)))) => {
                if !paths.is_empty() {
                    tracing::warn!(
                        ?paths,
                        "a removal that discards unsaved text goes ahead over text that \
                         reached neither its file nor its record"
                    );
                }
                Ok(HeldEditors::Held { hold, identity })
            }
        }
    }

    /// Run `probe` once, at the next close's detach of a runtime, under the
    /// tenant map's write lock and before the close tears the runtime down,
    /// for a test that looks at what a close still holds there. It must not
    /// take the tenant map's lock.
    #[cfg(any(test, feature = "test-util"))]
    pub fn test_on_next_detach(&self, probe: impl FnOnce() + Send + 'static) {
        *self
            .close_mark_detach_probe
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(Box::new(probe));
    }

    /// Set the time a teardown's blocking hop is awaited, for a test that
    /// holds a teardown past it. Dispatched teardowns keep their captured
    /// budget, so restoring the production budget affects only later ones.
    #[cfg(any(test, feature = "test-util"))]
    pub fn test_set_shutdown_release_budget(&self, budget: Duration) {
        *self
            .shutdown_release_budget
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(budget);
    }

    /// How often a close's teardown hop looks, past its budget, for its
    /// workspace to be let go (`WORKSPACE_LATE_RELEASE_POLL_INTERVAL`).
    fn late_release_poll(&self) -> Duration {
        #[cfg(any(test, feature = "test-util"))]
        if let Some(poll) = self.late_release_poll.get() {
            return *poll;
        }
        WORKSPACE_LATE_RELEASE_POLL_INTERVAL
    }

    /// Space those looks out, for a test that orders a call of its own
    /// between two of them. Set once, before the first teardown.
    #[cfg(any(test, feature = "test-util"))]
    pub fn test_set_late_release_poll(&self, poll: Duration) {
        self.late_release_poll
            .set(poll)
            .expect("the late release poll is set once");
    }

    /// The teardown permits of a workspace runtime a close has taken out of
    /// the map, one under each of `keys`, the keys the runtime went by, with
    /// what its hop needs to end the retry state when it returns.
    ///
    /// `None` when a permit is held under one of them: an earlier teardown
    /// of the root has not returned. An open waits for such a teardown
    /// under the keys it can name before it mounts, so that is a runtime
    /// mounted by a path whose row's keys its open could not name. Its
    /// close runs its hop with no permit, to the deadline.
    fn teardown_hold(&self, keys: &[PathBuf]) -> Option<TeardownHold> {
        // Every take of and look at a teardown permit runs under this
        // mutex, so a look's momentary hold is seen by nobody.
        let _states = self.mount_state.lock().unwrap_or_else(|e| e.into_inner());
        let mut permits = Vec::with_capacity(keys.len());
        for key in keys {
            let permit = self
                .root_calls
                .try_lock(&(key.clone(), RootCall::Teardown))?;
            permits.push(permit.into_owned());
        }
        Some(TeardownHold {
            keys: keys.to_vec(),
            permits,
            mount_state: Arc::clone(&self.mount_state),
            changed: Arc::clone(&self.library_change_notify),
            late_poll: self.late_release_poll(),
            #[cfg(test)]
            before_look: std::sync::Mutex::new(self.late_release_probe.lock().unwrap().take()),
        })
    }

    /// Whether a close's teardown of a root one of `keys` names runs past
    /// its close, answered from the teardown permits and touching no
    /// filesystem; where one does, the row under that key is left reading
    /// `workspace is still releasing; retry`.
    ///
    /// A teardown runs past its close once the close has answered that the
    /// workspace is still releasing, or once the close's caller has left. A
    /// row that reads `Closing` is a close that still awaits its teardown,
    /// which is waited for and not answered around; `own_closing` holds
    /// every key whose `Closing` mark belongs to this caller.
    ///
    /// The words are written only while the permit is held, under the mutex
    /// its holder lets it go under, so the teardown's return removes them.
    /// A row that reads `Starting` or `Unavailable` is left as it is.
    fn answer_still_releasing(&self, keys: &[PathBuf], own_closing: Option<&[PathBuf]>) -> bool {
        let mut held = false;
        let mut wrote = false;
        {
            let mut states = self.mount_state.lock().unwrap_or_else(|e| e.into_inner());
            for key in keys {
                let closing = matches!(states.get(key), Some(MountState::Closing));
                if closing && !own_closing.is_some_and(|owned| owned.contains(key)) {
                    continue;
                }
                let free = self
                    .root_calls
                    .try_lock(&(key.clone(), RootCall::Teardown))
                    .is_some();
                if free {
                    continue;
                }
                held = true;
                match states.get(key) {
                    Some(MountState::Starting | MountState::Unavailable(_)) => {}
                    Some(MountState::Error(reason)) if reason == WORKSPACE_STILL_RELEASING => {}
                    _ => {
                        states.insert(
                            key.clone(),
                            MountState::Error(WORKSPACE_STILL_RELEASING.into()),
                        );
                        wrote = true;
                    }
                }
            }
        }
        if wrote {
            self.notify_window_change();
        }
        held
    }

    /// Whether a close's teardown of the workspace that went by `key`, its
    /// canonical root or the root it was opened at, runs past its close:
    /// for a caller that holds such a key and no path to close by, as a
    /// devserver record does. Answered from the root's teardown permit,
    /// touching no filesystem. The answer writes the retry state under
    /// `key` while the teardown permit is held, so the row reads `workspace
    /// is still releasing; retry` until that teardown returns.
    pub fn answer_root_still_releasing(&self, key: &Path) -> bool {
        self.answer_still_releasing(&[key.to_path_buf()], None)
    }

    /// The refusal a close or a removal by root answers before it asks any
    /// filesystem for the root's key: `root` as given, lexically normalized,
    /// names no mounted workspace, and a close's teardown runs past its
    /// close under it. A retry of an off is asked by the root a registry
    /// row stores, the root the runtime was opened at, so it is answered
    /// here on a root that stopped answering.
    fn still_releasing_as_given(&self, root: &Path) -> bool {
        let given = chan_workspace::paths::lexical_normalize(
            &chan_workspace::paths::strip_verbatim_prefix(root),
        );
        !self.is_canonical_root_mounted(&given) && self.answer_still_releasing(&[given], None)
    }

    /// Whether a close's teardown holds its permit under one of `keys`,
    /// whether or not its close still awaits it.
    fn teardown_running(&self, keys: &[PathBuf]) -> bool {
        let _states = self.mount_state.lock().unwrap_or_else(|e| e.into_inner());
        keys.iter().any(|key| {
            self.root_calls
                .try_lock(&(key.clone(), RootCall::Teardown))
                .is_none()
        })
    }

    /// Wait until no close's teardown of the workspace an open of `root`
    /// reads still runs, under the keys the open waits for registry writes
    /// under: its canonical key and the keys of its registry row.
    ///
    /// A teardown's hop holds its permit until its workspace is let go, and
    /// tells the feed when it returns. The open takes no permit: it looks,
    /// registered for that notification first, and waits for it. So a mount
    /// starts its filesystem open only once an earlier teardown of its root
    /// has returned, and never takes the writer lock between two looks of
    /// that teardown's hop, which would read the mount's lock as its own
    /// workspace still held.
    async fn teardowns_returned(&self, root: &Path, key: &Path) {
        let mut keys = vec![key.to_path_buf()];
        keys.extend(self.open_row_keys(root, key));
        loop {
            let returned = self.library_change_notify.notified();
            tokio::pin!(returned);
            returned.as_mut().enable();
            if !self.teardown_running(&keys) {
                return;
            }
            #[cfg(test)]
            if let Some(probe) = self.teardown_wait_probe.lock().unwrap().take() {
                probe();
            }
            returned.await;
        }
    }

    /// Whether [`shutdown_all`](Self::shutdown_all) has closed the host to
    /// publication. Its callers read it under the `workspaces` lock, where
    /// the flag is set, so a publication lands before the drain or not at all.
    fn publication_is_closed(&self) -> bool {
        self.publication_closed
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Cancel any in-flight reindex on every mounted tenant.
    ///
    /// On shutdown the devserver calls this so each tenant's blocking reindex
    /// drops its `Arc<Workspace>` at the next per-file cancel check, releasing
    /// the per-workspace flock promptly instead of waiting for the rebuild to
    /// run to completion. Mirrors the single-tenant `indexer.cancel()` in
    /// `WorkspaceCellHandle::clear`. Read-only over the map and best-effort per
    /// tenant: a poisoned cell or a terminal tenant (no workspace cell) is
    /// skipped, and so is a cell that a storage reset or a metadata import
    /// holds, which is not waited for: the drain that follows cancels that
    /// tenant's reindex at its cell's clear.
    pub fn cancel_all_reindex(&self) {
        let Ok(workspaces) = self.workspaces.read() else {
            return;
        };
        for runtime in workspaces.values() {
            runtime.artifacts.cell.cancel_reindex();
        }
    }

    /// Whether a tenant is mounted at `prefix` now, answered from the
    /// tenant map alone.
    pub fn is_prefix_mounted(&self, prefix: &str) -> bool {
        let Ok(prefix) = sanitize_prefix(prefix) else {
            return false;
        };
        self.workspaces
            .read()
            .is_ok_and(|workspaces| workspaces.contains_key(&prefix))
    }

    /// Snapshot the mounted prefixes.
    pub fn mounted_prefixes(&self) -> Result<Vec<String>, Error> {
        let workspaces = self
            .workspaces
            .read()
            .map_err(|_| Error::Config("workspace host lock poisoned".into()))?;
        let mut prefixes: Vec<String> = workspaces.keys().cloned().collect();
        prefixes.sort();
        Ok(prefixes)
    }

    /// Build a dynamic router for all mounted workspaces.
    ///
    /// The returned router consults the host map on every request, so
    /// later `open_*` and `close_workspace` calls are visible without
    /// rebuilding the outer axum app.
    ///
    /// The router also keeps the installed root fallback in the host: the
    /// host lets the fallback go when its last router, and the last request
    /// one of them is serving, is dropped.
    pub fn router(self: Arc<Self>) -> Router {
        let state = HostDispatch {
            _lease: self.lease_root_fallback(),
            host: self,
        };
        Router::new().fallback(host_dispatch).with_state(state)
    }

    /// Return the live `Arc<Workspace>` for a mounted workspace whose root
    /// matches `root`, or `None` when no workspace runtime has a live cell
    /// at that path. Terminal tenants are excluded before reading a cell.
    ///
    /// Desktop feature toggles need the SAME handle the runtime
    /// holds: a second `Library::open_workspace` for a mounted path
    /// returns `WorkspaceAlreadyOpen` because `Workspace::open` keeps a
    /// lifetime flock. Comparison is by canonical form so a
    /// symlinked or non-normalized caller path still matches the
    /// canonical root the runtime stored at mount time. Lock
    /// poisoning, a drained workspace cell and a cell that a storage reset
    /// or a metadata import holds all read as "not live" (mirrors
    /// `AppState::try_workspace`), without waiting for the cell; the caller
    /// then falls back to a transient open against the registry.
    pub fn live_workspace(&self, root: &Path) -> Option<Arc<Workspace>> {
        self.live_workspace_by_key(&canonical_key(root))
    }

    /// [`live_workspace`](Self::live_workspace) for a caller that holds the
    /// root's canonical key; touches no filesystem.
    fn live_workspace_by_key(&self, key: &Path) -> Option<Arc<Workspace>> {
        let workspaces = self.workspaces.read().ok()?;
        let runtime = workspaces.values().find(|runtime| runtime.found_by(key))?;
        runtime.artifacts.cell.workspace()
    }

    /// True iff a workspace runtime matching `root` has a live workspace cell,
    /// under any prefix. Resolves the caller's root before looking it up, and
    /// excludes terminal tenants even when their PTY cwd matches that root.
    /// A cell that a storage reset or a metadata import holds reads as not
    /// live; [`is_workspace_mounted_by_key`](Self::is_workspace_mounted_by_key)
    /// answers from the stored keys and reads no cell.
    pub fn is_root_mounted(&self, root: &Path) -> bool {
        self.live_workspace(root).is_some()
    }

    /// Whether a workspace runtime goes by `key`, its canonical or opened-at
    /// root. Terminal tenants are excluded. Unlike
    /// [`is_root_mounted`](Self::is_root_mounted), this reads only the stored
    /// keys, without resolving a path or reading the workspace cell, so a
    /// published workspace runtime counts even while its cell is empty.
    pub fn is_canonical_root_mounted(&self, key: &Path) -> bool {
        self.hosted_for_key(key, false).ok().flatten().is_some()
    }

    /// Whether a workspace is mounted, for a caller holding a key the host
    /// stores, such as a registry row's root: true iff a workspace tenant
    /// goes by `key`, its canonical root or the root it was opened at.
    /// Answered from those stored keys, touching no filesystem and reading
    /// no workspace cell, as
    /// [`is_canonical_root_mounted`](Self::is_canonical_root_mounted) is: a
    /// workspace runtime reads mounted while a storage reset or a metadata
    /// import holds its cell, and when a reopen that failed left the cell
    /// empty, since its prefix serves either way. Only a tenant built to
    /// hold a workspace counts, so the shared terminal tenant, which goes by
    /// the home directory, never reads as a workspace registered there
    /// being mounted.
    pub fn is_workspace_mounted_by_key(&self, key: &Path) -> bool {
        self.is_canonical_root_mounted(key)
    }

    /// The canonical root of the workspace runtime `key` names (by its canonical
    /// root or by the root it was opened at), the key the host keys that mount's
    /// lifecycle row by; `None` when no workspace runtime goes by `key`.
    pub fn mounted_canonical_root(&self, key: &Path) -> Option<PathBuf> {
        let workspaces = self.workspaces.read().ok()?;
        workspaces
            .values()
            .find(|runtime| runtime.found_by(key))
            .map(|runtime| runtime.canonical_root.clone())
    }

    /// The root the workspace runtime `key` names was opened at, the registry
    /// row's stored root, which is the path the launcher lists that workspace by;
    /// `None` when no workspace runtime goes by `key`.
    pub fn mounted_root(&self, key: &Path) -> Option<PathBuf> {
        let workspaces = self.workspaces.read().ok()?;
        workspaces
            .values()
            .find(|runtime| runtime.found_by(key))
            .map(|runtime| runtime.root.clone())
    }

    /// The prefix string this canonical root is CURRENTLY mounted at (the
    /// `workspaces` map key), regardless of which scheme mounted it (slug vs
    /// `workspace-<hash>`), or `None` when it is not mounted. The launcher's
    /// off/remove path targets this so it closes the REAL tenant on the desktop,
    /// not the slug prefix the desktop never mounted at.
    pub fn mounted_prefix_for_root(&self, root: &Path) -> Option<String> {
        let target = canonical_key(root);
        let workspaces = self.workspaces.read().ok()?;
        workspaces
            .iter()
            .find(|(_, runtime)| runtime.holds_workspace && runtime.canonical_root == target)
            .map(|(prefix, _)| prefix.clone())
    }

    /// The launcher row's live `(status, error)` for a workspace root. `running`
    /// when mounted unless a teardown state is active; else the transient
    /// overlay's `starting`/`error`; else what the writer lock probe
    /// established: `locked` for a foreign holder, `unknown` with the reason
    /// when the probe could establish nothing, `stopped` when nothing holds
    /// it. The launcher drives its spinner and toggle-disable off this, not an
    /// optimistic timer.
    pub fn workspace_status(&self, root: &Path) -> (WorkspaceStatus, Option<String>) {
        let key = canonical_key(root);
        self.workspace_status_by_key(&key, || self.foreign_holder(root, &key))
    }

    /// [`workspace_status`](Self::workspace_status) for a registry row, by
    /// the canonical root and the metadata key the row stores, so a listing
    /// resolves no workspace root, a root another process holds included: the
    /// probe behind a `locked` status compares the holder's lock record with
    /// the stored root as it is (`chan_workspace::lock::probe_foreign_holder`).
    pub fn registered_workspace_status(
        &self,
        row: &chan_workspace::KnownWorkspace,
    ) -> (WorkspaceStatus, Option<String>) {
        self.workspace_status_by_key(&row.root_path, || {
            let paths = self.library.workspace_paths_for_row(row);
            chan_workspace::lock::probe_foreign_holder(&paths.lock, &row.root_path)
        })
    }

    /// [`workspace_status`](Self::workspace_status) for a caller that holds
    /// the root's canonical key, such as a devserver record: the registry row
    /// is found by the keys it stores, resolving no root, and its status is
    /// then asked as [`registered_workspace_status`](
    /// Self::registered_workspace_status) asks it, writer-lock probe
    /// included.
    pub fn canonical_root_status(&self, key: &Path) -> (WorkspaceStatus, Option<String>) {
        let row = self
            .library
            .list_workspaces()
            .into_iter()
            .find(|row| registry_row_keys(row).contains(&key));
        match row {
            Some(row) => self.registered_workspace_status(&row),
            None => self.workspace_status_by_key(key, || ForeignHolder::Absent),
        }
    }

    fn workspace_status_by_key(
        &self,
        key: &Path,
        foreign_holder: impl FnOnce() -> ForeignHolder,
    ) -> (WorkspaceStatus, Option<String>) {
        // The host keys a mount's lifecycle row by its runtime's canonical
        // root, which a caller holding a relinked root's stored path does
        // not have; the runtime found by that path supplies it.
        let runtime_key = self.mounted_canonical_root(key);
        let state = {
            let states = self.mount_state.lock().unwrap_or_else(|e| e.into_inner());
            runtime_key
                .as_deref()
                .and_then(|runtime_key| states.get(runtime_key))
                .or_else(|| states.get(key))
                .cloned()
        };
        match state {
            Some(MountState::Closing) => return (WorkspaceStatus::Closing, None),
            Some(MountState::Removing) => return (WorkspaceStatus::Removing, None),
            _ => {}
        }
        if runtime_key.is_some() {
            // A mounted tenant whose filesystem is unreachable is NOT running.
            // Reporting `running` over a dead mount is what let a workspace sit
            // green in the launcher while every read returned a transport
            // error, so the degraded state wins here.
            return match state {
                Some(MountState::Unavailable(reason)) => {
                    (WorkspaceStatus::Unavailable, Some(reason))
                }
                _ => (WorkspaceStatus::Running, None),
            };
        }
        match state {
            Some(MountState::Starting) => (WorkspaceStatus::Starting, None),
            Some(MountState::Unavailable(reason)) => (WorkspaceStatus::Unavailable, Some(reason)),
            Some(MountState::Error(reason)) => (WorkspaceStatus::Error, Some(reason)),
            Some(MountState::Closing) | Some(MountState::Removing) => {
                (WorkspaceStatus::Stopped, None)
            }
            None => match foreign_holder() {
                ForeignHolder::Present => (WorkspaceStatus::Locked, None),
                ForeignHolder::Unknown { reason } => (WorkspaceStatus::Unknown, Some(reason)),
                ForeignHolder::Absent => (WorkspaceStatus::Stopped, None),
            },
        }
    }

    /// What the writer lock says about a holder other than this process,
    /// for `root` and the canonical `key` its caller resolved it to. A root
    /// with no sidecar path has no lock to probe, which is the same as
    /// nothing holding it.
    fn foreign_holder(&self, root: &Path, key: &Path) -> ForeignHolder {
        match self.library.workspace_paths_for(root) {
            Some(paths) => chan_workspace::lock::probe_foreign_holder(&paths.lock, key),
            None => ForeignHolder::Absent,
        }
    }

    /// Drop a workspace root's transient lifecycle overlay and fire the watch
    /// feed when something changed. The launcher's turn-OFF calls this so a row
    /// left `starting` or `error` settles to `stopped` even when nothing was
    /// mounted to close (a failed mount is not in the `workspaces` map, so
    /// `close_workspace` is a no-op for it).
    pub fn clear_workspace_lifecycle(&self, root: &Path) {
        self.clear_workspace_lifecycle_by_key(&canonical_key(root));
    }

    /// Clear a lifecycle row by its canonical key without filesystem access. Leave a `Closing` row in place for a close awaiting teardown; that close or its guard removes the mark when it ends if it remains.
    pub fn clear_canonical_root_lifecycle(&self, key: &Path) {
        self.clear_workspace_lifecycle_by_keys_except_closing(&[key.to_path_buf()]);
    }

    /// [`clear_workspace_lifecycle_by_key`](Self::clear_workspace_lifecycle_by_key)
    /// for every key one workspace's lifecycle row can be under, firing the
    /// watch feed once.
    fn clear_workspace_lifecycle_by_keys(&self, keys: &[PathBuf]) {
        let mut had = false;
        {
            let mut states = self.mount_state.lock().unwrap_or_else(|e| e.into_inner());
            for key in keys {
                had |= states.remove(key).is_some();
            }
        }
        if had {
            self.notify_window_change();
        }
    }

    /// Clear settled lifecycle rows without erasing a mark owned by a close
    /// that is still awaiting its teardown.
    fn clear_workspace_lifecycle_by_keys_except_closing(&self, keys: &[PathBuf]) {
        let mut had = false;
        {
            let mut states = self.mount_state.lock().unwrap_or_else(|e| e.into_inner());
            for key in keys {
                if !matches!(states.get(key), Some(MountState::Closing)) {
                    had |= states.remove(key).is_some();
                }
            }
        }
        if had {
            self.notify_window_change();
        }
    }

    /// [`clear_workspace_lifecycle`](Self::clear_workspace_lifecycle) for a
    /// caller that already holds the canonical key.
    fn clear_workspace_lifecycle_by_key(&self, key: &Path) {
        let had = self
            .mount_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(key)
            .is_some();
        if had {
            self.notify_window_change();
        }
    }

    /// Publish `starting` before an owner spawns a mount future.
    ///
    /// The devserver uses this pre-spawn edge so persistence and serving status
    /// cannot observe a desired-on row as stopped during background restore.
    pub fn mark_workspace_starting(&self, root: &Path) {
        self.mark_mount_starting(root);
    }

    /// [`mark_workspace_starting`](Self::mark_workspace_starting) for a
    /// caller that already holds the root's canonical key; touches no
    /// filesystem.
    pub fn mark_canonical_root_starting(&self, key: &Path) {
        self.mark_mount_starting_by_key(key);
    }

    /// Publish a terminal mount failure supplied by an external lifecycle
    /// owner, such as the devserver's bounded-attempt timeout.
    pub fn mark_workspace_failed(&self, root: &Path, reason: String) {
        self.mark_mount_error(root, reason);
    }

    /// [`mark_workspace_failed`](Self::mark_workspace_failed) for a caller
    /// that already holds the root's canonical key; touches no filesystem.
    pub fn mark_canonical_root_failed(&self, key: &Path, reason: String) {
        self.mark_mount_error_by_key(key, reason);
    }

    /// Mark a workspace root's mount as in flight (`starting`) and fire the
    /// watch feed so the launcher spins the row before the (possibly slow)
    /// tenant build completes. No-op when the root is already mounted (`running`
    /// wins), so a retry of an already-served workspace never spuriously flips
    /// it to `starting`. Overwrites a prior `error` -- a fresh attempt clears it.
    fn mark_mount_starting(&self, root: &Path) {
        self.mark_mount_starting_by_key(&canonical_key(root));
    }

    fn mark_mount_starting_by_key(&self, key: &Path) {
        if self.is_canonical_root_mounted(key) {
            return;
        }
        self.mount_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.to_path_buf(), MountState::Starting);
        self.notify_window_change();
    }

    fn mark_mount_closing_by_keys(&self, keys: &[PathBuf]) {
        let mut states = self.mount_state.lock().unwrap_or_else(|e| e.into_inner());
        for key in keys {
            states.insert(key.clone(), MountState::Closing);
        }
    }

    fn clear_mount_closing_by_keys(&self, keys: &[PathBuf]) {
        let mut states = self.mount_state.lock().unwrap_or_else(|e| e.into_inner());
        for key in keys {
            if matches!(states.get(key), Some(MountState::Closing)) {
                states.remove(key);
            }
        }
    }

    fn mark_mount_removing_by_key(&self, key: &Path) {
        self.mount_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.to_path_buf(), MountState::Removing);
        self.notify_window_change();
    }

    /// Record a failed mount or removal, or a root still releasing after an
    /// interrupted operation. Notify the watch feed so the launcher clears the
    /// spinner and surfaces the reason.
    fn mark_mount_error(&self, root: &Path, reason: String) {
        self.mark_mount_error_by_key(&canonical_key(root), reason);
    }

    fn mark_mount_error_by_key(&self, key: &Path, reason: String) {
        self.mount_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.to_path_buf(), MountState::Error(reason));
        self.notify_window_change();
    }

    /// Probe every mounted workspace's root and reconcile the degraded
    /// overlay, adopting a remount in place where one happened.
    ///
    /// This exists because a mounted tenant has no other way to learn that its
    /// filesystem went away: nothing in the request path runs when the user is
    /// idle, so a dead mount stayed `running` until someone tried to read
    /// through it. Worse, a capability handle does not survive a remount --
    /// the fd is bound to the mount's kernel connection, so a repaired mount
    /// left the workspace permanently broken with no way back except a
    /// devserver restart. `revalidate_root` swaps the handle in place, which is
    /// the only recovery available while this process still holds the writer
    /// lock for that root.
    ///
    /// Every mounted root is checked at once, each on a thread of its own,
    /// and the tick waits at most two seconds (`ROOT_HEALTH_PROBE_BUDGET`)
    /// for the answers, so one root whose filesystem hangs delays no other
    /// root's row. A check that has not answered keeps its thread, and the
    /// workspace it holds, until the root answers; the next tick waits on
    /// that check again rather than starting another beside it. A check still
    /// running when a second tick's budget runs out marks its root
    /// unavailable as not answering. A check's answer is folded in whenever
    /// it lands: by the tick waiting on it, or, when it answers after every
    /// tick that joined it has returned, by the checking thread itself, so a
    /// root that is only slow clears as soon as a check answers healthy.
    ///
    /// A root whose cell a storage reset or a metadata import holds is
    /// skipped by that tick, without waiting for the cell: the routing map's
    /// read guard is held while the mounted roots are collected.
    ///
    /// Returns the number of roots whose handle a tick refreshed. Blocking:
    /// the caller runs it off the async runtime.
    pub fn probe_mounted_roots(self: &Arc<Self>) -> usize {
        let mounted: Vec<(PathBuf, PathBuf, Arc<Workspace>)> = {
            let Ok(workspaces) = self.workspaces.read() else {
                return 0;
            };
            workspaces
                .values()
                .filter_map(|runtime| {
                    let workspace = runtime.artifacts.cell.workspace()?;
                    Some((
                        runtime.root.clone(),
                        runtime.canonical_root.clone(),
                        workspace,
                    ))
                })
                .collect()
        };
        let checks: Vec<(PathBuf, PathBuf, Arc<RootProbe>)> = mounted
            .into_iter()
            .filter_map(|(root, key, workspace)| {
                let check = self.start_root_probe(&root, &key, workspace)?;
                Some((root, key, check))
            })
            .collect();
        let deadline = Instant::now() + ROOT_HEALTH_PROBE_BUDGET;
        let mut refreshed = 0;
        for (root, key, check) in checks {
            let outcome = match check.wait_until(deadline) {
                RootProbeWait::Answered(outcome) => outcome,
                // One missed budget can be a root that is only slow, so it
                // keeps what the last answered check published. A check that
                // runs through the next tick's budget too belongs to a root
                // that has stopped answering, and its row stops reading
                // running until a check answers healthy.
                RootProbeWait::Overdue { missed } if missed >= ROOT_HEALTH_MISSED_TICKS => {
                    Err(ChanError::RootUnavailable {
                        path: root.clone(),
                        reason: ROOT_NOT_ANSWERING.to_string(),
                    })
                }
                RootProbeWait::Overdue { .. } | RootProbeWait::Taken => continue,
            };
            if self
                .reconcile_root_health(&root, &key, outcome)
                .is_ok_and(|remounted| remounted)
            {
                refreshed += 1;
            }
        }
        refreshed
    }

    /// The health check in flight for the root keyed `key`, or a new one
    /// revalidating `workspace` on a thread of its own; `None` when no
    /// thread can be started. `root` is the root the runtime was opened at,
    /// which the checking thread names when it folds in a late answer.
    fn start_root_probe(
        self: &Arc<Self>,
        root: &Path,
        key: &Path,
        workspace: Arc<Workspace>,
    ) -> Option<Arc<RootProbe>> {
        let mut checks = self.root_probes.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(check) = checks.get(key) {
            return Some(Arc::clone(check));
        }
        let check = Arc::new(RootProbe::default());
        let running = Arc::clone(&check);
        let entries = Arc::clone(&self.root_probes);
        let host = Arc::downgrade(self);
        let root = root.to_path_buf();
        let owned = key.to_path_buf();
        // The map's mutex is held across the spawn, so the thread cannot
        // finish and look for its entry before the entry is inserted.
        let spawned = std::thread::Builder::new()
            .name("chan-root-health".into())
            .spawn(move || {
                let outcome = workspace.revalidate_root();
                drop(workspace);
                {
                    let mut checks = entries.lock().unwrap_or_else(|e| e.into_inner());
                    if checks
                        .get(&owned)
                        .is_some_and(|check| Arc::ptr_eq(check, &running))
                    {
                        checks.remove(&owned);
                    }
                }
                if let Some(outcome) = running.answer(outcome) {
                    if let Some(host) = host.upgrade() {
                        let _ = host.reconcile_root_health(&root, &owned, outcome);
                    }
                }
            });
        match spawned {
            Ok(_) => {
                checks.insert(key.to_path_buf(), Arc::clone(&check));
                Some(check)
            }
            Err(error) => {
                tracing::warn!(
                    root = %key.display(),
                    %error,
                    "could not start a workspace root health check",
                );
                None
            }
        }
    }

    /// Fold one root's [`Workspace::revalidate_root`] outcome into the degraded
    /// overlay and hand the outcome back unchanged.
    ///
    /// Shared by the health probe and by the mount path's pre-check so both
    /// publish the same `mount_state` for the same condition; the probe also
    /// folds in a check that has run through two ticks' budgets, as a
    /// [`ChanError::RootUnavailable`] that says the root is not answering. A
    /// reachable root clears the overlay; every failure over a root that is
    /// still mounted records [`MountState::Unavailable`] with the reason the
    /// launcher row shows, so a tenant whose root is unreachable, gone,
    /// replaced or not answering stops reporting `running` everywhere at
    /// once. Nothing here tears a tenant down: a mount goes away only through
    /// the host's close paths.
    ///
    /// The terminal conditions share the recoverable one's state because the
    /// same evidence clears both. On unix that evidence is identity:
    /// `RootedFs::revalidate` keeps a root only when its inode matches the one
    /// the capability handle was opened against, so the overlay clears when
    /// that very directory is back at the path and never for a newly created
    /// one. The non-unix arm asks only whether the retained handle still
    /// answers, so a directory swapped in at the same path is not a condition
    /// it can report.
    fn reconcile_root_health(
        &self,
        root: &Path,
        key: &Path,
        outcome: Result<bool, ChanError>,
    ) -> Result<bool, ChanError> {
        let published = match self
            .mount_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
        {
            Some(MountState::Unavailable(reason)) => Some(reason.clone()),
            _ => None,
        };
        match &outcome {
            Ok(remounted) => {
                if published.is_some() {
                    self.mount_state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(key);
                    tracing::info!(
                        root = %root.display(),
                        remounted,
                        "workspace root is reachable again",
                    );
                    self.notify_window_change();
                }
            }
            // A close that landed while this root was being stat-ed has
            // already dropped the tenant and clears the overlay itself, so do
            // not republish a degraded row for an unmounted workspace.
            Err(_) if !self.is_canonical_root_mounted(key) => {}
            Err(error) => {
                let reason = degraded_root_reason(error);
                if published.as_deref() != Some(reason.as_str()) {
                    tracing::warn!(
                        root = %root.display(),
                        %error,
                        "workspace root is not usable; marking the row degraded",
                    );
                    self.mount_state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(key.to_path_buf(), MountState::Unavailable(reason));
                    self.notify_window_change();
                }
            }
        }
        #[cfg(test)]
        if let Some(reconciled) = self.root_health_reconciled.lock().unwrap().as_ref() {
            let _ = reconciled.send(());
        }
        outcome
    }

    /// Drop a workspace root's transient lifecycle state (it settled to running,
    /// or was torn down). No feed push: the settling transition already fired
    /// one (mount success in `open_workspace`, close in `close_workspace`).
    fn clear_mount_state_by_key(&self, key: &Path) {
        self.mount_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(key);
    }

    /// Clear successful mounts and foreign-lock contention; publish failures
    /// for the launcher to display and retry. By the mount's canonical key,
    /// so settling asks no filesystem even when the root stopped answering
    /// during the mount.
    fn settle_mount<T>(&self, key: &Path, result: &Result<T, Error>) {
        match result {
            Ok(_) => self.clear_mount_state_by_key(key),
            Err(Error::Core(ChanError::WorkspaceAlreadyOpen)) => self.settle_interrupted_mount(key),
            Err(Error::Core(ChanError::WorkspaceLocked)) => {
                self.clear_workspace_lifecycle_by_key(key)
            }
            Err(e) => self.mark_mount_error_by_key(key, e.to_string()),
        }
    }

    fn settle_interrupted_mount(&self, key: &Path) {
        if self.is_canonical_root_mounted(key) {
            self.clear_workspace_lifecycle_by_key(key);
        } else {
            // A cancelled blocking open can keep its writer handle until the
            // operation returns, so cancellation leaves an explicit retry state.
            self.mark_mount_error_by_key(key, WORKSPACE_STILL_RELEASING.into());
        }
    }

    fn router_for_path(&self, path: &str) -> Result<Option<Router>, Error> {
        let workspaces = self
            .workspaces
            .read()
            .map_err(|_| Error::Config("workspace host lock poisoned".into()))?;
        Ok(workspaces
            .iter()
            .filter(|(prefix, _)| path_matches_prefix(path, prefix))
            .max_by_key(|(prefix, _)| prefix.len())
            .map(|(_, runtime)| runtime.router()))
    }

    /// The prefix of the tenant mounted in this host that owns `path`: the
    /// longest mounted prefix the path falls under, the one the router
    /// dispatches it to. `None` when no mounted tenant owns it.
    ///
    /// Devserver startup uses this narrow query to keep its root management
    /// surface responsive while it refuses, tenant by tenant, the ones whose
    /// inherited terminal sessions have not been restored.
    pub fn owns_mounted_tenant_path(&self, path: &str) -> Result<Option<String>, Error> {
        let workspaces = self
            .workspaces
            .read()
            .map_err(|_| Error::Config("workspace host lock poisoned".into()))?;
        Ok(workspaces
            .keys()
            .filter(|prefix| path_matches_prefix(path, prefix))
            .max_by_key(|prefix| prefix.len())
            .cloned())
    }

    /// If `path` is exactly a mounted tenant prefix `/{prefix}` or its trailing-
    /// slash form `/{prefix}/`, return the bare prefix. `host_dispatch` uses it
    /// to canonicalize the tenant root (axum's nest 404s the exact `/{prefix}/`).
    /// The empty (root) prefix is excluded -- it serves at `/`, no slash dance.
    fn exact_tenant_root(&self, path: &str) -> Option<String> {
        let bare = path.strip_suffix('/').unwrap_or(path);
        if bare.is_empty() {
            return None;
        }
        let workspaces = self.workspaces.read().ok()?;
        workspaces.contains_key(bare).then(|| bare.to_string())
    }

    /// Resolve the tenant owning `req`'s path and forward to it; 404 when none
    /// does. The shared tail of `host_dispatch`, called pre- and post-rewrite.
    async fn dispatch_to(&self, req: Request<Body>) -> Response {
        let Some(router) = (match self.router_for_path(req.uri().path()) {
            Ok(router) => router,
            Err(e) => return dispatch_refusal(StatusCode::INTERNAL_SERVER_ERROR, &e),
        }) else {
            // No tenant prefix owns this path. Serve the library root fallback
            // (the launcher SPA + `/api/library/*`) when one is installed;
            // otherwise return 404.
            if let Some(fallback) = self.root_fallback() {
                return match fallback.oneshot(req).await {
                    Ok(response) => response,
                    Err(e) => match e {},
                };
            }
            return StatusCode::NOT_FOUND.into_response();
        };
        match router.oneshot(req).await {
            Ok(response) => response,
            Err(e) => match e {},
        }
    }
}

fn terminal_window_exited(
    windows: &WindowRegistry,
    window_id: &str,
    session: &str,
    generation: u64,
    source: crate::terminal_sessions::WindowExit,
) -> bool {
    windows.defer_terminal_exit(
        window_id,
        crate::windows::NativeTerminalExit {
            session: session.to_owned(),
            generation,
        },
    ) || (source == crate::terminal_sessions::WindowExit::Detached
        && windows.remove_terminal(window_id))
}

/// A refusal the dispatch answers itself, in the envelope every refusal of
/// the serving layer has: a JSON object whose `error` is a sentence a client
/// may show. The serving crate depends on this one, so its builder of that
/// envelope is out of reach here.
fn dispatch_refusal(status: StatusCode, error: &Error) -> Response {
    (
        status,
        axum::Json(serde_json::json!({ "error": error.to_string() })),
    )
        .into_response()
}

/// The control socket reaches the host through `Weak<dyn HostControl>` (the
/// `install_self` back-reference), so it never names the concrete host type.
#[async_trait::async_trait]
impl HostControl for WorkspaceHost {
    async fn close_workspace_for_root(
        &self,
        root: &Path,
        force: bool,
    ) -> Result<WorkspaceLifecycleOutcome, Error> {
        self.close_workspace_for_root(root, force).await
    }

    async fn remove_workspace_for_root(
        &self,
        root: &Path,
        force: bool,
        unsaved: UnsavedText,
    ) -> Result<WorkspaceLifecycleOutcome, Error> {
        self.remove_workspace_for_root_with(root, force, unsaved)
            .await
    }

    fn assemble_window_records(&self) -> Vec<WindowRecord> {
        self.assemble_window_records()
    }

    fn managed_window_exists(
        &self,
        library_id: &str,
        tenant_prefix: &str,
        window_id: &str,
    ) -> Result<bool, Error> {
        self.managed_window_exists(library_id, tenant_prefix, window_id)
    }

    fn discard_window(&self, window_id: &str) -> Result<bool, Error> {
        self.discard_window(window_id)
    }

    fn live_terminal_count(&self, window_id: &str) -> usize {
        self.live_terminal_count(window_id)
    }

    async fn open_outside_workspace(
        &self,
        requested: &Path,
        caller_window_id: &str,
        missing: MissingPath,
        focus: bool,
    ) -> Result<OpenOutsideAck, Error> {
        self.open_outside_workspace(requested, caller_window_id, missing, focus)
            .await
    }

    fn hosts_tunnels(&self) -> bool {
        self.hosts_tunnels
    }

    fn tunnel_registry(&self) -> Arc<chan_revtunnel::server::TunnelRegistry> {
        self.tunnel_registry()
    }
}

/// What a router of the host hands its dispatch: the host, and the lease
/// that keeps the root fallback in the host while a router exists.
#[derive(Clone)]
struct HostDispatch {
    host: Arc<WorkspaceHost>,
    _lease: Arc<RootFallbackLease>,
}

/// Shared by every router of one host, through its dispatch state. The root
/// fallback an embedder installs is the launcher router, and that router
/// holds the host: a host that kept it for its own lifetime would own itself
/// and never be dropped, nor would its tenant builder or anything it still
/// had mounted. Only a router of the host can reach the fallback, so when the
/// last router and the last request it is serving are dropped, this takes
/// the fallback back out and the host ends with its last handle.
struct RootFallbackLease {
    host: Weak<WorkspaceHost>,
}

impl Drop for RootFallbackLease {
    fn drop(&mut self) {
        if let Some(host) = self.host.upgrade() {
            host.release_root_fallback();
        }
    }
}

/// Lock a mutex whose guarded value stays sound when a holder panics.
fn locked<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

async fn host_dispatch(State(dispatch): State<HostDispatch>, req: Request<Body>) -> Response {
    let host = dispatch.host;
    // Tenant-root trailing-slash canonicalization. A tenant nests at its prefix
    // (`Router::new().nest(prefix, inner)`), and axum's nest serves
    // `/{prefix}` and `/{prefix}/<rest>` but 404s the EXACT `/{prefix}/`. The
    // canonical public URL is `/{prefix}/` (the SPA's vite `base: "./"` resolves
    // its relative asset URLs against the document path, so it must end in `/`
    // for assets to land under the tenant). So at a tenant ROOT:
    //   - bare `/{prefix}` 308-redirects to `/{prefix}/`;
    //   - `/{prefix}/` is routed internally as `/{prefix}` so the nest serves the
    //     SPA root, while the browser keeps the trailing-slash URL.
    // Deeper paths (`/{prefix}/<rest>`) are untouched; the nest handles them.
    if let Some(prefix) = host.exact_tenant_root(req.uri().path()) {
        if req.uri().path().len() == prefix.len() {
            let location = match req.uri().query() {
                Some(q) => format!("{prefix}/?{q}"),
                None => format!("{prefix}/"),
            };
            return Redirect::permanent(&location).into_response();
        }
        return host.dispatch_to(rewrite_request_path(req, &prefix)).await;
    }
    host.dispatch_to(req).await
}

/// Rewrite a request's URI path (keeping the query) so the trailing-slash tenant
/// root (`/{prefix}/`) routes as the bare prefix the nest matches. A parse
/// failure leaves the request unchanged, so the unmatched path returns 404.
fn rewrite_request_path(req: Request<Body>, new_path: &str) -> Request<Body> {
    let (mut parts, body) = req.into_parts();
    let target = match parts.uri.query() {
        Some(q) => format!("{new_path}?{q}"),
        None => new_path.to_string(),
    };
    if let Ok(uri) = target.parse::<Uri>() {
        parts.uri = uri;
    }
    Request::from_parts(parts, body)
}

fn path_matches_prefix(path: &str, prefix: &str) -> bool {
    if prefix.is_empty() {
        return true;
    }
    path == prefix
        || path
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Rebuild the public [`HostedWorkspace`] view of a mounted runtime from
/// the handle captured at mount time, for the idempotent re-register
/// return and any tenant listing.
fn hosted_from_runtime(runtime: &HostedWorkspaceRuntime) -> HostedWorkspace {
    HostedWorkspace {
        root: runtime.root.clone(),
        prefix: runtime.handle.prefix.clone(),
        handle: runtime.handle.clone(),
        mount_identity: Arc::clone(&runtime.mount_identity),
    }
}

/// Serialize a server-originated window notification as a `window_command`
/// frame. It rides the same envelope as the control socket's window commands so
/// the `/ws` pump's fixed-prefix target scan
/// (`{"type":"window_command","window_id":"<id>",`) delivers it to the affected
/// window's socket only. Built here in the library because the dependency flows
/// chan-server -> chan-library, so the control socket's `WindowCommand` enum is
/// unreachable; the byte shape is pinned by `window_command_frame_matches_pump_prefix`.
/// `command` is `"window_discarded"`, `"window_hidden"`, `"window_shown"`, or
/// `"window_labeled"`.
/// A `window_command` frame about one terminal session: `open_term_attach`
/// (open a tab bound to `session_id`) or `release_term` (drop the tab for
/// `session_id`, which moved to `window`). Same prefix rule as
/// [`window_command_frame`].
fn window_session_frame(
    window_id: &str,
    command: &'static str,
    session_id: &str,
    window: Option<&str>,
) -> Option<String> {
    #[derive(serde::Serialize)]
    struct Frame<'a> {
        #[serde(rename = "type")]
        frame_type: &'static str,
        window_id: &'a str,
        command: &'static str,
        session_id: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        window: Option<&'a str>,
    }
    serde_json::to_string(&Frame {
        frame_type: "window_command",
        window_id,
        command,
        session_id,
        window,
    })
    .ok()
}

/// The `tmux_layout` frame: a tmux window's pane tree for the chan window
/// that shows it. Same prefix rule as [`window_command_frame`].
fn window_layout_frame(window_id: &str, layout: &serde_json::Value) -> Option<String> {
    #[derive(serde::Serialize)]
    struct Frame<'a> {
        #[serde(rename = "type")]
        frame_type: &'static str,
        window_id: &'a str,
        command: &'static str,
        layout: &'a serde_json::Value,
    }
    serde_json::to_string(&Frame {
        frame_type: "window_command",
        window_id,
        command: "tmux_layout",
        layout,
    })
    .ok()
}

fn window_command_frame(
    window_id: &str,
    command: &'static str,
    label: Option<&str>,
) -> Option<String> {
    #[derive(serde::Serialize)]
    struct WindowCommandFrame<'a> {
        #[serde(rename = "type")]
        frame_type: &'static str,
        window_id: &'a str,
        command: &'static str,
        /// Only `window_labeled` carries text, and it carries the empty string
        /// when the user clears the caption. Skipping the key entirely when
        /// absent keeps an unlabeled command's bytes unchanged.
        #[serde(skip_serializing_if = "Option::is_none")]
        label: Option<&'a str>,
    }
    serde_json::to_string(&WindowCommandFrame {
        frame_type: "window_command",
        window_id,
        command,
        label,
    })
    .ok()
}

#[cfg(test)]
type CanonicalizationProbe = Box<dyn Fn(&'static str)>;

#[cfg(test)]
std::thread_local! {
    /// Fires on the calling thread, with the call's name, for every
    /// canonicalization of a workspace key the host makes or causes: its own
    /// [`canonical_key`] and the registry calls that canonicalize inside
    /// chan-workspace, whose key function is private.
    static CANONICAL_KEY_PROBE: std::cell::RefCell<Option<CanonicalizationProbe>> = const {
        std::cell::RefCell::new(None)
    };
}

#[cfg(test)]
fn observe_canonicalization(call: &'static str) {
    CANONICAL_KEY_PROBE.with(|probe| {
        if let Some(probe) = probe.borrow().as_ref() {
            probe(call);
        }
    });
}

/// Canonical-form key for matching a caller path against a mounted
/// runtime's root, via [`chan_workspace::paths::canonicalize_normalized`]:
/// it strips any Windows `\\?\` verbatim prefix so a path the caller resolved
/// WITH the prefix and a runtime root resolved WITHOUT it (or vice versa)
/// collapse to one key -- otherwise `chan ps` reads no serving PID and
/// `chan close` finds no mounted runtime. Falls back to the (stripped) input
/// when the filesystem can't canonicalize (workspace root missing or asleep).
/// Mirrors the private `canonical_key` in `chan_workspace::library`.
fn canonical_key(root: &Path) -> PathBuf {
    #[cfg(test)]
    observe_canonicalization("canonical_key");
    chan_workspace::paths::canonicalize_normalized(root)
}

/// The keys a registry row goes by without touching any filesystem: the
/// root it stores, and the canonical path it last resolved to. Loading the
/// registry primes that path to the stored root, and a registration that
/// finds the row refreshes it, so for a root whose path resolves elsewhere
/// since it was registered the two differ only once a registration has
/// resolved it: a store that keys that workspace by its stored root names
/// this row, and one that keys it by the canonical path names it only
/// after that registration.
pub fn registry_row_keys(row: &chan_workspace::KnownWorkspace) -> [&Path; 2] {
    [row.root_path.as_path(), row.cached_canonical_path()]
}

/// The key a window record's workspace path is matched by: the path as
/// stored, normalized lexically. Every minting site stores a root the
/// workspace's runtime goes by, its canonical root or the registry's stored
/// root it was opened at, so this finds the runtime without asking any
/// root's filesystem, which the window feed must not do for every record.
fn stored_window_key(path: &Path) -> PathBuf {
    chan_workspace::paths::lexical_normalize(&chan_workspace::paths::strip_verbatim_prefix(path))
}

/// A window's live state on the tenant that serves it. The default is the
/// state of a window no tenant is found for: no prefix, no token, no socket
/// and no holder. A workspace window whose workspace is off has a prefix
/// and nothing else.
#[derive(Default)]
struct WindowLive {
    /// The prefix of the tenant that serves the window, or the stable
    /// prefix derived for a workspace that is off.
    prefix: String,
    /// The serving tenant's token; empty when no mounted tenant serves the
    /// window.
    token: String,
    /// Whether a `/ws` socket is live for the window.
    connected: bool,
    /// The holders of the window's live sockets.
    holders: Vec<String>,
}

/// `window_id`'s [`WindowLive`] on `runtime`. The flag and the holders come
/// from one read of the tenant's presence, so they are of the same instant.
fn window_live_on(runtime: &HostedWorkspaceRuntime, window_id: &str) -> WindowLive {
    let holders = runtime.artifacts.window_presence.holders(window_id);
    WindowLive {
        prefix: runtime.handle.prefix.clone(),
        token: runtime.handle.token.clone().unwrap_or_default(),
        connected: holders.is_some(),
        holders: holders.unwrap_or_default(),
    }
}

/// The workspace runtimes a window record's stored `workspace_path` goes by,
/// each with the prefix it is mounted at: those whose canonical or opened-at
/// root is the path's [`stored_window_key`]. Answered from the stored keys,
/// touching no filesystem, so a caller may ask under the routing map's lock.
/// The window feed shows the window under the first, and the map's order
/// decides which that is when more than one runtime goes by the path.
fn window_path_runtimes<'a>(
    workspaces: &'a HashMap<String, HostedWorkspaceRuntime>,
    workspace_path: &Path,
) -> impl Iterator<Item = (&'a String, &'a HostedWorkspaceRuntime)> {
    let key = stored_window_key(workspace_path);
    workspaces
        .iter()
        .filter(move |(_, runtime)| runtime.found_by(&key))
}

/// Where the fd-store import restores a session parked under a prefix no
/// tenant is mounted at: the one workspace runtime its window's stored path
/// goes by ([`window_path_runtimes`]), where the window feed shows that
/// window, with the prefix it is mounted at. Otherwise why not, worded to
/// follow "its window <id>". A terminal window is refused rather than sent to
/// the shared terminal tenant, as the feed would: that tenant's prefix does
/// not move, so a session parked under another prefix did not run there. A
/// path more than one runtime goes by is refused because the feed's pick
/// among them follows the routing map's order, which no other lookup repeats.
#[cfg(target_os = "linux")]
fn parked_window_runtime<'a>(
    workspaces: &'a HashMap<String, HostedWorkspaceRuntime>,
    row: &PersistedWindow,
) -> Result<(&'a str, &'a HostedWorkspaceRuntime), String> {
    if !matches!(row.kind, WindowKind::Workspace) {
        return Err("is a terminal window".to_string());
    }
    let Some(path) = row.workspace_path.as_deref() else {
        return Err("stores no workspace path".to_string());
    };
    let mut runtimes = window_path_runtimes(workspaces, Path::new(path));
    match (runtimes.next(), runtimes.next()) {
        (Some((prefix, runtime)), None) => Ok((prefix.as_str(), runtime)),
        (None, _) => Err(format!("names {path}, which no mounted workspace goes by")),
        (Some(_), Some(_)) => Err(format!(
            "names {path}, which more than one mounted workspace goes by"
        )),
    }
}

/// Fold one tenant's restore report into the host's.
#[cfg(target_os = "linux")]
fn absorb_restore_report(report: &mut FdStoreRestoreReport, tenant: FdStoreRestoreReport) {
    report.restored += tenant.restored;
    report.skipped.extend(tenant.skipped);
    report.skipped_sessions.extend(tenant.skipped_sessions);
    report.abandoned_ring_fds.extend(tenant.abandoned_ring_fds);
}

/// The overlay rows one workspace is kept under: the key a user's action
/// resolved, where its off is recorded, and the root its registry row stores
/// when that differs, where its on-row is kept (the launcher's on and the
/// desktop's snapshot write the stored root). A root that moved under a
/// symlink after it was registered has both.
fn overlay_spellings(key: &Path, stored: Option<&Path>) -> Vec<String> {
    let mut paths = vec![key.to_string_lossy().into_owned()];
    if let Some(stored) = stored.filter(|stored| *stored != key) {
        paths.push(stored.to_string_lossy().into_owned());
    }
    paths
}

/// The root the registry row matching `root` stores and the canonical path
/// it last resolved to, found by the lookup [`registered_workspace_paths`]
/// makes: the row whose metadata directory that lookup names, read from the
/// rows as listed, which asks no filesystem. `None` when no row matches.
fn registered_row_roots(library: &Library, root: &Path) -> Option<(PathBuf, PathBuf)> {
    let paths = registered_workspace_paths(library, root)?;
    library
        .list_workspaces()
        .into_iter()
        .find(|row| library.workspace_paths_for_row(row).root == paths.root)
        .map(|row| {
            (
                row.root_path.clone(),
                row.cached_canonical_path().to_path_buf(),
            )
        })
}

/// [`Library::workspace_paths_for`] for the close path, which must call it
/// off the runtime thread: the registry canonicalizes `root` to find it.
fn registered_workspace_paths(
    library: &Library,
    root: &Path,
) -> Option<chan_workspace::paths::WorkspacePaths> {
    #[cfg(test)]
    observe_canonicalization("workspace_paths_for");
    library.workspace_paths_for(root)
}

/// The unregister of the row a removal claimed, which must run off the
/// runtime thread: it canonicalizes `holder`, the key the removal goes by,
/// as the writer lock's holder, and resets the row's metadata on disk. The
/// route layer's `builder` settles the row's recovery records first.
fn unregister_claimed_row(
    claim: &WorkspaceClaim,
    holder: &Path,
    unsaved: UnsavedText,
    builder: &dyn TenantBuilder,
) -> chan_workspace::Result<bool> {
    #[cfg(test)]
    observe_canonicalization("unregister_workspace_row");
    claim.unregister(holder, unsaved, &|store| {
        builder.settle_recovery_records(store)
    })
}

/// Window records rooted at the workspace a removal holds, matched by the
/// path each record stores. A record is minted with a canonical root (the
/// tenant's, the registry's, or one its caller canonicalized), so its path,
/// lexically normalized, is one of `paths`: the removal's canonical key,
/// the path the removal was asked for or the root the removed registry row
/// stores, under which the launcher and the desktop store a workspace's
/// windows, each only while the removal's claim holds it. No record's path
/// is resolved: that would make a removal wait on the filesystem of every
/// workspace that has a window, and one of those may have stalled. A record
/// minted with some other alias of the root is not matched and stays.
fn workspace_window_ids(registry: &WindowRegistry, paths: &[PathBuf]) -> Vec<String> {
    registry
        .snapshot()
        .into_iter()
        .filter(|row| {
            row.workspace_path
                .as_deref()
                .is_some_and(|stored| paths.contains(&stored_window_key(Path::new(stored))))
        })
        .map(|row| row.window_id)
        .collect()
}

fn display_prefix(prefix: &str) -> &str {
    if prefix.is_empty() {
        "/"
    } else {
        prefix
    }
}

/// The refusal every publication gives once the host's last shutdown sweep
/// has begun; `what` names the root or the prefix that was not mounted.
fn shutting_down_error(what: &str) -> Error {
    Error::ShuttingDown(format!(
        "the workspace host is shutting down; {what} was not mounted"
    ))
}

/// The refusal every mount path gives when `prefix` is already taken.
fn duplicate_prefix_error(prefix: &str) -> Error {
    Error::Config(format!(
        "workspace prefix already mounted: {}",
        display_prefix(prefix)
    ))
}

// The workspace-cell teardown (cancel indexer, drop watcher + workspace, return
// the flock-release info) lives in the route layer's `WorkspaceCellHandle::clear`
// impl, which owns the concrete cell; the host reaches it via `artifacts.cell`.

/// Block (bounded) until the last strong `Arc<Workspace>` drops after
/// teardown, which releases the per-workspace flock. The straggler is an
/// in-flight reindex on the blocking pool: `WorkspaceCellHandle::clear`
/// set the indexer's cancel flag, and the reindex drops its `Arc` at its
/// next per-file cancel check, on a separate blocking-pool thread that
/// makes progress regardless of this wait. Close is an infrequent
/// teardown and the wait is typically a few milliseconds. Bounded so a
/// wedged reindex cannot hang a teardown. Answers whether the workspace was
/// let go by the deadline; a close that reads it still held answers that
/// the workspace is still releasing.
async fn wait_for_workspace_release(
    root: &Path,
    weak: &Weak<Workspace>,
    lock_dir: &Path,
    deadline: Instant,
) -> bool {
    // Two conditions, not one: the last strong `Arc` must drop, AND the
    // per-workspace flock must actually release. An `Arc`'s strong count hits
    // zero *before* `Workspace::drop` runs the `_lock` field's drop, so
    // `strong_count()==0` alone leaves a window where an immediate reopen
    // races the in-flight Drop and trips `WorkspaceLocked` with no live
    // competitor (the on→off→on wedge). `lock::is_free` try-acquires the flock
    // (and releases it), proving the prior holder's Drop completed.
    while weak.strong_count() > 0 || !lock_is_free(lock_dir).await {
        if Instant::now() >= deadline {
            tracing::warn!(root = %root.display(), "workspace writer lock still held at the teardown deadline");
            return false;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    true
}

/// Whether the writer lock in `lock_dir` is free, asked on the blocking
/// pool: the look takes and lets go of the lock's file. A look that did not
/// return reads as held.
async fn lock_is_free(lock_dir: &Path) -> bool {
    let lock_dir = lock_dir.to_path_buf();
    tokio::task::spawn_blocking(move || chan_workspace::lock::is_free(&lock_dir))
        .await
        .unwrap_or(false)
}

/// Wait until the workspace a close tore down is let go, however long that
/// takes, without a thread of the blocking pool between looks. The close has
/// answered that the workspace is still releasing, and the teardown that
/// calls this keeps the root's teardown permit until it returns, so the
/// wait lasts as long as the last owner's drop and one look more.
///
/// Let go is the two facts [`wait_for_workspace_release`] checks, no strong
/// reference and a free writer lock, or no strong reference and a lock that
/// is not this teardown's to wait for ([`lock_is_anothers`]).
/// An open by this host waits for the teardown to return before it asks
/// for the lock, so a later mount of this host does not take it between
/// two looks.
async fn wait_for_late_release(weak: &Weak<Workspace>, lock_dir: &Path, hold: &TeardownHold) {
    loop {
        #[cfg(test)]
        {
            let probe = hold.before_look.lock().unwrap().take();
            if let Some(probe) = probe {
                // A test's probe may wait on a channel: on the blocking pool,
                // not on the worker the teardown task runs on.
                let _ = tokio::task::spawn_blocking(probe).await;
            }
        }
        if weak.strong_count() == 0 && released_or_anothers(lock_dir).await {
            return;
        }
        tokio::time::sleep(hold.late_poll).await;
    }
}

/// Whether the writer lock in `lock_dir` is free or another process's,
/// asked on the blocking pool.
async fn released_or_anothers(lock_dir: &Path) -> bool {
    let lock_dir = lock_dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        chan_workspace::lock::is_free(&lock_dir) || lock_is_anothers(&lock_dir)
    })
    .await
    .unwrap_or(false)
}

/// Whether a writer lock that does not read free belongs to another
/// process that took it between two looks. A missing lock directory
/// already reads free in `chan_workspace::lock::is_free`.
fn lock_is_anothers(lock_dir: &Path) -> bool {
    chan_workspace::lock::read_lock_record(lock_dir)
        .is_some_and(|record| record.pid != std::process::id())
}

/// How a tmux connection in one of this library's terminal tenants gets chan
/// windows: a row of `kind` for `workspace_path` minted in the window
/// registry with the tmux window's name as its label, so the window feed and
/// the desktop watcher open it, and dropped by id when the tmux window closes
/// or the connection ends. The feed is nudged directly, as the reaper does,
/// so the push does not hinge on the registry-bridge task's scheduling.
/// The tenant handles the tmux window hook delivers tabs through: the park
/// for a window with no socket yet, the registry that knows which window has
/// one, and the tenant's `/ws` bus.
#[derive(Clone)]
struct TmuxWindowDelivery {
    pending: Arc<crate::pending_window_commands::PendingWindowCommands>,
    session_registry: Arc<crate::session_presence::SessionRegistry>,
    events_tx: tokio::sync::broadcast::Sender<String>,
}

impl TmuxWindowDelivery {
    fn from_artifacts(artifacts: &TenantArtifacts) -> Self {
        Self {
            pending: Arc::clone(&artifacts.pending_window_commands),
            session_registry: Arc::clone(&artifacts.session_registry),
            events_tx: artifacts.events_tx.clone(),
        }
    }

    /// Deliver `frame` to `window_id`'s socket, or park it for the window's
    /// first one. The re-check after the park closes the window between the
    /// liveness test and the park, as the routed open's does.
    fn deliver_or_park(&self, window_id: &str, frame: String) {
        let delivered = self
            .session_registry
            .dispatch_if_live(window_id, || self.events_tx.send(frame.clone()))
            .is_some();
        if delivered {
            return;
        }
        if let Err(error) = self.pending.park(window_id, frame.clone()) {
            tracing::warn!(window_id, %error, "could not park a tmux tab for its window");
            return;
        }
        if self
            .session_registry
            .dispatch_if_live(window_id, || self.events_tx.send(frame))
            .is_some()
        {
            let _ = self.pending.take(window_id);
        }
    }

    /// Deliver `frame`, a window's pane tree, to its socket, or park it in
    /// place of any tree parked for the window before: a window that opens
    /// late needs the newest tree alone, and the park's bound holds.
    fn deliver_or_replace_parked(&self, window_id: &str, frame: String, tag: &str) {
        let delivered = self
            .session_registry
            .dispatch_if_live(window_id, || self.events_tx.send(frame.clone()))
            .is_some();
        if delivered {
            return;
        }
        let kept: Vec<String> = self
            .pending
            .take(window_id)
            .into_iter()
            .filter(|parked| !parked.contains(tag))
            .collect();
        for parked in kept {
            if let Err(error) = self.pending.park(window_id, parked) {
                tracing::warn!(window_id, %error, "could not re-park a frame for a tmux window");
            }
        }
        self.deliver_or_park(window_id, frame);
    }

    /// Deliver `frame` to `window_id`'s socket when it has one; a window
    /// with none has nothing to drop.
    fn deliver_if_live(&self, window_id: &str, frame: String) {
        let _ = self
            .session_registry
            .dispatch_if_live(window_id, || self.events_tx.send(frame));
    }
}

/// The control handles of this host's live tmux connections by connection
/// id, shared by every tenant's hook and read by the library's tmux request
/// route. A handle is put in with the connection's first status and taken
/// out when the connection ends.
type TmuxControls = Arc<Mutex<HashMap<String, TmuxControl>>>;

/// The connection whose last shown window is `window_id`, once it is hidden:
/// a tmux window's row (not the control's) with no other shown, non-control
/// row of the same connection left. `None` for any other row.
fn last_tmux_window_hidden(rows: &[PersistedWindow], window_id: &str) -> Option<String> {
    let hidden = rows.iter().find(|w| w.window_id == window_id)?;
    let mark = hidden.tmux.as_ref().filter(|mark| !mark.control)?;
    let another_shown = rows.iter().any(|w| {
        w.window_id != window_id
            && !w.hidden
            && w.tmux
                .as_ref()
                .is_some_and(|m| !m.control && m.connection == mark.connection)
    });
    (!another_shown).then(|| mark.connection.clone())
}

#[cfg(test)]
mod last_tmux_window_hidden_tests {
    use super::last_tmux_window_hidden;
    use crate::windows::{PersistedWindow, TmuxWindowMark, WindowKind, WindowOrigin};

    fn row(window_id: &str, tmux: Option<(&str, bool)>, hidden: bool) -> PersistedWindow {
        PersistedWindow {
            window_id: window_id.into(),
            kind: WindowKind::Terminal,
            title: window_id.into(),
            ordinal: 1,
            label: String::new(),
            workspace_path: None,
            control: tmux.is_some_and(|(_, control)| control),
            tmux: tmux.map(|(connection, control)| TmuxWindowMark {
                connection: connection.into(),
                control,
                user_label: false,
            }),
            library_id: None,
            hidden,
            origin: WindowOrigin::default(),
            start_terminal: false,
            native_terminal: None,
        }
    }

    #[test]
    fn the_last_shown_window_of_a_connection_names_it_and_nothing_else_does() {
        let rows = vec![
            row("plain", None, true),
            row("ctl", Some(("c1", true)), true),
            row("w1", Some(("c1", false)), true),
            row("w2", Some(("c1", false)), false),
            row("other", Some(("c2", false)), true),
        ];
        // w2 still shows, so hiding w1 detaches nothing.
        assert_eq!(last_tmux_window_hidden(&rows, "w1"), None);
        // Hiding w2 leaves no shown window of c1: the connection is named. The
        // hidden control row does not count as a window.
        let mut rows2 = rows.clone();
        rows2[3].hidden = true;
        assert_eq!(last_tmux_window_hidden(&rows2, "w2"), Some("c1".into()));
        // The lone window of c2 names c2; a plain row, the control row and an
        // unknown id name nothing.
        assert_eq!(last_tmux_window_hidden(&rows, "other"), Some("c2".into()));
        assert_eq!(last_tmux_window_hidden(&rows, "plain"), None);
        assert_eq!(last_tmux_window_hidden(&rows, "ctl"), None);
        assert_eq!(last_tmux_window_hidden(&rows, "nope"), None);
    }
}

/// One tenant's [`TmuxWindowHook`]: the windows a tmux connection in that
/// tenant's terminals gets are rows of `kind` for `workspace_path`, and
/// its records and control handle go to the host's shared stores.
struct HostTmuxWindows {
    registry: Arc<WindowRegistry>,
    notify: Arc<Notify>,
    kind: WindowKind,
    workspace_path: Option<String>,
    delivery: TmuxWindowDelivery,
    library_id: String,
    controls: TmuxControls,
}

impl TmuxWindowHook for HostTmuxWindows {
    fn mint(&self, connection: &str, name: &str) -> Option<String> {
        // Shown, since its tabs are parked for its first socket; marked as a
        // routed mint so the surface that opens it seeds no default
        // terminal beside them. Never saved: the window lasts its
        // connection, so a crash leaves no row behind.
        let row = self.registry.create_tmux_window(
            self.kind,
            self.workspace_path.clone(),
            connection,
            name,
        );
        self.delivery.pending.mark_routed(&row.window_id);
        self.notify.notify_waiters();
        Some(row.window_id)
    }

    fn label(&self, window_id: &str, label: &str) {
        let Some(label) = self.registry.relabel_tmux_window(window_id, label) else {
            return;
        };
        self.notify.notify_waiters();
        // The page keeps the label for its window tab bar's title, and a
        // browser titles its tab with it; the desktop's window watcher
        // retitles the OS window from the row. A page with no socket reads
        // the row when it first needs the name, so the frame is not parked:
        // a tmux that renames often would fill the window's park.
        if let Some(frame) = window_command_frame(window_id, "window_labeled", Some(&label)) {
            self.delivery.deliver_if_live(window_id, frame);
        }
    }

    fn control(&self, connection: &str, title: &str, existing: Option<&str>) -> Option<String> {
        if let Some(window_id) = existing {
            if self
                .registry
                .mark_tmux_control(window_id, connection, title)
            {
                self.notify.notify_waiters();
                return Some(window_id.to_owned());
            }
        }
        // Hidden: the launcher lists it as the connection's card's control
        // row and shows it on request. Its tab is parked for its first
        // socket, so it is a routed mint like a tmux window.
        let row = self.registry.create_tmux_control_window(
            self.kind,
            self.workspace_path.clone(),
            connection,
            title,
        );
        self.delivery.pending.mark_routed(&row.window_id);
        self.notify.notify_waiters();
        Some(row.window_id)
    }

    fn remove(&self, window_id: &str) {
        let removed = self.registry.remove(window_id);
        tracing::debug!(window_id, removed, "tmux window row removal");
        if removed {
            self.notify.notify_waiters();
        }
    }

    fn attach(&self, window_id: &str, session_id: &str) {
        if let Some(frame) = window_session_frame(window_id, "open_term_attach", session_id, None) {
            self.delivery.deliver_or_park(window_id, frame);
        }
    }

    fn release(&self, window_id: &str, session_id: &str, to: &str) {
        if let Some(frame) = window_session_frame(window_id, "release_term", session_id, Some(to)) {
            self.delivery.deliver_if_live(window_id, frame);
        }
    }

    fn layout(&self, window_id: &str, tree: &serde_json::Value) {
        if let Some(frame) = window_layout_frame(window_id, tree) {
            self.delivery.deliver_or_replace_parked(
                window_id,
                frame,
                "\"command\":\"tmux_layout\"",
            );
        }
    }

    fn status(
        &self,
        connection: &str,
        control_window: &str,
        status: TmuxConnectionStatus,
        control: TmuxControl,
    ) {
        self.controls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(connection.to_owned(), control);
        self.registry.set_tmux_connection(TmuxConnectionRecord::new(
            connection,
            &self.library_id,
            control_window,
            status,
        ));
        self.notify.notify_waiters();
    }

    fn ended(&self, connection: &str, control_window: Option<&str>) {
        self.controls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(connection);
        let removed = self.registry.remove_tmux_connection(connection);
        // The control window is a plain window from here: the row says so,
        // and the page it shows is told to leave control mode, now or when
        // it first opens.
        let released = control_window.is_some_and(|window_id| {
            let released = self.registry.release_tmux_control(window_id).is_some();
            if released {
                if let Some(frame) = window_command_frame(window_id, "control_release", None) {
                    self.delivery.deliver_or_park(window_id, frame);
                }
            }
            released
        });
        tracing::debug!(connection, removed, released, "tmux connection ended");
        if removed || released {
            self.notify.notify_waiters();
        }
    }
}

fn tmux_window_hook(
    registry: Arc<WindowRegistry>,
    notify: Arc<Notify>,
    kind: WindowKind,
    workspace_path: Option<String>,
    delivery: TmuxWindowDelivery,
    library_id: String,
    controls: TmuxControls,
) -> Arc<dyn TmuxWindowHook> {
    Arc::new(HostTmuxWindows {
        registry,
        notify,
        kind,
        workspace_path,
        delivery,
        library_id,
        controls,
    })
}

#[cfg(test)]
mod tmux_window_hook_tests {
    use super::*;
    use crate::terminal_sessions::{TmuxOrigin, TmuxSessionStatus, TmuxWindowStatus};
    use crate::windows::{TmuxWindowMark, MAX_WINDOW_LABEL_CHARS};

    struct Rig {
        store: tempfile::TempDir,
        registry: Arc<WindowRegistry>,
        pending: Arc<crate::pending_window_commands::PendingWindowCommands>,
        events_rx: tokio::sync::broadcast::Receiver<String>,
        session_registry: Arc<crate::session_presence::SessionRegistry>,
        controls: TmuxControls,
        hook: Arc<dyn TmuxWindowHook>,
    }

    fn rig(kind: WindowKind, workspace_path: Option<&str>) -> Rig {
        let store = tempfile::tempdir().unwrap();
        let registry = Arc::new(WindowRegistry::open(store.path().join("windows.json")));
        let pending = Arc::new(crate::pending_window_commands::PendingWindowCommands::new());
        let session_registry = Arc::new(crate::session_presence::SessionRegistry::new());
        let (events_tx, events_rx) = tokio::sync::broadcast::channel(16);
        let controls: TmuxControls = Arc::new(Mutex::new(HashMap::new()));
        let hook = tmux_window_hook(
            Arc::clone(&registry),
            Arc::new(Notify::new()),
            kind,
            workspace_path.map(str::to_owned),
            TmuxWindowDelivery {
                pending: Arc::clone(&pending),
                session_registry: Arc::clone(&session_registry),
                events_tx,
            },
            "lib-test".to_owned(),
            Arc::clone(&controls),
        );
        Rig {
            store,
            registry,
            pending,
            events_rx,
            session_registry,
            controls,
            hook,
        }
    }

    fn status(windows: Vec<TmuxWindowStatus>) -> TmuxConnectionStatus {
        TmuxConnectionStatus {
            origin: TmuxOrigin {
                program: "tmux".into(),
                command: Some("tmux -CC".into()),
                local: true,
            },
            version: "3.8".into(),
            session: Some(TmuxSessionStatus {
                id: "$0".into(),
                name: "main".into(),
            }),
            windows,
            window_cap: 8,
            errors: Vec::new(),
        }
    }

    #[test]
    fn the_hook_mints_a_labelled_row_of_the_kind_and_drops_it() {
        let mut rig = rig(WindowKind::Workspace, Some("/work/repo"));
        let long = "n".repeat(MAX_WINDOW_LABEL_CHARS + 20);
        let id = rig.hook.mint("term-1", &long).expect("a window id");
        assert!(
            rig.pending.is_routed(&id),
            "a minted window seeds no default terminal: its tabs are parked"
        );
        // A tab for a session is parked while the window has no socket, as
        // the frame the window's first attach drains.
        rig.hook.attach(&id, "term-7");
        assert_eq!(
            rig.pending.take(&id),
            vec![format!(
                r#"{{"type":"window_command","window_id":"{id}","command":"open_term_attach","session_id":"term-7"}}"#
            )]
        );
        assert!(rig.events_rx.try_recv().is_err(), "nothing went to the bus");
        // A release reaches a live window alone; one with no socket has no
        // tab to drop.
        rig.hook.release(&id, "term-7", "w-other");
        assert!(rig.events_rx.try_recv().is_err());
        assert!(
            rig.pending.take(&id).is_empty(),
            "a release is never parked"
        );
        // A layout parks beside other frames and replaces an earlier parked
        // layout, so a late window gets the newest tree alone.
        rig.hook.attach(&id, "term-8");
        rig.hook.layout(
            &id,
            &serde_json::json!({"kind": "pane", "session": null, "w": 80, "h": 24}),
        );
        rig.hook.layout(
            &id,
            &serde_json::json!({"kind": "pane", "session": "term-8", "w": 80, "h": 24}),
        );
        let parked = rig.pending.take(&id);
        assert_eq!(parked.len(), 2, "{parked:?}");
        assert!(parked[0].contains(r#""command":"open_term_attach","session_id":"term-8""#));
        assert_eq!(
            parked[1],
            format!(
                r#"{{"type":"window_command","window_id":"{id}","command":"tmux_layout","layout":{{"h":24,"kind":"pane","session":"term-8","w":80}}}}"#
            )
        );
        let row = rig
            .registry
            .snapshot()
            .into_iter()
            .find(|w| w.window_id == id)
            .expect("the row is in the registry");
        assert_eq!(row.kind, WindowKind::Workspace);
        assert_eq!(row.workspace_path.as_deref(), Some("/work/repo"));
        assert_eq!(
            row.label.chars().count(),
            MAX_WINDOW_LABEL_CHARS,
            "the name is cut to the label bound"
        );
        assert!(!row.control);
        assert_eq!(
            row.tmux,
            Some(TmuxWindowMark {
                connection: "term-1".into(),
                control: false,
                user_label: false,
            }),
            "marked as a tmux window of the connection"
        );
        assert_eq!(row.origin, WindowOrigin::Native);
        assert!(!row.hidden, "minted shown: its tabs are parked for it");
        // A durable create saves while the tmux row lives; the file carries
        // the durable row and not the tmux one, so a crash strands nothing.
        let durable = rig
            .registry
            .create(WindowKind::Workspace, Some("/work/other".to_owned()));
        let stored = std::fs::read_to_string(rig.store.path().join("windows.json")).unwrap();
        assert!(stored.contains(&durable.window_id));
        assert!(
            !stored.contains(&id),
            "a tmux window is never written to disk"
        );
        assert!(rig.registry.remove(&durable.window_id));
        let unnamed = rig.hook.mint("term-1", "").expect("a window id");
        let row = rig
            .registry
            .snapshot()
            .into_iter()
            .find(|w| w.window_id == unnamed)
            .unwrap();
        assert_eq!(row.label, "", "no name keeps the generated title");
        rig.hook.remove(&id);
        assert!(rig.registry.snapshot().iter().all(|w| w.window_id != id));
        assert_eq!(rig.registry.snapshot().len(), 1);
    }

    #[test]
    fn a_relabel_names_the_tmux_row_and_tells_its_live_page_alone() {
        let mut rig = rig(WindowKind::Terminal, None);
        let label_of = |rig: &Rig, id: &str| {
            rig.registry
                .snapshot()
                .into_iter()
                .find(|w| w.window_id == id)
                .map(|w| w.label)
                .expect("the row is in the registry")
        };
        let id = rig.hook.mint("term-1", "shell").expect("a window id");
        // With no socket the row takes the name, and nothing is sent or
        // parked: the page reads the row when it first needs the name.
        rig.hook.label(&id, "build");
        assert_eq!(label_of(&rig, &id), "build");
        assert!(rig.events_rx.try_recv().is_err());
        assert!(rig.pending.take(&id).is_empty());
        // A live page is told, with the name cut to the label bound.
        let _socket = rig.session_registry.join(&id, true, None).guard;
        let long = "n".repeat(MAX_WINDOW_LABEL_CHARS + 20);
        rig.hook.label(&id, &long);
        let cut = "n".repeat(MAX_WINDOW_LABEL_CHARS);
        assert_eq!(label_of(&rig, &id), cut);
        assert_eq!(
            rig.events_rx.try_recv().expect("a frame for the page"),
            format!(
                r#"{{"type":"window_command","window_id":"{id}","command":"window_labeled","label":"{cut}"}}"#
            )
        );
        // The name it has already sends nothing.
        rig.hook.label(&id, &long);
        assert!(rig.events_rx.try_recv().is_err());
        // Only a tmux window's row takes tmux's name: not the connection's
        // control row, and not a plain window.
        let control = rig
            .hook
            .control("term-1", "tmux -CC on this machine", None)
            .expect("a control window");
        rig.hook.label(&control, "build");
        assert_eq!(label_of(&rig, &control), "");
        let plain = rig.registry.create(WindowKind::Terminal, None);
        rig.hook.label(&plain.window_id, "build");
        assert_eq!(label_of(&rig, &plain.window_id), "");
        assert!(rig.events_rx.try_recv().is_err());
    }

    /// A label the user gave a tmux window in Computers stands: tmux's
    /// renames of the window reach neither the row nor its live page until
    /// the user clears the label.
    #[test]
    fn a_tmux_rename_reaches_neither_the_row_nor_its_page_while_a_users_label_stands() {
        let mut rig = rig(WindowKind::Terminal, None);
        let id = rig.hook.mint("term-1", "bash").expect("a window id");
        let _socket = rig.session_registry.join(&id, true, None).guard;
        let frame = |label: &str| {
            format!(
                r#"{{"type":"window_command","window_id":"{id}","command":"window_labeled","label":"{label}"}}"#
            )
        };
        // Unlabelled, the row follows tmux and the page hears each name.
        rig.hook.label(&id, "top");
        assert_eq!(rig.events_rx.try_recv().expect("a frame"), frame("top"));
        assert!(rig.registry.set_label(&id, "deploy".into()));
        for name in ["bash", "top", "vim"] {
            rig.hook.label(&id, name);
            assert_eq!(rig.registry.label(&id).as_deref(), Some("deploy"));
            assert!(
                rig.events_rx.try_recv().is_err(),
                "tmux renamed the window {name}"
            );
        }
        // Cleared, the next name tmux gives is the row's and the page's.
        assert!(rig.registry.set_label(&id, String::new()));
        rig.hook.label(&id, "zsh");
        assert_eq!(rig.registry.label(&id).as_deref(), Some("zsh"));
        assert_eq!(rig.events_rx.try_recv().expect("a frame"), frame("zsh"));
    }

    #[test]
    fn the_control_window_is_hidden_the_record_rides_the_registry_and_the_end_releases_both() {
        let rig = rig(WindowKind::Terminal, None);
        let id = rig
            .hook
            .control("term-1", "tmux -CC on this machine", None)
            .expect("a control window");
        assert!(
            rig.pending.is_routed(&id),
            "its tab is parked, so it seeds nothing"
        );
        let row = rig
            .registry
            .snapshot()
            .into_iter()
            .find(|w| w.window_id == id)
            .expect("the row is in the registry");
        assert!(row.control);
        assert!(row.hidden, "minted hidden: the card's control row");
        assert_eq!(row.title, "tmux -CC on this machine");
        assert_eq!(
            row.tmux,
            Some(TmuxWindowMark {
                connection: "term-1".into(),
                control: true,
                user_label: false,
            })
        );
        rig.hook.attach(&id, "term-1");
        // The status becomes the connection's record, under this library's
        // id and naming the control window, and its control handle is kept
        // for the request route.
        rig.hook.status(
            "term-1",
            &id,
            status(vec![TmuxWindowStatus {
                id: "@0".into(),
                name: "shell".into(),
                panes: 1,
                open: true,
                chan_window: Some("w-9".into()),
            }]),
            TmuxControl::gone(),
        );
        let records = rig.registry.tmux_connections();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].connection, "term-1");
        assert_eq!(records[0].library_id, "lib-test");
        assert_eq!(records[0].control_window, id);
        assert_eq!(records[0].version, "3.8");
        assert_eq!(records[0].windows[0].chan_window.as_deref(), Some("w-9"));
        assert!(rig.controls.lock().unwrap().contains_key("term-1"));
        // A later status replaces the record.
        rig.hook
            .status("term-1", &id, status(Vec::new()), TmuxControl::gone());
        let records = rig.registry.tmux_connections();
        assert_eq!(records.len(), 1);
        assert!(records[0].windows.is_empty());
        // The end: the record and the handle go, the control window is a
        // plain terminal window of its ordinal, saved, and the page is told
        // after the tab parked for it.
        rig.hook.ended("term-1", Some(&id));
        assert!(rig.registry.tmux_connections().is_empty());
        assert!(!rig.controls.lock().unwrap().contains_key("term-1"));
        let row = rig
            .registry
            .snapshot()
            .into_iter()
            .find(|w| w.window_id == id)
            .expect("the row stays");
        assert!(!row.control);
        assert!(row.tmux.is_none());
        assert_eq!(row.title, "Terminal Window 1");
        let stored = std::fs::read_to_string(rig.store.path().join("windows.json")).unwrap();
        assert!(stored.contains(&id), "a released control window is saved");
        let parked = rig.pending.take(&id);
        assert_eq!(parked.len(), 2, "{parked:?}");
        assert!(parked[0].contains(r#""command":"open_term_attach","session_id":"term-1""#));
        assert_eq!(
            parked[1],
            format!(
                r#"{{"type":"window_command","window_id":"{id}","command":"control_release"}}"#
            )
        );
        // Ending again, or with no control window, changes nothing.
        rig.hook.ended("term-1", Some(&id));
        rig.hook.ended("term-1", None);
        assert!(rig.pending.take(&id).is_empty());
        // The same terminal runs `tmux -CC` again from the released window:
        // the row is the control window once more, in place, keeping its id.
        let again = rig
            .hook
            .control("term-1", "tmux -CC from ssh box", Some(&id))
            .expect("a control window");
        assert_eq!(again, id);
        let row = rig
            .registry
            .snapshot()
            .into_iter()
            .find(|w| w.window_id == id)
            .unwrap();
        assert!(row.control);
        assert_eq!(row.title, "tmux -CC from ssh box");
        assert_eq!(
            row.tmux,
            Some(TmuxWindowMark {
                connection: "term-1".into(),
                control: true,
                user_label: false,
            })
        );
        assert_eq!(rig.registry.snapshot().len(), 1, "no second window");
        // A window that is gone cannot be marked: a fresh one is minted.
        let fresh = rig
            .hook
            .control("term-2", "tmux -CC on this machine", Some("w-gone"))
            .expect("a control window");
        assert_ne!(fresh, id);
        assert_eq!(rig.registry.snapshot().len(), 2);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tenant::WorkspaceCellHandle;
    use crate::terminal_sessions::CreateOptions;
    use axum::body::to_bytes;
    use portable_pty::PtySize;

    async fn window_registry_forwarder_delivers_label_change(wait_for_first_poll: bool) {
        let cfg = tempfile::tempdir().expect("config dir");
        let library = Library::open_at(cfg.path().join("config.toml")).expect("library");
        let host = WorkspaceHost::new(library, fake_builder());
        let registry = Arc::new(WindowRegistry::open(cfg.path().join("windows.json")));
        let row = registry.create(WindowKind::Terminal, None);
        let library_change = host.library_change_notify();
        let changed = library_change.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();

        host.install_window_registry(Arc::clone(&registry), "local".into());
        if wait_for_first_poll {
            tokio::task::yield_now().await;
        }
        assert!(registry.set_label(&row.window_id, "Renamed".into()));
        tokio::task::yield_now().await;
        let delivered = std::future::poll_fn(|cx| {
            std::task::Poll::Ready(std::future::Future::poll(changed.as_mut(), cx).is_ready())
        })
        .await;
        assert!(
            delivered,
            "the registry label change must reach the library watcher"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn window_registry_forwarder_delivers_label_before_first_poll() {
        window_registry_forwarder_delivers_label_change(false).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn window_registry_forwarder_delivers_label_after_first_poll() {
        window_registry_forwarder_delivers_label_change(true).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn registered_workspace_open_runs_off_runtime_thread() {
        let cfg = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let host = WorkspaceHost::new(library, fake_builder());
        let (probe, observed) = std::sync::mpsc::channel();
        *host.open_thread_probe.lock().unwrap() = Some(probe);
        let runtime_thread = std::thread::current().id();
        host.open_registered_workspace(root.path(), serve_config("/workspace"))
            .await
            .unwrap();
        let open_thread = observed
            .recv_timeout(std::time::Duration::from_secs(3))
            .unwrap();
        assert_ne!(
            open_thread, runtime_thread,
            "blocking workspace open ran on the runtime thread"
        );
    }

    #[test]
    fn by_root_lookups_canonicalize_only_the_target_outside_the_host_lock() {
        let cfg = tempfile::tempdir().expect("config dir");
        let library = Library::open_at(cfg.path().join("config.toml")).expect("library");
        let host = Arc::new(WorkspaceHost::new(library, fake_builder()));
        for index in 0..3 {
            let root = cfg.path().join(format!("root-{index}"));
            std::fs::create_dir(&root).expect("workspace root");
            let prefix = format!("/workspace-{index}");
            let runtime = HostedWorkspaceRuntime {
                clear_started: false,
                mount_identity: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                holds_workspace: true,
                workspace_metadata_key: None,
                canonical_root: canonical_key(&root),
                root,
                handle: ServeHandle {
                    addr: ([127, 0, 0, 1], 0).into(),
                    prefix: prefix.clone(),
                    token: None,
                },
                artifacts: fake_artifacts(Router::new(), Arc::new(FakeTerminalCell)),
            };
            host.workspaces
                .write()
                .expect("host map")
                .insert(prefix, runtime);
        }
        let observed = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        CANONICAL_KEY_PROBE.with(|probe| {
            let host = Arc::clone(&host);
            let observed = std::rc::Rc::clone(&observed);
            *probe.borrow_mut() = Some(Box::new(move |_| {
                observed
                    .borrow_mut()
                    .push(host.workspaces.try_write().is_err());
            }));
        });
        struct ResetProbe;
        impl Drop for ResetProbe {
            fn drop(&mut self) {
                CANONICAL_KEY_PROBE.with(|probe| *probe.borrow_mut() = None);
            }
        }
        let _reset = ResetProbe;
        let check = |name: &str, lookup: &dyn Fn()| {
            observed.borrow_mut().clear();
            lookup();
            assert_eq!(
                *observed.borrow(),
                vec![false],
                "{name} must canonicalize only the target without the host lock"
            );
        };
        let missing = cfg.path().join("unmounted");
        check("live_workspace", &|| {
            assert!(host.live_workspace(&missing).is_none());
        });
        check("mounted_prefix_for_root", &|| {
            assert!(host.mounted_prefix_for_root(&missing).is_none());
        });
        // A window record's path is looked up by the canonical root it
        // stores, so the window lookups canonicalize nothing at all.
        let check_stored = |name: &str, lookup: &dyn Fn()| {
            observed.borrow_mut().clear();
            lookup();
            assert_eq!(
                *observed.borrow(),
                Vec::<bool>::new(),
                "{name} must look a window's workspace up by its stored key"
            );
        };
        check_stored("tenant_leader", &|| {
            assert!(host
                .tenant_leader(WindowKind::Workspace, Some(&missing.to_string_lossy()))
                .is_none());
        });
        check_stored("workspace_window_live", &|| {
            let _ = host.workspace_window_live(Some(&missing.to_string_lossy()), "w-a");
        });
        let mounted = cfg.path().join("root-0");
        check("mounted prefix match", &|| {
            assert_eq!(
                host.mounted_prefix_for_root(&mounted).as_deref(),
                Some("/workspace-0")
            );
        });
    }

    /// Closing and removing by root canonicalize the caller's path, look the
    /// registry up and unregister it, and each of those touches the
    /// filesystem. None may run on a runtime worker: a slow or cloud-synced
    /// root would stall every tenant that worker serves. The probe on this
    /// thread sees every canonicalization the runtime thread performs or
    /// asks the registry for, and the paths go in through an alias, so the
    /// unmount, the purge and the unregister prove the workspace was found
    /// by it. The close runs both arms: a mounted workspace, and a
    /// registered one still starting, which only the registry lookup can
    /// find.
    ///
    /// Where the alias is, lexically, the root the row stores, it names that
    /// row and the close of the mounted workspace reads its key from the
    /// runtime: that arm has no filesystem work to move and need not hop.
    /// The other two resolve the path or unregister, and must.
    #[tokio::test(flavor = "current_thread")]
    async fn closing_and_removing_by_root_canonicalize_off_the_runtime_thread() {
        let cfg = tempfile::tempdir().expect("config dir");
        let root = tempfile::tempdir().expect("workspace");
        std::fs::create_dir(root.path().join("sub")).expect("alias hop");
        let alias = root.path().join("sub").join("..");
        let library = Library::open_at(cfg.path().join("config.toml")).expect("library");
        library.register_workspace(root.path()).expect("register");
        let host = WorkspaceHost::new(library, fake_builder());
        let store = tempfile::tempdir().expect("store dir");
        let registry = Arc::new(WindowRegistry::open(store.path().join("windows.json")));
        registry.create(
            WindowKind::Workspace,
            Some(root.path().to_string_lossy().into_owned()),
        );
        host.install_window_registry(registry.clone(), "local".into());
        host.open_registered_workspace(root.path(), serve_config("/workspace"))
            .await
            .expect("mount");

        let on_runtime = std::rc::Rc::new(std::cell::RefCell::new(Vec::<&'static str>::new()));
        CANONICAL_KEY_PROBE.with(|probe| {
            let on_runtime = std::rc::Rc::clone(&on_runtime);
            *probe.borrow_mut() = Some(Box::new(move |call| on_runtime.borrow_mut().push(call)));
        });
        struct ResetProbe;
        impl Drop for ResetProbe {
            fn drop(&mut self) {
                CANONICAL_KEY_PROBE.with(|probe| *probe.borrow_mut() = None);
            }
        }
        let _reset = ResetProbe;
        let (probe, pool_hops) = std::sync::mpsc::channel();
        *host.blocking_thread_probe.lock().unwrap() = Some(probe);
        let runtime_thread = std::thread::current().id();
        let reset = || {
            on_runtime.borrow_mut().clear();
            pool_hops.try_iter().count();
        };
        let off_runtime_only = |name: &str| {
            assert_eq!(
                std::mem::take(&mut *on_runtime.borrow_mut()),
                Vec::<&'static str>::new(),
                "{name} canonicalized a workspace key on the runtime thread"
            );
            let hops: Vec<_> = pool_hops.try_iter().collect();
            assert!(
                hops.iter().all(|thread| *thread != runtime_thread),
                "a {name} hop ran on the runtime thread"
            );
            hops.len()
        };
        let names_its_row = {
            let lexical = chan_workspace::paths::lexical_normalize(&alias);
            host.library
                .list_workspaces()
                .iter()
                .any(|row| row.root_path == lexical)
        };

        let outcome = host
            .close_workspace_for_root(&alias, false)
            .await
            .expect("close");
        assert!(
            off_runtime_only("close") > 0 || names_its_row,
            "close did no work on the blocking pool"
        );
        assert_eq!(outcome, WorkspaceLifecycleOutcome::Completed);
        assert!(
            host.mounted_prefix_for_root(root.path()).is_none(),
            "close did not unmount the aliased root"
        );

        // Registered and starting but not mounted: only the registry lookup
        // can tell the close it has something to settle.
        host.mark_workspace_starting(root.path());
        reset();
        let outcome = host
            .close_workspace_for_root(&alias, false)
            .await
            .expect("unmounted close");
        assert!(
            off_runtime_only("unmounted close") > 0,
            "unmounted close did no work on the blocking pool"
        );
        assert_eq!(
            outcome,
            WorkspaceLifecycleOutcome::Completed,
            "the unmounted close did not find the aliased root registered"
        );
        assert_eq!(
            host.workspace_status(root.path()).0,
            WorkspaceStatus::Stopped,
            "the unmounted close did not clear the starting row"
        );

        // A second mount, so removal has a tenant to unmount as well. The
        // mount path's own bookkeeping is not under test here.
        host.open_registered_workspace(root.path(), serve_config("/workspace"))
            .await
            .expect("remount");
        reset();

        let outcome = host
            .remove_workspace_for_root(&alias, false)
            .await
            .expect("remove");
        assert!(
            off_runtime_only("remove") > 0,
            "remove did no work on the blocking pool"
        );
        assert_eq!(outcome, WorkspaceLifecycleOutcome::Completed);
        assert!(
            registry.snapshot().is_empty(),
            "removal did not purge the aliased root's window records"
        );
        assert!(
            host.library().workspace_paths_for(root.path()).is_none(),
            "removal did not unregister the aliased root"
        );
    }

    /// Drop a removal while its `held` hop is parked on the blocking pool,
    /// let the hop finish, and check the removal ended in one of the two
    /// states it may end in. A hop cannot be cancelled, so the pool thread
    /// goes on after the caller is gone. The runtime has one blocking thread,
    /// so a task queued behind the held hop runs only once that hop returns.
    /// The host holds its own handle, as an embedder's does: the hop purges
    /// the window records through it once the caller is gone.
    fn abandon_removal_at(held: RemovalHop) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let cfg = tempfile::tempdir().expect("config dir");
            let root = tempfile::tempdir().expect("workspace");
            let library = Library::open_at(cfg.path().join("config.toml")).expect("library");
            library.register_workspace(root.path()).expect("register");
            let key = canonical_key(root.path());
            let overlay_key = key.to_string_lossy().into_owned();
            let host = Arc::new(WorkspaceHost::new(library, fake_builder()));
            host.install_self();
            let overlay = Arc::new(WorkspaceOverlay::open(cfg.path().join("workspaces.json")));
            overlay.set(&overlay_key, true);
            host.install_workspace_overlay(Arc::clone(&overlay));
            let store = tempfile::tempdir().expect("store dir");
            let registry = Arc::new(WindowRegistry::open(store.path().join("windows.json")));
            registry.create(
                WindowKind::Workspace,
                Some(root.path().to_string_lossy().into_owned()),
            );
            host.install_window_registry(registry.clone(), "local".into());

            let (entered_tx, entered) = std::sync::mpsc::channel();
            let (release, released) = std::sync::mpsc::channel::<()>();
            let entered_tx = Mutex::new(entered_tx);
            let released = Mutex::new(released);
            *host.removal_hop_probe.lock().unwrap() = Some(Arc::new(move |hop| {
                if hop == held {
                    let _ = entered_tx.lock().unwrap().send(());
                    let _ = released
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(5));
                }
            }));
            {
                let removal = host.remove_workspace_for_root(root.path(), false);
                tokio::pin!(removal);
                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    tokio::select! {
                        outcome = &mut removal => {
                            panic!("the removal finished while {held:?} was held: {outcome:?}")
                        }
                        _ = tokio::time::sleep(Duration::from_millis(5)) => {}
                    }
                    if entered.try_recv().is_ok() {
                        break;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "the removal never reached the {held:?} hop"
                    );
                }
            }
            *host.removal_hop_probe.lock().unwrap() = None;
            release.send(()).expect("release the held hop");
            tokio::time::timeout(Duration::from_secs(5), tokio::task::spawn_blocking(|| ()))
                .await
                .expect("the held hop kept its pool thread")
                .expect("pool probe");

            if host.library().workspace_paths_for(root.path()).is_some() {
                assert!(
                    matches!(
                        host.mount_state.lock().unwrap().get(&key),
                        Some(MountState::Error(reason))
                            if reason == "workspace removal cancelled; retry"
                    ),
                    "abandoned at {held:?}: the workspace stayed registered without a retryable row"
                );
                assert!(
                    host.remove_workspace_for_root(root.path(), false)
                        .await
                        .expect("retry")
                        .completed(),
                    "abandoned at {held:?}: the retry did not complete"
                );
                assert!(
                    host.library().workspace_paths_for(root.path()).is_none(),
                    "abandoned at {held:?}: the retry did not unregister the workspace"
                );
            }
            assert!(
                !overlay.entries().iter().any(|row| row.path == overlay_key),
                "abandoned at {held:?}: the workspace was unregistered but its overlay entry survived"
            );
            assert!(
                registry.snapshot().is_empty(),
                "abandoned at {held:?}: the workspace was unregistered but its window records survived"
            );
            assert!(
                !host.mount_state.lock().unwrap().contains_key(&key),
                "abandoned at {held:?}: the workspace was unregistered but kept a mount-state row"
            );
        });
    }

    #[test]
    fn a_removal_abandoned_at_the_unregister_ends_retryable_or_removed() {
        abandon_removal_at(RemovalHop::Unregister);
    }

    /// One hop of a host's closes and removals, held on its blocking thread
    /// until this drops, as a root that has stopped answering holds it,
    /// counting the callers that reach it.
    struct HeldHop {
        entered: tokio::sync::mpsc::UnboundedReceiver<()>,
        count: usize,
        _release: std::sync::mpsc::Sender<()>,
    }

    impl HeldHop {
        fn new(host: &WorkspaceHost, held: RemovalHop) -> Self {
            let (entered_tx, entered) = tokio::sync::mpsc::unbounded_channel();
            let (release, released) = std::sync::mpsc::channel::<()>();
            let released = Mutex::new(released);
            *host.removal_hop_probe.lock().unwrap() = Some(Arc::new(move |hop| {
                if hop == held {
                    let _ = entered_tx.send(());
                    let _ = released
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(30));
                }
            }));
            Self {
                entered,
                count: 0,
                _release: release,
            }
        }

        /// Run `caller` until it answers or reaches the held hop, and drop it
        /// there, as a client that gives up does. `None` for a caller that
        /// reached the hop. Reads no clock, so a caller on a paused one is
        /// driven the same way.
        async fn answer_or_give_up<T>(
            &mut self,
            caller: impl std::future::Future<Output = T>,
        ) -> Option<T> {
            tokio::pin!(caller);
            tokio::select! {
                answer = &mut caller => Some(answer),
                Some(()) = self.entered.recv() => {
                    self.count += 1;
                    None
                }
            }
        }

        /// [`answer_or_give_up`](Self::answer_or_give_up) within ten seconds
        /// of the real clock.
        async fn answer_or_give_up_soon<T>(
            &mut self,
            caller: impl std::future::Future<Output = T>,
        ) -> Option<T> {
            tokio::time::timeout(Duration::from_secs(10), self.answer_or_give_up(caller))
                .await
                .expect("a caller neither answered nor reached the held hop")
        }
    }

    /// A close of a root whose registry row goes by the root's key finds
    /// the row without asking the root, so closes of a root that has
    /// stopped answering whose callers give up leave no thread behind.
    #[tokio::test]
    async fn closes_of_a_registered_root_leave_no_lookup_thread() {
        let cfg = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let host = WorkspaceHost::new(library, fake_builder());
        let mut held = HeldHop::new(&host, RemovalHop::Lookup);
        let mut answers = Vec::new();
        for _ in 0..3 {
            answers.push(
                held.answer_or_give_up_soon(host.close_workspace_for_root(root.path(), false))
                    .await,
            );
        }
        assert_eq!(
            held.count, 0,
            "closes of a registered root each left a registry lookup behind"
        );
        for answer in answers {
            assert!(
                matches!(answer, Some(Ok(WorkspaceLifecycleOutcome::NotFound))),
                "a close of a registered root that is not mounted: {answer:?}"
            );
        }
    }

    /// A close of a path no registry row goes by asks the root which row
    /// it is. A lookup whose caller gave up keeps its thread until the root
    /// answers, and later closes of that root answer that nothing is
    /// mounted without starting another.
    #[tokio::test]
    async fn closes_of_a_root_no_row_goes_by_hold_one_lookup_thread() {
        let cfg = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
        let host = WorkspaceHost::new(library, fake_builder());
        let mut held = HeldHop::new(&host, RemovalHop::Lookup);
        let mut answers = Vec::new();
        for _ in 0..3 {
            answers.push(
                held.answer_or_give_up_soon(host.close_workspace_for_root(root.path(), false))
                    .await,
            );
        }
        assert_eq!(
            held.count, 1,
            "each close whose caller gave up left a registry lookup behind"
        );
        assert!(answers[0].is_none(), "the first close did not ask the root");
        for answer in &answers[1..] {
            assert!(
                matches!(answer, Some(Ok(WorkspaceLifecycleOutcome::NotFound))),
                "a close beside an abandoned lookup: {answer:?}"
            );
        }
    }

    /// Run `scenario` on a current-thread runtime with a live clock, on a
    /// thread of its own. The real-clock outer bound catches a hung scenario;
    /// the shorter inner timeout is meant to report a budget wait first.
    fn on_a_live_clock(
        what: &str,
        scenario: impl std::future::Future<Output = ()> + Send + 'static,
    ) {
        let (done, finished) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("current-thread runtime");
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                runtime.block_on(scenario)
            }));
            let _ = done.send(outcome);
        });
        match finished.recv_timeout(Duration::from_secs(30)) {
            Ok(outcome) => {
                worker.join().expect("scenario thread");
                if let Err(panic) = outcome {
                    std::panic::resume_unwind(panic);
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                panic!("{what} ended without an outcome")
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                panic!("{what} did not end within thirty seconds")
            }
        }
    }

    /// Removals of a root whose unregister has stopped answering, each
    /// after an earlier one's caller gave up, answer still releasing from
    /// that live unregister without waiting for its release budget or
    /// starting another unregister thread.
    #[test]
    fn removals_of_a_registered_root_hold_one_unregister_thread() {
        on_a_live_clock("removals beside an abandoned unregister", async {
            let cfg = tempfile::tempdir().unwrap();
            let root = tempfile::tempdir().unwrap();
            let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
            library.register_workspace(root.path()).unwrap();
            let overlay_key = canonical_key(root.path()).to_string_lossy().into_owned();
            let mut host = WorkspaceHost::new(library, fake_builder());
            // Leave ample time for ordinary key resolution under load while
            // requiring the live-claim answer well before the old budget.
            host.open_release_budget = Duration::from_secs(8);
            let budget = host.open_release_budget;
            let overlay = Arc::new(WorkspaceOverlay::open(cfg.path().join("workspaces.json")));
            host.install_workspace_overlay(Arc::clone(&overlay));
            let store = tempfile::tempdir().unwrap();
            let registry = Arc::new(WindowRegistry::open(store.path().join("windows.json")));
            host.install_window_registry(registry.clone(), "local".into());
            let mut held = HeldHop::new(&host, RemovalHop::Unregister);
            let first = held
                .answer_or_give_up(host.remove_workspace_for_root(root.path(), false))
                .await;
            assert!(
                first.is_none(),
                "fixture: the first removal did not reach its unregister"
            );
            // An on-row and a window, so that a later removal that forgets
            // or purges anything shows it.
            overlay.set(&overlay_key, true);
            registry.create(
                WindowKind::Workspace,
                Some(root.path().to_string_lossy().into_owned()),
            );

            let mut answers = Vec::new();
            for _ in 0..2 {
                answers.push(
                    tokio::time::timeout(
                        budget / 2,
                        host.remove_workspace_for_root(root.path(), false),
                    )
                    .await
                    .expect("a removal waited for half the earlier unregister's release budget"),
                );
            }

            assert_eq!(
                held.count, 1,
                "each removal whose caller gave up left an unregister behind"
            );
            for answer in &answers {
                assert!(
                    matches!(answer, Err(Error::Core(ChanError::WorkspaceAlreadyOpen))),
                    "a removal beside an abandoned unregister: {answer:?}"
                );
            }
            assert_eq!(
                host.workspace_status(root.path()),
                (
                    WorkspaceStatus::Error,
                    Some("workspace is still releasing; retry".into())
                ),
                "the removal's answer is not the row's words"
            );
            // Its close has recorded the off; the row itself stays until an
            // unregister can follow its forget.
            assert!(
                overlay.entries().iter().any(|row| row.path == overlay_key),
                "a removal beside an abandoned unregister forgot the overlay row"
            );
            assert_eq!(
                registry.snapshot().len(),
                1,
                "a removal beside an abandoned unregister purged the window records"
            );
            assert!(
                host.library().workspace_paths_for(root.path()).is_some(),
                "a removal beside an abandoned unregister unregistered the workspace"
            );
        });
    }

    #[test]
    fn canonical_key_strips_verbatim_prefix() {
        // A caller path resolved WITH the Windows `\\?\` verbatim prefix and a
        // runtime root resolved WITHOUT it must collapse to one key, or
        // `chan ps` reads no serving PID and `chan close` finds no mounted
        // runtime. Neither input is a real path on the test host, so both take
        // the normalized fallback; the key must strip the prefix identically to
        // `canonicalize_normalized`, the same helper the registry keys under.
        let prefixed = Path::new(r"\\?\C:\Users\me\proj");
        let plain = Path::new(r"C:\Users\me\proj");
        assert_eq!(canonical_key(prefixed), canonical_key(plain));
        assert_eq!(
            canonical_key(prefixed),
            chan_workspace::paths::canonicalize_normalized(plain)
        );
    }

    fn serve_config(prefix: &str) -> ServeConfig {
        ServeConfig {
            addr: ([127, 0, 0, 1], 0).into(),
            no_token: true,
            prefix: prefix.to_string(),
            idle_timeout: None,
            open_browser: false,
            search_aggression: None,
            verbose: false,
            settings_disabled: false,
        }
    }

    async fn response_json(response: Response) -> serde_json::Value {
        let (parts, body) = response.into_parts();
        assert_eq!(parts.status, StatusCode::OK);
        let bytes = to_bytes(body, 1024 * 1024).await.expect("read body");
        serde_json::from_slice(&bytes).expect("json response")
    }

    /// A minimal `TenantBuilder` standing in for chan-server's route layer:
    /// a tiny router (`/api/workspace` echoes the root, `/api/build-info` 200,
    /// a catch-all SPA fallback like the real layer), a real terminal registry,
    /// and a fake cell that
    /// holds the real `Arc<Workspace>` so the flock-release lifecycle behaves
    /// like the route layer's. Lets the host's dispatch + teardown be unit-
    /// tested in isolation.
    struct FakeBuilder;

    struct GatedWorkspaceBuilder {
        entered: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        release: Arc<tokio::sync::Semaphore>,
    }

    fn fake_builder() -> Arc<dyn TenantBuilder> {
        Arc::new(FakeBuilder)
    }

    #[cfg(unix)]
    fn hold_foreign_lock(lib: &Library, root: &Path) -> chan_workspace::lock::WorkspaceLock {
        let paths = lib.workspace_paths_for(root).expect("workspace paths");
        let lock = chan_workspace::lock::WorkspaceLock::acquire(&paths.lock, root).expect("lock");
        let record = chan_workspace::lock::LockRecord {
            pid: 1,
            path: root
                .canonicalize()
                .unwrap_or_else(|_| root.to_path_buf())
                .to_string_lossy()
                .into_owned(),
            started_at: "2000-01-01T00:00:00Z".to_string(),
        };
        std::fs::write(
            paths.lock.join("writer.lock"),
            serde_json::to_vec(&record).expect("record json"),
        )
        .expect("write foreign lock record");
        lock
    }

    fn fake_registry() -> Arc<crate::terminal_sessions::Registry> {
        fake_registry_at(PathBuf::from("/"))
    }

    fn fake_registry_at(workspace_root: PathBuf) -> Arc<crate::terminal_sessions::Registry> {
        Arc::new(crate::terminal_sessions::Registry::new(
            crate::terminal_sessions::RegistryConfig {
                workspace_root,
                mcp_socket_path: None,
                control_socket: crate::terminal_sessions::ControlSocketEnv::None,
                terminal: crate::config::TerminalConfig::default(),
            },
        ))
    }

    fn fake_artifacts(app: Router, cell: Arc<dyn WorkspaceCellHandle>) -> TenantArtifacts {
        let (shutdown_tx, _rx) = tokio::sync::watch::channel(false);
        let shutdown_tx = Arc::new(shutdown_tx);
        TenantArtifacts {
            app,
            token: None,
            terminal_sessions: fake_registry(),
            tasks: TenantTaskOwner::new(shutdown_tx, Vec::new()),
            prefix: Arc::from(""),
            window_presence: Arc::new(crate::window_presence::WindowPresence::new()),
            window_transfers: Arc::new(crate::window_transfers::WindowTransfers::new()),
            session_registry: Arc::new(crate::session_presence::SessionRegistry::new()),
            pending_window_commands: Arc::new(Default::default()),
            standalone_files: None,
            events_tx: tokio::sync::broadcast::channel(16).0,
            cell,
            keepalive: Box::new(()),
        }
    }

    fn fake_artifacts_with_gated_shutdown(
        entered_tx: tokio::sync::mpsc::UnboundedSender<()>,
        release: Arc<tokio::sync::Semaphore>,
        completed: Arc<std::sync::atomic::AtomicUsize>,
    ) -> TenantArtifacts {
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
        let shutdown_tx = Arc::new(shutdown_tx);
        let task = tokio::spawn(async move {
            let _ = shutdown_rx.changed().await;
            let _ = entered_tx.send(());
            let _permit = release.acquire().await.expect("shutdown release semaphore");
            completed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });
        let mut artifacts = fake_artifacts(Router::new(), Arc::new(FakeTerminalCell));
        artifacts.tasks = TenantTaskOwner::new(shutdown_tx, vec![task]);
        artifacts
    }

    #[test]
    fn window_command_frame_matches_pump_prefix() {
        // The frame MUST start with the exact prefix the /ws pump scans
        // (routes::ws::window_command_target) or it is not routed to the
        // affected window's socket. Fields serialize in declaration order:
        // type, window_id, command, label.
        let discarded = window_command_frame("w-abc", "window_discarded", None).unwrap();
        assert_eq!(
            discarded,
            r#"{"type":"window_command","window_id":"w-abc","command":"window_discarded"}"#,
        );

        let hidden = window_command_frame("w-xyz", "window_hidden", None).unwrap();
        assert_eq!(
            hidden,
            r#"{"type":"window_command","window_id":"w-xyz","command":"window_hidden"}"#,
        );

        let shown = window_command_frame("w-xyz", "window_shown", None).unwrap();
        assert_eq!(
            shown,
            r#"{"type":"window_command","window_id":"w-xyz","command":"window_shown"}"#,
        );

        // The caption rides the same envelope, so the same prefix scan targets
        // it. An empty label is the CLEAR signal and must stay on the wire; only
        // `window_labeled` carries the key.
        let labeled =
            window_command_frame("w-def", "window_labeled", Some("release checks")).unwrap();
        assert_eq!(
            labeled,
            r#"{"type":"window_command","window_id":"w-def","command":"window_labeled","label":"release checks"}"#,
        );
        let cleared = window_command_frame("w-def", "window_labeled", Some("")).unwrap();
        assert_eq!(
            cleared,
            r#"{"type":"window_command","window_id":"w-def","command":"window_labeled","label":""}"#,
        );
    }

    fn nest(prefix: &str, inner: Router) -> Router {
        if prefix.is_empty() {
            inner
        } else {
            Router::new().nest(prefix, inner)
        }
    }

    struct FakeWorkspaceCell(std::sync::Mutex<Option<Arc<Workspace>>>);
    impl WorkspaceCellHandle for FakeWorkspaceCell {
        fn workspace(&self) -> Option<Arc<Workspace>> {
            self.0.lock().ok()?.clone()
        }
        fn cancel_reindex(&self) {}
        fn clear(&self) -> crate::tenant::ClearCell {
            Box::pin(let_go_of_on_the_pool(
                self.0.lock().ok().and_then(|mut ws| ws.take()),
            ))
        }
    }

    /// What a fake cell's clear answers for the workspace it held: the
    /// workspace's drop, which joins its workers, runs on the blocking pool.
    async fn let_go_of_on_the_pool(
        ws: Option<Arc<Workspace>>,
    ) -> Option<(Weak<Workspace>, PathBuf)> {
        let ws = ws?;
        let lock_dir = ws.paths().lock.clone();
        let weak = Arc::downgrade(&ws);
        let _ = tokio::task::spawn_blocking(move || drop(ws)).await;
        Some((weak, lock_dir))
    }

    struct FakeTerminalCell;
    impl WorkspaceCellHandle for FakeTerminalCell {
        fn workspace(&self) -> Option<Arc<Workspace>> {
            None
        }
        fn cancel_reindex(&self) {}
        fn clear(&self) -> crate::tenant::ClearCell {
            Box::pin(std::future::ready(None))
        }
    }

    #[async_trait::async_trait]
    impl TenantBuilder for FakeBuilder {
        async fn build_workspace(
            &self,
            _library: Library,
            workspace: Arc<Workspace>,
            config: &ServeConfig,
            _desktop: DesktopBridge,
            _unserve: UnserveMode,
            _control_identity: Option<String>,
        ) -> Result<TenantArtifacts, Error> {
            let root = workspace.root().to_string_lossy().to_string();
            let inner = Router::new()
                .route(
                    "/api/workspace",
                    axum::routing::get(move || {
                        let root = root.clone();
                        async move { axum::Json(serde_json::json!({ "root": root })) }
                    }),
                )
                .route(
                    "/api/build-info",
                    axum::routing::get(|| async { StatusCode::OK }),
                )
                // Mimic the real route layer's SPA fallback: any non-api GET
                // (including the tenant root `/`) returns the shell, so the
                // tenant-root trailing-slash dispatch is testable.
                .fallback(|| async { (StatusCode::OK, "spa") });
            let cell: Arc<dyn WorkspaceCellHandle> =
                Arc::new(FakeWorkspaceCell(std::sync::Mutex::new(Some(workspace))));
            let mut artifacts = fake_artifacts(nest(&config.prefix, inner), cell);
            if !config.no_token {
                artifacts.token = Some("persistent-test-token".to_string());
            }
            Ok(artifacts)
        }

        async fn build_terminal(
            &self,
            _library: Library,
            config: &ServeConfig,
            _desktop: DesktopBridge,
            _unserve: UnserveMode,
            options: TerminalTenantOptions,
            _control_identity: Option<String>,
        ) -> Result<TenantArtifacts, Error> {
            let inner = Router::new().route(
                "/api/build-info",
                axum::routing::get(|| async { StatusCode::OK }),
            );
            let mut artifacts =
                fake_artifacts(nest(&config.prefix, inner), Arc::new(FakeTerminalCell));
            // Rooted where the PTYs start and running the tenant program, as
            // chan-server's builder does.
            artifacts.terminal_sessions =
                fake_registry_at(terminal_tenant_root(options.cwd.as_deref()));
            artifacts
                .terminal_sessions
                .set_default_program(options.program);
            Ok(artifacts)
        }
    }

    #[async_trait::async_trait]
    impl TenantBuilder for GatedWorkspaceBuilder {
        async fn build_workspace(
            &self,
            library: Library,
            workspace: Arc<Workspace>,
            config: &ServeConfig,
            desktop: DesktopBridge,
            unserve: UnserveMode,
            control_identity: Option<String>,
        ) -> Result<TenantArtifacts, Error> {
            if let Some(entered) = self.entered.lock().expect("entered lock").take() {
                let _ = entered.send(());
            }
            let _permit = self
                .release
                .acquire()
                .await
                .expect("mount release semaphore");
            FakeBuilder
                .build_workspace(
                    library,
                    workspace,
                    config,
                    desktop,
                    unserve,
                    control_identity,
                )
                .await
        }

        async fn build_terminal(
            &self,
            library: Library,
            config: &ServeConfig,
            desktop: DesktopBridge,
            unserve: UnserveMode,
            options: TerminalTenantOptions,
            control_identity: Option<String>,
        ) -> Result<TenantArtifacts, Error> {
            FakeBuilder
                .build_terminal(library, config, desktop, unserve, options, control_identity)
                .await
        }
    }

    #[test]
    fn tunnel_admission_is_independent_of_desktop_window_ops() {
        let cfg = tempfile::tempdir().expect("config dir");
        let library = Library::open_at(cfg.path().join("config.toml")).expect("library");
        let devserver = WorkspaceHost::new(library.clone(), fake_builder());
        assert!(HostControl::hosts_tunnels(&devserver));

        let (window_ops, _rx) = tokio::sync::mpsc::channel(1);
        for window_ops in [Some(window_ops), None] {
            let has_window_ops = window_ops.is_some();
            let bridge = DesktopBridge {
                window_ops,
                ..DesktopBridge::default()
            };
            let embedded =
                WorkspaceHost::with_desktop_bridge(library.clone(), bridge, fake_builder())
                    .without_tunnels();
            assert_eq!(embedded.has_desktop_bridge(), has_window_ops);
            assert!(
                !HostControl::hosts_tunnels(&embedded),
                "an embedded host must refuse tunnels with window ops {has_window_ops}"
            );
        }
    }

    #[tokio::test]
    async fn tunnel_registry_is_shared_across_both_access_paths() {
        // `cs tunnel` registers through the control socket's `Weak<dyn
        // HostControl>`, while the desktop's WebSocket legs attach through the
        // launcher router's direct `Arc<WorkspaceHost>`. Both must land on ONE
        // registry or a registered tunnel is invisible to its own control
        // socket.
        let cfg = tempfile::tempdir().expect("config dir");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        let host = Arc::new(WorkspaceHost::new(lib, fake_builder()));
        let control: Arc<dyn HostControl> = host.clone();
        let spec =
            chan_revtunnel::parse_spec("8080:3000", chan_revtunnel::Proto::Tcp).expect("spec");
        let _registration = control.tunnel_registry().register("tun-wire", &spec);
        assert!(host.tunnel_registry().attach_control("tun-wire").is_ok());
    }

    #[tokio::test]
    async fn host_canonicalizes_tenant_root_trailing_slash() {
        // A tenant nests at its slug, and axum's nest serves
        // `/blog` and `/blog/<rest>` but 404s the EXACT `/blog/` -- yet `/blog/`
        // is the canonical open URL (the SPA's `base: "./"` needs the trailing
        // slash). host_dispatch fixes it: `/blog/` serves the root, `/blog`
        // 308s to `/blog/`.
        let cfg = tempfile::tempdir().expect("config dir");
        let root = tempfile::tempdir().expect("workspace");
        std::fs::write(root.path().join("note.md"), "# n\n").expect("write");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        lib.register_workspace(root.path()).expect("register");
        let host = Arc::new(WorkspaceHost::new(lib.clone(), fake_builder()));
        host.open_registered_workspace(root.path(), serve_config("/blog"))
            .await
            .expect("open");
        let app = host.router();

        let status = |uri: &'static str| {
            let app = app.clone();
            async move {
                app.oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                    .await
                    .unwrap()
            }
        };

        // `/blog/` (the canonical root) serves the SPA shell (the fallback).
        assert_eq!(status("/blog/").await.status(), StatusCode::OK);
        // Deep tenant paths are untouched by the canonicalization.
        assert_eq!(
            status("/blog/api/build-info").await.status(),
            StatusCode::OK
        );
        assert_eq!(status("/blog/anything").await.status(), StatusCode::OK);

        // Bare `/blog` 308-redirects to the canonical `/blog/` (preserving query).
        let bare = status("/blog").await;
        assert_eq!(bare.status(), StatusCode::PERMANENT_REDIRECT);
        assert_eq!(bare.headers()["location"], "/blog/");
        let bare_q = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/blog?t=tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bare_q.status(), StatusCode::PERMANENT_REDIRECT);
        assert_eq!(bare_q.headers()["location"], "/blog/?t=tok");

        // `/blog/` with a query is rewritten to the bare prefix (keeping query)
        // so the nest serves the root -- still 200, not a 404.
        assert_eq!(status("/blog/?t=tok").await.status(), StatusCode::OK);

        // An unmounted path still 404s (no tenant owns it).
        assert_eq!(status("/nope/").await.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn host_root_fallback_covers_only_unmatched_prefixes() {
        // The launcher root fallback answers ONLY paths no tenant prefix owns.
        // An unknown path UNDER a mounted prefix stays with the tenant (its own
        // SPA fallback), never the launcher: host_dispatch hands each request
        // to exactly one router, so the launcher fallback cannot bleed into
        // tenant misses regardless of axum's nest fallback-inheritance
        // semantics.
        let cfg = tempfile::tempdir().expect("config dir");
        let root = tempfile::tempdir().expect("workspace");
        std::fs::write(root.path().join("note.md"), "# n\n").expect("write");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        lib.register_workspace(root.path()).expect("register");
        let host = Arc::new(WorkspaceHost::new(lib.clone(), fake_builder()));
        host.open_registered_workspace(root.path(), serve_config("/blog"))
            .await
            .expect("open");
        host.install_root_fallback(
            Router::new().fallback(|| async { (StatusCode::OK, "launcher") }),
        );
        let app = host.router();

        let body_of = |uri: &'static str| {
            let app = app.clone();
            async move {
                let response = app
                    .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK, "{uri}");
                let bytes = to_bytes(response.into_body(), 1024 * 1024)
                    .await
                    .expect("read body");
                String::from_utf8(bytes.to_vec()).expect("utf8 body")
            }
        };

        // Unknown paths under the mounted prefix: the tenant's own fallback.
        assert_eq!(body_of("/blog/nonexistent").await, "spa");
        assert_eq!(body_of("/blog/api/nonexistent").await, "spa");
        // Unknown paths outside every prefix: the installed root fallback.
        assert_eq!(body_of("/nonexistent").await, "launcher");
        assert_eq!(body_of("/").await, "launcher");
    }

    /// The root fallback an embedder installs holds the host, as the launcher
    /// router does. The host holds that fallback only while one of its
    /// routers exists, so that it does not keep itself alive: a second router
    /// keeps the fallback when the first is dropped, a host with no router
    /// left answers 404 at the root until the next install, and the host's
    /// last handle frees it.
    #[tokio::test]
    async fn a_root_fallback_that_holds_the_host_is_let_go_with_the_last_router() {
        let cfg = tempfile::tempdir().expect("config dir");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        let host = Arc::new(WorkspaceHost::new(lib, fake_builder()));
        let launcher = |host: &Arc<WorkspaceHost>| {
            let host = Arc::clone(host);
            Router::new().fallback(move || {
                let library_id = host.library_id().to_owned();
                async move { (StatusCode::OK, library_id) }
            })
        };
        let root_status = |app: &Router| {
            let app = app.clone();
            async move {
                app.oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
                    .await
                    .unwrap()
                    .status()
            }
        };

        host.install_root_fallback(launcher(&host));
        let first = Arc::clone(&host).router();
        let second = Arc::clone(&host).router();
        assert_eq!(root_status(&first).await, StatusCode::OK);
        drop(first);
        assert_eq!(
            root_status(&second).await,
            StatusCode::OK,
            "a router of the host is left, and the fallback with it"
        );
        drop(second);

        let third = Arc::clone(&host).router();
        assert_eq!(
            root_status(&third).await,
            StatusCode::NOT_FOUND,
            "the host kept the fallback after its last router was dropped"
        );
        host.install_root_fallback(launcher(&host));
        assert_eq!(
            root_status(&third).await,
            StatusCode::OK,
            "an install after the routers were dropped did not take"
        );
        drop(third);

        let freed = Arc::downgrade(&host);
        drop(host);
        assert!(
            freed.upgrade().is_none(),
            "the host outlived its last handle, held by the fallback it had installed"
        );
    }

    /// A host that cannot read its map of mounted workspaces, because a
    /// panic under the map's write guard poisoned it, answers the request in
    /// the refusal envelope: a JSON object whose `error` is the sentence.
    #[tokio::test]
    async fn a_poisoned_workspace_map_answers_in_the_refusal_envelope() {
        let cfg = tempfile::tempdir().expect("config dir");
        let root = tempfile::tempdir().expect("workspace");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        lib.register_workspace(root.path()).expect("register");
        let host = Arc::new(WorkspaceHost::new(lib.clone(), fake_builder()));
        host.open_registered_workspace(root.path(), serve_config("/blog"))
            .await
            .expect("open");
        host.install_root_fallback(
            Router::new().fallback(|| async { (StatusCode::OK, "launcher") }),
        );
        let poisoner = Arc::clone(&host);
        let poisoned = std::thread::spawn(move || {
            let _guard = poisoner.workspaces.write().unwrap();
            panic!("fixture: poison the host's workspace map");
        })
        .join();
        assert!(poisoned.is_err(), "fixture: the poisoning thread returned");
        assert!(
            host.workspaces.is_poisoned(),
            "fixture: the map is not poisoned"
        );

        let response = host
            .router()
            .oneshot(
                Request::builder()
                    .uri("/blog/api/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let content_type = response
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .map(|value| value.to_str().expect("ascii content type").to_owned());
        let body = to_bytes(response.into_body(), 1024 * 1024)
            .await
            .expect("read body");
        assert_eq!(
            (
                status,
                content_type.as_deref(),
                String::from_utf8_lossy(&body).as_ref()
            ),
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Some("application/json"),
                r#"{"error":"config: workspace host lock poisoned"}"#
            )
        );
    }

    #[tokio::test]
    async fn host_routes_requests_to_the_matching_workspace_prefix() {
        let cfg = tempfile::tempdir().expect("config dir");
        let root_a = tempfile::tempdir().expect("workspace a");
        let root_b = tempfile::tempdir().expect("workspace b");
        std::fs::write(root_a.path().join("a.md"), "# A\n").expect("write a");
        std::fs::write(root_b.path().join("b.md"), "# B\n").expect("write b");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        lib.register_workspace(root_a.path()).expect("register a");
        lib.register_workspace(root_b.path()).expect("register b");
        let host = Arc::new(WorkspaceHost::new(lib.clone(), fake_builder()));

        host.open_registered_workspace(root_a.path(), serve_config("/a"))
            .await
            .expect("open a");
        host.open_registered_workspace(root_b.path(), serve_config("/b"))
            .await
            .expect("open b");

        let app = host.router();
        let a = response_json(
            app.clone()
                .oneshot(
                    Request::builder()
                        .uri("/a/api/workspace")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        let b = response_json(
            app.oneshot(
                Request::builder()
                    .uri("/b/api/workspace")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
        )
        .await;

        // Hosted roots carry the crate's normalized canonical form, which
        // strips the Windows verbatim prefix std's canonicalize returns.
        let root_a = chan_workspace::paths::canonicalize_normalized(root_a.path());
        let root_b = chan_workspace::paths::canonicalize_normalized(root_b.path());
        assert_eq!(a["root"], root_a.to_string_lossy().as_ref());
        assert_eq!(b["root"], root_b.to_string_lossy().as_ref());
    }

    #[tokio::test]
    async fn host_close_workspace_removes_the_route() {
        let cfg = tempfile::tempdir().expect("config dir");
        let root = tempfile::tempdir().expect("workspace");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        lib.register_workspace(root.path()).expect("register");
        let host = Arc::new(WorkspaceHost::new(lib.clone(), fake_builder()));
        host.open_registered_workspace(root.path(), serve_config("/workspace"))
            .await
            .expect("open");
        let app = host.clone().router();

        assert!(host
            .close_workspace("/workspace", false)
            .await
            .expect("close")
            .completed());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/workspace/api/workspace")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn host_workspace_status_tracks_mount_lifecycle() {
        // The launcher reads `workspace_status` for each row: `stopped` when
        // unmounted, `running` once mounted, back to `stopped` after close. The
        // running `workspaces` map is authoritative for `running`.
        let cfg = tempfile::tempdir().expect("config dir");
        let root = tempfile::tempdir().expect("workspace");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        lib.register_workspace(root.path()).expect("register");
        let host = Arc::new(WorkspaceHost::new(lib.clone(), fake_builder()));

        assert_eq!(
            host.workspace_status(root.path()),
            (WorkspaceStatus::Stopped, None)
        );

        host.open_registered_workspace(root.path(), serve_config("/workspace"))
            .await
            .expect("open");
        assert_eq!(
            host.workspace_status(root.path()),
            (WorkspaceStatus::Running, None)
        );

        assert!(host
            .close_workspace("/workspace", false)
            .await
            .expect("close")
            .completed());
        assert_eq!(
            host.workspace_status(root.path()),
            (WorkspaceStatus::Stopped, None)
        );
    }

    #[test]
    fn workspace_status_locked_wire_tag_is_pinned() {
        assert_eq!(
            serde_json::to_string(&WorkspaceStatus::Locked).expect("serialize"),
            r#""locked""#
        );
        assert_eq!(
            serde_json::from_str::<WorkspaceStatus>(r#""locked""#).expect("deserialize"),
            WorkspaceStatus::Locked
        );
    }

    #[test]
    fn workspace_status_unknown_wire_tag_is_pinned() {
        assert_eq!(
            serde_json::to_string(&WorkspaceStatus::Unknown).expect("serialize"),
            r#""unknown""#
        );
        assert_eq!(
            serde_json::from_str::<WorkspaceStatus>(r#""unknown""#).expect("deserialize"),
            WorkspaceStatus::Unknown
        );
    }

    /// A writer lock the probe cannot open is reported as `unknown` with the
    /// probe's reason, never as `locked`: an unopenable lock file, as under
    /// file descriptor exhaustion, establishes nothing about another holder.
    /// The same root then reports `locked` once a real foreign holder takes
    /// the lock, so the two states are pinned apart on one fixture and a
    /// probe that answered `unknown` for everything would fail here. A
    /// directory at the lock path makes the open fail deterministically,
    /// including for root, which ignores permission bits.
    #[cfg(unix)]
    #[tokio::test]
    async fn host_workspace_status_reports_an_unprobeable_lock_as_unknown_not_locked() {
        let cfg = tempfile::tempdir().expect("config dir");
        let root = tempfile::tempdir().expect("workspace");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        lib.register_workspace(root.path()).expect("register");
        let host = Arc::new(WorkspaceHost::new(lib.clone(), fake_builder()));
        let paths = lib
            .workspace_paths_for(root.path())
            .expect("workspace paths");
        let blocker = paths.lock.join("writer.lock");
        std::fs::create_dir_all(&blocker).expect("block the lock file with a directory");

        let (status, reason) = host.workspace_status(root.path());
        assert_eq!(status, WorkspaceStatus::Unknown);
        let reason = reason.expect("an unknown row carries the probe's reason");
        assert!(
            reason.contains("writer.lock"),
            "the reason must name the lock file it could not open: {reason}"
        );

        std::fs::remove_dir(&blocker).expect("unblock the lock file");
        let _foreign = hold_foreign_lock(&lib, root.path());
        assert_eq!(
            host.workspace_status(root.path()),
            (WorkspaceStatus::Locked, None)
        );
    }

    #[tokio::test]
    async fn host_workspace_status_surfaces_starting_and_error() {
        // The transient overlay drives `starting` (mount in flight) and `error`
        // (last mount failed) -- the two states the running `workspaces` map
        // can't express. A turn-off clears a non-mounted errored row to stopped.
        let cfg = tempfile::tempdir().expect("config dir");
        let root = tempfile::tempdir().expect("workspace");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        lib.register_workspace(root.path()).expect("register");
        let host = Arc::new(WorkspaceHost::new(lib.clone(), fake_builder()));

        host.mark_mount_starting(root.path());
        assert_eq!(
            host.workspace_status(root.path()),
            (WorkspaceStatus::Starting, None)
        );

        host.mark_mount_error(root.path(), "open failed".into());
        assert_eq!(
            host.workspace_status(root.path()),
            (WorkspaceStatus::Error, Some("open failed".to_string()))
        );

        host.clear_workspace_lifecycle(root.path());
        assert_eq!(
            host.workspace_status(root.path()),
            (WorkspaceStatus::Stopped, None)
        );
    }

    #[tokio::test]
    async fn host_workspace_status_surfaces_closing_and_removing() {
        let cfg = tempfile::tempdir().expect("config dir");
        let root = tempfile::tempdir().expect("workspace");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        lib.register_workspace(root.path()).expect("register");
        let host = Arc::new(WorkspaceHost::new(lib.clone(), fake_builder()));

        host.mark_mount_closing_by_keys(&[canonical_key(root.path())]);
        assert_eq!(
            host.workspace_status(root.path()),
            (WorkspaceStatus::Closing, None)
        );

        host.mark_mount_removing_by_key(&canonical_key(root.path()));
        assert_eq!(
            host.workspace_status(root.path()),
            (WorkspaceStatus::Removing, None)
        );
    }

    #[tokio::test]
    async fn host_workspace_status_running_overrides_stale_overlay() {
        // `running` (presence in the workspaces map) wins over a stale `starting`
        // overlay entry, so a row never spins while it is actually served.
        let cfg = tempfile::tempdir().expect("config dir");
        let root = tempfile::tempdir().expect("workspace");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        lib.register_workspace(root.path()).expect("register");
        let host = Arc::new(WorkspaceHost::new(lib.clone(), fake_builder()));

        host.open_registered_workspace(root.path(), serve_config("/workspace"))
            .await
            .expect("open");
        // Force a stale overlay entry behind the running mount; running must win.
        host.mount_state
            .lock()
            .unwrap()
            .insert(canonical_key(root.path()), MountState::Starting);
        assert_eq!(
            host.workspace_status(root.path()),
            (WorkspaceStatus::Running, None)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn host_workspace_status_reports_foreign_lock_until_release() {
        let cfg = tempfile::tempdir().expect("config dir");
        let root = tempfile::tempdir().expect("workspace");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        lib.register_workspace(root.path()).expect("register");
        let host = Arc::new(WorkspaceHost::new(lib.clone(), fake_builder()));

        let foreign = hold_foreign_lock(&lib, root.path());
        assert_eq!(
            host.workspace_status(root.path()),
            (WorkspaceStatus::Locked, None)
        );

        drop(foreign);
        assert_eq!(
            host.workspace_status(root.path()),
            (WorkspaceStatus::Stopped, None)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn workspace_locked_mount_clears_starting_overlay() {
        let cfg = tempfile::tempdir().expect("config dir");
        let root = tempfile::tempdir().expect("workspace");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        lib.register_workspace(root.path()).expect("register");
        let host = Arc::new(WorkspaceHost::new(lib.clone(), fake_builder()));

        let foreign = hold_foreign_lock(&lib, root.path());
        let err = host
            .open_registered_workspace(root.path(), serve_config("/workspace"))
            .await
            .expect_err("foreign lock");
        assert!(matches!(err, Error::Core(ChanError::WorkspaceLocked)));
        assert_eq!(
            host.workspace_status(root.path()),
            (WorkspaceStatus::Locked, None)
        );

        drop(foreign);
        assert_eq!(
            host.workspace_status(root.path()),
            (WorkspaceStatus::Stopped, None)
        );
    }

    /// A mount that meets the root's writer lock held with no record to
    /// read, as a status probe holds it for a moment, takes the lock once it
    /// is let go: a writer-lock hold with no record names nobody.
    ///
    /// The holder lets go once it has twice found the admission lock taken,
    /// which an acquire holds for as long as it waits out a hold with no
    /// record, so the hold is never over before the open has met it. It has
    /// a clock: the holder has to see the open and let go inside the
    /// acquire's bound.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_mount_beside_an_unrecorded_hold_of_the_writer_lock_mounts() {
        use rustix::fs::{flock, FlockOperation};
        use std::sync::atomic::{AtomicBool, Ordering};

        let cfg = tempfile::tempdir().expect("config dir");
        let root = tempfile::tempdir().expect("workspace");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        lib.register_workspace(root.path()).expect("register");
        let host = Arc::new(WorkspaceHost::new(lib.clone(), fake_builder()));

        let lock_dir = lib
            .workspace_paths_for(root.path())
            .expect("workspace paths")
            .lock;
        std::fs::create_dir_all(&lock_dir).expect("lock dir");
        let lock_file = |name: &str| {
            std::fs::OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .open(lock_dir.join(name))
                .expect("lock file")
        };
        let writer = lock_file("writer.lock");
        flock(&writer, FlockOperation::NonBlockingLockExclusive).expect("hold the writer lock");
        let admission = lock_file("writer.admission");
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let holder = std::thread::spawn(move || {
            let mut taken = 0;
            let met = loop {
                match flock(&admission, FlockOperation::NonBlockingLockExclusive) {
                    Ok(()) => {
                        flock(&admission, FlockOperation::Unlock).expect("give admission back");
                        taken = 0;
                    }
                    Err(error) if error == rustix::io::Errno::WOULDBLOCK => taken += 1,
                    Err(error) => panic!("trying the admission lock: {error}"),
                }
                if taken == 2 {
                    break true;
                }
                if stopped.load(Ordering::SeqCst) {
                    break false;
                }
                std::thread::sleep(Duration::from_millis(1));
            };
            flock(&writer, FlockOperation::Unlock).expect("let the writer lock go");
            met
        });

        let mounted = host
            .open_registered_workspace(root.path(), serve_config("/workspace"))
            .await;
        stop.store(true, Ordering::SeqCst);
        let met = holder.join().expect("the holder thread");
        assert!(
            mounted.is_ok(),
            "a mount beside an unrecorded hold of the writer lock was refused: {:?}",
            mounted.as_ref().err()
        );
        assert!(met, "fixture: the mount never met the held writer lock");
        assert!(
            host.is_root_mounted(root.path()),
            "the mount beside an unrecorded hold left no runtime"
        );
    }

    #[tokio::test]
    async fn host_close_workspace_releases_handle_for_immediate_reopen() {
        let cfg = tempfile::tempdir().expect("config dir");
        let root = tempfile::tempdir().expect("workspace");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        lib.register_workspace(root.path()).expect("register");
        let host = Arc::new(WorkspaceHost::new(lib.clone(), fake_builder()));

        host.open_registered_workspace(root.path(), serve_config("/first"))
            .await
            .expect("open first");
        assert!(host
            .close_workspace("/first", false)
            .await
            .expect("close first")
            .completed());

        host.open_registered_workspace(root.path(), serve_config("/second"))
            .await
            .expect("reopen after close");
    }

    #[tokio::test]
    async fn off_filters_windows_from_feed_but_preserves_them_for_on_restore() {
        // Turning a workspace OFF must HIDE its windows from the live feed
        // but PRESERVE the persisted records so turning it back ON
        // restores them. A terminal window is never workspace-gated. Only FORGET
        // purges (covered by `forget_purges_the_workspaces_windows`).
        let cfg = tempfile::tempdir().expect("config dir");
        let root = tempfile::tempdir().expect("workspace");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        let row = lib.register_workspace(root.path()).expect("register");
        let host = Arc::new(WorkspaceHost::new(lib.clone(), fake_builder()));
        host.open_registered_workspace(root.path(), serve_config("/workspace"))
            .await
            .expect("open");

        let store = tempfile::tempdir().expect("store dir");
        let registry = Arc::new(WindowRegistry::open(store.path().join("windows.json")));
        // Every mint site stores a root the workspace's runtime goes by, its
        // canonical root or the registry row's root, and the feed matches it
        // lexically; this record stores the row's root. The tempdir's own
        // spelling is only an alias of it wherever the temp path is not
        // canonical, as on macOS behind the `/var` symlink.
        let ws = registry.create(
            WindowKind::Workspace,
            Some(row.root_path.to_string_lossy().into_owned()),
        );
        let term = registry.create(WindowKind::Terminal, None);
        host.install_window_registry(registry.clone(), "local".into());

        let feed_ids = || {
            host.assemble_window_records()
                .into_iter()
                .map(|r| r.window_id)
                .collect::<Vec<_>>()
        };
        // Mounted: both the workspace window and the terminal are in the feed.
        assert!(feed_ids().contains(&ws.window_id) && feed_ids().contains(&term.window_id));

        // OFF: the workspace window is FILTERED from the live feed, the terminal
        // is unaffected, and the record is STILL persisted in the registry.
        assert!(host
            .close_workspace("/workspace", false)
            .await
            .expect("close")
            .completed());
        assert!(
            !feed_ids().contains(&ws.window_id),
            "off workspace window is hidden from the live feed"
        );
        assert!(feed_ids().contains(&term.window_id), "terminal unaffected");
        assert!(
            registry
                .snapshot()
                .iter()
                .any(|r| r.window_id == ws.window_id),
            "off PRESERVES the record (not purged) so ON can restore it"
        );

        // ON: re-mount → the workspace window re-appears in the feed.
        host.open_registered_workspace(root.path(), serve_config("/workspace"))
            .await
            .expect("reopen");
        assert!(
            feed_ids().contains(&ws.window_id),
            "ON re-includes the preserved window record"
        );
    }

    #[tokio::test]
    async fn forget_purges_the_workspaces_windows() {
        // FORGET (remove) is the only path that purges the records -- unlike OFF,
        // they do not come back.
        let cfg = tempfile::tempdir().expect("config dir");
        let root = tempfile::tempdir().expect("workspace");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        lib.register_workspace(root.path()).expect("register");
        let host = Arc::new(WorkspaceHost::new(lib.clone(), fake_builder()));
        host.open_registered_workspace(root.path(), serve_config("/workspace"))
            .await
            .expect("open");

        let store = tempfile::tempdir().expect("store dir");
        let registry = Arc::new(WindowRegistry::open(store.path().join("windows.json")));
        registry.create(
            WindowKind::Workspace,
            Some(root.path().to_string_lossy().into_owned()),
        );
        host.install_window_registry(registry.clone(), "local".into());
        assert_eq!(registry.snapshot().len(), 1);

        assert!(host
            .remove_workspace_for_root(root.path(), false)
            .await
            .expect("forget")
            .completed());
        assert!(
            registry.snapshot().is_empty(),
            "forget purges the window record"
        );
    }

    /// Remove a relinked root by the folder it resolves to, as the desktop's
    /// forget names it, beside one window stored under the root its registry
    /// row stores, where the launcher and the desktop store its windows.
    /// Answers the removal and the windows left.
    #[cfg(unix)]
    async fn remove_a_relinked_root_with_a_window(
        mounted: bool,
    ) -> (
        Result<WorkspaceLifecycleOutcome, Error>,
        Vec<PersistedWindow>,
    ) {
        let (host, _overlay, stored, canonical, dirs) = relinked_host();
        let windows = Arc::new(WindowRegistry::open(dirs[0].path().join("windows.json")));
        host.install_window_registry(Arc::clone(&windows), "local".into());
        if mounted {
            host.open_registered_workspace(&stored, serve_config("/ws"))
                .await
                .expect("mount the relinked root");
        }
        windows.create(
            WindowKind::Workspace,
            Some(stored.to_string_lossy().into_owned()),
        );
        let outcome = host.remove_workspace_for_root(&canonical, false).await;
        (outcome, windows.snapshot())
    }

    /// A removal of a mounted relinked root by the folder it resolves to
    /// purges the windows stored under the root its row stores.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_removal_of_a_mounted_relinked_root_purges_the_windows_under_its_rows_root() {
        let (outcome, left) = remove_a_relinked_root_with_a_window(true).await;
        assert!(
            matches!(outcome, Ok(WorkspaceLifecycleOutcome::Completed)),
            "fixture: the removal did not remove the workspace: {outcome:?}"
        );
        assert!(
            left.is_empty(),
            "the removal left a window stored under the row's root: {left:?}"
        );
    }

    /// The same for a relinked root that is not mounted.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_removal_of_a_relinked_root_not_mounted_purges_the_windows_under_its_rows_root() {
        let (outcome, left) = remove_a_relinked_root_with_a_window(false).await;
        assert!(
            matches!(outcome, Ok(WorkspaceLifecycleOutcome::Completed)),
            "fixture: the removal did not remove the workspace: {outcome:?}"
        );
        assert!(
            left.is_empty(),
            "the removal left a window stored under the row's root: {left:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mount_root_check_leaves_routing_unlocked() {
        // A hang guard, not a latency bound: setup, mount and close perform real I/O.
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let cfg = tempfile::tempdir().unwrap();
            let root = tempfile::tempdir().unwrap();
            let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
            library.register_workspace(root.path()).unwrap();
            let host = Arc::new(WorkspaceHost::new(library, fake_builder()));
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            *host.root_check_probe.lock().unwrap() = Some(RootCheckProbe {
                entered: entered_tx,
                release: release_rx,
            });
            let mounting_host = host.clone();
            let mounting_root = root.path().to_path_buf();
            let mount = tokio::spawn(async move {
                mounting_host
                    .open_registered_workspace(mounting_root, serve_config("/workspace"))
                    .await
            });
            entered_rx.await.unwrap();
            let readable = host.workspaces.try_read().is_ok();
            if readable {
                assert!(host.mounted_prefixes().unwrap().is_empty());
            }
            release_tx.send(()).unwrap();
            mount.await.unwrap().unwrap();
            assert!(readable, "root validation holds the routing map write lock");
            host.close_workspace("/workspace", false).await.unwrap();
        })
        .await
        .unwrap();
    }

    struct RacingWorkspaceBuilder {
        barrier: tokio::sync::Barrier,
        stopped: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl TenantBuilder for RacingWorkspaceBuilder {
        async fn build_workspace(
            &self,
            _library: Library,
            _workspace: Arc<Workspace>,
            _config: &ServeConfig,
            _desktop: DesktopBridge,
            _unserve: UnserveMode,
            _control_identity: Option<String>,
        ) -> Result<TenantArtifacts, Error> {
            let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
            let stopped = self.stopped.clone();
            let task = tokio::spawn(async move {
                shutdown_rx.changed().await.unwrap();
                stopped.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            });
            let mut artifacts = fake_artifacts(Router::new(), Arc::new(FakeTerminalCell));
            artifacts.tasks = TenantTaskOwner::new(Arc::new(shutdown_tx), vec![task]);
            self.barrier.wait().await;
            Ok(artifacts)
        }

        async fn build_terminal(
            &self,
            _library: Library,
            _config: &ServeConfig,
            _desktop: DesktopBridge,
            _unserve: UnserveMode,
            _options: TerminalTenantOptions,
            _control_identity: Option<String>,
        ) -> Result<TenantArtifacts, Error> {
            unreachable!("workspace-only test")
        }
    }

    async fn mount_publication_race(same_root: bool) {
        // A hang guard, not a latency bound: both workspace opens perform real I/O.
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let cfg = tempfile::tempdir().unwrap();
            let first_root = tempfile::tempdir().unwrap();
            let second_root = tempfile::tempdir().unwrap();
            let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
            library.register_workspace(first_root.path()).unwrap();
            library.register_workspace(second_root.path()).unwrap();
            let first_workspace = library.open_workspace(first_root.path()).unwrap();
            let second_workspace = if same_root {
                first_workspace.clone()
            } else {
                library.open_workspace(second_root.path()).unwrap()
            };
            let stopped = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let host = WorkspaceHost::new(
                library,
                Arc::new(RacingWorkspaceBuilder {
                    barrier: tokio::sync::Barrier::new(2),
                    stopped: stopped.clone(),
                }),
            );
            let (first, second) = tokio::join!(
                host.open_workspace(first_workspace, serve_config("/first")),
                host.open_workspace(
                    second_workspace,
                    serve_config(if same_root { "/second" } else { "/first" })
                ),
            );
            assert_eq!(
                usize::from(first.is_ok()) + usize::from(second.is_ok()),
                1,
                "one mount must lose the publication race"
            );
            let failure = first.as_ref().err().or(second.as_ref().err()).unwrap();
            assert!(
                failure.to_string().contains(if same_root {
                    "workspace already mounted"
                } else {
                    "workspace prefix already mounted"
                }),
                "{failure}"
            );
            assert_eq!(
                stopped.load(std::sync::atomic::Ordering::SeqCst),
                1,
                "losing runtime must finish shutdown before returning"
            );
            let mounted = first.or(second).unwrap();
            host.close_workspace(&mounted.prefix, false).await.unwrap();
            assert_eq!(stopped.load(std::sync::atomic::Ordering::SeqCst), 2);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn mount_publication_rechecks_prefix_and_joins_the_loser() {
        mount_publication_race(false).await;
    }

    #[tokio::test]
    async fn mount_publication_rechecks_canonical_root() {
        mount_publication_race(true).await;
    }

    /// A builder for the publication checks the last shutdown sweep closes.
    /// It counts the tenants it builds, and each tenant's task counts a stop
    /// only when the runtime's shutdown signals it, never when the task is
    /// aborted. A terminal build waits for the test once it is entered.
    #[derive(Default)]
    struct SweepBuilder {
        built: std::sync::atomic::AtomicUsize,
        stopped: Arc<std::sync::atomic::AtomicUsize>,
        terminal_gate: tokio::sync::Mutex<
            Option<(
                tokio::sync::oneshot::Sender<()>,
                tokio::sync::oneshot::Receiver<()>,
            )>,
        >,
    }

    impl SweepBuilder {
        fn artifacts(&self) -> TenantArtifacts {
            self.built.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
            let stopped = self.stopped.clone();
            let task = tokio::spawn(async move {
                if shutdown_rx.changed().await.is_ok() {
                    // An abort lands at this yield, so only a shutdown that
                    // joins the task gets past it.
                    tokio::task::yield_now().await;
                    stopped.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
            });
            let mut artifacts = fake_artifacts(Router::new(), Arc::new(FakeTerminalCell));
            artifacts.tasks = TenantTaskOwner::new(Arc::new(shutdown_tx), vec![task]);
            artifacts
        }

        fn built(&self) -> usize {
            self.built.load(std::sync::atomic::Ordering::SeqCst)
        }

        fn stopped(&self) -> usize {
            self.stopped.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl TenantBuilder for SweepBuilder {
        async fn build_workspace(
            &self,
            _library: Library,
            _workspace: Arc<Workspace>,
            _config: &ServeConfig,
            _desktop: DesktopBridge,
            _unserve: UnserveMode,
            _control_identity: Option<String>,
        ) -> Result<TenantArtifacts, Error> {
            Ok(self.artifacts())
        }

        async fn build_terminal(
            &self,
            _library: Library,
            _config: &ServeConfig,
            _desktop: DesktopBridge,
            _unserve: UnserveMode,
            _options: TerminalTenantOptions,
            _control_identity: Option<String>,
        ) -> Result<TenantArtifacts, Error> {
            let artifacts = self.artifacts();
            if let Some((entered, release)) = self.terminal_gate.lock().await.take() {
                let _ = entered.send(());
                let _ = release.await;
            }
            Ok(artifacts)
        }
    }

    /// A host over one registered root, with its builder.
    fn sweep_host() -> (
        Arc<WorkspaceHost>,
        Arc<SweepBuilder>,
        Arc<Workspace>,
        [tempfile::TempDir; 2],
    ) {
        let cfg = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let workspace = library.open_workspace(root.path()).unwrap();
        let builder = Arc::new(SweepBuilder::default());
        let host = Arc::new(WorkspaceHost::new(library, builder.clone()));
        (host, builder, workspace, [cfg, root])
    }

    fn assert_shutting_down(refused: Result<HostedWorkspace, Error>) {
        let error = refused.expect_err("a publication after the last sweep succeeded");
        assert!(
            error.to_string().contains("shutting down"),
            "the refusal does not say the host is shutting down: {error}"
        );
    }

    /// A workspace mount that starts after the last shutdown sweep is refused
    /// before it builds a tenant.
    #[tokio::test]
    async fn a_mount_after_the_last_sweep_builds_nothing() {
        let (host, builder, workspace, _dirs) = sweep_host();
        host.shutdown_all().await.unwrap();
        assert_shutting_down(host.open_workspace(workspace, serve_config("/late")).await);
        assert_eq!(builder.built(), 0, "a mount built a tenant after the sweep");
    }

    /// A workspace mount built before the last shutdown sweep, still checking
    /// its root when the sweep runs, is refused at publication and shuts its
    /// runtime down before it reports the refusal.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_mount_built_before_the_last_sweep_shuts_its_runtime_down() {
        let (host, builder, workspace, _dirs) = sweep_host();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *host.root_check_probe.lock().unwrap() = Some(RootCheckProbe {
            entered: entered_tx,
            release: release_rx,
        });
        let mounting = host.clone();
        let mount = tokio::spawn(async move {
            mounting
                .open_workspace(workspace, serve_config("/late"))
                .await
        });
        // Tenant setup can be delayed by the executor; the bound covers the
        // shutdown sweep and refusal once the root check holds publication.
        entered_rx.await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            assert_eq!(builder.built(), 1, "fixture: the mount did not build");
            host.shutdown_all().await.unwrap();
            release_tx.send(()).unwrap();
            assert_shutting_down(mount.await.unwrap());
            assert_eq!(
                builder.stopped(),
                1,
                "the refused runtime was not shut down before the refusal"
            );
            assert!(host.mounted_prefixes().unwrap().is_empty());
        })
        .await
        .unwrap();
    }

    /// A terminal tenant that starts after the last shutdown sweep is refused
    /// before it builds a tenant.
    #[tokio::test]
    async fn a_terminal_tenant_after_the_last_sweep_builds_nothing() {
        let (host, builder, _workspace, _dirs) = sweep_host();
        host.shutdown_all().await.unwrap();
        assert_shutting_down(
            host.open_terminal_session_with_command(serve_config("/terminal"), None, None)
                .await,
        );
        assert_eq!(
            builder.built(),
            0,
            "a terminal built a tenant after the sweep"
        );
    }

    /// A host over one registered workspace whose root moved under a symlink
    /// after it was registered, with an overlay holding its row on under the
    /// stored root, as the launcher's on and the desktop's snapshot write it.
    /// Returns the stored root and the canonical key it resolves to now.
    #[cfg(unix)]
    fn relinked_host() -> (
        Arc<WorkspaceHost>,
        Arc<WorkspaceOverlay>,
        PathBuf,
        PathBuf,
        [tempfile::TempDir; 2],
    ) {
        use std::os::unix::fs::symlink;
        let cfg = tempfile::tempdir().unwrap();
        let holder = tempfile::tempdir().unwrap();
        let parent = holder.path().join("parent");
        std::fs::create_dir_all(parent.join("ws")).unwrap();
        let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
        let stored = library
            .register_workspace(&parent.join("ws"))
            .unwrap()
            .root_path;
        let moved = holder.path().join("moved");
        std::fs::rename(&parent, &moved).unwrap();
        symlink(&moved, &parent).unwrap();
        let canonical = chan_workspace::paths::canonicalize_normalized(&stored);
        assert_ne!(canonical, stored, "fixture: the root did not relink");
        let host = Arc::new(WorkspaceHost::new(library, fake_builder()));
        let overlay = Arc::new(WorkspaceOverlay::open(cfg.path().join("workspaces.json")));
        overlay.set(&stored.to_string_lossy(), true);
        host.install_workspace_overlay(Arc::clone(&overlay));
        (host, overlay, stored, canonical, [cfg, holder])
    }

    /// Register a second workspace with `host`, at a folder named as
    /// [`relinked_host`]'s root is, so pointing that root's parent link at
    /// the returned holder makes the root the relinked row stores resolve to
    /// this workspace's folder. Returns the root this row stores.
    #[cfg(unix)]
    fn another_workspace(host: &WorkspaceHost) -> (PathBuf, tempfile::TempDir) {
        let holder = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(holder.path().join("ws")).unwrap();
        let root = host
            .library
            .register_workspace(&holder.path().join("ws"))
            .unwrap()
            .root_path;
        (root, holder)
    }

    /// Point the link that is `stored`'s parent at `onto`, so `stored`
    /// resolves to the folder of its name under `onto`.
    #[cfg(unix)]
    fn relink(stored: &Path, onto: &Path) {
        let link = stored.parent().expect("the linked parent");
        std::fs::remove_file(link).expect("unlink the parent");
        std::os::unix::fs::symlink(onto, link).expect("point the parent elsewhere");
    }

    /// Whether a registry row of `host` stores `root`.
    #[cfg(unix)]
    fn registered(host: &WorkspaceHost, root: &Path) -> bool {
        host.library
            .list_workspaces()
            .iter()
            .any(|row| row.root_path == root)
    }

    /// Assert that a removal or a close of another workspace left the one
    /// at `other` registered, on and with its window.
    #[cfg(unix)]
    fn assert_left_whole(
        host: &WorkspaceHost,
        overlay: &WorkspaceOverlay,
        windows: &WindowRegistry,
        other: &Path,
        outcome: &impl std::fmt::Debug,
    ) {
        let path = other.to_string_lossy().into_owned();
        assert!(
            registered(host, other),
            "another workspace was unregistered: {outcome:?}"
        );
        assert!(
            windows
                .snapshot()
                .iter()
                .any(|row| row.workspace_path.as_deref() == Some(path.as_str())),
            "another workspace's window was removed: {outcome:?}"
        );
        assert!(
            overlay.on_paths().contains(&path),
            "another workspace was turned off: {outcome:?}"
        );
    }

    /// A [`relinked_host`] whose root was pointed at another registered
    /// workspace's folder, as the launcher, the devserver and a restore
    /// meet it.
    #[cfg(unix)]
    struct RelinkedOnto {
        host: Arc<WorkspaceHost>,
        overlay: Arc<WorkspaceOverlay>,
        windows: Arc<WindowRegistry>,
        /// The root the relinked row stores.
        stored: PathBuf,
        /// The folder that root resolved to before it was pointed elsewhere.
        canonical: PathBuf,
        /// The root the other workspace's row stores.
        other: PathBuf,
        /// The folder the other workspace is mounted from.
        other_folder: PathBuf,
        _dirs: ([tempfile::TempDir; 2], tempfile::TempDir),
    }

    #[cfg(unix)]
    impl RelinkedOnto {
        /// Mount the relinked root when `mounted`, register another
        /// workspace, mounted when `other_mounted`, with its row on and one
        /// window, and point the relinked root's parent link at it. With
        /// `other_relinked`, the other workspace's own root moved under a
        /// symlink before it was mounted, so its row goes by a root that is
        /// not its folder, and only its runtime goes by that folder.
        async fn new(mounted: bool, other_mounted: bool, other_relinked: bool) -> Self {
            let (host, overlay, stored, canonical, dirs) = relinked_host();
            let windows = Arc::new(WindowRegistry::open(dirs[0].path().join("windows.json")));
            host.install_window_registry(Arc::clone(&windows), "local".into());
            let other_holder = tempfile::tempdir().unwrap();
            let (other, onto) = if other_relinked {
                let parent = other_holder.path().join("parent");
                std::fs::create_dir_all(parent.join("ws")).unwrap();
                let other = host
                    .library
                    .register_workspace(&parent.join("ws"))
                    .unwrap()
                    .root_path;
                let moved = other_holder.path().join("moved");
                let link = other.parent().expect("the other root's parent");
                std::fs::rename(link, &moved).expect("move the other root's parent");
                std::os::unix::fs::symlink(&moved, link).expect("link the other root's parent");
                (other, moved)
            } else {
                std::fs::create_dir_all(other_holder.path().join("ws")).unwrap();
                let other = host
                    .library
                    .register_workspace(&other_holder.path().join("ws"))
                    .unwrap()
                    .root_path;
                (other, other_holder.path().to_path_buf())
            };
            let other_folder = chan_workspace::paths::canonicalize_normalized(&other);
            if mounted {
                host.open_registered_workspace(&stored, serve_config("/ws"))
                    .await
                    .expect("mount the relinked root");
            }
            if other_mounted {
                host.open_registered_workspace(&other, serve_config("/other"))
                    .await
                    .expect("mount the other workspace");
            }
            overlay.set(&other.to_string_lossy(), true);
            windows.create(
                WindowKind::Workspace,
                Some(other.to_string_lossy().into_owned()),
            );
            relink(&stored, &onto);
            assert_eq!(
                chan_workspace::paths::canonicalize_normalized(&stored),
                other_folder,
                "fixture: the stored root does not resolve to the other workspace"
            );
            Self {
                host,
                overlay,
                windows,
                stored,
                canonical,
                other,
                other_folder,
                _dirs: (dirs, other_holder),
            }
        }

        /// Assert that a removal answered `outcome` removed the relinked
        /// workspace and left the other one whole, mounted when `mounted`.
        fn assert_removed_it_alone(
            &self,
            other_mounted: bool,
            outcome: &Result<WorkspaceLifecycleOutcome, Error>,
        ) {
            if other_mounted {
                assert!(
                    self.host.mounted_root(&self.other_folder).is_some(),
                    "the removal closed another workspace: {outcome:?}"
                );
            }
            assert_left_whole(
                &self.host,
                &self.overlay,
                &self.windows,
                &self.other,
                outcome,
            );
            assert!(
                self.host.mounted_root(&self.canonical).is_none(),
                "the removal left the workspace it names mounted: {outcome:?}"
            );
            assert!(
                !registered(&self.host, &self.stored),
                "the removal left the workspace it names registered: {outcome:?}"
            );
            assert!(
                matches!(outcome, Ok(WorkspaceLifecycleOutcome::Completed)),
                "the removal did not answer that it removed the workspace: {outcome:?}"
            );
        }

        /// Assert that a close answered `outcome` took the relinked
        /// workspace down when it was `mounted`, left it registered with no
        /// row on, and left the other one whole, mounted when
        /// `other_mounted`.
        fn assert_closed_it_alone(
            &self,
            mounted: bool,
            other_mounted: bool,
            outcome: &Result<WorkspaceLifecycleOutcome, Error>,
        ) {
            if other_mounted {
                assert!(
                    self.host.mounted_root(&self.other_folder).is_some(),
                    "the close closed another workspace: {outcome:?}"
                );
            }
            assert_left_whole(
                &self.host,
                &self.overlay,
                &self.windows,
                &self.other,
                outcome,
            );
            assert!(
                self.host.mounted_root(&self.canonical).is_none(),
                "the close left the workspace it names mounted: {outcome:?}"
            );
            assert!(
                registered(&self.host, &self.stored),
                "the close unregistered the workspace it names: {outcome:?}"
            );
            assert_eq!(
                self.overlay.on_paths(),
                vec![self.other.to_string_lossy().into_owned()],
                "the close left the workspace it names on: {outcome:?}"
            );
            let expected = if mounted {
                WorkspaceLifecycleOutcome::Completed
            } else {
                WorkspaceLifecycleOutcome::NotFound
            };
            assert!(
                matches!(outcome, Ok(answer) if *answer == expected),
                "the close did not answer {expected:?}: {outcome:?}"
            );
        }
    }

    /// A user's off of a relinked root that is not mounted, called with the
    /// stored root as the launcher's off route calls it, leaves no on-row
    /// under either spelling, so no reader of the on rows brings it back.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_off_of_a_relinked_root_leaves_no_on_row() {
        let (host, overlay, stored, _canonical, _dirs) = relinked_host();
        host.close_workspace_for_root(&stored, false).await.unwrap();
        assert_eq!(
            overlay.on_paths(),
            Vec::<String>::new(),
            "an on-row survived the off"
        );
    }

    /// The same for a relinked root that is mounted: the close records off
    /// under both spellings.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_off_of_a_mounted_relinked_root_leaves_no_on_row() {
        let (host, overlay, stored, _canonical, _dirs) = relinked_host();
        host.open_registered_workspace(&stored, serve_config("/ws"))
            .await
            .expect("mount the relinked root");
        assert!(
            host.close_workspace_for_root(&stored, false)
                .await
                .unwrap()
                .completed(),
            "fixture: the close did not take the mount down"
        );
        assert_eq!(
            overlay.on_paths(),
            Vec::<String>::new(),
            "an on-row survived the off"
        );
    }

    /// Turned back on after an off, as the launcher's on route writes its
    /// row under the stored root, a relinked root reads on.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_relinked_root_turned_off_and_on_again_reads_on() {
        let (host, overlay, stored, _canonical, _dirs) = relinked_host();
        host.close_workspace_for_root(&stored, false).await.unwrap();
        overlay.set(&stored.to_string_lossy(), true);
        assert_eq!(
            overlay.on_paths(),
            vec![stored.to_string_lossy().into_owned()],
            "the relinked root turned on again does not read on"
        );
    }

    /// A forget of a relinked root leaves no overlay row under either
    /// spelling, so nothing is restored, or fails to restore, next start.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_forget_of_a_relinked_root_leaves_no_overlay_row() {
        let (host, overlay, stored, _canonical, _dirs) = relinked_host();
        assert!(host
            .remove_workspace_for_root(&stored, false)
            .await
            .unwrap()
            .completed());
        assert_eq!(overlay.entries(), Vec::new(), "a row survived the forget");
    }

    /// A removal by the folder a workspace was mounted from, after the root
    /// its row stores was pointed at another registered workspace's folder,
    /// as the desktop's forget names it, unregisters the workspace it closed
    /// and leaves the other one whole.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_removal_by_the_folder_of_a_root_relinked_onto_another_workspace_unregisters_its_row()
    {
        let (host, overlay, stored, canonical, dirs) = relinked_host();
        let (other, other_holder) = another_workspace(&host);
        let windows = Arc::new(WindowRegistry::open(dirs[0].path().join("windows.json")));
        host.install_window_registry(Arc::clone(&windows), "local".into());
        host.open_registered_workspace(&stored, serve_config("/ws"))
            .await
            .expect("mount the relinked root");
        host.open_registered_workspace(&other, serve_config("/other"))
            .await
            .expect("mount the other workspace");
        overlay.set(&other.to_string_lossy(), true);
        windows.create(
            WindowKind::Workspace,
            Some(other.to_string_lossy().into_owned()),
        );
        relink(&stored, other_holder.path());
        assert_eq!(
            chan_workspace::paths::canonicalize_normalized(&stored),
            other,
            "fixture: the stored root does not resolve to the other workspace"
        );

        let outcome = host.remove_workspace_for_root(&canonical, false).await;

        assert!(
            host.mounted_root(&other).is_some(),
            "the removal closed another workspace: {outcome:?}"
        );
        assert_left_whole(&host, &overlay, &windows, &other, &outcome);
        assert!(
            host.mounted_root(&canonical).is_none(),
            "the removal left the workspace it names mounted: {outcome:?}"
        );
        assert!(
            !registered(&host, &stored),
            "the removal left the workspace it closed registered: {outcome:?}"
        );
        assert!(
            matches!(outcome, Ok(WorkspaceLifecycleOutcome::Completed)),
            "the removal did not answer that it removed the workspace: {outcome:?}"
        );
    }

    /// A removal by the folder a workspace was mounted from, after the root
    /// its row stores stopped resolving, unregisters the workspace it closed.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_removal_by_the_folder_of_a_mounted_root_that_resolves_nowhere_unregisters_it() {
        let (host, _overlay, stored, canonical, _dirs) = relinked_host();
        host.open_registered_workspace(&stored, serve_config("/ws"))
            .await
            .expect("mount the relinked root");
        std::fs::remove_file(stored.parent().expect("the linked parent"))
            .expect("unlink the parent");
        assert!(
            std::fs::canonicalize(&stored).is_err(),
            "fixture: the stored root still resolves"
        );

        let outcome = host.remove_workspace_for_root(&canonical, false).await;

        assert!(
            host.mounted_root(&canonical).is_none(),
            "the removal left the workspace it names mounted: {outcome:?}"
        );
        assert!(
            !registered(&host, &stored),
            "the removal left the workspace it closed registered: {outcome:?}"
        );
        assert!(
            matches!(outcome, Ok(WorkspaceLifecycleOutcome::Completed)),
            "the removal did not answer that it removed the workspace: {outcome:?}"
        );
    }

    /// A removal by the root a workspace's row stores, as the launcher's
    /// delete and the devserver's forget name it, after that root was pointed
    /// at another registered workspace's folder while the workspace was
    /// mounted, removes that workspace and leaves the other one whole.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_removal_by_the_stored_root_of_a_mounted_root_relinked_onto_another_workspace_leaves_that_workspace(
    ) {
        let fixture = RelinkedOnto::new(true, true, false).await;
        let outcome = fixture
            .host
            .remove_workspace_for_root(&fixture.stored, false)
            .await;
        fixture.assert_removed_it_alone(true, &outcome);
    }

    /// The same for a workspace that is not mounted, beside another that is
    /// not mounted either: the other workspace's row goes by the folder the
    /// stored root resolves to.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_removal_by_the_stored_root_of_a_root_relinked_onto_another_row_leaves_that_row() {
        let fixture = RelinkedOnto::new(false, false, false).await;
        let outcome = fixture
            .host
            .remove_workspace_for_root(&fixture.stored, false)
            .await;
        fixture.assert_removed_it_alone(false, &outcome);
    }

    /// The same for a workspace that is not mounted, beside another whose
    /// own root moved under a symlink and which is mounted: only its runtime
    /// goes by the folder the stored root resolves to.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_removal_by_the_stored_root_of_a_root_relinked_onto_another_runtime_leaves_that_runtime(
    ) {
        let fixture = RelinkedOnto::new(false, true, true).await;
        let outcome = fixture
            .host
            .remove_workspace_for_root(&fixture.stored, false)
            .await;
        fixture.assert_removed_it_alone(true, &outcome);
    }

    /// A removal by the root a mounted workspace's row stores, after that
    /// root stopped resolving, closes and unregisters the workspace.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_removal_by_the_stored_root_of_a_mounted_root_that_resolves_nowhere_removes_it() {
        let (host, _overlay, stored, canonical, _dirs) = relinked_host();
        host.open_registered_workspace(&stored, serve_config("/ws"))
            .await
            .expect("mount the relinked root");
        std::fs::remove_file(stored.parent().expect("the linked parent"))
            .expect("unlink the parent");
        assert!(
            std::fs::canonicalize(&stored).is_err(),
            "fixture: the stored root still resolves"
        );

        let outcome = host.remove_workspace_for_root(&stored, false).await;

        assert!(
            host.mounted_root(&canonical).is_none(),
            "the removal left the workspace it names mounted: {outcome:?}"
        );
        assert!(
            !registered(&host, &stored),
            "the removal left the workspace it names registered: {outcome:?}"
        );
        assert!(
            matches!(outcome, Ok(WorkspaceLifecycleOutcome::Completed)),
            "the removal did not answer that it removed the workspace: {outcome:?}"
        );
    }

    /// The same for a workspace that is not mounted.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_removal_by_the_stored_root_of_a_root_that_resolves_nowhere_removes_it() {
        let (host, _overlay, stored, _canonical, _dirs) = relinked_host();
        std::fs::remove_file(stored.parent().expect("the linked parent"))
            .expect("unlink the parent");
        assert!(
            std::fs::canonicalize(&stored).is_err(),
            "fixture: the stored root still resolves"
        );

        let outcome = host.remove_workspace_for_root(&stored, false).await;

        assert!(
            !registered(&host, &stored),
            "the removal left the workspace it names registered: {outcome:?}"
        );
        assert!(
            matches!(outcome, Ok(WorkspaceLifecycleOutcome::Completed)),
            "the removal did not answer that it removed the workspace: {outcome:?}"
        );
    }

    /// A close by the root a workspace's row stores, as the launcher's off
    /// names it, after that root was pointed at another registered
    /// workspace's folder while the workspace was mounted, takes that
    /// workspace down and leaves the other one whole.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_close_by_the_stored_root_of_a_mounted_root_relinked_onto_another_workspace_leaves_that_workspace(
    ) {
        let fixture = RelinkedOnto::new(true, true, false).await;
        let outcome = fixture
            .host
            .close_workspace_for_root(&fixture.stored, false)
            .await;
        fixture.assert_closed_it_alone(true, true, &outcome);
    }

    /// The same for a workspace that is not mounted, beside another that is
    /// not mounted either: the off is recorded under the row the close
    /// names, and the other workspace's row, which goes by the folder the
    /// stored root resolves to, stays on.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_close_by_the_stored_root_of_a_root_relinked_onto_another_row_leaves_that_row() {
        let fixture = RelinkedOnto::new(false, false, false).await;
        let outcome = fixture
            .host
            .close_workspace_for_root(&fixture.stored, false)
            .await;
        fixture.assert_closed_it_alone(false, false, &outcome);
    }

    /// The same for a workspace that is not mounted, beside another whose
    /// own root moved under a symlink and which is mounted: only its runtime
    /// goes by the folder the stored root resolves to, and it stays mounted.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_close_by_the_stored_root_of_a_root_relinked_onto_another_runtime_leaves_that_runtime(
    ) {
        let fixture = RelinkedOnto::new(false, true, true).await;
        let outcome = fixture
            .host
            .close_workspace_for_root(&fixture.stored, false)
            .await;
        fixture.assert_closed_it_alone(false, true, &outcome);
    }

    /// A close by the root a mounted workspace's row stores, after that
    /// root stopped resolving, takes the workspace down and leaves no
    /// on-row.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_close_by_the_stored_root_of_a_mounted_root_that_resolves_nowhere_takes_it_down() {
        let (host, overlay, stored, canonical, _dirs) = relinked_host();
        host.open_registered_workspace(&stored, serve_config("/ws"))
            .await
            .expect("mount the relinked root");
        std::fs::remove_file(stored.parent().expect("the linked parent"))
            .expect("unlink the parent");
        assert!(
            std::fs::canonicalize(&stored).is_err(),
            "fixture: the stored root still resolves"
        );

        let outcome = host.close_workspace_for_root(&stored, false).await;

        assert!(
            host.mounted_root(&canonical).is_none(),
            "the close left the workspace it names mounted: {outcome:?}"
        );
        assert_eq!(
            overlay.on_paths(),
            Vec::<String>::new(),
            "an on-row survived the off: {outcome:?}"
        );
        assert!(
            matches!(outcome, Ok(WorkspaceLifecycleOutcome::Completed)),
            "the close did not answer that it took the workspace down: {outcome:?}"
        );
    }

    /// A close by a path no registry row stores goes by the key the path
    /// resolves to: a second link to a mounted relinked root's folder takes
    /// that workspace down and leaves no on-row.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_close_by_a_path_no_row_stores_goes_by_the_key_it_resolves_to() {
        let (host, overlay, stored, canonical, dirs) = relinked_host();
        host.open_registered_workspace(&stored, serve_config("/ws"))
            .await
            .expect("mount the relinked root");
        let link = dirs[1].path().join("second");
        std::os::unix::fs::symlink(canonical.parent().expect("the folder's parent"), &link)
            .expect("link the folder's parent a second time");
        let named = link.join("ws");
        assert!(
            named != stored && named != canonical,
            "fixture: the second link is a spelling the registry or the runtime holds"
        );

        let outcome = host.close_workspace_for_root(&named, false).await;

        assert!(
            host.mounted_root(&canonical).is_none(),
            "the close left the workspace its path resolves to mounted: {outcome:?}"
        );
        assert_eq!(
            overlay.on_paths(),
            Vec::<String>::new(),
            "an on-row survived the off: {outcome:?}"
        );
        assert!(
            matches!(outcome, Ok(WorkspaceLifecycleOutcome::Completed)),
            "the close did not answer that it took the workspace down: {outcome:?}"
        );
    }

    /// Asked by the path it resolves to now, which `chan close` and the
    /// desktop's handoff send, a relinked root's row goes by neither of its
    /// stored keys: a close and a removal find it by asking the root, and
    /// record the off, or forget the overlay, under both spellings.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_close_and_a_removal_of_a_relinked_root_by_its_new_path_leave_no_row_on() {
        let (host, overlay, _stored, canonical, _dirs) = relinked_host();
        host.close_workspace_for_root(&canonical, false)
            .await
            .unwrap();
        assert_eq!(
            overlay.on_paths(),
            Vec::<String>::new(),
            "an on-row survived the off by the new path"
        );
        assert!(host
            .remove_workspace_for_root(&canonical, false)
            .await
            .unwrap()
            .completed());
        assert_eq!(
            overlay.entries(),
            Vec::new(),
            "a row survived the forget by the new path"
        );
    }

    /// Beside a lookup of a relinked root whose caller gave up, a second
    /// close by the root's new path answers that nothing is mounted and
    /// records nothing, and a removal answers that the workspace is still
    /// releasing and forgets nothing: neither can learn the row's stored
    /// root, under which its on-row is kept.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_close_and_a_removal_beside_an_abandoned_lookup_record_nothing() {
        let (host, overlay, stored, canonical, _dirs) = relinked_host();
        let mut held = HeldHop::new(&host, RemovalHop::Lookup);
        let first = held
            .answer_or_give_up_soon(host.close_workspace_for_root(&canonical, false))
            .await;
        let second = held
            .answer_or_give_up_soon(host.close_workspace_for_root(&canonical, false))
            .await;
        let removal = held
            .answer_or_give_up_soon(host.remove_workspace_for_root(&canonical, false))
            .await;
        assert_eq!(
            held.count, 1,
            "a close or a removal beside an abandoned lookup asked the root again"
        );
        assert!(first.is_none(), "the first close did not ask the root");
        assert!(
            matches!(second, Some(Ok(WorkspaceLifecycleOutcome::NotFound))),
            "a second close beside an abandoned lookup: {second:?}"
        );
        assert!(
            matches!(
                removal,
                Some(Err(Error::Core(ChanError::WorkspaceAlreadyOpen)))
            ),
            "a removal beside an abandoned lookup: {removal:?}"
        );
        assert_eq!(
            overlay
                .entries()
                .into_iter()
                .map(|row| (row.path, row.desired_on))
                .collect::<Vec<_>>(),
            vec![(stored.to_string_lossy().into_owned(), true)],
            "a close or a removal beside an abandoned lookup wrote an overlay row"
        );
        assert_eq!(
            host.workspace_status(&canonical),
            (
                WorkspaceStatus::Error,
                Some("workspace is still releasing; retry".into())
            ),
            "the removal's answer is not the row's words"
        );
        assert_eq!(
            host.library().list_workspaces().len(),
            1,
            "a removal beside an abandoned lookup unregistered the workspace"
        );
    }

    /// The launcher's off and delete pass a relinked root's stored root,
    /// which of the row's keys only the path as given matches while the
    /// row's cached path is that root: its closes and its removal find the
    /// row in memory and ask the root nothing, however many of their
    /// callers give up.
    #[cfg(unix)]
    #[tokio::test]
    async fn closes_of_a_relinked_root_by_its_stored_root_start_no_lookup() {
        let (host, _overlay, stored, _canonical, _dirs) = relinked_host();
        let mut held = HeldHop::new(&host, RemovalHop::Lookup);
        let mut closes = Vec::new();
        for _ in 0..3 {
            closes.push(
                held.answer_or_give_up_soon(host.close_workspace_for_root(&stored, false))
                    .await,
            );
        }
        let removal = held
            .answer_or_give_up_soon(host.remove_workspace_for_root(&stored, false))
            .await;
        assert_eq!(
            held.count, 0,
            "a close or a removal of a relinked root by its stored root asked the root"
        );
        for close in closes {
            assert!(
                matches!(close, Some(Ok(WorkspaceLifecycleOutcome::NotFound))),
                "a close of a relinked root that is not mounted: {close:?}"
            );
        }
        assert!(
            matches!(removal, Some(Ok(WorkspaceLifecycleOutcome::Completed))),
            "a removal of a relinked root by its stored root: {removal:?}"
        );
    }

    /// An open of a root whose unregister is outstanding, its caller gone,
    /// does not read the root's registry row: it waits for the registry-write
    /// permit inside its release budget, then answers as for an owner that
    /// has not released, with no filesystem open dispatched and the row in
    /// the retry state.
    #[tokio::test]
    async fn an_open_beside_an_abandoned_unregister_answers_still_releasing() {
        let cfg = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let mut host = WorkspaceHost::new(library, fake_builder());
        host.open_release_budget = Duration::from_millis(40);
        let mut held = HeldHop::new(&host, RemovalHop::Unregister);
        let removal = held
            .answer_or_give_up_soon(host.remove_workspace_for_root(root.path(), false))
            .await;
        assert!(
            removal.is_none(),
            "fixture: the removal did not reach its unregister"
        );
        let (opened, opening) = std::sync::mpsc::channel();
        *host.open_thread_probe.lock().unwrap() = Some(opened);

        let refused = tokio::time::timeout(
            Duration::from_secs(10),
            host.open_or_get_registered_workspace(root.path(), serve_config("/ws")),
        )
        .await
        .expect("an open beside an abandoned unregister did not answer");
        assert!(
            matches!(refused, Err(Error::Core(ChanError::WorkspaceAlreadyOpen))),
            "an open beside an abandoned unregister: {refused:?}"
        );
        assert!(
            opening.try_recv().is_err(),
            "the open dispatched its filesystem open beside an outstanding unregister"
        );
        assert_eq!(
            host.workspace_status(root.path()),
            (
                WorkspaceStatus::Error,
                Some("workspace is still releasing; retry".into())
            ),
            "the refused open's answer is not the row's words"
        );
        assert!(host.mounted_prefixes().unwrap().is_empty());
    }

    /// Wait until the open running as `mount` holds the mount permit of
    /// `key`, where it waits for an outstanding registry write, or has
    /// answered, then leave a dispatch time to show.
    async fn at_the_registry_gate<T>(
        host: &WorkspaceHost,
        key: &Path,
        mount: &tokio::task::JoinHandle<T>,
    ) {
        let mount_permit = (key.to_path_buf(), RootCall::Mount);
        tokio::time::timeout(Duration::from_secs(10), async {
            while !mount.is_finished() && host.root_calls.try_lock(&mount_permit).is_some() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("fixture: the open neither answered nor took its mount permit");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    /// An open that finds a registry write of its root outstanding, as a
    /// registration's blocking call holds the permit, waits with its mount
    /// starting and no filesystem open dispatched, and opens once the write
    /// returns inside the budget.
    #[tokio::test]
    async fn an_open_waits_for_a_registry_write_that_returns_inside_its_budget() {
        let cfg = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let mut host = WorkspaceHost::new(library, fake_builder());
        // The write is released by the test, so keep the budget far above
        // any wait on a loaded runner.
        host.open_release_budget = Duration::from_secs(60);
        let host = Arc::new(host);
        let key = canonical_key(root.path());
        let write = host
            .root_calls
            .lock(&(key.clone(), RootCall::RegistryWrite))
            .await;
        let (opened, opening) = std::sync::mpsc::channel();
        *host.open_thread_probe.lock().unwrap() = Some(opened);
        let mounting = Arc::clone(&host);
        let mounting_root = root.path().to_path_buf();
        let mount = tokio::spawn(async move {
            mounting
                .open_or_get_registered_workspace(mounting_root, serve_config("/ws"))
                .await
        });
        at_the_registry_gate(&host, &key, &mount).await;
        assert!(
            opening.try_recv().is_err(),
            "the open dispatched its filesystem open beside an outstanding registry write"
        );
        assert!(
            !mount.is_finished(),
            "the open answered beside an outstanding registry write"
        );
        assert_eq!(
            host.workspace_status(root.path()),
            (WorkspaceStatus::Starting, None),
            "an open waiting for a registry write does not read starting"
        );

        drop(write);
        let mounted = tokio::time::timeout(Duration::from_secs(10), mount)
            .await
            .expect("the open did not answer once the write returned")
            .unwrap()
            .expect("the open mounts once the write has returned");
        assert_eq!(mounted.prefix, "/ws");
        assert!(
            opening.try_recv().is_ok(),
            "fixture: the mount ran no filesystem open"
        );
        host.close_workspace_for_root(root.path(), false)
            .await
            .unwrap();
    }

    /// An open that waited out an unregister of its root reads the registry
    /// after it: the row is gone, so the open answers that the root is not
    /// registered and mounts nothing.
    #[tokio::test]
    async fn an_open_that_waited_for_an_unregister_finds_no_row() {
        let cfg = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let mut host = WorkspaceHost::new(library, fake_builder());
        host.open_release_budget = Duration::from_secs(60);
        let host = Arc::new(host);
        let key = canonical_key(root.path());
        let mut held = HeldHop::new(&host, RemovalHop::Unregister);
        let removal = held
            .answer_or_give_up_soon(host.remove_workspace_for_root(root.path(), false))
            .await;
        assert!(
            removal.is_none(),
            "fixture: the removal did not reach its unregister"
        );
        let mounting = Arc::clone(&host);
        let mounting_root = root.path().to_path_buf();
        let mount = tokio::spawn(async move {
            mounting
                .open_or_get_registered_workspace(mounting_root, serve_config("/ws"))
                .await
        });
        at_the_registry_gate(&host, &key, &mount).await;
        assert!(
            !mount.is_finished(),
            "the open answered beside an outstanding unregister"
        );

        drop(held);
        let answer = tokio::time::timeout(Duration::from_secs(10), mount)
            .await
            .expect("the open did not answer once the unregister returned")
            .unwrap();
        assert!(
            matches!(
                answer,
                Err(Error::Core(ChanError::WorkspaceNotRegistered(_)))
            ),
            "an open after the unregister it waited for: {answer:?}"
        );
        assert!(host.mounted_prefixes().unwrap().is_empty());
        assert!(
            host.library().workspace_paths_for(root.path()).is_none(),
            "the unregister the open waited for kept the row"
        );
    }

    /// A removal holds its registry-write permit under the key of the
    /// workspace it names. For a root mounted before its parent moved under
    /// a symlink that is the runtime's key from the mount, the root the row
    /// stores, while an open of that root goes by the key it resolves to
    /// now. The open waits under the keys its row stores as well, so it
    /// dispatches no filesystem open beside that removal's unregister.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_open_of_a_relinked_root_waits_for_the_unregister_of_its_row() {
        use std::os::unix::fs::symlink;
        let cfg = tempfile::tempdir().unwrap();
        let holder = tempfile::tempdir().unwrap();
        let parent = holder.path().join("parent");
        std::fs::create_dir_all(parent.join("ws")).unwrap();
        let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
        let stored = library
            .register_workspace(&parent.join("ws"))
            .unwrap()
            .root_path;
        let mut host = WorkspaceHost::new(library, fake_builder());
        host.open_release_budget = Duration::from_millis(40);
        host.open_or_get_registered_workspace(&stored, serve_config("/ws"))
            .await
            .expect("fixture: the mount before the relink");
        let moved = holder.path().join("moved");
        std::fs::rename(&parent, &moved).unwrap();
        symlink(&moved, &parent).unwrap();
        assert_ne!(
            canonical_key(&stored),
            stored,
            "fixture: the root did not relink"
        );

        let mut held = HeldHop::new(&host, RemovalHop::Unregister);
        let removal = held
            .answer_or_give_up_soon(host.remove_workspace_for_root(&stored, false))
            .await;
        assert!(
            removal.is_none(),
            "fixture: the removal did not reach its unregister: {removal:?}"
        );
        assert!(
            host.root_calls
                .try_lock(&(stored.clone(), RootCall::RegistryWrite))
                .is_none(),
            "fixture: the removal does not hold its permit under the root its row stores"
        );
        let (opened, opening) = std::sync::mpsc::channel();
        *host.open_thread_probe.lock().unwrap() = Some(opened);

        let refused = tokio::time::timeout(
            Duration::from_secs(10),
            host.open_or_get_registered_workspace(&stored, serve_config("/ws")),
        )
        .await
        .expect("an open beside the unregister of its row did not answer");
        assert!(
            matches!(refused, Err(Error::Core(ChanError::WorkspaceAlreadyOpen))),
            "an open of a relinked root beside the unregister of its row: {refused:?}"
        );
        assert!(
            opening.try_recv().is_err(),
            "the open dispatched its filesystem open beside an outstanding unregister"
        );
    }

    /// A registration that finds a relinked root's row refreshes the
    /// canonical path the row is found by, and holds its permit under the
    /// key the root resolves to now. An open asked by that path names the
    /// row only once the registration has returned, so it reads the rows
    /// after its wait under the root's key, and then waits under the root
    /// the row stores, where a removal of a root mounted before its relink
    /// holds its own permit.
    ///
    /// The clock is paused and moves only while every task waits, so the
    /// open is parked at the registration's permit when the test resumes.
    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn an_open_reads_its_row_once_a_registration_under_its_key_has_returned() {
        use std::os::unix::fs::symlink;
        const BUDGET: Duration = Duration::from_secs(4);
        let cfg = tempfile::tempdir().unwrap();
        let holder = tempfile::tempdir().unwrap();
        let parent = holder.path().join("parent");
        std::fs::create_dir_all(parent.join("ws")).unwrap();
        let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
        let stored = library
            .register_workspace(&parent.join("ws"))
            .unwrap()
            .root_path;
        let moved = holder.path().join("moved");
        std::fs::rename(&parent, &moved).unwrap();
        symlink(&moved, &parent).unwrap();
        let canonical = canonical_key(&stored);
        assert_ne!(canonical, stored, "fixture: the root did not relink");
        let mut host = WorkspaceHost::new(library, fake_builder());
        host.open_release_budget = BUDGET;
        let host = Arc::new(host);
        // A registration in flight under the key the root resolves to now,
        // and a removal's unregister under the root the row stores.
        let registration = host
            .root_calls
            .lock(&(canonical.clone(), RootCall::RegistryWrite))
            .await;
        let _removal = host
            .root_calls
            .lock(&(stored.clone(), RootCall::RegistryWrite))
            .await;
        let (opened, opening) = std::sync::mpsc::channel();
        *host.open_thread_probe.lock().unwrap() = Some(opened);
        let mounting = Arc::clone(&host);
        let mounting_root = canonical.clone();
        let mount = tokio::spawn(async move {
            mounting
                .open_or_get_registered_workspace(mounting_root, serve_config("/ws"))
                .await
        });
        tokio::time::sleep(BUDGET / 4).await;
        assert!(
            !mount.is_finished(),
            "fixture: the open did not wait for the registration under its key"
        );
        assert!(
            host.library
                .list_workspaces()
                .iter()
                .all(|row| row.cached_canonical_path() != canonical),
            "fixture: the row was resolved before its registration"
        );

        // The registration resolves the row, then returns.
        host.library.register_workspace(&canonical).unwrap();
        assert!(
            host.library
                .list_workspaces()
                .iter()
                .any(|row| row.root_path == stored && row.cached_canonical_path() == canonical),
            "fixture: the registration did not resolve the relinked row"
        );
        drop(registration);
        let answer = tokio::time::timeout(BUDGET * 4, mount)
            .await
            .expect("the open never answered")
            .unwrap();
        assert!(
            matches!(answer, Err(Error::Core(ChanError::WorkspaceAlreadyOpen))),
            "an open read its rows before the registration that resolved its row had returned, \
             so it did not wait for a registry write held under the root that row stores: \
             {answer:?}"
        );
        assert!(
            opening.try_recv().is_err(),
            "the open dispatched its filesystem open beside a registry write held under the \
             root its row stores"
        );
    }

    /// A row's cached canonical path is a key a removal can hold its permit
    /// under: the removal of a runtime mounted while the root resolved
    /// there. A registration that finds the root resolving elsewhere
    /// replaces that cached path, and it can do so while an open waits
    /// under the root's key. So the open waits under the keys its row had
    /// before that wait as well as under those it has after it.
    ///
    /// The clock is paused and moves only while every task waits, so the
    /// open is parked at the registration's permit when the test resumes.
    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn an_open_waits_under_a_cached_path_its_row_loses_during_its_first_wait() {
        use std::os::unix::fs::symlink;
        const BUDGET: Duration = Duration::from_secs(4);
        let cfg = tempfile::tempdir().unwrap();
        let holder = tempfile::tempdir().unwrap();
        let parent = holder.path().join("parent");
        std::fs::create_dir_all(parent.join("ws")).unwrap();
        let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
        let stored = library
            .register_workspace(&parent.join("ws"))
            .unwrap()
            .root_path;
        // The root resolves to a first folder, and a registration records
        // it as the row's cached path.
        let moved = holder.path().join("moved");
        std::fs::rename(&parent, &moved).unwrap();
        symlink(&moved, &parent).unwrap();
        let first = canonical_key(&stored);
        assert_ne!(first, stored, "fixture: the root did not relink");
        library.register_workspace(&first).unwrap();
        // Then it resolves to a second one, which no registration has seen.
        let elsewhere = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(elsewhere.path().join("ws")).unwrap();
        relink(&stored, elsewhere.path());
        let second = canonical_key(&stored);
        assert!(
            second != first && second != stored,
            "fixture: the root did not relink a second time"
        );
        assert!(
            library
                .list_workspaces()
                .iter()
                .any(|row| row.root_path == stored && row.cached_canonical_path() == first),
            "fixture: the row does not cache the first folder"
        );
        let mut host = WorkspaceHost::new(library, fake_builder());
        host.open_release_budget = BUDGET;
        let host = Arc::new(host);
        // A registration in flight under the key the root resolves to now,
        // and a removal's unregister under the path the row caches.
        let registration = host
            .root_calls
            .lock(&(second.clone(), RootCall::RegistryWrite))
            .await;
        let _removal = host
            .root_calls
            .lock(&(first.clone(), RootCall::RegistryWrite))
            .await;
        let (opened, opening) = std::sync::mpsc::channel();
        *host.open_thread_probe.lock().unwrap() = Some(opened);
        let mounting = Arc::clone(&host);
        let mounting_root = stored.clone();
        let mount = tokio::spawn(async move {
            mounting
                .open_or_get_registered_workspace(mounting_root, serve_config("/ws"))
                .await
        });
        tokio::time::sleep(BUDGET / 4).await;
        assert!(
            !mount.is_finished(),
            "fixture: the open did not wait for the registration under its key"
        );

        // The registration replaces the row's cached path, then returns.
        host.library.register_workspace(&second).unwrap();
        assert!(
            host.library
                .list_workspaces()
                .iter()
                .any(|row| row.root_path == stored && row.cached_canonical_path() == second),
            "fixture: the registration did not replace the row's cached path"
        );
        drop(registration);
        let answer = tokio::time::timeout(BUDGET * 4, mount)
            .await
            .expect("the open never answered")
            .unwrap();
        assert!(
            matches!(answer, Err(Error::Core(ChanError::WorkspaceAlreadyOpen))),
            "an open did not wait for a registry write held under the cached path its row \
             had when the open began: {answer:?}"
        );
        assert!(
            opening.try_recv().is_err(),
            "the open dispatched its filesystem open beside a registry write held under the \
             cached path its row had when the open began"
        );
    }

    /// The open's wait for its mount permit and its wait for an outstanding
    /// registry write share one release budget: an open that got its mount
    /// permit halfway through the budget gives the write the other half,
    /// not a budget of its own.
    #[tokio::test(start_paused = true)]
    async fn an_opens_two_permit_waits_share_one_release_budget() {
        const BUDGET: Duration = Duration::from_secs(4);
        let cfg = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let mut host = WorkspaceHost::new(library, fake_builder());
        host.open_release_budget = BUDGET;
        let host = Arc::new(host);
        let key = canonical_key(root.path());
        let mount_permit = host.root_calls.lock(&(key.clone(), RootCall::Mount)).await;
        let _write = host
            .root_calls
            .lock(&(key.clone(), RootCall::RegistryWrite))
            .await;
        let mounting = Arc::clone(&host);
        let mounting_root = root.path().to_path_buf();
        let mount = tokio::spawn(async move {
            mounting
                .open_or_get_registered_workspace(mounting_root, serve_config("/ws"))
                .await
        });
        // The budget starts when the open marks its mount starting. The
        // clock is paused, so no time passes between that and the read here.
        while host.workspace_status(root.path()).0 != WorkspaceStatus::Starting {
            tokio::task::yield_now().await;
        }
        let started = tokio::time::Instant::now();
        tokio::time::sleep(BUDGET / 2).await;
        drop(mount_permit);
        let refused = tokio::time::timeout(BUDGET * 4, mount)
            .await
            .expect("the open never answered")
            .unwrap();
        let waited = started.elapsed();
        assert!(
            matches!(refused, Err(Error::Core(ChanError::WorkspaceAlreadyOpen))),
            "an open beside an outstanding registry write: {refused:?}"
        );
        assert!(
            waited >= BUDGET && waited < BUDGET + BUDGET / 4,
            "the open answered after {waited:?}, not after its one budget of {BUDGET:?}"
        );
    }

    /// A removal waits for its unregister's permit after its close, so a
    /// removal of a mounted workspace refused there, beside a registry
    /// write of the root that has not returned, has taken the workspace
    /// down and recorded its off, and has forgotten, purged and
    /// unregistered nothing.
    ///
    /// The permit is held by the test, as a registration's blocking call
    /// holds it. An unregister whose caller gave up holds its row's claim
    /// as well: a removal beside that one is refused before its close, and
    /// no workspace of the row can be mounted beside it.
    #[tokio::test]
    async fn a_mounted_removal_refused_at_the_registry_permit_takes_the_workspace_down() {
        let cfg = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let key = canonical_key(root.path());
        let overlay_key = key.to_string_lossy().into_owned();
        let mut host = WorkspaceHost::new(library, fake_builder());
        host.open_release_budget = Duration::from_millis(40);
        let overlay = Arc::new(WorkspaceOverlay::open(cfg.path().join("workspaces.json")));
        host.install_workspace_overlay(Arc::clone(&overlay));
        let store = tempfile::tempdir().unwrap();
        let registry = Arc::new(WindowRegistry::open(store.path().join("windows.json")));
        host.install_window_registry(registry.clone(), "local".into());
        host.open_or_get_registered_workspace(root.path(), serve_config("/ws"))
            .await
            .expect("fixture: mount the workspace");
        overlay.set(&overlay_key, true);
        registry.create(
            WindowKind::Workspace,
            Some(root.path().to_string_lossy().into_owned()),
        );
        let unregisters = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&unregisters);
        *host.removal_hop_probe.lock().unwrap() = Some(Arc::new(move |hop| {
            if hop == RemovalHop::Unregister {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }));
        let write = host
            .root_calls
            .lock(&(key.clone(), RootCall::RegistryWrite))
            .await;

        let refused = tokio::time::timeout(
            Duration::from_secs(10),
            host.remove_workspace_for_root(root.path(), false),
        )
        .await
        .expect("a removal beside a held registry write did not answer");
        drop(write);

        assert_eq!(
            unregisters.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a removal refused at the permit reached an unregister of its own"
        );
        assert!(
            matches!(refused, Err(Error::Core(ChanError::WorkspaceAlreadyOpen))),
            "a mounted removal beside a held registry write: {refused:?}"
        );
        assert!(
            !host.is_root_mounted(root.path()),
            "a mounted removal refused at the permit left the workspace mounted"
        );
        assert_eq!(
            overlay
                .entries()
                .into_iter()
                .find(|row| row.path == overlay_key)
                .map(|row| row.desired_on),
            Some(false),
            "a mounted removal refused at the permit did not record the off"
        );
        assert_eq!(
            overlay.on_paths(),
            Vec::<String>::new(),
            "an on-row survived a mounted removal refused at the permit"
        );
        assert_eq!(
            registry.snapshot().len(),
            1,
            "a removal refused at the permit purged the window records"
        );
        assert!(
            host.library().workspace_paths_for(root.path()).is_some(),
            "a removal refused at the permit unregistered the workspace"
        );
        assert_eq!(
            host.workspace_status(root.path()),
            (
                WorkspaceStatus::Error,
                Some("workspace is still releasing; retry".into())
            ),
            "the refused removal's answer is not the row's words"
        );
    }

    /// A removal refused at the registry-write permit, beside an unregister
    /// whose caller gave up, has recorded the off in its close. Once that
    /// unregister returns, having dropped the registry's row, no overlay row
    /// of the workspace is left under either spelling of a relinked root: a
    /// devserver's start registers every overlay row the registry lacks.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_held_unregister_that_returns_leaves_no_overlay_row_of_a_refused_removal() {
        let (host, overlay, stored, canonical, _dirs) = relinked_host();
        let mut held = HeldHop::new(&host, RemovalHop::Unregister);
        let first = held
            .answer_or_give_up_soon(host.remove_workspace_for_root(&stored, false))
            .await;
        assert!(
            first.is_none(),
            "fixture: the first removal did not reach its unregister"
        );
        let refused = held
            .answer_or_give_up_soon(host.remove_workspace_for_root(&stored, false))
            .await;
        assert!(
            matches!(
                refused,
                Some(Err(Error::Core(ChanError::WorkspaceAlreadyOpen)))
            ),
            "a removal beside a held unregister: {refused:?}"
        );
        let mut recorded = overlay
            .entries()
            .into_iter()
            .map(|row| (row.path, row.desired_on))
            .collect::<Vec<_>>();
        recorded.sort();
        let mut off = vec![
            (canonical.to_string_lossy().into_owned(), false),
            (stored.to_string_lossy().into_owned(), false),
        ];
        off.sort();
        assert_eq!(
            recorded, off,
            "a removal refused at the permit did not record the off under both spellings"
        );
        assert_eq!(
            host.library().list_workspaces().len(),
            1,
            "a removal refused at the permit unregistered the workspace"
        );

        drop(held);
        // The unregister's closure drops the permit last, after all of its
        // bookkeeping, so holding it means that unregister has returned.
        drop(
            tokio::time::timeout(
                Duration::from_secs(10),
                host.root_calls
                    .lock(&(canonical.clone(), RootCall::RegistryWrite)),
            )
            .await
            .expect("the held unregister did not return"),
        );
        assert!(
            host.library().list_workspaces().is_empty(),
            "fixture: the held unregister kept the registry's row"
        );
        assert_eq!(
            overlay.entries(),
            Vec::new(),
            "the overlay holds a row for a workspace the registry no longer holds"
        );
        let states = host.mount_state.lock().unwrap();
        assert!(
            !states.contains_key(&canonical) && !states.contains_key(&stored),
            "the held unregister left a lifecycle row: {:?}",
            states.keys().collect::<Vec<_>>()
        );
    }

    /// A close by root of a root no runtime holds, beside an unregister
    /// whose caller gave up, reads the registry's row and then records the
    /// off. An unregister that returns between the two, having dropped the
    /// row and forgotten the workspace's overlay rows, is followed by no
    /// forget of its own, so the close forgets what it wrote: no overlay row
    /// of the workspace is left under either spelling of a relinked root,
    /// where a devserver's start would register the workspace again.
    ///
    /// The sequence is held, not raced: the unregister is let go, and waited
    /// for, from the close's own step between its read and its write.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_close_that_read_the_row_before_a_held_unregister_returned_leaves_no_overlay_row() {
        let (host, overlay, stored, canonical, _dirs) = relinked_host();
        let mut held = HeldHop::new(&host, RemovalHop::Unregister);
        let first = held
            .answer_or_give_up_soon(host.remove_workspace_for_root(&stored, false))
            .await;
        assert!(
            first.is_none(),
            "fixture: the removal did not reach its unregister"
        );
        // The removal's close recorded the off; nothing is forgotten until
        // the registry has answered the unregister.
        let mut recorded = overlay
            .entries()
            .into_iter()
            .map(|row| (row.path, row.desired_on))
            .collect::<Vec<_>>();
        recorded.sort();
        let mut off = vec![
            (canonical.to_string_lossy().into_owned(), false),
            (stored.to_string_lossy().into_owned(), false),
        ];
        off.sort();
        assert_eq!(
            recorded, off,
            "fixture: the held removal does not read off under both spellings"
        );
        let held = Mutex::new(Some(held));
        let returned = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let observed = Arc::clone(&returned);
        let asked = Arc::downgrade(&host);
        let key = (canonical.clone(), RootCall::RegistryWrite);
        *host.close_off_probe.lock().unwrap() = Some(Arc::new(move || {
            let Some(held) = held.lock().unwrap().take() else {
                return;
            };
            let host = asked.upgrade().expect("the host outlives its close");
            assert_eq!(
                host.library().list_workspaces().len(),
                1,
                "fixture: the close did not read the row before the unregister dropped it"
            );
            drop(held);
            // The unregister's closure drops the permit last, after all of
            // its bookkeeping, so taking it means that unregister has
            // returned. It runs on the blocking pool and needs no runtime
            // worker, so this thread can wait for it.
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while host.root_calls.try_lock(&key).is_none() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "fixture: the held unregister did not return"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
            observed.store(true, std::sync::atomic::Ordering::SeqCst);
        }));
        host.close_workspace_for_root(&stored, false)
            .await
            .expect("the close beside the unregister");
        *host.close_off_probe.lock().unwrap() = None;
        assert!(
            returned.load(std::sync::atomic::Ordering::SeqCst),
            "fixture: the close never reached its step between the read and the write"
        );
        assert!(
            host.library().list_workspaces().is_empty(),
            "fixture: the held unregister kept the registry's row"
        );
        assert_eq!(
            overlay.entries(),
            Vec::new(),
            "a close left an off row for a workspace the registry no longer holds"
        );
    }

    /// A close of a mounted relinked root clears the root's lifecycle under
    /// the stored root its runtime was opened at too, where a devserver
    /// marks a mount attempt, so a failed attempt's reason does not outlive
    /// the off.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_close_of_a_mounted_relinked_root_clears_its_stored_roots_mark() {
        let (host, _overlay, stored, _canonical, _dirs) = relinked_host();
        host.open_registered_workspace(&stored, serve_config("/ws"))
            .await
            .expect("mount the relinked root");
        host.mark_canonical_root_failed(&stored, "an earlier mount failed".into());
        assert!(
            host.close_workspace_for_root(&stored, false)
                .await
                .unwrap()
                .completed(),
            "fixture: the close did not take the mount down"
        );
        assert!(
            !host.mount_state.lock().unwrap().contains_key(&stored),
            "a mark under the stored root outlived the off"
        );
    }

    /// An unregister that fails with anything but a handle of the root this
    /// process holds settles the removal's row with that failure's own
    /// sentence, not with the words a retry answers.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_removal_whose_unregister_fails_otherwise_keeps_its_errors_sentence() {
        let cfg = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let foreign = hold_foreign_lock(&library, root.path());
        let host = WorkspaceHost::new(library, fake_builder());
        let error = host
            .remove_workspace_for_root(root.path(), false)
            .await
            .unwrap_err();
        assert!(
            matches!(error, Error::Core(ChanError::WorkspaceLocked)),
            "a removal of a workspace another process holds: {error}"
        );
        assert!(
            matches!(
                host.mount_state.lock().unwrap().get(&canonical_key(root.path())),
                Some(MountState::Error(reason)) if *reason == error.to_string()
            ),
            "the removal's row does not read its error's sentence"
        );
        drop(foreign);
    }

    /// A registered root that is not mounted, with an on-row in its host's
    /// overlay and one workspace window stored under it.
    struct RemovalFixture {
        host: Arc<WorkspaceHost>,
        overlay: Arc<WorkspaceOverlay>,
        registry: Arc<WindowRegistry>,
        root: tempfile::TempDir,
        key: PathBuf,
        _dirs: (tempfile::TempDir, tempfile::TempDir),
    }

    impl RemovalFixture {
        /// `installed` hands the host its own handle, as an embedder does.
        fn new(installed: bool) -> Self {
            let cfg = tempfile::tempdir().expect("config dir");
            let root = tempfile::tempdir().expect("workspace");
            let library = Library::open_at(cfg.path().join("config.toml")).expect("library");
            library.register_workspace(root.path()).expect("register");
            let key = canonical_key(root.path());
            let host = Arc::new(WorkspaceHost::new(library, fake_builder()));
            if installed {
                host.install_self();
            }
            let overlay = Arc::new(WorkspaceOverlay::open(cfg.path().join("workspaces.json")));
            overlay.set(&key.to_string_lossy(), true);
            host.install_workspace_overlay(Arc::clone(&overlay));
            let store = tempfile::tempdir().expect("store dir");
            let registry = Arc::new(WindowRegistry::open(store.path().join("windows.json")));
            registry.create(
                WindowKind::Workspace,
                Some(root.path().to_string_lossy().into_owned()),
            );
            host.install_window_registry(Arc::clone(&registry), "local".into());
            Self {
                host,
                overlay,
                registry,
                root,
                key,
                _dirs: (cfg, store),
            }
        }

        /// Whether the overlay's row under the root's key reads on; `None`
        /// when the overlay holds no such row.
        fn overlay_row(&self) -> Option<bool> {
            let key = self.key.to_string_lossy();
            self.overlay
                .entries()
                .into_iter()
                .find(|row| row.path == key)
                .map(|row| row.desired_on)
        }

        fn registered(&self) -> bool {
            self.host
                .library()
                .workspace_paths_for(self.root.path())
                .is_some()
        }

        /// What a refused unregister leaves: the window record, the off the
        /// removal's close recorded and the registration.
        fn assert_a_refused_unregister_changed_nothing(&self, case: &str) {
            assert_eq!(
                self.registry.snapshot().len(),
                1,
                "{case}: a refused unregister purged the window record"
            );
            assert_eq!(
                self.overlay_row(),
                Some(false),
                "{case}: a refused unregister forgot the off row its close recorded"
            );
            assert!(
                self.registered(),
                "{case}: a refused unregister dropped the registration"
            );
        }
    }

    /// An unregister refused because another process holds the root's writer
    /// lock changes neither the overlay nor the window records: the
    /// workspace stays registered with the off its close recorded and with
    /// its windows, whether or not the host holds its own handle.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_removal_refused_by_another_processs_lock_keeps_its_overlay_row_and_windows() {
        for installed in [false, true] {
            let case = format!("installed={installed}");
            let fixture = RemovalFixture::new(installed);
            let foreign = hold_foreign_lock(fixture.host.library(), fixture.root.path());
            let error = fixture
                .host
                .remove_workspace_for_root(fixture.root.path(), false)
                .await
                .unwrap_err();
            assert!(
                matches!(error, Error::Core(ChanError::WorkspaceLocked)),
                "{case}: a removal of a workspace another process holds: {error}"
            );
            fixture.assert_a_refused_unregister_changed_nothing(&case);
            drop(foreign);
        }
    }

    /// An unregister refused because this process still holds a handle of
    /// the root changes neither the overlay nor the window records, and the
    /// removal that follows the handle's release forgets and purges both.
    #[tokio::test]
    async fn a_removal_refused_by_a_held_handle_keeps_its_overlay_row_and_windows() {
        for installed in [false, true] {
            let case = format!("installed={installed}");
            let fixture = RemovalFixture::new(installed);
            let workspace = fixture
                .host
                .library()
                .open_workspace(fixture.root.path())
                .expect("fixture: a handle of the root");
            let error = fixture
                .host
                .remove_workspace_for_root(fixture.root.path(), false)
                .await
                .unwrap_err();
            assert!(
                matches!(error, Error::Core(ChanError::WorkspaceAlreadyOpen)),
                "{case}: a removal of a workspace this process holds: {error}"
            );
            fixture.assert_a_refused_unregister_changed_nothing(&case);

            drop(workspace);
            assert!(
                fixture
                    .host
                    .remove_workspace_for_root(fixture.root.path(), false)
                    .await
                    .expect("retry")
                    .completed(),
                "{case}: the removal after the handle's release did not complete"
            );
            assert!(
                !fixture.registered(),
                "{case}: the completed removal kept the registration"
            );
            assert!(
                fixture.registry.snapshot().is_empty(),
                "{case}: the completed removal kept the window record"
            );
            assert_eq!(
                fixture.overlay_row(),
                None,
                "{case}: the completed removal kept the overlay row"
            );
        }
    }

    /// A removal whose caller leaves while its unregister is held has
    /// changed neither the overlay nor the window records yet, and the
    /// unregister that then returns forgets and purges both, with no caller
    /// left to do it.
    ///
    /// No clock decides it: the held hop orders the first look, and the
    /// unregister's permit, which its closure gives back last, orders the
    /// second.
    #[tokio::test]
    async fn a_removal_abandoned_at_a_held_unregister_purges_once_the_unregister_returns() {
        let fixture = RemovalFixture::new(true);
        let mut held = HeldHop::new(&fixture.host, RemovalHop::Unregister);
        let abandoned = held
            .answer_or_give_up_soon(
                fixture
                    .host
                    .remove_workspace_for_root(fixture.root.path(), false),
            )
            .await;
        assert!(
            abandoned.is_none(),
            "fixture: the removal did not reach its unregister: {abandoned:?}"
        );
        assert_eq!(
            fixture.registry.snapshot().len(),
            1,
            "the window record was purged before the unregister answered"
        );
        assert_eq!(
            fixture.overlay_row(),
            Some(false),
            "the overlay row was forgotten before the unregister answered"
        );
        assert!(
            fixture.registered(),
            "fixture: the held unregister had already dropped the registration"
        );

        drop(held);
        drop(
            tokio::time::timeout(
                Duration::from_secs(10),
                fixture
                    .host
                    .root_calls
                    .lock(&(fixture.key.clone(), RootCall::RegistryWrite)),
            )
            .await
            .expect("the held unregister did not return"),
        );
        assert!(
            !fixture.registered(),
            "the unregister that returned kept the registration"
        );
        assert!(
            fixture.registry.snapshot().is_empty(),
            "the window record outlived the unregister of an abandoned removal"
        );
        assert_eq!(
            fixture.overlay_row(),
            None,
            "the overlay row outlived the unregister of an abandoned removal"
        );
    }

    /// A close of a relinked root that is not mounted reads a mount in
    /// flight, and clears the root's lifecycle, under every key its
    /// registry row goes by, the stored root among them, where a devserver
    /// marks the attempt of a row restored under that root.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_close_of_a_relinked_root_reads_and_clears_its_stored_roots_marks() {
        let (host, _overlay, stored, _canonical, _dirs) = relinked_host();
        host.mark_canonical_root_starting(&stored);
        assert_eq!(
            host.close_workspace_for_root(&stored, false).await.unwrap(),
            WorkspaceLifecycleOutcome::Completed,
            "a close beside a mount starting under the stored root found nothing starting"
        );
        host.mark_canonical_root_failed(&stored, "the mount failed".into());
        host.close_workspace_for_root(&stored, false).await.unwrap();
        assert!(
            !host.mount_state.lock().unwrap().contains_key(&stored),
            "a failed mount's mark under the stored root outlived the off"
        );
    }

    /// A removal of a mounted relinked root clears the root's lifecycle
    /// under every key the workspace goes by, the stored root it was opened
    /// at among them, so nothing is left for the life of the process under
    /// a key no row goes by any more.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_removal_of_a_mounted_relinked_root_clears_its_stored_roots_mark() {
        let (host, _overlay, stored, _canonical, _dirs) = relinked_host();
        host.open_registered_workspace(&stored, serve_config("/ws"))
            .await
            .expect("mount the relinked root");
        host.mark_canonical_root_failed(&stored, "an earlier mount failed".into());
        assert!(host
            .remove_workspace_for_root(&stored, false)
            .await
            .unwrap()
            .completed());
        assert!(
            !host.mount_state.lock().unwrap().contains_key(&stored),
            "a mark under the stored root outlived the removal"
        );
    }

    /// A workspace window minted by either key of a relinked root's runtime
    /// stores the root that runtime was opened at, the registry row's stored
    /// root, and a key no workspace runtime goes by is stored as given.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_workspace_window_stores_the_root_its_runtime_was_opened_at() {
        let (host, _overlay, stored, canonical, dirs) = relinked_host();
        host.install_window_registry(
            Arc::new(WindowRegistry::open(dirs[0].path().join("windows.json"))),
            "local".into(),
        );
        host.open_registered_workspace(&stored, serve_config("/ws"))
            .await
            .expect("mount the relinked root");
        let stored_path = stored.to_string_lossy().into_owned();
        for key in [&canonical, &stored] {
            let record = host
                .mint_workspace_window(key, WindowOrigin::Native)
                .expect("mint");
            assert_eq!(
                record.workspace_path.as_deref(),
                Some(stored_path.as_str()),
                "a window minted by {} stores another root",
                key.display()
            );
        }
        let unmounted = dirs[1].path().join("unmounted");
        let record = host
            .mint_workspace_window(&unmounted, WindowOrigin::Native)
            .expect("mint");
        assert_eq!(
            record.workspace_path,
            Some(unmounted.to_string_lossy().into_owned()),
            "a window minted by a key no runtime goes by stores another path"
        );
    }

    /// With no workspace runtime mounted, a workspace window minted by
    /// either key of a relinked root's registry row stores the row's stored
    /// root, and one minted by a key no row goes by stores that key as
    /// given.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_workspace_window_minted_with_no_runtime_stores_its_registry_rows_root() {
        let (host, _overlay, stored, canonical, dirs) = relinked_host();
        host.install_window_registry(
            Arc::new(WindowRegistry::open(dirs[0].path().join("windows.json"))),
            "local".into(),
        );
        // A registration of the canonical path caches it on the row, as a
        // serve handoff's does before it mints.
        host.library()
            .register_workspace(&canonical)
            .expect("register the canonical path");
        let rows = host.library().list_workspaces();
        assert!(
            rows.len() == 1 && rows[0].cached_canonical_path() == canonical,
            "fixture: the row does not cache the canonical path: {rows:?}"
        );
        assert!(
            host.mounted_root(&canonical).is_none(),
            "fixture: a workspace runtime goes by the root"
        );
        let stored_path = stored.to_string_lossy().into_owned();
        for key in [&canonical, &stored] {
            let record = host
                .mint_workspace_window(key, WindowOrigin::Native)
                .expect("mint");
            assert_eq!(
                record.workspace_path.as_deref(),
                Some(stored_path.as_str()),
                "a window minted by {} with no runtime stores another root",
                key.display()
            );
        }
        let unregistered = dirs[1].path().join("unregistered");
        let record = host
            .mint_workspace_window(&unregistered, WindowOrigin::Native)
            .expect("mint");
        assert_eq!(
            record.workspace_path,
            Some(unregistered.to_string_lossy().into_owned()),
            "a window minted by a key no row goes by stores another path"
        );
    }

    /// A workspace window minted by a relinked root's key carries the client
    /// origin its caller names, in the mint's answer and in the window feed.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_workspace_window_carries_the_origin_its_caller_names() {
        let (host, _overlay, stored, canonical, dirs) = relinked_host();
        host.install_window_registry(
            Arc::new(WindowRegistry::open(dirs[0].path().join("windows.json"))),
            "local".into(),
        );
        host.open_registered_workspace(&stored, serve_config("/ws"))
            .await
            .expect("mount the relinked root");
        for origin in [WindowOrigin::Browser, WindowOrigin::Native] {
            let record = host
                .mint_workspace_window(&canonical, origin)
                .expect("mint");
            assert_eq!(record.origin, origin, "the mint answered another origin");
            let fed = host
                .assemble_window_records()
                .into_iter()
                .find(|fed| fed.window_id == record.window_id)
                .expect("the window is missing from the feed");
            assert_eq!(fed.origin, origin, "the feed carries another origin");
        }
    }

    /// A terminal tenant built across the last shutdown sweep is refused at
    /// publication and shuts its runtime down before it reports the refusal.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_terminal_tenant_built_across_the_last_sweep_shuts_its_runtime_down() {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let (host, builder, _workspace, _dirs) = sweep_host();
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel();
            *builder.terminal_gate.lock().await = Some((entered_tx, release_rx));
            let opening = host.clone();
            let open = tokio::spawn(async move {
                opening
                    .open_terminal_session_with_command(serve_config("/terminal"), None, None)
                    .await
            });
            entered_rx.await.unwrap();
            host.shutdown_all().await.unwrap();
            release_tx.send(()).unwrap();
            assert_shutting_down(open.await.unwrap());
            assert_eq!(
                builder.stopped(),
                1,
                "the refused terminal runtime was not shut down before the refusal"
            );
            assert!(host.mounted_prefixes().unwrap().is_empty());
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn failed_remove_guard_settles_cancellation_and_unwind() {
        // A hang guard, not a latency bound: setup saves a real registry file.
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let cfg = tempfile::tempdir().unwrap();
            let root = tempfile::tempdir().unwrap();
            let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
            library.register_workspace(root.path()).unwrap();
            let host = WorkspaceHost::new(library, fake_builder());
            for panicking in [false, true] {
                host.mark_mount_removing_by_key(&canonical_key(root.path()));
                let notify = host.library_change_notify();
                let changed = notify.notified();
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let _removing = WorkspaceRemoveGuard::new(&host, canonical_key(root.path()));
                    if panicking {
                        panic!("injected removal panic");
                    }
                }));
                assert_eq!(result.is_err(), panicking);
                let reason = if panicking {
                    "workspace removal panicked; retry"
                } else {
                    "workspace removal cancelled; retry"
                };
                assert_eq!(
                    host.workspace_status(root.path()),
                    (WorkspaceStatus::Error, Some(reason.into()))
                );
                changed.await;
                assert!(host.library().workspace_paths_for(root.path()).is_some());
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn failed_remove_reports_error_and_can_be_retried() {
        // A hang guard, not a latency bound: open and removal perform real I/O.
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let cfg = tempfile::tempdir().unwrap();
            let root = tempfile::tempdir().unwrap();
            let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
            library.register_workspace(root.path()).unwrap();
            let workspace = library.open_workspace(root.path()).unwrap();
            let host = WorkspaceHost::new(library.clone(), fake_builder());
            let notify = host.library_change_notify();
            let changed = notify.notified();
            let error = host
                .remove_workspace_for_root(root.path(), false)
                .await
                .unwrap_err();
            assert!(
                matches!(error, Error::Core(ChanError::WorkspaceAlreadyOpen)),
                "{error}"
            );
            assert_eq!(
                host.workspace_status(root.path()),
                (
                    WorkspaceStatus::Error,
                    Some("workspace is still releasing; retry".into())
                )
            );
            changed.await;
            assert!(library.workspace_paths_for(root.path()).is_some());
            drop(workspace);
            assert!(host
                .remove_workspace_for_root(root.path(), false)
                .await
                .unwrap()
                .completed());
            assert!(library.workspace_paths_for(root.path()).is_none());
            assert_eq!(
                host.workspace_status(root.path()),
                (WorkspaceStatus::Stopped, None)
            );
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn already_open_mount_retries_a_transitional_lock() {
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let cfg = tempfile::tempdir().unwrap();
            let root = tempfile::tempdir().unwrap();
            let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
            library.register_workspace(root.path()).unwrap();
            let held = library.open_workspace(root.path()).unwrap();
            held.stop_open_recovery();
            let mut host = WorkspaceHost::new(library, fake_builder());
            // The retried attempt's successful open runs inside the budget, and
            // a green run ends far short of it: the budget is a hang guard
            // under this test's own, so a spent budget fails on its message.
            const RETRY_BUDGET: std::time::Duration = std::time::Duration::from_secs(20);
            host.open_release_budget = RETRY_BUDGET;
            *host.open_release_probe.lock().unwrap() = Some(Box::new(move || drop(held)));
            let injected = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let injecting = injected.clone();
            *host.open_attempt_probe.lock().unwrap() = Some(Box::new(move |result| {
                if result.is_ok() && !injecting.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    // Model a slow open so a budget that only fits a fast one fails here.
                    std::thread::sleep(std::time::Duration::from_millis(250));
                    // Model the record-cleared, flock-held tail of an in-process drop.
                    let workspace =
                        std::mem::replace(result, Err(ChanError::WorkspaceLocked)).unwrap();
                    workspace.stop_open_recovery();
                    drop(workspace);
                }
            }));
            let started = std::time::Instant::now();
            let result = host
                .open_registered_workspace(root.path(), serve_config("/workspace"))
                .await;
            let answered = started.elapsed();
            assert!(injected.load(std::sync::atomic::Ordering::SeqCst));
            assert!(
                result.is_ok() || answered < RETRY_BUDGET,
                "the retry's release budget ended before its third attempt, after \
                 {answered:?}: {result:?}"
            );
            assert!(
                result.is_ok(),
                "transitional lock bypassed the release budget: {result:?}"
            );
            assert_eq!(
                host.workspace_status(root.path()),
                (WorkspaceStatus::Running, None)
            );
            host.close_workspace("/workspace", false).await.unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn cancelled_mount_does_not_open_after_release() {
        // A hang guard, not a latency bound: open and release perform real I/O.
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            struct Finished(Option<tokio::sync::oneshot::Sender<()>>);
            impl Drop for Finished {
                fn drop(&mut self) {
                    let _ = self.0.take().unwrap().send(());
                }
            }
            let cfg = tempfile::tempdir().unwrap();
            let root = tempfile::tempdir().unwrap();
            let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
            library.register_workspace(root.path()).unwrap();
            let held = library.open_workspace(root.path()).unwrap();
            held.stop_open_recovery();
            let lock_dir = held.paths().lock.clone();
            let host = Arc::new(WorkspaceHost::new(library.clone(), fake_builder()));
            let successful_opens = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let successful = successful_opens.clone();
            let (finished, completion) = tokio::sync::oneshot::channel();
            let finished = Finished(Some(finished));
            *host.open_attempt_probe.lock().unwrap() = Some(Box::new(move |result| {
                let _ = &finished;
                if result.is_ok() {
                    successful.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
            }));
            let (entered, entry) = tokio::sync::oneshot::channel();
            let (release, released) = std::sync::mpsc::channel();
            *host.open_release_probe.lock().unwrap() = Some(Box::new(move || {
                entered.send(()).unwrap();
                released
                    .recv_timeout(std::time::Duration::from_secs(3))
                    .unwrap();
                drop(held);
            }));
            let mounting_host = host.clone();
            let mounting_root = root.path().to_path_buf();
            let mount = tokio::spawn(async move {
                mounting_host
                    .open_registered_workspace(mounting_root, serve_config("/workspace"))
                    .await
            });
            entry.await.unwrap();
            mount.abort();
            assert!(mount.await.unwrap_err().is_cancelled());
            release.send(()).unwrap();
            completion.await.unwrap();
            assert_eq!(
                successful_opens.load(std::sync::atomic::Ordering::SeqCst),
                0,
                "cancelled mount opened the workspace after its owner left"
            );
            assert!(chan_workspace::lock::is_free(&lock_dir));
            let reopened = library.open_workspace(root.path()).unwrap();
            assert_eq!(
                host.workspace_status(root.path()),
                (
                    WorkspaceStatus::Error,
                    Some("workspace is still releasing; retry".into())
                )
            );
            reopened.stop_open_recovery();
            drop(reopened);
            assert!(chan_workspace::lock::is_free(&lock_dir));
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_removal_answers_while_an_abandoned_open_owns_the_writer_lock() {
        let cfg = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let host = Arc::new(WorkspaceHost::new(library.clone(), fake_builder()));
        let (entered, entry) = tokio::sync::oneshot::channel();
        let mut entered = Some(entered);
        let (release, released) = std::sync::mpsc::channel();
        *host.open_attempt_probe.lock().unwrap() = Some(Box::new(move |result| {
            let workspace = result.as_ref().unwrap();
            entered
                .take()
                .unwrap()
                .send(Arc::downgrade(workspace))
                .unwrap();
            released.recv().unwrap();
        }));
        let mounting = Arc::clone(&host);
        let mounting_root = root.path().to_path_buf();
        let mount = tokio::spawn(async move {
            mounting
                .open_or_get_registered_workspace(mounting_root, serve_config("/held"))
                .await
        });
        let workspace = entry.await.unwrap();
        mount.abort();
        assert!(mount.await.unwrap_err().is_cancelled());
        let removal = tokio::time::timeout(
            Duration::from_secs(2),
            host.remove_workspace_for_root(root.path(), false),
        )
        .await;
        release.send(()).unwrap();
        assert!(
            removal.is_ok(),
            "removal waited for the abandoned open's writer lock"
        );
        assert!(
            matches!(
                removal.unwrap(),
                Err(Error::Core(ChanError::WorkspaceAlreadyOpen))
            ),
            "a live workspace must retain its typed removal refusal"
        );
        // The last reference ends before the workspace's fields drop, the
        // writer lock among them, so wait as a close does for both.
        let lock_dir = library.workspace_paths_for(root.path()).unwrap().lock;
        wait_for_workspace_release(
            root.path(),
            &workspace,
            &lock_dir,
            Instant::now() + Duration::from_secs(10),
        )
        .await;
        assert!(
            chan_workspace::lock::is_free(&lock_dir),
            "the abandoned open's workspace kept its writer lock"
        );
        assert!(host
            .remove_workspace_for_root(root.path(), false)
            .await
            .unwrap()
            .completed());
        assert!(library.workspace_paths_for(root.path()).is_none());
        assert!(host.workspaces.read().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_retry_answers_beside_an_abandoned_open_that_holds_the_workspace() {
        let cfg = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let mut host = WorkspaceHost::new(library.clone(), fake_builder());
        let budget = Duration::from_millis(200);
        host.open_release_budget = budget;
        let host = Arc::new(host);
        let (entered, entry) = tokio::sync::oneshot::channel();
        let mut entered = Some(entered);
        let (release, released) = std::sync::mpsc::channel();
        *host.open_attempt_probe.lock().unwrap() = Some(Box::new(move |result| {
            let workspace = result.as_ref().unwrap();
            entered
                .take()
                .unwrap()
                .send(Arc::downgrade(workspace))
                .unwrap();
            let _ = released.recv();
        }));
        let mounting = Arc::clone(&host);
        let mounting_root = root.path().to_path_buf();
        let mount = tokio::spawn(async move {
            mounting
                .open_or_get_registered_workspace(mounting_root, serve_config("/held"))
                .await
        });
        let workspace = entry.await.unwrap();
        mount.abort();
        assert!(mount.await.unwrap_err().is_cancelled());
        let started = Instant::now();
        let retry = tokio::time::timeout(
            Duration::from_secs(5),
            host.open_or_get_registered_workspace(root.path(), serve_config("/retry")),
        )
        .await;
        let waited = started.elapsed();
        let status = host.workspace_status(root.path());
        let closed = tokio::time::timeout(
            Duration::from_secs(2),
            host.close_workspace_for_root(root.path(), false),
        )
        .await;
        let removed = tokio::time::timeout(
            Duration::from_secs(2),
            host.remove_workspace_for_root(root.path(), false),
        )
        .await;
        release.send(()).unwrap();
        let retry = retry.expect("a retry waited past the release budget for an abandoned open");
        assert!(
            matches!(retry, Err(Error::Core(ChanError::WorkspaceAlreadyOpen))),
            "a retry beside an abandoned owner answered {retry:?}"
        );
        assert!(
            waited >= budget,
            "a retry answered before the release budget"
        );
        assert_eq!(
            status,
            (
                WorkspaceStatus::Error,
                Some("workspace is still releasing; retry".into())
            )
        );
        assert_eq!(
            closed
                .expect("a close waited behind a retry of an abandoned open")
                .unwrap(),
            WorkspaceLifecycleOutcome::NotFound
        );
        assert!(
            matches!(
                removed.expect("a removal waited behind a retry of an abandoned open"),
                Err(Error::Core(ChanError::WorkspaceAlreadyOpen))
            ),
            "a live workspace must retain its typed removal error"
        );
        // The last reference ends before the workspace's fields drop, the
        // writer lock among them, so wait as a close does for both.
        let lock_dir = library.workspace_paths_for(root.path()).unwrap().lock;
        wait_for_workspace_release(
            root.path(),
            &workspace,
            &lock_dir,
            Instant::now() + Duration::from_secs(10),
        )
        .await;
        assert!(
            chan_workspace::lock::is_free(&lock_dir),
            "the abandoned open's workspace kept its writer lock"
        );
        assert!(host
            .remove_workspace_for_root(root.path(), false)
            .await
            .unwrap()
            .completed());
        assert!(library.workspace_paths_for(root.path()).is_none());
    }

    #[tokio::test]
    async fn a_caller_waiting_for_the_mount_permit_shows_starting_and_settles_when_it_leaves() {
        let cfg = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let mut host = WorkspaceHost::new(library, fake_builder());
        // Far above the waits below, so the later caller is still waiting for
        // the permit when its row is read.
        host.open_release_budget = Duration::from_secs(10);
        let host = Arc::new(host);
        let (entered, entry) = tokio::sync::oneshot::channel();
        let mut entered = Some(entered);
        let (release, released) = std::sync::mpsc::channel();
        *host.open_attempt_probe.lock().unwrap() = Some(Box::new(move |_| {
            entered.take().unwrap().send(()).unwrap();
            let _ = released.recv();
        }));
        let mounting = Arc::clone(&host);
        let mounting_root = root.path().to_path_buf();
        let first = tokio::spawn(async move {
            mounting
                .open_or_get_registered_workspace(mounting_root, serve_config("/held"))
                .await
        });
        entry.await.unwrap();
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());
        let releasing = (
            WorkspaceStatus::Error,
            Some("workspace is still releasing; retry".into()),
        );
        assert_eq!(host.workspace_status(root.path()), releasing);
        let waiting_host = Arc::clone(&host);
        let waiting_root = root.path().to_path_buf();
        let waiting = tokio::spawn(async move {
            waiting_host
                .open_or_get_registered_workspace(waiting_root, serve_config("/waiting"))
                .await
        });
        let shown = tokio::time::timeout(Duration::from_secs(5), async {
            while host.workspace_status(root.path()).0 != WorkspaceStatus::Starting {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        waiting.abort();
        let left = waiting.await;
        let settled = host.workspace_status(root.path());
        release.send(()).unwrap();
        assert!(
            shown.is_ok(),
            "a caller waiting for the mount permit did not show starting"
        );
        assert!(left.unwrap_err().is_cancelled());
        assert_eq!(
            settled, releasing,
            "a caller that left its permit wait did not settle its row"
        );
    }

    #[tokio::test]
    async fn a_panicked_open_keeps_its_root_locked_until_mount_settlement() {
        struct Finished(Option<tokio::sync::oneshot::Sender<()>>);
        impl Drop for Finished {
            fn drop(&mut self) {
                let _ = self.0.take().unwrap().send(());
            }
        }
        let cfg = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let host = WorkspaceHost::new(library, fake_builder());
        let key = canonical_key(root.path());
        let (entered, entry) = tokio::sync::oneshot::channel();
        let mut entered = Some(entered);
        let (release, released) = std::sync::mpsc::channel();
        let (finished, completion) = tokio::sync::oneshot::channel();
        let finished = Finished(Some(finished));
        *host.open_attempt_probe.lock().unwrap() = Some(Box::new(move |result| {
            let _ = &finished;
            result.as_ref().unwrap().stop_open_recovery();
            entered.take().unwrap().send(()).unwrap();
            released.recv().unwrap();
            panic!("filesystem open task panicked");
        }));
        let mut mount =
            Box::pin(host.open_or_get_registered_workspace(root.path(), serve_config("/panic")));
        tokio::select! {
            entry = entry => entry.unwrap(),
            result = &mut mount => panic!("the open was not held: {result:?}"),
        }
        release.send(()).unwrap();
        completion.await.unwrap();
        // Wait for the blocking task to finish unwinding, leaving its receiver
        // unpolled so Starting has not yet been settled by the caller.
        tokio::task::spawn_blocking(|| ()).await.unwrap();
        let mut next = Box::pin(host.root_locks.lock(&key));
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(
                std::future::Future::poll(next.as_mut(), cx).is_pending()
            ))
            .await,
            "a panicked open released its root lock before mount settlement"
        );
        assert!(mount.await.is_err());
        let _next = next.await;
        assert!(
            matches!(
                host.mount_state.lock().unwrap().get(&key),
                Some(MountState::Error(_))
            ),
            "the next lifecycle caller observed an unsettled mount"
        );
    }

    #[tokio::test]
    async fn a_waiting_open_uses_its_own_cancellation_and_configuration() {
        let cfg = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let mut host = WorkspaceHost::new(library, fake_builder());
        // The later open's wait starts before the abandoned open is let go and
        // ends when it is, so a green run ends far short of the budget: it is
        // a hang guard under the wait on the open below, so a spent budget
        // fails on its own message.
        host.open_release_budget = Duration::from_secs(20);
        let host = Arc::new(host);
        let (entered, entry) = tokio::sync::oneshot::channel();
        let mut entered = Some(entered);
        let (release, released) = std::sync::mpsc::channel();
        *host.open_attempt_probe.lock().unwrap() = Some(Box::new(move |result| {
            let workspace = result.as_ref().unwrap();
            entered
                .take()
                .unwrap()
                .send(Arc::downgrade(workspace))
                .unwrap();
            released.recv().unwrap();
        }));
        let opening = Arc::clone(&host);
        let opening_root = root.path().to_path_buf();
        let first = tokio::spawn(async move {
            opening
                .open_or_get_registered_workspace(opening_root, serve_config("/cancelled"))
                .await
        });
        let abandoned = entry.await.unwrap();
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());
        let mut later =
            Box::pin(host.open_or_get_registered_workspace(root.path(), serve_config("/fresh")));
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut later)
                .await
                .is_err(),
            "a later open did not wait for the abandoned open to release its workspace"
        );
        release.send(()).unwrap();
        let mounted = match tokio::time::timeout(Duration::from_secs(30), later)
            .await
            .expect("the waiting open did not answer inside its hang guard")
        {
            Ok(mounted) => mounted,
            Err(Error::Core(ChanError::WorkspaceAlreadyOpen)) => {
                panic!("the waiting open's release budget ended before the abandoned open let go")
            }
            Err(error) => {
                panic!("a waiting open inherited the abandoned open's cancellation: {error}")
            }
        };
        assert_eq!(
            mounted.prefix, "/fresh",
            "a waiting open adopted the abandoned caller's configuration"
        );
        assert!(
            abandoned.upgrade().is_none(),
            "a waiting open adopted the abandoned workspace"
        );
        assert_eq!(host.mounted_prefixes().unwrap(), vec!["/fresh"]);
        host.close_workspace_for_root(root.path(), false)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_cancelled_open_releases_the_workspace_before_its_permit() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let cfg = tempfile::tempdir().unwrap();
            let root = tempfile::tempdir().unwrap();
            let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
            library.register_workspace(root.path()).unwrap();
            let host = Arc::new(WorkspaceHost::new(library.clone(), fake_builder()));
            let key = canonical_key(root.path());
            let (opened, opening) = tokio::sync::oneshot::channel();
            let mut opened = Some(opened);
            let (release, released) = std::sync::mpsc::channel();
            *host.open_attempt_probe.lock().unwrap() = Some(Box::new(move |result| {
                let workspace = result.as_ref().expect("the filesystem open succeeds");
                opened
                    .take()
                    .unwrap()
                    .send((Arc::downgrade(workspace), workspace.paths().lock.clone()))
                    .unwrap();
                released.recv_timeout(Duration::from_secs(30)).unwrap();
            }));
            let mounting = Arc::clone(&host);
            let mounting_root = root.path().to_path_buf();
            let mount = tokio::spawn(async move {
                mounting
                    .open_or_get_registered_workspace(mounting_root, serve_config("/cancelled"))
                    .await
            });
            let (workspace, lock_dir) = opening.await.unwrap();
            mount.abort();
            assert!(mount.await.unwrap_err().is_cancelled());
            let call_key = (key.clone(), RootCall::Mount);
            let mut next = Box::pin(host.root_calls.lock(&call_key));
            assert!(
                std::future::poll_fn(|cx| {
                    std::task::Poll::Ready(
                        std::future::Future::poll(next.as_mut(), cx).is_pending(),
                    )
                })
                .await,
                "cancelling an open released its call permit before its filesystem call returned"
            );
            release.send(()).unwrap();
            let next = next.await;
            assert!(
                workspace.upgrade().is_none(),
                "the next permit holder still sees the cancelled open's workspace"
            );
            assert!(
                chan_workspace::lock::is_free(&lock_dir),
                "the next permit holder still meets the cancelled open's workspace lock"
            );
            let reopened = library
                .open_workspace(root.path())
                .expect("reopen without retrying");
            reopened.stop_open_recovery();
            drop(reopened);
            drop(next);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn an_abandoned_open_result_releases_the_workspace_before_its_permit() {
        struct Completion(Option<tokio::sync::oneshot::Sender<()>>);
        impl Drop for Completion {
            fn drop(&mut self) {
                let _ = self.0.take().unwrap().send(());
            }
        }
        // The workspace owns its driver, so this observes real workspace
        // destruction even when the blocking result is never received.
        struct ReleaseObserver {
            host: Weak<WorkspaceHost>,
            key: PathBuf,
            observed: Option<tokio::sync::oneshot::Sender<bool>>,
        }
        impl chan_workspace::RecoveryDriver for ReleaseObserver {
            fn wake(&self, _: chan_workspace::WorkspaceGeneration) {}
        }
        impl Drop for ReleaseObserver {
            fn drop(&mut self) {
                let host = self.host.upgrade().unwrap();
                let call_key = (self.key.clone(), RootCall::Mount);
                let mut next = Box::pin(host.root_calls.lock(&call_key));
                let held = std::future::Future::poll(
                    next.as_mut(),
                    &mut std::task::Context::from_waker(std::task::Waker::noop()),
                )
                .is_pending();
                let _ = self.observed.take().unwrap().send(held);
            }
        }
        tokio::time::timeout(Duration::from_secs(30), async {
            let cfg = tempfile::tempdir().unwrap();
            let root = tempfile::tempdir().unwrap();
            let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
            library.register_workspace(root.path()).unwrap();
            let host = Arc::new(WorkspaceHost::new(library.clone(), fake_builder()));
            let key = canonical_key(root.path());
            let (observed, observation) = tokio::sync::oneshot::channel();
            let mut observer = Some(ReleaseObserver {
                host: Arc::downgrade(&host),
                key: key.clone(),
                observed: Some(observed),
            });
            let (opened, opening) = tokio::sync::oneshot::channel();
            let mut opened = Some(opened);
            let (finished, completion) = tokio::sync::oneshot::channel();
            let finished = Completion(Some(finished));
            let (release, released) = std::sync::mpsc::channel();
            *host.open_attempt_probe.lock().unwrap() = Some(Box::new(move |result| {
                let _ = &finished;
                let workspace = result.as_ref().expect("the filesystem open succeeds");
                workspace.stop_open_recovery();
                workspace.set_recovery_driver(Arc::new(observer.take().unwrap()));
                opened
                    .take()
                    .unwrap()
                    .send(workspace.paths().lock.clone())
                    .unwrap();
                released.recv_timeout(Duration::from_secs(30)).unwrap();
            }));
            let mut mount = Box::pin(
                host.open_or_get_registered_workspace(root.path(), serve_config("/abandoned")),
            );
            let lock_dir = tokio::select! {
                opened = opening => opened.unwrap(),
                result = &mut mount => panic!("the held open finished: {result:?}"),
            };
            release.send(()).unwrap();
            // The probe's capture drops after the blocking closure has made
            // its successful result. Leave the mount unpolled until then so
            // cancellation cannot take the between-attempts error path.
            completion.await.unwrap();
            drop(mount);
            assert!(
                observation.await.unwrap(),
                "an abandoned result released its call permit before its workspace"
            );
            let _next = host.root_calls.lock(&(key.clone(), RootCall::Mount)).await;
            assert!(chan_workspace::lock::is_free(&lock_dir));
            let reopened = library
                .open_workspace(root.path())
                .expect("reopen without retrying");
            reopened.stop_open_recovery();
        })
        .await
        .unwrap();
    }

    /// The blocking pool panics when the OS gives it no thread and it has
    /// none, having queued the task for the first thread it gets. The drop
    /// of an unreceived open hands its release to that pool, and a drop that
    /// unwinds takes its thread's task with it, or the process when that
    /// thread is already unwinding.
    #[test]
    fn dropping_an_unreceived_open_does_not_unwind_when_the_pool_has_no_thread() {
        // A stack no OS grants, so the pool's first thread cannot start.
        const NO_SUCH_STACK: usize = usize::MAX / 4 + 1;
        let cfg = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let workspace = library.open_workspace(root.path()).unwrap();
        workspace.stop_open_recovery();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .thread_stack_size(NO_SUCH_STACK)
            .build()
            .unwrap();
        let _context = runtime.enter();
        assert!(
            std::panic::catch_unwind(|| drop(tokio::task::spawn_blocking(|| ()))).is_err(),
            "fixture: the pool started a thread"
        );
        let answer = OpenAnswer {
            opened: Some(Ok(workspace)),
            permit: None,
        };
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || drop(answer))).is_ok(),
            "the drop of an unreceived open unwound when the pool could not start a thread"
        );
    }

    /// A runtime whose blocking pool has begun its shutdown refuses a task
    /// inside the spawn, and drops the task's closure there while it holds
    /// the pool's own lock, which every blocking spawn of that runtime
    /// takes. The release of an unreceived open waits on its workspace for
    /// as long as the root's filesystem makes it, so it is not made inside
    /// that refusal: a second blocking spawn returns while the release is
    /// still held.
    ///
    /// The workspace owns its recovery driver and drops it with its last
    /// reference, so a driver whose drop waits holds the release where the
    /// join of a recovery worker would.
    #[test]
    fn a_refused_release_of_an_unreceived_open_leaves_the_blocking_pool_free() {
        const HELD: Duration = Duration::from_secs(30);
        const SPAWN_BOUND: Duration = Duration::from_secs(5);
        struct HeldRelease {
            entered: std::sync::mpsc::Sender<std::thread::ThreadId>,
            release: Mutex<std::sync::mpsc::Receiver<()>>,
        }
        impl chan_workspace::RecoveryDriver for HeldRelease {
            fn wake(&self, _: chan_workspace::WorkspaceGeneration) {}
        }
        impl Drop for HeldRelease {
            fn drop(&mut self) {
                let _ = self.entered.send(std::thread::current().id());
                let _ = self.release.lock().unwrap().recv_timeout(HELD);
            }
        }
        let cfg = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let workspace = library.open_workspace(root.path()).unwrap();
        workspace.stop_open_recovery();
        let (entered, entry) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        workspace.set_recovery_driver(Arc::new(HeldRelease {
            entered,
            release: Mutex::new(released),
        }));
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .build()
            .unwrap();
        let handle = runtime.handle().clone();
        runtime.shutdown_background();
        let answer = OpenAnswer {
            opened: Some(Ok(workspace)),
            permit: None,
        };
        let dropping = {
            let handle = handle.clone();
            std::thread::spawn(move || {
                let _context = handle.enter();
                drop(answer);
            })
        };
        assert_eq!(
            entry
                .recv_timeout(HELD)
                .expect("fixture: the release of the unreceived open never began"),
            dropping.thread().id(),
            "a stopping runtime's refused release was not made by the thread that dropped \
             the open's answer"
        );
        let (spawned, spawning) = std::sync::mpsc::channel();
        let other = std::thread::spawn(move || {
            drop(handle.spawn_blocking(|| ()));
            let _ = spawned.send(());
        });
        let free = spawning.recv_timeout(SPAWN_BOUND).is_ok();
        release.send(()).unwrap();
        dropping.join().unwrap();
        other.join().unwrap();
        assert!(
            free,
            "a blocking spawn waited {SPAWN_BOUND:?} behind the release of an unreceived open \
             that its stopping runtime had refused"
        );
    }

    /// A recovery driver that reports, when its workspace is destroyed,
    /// whether the call permit `call` is still held. The workspace owns its
    /// driver, so this observes the workspace's release on whichever thread
    /// drops the last reference, even when nobody receives the call's result.
    struct PermitReleaseObserver {
        host: Weak<WorkspaceHost>,
        call: (PathBuf, RootCall),
        observed: Option<tokio::sync::oneshot::Sender<bool>>,
    }

    impl chan_workspace::RecoveryDriver for PermitReleaseObserver {
        fn wake(&self, _: chan_workspace::WorkspaceGeneration) {}
    }

    impl Drop for PermitReleaseObserver {
        fn drop(&mut self) {
            let host = self.host.upgrade().unwrap();
            let mut next = Box::pin(host.root_calls.lock(&self.call));
            let held = std::future::Future::poll(
                next.as_mut(),
                &mut std::task::Context::from_waker(std::task::Waker::noop()),
            )
            .is_pending();
            let _ = self.observed.take().unwrap().send(held);
        }
    }

    #[tokio::test]
    async fn an_abandoned_revalidation_releases_the_workspace_before_its_permit() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let cfg = tempfile::tempdir().unwrap();
            let root = tempfile::tempdir().unwrap();
            let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
            library.register_workspace(root.path()).unwrap();
            let host = WorkspaceHost::new(library, fake_builder());
            // The drain's release check waits on the held revalidation's
            // workspace, which cannot be released until the test lets it go.
            host.test_set_shutdown_release_budget(Duration::from_millis(50));
            let host = Arc::new(host);
            let key = canonical_key(root.path());
            host.open_or_get_registered_workspace(root.path(), serve_config("/mounted"))
                .await
                .unwrap();
            let workspace = host.live_workspace(root.path()).unwrap();
            workspace.stop_open_recovery();
            let (observed, observation) = tokio::sync::oneshot::channel();
            workspace.set_recovery_driver(Arc::new(PermitReleaseObserver {
                host: Arc::downgrade(&host),
                call: (key, RootCall::Revalidate),
                observed: Some(observed),
            }));
            let checked = Arc::downgrade(&workspace);
            drop(workspace);
            let (entered, entry) = tokio::sync::oneshot::channel();
            let (release, released) = std::sync::mpsc::channel();
            *host.revalidate_probe.lock().unwrap() = Some(RootCheckProbe {
                entered,
                release: released,
            });
            let mut revalidating = Box::pin(
                host.open_or_get_registered_workspace(root.path(), serve_config("/mounted")),
            );
            tokio::select! {
                entry = entry => entry.unwrap(),
                result = &mut revalidating => panic!("the revalidation was not held: {result:?}"),
            }
            drop(revalidating);
            // Tear the tenant down so the held revalidation's clone is the
            // workspace's last reference.
            host.shutdown_all().await.unwrap();
            while checked.strong_count() > 1 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            release.send(()).unwrap();
            assert!(
                observation.await.unwrap(),
                "an abandoned revalidation released its call permit before its workspace"
            );
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn an_abandoned_root_check_releases_the_workspace_before_its_permit() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let cfg = tempfile::tempdir().unwrap();
            let root = tempfile::tempdir().unwrap();
            let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
            library.register_workspace(root.path()).unwrap();
            let host = Arc::new(WorkspaceHost::new(library, fake_builder()));
            let key = canonical_key(root.path());
            let (observed, observation) = tokio::sync::oneshot::channel();
            let mut observer = Some(PermitReleaseObserver {
                host: Arc::downgrade(&host),
                call: (key, RootCall::Mount),
                observed: Some(observed),
            });
            let (opened, opening) = std::sync::mpsc::channel();
            *host.open_attempt_probe.lock().unwrap() = Some(Box::new(move |result| {
                let workspace = result.as_ref().expect("the filesystem open succeeds");
                workspace.stop_open_recovery();
                workspace.set_recovery_driver(Arc::new(observer.take().unwrap()));
                opened.send(Arc::downgrade(workspace)).unwrap();
            }));
            let (entered, entry) = tokio::sync::oneshot::channel();
            let (release, released) = std::sync::mpsc::channel();
            *host.root_check_probe.lock().unwrap() = Some(RootCheckProbe {
                entered,
                release: released,
            });
            let mut mount = Box::pin(
                host.open_or_get_registered_workspace(root.path(), serve_config("/checked")),
            );
            tokio::select! {
                entry = entry => entry.unwrap(),
                result = &mut mount => panic!("the root check was not held: {result:?}"),
            }
            let checked = opening.try_recv().unwrap();
            // Leaving drops the caller's tenant and the workspace it holds, so
            // the held check's clone is the workspace's last reference.
            drop(mount);
            assert_eq!(
                checked.strong_count(),
                1,
                "fixture: the abandoned caller's tenant kept its workspace"
            );
            release.send(()).unwrap();
            assert!(
                observation.await.unwrap(),
                "an abandoned root check released its call permit before its workspace"
            );
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn the_public_open_resolves_its_key_before_it_builds_its_tenant() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let cfg = tempfile::tempdir().unwrap();
            let root = tempfile::tempdir().unwrap();
            let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
            library.register_workspace(root.path()).unwrap();
            let workspace = library.open_workspace(root.path()).unwrap();
            workspace.stop_open_recovery();
            let (entered, building) = tokio::sync::oneshot::channel();
            let release = Arc::new(tokio::sync::Semaphore::new(0));
            let host = WorkspaceHost::new(
                library,
                Arc::new(GatedWorkspaceBuilder {
                    entered: std::sync::Mutex::new(Some(entered)),
                    release: release.clone(),
                }),
            );
            let (keys, resolved) = std::sync::mpsc::channel();
            *host.blocking_thread_probe.lock().unwrap() = Some(keys);
            let mut opening = Box::pin(host.open_workspace(workspace, serve_config("/public")));
            tokio::select! {
                building = building => building.unwrap(),
                result = &mut opening => panic!("the tenant build was not held: {result:?}"),
            }
            assert!(
                resolved.try_recv().is_ok(),
                "the public open built its tenant before it resolved its root's key"
            );
            release.add_permits(1);
            opening.await.unwrap();
            host.close_workspace("/public", false).await.unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn an_open_of_a_mounted_root_returns_beside_an_abandoned_revalidation() {
        tokio::time::timeout(Duration::from_secs(60), async {
            let cfg = tempfile::tempdir().unwrap();
            let root = tempfile::tempdir().unwrap();
            let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
            library.register_workspace(root.path()).unwrap();
            let host = Arc::new(WorkspaceHost::new(library, fake_builder()));
            let mounted = host
                .open_or_get_registered_workspace(root.path(), serve_config("/mounted"))
                .await
                .unwrap();
            let (entered, entry) = tokio::sync::oneshot::channel();
            let (release, released) = std::sync::mpsc::channel();
            *host.revalidate_probe.lock().unwrap() = Some(RootCheckProbe {
                entered,
                release: released,
            });
            let mut first = Box::pin(
                host.open_or_get_registered_workspace(root.path(), serve_config("/mounted")),
            );
            tokio::select! {
                entry = entry => entry.unwrap(),
                result = &mut first => panic!("the revalidation was not held: {result:?}"),
            }
            drop(first);
            // A second revalidation would take this hold and say so.
            let (again, mut revalidated) = tokio::sync::oneshot::channel();
            let (_again_release, again_released) = std::sync::mpsc::channel();
            *host.revalidate_probe.lock().unwrap() = Some(RootCheckProbe {
                entered: again,
                release: again_released,
            });
            let second = tokio::time::timeout(
                Duration::from_secs(5),
                host.open_or_get_registered_workspace(root.path(), serve_config("/mounted")),
            )
            .await;
            release.send(()).unwrap();
            let second = second
                .expect("an open of a mounted root waited for a revalidation whose caller left")
                .expect("an open of a mounted root returns its mount");
            assert_eq!(second.prefix, mounted.prefix);
            assert!(
                revalidated.try_recv().is_err(),
                "an open of a mounted root revalidated beside a revalidation in flight"
            );
            host.close_workspace_for_root(root.path(), false)
                .await
                .unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn already_open_mount_waits_for_an_in_process_release() {
        // A hang guard, not a latency bound: the workspace opens and the close are
        // real I/O that a loaded runner can stretch to several seconds, and the
        // ordering this pins is asserted below rather than timed.
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let cfg = tempfile::tempdir().unwrap();
            let root = tempfile::tempdir().unwrap();
            let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
            library.register_workspace(root.path()).unwrap();
            let held = library.open_workspace(root.path()).unwrap();
            let host = Arc::new(WorkspaceHost::new(library, fake_builder()));
            let observing_host = Arc::downgrade(&host);
            let observing_root = root.path().to_path_buf();
            let (observed, observation) = tokio::sync::oneshot::channel();
            *host.open_release_probe.lock().unwrap() = Some(Box::new(move || {
                let status = observing_host
                    .upgrade()
                    .unwrap()
                    .workspace_status(&observing_root);
                observed.send(status).unwrap();
                drop(held);
            }));
            let result = host
                .open_registered_workspace(root.path(), serve_config("/workspace"))
                .await;
            assert_eq!(
                observation.await.unwrap(),
                (WorkspaceStatus::Starting, None)
            );
            assert!(
                result.is_ok(),
                "mount did not wait for the in-process release: {result:?}"
            );
            assert_eq!(
                host.workspace_status(root.path()),
                (WorkspaceStatus::Running, None)
            );
            host.close_workspace("/workspace", false).await.unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn already_open_mount_reports_releasing_after_the_budget() {
        // A hang guard, not a latency bound: the workspace opens and the close are
        // real I/O that a loaded runner can stretch to several seconds, and the
        // budget is asserted below as a lower bound on the wait.
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let cfg = tempfile::tempdir().unwrap();
            let root = tempfile::tempdir().unwrap();
            let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
            library.register_workspace(root.path()).unwrap();
            let held = library.open_workspace(root.path()).unwrap();
            let mut host = WorkspaceHost::new(library, fake_builder());
            let budget = std::time::Duration::from_millis(40);
            host.open_release_budget = budget;
            let host = Arc::new(host);
            let observing_host = Arc::downgrade(&host);
            let observing_root = root.path().to_path_buf();
            let (observed, observation) = tokio::sync::oneshot::channel();
            *host.open_release_probe.lock().unwrap() = Some(Box::new(move || {
                let status = observing_host
                    .upgrade()
                    .unwrap()
                    .workspace_status(&observing_root);
                observed.send((status, std::time::Instant::now())).unwrap();
            }));
            let error = host
                .open_registered_workspace(root.path(), serve_config("/workspace"))
                .await
                .unwrap_err();
            let (status, started) = observation.await.unwrap();
            assert_eq!(status, (WorkspaceStatus::Starting, None));
            assert!(
                started.elapsed() >= budget,
                "mount answered before the release budget"
            );
            assert!(
                matches!(error, Error::Core(ChanError::WorkspaceAlreadyOpen)),
                "{error}"
            );
            assert_eq!(
                host.workspace_status(root.path()),
                (
                    WorkspaceStatus::Error,
                    Some("workspace is still releasing; retry".into())
                )
            );
            drop(held);
            host.open_registered_workspace(root.path(), serve_config("/workspace"))
                .await
                .unwrap();
            assert_eq!(
                host.workspace_status(root.path()),
                (WorkspaceStatus::Running, None)
            );
            host.close_workspace("/workspace", false).await.unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn interrupted_mount_already_open_reports_releasing_and_allows_retry() {
        // A hang guard, not a latency bound. The sequence is real I/O (library and
        // workspace opens, three mount attempts, a close) with no completion signal
        // to await. A paused clock does not fit either: each mount opens on the
        // blocking pool and times its release wait with `std::time::Instant`, so a
        // paused runtime would jump this timeout forward while a mount is still
        // working. Thirty seconds is far past any runner's filesystem latency, and a
        // mount that never gets the root back still fails here.
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let cfg = tempfile::tempdir().unwrap();
            let root = tempfile::tempdir().unwrap();
            let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
            library.register_workspace(root.path()).unwrap();
            let workspace = library.open_workspace(root.path()).unwrap();
            let mut host = WorkspaceHost::new(library, fake_builder());
            host.open_release_budget = std::time::Duration::from_millis(40);
            let error = host
                .open_registered_workspace(root.path(), serve_config("/workspace"))
                .await
                .unwrap_err();
            assert!(
                matches!(error, Error::Core(ChanError::WorkspaceAlreadyOpen)),
                "{error}"
            );
            assert_eq!(
                host.workspace_status(root.path()),
                (
                    WorkspaceStatus::Error,
                    Some("workspace is still releasing; retry".into())
                )
            );
            drop(workspace);
            host.open_registered_workspace(root.path(), serve_config("/workspace"))
                .await
                .unwrap();
            assert_eq!(
                host.workspace_status(root.path()),
                (WorkspaceStatus::Running, None)
            );
            // A contention error for a root actually mounted here clears stale state.
            host.mount_state
                .lock()
                .unwrap()
                .insert(canonical_key(root.path()), MountState::Starting);
            host.open_registered_workspace(root.path(), serve_config("/other"))
                .await
                .unwrap_err();
            assert_eq!(
                host.workspace_status(root.path()),
                (WorkspaceStatus::Running, None)
            );
            assert!(!host
                .mount_state
                .lock()
                .unwrap()
                .contains_key(&canonical_key(root.path())));
            host.close_workspace("/workspace", false).await.unwrap();
        })
        .await
        .expect("the interrupted-mount retry sequence hung past its 30 s guard");
    }

    #[tokio::test]
    async fn interrupted_mount_cancellation_settles_starting() {
        // A hang guard, not a latency bound, for the reason given in
        // `interrupted_mount_already_open_reports_releasing_and_allows_retry`. The
        // gated builder, the semaphore and the library-change notify already order
        // the steps; this bound fails the test if one of them never fires, while
        // the mounts and the close around them stay real I/O a slow runner stretches.
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let cfg = tempfile::tempdir().unwrap();
            let root = tempfile::tempdir().unwrap();
            let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
            library.register_workspace(root.path()).unwrap();
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
            let release = Arc::new(tokio::sync::Semaphore::new(0));
            let host = Arc::new(WorkspaceHost::new(
                library,
                Arc::new(GatedWorkspaceBuilder {
                    entered: std::sync::Mutex::new(Some(entered_tx)),
                    release: release.clone(),
                }),
            ));
            let mounting_host = host.clone();
            let mounting_root = root.path().to_path_buf();
            let mount = tokio::spawn(async move {
                mounting_host
                    .open_registered_workspace(mounting_root, serve_config("/workspace"))
                    .await
            });
            entered_rx.await.unwrap();
            assert_eq!(
                host.workspace_status(root.path()).0,
                WorkspaceStatus::Starting
            );
            let notify = host.library_change_notify();
            let changed = notify.notified();
            mount.abort();
            assert!(mount.await.unwrap_err().is_cancelled());
            assert_eq!(
                host.workspace_status(root.path()),
                (
                    WorkspaceStatus::Error,
                    Some("workspace is still releasing; retry".into())
                )
            );
            changed.await;
            release.add_permits(1);
            host.open_registered_workspace(root.path(), serve_config("/workspace"))
                .await
                .unwrap();
            assert_eq!(
                host.workspace_status(root.path()).0,
                WorkspaceStatus::Running
            );
            host.close_workspace("/workspace", false).await.unwrap();
        })
        .await
        .expect("the cancelled-mount sequence hung past its 30 s guard");
    }

    #[tokio::test]
    async fn interrupted_mount_after_cancelled_close_never_stays_starting() {
        // A hang guard, not a latency bound, for the reason given in
        // `interrupted_mount_already_open_reports_releasing_and_allows_retry`. The
        // gated shutdown's entered channel orders the cancelled close; this bound
        // fails the test if it never fires or a mount never gets the root back,
        // while the mounts and the close stay real I/O a slow runner stretches.
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let cfg = tempfile::tempdir().unwrap();
            let root = tempfile::tempdir().unwrap();
            let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
            library.register_workspace(root.path()).unwrap();
            let workspace = library.open_workspace(root.path()).unwrap();
            // A blocking operation may outlive teardown and keep the writer handle.
            let lingering = workspace.clone();
            let mut host = WorkspaceHost::new(library, fake_builder());
            host.open_release_budget = std::time::Duration::from_millis(40);
            let (entered_tx, mut entered_rx) = tokio::sync::mpsc::unbounded_channel();
            let mut artifacts = fake_artifacts_with_gated_shutdown(
                entered_tx,
                Arc::new(tokio::sync::Semaphore::new(0)),
                Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            );
            artifacts.cell = Arc::new(FakeWorkspaceCell(std::sync::Mutex::new(Some(workspace))));
            host.workspaces.write().unwrap().insert("/workspace".into(), HostedWorkspaceRuntime {
                clear_started: false,
                mount_identity: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                holds_workspace: true,
                workspace_metadata_key: None,
                root: root.path().to_path_buf(),
                canonical_root: canonical_key(root.path()),
                handle: ServeHandle {
                    addr: ([127, 0, 0, 1], 0).into(),
                    prefix: "/workspace".into(),
                    token: None,
                },
                artifacts,
            });
            let mut close = Box::pin(host.close_workspace_for_root(root.path(), false));
            tokio::select! {
                entered = entered_rx.recv() => entered.unwrap(),
                result = close.as_mut() => panic!("close finished before shutdown gate: {result:?}"),
            }
            drop(close);
            assert_eq!(host.workspace_status(root.path()).0, WorkspaceStatus::Stopped);
            let error = host.open_registered_workspace(root.path(), serve_config("/workspace")).await.unwrap_err();
            assert!(matches!(error, Error::Core(ChanError::WorkspaceAlreadyOpen)));
            assert_eq!(host.workspace_status(root.path()), (WorkspaceStatus::Error, Some("workspace is still releasing; retry".into())));
            drop(lingering);
            host.open_registered_workspace(root.path(), serve_config("/workspace")).await.unwrap();
            assert_eq!(host.workspace_status(root.path()).0, WorkspaceStatus::Running);
            host.close_workspace("/workspace", false).await.unwrap();
        }).await.expect("the cancelled-close remount sequence hung past its 30 s guard");
    }

    #[tokio::test]
    async fn close_workspace_releases_the_flock_before_returning() {
        // The on→off→on wedge fix: `close_workspace` must not return until the
        // per-workspace flock is genuinely released, not merely once the last
        // `Arc`'s strong count hits zero (which happens BEFORE `Workspace::drop`
        // runs the `_lock` drop). Asserted deterministically: the flock is free
        // the instant close returns.
        let cfg = tempfile::tempdir().expect("config dir");
        let root = tempfile::tempdir().expect("workspace");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        lib.register_workspace(root.path()).expect("register");
        let host = Arc::new(WorkspaceHost::new(lib, fake_builder()));
        host.open_registered_workspace(root.path(), serve_config("/ws"))
            .await
            .expect("open");

        // Capture the lock dir from the live workspace; while mounted, held.
        let lock_dir = host
            .live_workspace(root.path())
            .expect("live workspace")
            .paths()
            .lock
            .clone();
        assert!(
            !chan_workspace::lock::is_free(&lock_dir),
            "flock is held while the workspace is mounted"
        );

        assert!(host
            .close_workspace("/ws", false)
            .await
            .expect("close")
            .completed());
        assert!(
            chan_workspace::lock::is_free(&lock_dir),
            "flock is free the moment close_workspace returns"
        );
    }

    #[tokio::test]
    async fn close_workspace_for_root_unmounts_by_path() {
        let cfg = tempfile::tempdir().expect("config dir");
        let root = tempfile::tempdir().expect("workspace");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        lib.register_workspace(root.path()).expect("register");
        let host = Arc::new(WorkspaceHost::new(lib, fake_builder()));
        host.open_registered_workspace(root.path(), serve_config("/ws"))
            .await
            .expect("open");

        // The `chan close` host path: unmount the matching tenant by root.
        assert!(host
            .close_workspace_for_root(root.path(), false)
            .await
            .expect("close by root")
            .completed());
        assert!(host.mounted_prefixes().expect("prefixes").is_empty());

        // An already-unmounted root and an unknown root both report false
        // (no panic, no error) so unserve is idempotent / 404-able.
        assert!(host
            .close_workspace_for_root(root.path(), false)
            .await
            .expect("absent root")
            .not_found());
        let other = tempfile::tempdir().expect("other");
        assert!(host
            .close_workspace_for_root(other.path(), false)
            .await
            .expect("unknown root")
            .not_found());
    }

    #[tokio::test]
    async fn close_for_root_accepts_registered_starting_before_runtime_lands() {
        let cfg = tempfile::tempdir().expect("config dir");
        let root = tempfile::tempdir().expect("workspace");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        let key = lib
            .register_workspace(root.path())
            .expect("register")
            .root_path
            .to_string_lossy()
            .into_owned();
        let host = Arc::new(WorkspaceHost::new(lib, fake_builder()));
        let overlay = Arc::new(WorkspaceOverlay::open(cfg.path().join("workspaces.json")));
        overlay.set(&key, true);
        host.install_workspace_overlay(Arc::clone(&overlay));

        // DevserverState publishes this edge before spawning its mount future.
        // `chan close` must accept the registered intent even though no runtime
        // has landed in the host map yet.
        host.mark_workspace_starting(root.path());
        assert_eq!(
            host.workspace_status(root.path()).0,
            WorkspaceStatus::Starting
        );
        assert!(host
            .close_workspace_for_root(root.path(), false)
            .await
            .expect("close starting root")
            .completed());

        assert_eq!(
            host.workspace_status(root.path()).0,
            WorkspaceStatus::Stopped
        );
        assert!(host.mounted_prefixes().expect("prefixes").is_empty());
        assert!(
            host.library().workspace_paths_for(root.path()).is_some(),
            "plain close keeps the registry row"
        );
        let row = overlay
            .entries()
            .into_iter()
            .find(|row| row.path == key)
            .expect("overlay row");
        assert!(!row.desired_on, "close persists the pending row off");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn close_and_remove_use_one_overlay_row_through_a_symlink_alias() {
        use std::os::unix::fs::symlink;

        let cfg = tempfile::tempdir().expect("config dir");
        let roots = tempfile::tempdir().expect("workspace parent");
        let root = roots.path().join("workspace");
        let alias = roots.path().join("alias");
        std::fs::create_dir(&root).expect("workspace");
        symlink(&root, &alias).expect("workspace alias");

        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        let registered = lib.register_workspace(&alias).expect("register");
        let key = registered.root_path.to_string_lossy().into_owned();
        let host = Arc::new(WorkspaceHost::new(lib, fake_builder()));
        let overlay = Arc::new(WorkspaceOverlay::open(cfg.path().join("workspaces.json")));
        overlay.set(&key, true);
        host.install_workspace_overlay(Arc::clone(&overlay));

        host.mark_workspace_starting(&registered.root_path);
        assert!(host
            .close_workspace_for_root(&alias, false)
            .await
            .expect("close through alias")
            .completed());
        let rows = overlay.entries();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].path, key);
        assert!(!rows[0].desired_on);

        assert!(host
            .remove_workspace_for_root(&alias, false)
            .await
            .expect("remove through alias")
            .completed());
        assert!(overlay.entries().is_empty());
        assert!(host.library().list_workspaces().is_empty());
    }

    #[tokio::test]
    async fn shutdown_close_preserves_the_overlay_on_state() {
        // The desktop Exit handler snapshots the on-set (persist_workspaces) and
        // THEN tears every mounted workspace down. Teardown must not touch the
        // overlay, or a slow close racing process death flips a just-persisted
        // workspace off for the next boot. The shutdown close unmounts but leaves
        // the on row intact.
        let cfg = tempfile::tempdir().expect("config dir");
        let root = tempfile::tempdir().expect("workspace");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        let key = lib
            .register_workspace(root.path())
            .expect("register")
            .root_path
            .to_string_lossy()
            .into_owned();
        let host = Arc::new(WorkspaceHost::new(lib, fake_builder()));

        let overlay = Arc::new(WorkspaceOverlay::open(cfg.path().join("workspaces.json")));
        overlay.set(&key, true);
        host.install_workspace_overlay(Arc::clone(&overlay));

        host.open_registered_workspace(root.path(), serve_config("/ws"))
            .await
            .expect("open");

        assert!(host
            .close_workspace_for_root_preserving_overlay(root.path(), false)
            .await
            .expect("shutdown close")
            .completed());

        // Unmounted, but the desired-state row is still on for the next boot.
        assert!(host.mounted_prefixes().expect("prefixes").is_empty());
        assert_eq!(overlay.on_paths(), vec![key]);
    }

    #[tokio::test]
    async fn cancelled_close_clears_closing_and_persists_off() {
        let cfg = tempfile::tempdir().expect("config dir");
        let root = tempfile::tempdir().expect("workspace");
        let canonical_root = canonical_key(root.path());
        let key = canonical_root.to_string_lossy().into_owned();
        let library = Library::open_at(cfg.path().join("config.toml")).expect("library");
        let host = WorkspaceHost::new(library, fake_builder());
        let overlay_path = cfg.path().join("workspaces.json");
        let overlay = Arc::new(WorkspaceOverlay::open(overlay_path.clone()));
        overlay.set(&key, true);
        host.install_workspace_overlay(Arc::clone(&overlay));

        let (entered_tx, mut entered_rx) = tokio::sync::mpsc::unbounded_channel();
        let completed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        host.workspaces.write().expect("host map").insert(
            "/workspace".into(),
            HostedWorkspaceRuntime {
                clear_started: false,
                mount_identity: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                holds_workspace: true,
                workspace_metadata_key: None,
                root: root.path().to_path_buf(),
                canonical_root: canonical_root.clone(),
                handle: ServeHandle {
                    addr: ([127, 0, 0, 1], 0).into(),
                    prefix: "/workspace".into(),
                    token: None,
                },
                artifacts: fake_artifacts_with_gated_shutdown(
                    entered_tx,
                    Arc::new(tokio::sync::Semaphore::new(0)),
                    Arc::clone(&completed),
                ),
            },
        );
        let mut close = Box::pin(host.close_workspace_for_root(root.path(), false));
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            tokio::select! {
                entered = entered_rx.recv() => entered.expect("tenant shutdown started"),
                result = close.as_mut() => panic!("close finished before release: {result:?}"),
            }
        })
        .await
        .expect("close enters shutdown");
        assert_eq!(
            host.workspace_status(root.path()).0,
            WorkspaceStatus::Closing
        );
        assert!(host.mounted_prefixes().expect("prefixes").is_empty());
        let notify = host.library_change_notify();
        let changed = notify.notified();
        drop(close);

        let persisted = WorkspaceOverlay::open(overlay_path).entries();
        assert_eq!(
            (
                host.workspace_status(root.path()).0,
                persisted[0].desired_on
            ),
            (WorkspaceStatus::Stopped, false),
            "cancelled close must settle the status and retain the off intent"
        );
        assert!(!overlay.entries()[0].desired_on);
        tokio::time::timeout(std::time::Duration::from_secs(3), changed)
            .await
            .expect("cancelled close notifies the feed");
        assert_eq!(completed.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    struct HeldClearCell {
        release: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        entered: std::sync::mpsc::Sender<()>,
        clears: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl WorkspaceCellHandle for HeldClearCell {
        fn workspace(&self) -> Option<Arc<Workspace>> {
            None
        }

        fn cancel_reindex(&self) {}

        fn clear(&self) -> crate::tenant::ClearCell {
            let release = self.release.lock().unwrap().take();
            let entered = self.entered.clone();
            let clears = Arc::clone(&self.clears);
            // A teardown that stalls in the filesystem stalls a job of the
            // blocking pool.
            Box::pin(async move {
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = entered.send(());
                    if let Some(release) = release {
                        let _ = release.recv();
                    }
                })
                .await;
                clears.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                None
            })
        }
    }

    #[test]
    fn host_drain_leaves_a_stalled_clear_and_shuts_down_healthy_tenants() {
        for close_publication in [false, true] {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .expect("runtime");
            let cfg = tempfile::tempdir().expect("config");
            let library = Library::open_at(cfg.path().join("config.toml")).expect("library");
            let host = WorkspaceHost::new(library, fake_builder());
            host.test_set_shutdown_release_budget(Duration::from_millis(40));
            // Using the production deadline in place of the budget must fail.
            let bound = WORKSPACE_SHUTDOWN_RELEASE_TIMEOUT / 2;
            let (release, held) = std::sync::mpsc::channel();
            let (entered, arrivals) = std::sync::mpsc::channel();
            let stalled = Arc::new(HeldClearCell {
                release: std::sync::Mutex::new(Some(held)),
                entered: entered.clone(),
                clears: Default::default(),
            });
            let healthy = Arc::new(HeldClearCell {
                release: std::sync::Mutex::new(None),
                entered,
                clears: Default::default(),
            });
            for (prefix, cell) in [("/stalled", stalled.clone()), ("/healthy", healthy.clone())] {
                host.workspaces.write().unwrap().insert(
                    prefix.into(),
                    HostedWorkspaceRuntime {
                        clear_started: false,
                        mount_identity: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                        holds_workspace: true,
                        workspace_metadata_key: None,
                        root: cfg.path().to_path_buf(),
                        canonical_root: cfg.path().to_path_buf(),
                        handle: ServeHandle {
                            addr: ([127, 0, 0, 1], 0).into(),
                            prefix: prefix.into(),
                            token: None,
                        },
                        artifacts: fake_artifacts(Router::new(), cell),
                    },
                );
            }
            let host = Arc::new(host);
            let draining = Arc::clone(&host);
            let (done, finished) = std::sync::mpsc::channel();
            let shutdown = runtime.spawn(async move {
                let result = draining.drain_tenants(close_publication).await;
                let _ = done.send(result);
            });
            let outcome = finished.recv_timeout(bound);
            let held_at_return = stalled.clears.load(std::sync::atomic::Ordering::SeqCst) == 0;
            let healthy_at_return = healthy.clears.load(std::sync::atomic::Ordering::SeqCst);
            // Disconnect also releases the clear if an assertion unwinds.
            drop(release);
            runtime.block_on(shutdown).expect("drain task");
            assert!(
                outcome.is_ok(),
                "host drain waited on a stalled cell clear: {outcome:?}"
            );
            outcome.unwrap().expect("drain");
            assert!(held_at_return, "the stalled clear completed before release");
            assert_eq!(
                healthy_at_return, 1,
                "the healthy tenant was not cleared once"
            );
            assert!(
                arrivals.try_iter().count() >= 2,
                "both cells must enter clear"
            );
            assert!(host.mounted_prefixes().unwrap().is_empty());
        }
    }

    /// A close of a mounted workspace whose teardown does not end inside the
    /// close's bound, and what a later off, removal and open of that root
    /// answer while it still runs.
    mod a_close_still_held_at_its_bound {
        use super::*;
        use std::sync::atomic::Ordering::SeqCst;
        use std::sync::mpsc;

        /// The teardown and open budgets these tests set.
        const BUDGET: Duration = Duration::from_millis(40);
        /// The kept fixture's teardown budget. That fixture tears down a real
        /// workspace, whose release joins its watcher and recovery threads, so
        /// a loaded runner can take longer than [`BUDGET`]; it stays under
        /// [`BOUND`], so a close that waits out the production deadline stays
        /// red.
        const KEPT_BUDGET: Duration = Duration::from_secs(1);
        /// How long a call may take to answer: half the production teardown
        /// budget, so a close that waits out the production deadline in
        /// place of the one set here, or has none, is red.
        const BOUND: Duration = Duration::from_millis(2500);
        /// The relinked fixture's teardown budget: a hang guard the test's
        /// own release ends, above every wait on that release, so a broken
        /// run fails at the wait that names its step.
        #[cfg(unix)]
        const RELINKED_TEARDOWN_BUDGET: Duration = Duration::from_secs(60);
        /// How long a wait on a held close's own step may take: far above its
        /// cost on a loaded host, so it only decides how soon a broken run
        /// reports.
        #[cfg(unix)]
        const HELD_STEP_GUARD: Duration = Duration::from_secs(30);

        fn still_releasing() -> (WorkspaceStatus, Option<String>) {
            (
                WorkspaceStatus::Error,
                Some(WORKSPACE_STILL_RELEASING.to_string()),
            )
        }

        /// A caller that holds only the stored root asks the host for its
        /// teardown answer and republishes the retry row while held.
        #[tokio::test]
        async fn a_releasing_answer_writes_the_retry_row() {
            let fx = fixture();
            close_and_leave(&fx).await;
            let key = canonical_key(&fx.row.root_path);
            fx.host.clear_canonical_root_lifecycle(&key);
            assert_eq!(
                fx.host.registered_workspace_status(&fx.row),
                (WorkspaceStatus::Stopped, None),
                "fixture: the prior row was not cleared"
            );
            assert!(fx.host.answer_root_still_releasing(&key));
            assert_eq!(
                fx.host.registered_workspace_status(&fx.row),
                still_releasing(),
                "the releasing answer did not write the retry row"
            );
            drop(fx.release);
            tokio::time::timeout(Duration::from_secs(10), async {
                while fx.host.teardown_running(std::slice::from_ref(&key)) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the teardown did not finish after release");
        }

        fn refused<T>(answer: &Result<Result<T, Error>, tokio::time::error::Elapsed>) -> bool {
            matches!(
                answer,
                Ok(Err(Error::Core(ChanError::WorkspaceAlreadyOpen)))
            )
        }

        /// A registered workspace that the overlay lists on, with a runtime
        /// at `/held` whose cell's clear does not return until `release` is
        /// dropped.
        struct Fixture {
            host: Arc<WorkspaceHost>,
            overlay: Arc<WorkspaceOverlay>,
            windows: Arc<WindowRegistry>,
            row: chan_workspace::KnownWorkspace,
            cell: Arc<HeldClearCell>,
            release: mpsc::Sender<()>,
            entered: mpsc::Receiver<()>,
            _dirs: [tempfile::TempDir; 2],
        }

        fn fixture() -> Fixture {
            let cfg = tempfile::tempdir().expect("config dir");
            let root = tempfile::tempdir().expect("workspace");
            let library = Library::open_at(cfg.path().join("config.toml")).expect("library");
            let row = library.register_workspace(root.path()).expect("register");
            let mut host = WorkspaceHost::new(library, fake_builder());
            host.test_set_shutdown_release_budget(BUDGET);
            host.open_release_budget = BUDGET;
            let overlay = Arc::new(WorkspaceOverlay::open(cfg.path().join("workspaces.json")));
            overlay.set(&row.root_path.to_string_lossy(), true);
            host.install_workspace_overlay(Arc::clone(&overlay));
            let windows = Arc::new(WindowRegistry::open(cfg.path().join("windows.json")));
            host.install_window_registry(Arc::clone(&windows), "local".into());
            let (release, held) = mpsc::channel();
            let (entered_tx, entered) = mpsc::channel();
            let cell = Arc::new(HeldClearCell {
                release: std::sync::Mutex::new(Some(held)),
                entered: entered_tx,
                clears: Default::default(),
            });
            host.workspaces.write().unwrap().insert(
                "/held".into(),
                HostedWorkspaceRuntime {
                    clear_started: false,
                    mount_identity: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    holds_workspace: true,
                    workspace_metadata_key: None,
                    root: row.root_path.clone(),
                    canonical_root: canonical_key(&row.root_path),
                    handle: ServeHandle {
                        addr: ([127, 0, 0, 1], 0).into(),
                        prefix: "/held".into(),
                        token: None,
                    },
                    artifacts: fake_artifacts(Router::new(), cell.clone()),
                },
            );
            Fixture {
                host: Arc::new(host),
                overlay,
                windows,
                row,
                cell,
                release,
                entered,
                _dirs: [cfg, root],
            }
        }

        /// A held runtime whose stored root resolves through a relinked path.
        #[cfg(unix)]
        fn relinked_fixture() -> Fixture {
            let (host, overlay, stored, canonical, dirs) = relinked_host();
            host.test_set_shutdown_release_budget(RELINKED_TEARDOWN_BUDGET);
            let row = host
                .library()
                .list_workspaces()
                .into_iter()
                .find(|row| row.root_path == stored)
                .expect("registered relinked root");
            let windows = Arc::new(WindowRegistry::open(dirs[0].path().join("windows.json")));
            host.install_window_registry(Arc::clone(&windows), "local".into());
            let (release, held) = mpsc::channel();
            let (entered_tx, entered) = mpsc::channel();
            let cell = Arc::new(HeldClearCell {
                release: std::sync::Mutex::new(Some(held)),
                entered: entered_tx,
                clears: Default::default(),
            });
            host.workspaces.write().unwrap().insert(
                "/held".into(),
                HostedWorkspaceRuntime {
                    clear_started: false,
                    mount_identity: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    holds_workspace: true,
                    workspace_metadata_key: None,
                    root: stored,
                    canonical_root: canonical,
                    handle: ServeHandle {
                        addr: ([127, 0, 0, 1], 0).into(),
                        prefix: "/held".into(),
                        token: None,
                    },
                    artifacts: fake_artifacts(Router::new(), cell.clone()),
                },
            );
            Fixture {
                host,
                overlay,
                windows,
                row,
                cell,
                release,
                entered,
                _dirs: dirs,
            }
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn a_relinked_close_keeps_both_keys_closing_during_off_by_either_path() {
            let fx = relinked_fixture();
            let stored = fx.row.root_path.clone();
            let canonical = canonical_key(&stored);
            assert_ne!(stored, canonical, "fixture: the root did not relink");
            let host = Arc::clone(&fx.host);
            let closing = tokio::spawn(async move { host.close_workspace("/held", false).await });
            tokio::time::timeout(HELD_STEP_GUARD, async {
                while fx.entered.try_recv().is_err() {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("the close did not reach its held teardown");

            for key in [&stored, &canonical] {
                assert!(!closing.is_finished(), "the close left its teardown bound");
                let answer =
                    tokio::time::timeout(BOUND, fx.host.close_workspace_for_root(key, false)).await;
                assert!(
                    matches!(answer, Ok(Ok(WorkspaceLifecycleOutcome::NotFound))),
                    "an off by {} during a close answered {answer:?}",
                    key.display()
                );
                assert!(fx.overlay.on_paths().is_empty(), "the off was not recorded");
                for status_key in [&stored, &canonical] {
                    assert_eq!(
                        fx.host.canonical_root_status(status_key),
                        (WorkspaceStatus::Closing, None),
                        "the close's mark under {} was cleared",
                        status_key.display()
                    );
                }
            }

            assert!(!closing.is_finished(), "the close left its teardown bound");
            drop(fx.release);
            let answer = tokio::time::timeout(HELD_STEP_GUARD, closing)
                .await
                .expect("the close did not answer after release")
                .expect("the close task ended")
                .expect("the close failed after release");
            assert!(answer.completed());
            for key in [&stored, &canonical] {
                assert_eq!(
                    fx.host.canonical_root_status(key),
                    (WorkspaceStatus::Stopped, None),
                    "a completed close left its mark under {}",
                    key.display()
                );
            }
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn a_devserver_clear_preserves_both_keys_of_another_close() {
            let fx = relinked_fixture();
            let stored = fx.row.root_path.clone();
            let canonical = canonical_key(&stored);
            assert_ne!(stored, canonical, "fixture: the root did not relink");
            let host = Arc::clone(&fx.host);
            let closing = tokio::spawn(async move { host.close_workspace("/held", false).await });
            tokio::time::timeout(HELD_STEP_GUARD, async {
                while fx.entered.try_recv().is_err() {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("the close did not reach its held teardown");

            for key in [&stored, &canonical] {
                assert!(!closing.is_finished(), "the close left its teardown bound");
                fx.host.clear_canonical_root_lifecycle(key);
                for status_key in [&stored, &canonical] {
                    assert_eq!(
                        fx.host.canonical_root_status(status_key).0,
                        WorkspaceStatus::Closing,
                        "a devserver clear erased the close's mark under {}",
                        status_key.display()
                    );
                }
            }

            drop(fx.release);
            tokio::time::timeout(HELD_STEP_GUARD, closing)
                .await
                .expect("the close did not finish")
                .expect("the close task ended")
                .expect("the close failed");
            fx.host.mark_canonical_root_starting(&stored);
            assert_eq!(
                fx.host.canonical_root_status(&stored).0,
                WorkspaceStatus::Starting,
                "fixture: the settled row was not marked starting"
            );
            fx.host.clear_canonical_root_lifecycle(&stored);
            assert_eq!(
                fx.host.canonical_root_status(&stored).0,
                WorkspaceStatus::Stopped,
                "a devserver clear did not remove a non-closing row"
            );
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn a_relinked_close_left_by_its_caller_clears_both_marks() {
            let fx = relinked_fixture();
            let stored = fx.row.root_path.clone();
            let canonical = canonical_key(&stored);
            close_and_leave(&fx).await;
            for key in [&stored, &canonical] {
                assert_eq!(
                    fx.host.canonical_root_status(key),
                    (WorkspaceStatus::Stopped, None),
                    "an abandoned close kept its mark under {}",
                    key.display()
                );
                assert!(fx.host.answer_root_still_releasing(key));
                assert_eq!(fx.host.canonical_root_status(key), still_releasing());
            }
            drop(fx.release);
            tokio::time::timeout(Duration::from_secs(10), async {
                while fx
                    .host
                    .teardown_running(&[stored.clone(), canonical.clone()])
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the teardown did not end after release");
        }

        /// Start a close by root and drop it once its teardown has entered
        /// the cell's clear, so the teardown runs on with no caller and no
        /// lifecycle call of the root is in flight.
        async fn close_and_leave(fx: &Fixture) {
            let key = canonical_key(&fx.row.root_path);
            assert!(!fx.host.teardown_running(std::slice::from_ref(&key)));
            let mut close = Box::pin(fx.host.close_workspace_for_root(&fx.row.root_path, false));
            // Both fixtures use fake_artifacts with no tenant tasks, so a
            // pending close that holds its teardown has dispatched the clear.
            // Stop polling before waiting for entry, so this caller cannot
            // finish its close deadline while the observer is delayed.
            tokio::time::timeout(
                Duration::from_secs(10),
                std::future::poll_fn(|cx| match std::future::Future::poll(close.as_mut(), cx) {
                    std::task::Poll::Ready(answer) => {
                        panic!("fixture: the close answered before its caller left: {answer:?}")
                    }
                    std::task::Poll::Pending => {
                        if fx.host.teardown_running(std::slice::from_ref(&key)) {
                            std::task::Poll::Ready(())
                        } else {
                            std::task::Poll::Pending
                        }
                    }
                }),
            )
            .await
            .expect("fixture: the close never dispatched its held teardown");
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    match fx.entered.try_recv() {
                        Ok(()) => break,
                        Err(mpsc::TryRecvError::Empty) => {
                            tokio::time::sleep(Duration::from_millis(1)).await;
                        }
                        Err(mpsc::TryRecvError::Disconnected) => {
                            panic!("fixture: the clear's entered channel disconnected")
                        }
                    }
                }
            })
            .await
            .expect("fixture: the close never reached its cell's clear");
            assert!(fx.host.teardown_running(std::slice::from_ref(&key)));
            assert!(fx.host.mounted_prefixes().expect("prefixes").is_empty());
            assert_eq!(fx.cell.clears.load(SeqCst), 0);
            assert_eq!(
                fx.host.canonical_root_status(&key),
                (WorkspaceStatus::Closing, None)
            );
            drop(close);
            assert_eq!(
                fx.host.canonical_root_status(&key),
                (WorkspaceStatus::Stopped, None)
            );
            assert!(fx.host.teardown_running(std::slice::from_ref(&key)));
            assert_eq!(fx.cell.clears.load(SeqCst), 0);
        }

        /// Wait until the feed is notified while `row` reads `want`. Each
        /// look registers for the next notification first, so once a look
        /// has read another status, a row that comes to read `want` with no
        /// notification is never seen.
        async fn feed_reads(
            host: Arc<WorkspaceHost>,
            row: chan_workspace::KnownWorkspace,
            want: (WorkspaceStatus, Option<String>),
        ) {
            let notify = host.library_change_notify();
            loop {
                let changed = notify.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if host.registered_workspace_status(&row) == want {
                    return;
                }
                changed.await;
            }
        }

        /// A close by prefix whose cell clear does not return answers still
        /// releasing at its bound, with its prefix out of the map and the
        /// clear still running.
        #[tokio::test]
        async fn a_close_by_prefix_whose_teardown_is_held_answers_still_releasing_at_its_bound() {
            let fx = fixture();
            let answer = tokio::time::timeout(BOUND, fx.host.close_workspace("/held", false)).await;
            let unmounted = fx.host.mounted_prefixes().expect("prefixes").is_empty();
            let clears = fx.cell.clears.load(SeqCst);
            drop(fx.release);

            assert!(
                refused(&answer),
                "a close by prefix whose teardown is held answered {answer:?} at its bound"
            );
            assert!(unmounted, "the close left its prefix mounted");
            assert_eq!(
                clears, 0,
                "fixture: the held clear returned before its release"
            );
        }

        /// The same by root: the off is recorded, the row reads the retry
        /// words by the root the registry stores, and the feed is told so.
        #[tokio::test]
        async fn a_close_by_root_whose_teardown_is_held_records_its_off_and_reads_still_releasing()
        {
            let fx = fixture();
            let fed = tokio::spawn(feed_reads(
                Arc::clone(&fx.host),
                fx.row.clone(),
                still_releasing(),
            ));
            let answer = tokio::time::timeout(
                BOUND,
                fx.host.close_workspace_for_root(&fx.row.root_path, false),
            )
            .await;
            let unmounted = fx.host.mounted_prefixes().expect("prefixes").is_empty();
            let status = fx.host.registered_workspace_status(&fx.row);
            let on = fx.overlay.on_paths();
            let fed = if refused(&answer) {
                tokio::time::timeout(Duration::from_secs(3), fed)
                    .await
                    .is_ok()
            } else {
                fed.abort();
                false
            };
            drop(fx.release);

            assert!(
                refused(&answer),
                "a close by root whose teardown is held answered {answer:?} at its bound"
            );
            assert!(unmounted, "the close left its workspace mounted");
            assert!(
                on.is_empty() && !fx.overlay.entries().is_empty(),
                "the close did not record its off: {:?}",
                fx.overlay.entries()
            );
            assert_eq!(
                status,
                still_releasing(),
                "the row of a close still held at its bound"
            );
            assert!(
                fed,
                "the feed was not told that the row reads still releasing"
            );
        }

        /// An off of a root whose teardown still runs, its close gone,
        /// answers still releasing and writes the words where the row read
        /// stopped; the off after it answers the same over the same row.
        /// Once the teardown returns the row clears, the feed is told, and
        /// the next off finds nothing mounted.
        #[tokio::test]
        async fn an_off_beside_a_teardown_that_still_runs_answers_still_releasing_until_it_returns()
        {
            let fx = fixture();
            let root = fx.row.root_path.clone();
            close_and_leave(&fx).await;
            let left = fx.host.registered_workspace_status(&fx.row);
            let first =
                tokio::time::timeout(BOUND, fx.host.close_workspace_for_root(&root, false)).await;
            let after_first = fx.host.registered_workspace_status(&fx.row);
            let second =
                tokio::time::timeout(BOUND, fx.host.close_workspace_for_root(&root, false)).await;
            let after_second = fx.host.registered_workspace_status(&fx.row);
            let clears = fx.cell.clears.load(SeqCst);
            let fed = tokio::spawn(feed_reads(
                Arc::clone(&fx.host),
                fx.row.clone(),
                (WorkspaceStatus::Stopped, None),
            ));
            drop(fx.release);
            let fed = tokio::time::timeout(Duration::from_secs(10), fed).await;
            let last = fx.host.close_workspace_for_root(&root, false).await;

            assert_eq!(
                left,
                (WorkspaceStatus::Stopped, None),
                "fixture: the row of a close whose caller left"
            );
            assert!(
                refused(&first),
                "an off beside a teardown that still runs answered {first:?}"
            );
            assert_eq!(
                after_first,
                still_releasing(),
                "the row after an off beside a teardown that still runs"
            );
            assert!(refused(&second), "the off after it answered {second:?}");
            assert_eq!(
                after_second,
                still_releasing(),
                "the row after the second off beside a teardown that still runs"
            );
            assert_eq!(
                clears, 0,
                "fixture: the held clear returned before its release"
            );
            assert!(
                fed.is_ok(),
                "the row did not clear, or the feed was not told, once the teardown returned"
            );
            assert!(
                matches!(last, Ok(WorkspaceLifecycleOutcome::NotFound)),
                "an off after the teardown returned answered {last:?}"
            );
        }

        /// A removal of a root whose teardown still runs answers still
        /// releasing and removes nothing: the registry row, the overlay rows
        /// and the window records are as the close left them.
        #[tokio::test]
        async fn a_removal_beside_a_teardown_that_still_runs_answers_still_releasing_and_removes_nothing(
        ) {
            let fx = fixture();
            let root = fx.row.root_path.clone();
            fx.windows.create(
                WindowKind::Workspace,
                Some(root.to_string_lossy().into_owned()),
            );
            close_and_leave(&fx).await;
            let rows_left = fx.overlay.entries();
            let answer =
                tokio::time::timeout(BOUND, fx.host.remove_workspace_for_root(&root, false)).await;
            let registered = fx
                .host
                .library()
                .list_workspaces()
                .iter()
                .any(|row| row.root_path == root);
            let windows = fx.windows.snapshot().len();
            let rows = fx.overlay.entries();
            let status = fx.host.registered_workspace_status(&fx.row);
            drop(fx.release);

            assert!(
                refused(&answer),
                "a removal beside a teardown that still runs answered {answer:?}"
            );
            assert!(registered, "the refused removal unregistered the workspace");
            assert_eq!(
                windows, 1,
                "the refused removal purged the workspace's window records"
            );
            assert_eq!(
                rows, rows_left,
                "the refused removal changed the overlay rows the close left"
            );
            assert!(
                !rows.is_empty() && rows.iter().all(|row| !row.desired_on),
                "fixture: the close did not record its off: {rows:?}"
            );
            assert_eq!(
                status,
                still_releasing(),
                "the row after a removal beside a teardown that still runs"
            );
        }

        /// An open of a root whose teardown still runs answers still
        /// releasing at its release budget and mounts nothing.
        #[tokio::test]
        async fn an_open_beside_a_teardown_that_still_runs_answers_still_releasing_at_its_budget() {
            let fx = fixture();
            close_and_leave(&fx).await;
            let answer = tokio::time::timeout(
                BOUND,
                fx.host
                    .open_or_get_registered_workspace(&fx.row.root_path, serve_config("/again")),
            )
            .await
            .map(|answer| answer.map(|_| "a mount"));
            let mounted = fx.host.mounted_prefixes().expect("prefixes");
            let status = fx.host.registered_workspace_status(&fx.row);
            drop(fx.release);

            assert!(
                refused(&answer),
                "an open beside a teardown that still runs answered {answer:?}"
            );
            assert!(
                mounted.is_empty(),
                "an open beside a teardown that still runs mounted {mounted:?}"
            );
            assert_eq!(
                status,
                still_releasing(),
                "the row after an open beside a teardown that still runs"
            );
        }

        /// A teardown that returns tells the feed and leaves a row written
        /// under its key since its close left: a mount in flight, or a root
        /// a health check found unavailable.
        #[tokio::test]
        async fn a_teardown_that_returns_tells_the_feed_and_leaves_a_row_written_since() {
            for written in [
                MountState::Starting,
                MountState::Unavailable("gone".to_string()),
            ] {
                let fx = fixture();
                close_and_leave(&fx).await;
                fx.host
                    .mount_state
                    .lock()
                    .unwrap()
                    .insert(canonical_key(&fx.row.root_path), written);
                let before = fx.host.registered_workspace_status(&fx.row);
                let notify = fx.host.library_change_notify();
                let returned = notify.notified();
                tokio::pin!(returned);
                returned.as_mut().enable();
                drop(fx.release);
                let told = tokio::time::timeout(Duration::from_secs(3), returned).await;
                let after = fx.host.registered_workspace_status(&fx.row);

                assert!(
                    told.is_ok(),
                    "a teardown's return did not tell the feed beside a row reading {before:?}"
                );
                assert_ne!(
                    before,
                    (WorkspaceStatus::Stopped, None),
                    "fixture: the row written since reads stopped"
                );
                assert_eq!(
                    after, before,
                    "a teardown's return changed a row written since its close left"
                );
            }
        }

        /// A close whose cell clears at once and whose workspace another
        /// owner still holds answers still releasing at its bound. Once that
        /// owner lets go the row clears and the next off finds nothing
        /// mounted.
        #[tokio::test]
        async fn a_close_whose_workspace_another_owner_keeps_answers_still_releasing_until_it_lets_go(
        ) {
            let cfg = tempfile::tempdir().expect("config dir");
            let root = tempfile::tempdir().expect("workspace");
            let library = Library::open_at(cfg.path().join("config.toml")).expect("library");
            let row = library.register_workspace(root.path()).expect("register");
            let host = WorkspaceHost::new(library, fake_builder());
            host.test_set_shutdown_release_budget(BUDGET);
            let host = Arc::new(host);
            host.open_registered_workspace(&row.root_path, serve_config("/kept"))
                .await
                .expect("mount");
            let kept = host
                .live_workspace(&row.root_path)
                .expect("the mounted workspace");
            let answer =
                tokio::time::timeout(BOUND, host.close_workspace_for_root(&row.root_path, false))
                    .await;
            let status = host.registered_workspace_status(&row);
            let fed = tokio::spawn(feed_reads(
                Arc::clone(&host),
                row.clone(),
                (WorkspaceStatus::Stopped, None),
            ));
            drop(kept);
            let fed = tokio::time::timeout(Duration::from_secs(10), fed).await;
            let last = host.close_workspace_for_root(&row.root_path, false).await;

            assert!(
                refused(&answer),
                "a close whose workspace another owner keeps answered {answer:?} at its bound"
            );
            assert_eq!(
                status,
                still_releasing(),
                "the row of a close whose workspace another owner keeps"
            );
            assert!(
                fed.is_ok(),
                "the row did not clear once the workspace was let go"
            );
            assert!(
                matches!(last, Ok(WorkspaceLifecycleOutcome::NotFound)),
                "an off after the workspace was let go answered {last:?}"
            );
        }

        /// A registered workspace mounted at `/kept`, with the clone of it
        /// that keeps it past its close, on a host whose teardown hop uses
        /// the production late-release poll and whose opens wait a minute.
        async fn kept_workspace() -> (
            Arc<WorkspaceHost>,
            chan_workspace::KnownWorkspace,
            Arc<Workspace>,
            [tempfile::TempDir; 2],
        ) {
            let cfg = tempfile::tempdir().expect("config dir");
            let root = tempfile::tempdir().expect("workspace");
            let library = Library::open_at(cfg.path().join("config.toml")).expect("library");
            let row = library.register_workspace(root.path()).expect("register");
            let mut host = WorkspaceHost::new(library, fake_builder());
            host.test_set_shutdown_release_budget(KEPT_BUDGET);
            host.open_release_budget = Duration::from_secs(60);
            let host = Arc::new(host);
            host.open_registered_workspace(&row.root_path, serve_config("/kept"))
                .await
                .expect("mount");
            let kept = host
                .live_workspace(&row.root_path)
                .expect("the mounted workspace");
            (host, row, kept, [cfg, root])
        }

        /// An open beside a teardown whose workspace is let go waits for the
        /// teardown to return and then mounts, so no teardown of the root
        /// runs beside the mount that follows it.
        ///
        /// Hold the hop before its next look, then require the open to reach
        /// the teardown wait before that look is released.
        #[tokio::test]
        async fn an_open_beside_a_teardown_that_ends_mounts_once_it_has_returned() {
            let (host, row, kept, _dirs) = kept_workspace().await;
            let (looked_tx, looked_rx) = tokio::sync::oneshot::channel();
            let (continue_tx, continue_rx) = std::sync::mpsc::channel();
            *host.late_release_probe.lock().unwrap() = Some(Box::new(move || {
                let _ = looked_tx.send(());
                let _ = continue_rx.recv();
            }));
            let answer =
                tokio::time::timeout(BOUND, host.close_workspace_for_root(&row.root_path, false))
                    .await;
            assert!(
                refused(&answer),
                "fixture: the close answered {answer:?} at its bound"
            );
            tokio::time::timeout(Duration::from_secs(10), looked_rx)
                .await
                .expect("the late hop did not reach its held look")
                .expect("the late hop did not signal its look");
            let (waiting_tx, waiting_rx) = tokio::sync::oneshot::channel();
            *host.teardown_wait_probe.lock().unwrap() = Some(Box::new(move || {
                let _ = waiting_tx.send(());
            }));
            let opening = Arc::clone(&host);
            let root = row.root_path.clone();
            let mut open = tokio::spawn(async move {
                opening
                    .open_or_get_registered_workspace(&root, serve_config("/again"))
                    .await
                    .map(|_| "a mount")
            });
            drop(kept);
            let waited = tokio::time::timeout(Duration::from_secs(30), async {
                tokio::select! {
                    wait = waiting_rx => wait.is_ok(),
                    opened = &mut open => {
                        assert!(opened.expect("the open's task").is_ok(), "the open failed early");
                        false
                    }
                }
            })
            .await;
            let _ = continue_tx.send(());
            assert!(
                matches!(waited, Ok(true)),
                "the open did not wait for the teardown's held look: {waited:?}"
            );
            let opened = tokio::time::timeout(Duration::from_secs(30), open)
                .await
                .expect("the open did not answer once the workspace was let go")
                .expect("the open's task");
            let running = host.teardown_running(&[canonical_key(&row.root_path)]);
            let status = host.registered_workspace_status(&row);

            assert!(
                opened.is_ok(),
                "an open beside a teardown that ends answered {opened:?}"
            );
            assert!(
                !running,
                "a teardown of the root still runs beside the mount that followed it"
            );
            assert_eq!(
                status,
                (WorkspaceStatus::Running, None),
                "the row of the mount that followed a teardown"
            );
            let last = host.close_workspace_for_root(&row.root_path, false).await;
            assert!(
                matches!(last, Ok(WorkspaceLifecycleOutcome::Completed)),
                "a close of the mount that followed a teardown answered {last:?}"
            );
        }

        /// A teardown's hop ends once its workspace is let go and another
        /// process holds the writer lock: the lock's record names that
        /// process, so it is not this teardown's to wait for, and the row
        /// reads locked.
        #[cfg(unix)]
        #[tokio::test]
        async fn a_teardown_returns_beside_another_processs_lock_once_its_workspace_is_let_go() {
            let (host, row, kept, _dirs) = kept_workspace().await;
            let (looked_tx, looked_rx) = tokio::sync::oneshot::channel();
            let (continue_tx, continue_rx) = std::sync::mpsc::channel();
            *host.late_release_probe.lock().unwrap() = Some(Box::new(move || {
                let _ = looked_tx.send(());
                let _ = continue_rx.recv();
            }));
            let answer =
                tokio::time::timeout(BOUND, host.close_workspace_for_root(&row.root_path, false))
                    .await;
            assert!(
                refused(&answer),
                "fixture: the close answered {answer:?} at its bound"
            );
            tokio::time::timeout(Duration::from_secs(10), looked_rx)
                .await
                .expect("the late hop did not reach its held look")
                .expect("the late hop did not signal its look");
            drop(kept);
            let _foreign = hold_foreign_lock(host.library(), &row.root_path);
            let _ = continue_tx.send(());
            let keys = [canonical_key(&row.root_path)];
            let returned = tokio::time::timeout(Duration::from_secs(10), async {
                while host.teardown_running(&keys) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;

            assert!(
                returned.is_ok(),
                "a teardown waited on a writer lock that another process holds"
            );
            assert_eq!(
                host.registered_workspace_status(&row),
                (WorkspaceStatus::Locked, None),
                "the row of a root another process took once its teardown returned"
            );
        }

        /// A teardown's hop ends once its workspace is let go and the writer
        /// lock's directory is gone, where no lock is held.
        #[cfg(unix)]
        #[tokio::test]
        async fn a_teardown_returns_once_its_workspace_is_let_go_and_its_lock_directory_is_gone() {
            let (host, row, kept, _dirs) = kept_workspace().await;
            let answer =
                tokio::time::timeout(BOUND, host.close_workspace_for_root(&row.root_path, false))
                    .await;
            assert!(
                refused(&answer),
                "fixture: the close answered {answer:?} at its bound"
            );
            let lock_dir = host
                .library()
                .workspace_paths_for(&row.root_path)
                .expect("the workspace's paths")
                .lock;
            std::fs::remove_dir_all(&lock_dir).expect("remove the lock directory");
            drop(kept);
            let keys = [canonical_key(&row.root_path)];
            let returned = tokio::time::timeout(Duration::from_secs(10), async {
                while host.teardown_running(&keys) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;
            // A hop that still waits ends once the lock's file can be opened
            // again. The wait for it comes before the assertion: a failed
            // assertion's unwind removes this test's directories, and a hop
            // that never saw the lock's directory again would hold its
            // runtime's drop for good.
            std::fs::create_dir_all(&lock_dir).expect("restore the lock directory");
            let ended = tokio::time::timeout(Duration::from_secs(10), async {
                while host.teardown_running(&keys) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;

            assert!(
                returned.is_ok(),
                "a teardown waited on a writer lock whose directory is gone"
            );
            assert!(
                ended.is_ok(),
                "fixture: the teardown did not return once its lock directory was restored"
            );
        }

        /// A teardown keeps its permit and its row for as long as its
        /// workspace is kept, past several of its hop's looks, and returns
        /// once the workspace is let go.
        #[tokio::test]
        async fn a_teardown_keeps_its_permit_and_its_row_while_its_workspace_is_kept() {
            let (host, row, kept, _dirs) = kept_workspace().await;
            let answer =
                tokio::time::timeout(BOUND, host.close_workspace_for_root(&row.root_path, false))
                    .await;
            assert!(
                refused(&answer),
                "fixture: the close answered {answer:?} at its bound"
            );
            let keys = [canonical_key(&row.root_path)];
            // The hop looks every 250 ms: at least two looks have passed.
            tokio::time::sleep(Duration::from_millis(1200)).await;
            let running = host.teardown_running(&keys);
            let status = host.registered_workspace_status(&row);
            drop(kept);
            let returned = tokio::time::timeout(Duration::from_secs(10), async {
                while host.teardown_running(&keys) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;

            assert!(
                running,
                "a teardown returned while its workspace was still kept"
            );
            assert_eq!(
                status,
                still_releasing(),
                "the row of a teardown whose workspace is still kept"
            );
            assert!(
                returned.is_ok(),
                "the teardown did not return once its workspace was let go"
            );
        }

        /// A close of a runtime mounted beside an earlier teardown of its
        /// root that still runs takes no permit of its own and answers from
        /// its own hop; the earlier teardown keeps its permit.
        #[tokio::test]
        async fn a_close_beside_an_earlier_teardown_of_its_root_answers_from_its_own_hop() {
            let fx = fixture();
            close_and_leave(&fx).await;
            let key = canonical_key(&fx.row.root_path);
            let later = Arc::new(HeldClearCell {
                release: std::sync::Mutex::new(None),
                entered: mpsc::channel().0,
                clears: Default::default(),
            });
            fx.host.workspaces.write().unwrap().insert(
                "/later".into(),
                HostedWorkspaceRuntime {
                    clear_started: false,
                    mount_identity: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    holds_workspace: true,
                    workspace_metadata_key: None,
                    root: fx.row.root_path.clone(),
                    canonical_root: key.clone(),
                    handle: ServeHandle {
                        addr: ([127, 0, 0, 1], 0).into(),
                        prefix: "/later".into(),
                        token: None,
                    },
                    artifacts: fake_artifacts(Router::new(), later.clone()),
                },
            );
            let answer =
                tokio::time::timeout(BOUND, fx.host.close_workspace("/later", false)).await;
            let running = fx.host.teardown_running(std::slice::from_ref(&key));
            let earlier_clears = fx.cell.clears.load(SeqCst);
            drop(fx.release);

            assert!(
                matches!(answer, Ok(Ok(WorkspaceLifecycleOutcome::Completed))),
                "a close beside an earlier teardown of its root answered {answer:?}"
            );
            assert_eq!(
                later.clears.load(SeqCst),
                1,
                "the later runtime's cell was not cleared once"
            );
            assert!(
                running,
                "the earlier teardown's permit went with the later close"
            );
            assert_eq!(
                earlier_clears, 0,
                "fixture: the held clear returned before its release"
            );
        }

        #[tokio::test]
        async fn a_close_answered_through_an_earlier_permit_clears_its_free_key() {
            let fx = fixture();
            close_and_leave(&fx).await;
            let held_key = canonical_key(&fx.row.root_path);
            let other = tempfile::tempdir().expect("other canonical root");
            let free_key = canonical_key(other.path());
            assert_ne!(held_key, free_key, "fixture: the keys coincide");
            let (release, held) = mpsc::channel();
            let (entered_tx, entered) = mpsc::channel();
            let later = Arc::new(HeldClearCell {
                release: std::sync::Mutex::new(Some(held)),
                entered: entered_tx,
                clears: Default::default(),
            });
            fx.host.workspaces.write().unwrap().insert(
                "/later".into(),
                HostedWorkspaceRuntime {
                    clear_started: false,
                    mount_identity: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    holds_workspace: true,
                    workspace_metadata_key: None,
                    root: fx.row.root_path.clone(),
                    canonical_root: free_key.clone(),
                    handle: ServeHandle {
                        addr: ([127, 0, 0, 1], 0).into(),
                        prefix: "/later".into(),
                        token: None,
                    },
                    artifacts: fake_artifacts(Router::new(), later.clone()),
                },
            );

            let answer =
                tokio::time::timeout(BOUND, fx.host.close_workspace("/later", false)).await;
            assert!(refused(&answer), "the later close answered {answer:?}");
            tokio::time::timeout(Duration::from_secs(5), async {
                while entered.try_recv().is_err() {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("the later teardown did not reach its held clear");
            assert_eq!(
                fx.host.canonical_root_status(&held_key),
                still_releasing(),
                "the earlier permit lost its retry row"
            );
            assert_eq!(
                fx.host.canonical_root_status(&free_key),
                (WorkspaceStatus::Stopped, None),
                "a close left its own closing mark under a key it did not answer under"
            );

            drop(release);
            drop(fx.release);
            tokio::time::timeout(Duration::from_secs(10), async {
                while later.clears.load(SeqCst) == 0
                    || fx.cell.clears.load(SeqCst) == 0
                    || fx.host.teardown_running(std::slice::from_ref(&held_key))
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the held teardowns did not finish");
        }

        /// An off by root beside a close by prefix that still awaits its
        /// teardown is not answered from that teardown's permit: the row
        /// reads closing, and the off goes on as for a root nothing holds.
        #[tokio::test]
        async fn an_off_beside_a_close_that_still_awaits_its_teardown_is_not_refused() {
            let cfg = tempfile::tempdir().expect("config dir");
            let root = tempfile::tempdir().expect("workspace");
            let library = Library::open_at(cfg.path().join("config.toml")).expect("library");
            let row = library.register_workspace(root.path()).expect("register");
            let host = Arc::new(WorkspaceHost::new(library, fake_builder()));
            let (release, held) = mpsc::channel::<()>();
            let (entered_tx, entered) = mpsc::channel();
            let cell = Arc::new(HeldClearCell {
                release: std::sync::Mutex::new(Some(held)),
                entered: entered_tx,
                clears: Default::default(),
            });
            host.workspaces.write().unwrap().insert(
                "/held".into(),
                HostedWorkspaceRuntime {
                    clear_started: false,
                    mount_identity: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    holds_workspace: true,
                    workspace_metadata_key: None,
                    root: row.root_path.clone(),
                    canonical_root: canonical_key(&row.root_path),
                    handle: ServeHandle {
                        addr: ([127, 0, 0, 1], 0).into(),
                        prefix: "/held".into(),
                        token: None,
                    },
                    artifacts: fake_artifacts(Router::new(), cell),
                },
            );
            let closing = Arc::clone(&host);
            let close = tokio::spawn(async move { closing.close_workspace("/held", false).await });
            tokio::time::timeout(Duration::from_secs(10), async {
                while entered.try_recv().is_err() {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("fixture: the close never reached its cell's clear");
            let status = host.registered_workspace_status(&row);
            let off =
                tokio::time::timeout(BOUND, host.close_workspace_for_root(&row.root_path, false))
                    .await;
            drop(release);
            let closed = tokio::time::timeout(Duration::from_secs(10), close)
                .await
                .expect("the close did not answer once its clear returned")
                .expect("the close's task");

            assert_eq!(
                status,
                (WorkspaceStatus::Closing, None),
                "fixture: the row of a close that awaits its teardown"
            );
            assert!(
                matches!(off, Ok(Ok(WorkspaceLifecycleOutcome::NotFound))),
                "an off beside a close that still awaits its teardown answered {off:?}"
            );
            assert!(
                matches!(closed, Ok(WorkspaceLifecycleOutcome::Completed)),
                "the close answered {closed:?} once its clear returned"
            );
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn a_close_by_prefix_marks_and_detaches_under_one_map_guard() {
            let fx = relinked_fixture();
            let stored = fx.row.root_path.clone();
            let canonical = canonical_key(&stored);
            assert_ne!(stored, canonical, "fixture: the root did not relink");
            let probe_host = Arc::clone(&fx.host);
            let probe_keys = [stored.clone(), canonical.clone()];
            let (probe_tx, probe_rx) = tokio::sync::oneshot::channel();
            *fx.host.close_mark_detach_probe.lock().unwrap() = Some(Box::new(move || {
                let map_guard_held = probe_host.workspaces.try_read().is_err();
                let states = probe_host.mount_state.lock().unwrap();
                let both_marked = probe_keys
                    .iter()
                    .all(|key| matches!(states.get(key), Some(MountState::Closing)));
                let _ = probe_tx.send((map_guard_held, both_marked));
            }));

            let host = Arc::clone(&fx.host);
            let closing = tokio::spawn(async move { host.close_workspace("/held", false).await });
            let probe = tokio::time::timeout(BOUND, probe_rx)
                .await
                .expect("the close did not reach the mark and detach probe")
                .expect("the mark and detach probe did not answer");
            assert_eq!(probe, (true, true), "close mark and detach atomic");
            let entered = fx.entered;
            tokio::time::timeout(
                Duration::from_secs(10),
                tokio::task::spawn_blocking(move || entered.recv()),
            )
            .await
            .expect("the close did not enter its held teardown")
            .expect("the teardown wait task ended")
            .expect("the teardown did not signal entry");

            assert!(
                fx.host.mounted_prefixes().expect("prefixes").is_empty(),
                "the close kept its prefix in the routing map"
            );
            let second = tokio::time::timeout(BOUND, fx.host.close_workspace("/held", false)).await;
            assert!(
                matches!(second, Ok(Ok(WorkspaceLifecycleOutcome::NotFound))),
                "a second close of the detached prefix answered {second:?}"
            );
            {
                let states = fx.host.mount_state.lock().unwrap();
                assert!(
                    [&stored, &canonical]
                        .into_iter()
                        .all(|key| matches!(states.get(key), Some(MountState::Closing))),
                    "the second close changed either closing mark"
                );
            }
            drop(fx.release);
            let answer = tokio::time::timeout(Duration::from_secs(10), closing)
                .await
                .expect("the close did not answer after release")
                .expect("the close task ended")
                .expect("the close failed");
            assert!(answer.completed(), "the close did not complete");
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn a_close_by_prefix_preserves_a_late_unavailable_row() {
            for caller_leaves in [false, true] {
                let fx = relinked_fixture();
                let stored = fx.row.root_path.clone();
                let canonical = canonical_key(&stored);
                assert_ne!(stored, canonical, "fixture: the root did not relink");
                let host = Arc::clone(&fx.host);
                let closing =
                    tokio::spawn(async move { host.close_workspace("/held", false).await });
                let entered = fx.entered;
                tokio::time::timeout(
                    Duration::from_secs(10),
                    tokio::task::spawn_blocking(move || entered.recv()),
                )
                .await
                .expect("the close did not enter its held teardown")
                .expect("the teardown wait task ended")
                .expect("the teardown did not signal entry");
                fx.host.mount_state.lock().unwrap().insert(
                    stored.clone(),
                    MountState::Unavailable("late health check".to_string()),
                );
                let mut release = Some(fx.release);

                if caller_leaves {
                    closing.abort();
                    assert!(
                        closing.await.unwrap_err().is_cancelled(),
                        "the close answered before its caller left"
                    );
                } else {
                    drop(release.take());
                    let answer = tokio::time::timeout(Duration::from_secs(10), closing)
                        .await
                        .expect("the close did not answer after release")
                        .expect("the close task ended")
                        .expect("the close failed");
                    assert!(answer.completed(), "the close did not complete");
                }
                {
                    let states = fx.host.mount_state.lock().unwrap();
                    assert!(
                        matches!(states.get(&stored), Some(MountState::Unavailable(reason)) if reason == "late health check"),
                        "close preserved late unavailable: caller_leaves={caller_leaves}"
                    );
                    assert!(
                        !matches!(states.get(&canonical), Some(MountState::Closing)),
                        "the close left its other closing mark"
                    );
                }
                drop(release);
                if caller_leaves {
                    let keys = [stored.clone(), canonical];
                    tokio::time::timeout(Duration::from_secs(10), async {
                        while fx.host.teardown_running(&keys) {
                            tokio::task::yield_now().await;
                        }
                    })
                    .await
                    .expect("the abandoned teardown did not finish after release");
                    assert!(
                        matches!(
                            fx.host.mount_state.lock().unwrap().get(&stored),
                            Some(MountState::Unavailable(reason)) if reason == "late health check"
                        ),
                        "close preserved late unavailable after its teardown returned"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn host_wide_shutdown_drains_all_tenant_kinds_concurrently_and_preserves_overlay() {
        let cfg = tempfile::tempdir().expect("config dir");
        let root = tempfile::tempdir().expect("workspace");
        let canonical_root = canonical_key(root.path());
        let key = canonical_root.to_string_lossy().into_owned();
        let library = Library::open_at(cfg.path().join("config.toml")).expect("library");
        let host = WorkspaceHost::new(library, fake_builder());
        let overlay = Arc::new(WorkspaceOverlay::open(cfg.path().join("workspaces.json")));
        overlay.set(&key, true);
        host.install_workspace_overlay(Arc::clone(&overlay));

        let completed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (entered_tx, mut entered_rx) = tokio::sync::mpsc::unbounded_channel();
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let prefixes = ["/workspace", "/terminal", "/control-0"];
        {
            let mut workspaces = host.workspaces.write().expect("host map");
            for prefix in prefixes {
                workspaces.insert(
                    prefix.to_string(),
                    HostedWorkspaceRuntime {
                        clear_started: false,
                        mount_identity: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                        holds_workspace: prefix == "/workspace",
                        workspace_metadata_key: None,
                        root: root.path().to_path_buf(),
                        canonical_root: canonical_root.clone(),
                        handle: ServeHandle {
                            addr: ([127, 0, 0, 1], 0).into(),
                            prefix: prefix.to_string(),
                            token: None,
                        },
                        artifacts: fake_artifacts_with_gated_shutdown(
                            entered_tx.clone(),
                            Arc::clone(&release),
                            Arc::clone(&completed),
                        ),
                    },
                );
            }
        }
        drop(entered_tx);
        let mut shutdown = Box::pin(host.shutdown_all());
        for _ in prefixes {
            tokio::select! {
                biased;
                entered = entered_rx.recv() => entered.expect("tenant shutdown started"),
                result = shutdown.as_mut() => panic!("host shutdown serialized tenants: {result:?}"),
            }
        }
        release.add_permits(prefixes.len());
        shutdown.await.expect("host-wide shutdown");

        assert_eq!(
            completed.load(std::sync::atomic::Ordering::SeqCst),
            prefixes.len()
        );
        assert!(host.mounted_prefixes().expect("prefixes").is_empty());
        assert_eq!(overlay.on_paths(), vec![key]);
    }

    #[tokio::test]
    async fn close_for_root_records_off_in_the_overlay() {
        // The default close is genuine user intent (`chan close`, the launcher
        // off-toggle, the control-socket close): it records the workspace off so a
        // devserver restart does not bring it back up.
        let cfg = tempfile::tempdir().expect("config dir");
        let root = tempfile::tempdir().expect("workspace");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        let key = lib
            .register_workspace(root.path())
            .expect("register")
            .root_path
            .to_string_lossy()
            .into_owned();
        let host = Arc::new(WorkspaceHost::new(lib, fake_builder()));

        let overlay = Arc::new(WorkspaceOverlay::open(cfg.path().join("workspaces.json")));
        overlay.set(&key, true);
        host.install_workspace_overlay(Arc::clone(&overlay));

        host.open_registered_workspace(root.path(), serve_config("/ws"))
            .await
            .expect("open");

        assert!(host
            .close_workspace_for_root(root.path(), false)
            .await
            .expect("close by root")
            .completed());

        // No longer on, and the row persists as an explicit off (remembered-off),
        // not merely absent.
        assert!(overlay.on_paths().is_empty());
        assert!(overlay
            .entries()
            .iter()
            .any(|row| row.path == key && !row.desired_on));
    }

    #[tokio::test]
    async fn live_workspace_returns_the_mounted_runtime_handle() {
        let cfg = tempfile::tempdir().expect("config dir");
        let root = tempfile::tempdir().expect("workspace");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        lib.register_workspace(root.path()).expect("register");
        let host = Arc::new(WorkspaceHost::new(lib.clone(), fake_builder()));
        host.open_registered_workspace(root.path(), serve_config("/workspace"))
            .await
            .expect("open");

        // The live handle must be the SAME Arc the runtime holds, so a
        // feature toggle off it reaches the flock-holding workspace rather
        // than tripping WorkspaceAlreadyOpen on a re-open.
        let live = host
            .live_workspace(root.path())
            .expect("live workspace present");
        // The crate's normalized canonical form, not std's Windows verbatim.
        let canonical = chan_workspace::paths::canonicalize_normalized(root.path());
        assert_eq!(live.root(), canonical.as_path());

        // A path that no runtime mounts reads as not live.
        let other = tempfile::tempdir().expect("other dir");
        assert!(host.live_workspace(other.path()).is_none());

        // After close, the handle is no longer live. A close beside a handle
        // its caller still holds answers that the workspace is still
        // releasing, so the handle goes first.
        drop(live);
        assert!(host
            .close_workspace("/workspace", false)
            .await
            .expect("close")
            .completed());
        assert!(host.live_workspace(root.path()).is_none());
    }

    /// A workspace answers by the root its registry row stores, and the
    /// shared terminal tenant, which goes by the home directory, answers for
    /// no workspace registered there, as `is_root_mounted` answers.
    #[tokio::test]
    async fn only_a_workspace_tenant_mounts_a_workspace_by_key() {
        let cfg = tempfile::tempdir().expect("config dir");
        let root = tempfile::tempdir().expect("workspace");
        let home = dirs::home_dir().expect("a home directory");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        lib.register_workspace(root.path()).expect("register");
        lib.register_workspace(&home)
            .expect("register the home directory");
        let stored = |dir: &Path| {
            lib.list_workspaces()
                .into_iter()
                .map(|row| row.root_path)
                .find(|stored| stored.file_name() == dir.file_name())
                .expect("the row")
        };
        let (root_key, home_key) = (stored(root.path()), stored(&home));
        let host = Arc::new(WorkspaceHost::new(lib.clone(), fake_builder()));
        host.open_terminal_session(serve_config("/terminal"), None, None)
            .await
            .expect("the shared terminal tenant");
        assert!(!host.is_workspace_mounted_by_key(&root_key));

        host.open_registered_workspace(root.path(), serve_config("/workspace"))
            .await
            .expect("open");
        assert!(host.is_workspace_mounted_by_key(&root_key));
        assert!(
            !host.is_root_mounted(&home),
            "fixture: the terminal tenant reads as the home workspace mounted"
        );
        assert!(
            !host.is_workspace_mounted_by_key(&home_key),
            "the terminal tenant reads as the home workspace mounted"
        );
    }

    /// A workspace runtime reads mounted by the keys the host stores for it
    /// whatever its cell answers: a cell that a storage reset or a metadata
    /// import holds, or one a failed reopen left empty, answers no
    /// workspace, and the runtime still serves its prefix.
    #[tokio::test]
    async fn a_workspace_runtime_whose_cell_answers_none_reads_mounted_by_its_stored_keys() {
        let cfg = tempfile::tempdir().expect("config dir");
        let library = Library::open_at(cfg.path().join("config.toml")).expect("library");
        let host = WorkspaceHost::new(library, fake_builder());
        let stored = PathBuf::from("/roots/as-registered");
        let canonical = PathBuf::from("/roots/as-resolved");
        host.workspaces.write().unwrap().insert(
            "/workspace".into(),
            HostedWorkspaceRuntime {
                clear_started: false,
                mount_identity: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                holds_workspace: true,
                workspace_metadata_key: None,
                root: stored.clone(),
                canonical_root: canonical.clone(),
                handle: ServeHandle {
                    addr: ([127, 0, 0, 1], 0).into(),
                    prefix: "/workspace".into(),
                    token: None,
                },
                artifacts: fake_artifacts(
                    Router::new(),
                    Arc::new(FakeWorkspaceCell(std::sync::Mutex::new(None))),
                ),
            },
        );
        for key in [&stored, &canonical] {
            assert!(
                host.is_canonical_root_mounted(key),
                "fixture: no workspace runtime goes by {}",
                key.display()
            );
            assert!(
                host.is_workspace_mounted_by_key(key),
                "a workspace runtime whose cell answers none read not mounted by {}",
                key.display()
            );
        }
        assert!(
            !host.is_workspace_mounted_by_key(Path::new("/roots/another")),
            "a key no runtime goes by read mounted"
        );
    }

    mod home_workspace {
        use super::*;

        fn registered() -> (
            Arc<WorkspaceHost>,
            chan_workspace::KnownWorkspace,
            tempfile::TempDir,
        ) {
            let config = tempfile::tempdir().unwrap();
            let library = Library::open_at(config.path().join("config.toml")).unwrap();
            let row = library
                .register_workspace(&dirs::home_dir().unwrap())
                .unwrap();
            let host = Arc::new(WorkspaceHost::new(library, fake_builder()));
            host.install_window_registry(
                Arc::new(WindowRegistry::open(config.path().join("windows.json"))),
                "local".into(),
            );
            (host, row, config)
        }

        async fn with_terminal() -> (
            Arc<WorkspaceHost>,
            chan_workspace::KnownWorkspace,
            tempfile::TempDir,
        ) {
            let fixture = registered();
            fixture
                .0
                .open_terminal_session(serve_config("/terminal"), None, None)
                .await
                .unwrap();
            fixture
        }

        #[tokio::test]
        async fn open_or_get_returns_the_home_workspace() {
            let (host, row, _config) = with_terminal().await;
            let mounted = host
                .open_or_get_registered_workspace(&row.root_path, serve_config("/home"))
                .await
                .unwrap();
            assert_eq!(
                mounted.prefix, "/home",
                "a workspace lookup returned the terminal tenant"
            );
            let again = host
                .open_or_get_registered_workspace(&row.root_path, serve_config("/another"))
                .await
                .unwrap();
            assert_eq!(again.prefix, "/home");
            host.shutdown_all().await.unwrap();
        }

        #[tokio::test]
        async fn the_precheck_accepts_home_beside_a_terminal() {
            let (host, row, _config) = with_terminal().await;
            let mounted = host
                .open_registered_workspace(&row.root_path, serve_config("/home"))
                .await;
            assert!(
                mounted.is_ok(),
                "the terminal cwd refused a home workspace: {mounted:?}"
            );
            host.shutdown_all().await.unwrap();
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn publication_accepts_a_terminal_inserted_during_the_build() {
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                let (host, row, _config) = registered();
                let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
                let (release_tx, release_rx) = std::sync::mpsc::channel();
                *host.root_check_probe.lock().unwrap() = Some(RootCheckProbe {
                    entered: entered_tx,
                    release: release_rx,
                });
                let mounting = host.clone();
                let mount = tokio::spawn(async move {
                    mounting
                        .open_registered_workspace(&row.root_path, serve_config("/home"))
                        .await
                });
                entered_rx.await.unwrap();
                host.open_terminal_session(serve_config("/terminal"), None, None)
                    .await
                    .unwrap();
                release_tx.send(()).unwrap();
                let mounted = mount.await.unwrap();
                assert!(
                    mounted.is_ok(),
                    "the terminal cwd refused workspace publication: {mounted:?}"
                );
                assert_eq!(mounted.unwrap().prefix, "/home");
                host.shutdown_all().await.unwrap();
            })
            .await
            .unwrap();
        }

        #[tokio::test]
        async fn windows_resolve_to_the_home_workspace() {
            let (host, row, _config) = with_terminal().await;
            host.open_or_get_registered_workspace(&row.root_path, serve_config("/home"))
                .await
                .unwrap();
            // Distinct mount handles make both pieces of the window's address observable.
            for runtime in host.workspaces.write().unwrap().values_mut() {
                runtime.handle.token = Some(format!("token-{}", runtime.handle.prefix));
            }
            let window = host.window_registry().unwrap().create(
                WindowKind::Workspace,
                Some(row.root_path.to_string_lossy().into_owned()),
            );
            let records = host.assemble_window_records();
            let resolved = records
                .iter()
                .find(|record| record.window_id == window.window_id)
                .unwrap();
            assert_eq!(
                resolved.prefix, "/home",
                "the home window resolved to a terminal tenant"
            );
            assert_eq!(resolved.token, "token-/home");
            host.shutdown_all().await.unwrap();
        }

        #[tokio::test]
        async fn the_home_workspace_has_its_own_leader() {
            let (host, row, _config) = with_terminal().await;
            host.open_or_get_registered_workspace(&row.root_path, serve_config("/home"))
                .await
                .unwrap();
            let guards: Vec<_> = host
                .workspaces
                .read()
                .unwrap()
                .iter()
                .map(|(prefix, runtime)| {
                    runtime
                        .artifacts
                        .session_registry
                        .join(prefix, true, None)
                        .guard
                })
                .collect();
            assert_eq!(
                host.tenant_leader(WindowKind::Workspace, row.root_path.to_str())
                    .as_deref(),
                Some("/home"),
                "the home workspace borrowed the terminal leader"
            );
            assert_eq!(
                host.tenant_leader(WindowKind::Terminal, None).as_deref(),
                Some("/terminal")
            );
            drop(guards);
            host.shutdown_all().await.unwrap();
        }

        #[tokio::test]
        async fn an_off_home_window_is_hidden_but_preserved() {
            let (host, row, _config) = with_terminal().await;
            let registry = host.window_registry().unwrap();
            let window = registry.create(
                WindowKind::Workspace,
                Some(row.root_path.to_string_lossy().into_owned()),
            );
            let terminal = registry.create(WindowKind::Terminal, None);
            let records = host.assemble_window_records();
            assert!(
                !records
                    .iter()
                    .any(|record| record.window_id == window.window_id),
                "an off home window entered the live feed"
            );
            assert!(records
                .iter()
                .any(|record| record.window_id == terminal.window_id));
            assert!(registry
                .snapshot()
                .iter()
                .any(|record| record.window_id == window.window_id));
            host.shutdown_all().await.unwrap();
        }

        #[tokio::test]
        async fn health_does_not_degrade_an_unmounted_home() {
            let (host, row, _config) = with_terminal().await;
            let result = host.reconcile_root_health(
                &row.root_path,
                &row.root_path,
                Err(ChanError::Io("home health failure".into())),
            );
            assert!(result.is_err());
            assert!(
                !host
                    .mount_state
                    .lock()
                    .unwrap()
                    .contains_key(&row.root_path),
                "health published a state for an unmounted home"
            );
            assert_eq!(
                host.registered_workspace_status(&row),
                (WorkspaceStatus::Stopped, None)
            );
            host.shutdown_all().await.unwrap();
        }

        #[tokio::test]
        async fn queries_find_home_beside_shared_and_command_terminals() {
            let (host, row, _config) = with_terminal().await;
            for prefix in ["/command-1", "/command-2"] {
                host.open_terminal_session_with_command(
                    serve_config(prefix),
                    Some("echo ready".into()),
                    None,
                )
                .await
                .unwrap();
            }
            host.open_or_get_registered_workspace(&row.root_path, serve_config("/home"))
                .await
                .unwrap();
            assert!(
                host.is_root_mounted(&row.root_path),
                "the terminal tenants hid the live home workspace"
            );
            assert!(host.is_canonical_root_mounted(&row.root_path));
            assert!(host.is_workspace_mounted_by_key(&row.root_path));
            assert_eq!(
                host.live_workspace(&row.root_path).unwrap().root(),
                row.root_path
            );
            assert_eq!(
                host.mounted_root(&row.root_path),
                Some(row.root_path.clone())
            );
            assert_eq!(
                host.mounted_canonical_root(&row.root_path),
                Some(row.root_path.clone())
            );
            assert_eq!(
                host.mounted_prefix_for_root(&row.root_path).as_deref(),
                Some("/home")
            );
            host.shutdown_all().await.unwrap();
        }

        #[tokio::test]
        async fn an_unmounted_home_has_no_workspace_prefix() {
            let (host, row, _config) = with_terminal().await;
            assert_eq!(
                host.mounted_prefix_for_root(&row.root_path),
                None,
                "the terminal prefix answered for an unmounted home"
            );
            host.shutdown_all().await.unwrap();
        }

        #[tokio::test]
        async fn an_unmounted_home_reads_stopped() {
            let (host, row, _config) = with_terminal().await;
            assert_eq!(
                host.registered_workspace_status(&row),
                (WorkspaceStatus::Stopped, None),
                "the terminal tenant made the home row running"
            );
            assert_eq!(
                host.workspace_status(&row.root_path),
                (WorkspaceStatus::Stopped, None)
            );
            assert_eq!(
                host.canonical_root_status(&row.root_path),
                (WorkspaceStatus::Stopped, None)
            );
            assert!(!host.is_canonical_root_mounted(&row.root_path));
            assert_eq!(host.mounted_root(&row.root_path), None);
            assert_eq!(host.mounted_canonical_root(&row.root_path), None);
            host.shutdown_all().await.unwrap();
        }

        #[tokio::test]
        async fn an_unmounted_home_can_be_marked_starting() {
            let (host, row, _config) = with_terminal().await;
            host.mark_workspace_starting(&row.root_path);
            assert!(
                matches!(
                    host.mount_state.lock().unwrap().get(&row.root_path),
                    Some(MountState::Starting)
                ),
                "the terminal tenant suppressed the starting mark"
            );
            assert_eq!(
                host.registered_workspace_status(&row),
                (WorkspaceStatus::Starting, None)
            );
            host.shutdown_all().await.unwrap();
        }

        #[tokio::test]
        async fn closing_an_unmounted_home_keeps_the_terminal() {
            let (host, row, _config) = with_terminal().await;
            let closed = host
                .close_workspace_for_root(&row.root_path, false)
                .await
                .unwrap();
            assert!(
                closed.not_found(),
                "closing an unmounted home found a terminal tenant: {closed:?}"
            );
            assert_eq!(host.mounted_prefixes().unwrap(), ["/terminal"]);
            host.shutdown_all().await.unwrap();
        }

        #[tokio::test]
        async fn closing_a_terminal_preserves_the_home_lifecycle() {
            for cancel in [false, true] {
                let (host, row, _config) = with_terminal().await;
                host.open_registered_workspace(&row.root_path, serve_config("/home"))
                    .await
                    .unwrap();
                let reason = "home health failure";
                assert!(host
                    .reconcile_root_health(
                        &row.root_path,
                        &row.root_path,
                        Err(ChanError::RootUnavailable {
                            path: row.root_path.clone(),
                            reason: reason.into(),
                        }),
                    )
                    .is_err());
                let unavailable = (WorkspaceStatus::Unavailable, Some(reason.to_string()));
                assert_eq!(host.workspace_status(&row.root_path), unavailable);

                let (entered_tx, mut entered_rx) = tokio::sync::mpsc::unbounded_channel();
                let release = Arc::new(tokio::sync::Semaphore::new(0));
                let completed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                host.workspaces
                    .write()
                    .unwrap()
                    .get_mut("/terminal")
                    .unwrap()
                    .artifacts
                    .tasks = fake_artifacts_with_gated_shutdown(
                    entered_tx,
                    Arc::clone(&release),
                    Arc::clone(&completed),
                )
                .tasks;
                let mut close = Box::pin(host.close_workspace("/terminal", false));
                tokio::time::timeout(std::time::Duration::from_secs(3), async {
                    tokio::select! {
                        entered = entered_rx.recv() => entered.expect("terminal shutdown started"),
                        result = close.as_mut() => panic!("close finished before release: {result:?}"),
                    }
                })
                .await
                .expect("close enters terminal shutdown");
                let during = host.workspace_status(&row.root_path);
                if cancel {
                    drop(close);
                } else {
                    release.add_permits(1);
                    assert!(close.await.unwrap().completed());
                }
                let after = host.workspace_status(&row.root_path);
                assert_eq!(
                    (during, after),
                    (unavailable.clone(), unavailable),
                    "terminal close changed the home lifecycle (cancel={cancel})"
                );
                assert_eq!(host.mounted_prefixes().unwrap(), ["/home"]);
                assert!(host.is_root_mounted(&row.root_path));
                assert_eq!(
                    completed.load(std::sync::atomic::Ordering::SeqCst),
                    usize::from(!cancel)
                );
                host.shutdown_all().await.unwrap();
            }
        }

        #[tokio::test]
        async fn forgetting_an_unmounted_home_keeps_the_terminal() {
            let (host, row, _config) = with_terminal().await;
            assert!(host
                .remove_workspace_for_root(&row.root_path, false)
                .await
                .unwrap()
                .completed());
            assert_eq!(
                host.mounted_prefixes().unwrap(),
                ["/terminal"],
                "forgetting home closed the terminal tenant"
            );
            assert!(host.library().list_workspaces().is_empty());
            host.shutdown_all().await.unwrap();
        }

        #[tokio::test]
        async fn a_workspace_cannot_take_the_terminal_prefix() {
            let (host, row, _config) = with_terminal().await;
            let result = host
                .open_registered_workspace(&row.root_path, serve_config("/terminal"))
                .await;
            assert!(
                matches!(result, Err(Error::Config(ref reason)) if reason.contains("prefix")),
                "a workspace took the terminal prefix: {result:?}"
            );
            assert_eq!(host.mounted_prefixes().unwrap(), ["/terminal"]);
            host.shutdown_all().await.unwrap();
        }
    }

    #[tokio::test]
    async fn by_root_resolution_sees_a_non_slug_mount() {
        // The desktop mounts a workspace tenant at `workspace-<hash>`, not at its
        // slug prefix. `is_root_mounted` / `mounted_prefix_for_root` resolve by
        // canonical root, so they see the real mount under either prefix scheme.
        let cfg = tempfile::tempdir().expect("config dir");
        let root = tempfile::tempdir().expect("workspace");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        lib.register_workspace(root.path()).expect("register");
        let host = Arc::new(WorkspaceHost::new(lib, fake_builder()));

        // Mount at a desktop-style prefix that is NOT the workspace's slug.
        let mount_prefix = "/workspace-deadbeef";
        let slug = crate::allocate_workspace_prefix(root.path()).expect("slug prefix");
        assert_ne!(slug, mount_prefix, "test needs a non-slug mount prefix");
        host.open_registered_workspace(root.path(), serve_config(mount_prefix))
            .await
            .expect("open");

        // On-state and the off/rm target both resolve by root, not by the slug.
        assert!(host.is_root_mounted(root.path()));
        assert_eq!(
            host.mounted_prefix_for_root(root.path()).as_deref(),
            Some(mount_prefix)
        );

        // An unknown root is not mounted (no panic) -- the launcher shows `off`.
        let other = tempfile::tempdir().expect("other dir");
        assert!(!host.is_root_mounted(other.path()));
        assert!(host.mounted_prefix_for_root(other.path()).is_none());

        // Closing the REAL prefix unmounts it; by-root resolution then reads off.
        assert!(host
            .close_workspace(mount_prefix, false)
            .await
            .expect("close")
            .completed());
        assert!(!host.is_root_mounted(root.path()));
        assert!(host.mounted_prefix_for_root(root.path()).is_none());
    }

    #[tokio::test]
    async fn fresh_in_process_register_opens_without_workspace_not_registered() {
        // Regression guard for the desktop "workspace not registered" bug.
        // Registering a brand-new directory must go through the SAME
        // `Library` the host owns, in-process: mutating only the on-disk
        // registry (e.g. by spawning `chan add`) leaves the host's
        // `Library` snapshot without the row, and the immediately-following
        // open returns WorkspaceNotRegistered. This test registers a
        // never-before-seen dir, then opens it on the same handle with no
        // intervening reload.
        let cfg = tempfile::tempdir().expect("config dir");
        let fresh = tempfile::tempdir().expect("fresh workspace dir");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        lib.register_workspace(fresh.path())
            .expect("register fresh dir");
        let host = Arc::new(WorkspaceHost::new(lib, fake_builder()));

        let hosted = host
            .open_registered_workspace(fresh.path(), serve_config("/fresh"))
            .await
            .expect("fresh dir opens immediately after in-process register");
        // The crate's normalized canonical form, not std's Windows verbatim.
        let canonical = chan_workspace::paths::canonicalize_normalized(fresh.path());
        assert_eq!(hosted.root, canonical);
    }

    #[tokio::test]
    async fn open_or_get_re_register_is_idempotent_on_root() {
        let cfg = tempfile::tempdir().expect("config dir");
        let root = tempfile::tempdir().expect("workspace");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        lib.register_workspace(root.path()).expect("register");
        let host = Arc::new(WorkspaceHost::new(lib, fake_builder()));

        let first = host
            .open_or_get_registered_workspace(root.path(), serve_config("/first"))
            .await
            .expect("first mount");
        assert_eq!(first.prefix, "/first");

        // Re-registering the same root returns the EXISTING mount (its
        // original prefix + token) without re-opening the flocked
        // workspace, even when a different prefix is requested.
        let again = host
            .open_or_get_registered_workspace(root.path(), serve_config("/second"))
            .await
            .expect("idempotent re-register");
        assert_eq!(
            again.prefix, "/first",
            "existing prefix, not the requested /second"
        );
        assert_eq!(
            again.handle.token, first.handle.token,
            "same tenant, same token"
        );
        assert_eq!(
            host.mounted_prefixes().expect("prefixes"),
            vec!["/first".to_string()],
            "still one tenant"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_mounted_row_relinked_under_its_parent_hands_back_the_same_runtime() {
        use std::os::unix::fs::symlink;
        let cfg = tempfile::tempdir().expect("config dir");
        let holder = tempfile::tempdir().expect("holder");
        let parent = holder.path().join("parent");
        std::fs::create_dir_all(parent.join("ws")).expect("workspace");
        let library = Library::open_at(cfg.path().join("config.toml")).expect("library");
        // An open finds a mounted row by the root its registry row stores,
        // the path as it resolved at registration. The temp path's own
        // spelling is only an alias of that where the temp directory is a
        // link.
        let stored = library
            .register_workspace(&parent.join("ws"))
            .expect("register")
            .root_path;
        let host = WorkspaceHost::new(library, fake_builder());
        let first = host
            .open_or_get_registered_workspace(&stored, serve_config("/first"))
            .await
            .expect("first mount");
        let moved = holder.path().join("moved");
        std::fs::rename(&parent, &moved).expect("move parent");
        symlink(&moved, &parent).expect("relink parent");
        assert_ne!(canonical_key(&stored), stored, "fixture did not relink");

        let handed = host
            .open_or_get_registered_workspace(&stored, serve_config("/second"))
            .await
            .expect("hand back the mounted row");
        assert!(
            Arc::ptr_eq(&first.mount_identity, &handed.mount_identity),
            "the relinked row was handed a different runtime"
        );
        assert_eq!(handed.prefix, "/first");
        assert_eq!(host.mounted_prefixes().expect("prefixes"), vec!["/first"]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_relinked_open_refuses_after_its_captured_runtime_closes() {
        use std::os::unix::fs::symlink;
        let cfg = tempfile::tempdir().expect("config dir");
        let holder = tempfile::tempdir().expect("holder");
        let parent = holder.path().join("parent");
        std::fs::create_dir_all(parent.join("ws")).expect("workspace");
        let library = Library::open_at(cfg.path().join("config.toml")).expect("library");
        // An open finds a mounted row by the root its registry row stores,
        // the path as it resolved at registration. The temp path's own
        // spelling is only an alias of that where the temp directory is a
        // link.
        let stored = library
            .register_workspace(&parent.join("ws"))
            .expect("register")
            .root_path;
        let host = Arc::new(WorkspaceHost::new(library, fake_builder()));
        let first = host
            .open_or_get_registered_workspace(&stored, serve_config("/first"))
            .await
            .expect("first mount");
        let moved = holder.path().join("moved");
        std::fs::rename(&parent, &moved).expect("move parent");
        symlink(&moved, &parent).expect("relink parent");
        let new_key = canonical_key(&stored);
        assert_ne!(new_key, stored, "fixture did not relink");
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        *host.reuse_key_probe.lock().unwrap() = Some(ReuseKeyProbe {
            entered: entered_tx,
            release: release_rx,
        });
        let opening = Arc::clone(&host);
        let opening_root = stored.clone();
        let mut waiting = tokio::spawn(async move {
            opening
                .open_or_get_registered_workspace(&opening_root, serve_config("/waiting"))
                .await
        });
        tokio::time::timeout(Duration::from_secs(10), entered_rx)
            .await
            .expect("fixture: opener did not reach the capture probe")
            .expect("fixture: capture probe ended");
        let outcome = tokio::time::timeout(
            Duration::from_secs(30),
            host.close_workspace_for_root(&stored, false),
        )
        .await
        .expect("fixture: close did not finish")
        .expect("close the captured runtime");
        assert_eq!(outcome, WorkspaceLifecycleOutcome::Completed);
        release_tx.send(()).expect("release waiting opener");
        let refusal = match tokio::time::timeout(Duration::from_secs(30), &mut waiting).await {
            Ok(joined) => joined
                .expect("waiting opener task")
                .expect_err("the obsolete key reopened after close"),
            Err(_) => {
                waiting.abort();
                let _ = tokio::time::timeout(Duration::from_secs(2), waiting).await;
                panic!("waiting opener did not finish after probe release");
            }
        };
        assert!(
            matches!(refusal, Error::Core(ChanError::WorkspaceAlreadyOpen)),
            "lost runtime answered {refusal:?}"
        );
        let newer = tokio::time::timeout(
            Duration::from_secs(30),
            host.open_or_get_registered_workspace(&stored, serve_config("/newer")),
        )
        .await
        .expect("new request did not settle")
        .expect("a new request mounts under the current key");
        assert!(
            !Arc::ptr_eq(&first.mount_identity, &newer.mount_identity),
            "the closed runtime survived replacement"
        );
        assert_eq!(host.mounted_canonical_root(&stored), Some(new_key));
        assert_eq!(host.mounted_prefixes().expect("prefixes"), vec!["/newer"]);
    }

    #[tokio::test]
    async fn an_open_does_not_hand_back_a_replacement_at_the_same_prefix_and_key() {
        let cfg = tempfile::tempdir().expect("config dir");
        let root = tempfile::tempdir().expect("workspace");
        let library = Library::open_at(cfg.path().join("config.toml")).expect("library");
        // The root the registry row stores, which an open finds a mounted
        // row by; the temp path's own spelling only aliases it where the
        // temp directory is a link.
        let stored = library
            .register_workspace(root.path())
            .expect("register")
            .root_path;
        let host = Arc::new(WorkspaceHost::new(library, fake_builder()));
        let first = host
            .open_or_get_registered_workspace(&stored, serve_config("/same"))
            .await
            .expect("first mount");
        let key = canonical_key(&stored);
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        *host.reuse_key_probe.lock().unwrap() = Some(ReuseKeyProbe {
            entered: entered_tx,
            release: release_rx,
        });
        let opening = Arc::clone(&host);
        let path = stored.clone();
        let mut waiting = tokio::spawn(async move {
            opening
                .open_or_get_registered_workspace(&path, serve_config("/waiting"))
                .await
        });
        tokio::time::timeout(Duration::from_secs(10), entered_rx)
            .await
            .expect("fixture: opener did not reach the capture probe")
            .expect("fixture: capture probe ended");
        let closed = tokio::time::timeout(
            Duration::from_secs(30),
            host.close_workspace_for_root(&stored, false),
        )
        .await
        .expect("fixture: close did not finish")
        .expect("close first runtime");
        assert_eq!(closed, WorkspaceLifecycleOutcome::Completed);
        let newer = tokio::time::timeout(
            Duration::from_secs(30),
            host.open_or_get_registered_workspace(&stored, serve_config("/same")),
        )
        .await
        .expect("fixture: replacement did not mount")
        .expect("mount replacement at same prefix");
        assert!(
            !Arc::ptr_eq(&first.mount_identity, &newer.mount_identity),
            "fixture: replacement reused the first mount identity"
        );
        assert_eq!(host.mounted_canonical_root(&stored), Some(key));
        assert_eq!(host.mounted_prefixes().expect("prefixes"), vec!["/same"]);
        release_tx.send(()).expect("release waiting opener");
        let refusal = match tokio::time::timeout(Duration::from_secs(30), &mut waiting).await {
            Ok(joined) => joined
                .expect("waiting opener task")
                .expect_err("waiting opener handed back the replacement runtime"),
            Err(_) => {
                waiting.abort();
                let _ = tokio::time::timeout(Duration::from_secs(2), waiting).await;
                panic!("waiting opener did not finish after probe release");
            }
        };
        assert!(
            matches!(refusal, Error::Core(ChanError::WorkspaceAlreadyOpen)),
            "replacement answered {refusal:?}"
        );
        let still_mounted = host
            .open_or_get_registered_workspace(&stored, serve_config("/after"))
            .await
            .expect("replacement remains mounted");
        assert!(Arc::ptr_eq(
            &newer.mount_identity,
            &still_mounted.mount_identity
        ));
    }

    #[tokio::test]
    async fn close_workspace_mount_only_takes_its_own_unhanded_mount() {
        let cfg = tempfile::tempdir().expect("config dir");
        let root = tempfile::tempdir().expect("workspace");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        lib.register_workspace(root.path()).expect("register");
        let host = WorkspaceHost::new(lib, fake_builder());
        let config = || ServeConfig {
            no_token: false,
            ..serve_config("/workspace")
        };

        let first = host
            .open_or_get_registered_workspace(root.path(), config())
            .await
            .expect("first mount");
        assert!(matches!(
            host.close_workspace_mount(&first, false).await,
            Ok(WorkspaceLifecycleOutcome::Completed)
        ));
        assert!(host.mounted_prefixes().expect("prefixes").is_empty());

        let handed = host
            .open_or_get_registered_workspace(root.path(), config())
            .await
            .expect("second mount");
        let again = host
            .open_or_get_registered_workspace(root.path(), config())
            .await
            .expect("idempotent open");
        assert!(Arc::ptr_eq(&handed.mount_identity, &again.mount_identity));
        assert!(
            matches!(
                host.close_workspace_mount(&handed, false).await,
                Ok(WorkspaceLifecycleOutcome::NotFound)
            ),
            "a close by handle took a mount that had been handed on"
        );
        assert_eq!(
            host.mounted_prefixes().expect("prefixes"),
            vec!["/workspace"]
        );

        assert!(matches!(
            host.close_workspace("/workspace", false).await,
            Ok(WorkspaceLifecycleOutcome::Completed)
        ));
        let newer = host
            .open_or_get_registered_workspace(root.path(), config())
            .await
            .expect("third mount");
        assert!(first.handle.token.is_some(), "the first mount has a token");
        assert_eq!(first.handle.token, newer.handle.token);
        assert!(
            matches!(
                host.close_workspace_mount(&first, false).await,
                Ok(WorkspaceLifecycleOutcome::NotFound)
            ),
            "a close by an unhanded stale handle took a newer mount at its prefix"
        );
        assert_eq!(
            host.mounted_prefixes().expect("prefixes"),
            vec!["/workspace"]
        );

        let registry = {
            let workspaces = host.workspaces.read().expect("host lock");
            workspaces
                .get("/workspace")
                .expect("newer mount")
                .artifacts
                .terminal_sessions
                .clone()
        };
        registry
            .create(CreateOptions {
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
                command: None,
                profile: None,
                env: Default::default(),
            })
            .expect("spawn PTY");
        assert_eq!(host.tenant_terminal_session_count("/workspace"), 1);
        assert_eq!(
            host.close_workspace_mount(&newer, false)
                .await
                .expect("close by handle"),
            WorkspaceLifecycleOutcome::Refused {
                active_terminals: 1
            },
            "a close by handle forced a mount with a live terminal"
        );
        assert_eq!(
            host.mounted_prefixes().expect("prefixes"),
            vec!["/workspace"],
            "a refused close by handle unmounted its tenant"
        );
    }

    #[tokio::test]
    async fn open_or_get_duplicate_prefix_on_different_root_still_errors() {
        let cfg = tempfile::tempdir().expect("config dir");
        let a = tempfile::tempdir().expect("ws a");
        let b = tempfile::tempdir().expect("ws b");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        lib.register_workspace(a.path()).expect("register a");
        lib.register_workspace(b.path()).expect("register b");
        let host = Arc::new(WorkspaceHost::new(lib, fake_builder()));

        host.open_or_get_registered_workspace(a.path(), serve_config("/shared"))
            .await
            .expect("mount a at /shared");

        // A DIFFERENT root requesting an already-taken prefix is a genuine
        // collision (not the same-root idempotent case) and still errors.
        let err = host
            .open_or_get_registered_workspace(b.path(), serve_config("/shared"))
            .await
            .expect_err("duplicate prefix on a different root must error");
        assert!(matches!(err, Error::Config(_)));
    }

    /// Let every task the test started run until each one is parked on
    /// something other than the clock. On a paused clock time advances only
    /// when the runtime has no runnable task and no blocking-pool work in
    /// flight, so this sleep returns once the host has gone quiet: a caller
    /// still pending then is waiting on a lock, not on work in progress.
    async fn quiesce() {
        tokio::time::sleep(Duration::from_secs(3600)).await;
    }

    /// Mount `root` through a [`GatedWorkspaceBuilder`] and return once the
    /// mount is parked in its tenant build: its open holds the workspace and
    /// its runtime is not yet published, the gap a same-root caller must not
    /// observe. Adding a permit to the returned semaphore lets it finish.
    async fn park_a_mount_in_its_build(
        host_cfg: &Path,
        root: &Path,
        prefix: &'static str,
    ) -> (
        Arc<WorkspaceHost>,
        Arc<tokio::sync::Semaphore>,
        tokio::task::JoinHandle<Result<HostedWorkspace, Error>>,
    ) {
        let lib = Library::open_at(host_cfg.join("config.toml")).expect("library");
        lib.register_workspace(root).expect("register");
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let host = Arc::new(WorkspaceHost::new(
            lib,
            Arc::new(GatedWorkspaceBuilder {
                entered: std::sync::Mutex::new(Some(entered_tx)),
                release: Arc::clone(&release),
            }),
        ));
        let mount_host = Arc::clone(&host);
        let mount_root = root.to_path_buf();
        let mount = tokio::spawn(async move {
            mount_host
                .open_or_get_registered_workspace(mount_root, serve_config(prefix))
                .await
        });
        entered_rx
            .await
            .expect("the mount entered its tenant build");
        (host, release, mount)
    }

    /// Two callers racing one root resolve to one mount: the second waits
    /// for the first rather than opening the same root beside it, then finds
    /// its mount.
    async fn same_root_registrations_resolve_to_one_mount(
        second_spelling: impl FnOnce(&Path) -> PathBuf,
    ) {
        let cfg = tempfile::tempdir().expect("config dir");
        let root = tempfile::tempdir().expect("workspace");
        let second_root = second_spelling(root.path());
        let (host, release, first) =
            park_a_mount_in_its_build(cfg.path(), root.path(), "/race").await;

        let second_host = Arc::clone(&host);
        let second = tokio::spawn(async move {
            second_host
                .open_or_get_registered_workspace(second_root, serve_config("/race"))
                .await
        });
        quiesce().await;
        assert!(
            !second.is_finished(),
            "the second caller did not wait for the in-flight mount of its root"
        );

        release.add_permits(1);
        let first = first.await.expect("first task").expect("first resolves");
        let second = second.await.expect("second task").expect("second resolves");
        assert_eq!(first.prefix, "/race");
        assert_eq!(second.prefix, "/race");
        assert_eq!(
            host.mounted_prefixes().expect("prefixes"),
            vec!["/race".to_string()],
            "exactly one tenant mounted despite the race"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn open_or_get_concurrent_same_root_resolves_to_one_mount() {
        same_root_registrations_resolve_to_one_mount(Path::to_path_buf).await;
    }

    /// Two spellings of one root are one root: the alias resolves only
    /// through canonicalization, so it must meet the first caller anyway.
    #[tokio::test(start_paused = true)]
    async fn open_or_get_racing_two_spellings_of_one_root_resolves_to_one_mount() {
        same_root_registrations_resolve_to_one_mount(|root| {
            std::fs::create_dir(root.join("sub")).expect("alias hop");
            root.join("sub").join("..")
        })
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn close_for_root_waits_for_inflight_registration_then_unmounts() {
        let cfg = tempfile::tempdir().expect("config dir");
        let root = tempfile::tempdir().expect("workspace");
        let (host, release, mount) =
            park_a_mount_in_its_build(cfg.path(), root.path(), "/inflight").await;
        let key = canonical_key(root.path()).to_string_lossy().into_owned();
        let overlay = Arc::new(WorkspaceOverlay::open(cfg.path().join("workspaces.json")));
        overlay.set(&key, true);
        host.install_workspace_overlay(Arc::clone(&overlay));

        let close_host = Arc::clone(&host);
        let close_root = root.path().to_path_buf();
        let close = tokio::spawn(async move {
            close_host
                .close_workspace_for_root(&close_root, false)
                .await
        });
        quiesce().await;
        assert!(
            !close.is_finished(),
            "close observed the in-flight mount before its runtime was published"
        );

        release.add_permits(1);
        mount
            .await
            .expect("mount task")
            .expect("in-flight mount completes");
        assert!(close
            .await
            .expect("close task")
            .expect("close after mount")
            .completed());
        assert!(host.mounted_prefixes().expect("prefixes").is_empty());
        let row = overlay
            .entries()
            .into_iter()
            .find(|row| row.path == key)
            .expect("overlay row");
        assert!(!row.desired_on, "the serialized close persists off");
    }

    #[tokio::test(start_paused = true)]
    async fn remove_for_root_waits_for_inflight_registration_then_unregisters() {
        let cfg = tempfile::tempdir().expect("config dir");
        let root = tempfile::tempdir().expect("workspace");
        let (host, release, mount) =
            park_a_mount_in_its_build(cfg.path(), root.path(), "/inflight").await;

        let remove_host = Arc::clone(&host);
        let remove_root = root.path().to_path_buf();
        let remove = tokio::spawn(async move {
            remove_host
                .remove_workspace_for_root(&remove_root, false)
                .await
        });
        quiesce().await;
        assert!(
            !remove.is_finished(),
            "remove observed the in-flight mount before its runtime was published"
        );

        release.add_permits(1);
        mount
            .await
            .expect("mount task")
            .expect("in-flight mount completes");
        assert!(remove
            .await
            .expect("remove task")
            .expect("remove after mount")
            .completed());
        assert!(host.mounted_prefixes().expect("prefixes").is_empty());
        assert!(
            host.library().workspace_paths_for(root.path()).is_none(),
            "the serialized remove unregisters the root it unmounted"
        );
    }

    /// Builds tenants as [`FakeBuilder`] does, except that the tenant of
    /// `gated_root` owns one task whose shutdown parks until `release` gets a
    /// permit or the tenant's shutdown grace runs out.
    struct ShutdownGatedBuilder {
        gated_root: PathBuf,
        entered: tokio::sync::mpsc::UnboundedSender<()>,
        release: Arc<tokio::sync::Semaphore>,
        completed: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl TenantBuilder for ShutdownGatedBuilder {
        async fn build_workspace(
            &self,
            library: Library,
            workspace: Arc<Workspace>,
            config: &ServeConfig,
            desktop: DesktopBridge,
            unserve: UnserveMode,
            control_identity: Option<String>,
        ) -> Result<TenantArtifacts, Error> {
            let gated = workspace.root() == self.gated_root.as_path();
            let mut artifacts = FakeBuilder
                .build_workspace(
                    library,
                    workspace,
                    config,
                    desktop,
                    unserve,
                    control_identity,
                )
                .await?;
            if gated {
                artifacts.tasks = fake_artifacts_with_gated_shutdown(
                    self.entered.clone(),
                    Arc::clone(&self.release),
                    Arc::clone(&self.completed),
                )
                .tasks;
            }
            Ok(artifacts)
        }

        async fn build_terminal(
            &self,
            _library: Library,
            _config: &ServeConfig,
            _desktop: DesktopBridge,
            _unserve: UnserveMode,
            _options: TerminalTenantOptions,
            _control_identity: Option<String>,
        ) -> Result<TenantArtifacts, Error> {
            unreachable!("workspace-only test")
        }
    }

    /// One root's close must not hold up a mount of another. The close of
    /// `closing` parks inside its tenant's shutdown grace, part of its
    /// release budget, while `mounting` mounts. On a paused clock that grace
    /// can run out only once nothing else can make progress, so the close
    /// finishing first means the mount was waiting on it.
    #[tokio::test(start_paused = true)]
    async fn a_mount_completes_while_another_roots_close_is_in_its_release_budget() {
        let cfg = tempfile::tempdir().expect("config dir");
        let closing = tempfile::tempdir().expect("closing workspace");
        let mounting = tempfile::tempdir().expect("mounting workspace");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        let gated_root = lib
            .register_workspace(closing.path())
            .expect("register the closing root")
            .root_path;
        lib.register_workspace(mounting.path())
            .expect("register the mounting root");
        let (entered_tx, mut entered) = tokio::sync::mpsc::unbounded_channel();
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let completed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let host = Arc::new(WorkspaceHost::new(
            lib,
            Arc::new(ShutdownGatedBuilder {
                gated_root,
                entered: entered_tx,
                release: Arc::clone(&release),
                completed: Arc::clone(&completed),
            }),
        ));
        host.open_or_get_registered_workspace(closing.path(), serve_config("/closing"))
            .await
            .expect("mount the closing root");

        let close_host = Arc::clone(&host);
        let close_root = closing.path().to_path_buf();
        let mut close = tokio::spawn(async move {
            close_host
                .close_workspace_for_root(&close_root, false)
                .await
        });
        entered
            .recv()
            .await
            .expect("the close entered its tenant's shutdown");

        let mount =
            host.open_or_get_registered_workspace(mounting.path(), serve_config("/mounting"));
        let mounted = tokio::select! {
            biased;
            closed = &mut close => panic!(
                "the mount of one root waited for another root's close to leave its \
                 release budget: {closed:?}"
            ),
            mounted = mount => mounted.expect("mount the other root"),
        };
        assert_eq!(mounted.prefix, "/mounting");
        assert_eq!(
            completed.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the closing tenant finished its shutdown before the other mount returned"
        );
        assert_eq!(
            host.workspace_status(closing.path()).0,
            WorkspaceStatus::Closing
        );

        release.add_permits(1);
        assert!(close.await.expect("close task").expect("close").completed());
        assert_eq!(
            host.mounted_prefixes().expect("prefixes"),
            vec!["/mounting".to_string()]
        );
    }

    /// Two different roots racing onto one prefix do not wait on each other,
    /// so the prefix check and the publication are one step: both builds run
    /// at once (the builder's barrier needs both), exactly one tenant is
    /// published, and the loser is shut down and its workspace released
    /// before its mount returns.
    #[tokio::test(start_paused = true)]
    async fn two_roots_racing_one_prefix_publish_one_and_release_the_other() {
        let cfg = tempfile::tempdir().expect("config dir");
        let first = tempfile::tempdir().expect("first workspace");
        let second = tempfile::tempdir().expect("second workspace");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        lib.register_workspace(first.path())
            .expect("register first");
        lib.register_workspace(second.path())
            .expect("register second");
        let stopped = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let host = WorkspaceHost::new(
            lib,
            Arc::new(RacingWorkspaceBuilder {
                barrier: tokio::sync::Barrier::new(2),
                stopped: Arc::clone(&stopped),
            }),
        );

        let (first_mount, second_mount) = tokio::time::timeout(Duration::from_secs(60), async {
            tokio::join!(
                host.open_or_get_registered_workspace(first.path(), serve_config("/shared")),
                host.open_or_get_registered_workspace(second.path(), serve_config("/shared")),
            )
        })
        .await
        .expect("the two roots never built at the same time: one mount waited on the other");
        let (winner, loser_root, failure) = match (&first_mount, &second_mount) {
            (Ok(winner), Err(failure)) => (winner, second.path(), failure),
            (Err(failure), Ok(winner)) => (winner, first.path(), failure),
            _ => panic!(
                "exactly one root may take the prefix: {:?} / {:?}",
                first_mount.as_ref().map(|hosted| &hosted.prefix),
                second_mount.as_ref().map(|hosted| &hosted.prefix),
            ),
        };
        assert_eq!(winner.prefix, "/shared");
        assert!(
            failure
                .to_string()
                .contains("workspace prefix already mounted"),
            "{failure}"
        );
        assert_eq!(
            stopped.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the losing tenant must be shut down before its mount returns"
        );
        assert_eq!(
            host.workspace_status(loser_root),
            (WorkspaceStatus::Error, Some(failure.to_string()))
        );
        drop(
            host.library()
                .open_workspace(loser_root)
                .expect("the losing mount released the workspace it opened"),
        );
    }

    // The removal this simulates cannot be constructed on Windows:
    // Workspace::open holds an open handle on the writer lock inside the
    // root, and Windows refuses to delete a tree with open handles, so the
    // harness's own remove_dir_all fails with a sharing violation before the
    // scenario exists.
    #[cfg(unix)]
    #[tokio::test]
    async fn mount_rejects_root_removed_while_tenant_builds() {
        let cfg = tempfile::tempdir().expect("config dir");
        let parent = tempfile::tempdir().expect("workspace parent");
        let root = parent.path().join("workspace");
        std::fs::create_dir(&root).expect("workspace");
        std::fs::write(root.join("note.md"), "# still booting\n").expect("seed workspace");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        let registered_root = lib.register_workspace(&root).expect("register").root_path;
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let host = Arc::new(WorkspaceHost::new(
            lib,
            Arc::new(GatedWorkspaceBuilder {
                entered: std::sync::Mutex::new(Some(entered_tx)),
                release: Arc::clone(&release),
            }),
        ));

        let mount_host = Arc::clone(&host);
        let mount_root = root.clone();
        let mount = tokio::spawn(async move {
            mount_host
                .open_or_get_registered_workspace(mount_root, serve_config("/vanished"))
                .await
        });
        entered_rx
            .await
            .expect("workspace opened and tenant build entered");

        // The root disappears after Workspace::open acquired its capability
        // handle and writer lock, but before the tenant can be published.
        std::fs::remove_dir_all(&root).expect("remove harness-owned workspace");
        assert!(!root.exists(), "test root survived recursive deletion");
        release.add_permits(1);

        let error = mount
            .await
            .expect("mount task")
            .expect_err("a vanished root must not publish a running tenant");
        assert!(
            matches!(
                error,
                Error::Core(ChanError::WorkspaceRootMissing(ref missing))
                    if missing == &registered_root
            ),
            "unexpected mount error: {error}"
        );
        assert!(
            host.mounted_prefixes().expect("prefixes").is_empty(),
            "deleted root was published as a tenant"
        );
        assert!(!root.exists(), "failed mount recreated the workspace root");
    }

    /// Mount a registered workspace at `root` and return the host, with the
    /// tenant published and reporting `running`. The shared fixture for the
    /// replaced-root tests below.
    #[cfg(unix)]
    async fn mounted_host(cfg: &Path, root: &Path, prefix: &str) -> Arc<WorkspaceHost> {
        let lib = Library::open_at(cfg.join("config.toml")).expect("library");
        lib.register_workspace(root).expect("register");
        let host = Arc::new(WorkspaceHost::new(lib, fake_builder()));
        host.open_or_get_registered_workspace(root, serve_config(prefix))
            .await
            .expect("mount");
        assert_eq!(
            host.workspace_status(root).0,
            WorkspaceStatus::Running,
            "fixture did not publish a running tenant"
        );
        host
    }

    /// Replace the directory at `root` with a fresh one: same path, new inode,
    /// which is the `rm -rf root && mkdir root` shape `RootedFs::revalidate`
    /// treats as terminal.
    #[cfg(unix)]
    fn replace_root(root: &Path) {
        use std::os::unix::fs::MetadataExt as _;
        let before = std::fs::symlink_metadata(root).expect("root before").ino();
        std::fs::remove_dir_all(root).expect("remove harness-owned workspace");
        std::fs::create_dir(root).expect("recreate the path");
        let after = std::fs::symlink_metadata(root).expect("root after").ino();
        assert_ne!(before, after, "the recreated root reused the same inode");
    }

    // Unix-only for two reasons: Windows refuses to delete a tree while the
    // tenant holds handles inside it, so the harness cannot build the
    // scenario; and `RootedFs::revalidate`'s non-unix arm has no inode check,
    // so there is no replaced-root condition to observe there.
    #[cfg(unix)]
    #[tokio::test]
    async fn probe_reports_a_replaced_root_as_unavailable() {
        let cfg = tempfile::tempdir().expect("config dir");
        let parent = tempfile::tempdir().expect("workspace parent");
        let root = parent.path().join("workspace");
        std::fs::create_dir(&root).expect("workspace");
        let host = mounted_host(cfg.path(), &root, "/replaced").await;

        replace_root(&root);

        assert_eq!(
            host.probe_mounted_roots(),
            0,
            "a replaced root is not a remount and must not refresh the handle"
        );
        let (status, reason) = host.workspace_status(&root);
        assert_eq!(
            status,
            WorkspaceStatus::Unavailable,
            "a tenant over a replaced root still reports {status:?}"
        );
        let reason = reason.expect("a degraded row carries a reason");
        let stored = chan_workspace::paths::canonicalize_normalized(&root);
        assert!(
            reason.starts_with(&format!(
                "workspace root does not exist: {};",
                stored.display()
            )),
            "the reason must name the root as the registry stores it ({}): {reason}",
            stored.display()
        );
        assert!(
            reason.contains("chan close"),
            "the reason must name a verb that clears the state: {reason}"
        );
        // The probe reports; it never tears a tenant down.
        assert_eq!(
            host.mounted_prefixes().expect("prefixes"),
            vec!["/replaced".to_string()],
            "the probe unmounted the tenant"
        );
    }

    /// A replaced root stays degraded across probe ticks, because `revalidate`
    /// adopts a root only when its inode matches the one the handle was opened
    /// against, and it clears when the ORIGINAL directory is back at the path.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_replaced_root_clears_only_when_the_original_directory_returns() {
        let cfg = tempfile::tempdir().expect("config dir");
        let parent = tempfile::tempdir().expect("workspace parent");
        let root = parent.path().join("workspace");
        std::fs::create_dir(&root).expect("workspace");
        let host = mounted_host(cfg.path(), &root, "/moved").await;
        let (reconciled, completed) = std::sync::mpsc::channel();
        *host.root_health_reconciled.lock().unwrap() = Some(reconciled);
        let probe = || {
            host.probe_mounted_roots();
            // A tick can return before its checking thread answers. Wait for
            // reconciliation even when the answer leaves the row unchanged.
            completed
                .recv_timeout(Duration::from_secs(60))
                .expect("the root check never reconciled its answer");
        };

        // Move the original directory aside rather than deleting it, so the
        // inode it was opened against can come back.
        let aside = parent.path().join("workspace-aside");
        std::fs::rename(&root, &aside).expect("move the original root aside");
        std::fs::create_dir(&root).expect("a different directory takes the path");

        probe();
        assert_eq!(host.workspace_status(&root).0, WorkspaceStatus::Unavailable);
        probe();
        assert_eq!(
            host.workspace_status(&root).0,
            WorkspaceStatus::Unavailable,
            "a later probe cleared a replaced root"
        );

        std::fs::remove_dir(&root).expect("remove the impostor");
        std::fs::rename(&aside, &root).expect("put the original root back");
        probe();
        assert_eq!(
            host.workspace_status(&root).0,
            WorkspaceStatus::Running,
            "the original directory is back and the row is still degraded"
        );
    }

    /// The mount path's pre-check stats a real root, and a stalled network
    /// mount is exactly where that call hangs, so it must never run on a
    /// runtime worker. Platform-independent: every arm of
    /// `RootedFs::revalidate` touches the filesystem.
    #[tokio::test(flavor = "current_thread")]
    async fn revalidating_a_mounted_root_runs_off_the_runtime_thread() {
        let cfg = tempfile::tempdir().expect("config dir");
        let root = tempfile::tempdir().expect("workspace");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        lib.register_workspace(root.path()).expect("register");
        let host = WorkspaceHost::new(lib, fake_builder());
        host.open_or_get_registered_workspace(root.path(), serve_config("/probe"))
            .await
            .expect("mount");

        let (probe, observed) = std::sync::mpsc::channel();
        *host.revalidate_thread_probe.lock().unwrap() = Some(probe);
        let runtime_thread = std::thread::current().id();
        // The second registration takes the already-mounted early return, the
        // only path that revalidates.
        host.open_or_get_registered_workspace(root.path(), serve_config("/probe"))
            .await
            .expect("idempotent re-registration");

        let revalidate_thread = observed
            .recv_timeout(std::time::Duration::from_secs(3))
            .expect("the early return did not revalidate the root");
        assert_ne!(
            revalidate_thread, runtime_thread,
            "the blocking root revalidation ran on the runtime thread"
        );
    }

    // Unix-only for the same two reasons as
    // `probe_reports_a_replaced_root_as_unavailable`.
    #[cfg(unix)]
    #[tokio::test]
    async fn mounting_a_replaced_root_reports_it_without_waiting_for_the_probe() {
        let cfg = tempfile::tempdir().expect("config dir");
        let parent = tempfile::tempdir().expect("workspace parent");
        let root = parent.path().join("workspace");
        std::fs::create_dir(&root).expect("workspace");
        let host = mounted_host(cfg.path(), &root, "/stale").await;

        replace_root(&root);

        // No probe tick in between: the mount path itself must observe the
        // replacement.
        let hosted = host
            .open_or_get_registered_workspace(&root, serve_config("/stale"))
            .await
            .expect("an idempotent re-registration stays a success");
        assert_eq!(
            hosted.prefix, "/stale",
            "re-registration moved the tenant's prefix"
        );
        let (status, reason) = host.workspace_status(&root);
        assert_eq!(
            status,
            WorkspaceStatus::Unavailable,
            "the mount path handed back the stale tenant as {status:?}"
        );
        let stored = chan_workspace::paths::canonicalize_normalized(&root);
        assert!(
            reason.is_some_and(|reason| {
                reason.starts_with(&format!(
                    "workspace root does not exist: {};",
                    stored.display()
                ))
            }),
            "the degraded row carries no reason naming the stored root ({})",
            stored.display()
        );
        // Idempotent, never an implicit teardown: the tenant and its live
        // state are still there for `off` / `chan close` to clear.
        assert_eq!(
            host.mounted_prefixes().expect("prefixes"),
            vec!["/stale".to_string()],
            "re-registration tore the tenant down"
        );
    }

    #[tokio::test]
    async fn open_terminal_session_mounts_slim_tenant() {
        let cfg = tempfile::tempdir().expect("config dir");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        let host = Arc::new(WorkspaceHost::new(lib, fake_builder()));

        // No workspace path, no registration: a terminal tenant is
        // backed by nothing but the embedded host.
        host.open_terminal_session(serve_config("/terminal-x"), None, None)
            .await
            .expect("open terminal session");

        let app = host.router();

        // A workspace-free terminal-surface route is mounted and
        // reachable. `build-info` is state-free, so it serves 200 even
        // with no workspace cell. (`/api/health` is mounted too but
        // reports 503 on a terminal tenant since it snapshots the
        // absent indexer -- mounted, but workspace-dependent.)
        let build_info = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/terminal-x/api/build-info")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(build_info.status(), StatusCode::OK);

        // A tenant with no standalone Files state refuses the filesystem
        // surface with 404 rather than reaching for its missing workspace.
        let files = app
            .oneshot(
                Request::builder()
                    .uri("/terminal-x/api/fs")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(files.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn open_terminal_session_rejects_duplicate_prefix() {
        let cfg = tempfile::tempdir().expect("config dir");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        let host = Arc::new(WorkspaceHost::new(lib, fake_builder()));

        host.open_terminal_session(serve_config("/terminal-1"), None, None)
            .await
            .expect("open first terminal");
        // Same prefix is refused by the shared duplicate-prefix guard.
        let err = host
            .open_terminal_session(serve_config("/terminal-1"), None, None)
            .await
            .expect_err("duplicate prefix must be rejected");
        assert!(matches!(err, Error::Config(_)));
    }

    #[tokio::test]
    async fn open_terminal_session_with_command_mounts_tenant() {
        let cfg = tempfile::tempdir().expect("config dir");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        let host = Arc::new(WorkspaceHost::new(lib, fake_builder()));

        // A command-carrying terminal tenant mounts like a default-shell
        // one; the command becomes the tenant's PTY default (the running of
        // it is covered by the registry tests).
        host.open_terminal_session_with_command(
            serve_config("/terminal-cmd"),
            Some("printf hi".into()),
            None,
        )
        .await
        .expect("open terminal session with command");

        let app = host.router();
        let build_info = app
            .oneshot(
                Request::builder()
                    .uri("/terminal-cmd/api/build-info")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(build_info.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn terminal_tenant_scrollback_empty_when_no_output() {
        let cfg = tempfile::tempdir().expect("config dir");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        let host = Arc::new(WorkspaceHost::new(lib, fake_builder()));

        // No tenant mounted at the prefix -> empty (no panic).
        assert!(host.terminal_tenant_scrollback("/absent").is_empty());

        // A mounted terminal tenant with no session opened yet -> empty.
        // (The actual byte capture is covered by the registry's
        // `all_scrollback` test, which drives a session.)
        host.open_terminal_session(serve_config("/term-sb"), None, None)
            .await
            .expect("open terminal tenant");
        assert!(host.terminal_tenant_scrollback("/term-sb").is_empty());
    }

    #[tokio::test]
    async fn close_terminal_tenant_reaps_ptys_and_frees_the_prefix() {
        let cfg = tempfile::tempdir().expect("config dir");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        let host = Arc::new(WorkspaceHost::new(lib, fake_builder()));

        host.open_terminal_session(serve_config("/control"), None, None)
            .await
            .expect("open terminal tenant");

        // Start a real PTY on the tenant's registry, standing in for the
        // connect script the desktop runs in a control terminal. Reach the
        // registry through the host's private map (same crate module).
        let registry = {
            let workspaces = host.workspaces.read().expect("host lock");
            workspaces
                .get("/control")
                .expect("tenant mounted")
                .artifacts
                .terminal_sessions
                .clone()
        };
        registry
            .create(CreateOptions {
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
                command: None,
                profile: None,
                env: Default::default(),
            })
            .expect("spawn control PTY");
        assert_eq!(registry.len(), 1, "one live PTY before close");

        // Closing the tenant reaps the PTY synchronously: the registry is
        // already drained on return, not eventually via the prune task. This
        // An explicit Disconnect must stop the script now.
        assert!(host
            .close_terminal_tenant("/control")
            .await
            .expect("close terminal tenant"));
        assert_eq!(registry.len(), 0, "PTY reaped on tenant close");

        // The prefix tore down cleanly and can be re-mounted at once.
        host.open_terminal_session(serve_config("/control"), None, None)
            .await
            .expect("remount after close");

        // An absent prefix is a no-op false, so Disconnect/Forget is
        // idempotent (a second teardown call doesn't error).
        assert!(!host
            .close_terminal_tenant("/absent")
            .await
            .expect("absent close is false"));
    }

    #[test]
    fn native_terminal_attached_unclaimed_exit_preserves_native_and_browser_rows() {
        use crate::terminal_sessions::WindowExit;
        for origin in [WindowOrigin::Native, WindowOrigin::Browser] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("windows.json");
            let windows = WindowRegistry::open(path.clone());
            let row = windows.create_with_origin(WindowKind::Terminal, None, origin);
            assert!(!terminal_window_exited(
                &windows,
                &row.window_id,
                "exited",
                1,
                WindowExit::Attached
            ));
            assert_eq!(
                windows.snapshot().len(),
                1,
                "an attached legacy viewer retains its row"
            );
            assert_eq!(WindowRegistry::open(path.clone()).snapshot().len(), 1);
            assert!(terminal_window_exited(
                &windows,
                &row.window_id,
                "exited",
                1,
                WindowExit::Detached
            ));
            assert!(
                WindowRegistry::open(path).snapshot().is_empty(),
                "detached legacy reaping still removes the row"
            );
        }
    }

    #[test]
    fn native_terminal_attached_claimed_exit_defers_and_persists() {
        use crate::terminal_sessions::WindowExit;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("windows.json");
        let windows = WindowRegistry::open(path.clone());
        let row = windows.create(WindowKind::Terminal, None);
        windows
            .claim_native_terminal(&row.window_id, "native")
            .unwrap();
        let exit = crate::windows::NativeTerminalExit {
            session: "shell".into(),
            generation: 2,
        };
        windows.set_native_terminal_session(&row.window_id, Some(exit.clone()));
        assert!(terminal_window_exited(
            &windows,
            &row.window_id,
            "shell",
            2,
            WindowExit::Attached
        ));
        assert_eq!(
            WindowRegistry::open(path).snapshot()[0]
                .native_terminal
                .as_ref()
                .unwrap()
                .pending,
            Some(exit)
        );
    }

    #[tokio::test]
    async fn terminal_pruner_persists_a_reaped_window() {
        let cfg = tempfile::tempdir().expect("config dir");
        let store = cfg.path().join("windows.json");
        let windows = Arc::new(WindowRegistry::open(store.clone()));
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        let host = Arc::new(WorkspaceHost::new(lib, fake_builder()));
        host.install_window_registry(Arc::clone(&windows), "local".into());
        host.open_terminal_session(serve_config("/reap"), None, None)
            .await
            .expect("shared terminal tenant");

        let window = windows.create(WindowKind::Terminal, None);
        assert!(WindowRegistry::open(store.clone())
            .snapshot()
            .iter()
            .any(|row| row.window_id == window.window_id));
        let registry = {
            let workspaces = host.workspaces.read().expect("host lock");
            workspaces
                .get("/reap")
                .expect("tenant mounted")
                .artifacts
                .terminal_sessions
                .clone()
        };
        let handle = registry
            .create(CreateOptions {
                size: PtySize {
                    rows: 24,
                    cols: 80,
                    pixel_width: 0,
                    pixel_height: 0,
                },
                tab_name: None,
                tab_group: None,
                window_id: Some(window.window_id.clone()),
                mcp_env: false,
                cwd: None,
                command: Some("exit 0".into()),
                profile: None,
                env: Default::default(),
            })
            .expect("terminal session");
        drop(handle);

        tokio::time::timeout(Duration::from_secs(30), async {
            while host.terminal_tenant_last_exit("/reap").is_none() {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("detached shell exited");

        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let pruner = Arc::clone(&registry).spawn_pruner(shutdown_rx);
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let persisted = WindowRegistry::open(store.clone())
                    .snapshot()
                    .iter()
                    .any(|row| row.window_id == window.window_id);
                if registry.is_empty() && !persisted {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("pruner reaped the session and saved the window removal");
        assert_eq!(registry.len(), 0, "exited session removed");
        assert!(!WindowRegistry::open(store)
            .snapshot()
            .iter()
            .any(|row| row.window_id == window.window_id));

        shutdown_tx.send(true).expect("stop pruner");
        pruner.await.expect("pruner task");
        host.close_terminal_tenant("/reap")
            .await
            .expect("close tenant");
    }

    #[tokio::test]
    async fn tenant_terminal_session_count_tracks_live_ptys() {
        let cfg = tempfile::tempdir().expect("config dir");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        let host = Arc::new(WorkspaceHost::new(lib, fake_builder()));
        host.open_terminal_session(serve_config("/count"), None, None)
            .await
            .expect("open terminal tenant");

        // A mounted tenant with no PTYs and an absent prefix both count zero.
        assert_eq!(host.tenant_terminal_session_count("/count"), 0);
        assert_eq!(host.tenant_terminal_session_count("/absent"), 0);

        // A live PTY lifts the count: this is what the off path consults to
        // refuse a terminal-killing unmount unless the caller forces it.
        let registry = {
            let workspaces = host.workspaces.read().expect("host lock");
            workspaces
                .get("/count")
                .expect("tenant mounted")
                .artifacts
                .terminal_sessions
                .clone()
        };
        registry
            .create(CreateOptions {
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
                command: None,
                profile: None,
                env: Default::default(),
            })
            .expect("spawn PTY");
        assert_eq!(host.tenant_terminal_session_count("/count"), 1);
    }

    #[tokio::test]
    async fn close_workspace_refuses_live_terminals_until_forced() {
        let cfg = tempfile::tempdir().expect("config dir");
        let root = tempfile::tempdir().expect("workspace");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        lib.register_workspace(root.path()).expect("register");
        let host = Arc::new(WorkspaceHost::new(lib, fake_builder()));
        host.open_registered_workspace(root.path(), serve_config("/ws"))
            .await
            .expect("open");

        let registry = {
            let workspaces = host.workspaces.read().expect("host lock");
            workspaces
                .get("/ws")
                .expect("workspace mounted")
                .artifacts
                .terminal_sessions
                .clone()
        };
        registry
            .create(CreateOptions {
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
                command: None,
                profile: None,
                env: Default::default(),
            })
            .expect("spawn PTY");

        assert_eq!(
            host.close_workspace("/ws", false).await.expect("close"),
            WorkspaceLifecycleOutcome::Refused {
                active_terminals: 1
            }
        );
        assert!(host.is_root_mounted(root.path()));
        assert_eq!(
            host.workspace_status(root.path()),
            (WorkspaceStatus::Running, None)
        );

        assert!(host
            .close_workspace("/ws", true)
            .await
            .expect("force close")
            .completed());
        assert!(!host.is_root_mounted(root.path()));
    }

    #[tokio::test]
    async fn remove_workspace_refuses_live_terminals_and_keeps_registration() {
        let cfg = tempfile::tempdir().expect("config dir");
        let root = tempfile::tempdir().expect("workspace");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        lib.register_workspace(root.path()).expect("register");
        let host = Arc::new(WorkspaceHost::new(lib.clone(), fake_builder()));
        host.open_registered_workspace(root.path(), serve_config("/ws"))
            .await
            .expect("open");

        let registry = {
            let workspaces = host.workspaces.read().expect("host lock");
            workspaces
                .get("/ws")
                .expect("workspace mounted")
                .artifacts
                .terminal_sessions
                .clone()
        };
        registry
            .create(CreateOptions {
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
                command: None,
                profile: None,
                env: Default::default(),
            })
            .expect("spawn PTY");

        assert_eq!(
            host.remove_workspace_for_root(root.path(), false)
                .await
                .expect("remove"),
            WorkspaceLifecycleOutcome::Refused {
                active_terminals: 1
            }
        );
        assert!(host.is_root_mounted(root.path()));
        assert!(
            host.library()
                .list_workspaces()
                .iter()
                .any(|ws| canonical_key(&ws.root_path) == canonical_key(root.path())),
            "refused remove keeps the registration"
        );

        assert!(host
            .remove_workspace_for_root(root.path(), true)
            .await
            .expect("force remove")
            .completed());
        assert!(host.library().list_workspaces().is_empty());
    }

    // Runs on Windows too since the library answers the startup DSR itself;
    // before that, ConPTY's own cursor-position query went unanswered in a
    // headless run and the spawned `exit 7` never started.
    #[tokio::test]
    async fn terminal_tenant_last_exit_reports_the_script_exit_code() {
        let cfg = tempfile::tempdir().expect("config dir");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        let host = Arc::new(WorkspaceHost::new(lib, fake_builder()));
        host.open_terminal_session(serve_config("/ctl"), None, None)
            .await
            .expect("open terminal tenant");

        // No PTY spawned yet (and an absent tenant): nothing has exited.
        assert!(host.terminal_tenant_last_exit("/ctl").is_none());
        assert!(host.terminal_tenant_last_exit("/absent").is_none());

        // A PTY that exits non-zero stands in for a FAILING connect script.
        let registry = {
            let workspaces = host.workspaces.read().expect("host lock");
            workspaces
                .get("/ctl")
                .expect("tenant mounted")
                .artifacts
                .terminal_sessions
                .clone()
        };
        registry
            .create(CreateOptions {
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
                command: Some("exit 7".to_string()),
                profile: None,
                env: Default::default(),
            })
            .expect("spawn exiting PTY");

        // Poll the exit code the way the desktop scrape loop would. The
        // ceiling is 30 seconds because PowerShell's cold start on a loaded
        // Windows runner takes several seconds before `exit` even runs. On
        // timeout the assertion carries the tenant scrollback, which is the
        // diagnosis: empty means the child never produced output, a shell
        // banner or prompt means it started and never ran the command.
        let mut exit = None;
        for _ in 0..1200 {
            if let Some(c) = host.terminal_tenant_last_exit("/ctl") {
                exit = Some(c);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert_eq!(
            exit,
            Some(TerminalExit::Code { code: 7 }),
            "the failing script's exit code surfaces; scrollback: {:?}",
            String::from_utf8_lossy(&host.terminal_tenant_scrollback("/ctl"))
        );
        assert!(host
            .close_terminal_tenant("/ctl")
            .await
            .expect("close tenant"));
        assert!(host.terminal_tenant_last_exit("/ctl").is_none());
    }

    // POSIX sh. The fake builder roots its registry at the mount's cwd and
    // applies the program, as chan-server's builder does, so this proves the
    // host front hands both through and reports the exit the desktop polls.
    #[cfg(unix)]
    #[tokio::test]
    async fn open_terminal_session_with_program_execs_in_cwd_and_reports_exit() {
        let cfg = tempfile::tempdir().expect("config dir");
        let cwd = tempfile::tempdir().expect("cwd");
        let cwd_path = cwd.path().canonicalize().expect("canonical cwd");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        let host = Arc::new(WorkspaceHost::new(lib, fake_builder()));
        let hosted = host
            .open_terminal_session_with_program(
                serve_config("/exec"),
                Some(crate::terminal_sessions::TenantProgram::Exec(
                    ["/bin/sh", "-c", "pwd; exit 7"]
                        .into_iter()
                        .map(std::ffi::OsString::from)
                        .collect(),
                )),
                Some(cwd_path.clone()),
            )
            .await
            .expect("open program tenant");
        assert_eq!(hosted.root, cwd_path, "the hosted root is the cwd");

        let registry = {
            let workspaces = host.workspaces.read().expect("host lock");
            workspaces
                .get("/exec")
                .expect("tenant mounted")
                .artifacts
                .terminal_sessions
                .clone()
        };
        registry
            .create(CreateOptions {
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
                command: None,
                profile: None,
                env: Default::default(),
            })
            .expect("spawn exec PTY");
        let mut exit = None;
        for _ in 0..400 {
            if let Some(c) = host.terminal_tenant_last_exit("/exec") {
                exit = Some(c);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        let scrollback =
            String::from_utf8_lossy(&host.terminal_tenant_scrollback("/exec")).into_owned();
        assert_eq!(
            exit,
            Some(TerminalExit::Code { code: 7 }),
            "the program's exit code surfaces; scrollback: {scrollback:?}"
        );
        assert!(
            scrollback.contains(&cwd_path.to_string_lossy().into_owned()),
            "the program started in the cwd: {scrollback:?}"
        );
        assert!(
            !scrollback.contains("/bin/sh"),
            "an exec program prints no banner: {scrollback:?}"
        );
        assert!(host
            .close_terminal_tenant("/exec")
            .await
            .expect("close tenant"));
        assert!(host.terminal_tenant_last_exit("/exec").is_none());
    }

    #[tokio::test]
    async fn open_terminal_session_with_program_refuses_empty_argv_and_relative_cwd() {
        let cfg = tempfile::tempdir().expect("config dir");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        let host = Arc::new(WorkspaceHost::new(lib, fake_builder()));
        let empty = host
            .open_terminal_session_with_program(
                serve_config("/exec"),
                Some(crate::terminal_sessions::TenantProgram::Exec(Vec::new())),
                None,
            )
            .await;
        assert!(
            matches!(empty, Err(Error::Config(_))),
            "an empty argv is a configuration error"
        );
        let relative = host
            .open_terminal_session_with_program(
                serve_config("/exec"),
                None,
                Some(PathBuf::from("relative/dir")),
            )
            .await;
        assert!(
            matches!(relative, Err(Error::Config(_))),
            "a relative cwd is a configuration error"
        );
        assert!(
            !host
                .workspaces
                .read()
                .expect("host lock")
                .contains_key("/exec"),
            "a refused mount leaves nothing behind"
        );
    }

    #[tokio::test]
    async fn cancel_all_reindex_is_safe_across_tenants() {
        let cfg = tempfile::tempdir().expect("config dir");
        let root_a = tempfile::tempdir().expect("workspace a");
        let root_b = tempfile::tempdir().expect("workspace b");
        std::fs::write(root_a.path().join("a.md"), "# A\n").expect("write a");
        std::fs::write(root_b.path().join("b.md"), "# B\n").expect("write b");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        lib.register_workspace(root_a.path()).expect("register a");
        lib.register_workspace(root_b.path()).expect("register b");
        let host = Arc::new(WorkspaceHost::new(lib, fake_builder()));
        host.open_registered_workspace(root_a.path(), serve_config("/a"))
            .await
            .expect("open a");
        host.open_registered_workspace(root_b.path(), serve_config("/b"))
            .await
            .expect("open b");
        // A terminal tenant has no workspace cell; cancelling must skip it
        // without panicking.
        host.open_terminal_session(serve_config("/term"), None, None)
            .await
            .expect("open terminal tenant");

        // Cancels every workspace tenant's indexer across the map.
        host.cancel_all_reindex();

        // Idempotent: still a no-op after a tenant is closed, and with an
        // empty map.
        assert!(host
            .close_workspace("/a", false)
            .await
            .expect("close a")
            .completed());
        host.cancel_all_reindex();
    }

    #[test]
    fn path_prefix_matching_uses_segment_boundaries() {
        assert!(path_matches_prefix("/workspace", "/workspace"));
        assert!(path_matches_prefix(
            "/workspace/api/workspace",
            "/workspace"
        ));
        assert!(!path_matches_prefix(
            "/driveway/api/workspace",
            "/workspace"
        ));
        assert!(path_matches_prefix("/anything", ""));
    }

    #[test]
    fn assemble_window_records_joins_registry_with_live_state() {
        let cfg = tempfile::tempdir().expect("config dir");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        let host = WorkspaceHost::new(lib, fake_builder());

        // No registry installed: the window set is empty.
        assert!(host.assemble_window_records().is_empty());

        // Install a registry + identity, then mint a terminal and an (unmounted)
        // workspace window.
        let store = tempfile::tempdir().expect("store dir");
        let registry = Arc::new(WindowRegistry::open(store.path().join("windows.json")));
        let term = registry.create(WindowKind::Terminal, None);
        let ws = registry.create(WindowKind::Workspace, Some("/tmp/notes".into()));
        host.install_window_registry(registry, "lib-abc".into());

        // The off (unmounted) workspace window is FILTERED out of the live feed:
        // its record is preserved on disk, hidden until the workspace is ON;
        // only the terminal shows.
        let records = host.assemble_window_records();
        assert_eq!(records.len(), 1, "off workspace filtered; terminal stays");
        assert!(
            !records.iter().any(|r| r.window_id == ws.window_id),
            "off workspace window is hidden from the live feed"
        );
        // The terminal row is stamped with the library id and persisted. No
        // terminal tenant is mounted here, so it has no live prefix/token and is
        // not connected; durable fields carry through. (When the shared tenant IS
        // mounted it resolves -- see
        // `assemble_resolves_a_terminal_window_to_the_shared_tenant`.)
        assert!(records
            .iter()
            .all(|r| r.library_id == "lib-abc" && r.persisted));
        let term_rec = records
            .iter()
            .find(|r| r.window_id == term.window_id)
            .expect("terminal row");
        assert_eq!(term_rec.kind, WindowKind::Terminal);
        assert_eq!(term_rec.prefix, "");
        assert_eq!(term_rec.token, "");
        assert!(!term_rec.connected);
        assert_eq!(term_rec.title, term.title);
    }

    #[tokio::test]
    async fn managed_window_membership_checks_library_and_serving_tenant() {
        let cfg = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        let registered_root = lib.register_workspace(root.path()).unwrap().root_path;
        let host = WorkspaceHost::new(lib, fake_builder());
        assert!(host.managed_window_exists("local", "/term", "w").is_err());
        assert!(host
            .managed_window_exists("lib-test", "/term", "w")
            .is_err());
        let registry = Arc::new(WindowRegistry::open(cfg.path().join("windows.json")));
        let term = registry.create(WindowKind::Terminal, None);
        let workspace = registry.create(
            WindowKind::Workspace,
            Some(registered_root.to_string_lossy().into_owned()),
        );
        host.install_window_registry(registry.clone(), "lib-test".into());
        assert!(host
            .managed_window_exists("lib-test", "/term", &term.window_id)
            .is_err());
        assert!(host
            .managed_window_exists("lib-test", "/ws", &workspace.window_id)
            .is_err());
        host.open_terminal_session(serve_config("/term"), None, None)
            .await
            .unwrap();
        host.open_registered_workspace(root.path(), serve_config("/ws"))
            .await
            .unwrap();
        for (row, owner, wrong) in [(&term, "/term", "/ws"), (&workspace, "/ws", "/term")] {
            assert!(host
                .managed_window_exists("lib-test", owner, &row.window_id)
                .unwrap());
            assert!(!host
                .managed_window_exists("lib-other", owner, &row.window_id)
                .unwrap());
            assert!(!host
                .managed_window_exists("lib-test", wrong, &row.window_id)
                .unwrap());
        }
        // tmux -CC control windows keep their ordinary serving tenant.
        // Unlike devserver connect controls, they have no control_tenants row.
        for (kind, path, owner, wrong) in [
            (WindowKind::Terminal, None, "/term", "/ws"),
            (
                WindowKind::Workspace,
                Some(registered_root.to_string_lossy().into_owned()),
                "/ws",
                "/term",
            ),
        ] {
            let control = registry.create_tmux_control_window(kind, path, "term-cc", "tmux -CC");
            for remark in [false, true] {
                if remark {
                    registry.release_tmux_control(&control.window_id).unwrap();
                    assert!(registry.mark_tmux_control(
                        &control.window_id,
                        "term-cc-2",
                        "tmux -CC again"
                    ));
                }
                assert!(host
                    .managed_window_exists("lib-test", owner, &control.window_id)
                    .unwrap());
                assert!(!host
                    .managed_window_exists("lib-test", wrong, &control.window_id)
                    .unwrap());
                assert!(!host
                    .managed_window_exists("lib-other", owner, &control.window_id)
                    .unwrap());
            }
        }
        assert!(!host
            .managed_window_exists("lib-test", "/term", "w-absent")
            .unwrap());
        assert!(host.discard_window(&term.window_id).unwrap());
        assert!(!host
            .managed_window_exists("lib-test", "/term", &term.window_id)
            .unwrap());
    }

    #[tokio::test]
    async fn control_window_mints_under_foreign_id_resolves_local_tenant_and_reaps() {
        let cfg = tempfile::tempdir().expect("config dir");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        let host = WorkspaceHost::new(lib, fake_builder());
        let store = tempfile::tempdir().expect("store dir");
        host.install_window_registry(
            Arc::new(WindowRegistry::open(store.path().join("windows.json"))),
            "local".into(),
        );

        // Mount the LOCAL control tenant (the connect script lives here), then
        // mint the control window tagged with the FOREIGN devserver library_id.
        host.open_terminal_session_with_command(
            serve_config("/control-0"),
            Some("sleep 30".into()),
            None,
        )
        .await
        .expect("mount control tenant");
        let rec = host
            .mint_control_window(
                "control-terminal-ds1".into(),
                "lib-remote".into(),
                "/control-0".into(),
            )
            .expect("mint control window");
        assert!(rec.control);
        assert!(!rec.persisted, "control window is transient");
        assert_eq!(
            rec.holders,
            Some(Vec::new()),
            "a minted control window does not list its holders, none yet"
        );
        assert_eq!(
            rec.library_id, "lib-remote",
            "grouped under the FOREIGN devserver id, not the host's local id"
        );
        assert_eq!(
            rec.prefix, "/control-0",
            "session resolves to the LOCAL control tenant (open routing keys off control)"
        );

        // It rides assemble from the REGISTRY (not desktop synthesis), under the
        // foreign id, alongside the host's own "local" rows.
        let records = host.assemble_window_records();
        let c = records
            .iter()
            .find(|r| r.window_id == "control-terminal-ds1")
            .expect("control row in the feed");
        assert!(c.control && c.library_id == "lib-remote" && !c.persisted);
        assert!(host
            .managed_window_exists("local", "/control-0", &rec.window_id)
            .unwrap());
        assert!(!host
            .managed_window_exists("lib-remote", "/control-0", &rec.window_id)
            .unwrap());
        assert!(!host
            .managed_window_exists("local", "/other", &rec.window_id)
            .unwrap());

        // Reap (server-side, on PTY exit): the row leaves the feed AND the control
        // tenant is unmounted (a second close is the idempotent no-op).
        assert!(host.reap_control_window("control-terminal-ds1").await);
        assert!(
            !host
                .assemble_window_records()
                .iter()
                .any(|r| r.window_id == "control-terminal-ds1"),
            "control row reaped from the feed"
        );
        assert!(
            !host
                .close_terminal_tenant("/control-0")
                .await
                .expect("close is idempotent"),
            "reap already unmounted the control tenant"
        );
    }

    #[tokio::test]
    async fn assemble_resolves_a_terminal_window_to_the_shared_tenant() {
        let cfg = tempfile::tempdir().expect("config dir");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        let host = WorkspaceHost::new(lib, fake_builder());

        // Mount the shared terminal tenant (records its prefix), install a
        // registry, then mint a terminal window.
        host.open_terminal_session(serve_config("/terminal"), None, None)
            .await
            .expect("open terminal session");
        let store = tempfile::tempdir().expect("store dir");
        let registry = Arc::new(WindowRegistry::open(store.path().join("windows.json")));
        let term = registry.create(WindowKind::Terminal, None);
        host.install_window_registry(registry, "local".into());

        // The terminal window resolves to the shared tenant's prefix so the
        // desktop watcher can open it. (token is empty here only because the test
        // serve_config sets no_token; in production the tenant carries a token so
        // should_show opens the window.)
        let records = host.assemble_window_records();
        let term_rec = records
            .iter()
            .find(|r| r.window_id == term.window_id)
            .expect("terminal row");
        assert_eq!(
            term_rec.prefix, "/terminal",
            "terminal resolves to the shared tenant prefix",
        );
        assert!(
            !term_rec.connected,
            "no live /ws socket for this window yet"
        );
    }

    #[test]
    fn mint_and_discard_window_round_trip() {
        // Minting before a registry is installed is an error, not a panic.
        let cfg = tempfile::tempdir().expect("config dir");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        let no_reg = WorkspaceHost::new(lib, fake_builder());
        assert!(no_reg.mint_window(WindowKind::Terminal, None).is_err());

        let cfg2 = tempfile::tempdir().expect("config dir");
        let lib2 = Library::open_at(cfg2.path().join("config.toml")).expect("library");
        let host = WorkspaceHost::new(lib2, fake_builder());
        let store = tempfile::tempdir().expect("store dir");
        let registry = Arc::new(WindowRegistry::open(store.path().join("windows.json")));
        host.install_window_registry(registry, "lib-mint".into());

        // Mint returns the assembled record, and the row lands in the feed.
        let term = host
            .mint_window(WindowKind::Terminal, None)
            .expect("mint terminal");
        assert_eq!(term.kind, WindowKind::Terminal);
        assert_eq!(term.library_id, "lib-mint");
        assert!(term.persisted);
        assert_eq!(
            term.holders,
            Some(Vec::new()),
            "a minted window does not list its holders, none yet"
        );
        let ws = host
            .mint_window(WindowKind::Workspace, Some("/tmp/notes".into()))
            .expect("mint workspace");
        assert_eq!(ws.workspace_path.as_deref(), Some("/tmp/notes"));

        // The terminal lands in the live feed. The unmounted workspace window is
        // minted + persisted but FILTERED out until its workspace is on, so
        // the feed shows only the terminal.
        let ids: Vec<String> = host
            .assemble_window_records()
            .into_iter()
            .map(|r| r.window_id)
            .collect();
        assert_eq!(ids, vec![term.window_id.clone()]);

        // Discard drops the row and reports it existed; a second discard is a
        // no-op (the handler's 404 path), as is an unknown id.
        assert!(host.discard_window(&term.window_id).expect("discard"));
        assert!(!host.discard_window(&term.window_id).expect("re-discard"));
        assert!(!host.discard_window("w-doesnotexist0000").expect("unknown"));

        // Feed now empty: the terminal is discarded and the off workspace window
        // is still filtered. Its record nonetheless persists -- discarding it
        // (the FORGET-style explicit discard) returns true the first time.
        assert!(host.assemble_window_records().is_empty());
        assert!(host.discard_window(&ws.window_id).expect("discard ws"));
        assert!(!host.discard_window(&ws.window_id).expect("re-discard ws"));
    }

    #[test]
    fn first_open_mints_one_terminal_sets_marker_and_persists() {
        // (a) First open on an empty, unmarked registry mints exactly one
        // Terminal window, sets the marker, and persists both.
        let cfg = tempfile::tempdir().expect("config dir");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        let host = WorkspaceHost::new(lib, fake_builder());
        let store = tempfile::tempdir().expect("store dir");
        let store_path = store.path().join("windows.json");
        let registry = Arc::new(WindowRegistry::open(store_path.clone()));
        host.install_window_registry(registry, "lib-fo".into());

        let minted = host
            .ensure_first_open_terminal()
            .expect("first open")
            .expect("mints exactly one terminal");
        assert_eq!(minted.kind, WindowKind::Terminal);
        let records = host.assemble_window_records();
        assert_eq!(records.len(), 1, "exactly one window after first open");
        assert_eq!(records[0].kind, WindowKind::Terminal);

        // The marker and the window both persist: a fresh registry over the
        // same store sees the window AND the marker set, so a re-run mints none.
        let reopened = WindowRegistry::open(store_path);
        assert!(reopened.first_open_done(), "marker persisted");
        assert_eq!(reopened.snapshot().len(), 1, "window persisted");

        // Calling first-open again on the same host mints nothing (marker set).
        assert!(host
            .ensure_first_open_terminal()
            .expect("re-open")
            .is_none());
        assert_eq!(host.assemble_window_records().len(), 1, "still one window");
    }

    #[test]
    fn first_open_after_marker_and_emptied_registry_mints_none() {
        // (b) The close→reopen rule: once the marker is set, an emptied registry
        // does NOT re-mint, even though it is empty again. Simulate the user
        // having closed their only terminal: marker set, no windows.
        let cfg = tempfile::tempdir().expect("config dir");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        let host = WorkspaceHost::new(lib, fake_builder());
        let store = tempfile::tempdir().expect("store dir");
        let registry = Arc::new(WindowRegistry::open(store.path().join("windows.json")));
        registry.mark_first_open_done();
        assert!(registry.is_empty());
        host.install_window_registry(registry, "lib-emptied".into());

        assert!(
            host.ensure_first_open_terminal().expect("open").is_none(),
            "marker set + empty registry → no re-mint"
        );
        assert!(
            host.assemble_window_records().is_empty(),
            "still no windows"
        );
    }

    #[test]
    fn first_open_with_existing_windows_mints_none() {
        // (c) A registry that already has windows (a fresh library whose boot
        // restored a turned-on workspace, say) gets no extra terminal.
        let cfg = tempfile::tempdir().expect("config dir");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        let host = WorkspaceHost::new(lib, fake_builder());
        let store = tempfile::tempdir().expect("store dir");
        let registry = Arc::new(WindowRegistry::open(store.path().join("windows.json")));
        registry.create(WindowKind::Workspace, Some("/tmp/notes".into()));
        assert!(!registry.first_open_done(), "unmarked, but non-empty");
        host.install_window_registry(registry, "lib-haswins".into());

        assert!(
            host.ensure_first_open_terminal().expect("open").is_none(),
            "non-empty registry → no first-open mint"
        );
        // The pre-existing workspace is unmounted, so its window is filtered from
        // the live feed; crucially, NO first-open terminal was minted into it.
        assert!(
            !host
                .assemble_window_records()
                .iter()
                .any(|r| r.kind == WindowKind::Terminal),
            "no first-open terminal was minted"
        );
    }

    #[test]
    fn first_open_without_registry_is_a_noop() {
        // No registry installed: first-open mints nothing rather than erroring.
        let cfg = tempfile::tempdir().expect("config dir");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        let host = WorkspaceHost::new(lib, fake_builder());
        assert!(host
            .ensure_first_open_terminal()
            .expect("noop without registry")
            .is_none());
    }

    #[tokio::test]
    async fn discard_window_deletes_the_durable_workspace_session_blob() {
        // P1a: a registry discard is the single authoritative cleanup -- it also
        // deletes the durable workspace session/layout blob, so a non-SPA
        // discard (one that never sends `DELETE /api/session`) never orphans
        // `<chan_home>/workspaces/<metadata_key>/sessions/<id>` on disk.
        let cfg = tempfile::tempdir().expect("config dir");
        let root = tempfile::tempdir().expect("workspace");
        std::fs::write(root.path().join("a.md"), "# A\n").expect("write a");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        lib.register_workspace(root.path()).expect("register");
        let host = Arc::new(WorkspaceHost::new(lib.clone(), fake_builder()));
        host.open_registered_workspace(root.path(), serve_config("/a"))
            .await
            .expect("open");

        let store = tempfile::tempdir().expect("store dir");
        let registry = Arc::new(WindowRegistry::open(store.path().join("windows.json")));
        host.install_window_registry(registry, "lib-blob".into());
        let win = host
            .mint_window(
                WindowKind::Workspace,
                Some(root.path().to_string_lossy().into_owned()),
            )
            .expect("mint workspace window");

        // Reach the tenant's real workspace and write the durable layout blob
        // keyed by the window id (what the SPA would PUT).
        let workspace = {
            let tenants = host.workspaces.read().unwrap();
            tenants
                .values()
                .next()
                .expect("workspace tenant")
                .artifacts
                .cell
                .workspace()
                .expect("real workspace handle")
        };
        workspace
            .put_session(&win.window_id, b"{\"layout\":1}")
            .expect("put session blob");
        assert!(
            workspace
                .get_session(&win.window_id)
                .expect("get")
                .is_some(),
            "blob must exist before discard"
        );

        assert!(host.discard_window(&win.window_id).expect("discard"));

        assert!(
            workspace
                .get_session(&win.window_id)
                .expect("get")
                .is_none(),
            "discard_window must delete the durable session blob"
        );
    }

    #[tokio::test]
    async fn discard_window_fires_the_terminal_blob_reaper() {
        // P1b: discard runs the installed blob reaper so a discarded terminal
        // window's durable layout blob (the chan-server `terminal_blob`, which
        // the host cannot reach directly) is dropped too -- the standalone-
        // terminal analogue of the workspace session-blob delete above.
        let cfg = tempfile::tempdir().expect("config dir");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        let host = Arc::new(WorkspaceHost::new(lib, fake_builder()));
        host.open_terminal_session(serve_config("/api/terminal"), None, None)
            .await
            .expect("mount shared terminal tenant");
        // Record what the blob reaper is asked to delete (chan-server installs the
        // real one; here we stub it on the shared terminal tenant's registry).
        let reaped: Arc<std::sync::Mutex<Vec<String>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        {
            let tenants = host.workspaces.read().unwrap();
            let sink = Arc::clone(&reaped);
            tenants
                .values()
                .next()
                .expect("shared terminal tenant")
                .artifacts
                .terminal_sessions
                .install_blob_reaper(crate::terminal_sessions::BlobReaper::new(
                    move |window_id: &str| {
                        sink.lock().unwrap().push(window_id.to_string());
                    },
                ));
        }
        let store = tempfile::tempdir().expect("store dir");
        let registry = Arc::new(WindowRegistry::open(store.path().join("windows.json")));
        host.install_window_registry(registry, "local".into());
        let rec = host
            .mint_window(WindowKind::Terminal, None)
            .expect("mint terminal");

        assert!(host.discard_window(&rec.window_id).expect("discard"));
        assert_eq!(*reaped.lock().unwrap(), vec![rec.window_id.clone()]);
    }

    #[tokio::test]
    async fn a_burst_of_routed_opens_fills_one_window() {
        // The window a routed open mints has no socket for a second or two,
        // and the next `cs open` of a loop arrives long before it connects. A
        // liveness-only pick would mint a window per file, which is what this
        // remembers not to do.
        let cfg = tempfile::tempdir().expect("config dir");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        let host = Arc::new(WorkspaceHost::new(lib, fake_builder()));
        host.open_terminal_session(serve_config("/api/terminal"), None, None)
            .await
            .expect("mount shared terminal tenant");
        let store = tempfile::tempdir().expect("store dir");
        let registry = Arc::new(WindowRegistry::open(store.path().join("windows.json")));
        host.install_window_registry(registry.clone(), "local".into());

        // Nothing open yet: the first routed open has to mint.
        assert_eq!(host.select_standalone_window(), None);
        let first = host
            .mint_window(WindowKind::Terminal, None)
            .expect("mint")
            .window_id;
        host.remember_routed_standalone(&first);

        // The next open lands in that same window even though it never
        // connected, and even with a second (also disconnected) window around.
        let _second = host.mint_window(WindowKind::Terminal, None).expect("mint");
        assert_eq!(host.select_standalone_window(), Some(first.clone()));

        // A window that leaves the registry stops winning: the pick falls back
        // rather than routing into a row that no longer exists.
        registry.remove(&first);
        assert_eq!(host.select_standalone_window(), None);
    }

    #[tokio::test]
    async fn routed_open_only_raises_for_explicit_focus() {
        struct RoutedFiles;

        impl crate::tenant::StandaloneFiles for RoutedFiles {
            fn open_frame(
                &self,
                window_id: &str,
                requested: &Path,
                _missing: MissingPath,
                focus: bool,
            ) -> Result<crate::tenant::StandaloneOpenFrame, String> {
                Ok(crate::tenant::StandaloneOpenFrame {
                    frame: serde_json::json!({
                        "type": "window_command",
                        "window_id": window_id,
                        "command": "open_file",
                        "focus": focus,
                    })
                    .to_string(),
                    path: requested.to_string_lossy().into_owned(),
                })
            }

            fn term_new_frame(&self, _window_id: &str, _cwd: &Path) -> Result<String, String> {
                unreachable!("this test only opens files")
            }
        }

        let cfg = tempfile::tempdir().expect("config dir");
        let file = cfg.path().join("note.md");
        std::fs::write(&file, "hello").expect("note");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        let (window_ops, mut rx) = tokio::sync::mpsc::channel(4);
        let bridge = DesktopBridge {
            window_ops: Some(window_ops),
            ..DesktopBridge::default()
        };
        let host = Arc::new(WorkspaceHost::with_desktop_bridge(
            lib,
            bridge,
            fake_builder(),
        ));
        host.open_terminal_session(serve_config("/api/terminal"), None, None)
            .await
            .expect("terminal tenant");
        let prefix = host.terminal_tenant_prefix.get().expect("terminal prefix");
        host.workspaces
            .write()
            .expect("workspaces")
            .get_mut(prefix)
            .expect("terminal runtime")
            .artifacts
            .standalone_files = Some(Arc::new(RoutedFiles));
        let registry = Arc::new(WindowRegistry::open(cfg.path().join("windows.json")));
        host.install_window_registry(registry, "local".into());

        let background = tokio::time::timeout(
            Duration::from_secs(1),
            host.open_in_standalone_window_as(
                &file,
                WindowOrigin::Browser,
                MissingPath::Refuse,
                false,
            ),
        )
        .await
        .expect("background open timed out")
        .expect("background open");
        assert!(background.minted);
        assert!(background.open_in_browser.is_some());
        assert!(!host
            .window_registry()
            .expect("window registry")
            .requests_initial_focus(&background.window_id));
        assert!(
            rx.try_recv().is_err(),
            "background open requested an OS raise"
        );
        let parked = host.test_take_parked_window_commands(&background.window_id);
        assert_eq!(parked.len(), 1);
        let frame: serde_json::Value = serde_json::from_str(&parked[0]).expect("frame");
        assert_eq!(frame["focus"], false);

        let retry = host
            .open_in_standalone_window_as(&file, WindowOrigin::Browser, MissingPath::Refuse, false)
            .await
            .expect("background retry");
        assert!(!retry.minted);
        assert_eq!(retry.window_id, background.window_id);
        assert!(
            retry.open_in_browser.is_some(),
            "an unheld reused window needs a browser offer"
        );
        assert!(!host
            .window_registry()
            .expect("window registry")
            .requests_initial_focus(&retry.window_id));
        let _ = host.test_take_parked_window_commands(&retry.window_id);

        let reply = tokio::spawn(async move {
            match rx.recv().await.expect("focused open op") {
                crate::desktop_window_ops::DesktopWindowOp::Open { id, reply } => {
                    reply.send(Ok(())).expect("reply sent");
                    id
                }
                op => panic!("unexpected op {op:?}"),
            }
        });
        let focused = host
            .open_in_standalone_window_as(&file, WindowOrigin::Browser, MissingPath::Refuse, true)
            .await
            .expect("focused open");
        assert_eq!(focused.window_id, background.window_id);
        assert!(focused.open_in_browser.is_some());
        assert_eq!(reply.await.expect("op task"), background.window_id);
        assert!(host
            .window_registry()
            .expect("window registry")
            .requests_initial_focus(&focused.window_id));
        let parked = host.test_take_parked_window_commands(&focused.window_id);
        assert_eq!(parked.len(), 1);
        let frame: serde_json::Value = serde_json::from_str(&parked[0]).expect("frame");
        assert_eq!(frame["focus"], true);

        let prefix = host.terminal_tenant_prefix.get().expect("prefix");
        let _live = host
            .test_connect_window_presence(prefix, &focused.window_id)
            .expect("presence");
        let held = host
            .open_in_standalone_window_as(&file, WindowOrigin::Browser, MissingPath::Refuse, false)
            .await
            .expect("held open");
        assert!(
            held.open_in_browser.is_none(),
            "a held window needs no new browser offer"
        );
        host.discard_window(&held.window_id)
            .expect("discard reused window");
        let focused_mint = host
            .open_in_standalone_window_as(&file, WindowOrigin::Browser, MissingPath::Refuse, true)
            .await
            .expect("focused mint");
        assert!(focused_mint.minted);
        assert_ne!(focused_mint.window_id, held.window_id);
        assert!(host
            .window_registry()
            .expect("window registry")
            .requests_initial_focus(&focused_mint.window_id));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn fdstore_skip_cleanup_reaps_only_terminal_windows() {
        let cfg = tempfile::tempdir().expect("config dir");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        let host = Arc::new(WorkspaceHost::new(lib, fake_builder()));
        host.open_terminal_session(serve_config("/api/terminal"), None, None)
            .await
            .expect("mount shared terminal tenant");

        let reaped: Arc<std::sync::Mutex<Vec<String>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        {
            let tenants = host.workspaces.read().unwrap();
            let sink = Arc::clone(&reaped);
            tenants
                .values()
                .next()
                .expect("shared terminal tenant")
                .artifacts
                .terminal_sessions
                .install_blob_reaper(crate::terminal_sessions::BlobReaper::new(
                    move |window_id: &str| {
                        sink.lock().unwrap().push(window_id.to_string());
                    },
                ));
        }

        let store = tempfile::tempdir().expect("store dir");
        let registry = Arc::new(WindowRegistry::open(store.path().join("windows.json")));
        host.install_window_registry(registry.clone(), "local".into());
        let term = host
            .mint_window(WindowKind::Terminal, None)
            .expect("mint terminal");
        let workspace = host
            .mint_window(WindowKind::Workspace, Some("/tmp/fdstore-notes".into()))
            .expect("mint workspace");
        let skipped = vec![
            crate::terminal_sessions::FdStoreSkippedSession {
                tenant_prefix: "/api/terminal".into(),
                session_id: "s-term".into(),
                window_id: Some(term.window_id.clone()),
                child_pid: Some(4242),
                reason: "fd was not inherited".into(),
            },
            crate::terminal_sessions::FdStoreSkippedSession {
                tenant_prefix: "/workspace".into(),
                session_id: "s-workspace".into(),
                window_id: Some(workspace.window_id.clone()),
                child_pid: Some(4243),
                reason: "fd was not inherited".into(),
            },
        ];
        let cleanup = host.cleanup_skipped_fdstore_sessions(&skipped);

        assert!(cleanup.iter().any(|line| line.contains(&term.window_id)));
        let rows = registry.snapshot();
        assert!(!rows.iter().any(|row| row.window_id == term.window_id));
        assert!(rows.iter().any(|row| row.window_id == workspace.window_id));
        assert_eq!(*reaped.lock().unwrap(), vec![term.window_id.clone()]);

        let term2 = host
            .mint_window(WindowKind::Terminal, None)
            .expect("mint second terminal");
        let cleanup = host.cleanup_fdstore_metadata_loss_terminal_windows();
        assert!(cleanup.iter().any(|line| line.contains(&term2.window_id)));
        let rows = registry.snapshot();
        assert!(!rows.iter().any(|row| row.window_id == term2.window_id));
        assert!(rows.iter().any(|row| row.window_id == workspace.window_id));
    }

    #[tokio::test]
    async fn terminal_window_persists_in_shared_tenant_uniformly() {
        // A Terminal window's session lives in the shared terminal tenant and is
        // auto-opened (it never PUTs a layout blob), so every library marks it
        // persisted at mint -- local and devserver alike, no library_id branch  --
        // and the orphan-grace pruner spares its session on a disconnect. Returns
        // whether the minted terminal window is persisted in the shared tenant.
        async fn mint_terminal_marks_persisted(library_id: &str) -> bool {
            let cfg = tempfile::tempdir().expect("config dir");
            let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
            let host = Arc::new(WorkspaceHost::new(lib, fake_builder()));
            // Mount the shared terminal tenant (records terminal_tenant_prefix),
            // matching the devserver startup path.
            host.open_terminal_session(serve_config("/api/terminal"), None, None)
                .await
                .expect("mount shared terminal tenant");
            let store = tempfile::tempdir().expect("store dir");
            let registry = Arc::new(WindowRegistry::open(store.path().join("windows.json")));
            host.install_window_registry(registry, library_id.into());
            let rec = host
                .mint_window(WindowKind::Terminal, None)
                .expect("mint terminal");
            // The shared terminal tenant is the only mount; inspect its registry.
            // Bind the read guard so it drops before `host` at fn end.
            let tenants = host.workspaces.read().unwrap();
            tenants
                .values()
                .next()
                .expect("shared terminal tenant")
                .artifacts
                .terminal_sessions
                .is_window_persisted(&rec.window_id)
        }

        assert!(
            mint_terminal_marks_persisted("lib-test").await,
            "devserver terminal window must be persisted in the shared terminal tenant"
        );
        assert!(
            mint_terminal_marks_persisted("local").await,
            "local terminal window must ALSO be persisted (uniform, no library_id branch)"
        );
    }

    /// A fixed-value `LocalColorStore` for the `pane_color` resolution test.
    struct FixedLocalColor(Option<String>);
    impl LocalColorStore for FixedLocalColor {
        fn get(&self) -> Option<String> {
            self.0.clone()
        }
        fn set(&self, _color: Option<String>) -> Result<(), String> {
            Ok(())
        }
    }

    /// A `DevserverFeedSource` that resolves one library's colour through
    /// `pane_color`; windows/workspaces are inert (unused by this test).
    struct FixedFeed {
        library_id: String,
        color: String,
        tmux: Mutex<Vec<TmuxConnectionRecord>>,
    }
    impl DevserverFeedSource for FixedFeed {
        fn tmux_connections(&self) -> Vec<TmuxConnectionRecord> {
            self.tmux.lock().unwrap().clone()
        }
        fn windows(&self) -> Vec<WindowRecord> {
            Vec::new()
        }
        fn workspaces(&self) -> Vec<LauncherWorkspace> {
            Vec::new()
        }
        fn pane_color(&self, library_id: &str) -> Option<String> {
            (library_id == self.library_id).then(|| self.color.clone())
        }
    }

    #[test]
    fn pane_color_resolves_local_from_store_and_devserver_from_feed() {
        let cfg = tempfile::tempdir().expect("config dir");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        let host = WorkspaceHost::new(lib, fake_builder());

        // Nothing installed: every lookup is the default accent (None).
        assert_eq!(host.pane_color("local"), None);
        assert_eq!(host.pane_color("lib-abc"), None);

        host.install_local_color_store(Arc::new(FixedLocalColor(Some("#111".into()))));
        host.install_devserver_feed(Arc::new(FixedFeed {
            library_id: "lib-abc".into(),
            color: "#abc".into(),
            tmux: Mutex::default(),
        }));

        // "local" → the local-colour store; a devserver lib id → that devserver's
        // own colour, surfaced through the feed (NOT a desktop-side field).
        assert_eq!(host.pane_color("local"), Some("#111".into()));
        assert_eq!(host.pane_color("lib-abc"), Some("#abc".into()));
        // An unknown devserver library id falls back to the default accent.
        assert_eq!(host.pane_color("lib-missing"), None);
    }

    #[test]
    fn tmux_connections_merge_local_and_fed_records_and_follow_feed_removal() {
        let cfg = tempfile::tempdir().expect("config dir");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        let host = WorkspaceHost::new(lib, fake_builder());
        let remote: TmuxConnectionRecord = serde_json::from_value(serde_json::json!({
            "connection": "term-remote", "library_id": "lib-remote",
            "origin": {"program": "tmux", "command": "tmux -CC", "local": true},
            "version": "3.5a", "session": {"id": "$0", "name": "work"},
            "windows": [], "window_cap": 8, "errors": ["fixture error"],
            "control_window": "remote-control"
        }))
        .unwrap();
        let feed = Arc::new(FixedFeed {
            library_id: "lib-remote".into(),
            color: "#abc".into(),
            tmux: Mutex::new(vec![remote.clone()]),
        });
        host.install_devserver_feed(feed.clone());
        assert_eq!(
            host.tmux_connections(),
            vec![remote.clone()],
            "remote-only host"
        );

        let local = TmuxConnectionRecord {
            connection: "term-local".into(),
            library_id: "local".into(),
            control_window: "local-control".into(),
            ..remote.clone()
        };
        let registry = Arc::new(WindowRegistry::open(cfg.path().join("windows.json")));
        registry.set_tmux_connection(local.clone());
        host.install_window_registry(registry, "local".into());
        assert_eq!(host.tmux_connections(), vec![local.clone(), remote]);
        feed.tmux.lock().unwrap().clear();
        assert_eq!(
            host.tmux_connections(),
            vec![local],
            "feed removal preserves local connections"
        );
    }

    #[cfg(target_os = "linux")]
    mod fdstore_host {
        use super::*;
        use crate::terminal_sessions::{
            CreateOptions, FdStorePark, FdStoreParker, Registry as TerminalRegistry,
        };
        use portable_pty::PtySize;

        #[derive(Default)]
        struct HostProbeState {
            host: std::sync::Mutex<Option<Arc<WorkspaceHost>>>,
            calls: std::sync::Mutex<Vec<String>>,
            snapshot_seen: std::sync::Mutex<Vec<String>>,
        }

        #[derive(Clone, Default)]
        struct HostProbePark(Arc<HostProbeState>);

        impl HostProbePark {
            fn parker(&self) -> FdStoreParker {
                FdStoreParker::new(self.clone())
            }

            fn calls(&self) -> Vec<String> {
                self.0.calls.lock().unwrap().clone()
            }
        }

        impl FdStorePark for HostProbePark {
            fn park(&self, fds: &[(&str, std::os::fd::BorrowedFd<'_>)]) -> bool {
                // The devserver commit path: snapshot HOST-wide from inside
                // the hook. This re-enters both the workspaces RwLock and
                // the registry sessions mutex, so completing at all proves
                // the caller holds neither.
                if let Some(host) = self.0.host.lock().unwrap().clone() {
                    let seen: Vec<String> = host
                        .fdstore_manifest_sessions()
                        .into_iter()
                        .map(|entry| entry.fd_name)
                        .collect();
                    self.0.snapshot_seen.lock().unwrap().extend(seen);
                }
                // The PTY master is first; a ring file may follow it.
                let fd_name = fds[0].0;
                self.0.calls.lock().unwrap().push(format!("park:{fd_name}"));
                true
            }

            fn unpark(&self, fd_names: &[&str]) {
                let fd_name = fd_names[0];
                self.0
                    .calls
                    .lock()
                    .unwrap()
                    .push(format!("unpark:{fd_name}"));
            }

            fn adopt(&self, _fd_name: &str) -> bool {
                true
            }

            fn changed(&self) {
                self.0.calls.lock().unwrap().push("changed".to_string());
            }
        }

        fn host_with_terminal_runtime() -> (Arc<WorkspaceHost>, Arc<TerminalRegistry>) {
            let cfg = tempfile::tempdir().expect("config dir");
            let library = Library::open_at(cfg.path().join("config.toml")).expect("library");
            std::mem::forget(cfg);
            let host = Arc::new(WorkspaceHost::new(library, fake_builder()));
            let artifacts = fake_artifacts(Router::new(), Arc::new(FakeTerminalCell));
            let registry = artifacts.terminal_sessions.clone();
            let canonical_root = canonical_key(Path::new("/"));
            host.workspaces.write().expect("host map").insert(
                "/terminal".to_string(),
                HostedWorkspaceRuntime {
                    clear_started: false,
                    mount_identity: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    holds_workspace: false,
                    workspace_metadata_key: None,
                    root: PathBuf::from("/"),
                    canonical_root,
                    handle: ServeHandle {
                        addr: ([127, 0, 0, 1], 0).into(),
                        prefix: "/terminal".to_string(),
                        token: None,
                    },
                    artifacts,
                },
            );
            (host, registry)
        }

        fn windowed_opts(window_id: &str, command: Option<&str>) -> CreateOptions {
            CreateOptions {
                size: PtySize {
                    rows: 24,
                    cols: 80,
                    pixel_width: 0,
                    pixel_height: 0,
                },
                tab_name: None,
                tab_group: None,
                window_id: Some(window_id.to_string()),
                mcp_env: false,
                cwd: Some(std::env::temp_dir()),
                command: command.map(str::to_string),
                env: Default::default(),
                profile: None,
            }
        }

        #[test]
        fn manifest_directory_uses_the_runtime_canonical_root() {
            use crate::terminal_sessions::{CloseReason, RegistryConfig};

            let cfg = tempfile::tempdir().expect("root parent");
            let real = cfg.path().join("real");
            let nested = real.join("nested");
            std::fs::create_dir_all(&nested).expect("nested directory");
            let canonical_nested = nested.canonicalize().expect("canonical nested directory");
            let link = cfg.path().join("link");
            std::os::unix::fs::symlink(&real, &link).expect("root link");

            for root in [&real, &link] {
                let (host, _) = host_with_terminal_runtime();
                let registry = Arc::new(TerminalRegistry::new(RegistryConfig {
                    workspace_root: root.clone(),
                    mcp_socket_path: None,
                    control_socket: crate::terminal_sessions::ControlSocketEnv::None,
                    terminal: crate::config::TerminalConfig::default(),
                }));
                {
                    let mut workspaces = host.workspaces.write().expect("host map");
                    let runtime = workspaces.get_mut("/terminal").expect("terminal runtime");
                    runtime.root = root.clone();
                    runtime.canonical_root = canonical_key(root);
                    runtime.artifacts.terminal_sessions = registry.clone();
                }
                let hook = HostProbePark::default();
                *hook.0.host.lock().unwrap() = Some(host.clone());
                registry.install_fd_parker(hook.parker());
                let command = format!("cd {} && exec sleep 60", nested.display());
                let handle = registry
                    .create(windowed_opts("manifest-cwd", Some(&command)))
                    .expect("windowed session");
                let start = std::time::Instant::now();
                while handle.cwd().as_deref() != Some(canonical_nested.as_path()) {
                    assert!(
                        start.elapsed() < Duration::from_secs(5),
                        "shell moved under its root"
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }

                let entry = host
                    .fdstore_manifest_sessions()
                    .into_iter()
                    .find(|entry| entry.meta.session_id == handle.id())
                    .expect("parked session in manifest");
                assert_eq!(
                    entry.meta.cwd.as_deref(),
                    Some(canonical_nested.as_path()),
                    "manifest keeps the cwd through a symlinked root"
                );
                registry.close_all(CloseReason::Shutdown);
            }
        }

        #[test]
        fn manifest_directory_keeps_the_mounted_root_after_relinks() {
            use crate::terminal_sessions::{CloseReason, RegistryConfig};

            let cfg = tempfile::tempdir().expect("root parent");
            let old = cfg.path().join("old");
            let new = cfg.path().join("new");
            let moved_old = cfg.path().join("moved-old");
            std::fs::create_dir_all(old.join("nested")).expect("old nested directory");
            std::fs::create_dir_all(new.join("nested")).expect("new nested directory");
            let old_nested = old
                .join("nested")
                .canonicalize()
                .expect("old canonical cwd");
            let new_nested = new
                .join("nested")
                .canonicalize()
                .expect("new canonical cwd");
            let link = cfg.path().join("root");
            std::os::unix::fs::symlink(&old, &link).expect("root link");

            let (host, _) = host_with_terminal_runtime();
            let registry = Arc::new(TerminalRegistry::new(RegistryConfig {
                workspace_root: link.clone(),
                mcp_socket_path: None,
                control_socket: crate::terminal_sessions::ControlSocketEnv::None,
                terminal: crate::config::TerminalConfig::default(),
            }));
            {
                let mut workspaces = host.workspaces.write().expect("host map");
                let runtime = workspaces.get_mut("/terminal").expect("terminal runtime");
                runtime.root = link.clone();
                runtime.canonical_root = canonical_key(&link);
                runtime.artifacts.terminal_sessions = registry.clone();
            }
            let hook = HostProbePark::default();
            *hook.0.host.lock().unwrap() = Some(host.clone());
            registry.install_fd_parker(hook.parker());
            let manifest_cwd = |id: &str| {
                host.fdstore_manifest_sessions()
                    .into_iter()
                    .find(|entry| entry.meta.session_id == id)
                    .expect("parked session in manifest")
                    .meta
                    .cwd
            };

            let old_command = format!("cd {} && exec sleep 60", old_nested.display());
            let old_handle = registry
                .create(windowed_opts("old-root", Some(&old_command)))
                .expect("old-root session");
            let start = std::time::Instant::now();
            while old_handle.cwd().as_deref() != Some(old_nested.as_path()) {
                assert!(
                    start.elapsed() < Duration::from_secs(5),
                    "old shell entered its root"
                );
                std::thread::sleep(Duration::from_millis(10));
            }

            std::fs::remove_file(&link).expect("remove original root link");
            std::os::unix::fs::symlink(&new, &link).expect("relink root to new target");
            let new_command = format!("cd {} && exec sleep 60", new_nested.display());
            let new_handle = registry
                .create(windowed_opts("new-root", Some(&new_command)))
                .expect("new-root session");
            let start = std::time::Instant::now();
            while new_handle.cwd().as_deref() != Some(new_nested.as_path()) {
                assert!(
                    start.elapsed() < Duration::from_secs(5),
                    "new shell entered its root"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            let old_after_alias_relink = manifest_cwd(old_handle.id());
            let new_after_alias_relink = manifest_cwd(new_handle.id());

            // The stored canonical spelling also remains fixed if that path
            // becomes a link after mount.
            std::fs::rename(&old, &moved_old).expect("move old target");
            std::os::unix::fs::symlink(&new, &old).expect("relink canonical spelling");
            let old_after_canonical_relink = manifest_cwd(old_handle.id());
            let new_after_canonical_relink = manifest_cwd(new_handle.id());
            registry.close_all(CloseReason::Shutdown);

            let spawn_dir = Some(std::env::temp_dir());
            assert_eq!(
                old_after_alias_relink,
                Some(old_nested),
                "a shell under the mounted root keeps its kernel directory"
            );
            assert_eq!(
                new_after_alias_relink, spawn_dir,
                "a shell under a relinked root keeps its spawn directory"
            );
            assert_eq!(
                old_after_canonical_relink, spawn_dir,
                "a moved root keeps its mount-time comparison"
            );
            assert_eq!(
                new_after_canonical_relink, spawn_dir,
                "the manifest does not resolve a relinked canonical root"
            );
        }

        /// The activation reconcile must not hold the workspaces lock (nor
        /// any registry lock) across the park callback: the callback
        /// re-enters both for its manifest snapshot, and the snapshot must
        /// already see the session being parked.
        #[tokio::test]
        async fn activation_reconcile_parks_without_lock_recursion() {
            let hook = HostProbePark::default();
            let (host, registry) = host_with_terminal_runtime();
            *hook.0.host.lock().unwrap() = Some(host.clone());

            // Spawn BEFORE the parker exists (the pre-activation boot
            // window), so the reconcile below is what parks it.
            let windowed = registry
                .create(windowed_opts("w1", None))
                .expect("windowed create");
            registry.install_fd_parker(hook.parker());
            assert!(hook.calls().is_empty(), "nothing may park before reconcile");

            host.park_unparked_windowed_terminal_sessions();

            let parks: Vec<String> = hook
                .calls()
                .into_iter()
                .filter(|c| c.starts_with("park:"))
                .collect();
            assert_eq!(parks.len(), 1, "reconcile must park the boot spawn once");
            let name = parks[0].strip_prefix("park:").unwrap().to_string();
            let seen = hook.0.snapshot_seen.lock().unwrap().clone();
            assert!(
                seen.contains(&name),
                "the in-callback host-wide snapshot must see the session \
                 being parked (and completing at all proves no host or \
                 registry lock was held across the callback): {seen:?}"
            );

            // A second reconcile is a no-op: everything is parked already.
            host.park_unparked_windowed_terminal_sessions();
            assert_eq!(
                hook.calls()
                    .iter()
                    .filter(|c| c.starts_with("park:"))
                    .count(),
                1,
                "reconcile re-parked an already-parked session"
            );
            drop(windowed);
            registry.close_all(crate::terminal_sessions::CloseReason::Shutdown);
        }

        /// Placement updates republish the manifest: crash restore must not
        /// resurrect an arbitrarily old pane placement.
        #[tokio::test]
        async fn placement_updates_notify_the_parker() {
            let hook = HostProbePark::default();
            let (_host, registry) = host_with_terminal_runtime();
            registry.install_fd_parker(hook.parker());

            let handle = registry
                .create(windowed_opts("w1", None))
                .expect("windowed create");
            let id = handle.id().to_string();
            let before = hook.calls().iter().filter(|c| *c == "changed").count();

            assert!(registry.update_session_layout(
                &id,
                Some("pane-1".into()),
                None,
                Some("tab-1".into()),
            ));
            let after = hook.calls().iter().filter(|c| *c == "changed").count();
            assert!(
                after > before,
                "placement update did not republish the manifest"
            );
            registry.close_all(crate::terminal_sessions::CloseReason::Shutdown);
        }

        /// Drain kills a REAL child and only reports it dead once its pid is
        /// fully reaped; a zombie still counts as running.
        #[tokio::test]
        async fn drain_confirms_a_real_child_death() {
            let (host, registry) = host_with_terminal_runtime();
            let _handle = registry
                .create(windowed_opts("w1", Some("exec sleep 600")))
                .expect("windowed create");
            let pid = registry.live_child_pids();
            assert_eq!(pid.len(), 1, "expected one live child");

            let outcome = host.drain_terminal_sessions().await;
            assert_eq!(outcome.closed, 1);
            assert_eq!(outcome.dead, 1, "lingering: {:?}", outcome.lingering);
            assert!(outcome.lingering.is_empty());
        }

        /// A successful restore ADOPTS its retained store entry (no second
        /// store call) and lands in the manifest snapshot -- the exact set
        /// the activation rewrite serializes after apply.
        #[tokio::test]
        async fn restore_adopts_into_the_activation_manifest_set() {
            let hook = HostProbePark::default();
            let (host, registry) = host_with_terminal_runtime();
            registry.install_fd_parker(hook.parker());
            let windows = tempfile::tempdir().expect("windows dir");
            host.install_window_registry(
                Arc::new(WindowRegistry::open(windows.path().join("windows.json"))),
                "lib-test".into(),
            );
            let row = host
                .mint_window(WindowKind::Terminal, None)
                .expect("terminal window");

            // Closing an imported session signals its pid, so the pid is a
            // child of this test, reaped only once the controller that
            // signals it has stopped: until then its pid cannot be reused.
            let mut child = std::process::Command::new("sleep")
                .arg("60")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("sleep child");
            let pid = child.id();
            let pty = portable_pty::native_pty_system()
                .openpty(PtySize {
                    rows: 24,
                    cols: 80,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .expect("openpty");
            let raw = pty.master.as_raw_fd().expect("master raw fd");
            let master_fd = crate::terminal_sessions::clone_master_fd(raw).expect("dup master");
            let meta = crate::terminal_sessions::FdStoreSessionMeta {
                tenant_prefix: "/terminal".into(),
                session_id: "restored1".into(),
                tab_name: None,
                tab_group: None,
                spawn_name: None,
                spawn_group: None,
                window_id: Some(row.window_id.clone()),
                pane_id: None,
                side: None,
                tab_id: None,
                cwd: None,
                command: None,
                env: Default::default(),
                profile: None,
                mcp_env: false,
                child_pid: Some(pid),
                size: crate::terminal_sessions::StoredPtySize {
                    rows: 24,
                    cols: 80,
                    pixel_width: 0,
                    pixel_height: 0,
                },
                seq: 3,
                generation: 1,
                alt_screen: false,
                private_modes: Vec::new(),
                program_status: None,
            };
            let expected_name = crate::terminal_sessions::fdstore_fd_name("restored1", Some(pid));
            let report = host.restore_fdstore_terminal_sessions(vec![
                crate::terminal_sessions::FdStoreSessionImport {
                    meta,
                    child_identity: crate::terminal_sessions::RecordedChildIdentity {
                        boot_id: crate::terminal_sessions::current_boot_id(),
                        start_time: crate::terminal_sessions::process_start_time(pid),
                    },
                    master_fd,
                    ring_fd: None,
                    replay: b"replay".to_vec(),
                    sealed_manifest: true,
                },
            ]);
            assert_eq!(report.restored, 1, "skipped: {:?}", report.skipped);

            let calls = hook.calls();
            assert!(
                !calls.iter().any(|c| c.starts_with("park:")),
                "adoption must not re-store a retained fd: {calls:?}"
            );
            let manifested: Vec<String> = host
                .fdstore_manifest_sessions()
                .into_iter()
                .map(|entry| entry.fd_name)
                .collect();
            assert_eq!(
                manifested,
                vec![expected_name],
                "the adopted session must be in the activation write set"
            );
            // The wait ends before its bound only when the controller has
            // recorded how the child ended, which follows its last signal.
            let bound = Duration::from_secs(30);
            let started = Instant::now();
            let closed = registry.close_matching_and_wait(None, None, bound);
            assert_eq!(closed.len(), 1, "the imported session is closed");
            assert!(
                started.elapsed() < bound,
                "the controller of the closed session never stopped"
            );
            child.wait().expect("reap the sleep child");
        }

        /// A workspace runtime inserted at `prefix` as a mount publishes one,
        /// with its two keys as given: the stored root it was opened at and
        /// the canonical root that resolved to. Nothing on disk backs them:
        /// every lookup these tests reach compares the stored keys.
        fn insert_workspace_runtime(
            host: &WorkspaceHost,
            prefix: &str,
            root: &str,
            canonical_root: &str,
        ) -> Arc<TerminalRegistry> {
            let artifacts = fake_artifacts(Router::new(), Arc::new(FakeTerminalCell));
            let registry = artifacts.terminal_sessions.clone();
            host.workspaces.write().expect("host map").insert(
                prefix.to_string(),
                HostedWorkspaceRuntime {
                    clear_started: false,
                    mount_identity: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    holds_workspace: true,
                    workspace_metadata_key: None,
                    root: PathBuf::from(root),
                    canonical_root: PathBuf::from(canonical_root),
                    handle: ServeHandle {
                        addr: ([127, 0, 0, 1], 0).into(),
                        prefix: prefix.to_string(),
                        token: None,
                    },
                    artifacts,
                },
            );
            registry
        }

        fn install_windows(host: &WorkspaceHost) -> Arc<WindowRegistry> {
            let dir = tempfile::tempdir().expect("windows dir");
            let registry = Arc::new(WindowRegistry::open(dir.path().join("windows.json")));
            std::mem::forget(dir);
            host.install_window_registry(registry.clone(), "lib-test".into());
            registry
        }

        /// One session parked under `tenant_prefix` in window `window_id`,
        /// over a real PTY master whose pair the caller keeps open. It has no
        /// child pid, so closing the restored session signals no process.
        fn parked_import(
            session_id: &str,
            tenant_prefix: &str,
            window_id: &str,
        ) -> (
            crate::terminal_sessions::FdStoreSessionImport,
            portable_pty::PtyPair,
        ) {
            let pty = portable_pty::native_pty_system()
                .openpty(PtySize {
                    rows: 24,
                    cols: 80,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .expect("openpty");
            let raw = pty.master.as_raw_fd().expect("master raw fd");
            let master_fd = crate::terminal_sessions::clone_master_fd(raw).expect("dup master");
            let meta = crate::terminal_sessions::FdStoreSessionMeta {
                tenant_prefix: tenant_prefix.into(),
                session_id: session_id.into(),
                tab_name: None,
                tab_group: None,
                spawn_name: None,
                spawn_group: None,
                window_id: Some(window_id.into()),
                pane_id: None,
                side: None,
                tab_id: None,
                cwd: None,
                command: None,
                env: Default::default(),
                profile: None,
                mcp_env: false,
                child_pid: None,
                size: crate::terminal_sessions::StoredPtySize {
                    rows: 24,
                    cols: 80,
                    pixel_width: 0,
                    pixel_height: 0,
                },
                seq: 0,
                generation: 1,
                alt_screen: false,
                private_modes: Vec::new(),
                program_status: None,
            };
            let import = crate::terminal_sessions::FdStoreSessionImport {
                meta,
                child_identity: crate::terminal_sessions::RecordedChildIdentity::default(),
                master_fd,
                ring_fd: None,
                replay: Vec::new(),
                sealed_manifest: true,
            };
            (import, pty)
        }

        /// The sessions the next restart manifest would name, as
        /// `(session id, tenant prefix)`.
        fn manifested(host: &WorkspaceHost) -> Vec<(String, String)> {
            let mut sessions: Vec<(String, String)> = host
                .fdstore_manifest_sessions()
                .into_iter()
                .map(|entry| (entry.meta.session_id, entry.meta.tenant_prefix))
                .collect();
            sessions.sort();
            sessions
        }

        /// Clears this thread's canonicalization probe when dropped, so a
        /// failed assertion cannot leave it installed for the next test.
        struct ProbeReset;

        impl Drop for ProbeReset {
            fn drop(&mut self) {
                CANONICAL_KEY_PROBE.with(|probe| *probe.borrow_mut() = None);
            }
        }

        const MOVED_ROOT: &str = "/nonexistent-chan-test/link/notes";
        const MOVED_CANONICAL_ROOT: &str = "/nonexistent-chan-test/real/notes";

        /// A session parked under a prefix no tenant is mounted at, as after
        /// a build that derives its workspace's prefix differently, is
        /// restored in the tenant the window feed shows its window under,
        /// whichever of that runtime's two keys the window stores, and the
        /// import asks no filesystem to find it.
        #[tokio::test]
        async fn restore_moves_a_session_into_its_windows_workspace() {
            for (spelling, stored) in [
                ("the stored root", MOVED_ROOT),
                ("the canonical root", MOVED_CANONICAL_ROOT),
            ] {
                let hook = HostProbePark::default();
                let (host, terminal) = host_with_terminal_runtime();
                let workspace =
                    insert_workspace_runtime(&host, "/notes-new", MOVED_ROOT, MOVED_CANONICAL_ROOT);
                workspace.install_fd_parker(hook.parker());
                let windows = install_windows(&host);
                let window = windows
                    .create(WindowKind::Workspace, Some(stored.into()))
                    .window_id;
                let (import, _pty) = parked_import("moved1", "/notes-old", &window);

                let canonicalized = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
                CANONICAL_KEY_PROBE.with(|probe| {
                    let canonicalized = std::rc::Rc::clone(&canonicalized);
                    *probe.borrow_mut() = Some(Box::new(move |call| {
                        canonicalized.borrow_mut().push(call);
                    }));
                });
                let reset = ProbeReset;
                let report = host.restore_fdstore_terminal_sessions(vec![import]);
                drop(reset);

                assert_eq!(
                    report.restored, 1,
                    "a window storing {spelling}: skipped {:?}",
                    report.skipped
                );
                assert!(
                    canonicalized.borrow().is_empty(),
                    "a window storing {spelling}: the import canonicalized through {:?}",
                    canonicalized.borrow()
                );
                assert_eq!(
                    manifested(&host),
                    vec![("moved1".to_string(), "/notes-new".to_string())],
                    "a window storing {spelling}: the session is not in the tenant \
                     the next manifest names at the new prefix"
                );
                let record = host
                    .assemble_window_records()
                    .into_iter()
                    .find(|record| record.window_id == window)
                    .expect("the feed lists the window");
                assert_eq!(
                    record.prefix, "/notes-new",
                    "a window storing {spelling}: the feed shows the window under \
                     another tenant than the one the session was restored in"
                );
                workspace.close_all(crate::terminal_sessions::CloseReason::Shutdown);
                terminal.close_all(crate::terminal_sessions::CloseReason::Shutdown);
            }
        }

        /// A session whose own prefix is mounted is restored there, whatever
        /// workspace its window names: its window decides only for a session
        /// whose prefix no tenant is mounted at.
        #[tokio::test]
        async fn restore_keeps_a_session_at_its_own_mounted_prefix() {
            let hook = HostProbePark::default();
            let (host, terminal) = host_with_terminal_runtime();
            let own = insert_workspace_runtime(
                &host,
                "/alpha",
                "/nonexistent-chan-test/alpha",
                "/nonexistent-chan-test/alpha",
            );
            let other = insert_workspace_runtime(
                &host,
                "/beta",
                "/nonexistent-chan-test/beta",
                "/nonexistent-chan-test/beta",
            );
            own.install_fd_parker(hook.parker());
            other.install_fd_parker(hook.parker());
            let windows = install_windows(&host);
            let window = windows
                .create(
                    WindowKind::Workspace,
                    Some("/nonexistent-chan-test/beta".into()),
                )
                .window_id;
            let (import, _pty) = parked_import("kept1", "/alpha", &window);

            let report = host.restore_fdstore_terminal_sessions(vec![import]);

            assert_eq!(report.restored, 1, "skipped: {:?}", report.skipped);
            assert_eq!(
                manifested(&host),
                vec![("kept1".to_string(), "/alpha".to_string())],
                "a session whose own prefix is mounted must stay in that tenant"
            );
            own.close_all(crate::terminal_sessions::CloseReason::Shutdown);
            other.close_all(crate::terminal_sessions::CloseReason::Shutdown);
            terminal.close_all(crate::terminal_sessions::CloseReason::Shutdown);
        }

        /// What the window of a session parked under an unmounted prefix
        /// stores, for the refusals below.
        #[derive(Clone, Copy)]
        enum ParkedWindow {
            Terminal(&'static str),
            WorkspaceWithoutPath,
            Workspace(&'static str),
            Missing,
        }

        /// A session parked under a prefix no tenant is mounted at is not
        /// restored when its window names no single mounted workspace, and
        /// its skip says why, so the devserver ends it as any skipped
        /// session. A window the feed hides is refused too.
        #[tokio::test]
        async fn restore_refuses_a_moved_session_its_window_cannot_place() {
            let moved = "tenant prefix /notes-old is not mounted and its window";
            let cases = [
                (
                    "a terminal window storing the workspace's root",
                    ParkedWindow::Terminal(MOVED_ROOT),
                    "is a terminal window",
                    false,
                ),
                (
                    "a workspace window storing no path",
                    ParkedWindow::WorkspaceWithoutPath,
                    "stores no workspace path",
                    false,
                ),
                (
                    "a window storing an alias's spelling",
                    ParkedWindow::Workspace("/nonexistent-chan-test/alias/notes"),
                    "which no mounted workspace goes by",
                    true,
                ),
                (
                    "a window storing the terminal tenant's root",
                    ParkedWindow::Workspace("/"),
                    "which no mounted workspace goes by",
                    true,
                ),
                (
                    "a window storing a path two workspaces go by",
                    ParkedWindow::Workspace(MOVED_ROOT),
                    "which more than one mounted workspace goes by",
                    false,
                ),
                (
                    "a window no longer persisted",
                    ParkedWindow::Missing,
                    "is no longer persisted",
                    false,
                ),
            ];
            for (case, parked_window, why, feed_hides) in cases {
                let (host, terminal) = host_with_terminal_runtime();
                let workspace =
                    insert_workspace_runtime(&host, "/notes-new", MOVED_ROOT, MOVED_CANONICAL_ROOT);
                let other = (case == "a window storing a path two workspaces go by").then(|| {
                    insert_workspace_runtime(
                        &host,
                        "/elsewhere",
                        "/nonexistent-chan-test/elsewhere",
                        MOVED_ROOT,
                    )
                });
                let windows = install_windows(&host);
                let window = match parked_window {
                    ParkedWindow::Terminal(path) => {
                        windows
                            .create(WindowKind::Terminal, Some(path.into()))
                            .window_id
                    }
                    ParkedWindow::WorkspaceWithoutPath => {
                        windows.create(WindowKind::Workspace, None).window_id
                    }
                    ParkedWindow::Workspace(path) => {
                        windows
                            .create(WindowKind::Workspace, Some(path.into()))
                            .window_id
                    }
                    ParkedWindow::Missing => "window-gone".to_string(),
                };
                let (import, _pty) = parked_import("refused1", "/notes-old", &window);

                let report = host.restore_fdstore_terminal_sessions(vec![import]);

                assert_eq!(report.restored, 0, "{case}: the session was restored");
                let skipped = report
                    .skipped_sessions
                    .iter()
                    .find(|skipped| skipped.session_id == "refused1")
                    .unwrap_or_else(|| panic!("{case}: the session is not among the skipped"));
                if !matches!(parked_window, ParkedWindow::Missing) {
                    assert!(
                        skipped.reason.starts_with(moved),
                        "{case}: the skip does not name the unmounted prefix and the \
                         window: {:?}",
                        skipped.reason
                    );
                }
                assert!(
                    skipped.reason.contains(why),
                    "{case}: the skip does not say why ({why}): {:?}",
                    skipped.reason
                );
                if feed_hides {
                    assert!(
                        !host
                            .assemble_window_records()
                            .iter()
                            .any(|record| record.window_id == window),
                        "{case}: the feed shows the window the import refused"
                    );
                }
                workspace.close_all(crate::terminal_sessions::CloseReason::Shutdown);
                if let Some(other) = other {
                    other.close_all(crate::terminal_sessions::CloseReason::Shutdown);
                }
                terminal.close_all(crate::terminal_sessions::CloseReason::Shutdown);
            }
        }

        /// A child the liveness probe never sees die is reported lingering,
        /// not silently claimed dead.
        #[tokio::test]
        async fn drain_reports_forced_lingering_honestly() {
            let (host, registry) = host_with_terminal_runtime();
            let _handle = registry
                .create(windowed_opts("w1", Some("exec sleep 600")))
                .expect("windowed create");
            let pids = registry.live_child_pids();
            assert_eq!(pids.len(), 1);

            let outcome = host
                .drain_terminal_sessions_with(|_| true, Duration::from_millis(300))
                .await;
            assert_eq!(outcome.closed, 1);
            assert_eq!(outcome.dead, 0);
            assert_eq!(outcome.lingering, pids);
        }
    }

    /// A removal acts on the registry row and on the runtime it named, or
    /// changes nothing and answers that the workspace is still releasing.
    /// Each case runs its interleaved step inside the removal, at a point
    /// the removal names, so the order is the removal's own.
    mod a_removal_keeps_to_what_it_named {
        use super::*;

        /// Run `step` once, on the removal's own thread, the first time a
        /// removal of `host` reaches `point`.
        fn at(host: &WorkspaceHost, point: RemovalPoint, step: impl FnOnce() + Send + 'static) {
            let step = Mutex::new(Some(step));
            *host.removal_point_probe.lock().unwrap() = Some(Arc::new(move |reached| {
                if reached == point {
                    if let Some(step) = step.lock().unwrap().take() {
                        step();
                    }
                }
            }));
        }

        /// Put a runtime at `prefix` as a publication puts one, a
        /// workspace's when `holds_workspace`, that goes by `root` alone.
        /// Nothing on disk backs it. Answers the identity of the mount.
        fn publish(
            host: &WorkspaceHost,
            prefix: &str,
            root: &Path,
            holds_workspace: bool,
        ) -> Arc<std::sync::atomic::AtomicBool> {
            let identity = Arc::new(std::sync::atomic::AtomicBool::new(false));
            host.workspaces.write().expect("host map").insert(
                prefix.to_string(),
                HostedWorkspaceRuntime {
                    clear_started: false,
                    mount_identity: Arc::clone(&identity),
                    holds_workspace,
                    workspace_metadata_key: None,
                    root: root.to_path_buf(),
                    canonical_root: root.to_path_buf(),
                    handle: ServeHandle {
                        addr: ([127, 0, 0, 1], 0).into(),
                        prefix: prefix.to_string(),
                        token: None,
                    },
                    artifacts: fake_artifacts(Router::new(), Arc::new(FakeTerminalCell)),
                },
            );
            identity
        }

        /// The identity of the mount at `prefix`, when one is there.
        fn mounted(
            host: &WorkspaceHost,
            prefix: &str,
        ) -> Option<Arc<std::sync::atomic::AtomicBool>> {
            host.workspaces
                .read()
                .expect("host map")
                .get(prefix)
                .map(|runtime| Arc::clone(&runtime.mount_identity))
        }

        /// A file in the state the library keeps for `row`, which an
        /// unregister of that row wipes.
        fn state_file(host: &WorkspaceHost, row: &chan_workspace::KnownWorkspace) -> PathBuf {
            let sessions = host.library.workspace_paths_for_row(row).sessions;
            std::fs::create_dir_all(&sessions).expect("sessions dir");
            let file = sessions.join("kept");
            std::fs::write(&file, b"state").expect("state file");
            file
        }

        /// The workspace paths of the window records, sorted.
        #[cfg(unix)]
        fn window_paths(windows: &WindowRegistry) -> Vec<String> {
            let mut paths: Vec<String> = windows
                .snapshot()
                .into_iter()
                .filter_map(|row| row.workspace_path)
                .collect();
            paths.sort();
            paths
        }

        /// A registered workspace with its row on, one window and a file in
        /// its state, whose removal a test interleaves a step with.
        struct Named {
            fixture: RemovalFixture,
            row: chan_workspace::KnownWorkspace,
            state: PathBuf,
            prefix: String,
        }

        impl Named {
            fn new() -> Self {
                let fixture = RemovalFixture::new(true);
                let row = fixture
                    .host
                    .library
                    .list_workspaces()
                    .into_iter()
                    .next()
                    .expect("the registered row");
                let state = state_file(&fixture.host, &row);
                let prefix =
                    crate::prefix::registered_workspace_prefix(&row.root_path).expect("prefix");
                Self {
                    fixture,
                    row,
                    state,
                    prefix,
                }
            }

            /// Nothing of the workspace changed: its registration, its
            /// state, its on row, its window and its lifecycle row.
            fn assert_untouched(&self, case: &str) {
                assert!(
                    self.fixture.registered(),
                    "{case}: the workspace was unregistered"
                );
                assert!(
                    self.state.is_file(),
                    "{case}: the workspace's state was wiped"
                );
                assert_eq!(
                    self.fixture.overlay_row(),
                    Some(true),
                    "{case}: the workspace's on row was changed"
                );
                assert_eq!(
                    self.fixture.registry.snapshot().len(),
                    1,
                    "{case}: the workspace's window record was purged"
                );
                assert!(
                    !self
                        .fixture
                        .host
                        .mount_state
                        .lock()
                        .unwrap()
                        .contains_key(&self.fixture.key),
                    "{case}: a refused removal left a lifecycle row"
                );
            }
        }

        /// A forget of a row whose root is pointed elsewhere, with another
        /// folder registered at the path the forget resolved between its
        /// key and its lock, removes the row it named and nothing of the
        /// other workspace: not its row, its state, its on row, its window
        /// or its mount.
        ///
        /// The other workspace is registered inside the removal, after the
        /// key is resolved, so it is the newer row and sorts first, and its
        /// stored root is the key the removal then locks: a removal that
        /// finds its row again by that key finds this one.
        #[cfg(unix)]
        #[tokio::test]
        async fn a_forget_beside_a_relink_and_a_registration_removes_the_row_it_named() {
            for other_mounted in [false, true] {
                let case = format!("other_mounted={other_mounted}");
                let (host, overlay, stored, resolved, dirs) = relinked_host();
                host.install_self();
                let windows = Arc::new(WindowRegistry::open(dirs[0].path().join("windows.json")));
                host.install_window_registry(Arc::clone(&windows), "local".into());
                windows.create(
                    WindowKind::Workspace,
                    Some(stored.to_string_lossy().into_owned()),
                );
                let named = host
                    .library
                    .list_workspaces()
                    .into_iter()
                    .next()
                    .expect("the relinked row");
                let named_state = state_file(&host, &named);
                let elsewhere = tempfile::tempdir().unwrap();
                std::fs::create_dir_all(elsewhere.path().join("ws")).unwrap();

                let other_state = Arc::new(Mutex::new(None));
                {
                    let inside = Arc::clone(&host);
                    let overlay = Arc::clone(&overlay);
                    let windows = Arc::clone(&windows);
                    let stored = stored.clone();
                    let resolved = resolved.clone();
                    let elsewhere = elsewhere.path().to_path_buf();
                    let other_state = Arc::clone(&other_state);
                    at(&host, RemovalPoint::KeyResolved, move || {
                        relink(&stored, &elsewhere);
                        let other = inside
                            .library
                            .register_workspace(&resolved)
                            .expect("register the folder the root resolved to");
                        assert_eq!(
                            other.root_path, resolved,
                            "fixture: the folder got no row of its own"
                        );
                        assert_eq!(
                            inside.library.list_workspaces().len(),
                            2,
                            "fixture: the registration landed on the relinked row"
                        );
                        overlay.set(&resolved.to_string_lossy(), true);
                        windows.create(
                            WindowKind::Workspace,
                            Some(resolved.to_string_lossy().into_owned()),
                        );
                        *other_state.lock().unwrap() = Some(state_file(&inside, &other));
                        if other_mounted {
                            publish(&inside, "/other", &resolved, true);
                        }
                    });
                }

                let outcome = host.remove_workspace_for_root(&stored, false).await;

                let other_state = other_state
                    .lock()
                    .unwrap()
                    .take()
                    .expect("fixture: the removal never resolved its key");
                assert!(
                    registered(&host, &resolved),
                    "{case}: a forget of {} unregistered another workspace: {outcome:?}",
                    stored.display()
                );
                assert!(
                    other_state.is_file(),
                    "{case}: a forget wiped another workspace's state: {outcome:?}"
                );
                assert!(
                    overlay
                        .on_paths()
                        .contains(&resolved.to_string_lossy().into_owned()),
                    "{case}: a forget dropped another workspace's on row: {outcome:?}"
                );
                if other_mounted {
                    assert!(
                        mounted(&host, "/other").is_some(),
                        "{case}: a forget closed another workspace: {outcome:?}"
                    );
                }
                assert!(
                    matches!(outcome, Ok(WorkspaceLifecycleOutcome::Completed)),
                    "{case}: a forget of the row it named answered {outcome:?}"
                );
                assert!(
                    !registered(&host, &stored),
                    "{case}: the forget left the row it named"
                );
                assert!(
                    !named_state.exists(),
                    "{case}: the forget left its row's state"
                );
                assert_eq!(
                    window_paths(&windows),
                    vec![resolved.to_string_lossy().into_owned()],
                    "{case}: the window records after the forget"
                );
                assert_eq!(
                    overlay.entries().len(),
                    1,
                    "{case}: the forget left an overlay row of its own: {:?}",
                    overlay.entries()
                );
                host.shutdown_all().await.unwrap();
            }
        }

        /// A forget of a workspace that is not mounted, at whose address
        /// something is published between its look and its commit, answers
        /// that the workspace is still releasing and changes nothing: a
        /// terminal tenant at the workspace's prefix, or a workspace that
        /// goes by its root.
        #[tokio::test]
        async fn a_forget_of_an_unmounted_row_whose_address_is_taken_answers_retry() {
            for terminal in [true, false] {
                let case = format!("terminal={terminal}");
                let named = Named::new();
                let host = Arc::clone(&named.fixture.host);
                {
                    let inside = Arc::clone(&host);
                    let prefix = named.prefix.clone();
                    let root = named.row.root_path.clone();
                    at(&host, RemovalPoint::Selected, move || {
                        if terminal {
                            publish(&inside, &prefix, Path::new("/"), false);
                        } else {
                            publish(&inside, &prefix, &root, true);
                        }
                    });
                }

                let outcome = host
                    .remove_workspace_for_root(named.fixture.root.path(), false)
                    .await;

                assert!(
                    matches!(outcome, Err(Error::Core(ChanError::WorkspaceAlreadyOpen))),
                    "{case}: a forget whose address was taken answered {outcome:?}"
                );
                named.assert_untouched(&case);
                assert!(
                    mounted(&host, &named.prefix).is_some(),
                    "{case}: the forget closed what was published at its address"
                );
                host.shutdown_all().await.unwrap();
            }
        }

        /// A forget whose runtime is gone, or replaced by another mount at
        /// its prefix, when the forget comes to detach it answers that the
        /// workspace is still releasing and changes nothing: it does not go
        /// on as for a workspace that was never mounted, and it does not
        /// close the mount that took the prefix.
        #[tokio::test]
        async fn a_forget_whose_runtime_is_gone_or_replaced_answers_still_releasing() {
            for replaced in [false, true] {
                let case = format!("replaced={replaced}");
                let named = Named::new();
                let host = Arc::clone(&named.fixture.host);
                publish(&host, &named.prefix, &named.row.root_path, true);
                let replacement = Arc::new(Mutex::new(None));
                {
                    let inside = Arc::clone(&host);
                    let prefix = named.prefix.clone();
                    let root = named.row.root_path.clone();
                    let replacement = Arc::clone(&replacement);
                    at(&host, RemovalPoint::Selected, move || {
                        let gone = inside.workspaces.write().expect("host map").remove(&prefix);
                        assert!(gone.is_some(), "fixture: no runtime at the prefix");
                        if replaced {
                            *replacement.lock().unwrap() =
                                Some(publish(&inside, &prefix, &root, true));
                        }
                    });
                }

                let outcome = host
                    .remove_workspace_for_root(named.fixture.root.path(), false)
                    .await;

                assert!(
                    matches!(outcome, Err(Error::Core(ChanError::WorkspaceAlreadyOpen))),
                    "{case}: a forget whose runtime was gone answered {outcome:?}"
                );
                named.assert_untouched(&case);
                let replacement = replacement.lock().unwrap().take();
                match (replacement, mounted(&host, &named.prefix)) {
                    (Some(put), Some(there)) => assert!(
                        Arc::ptr_eq(&put, &there),
                        "{case}: another mount is at the prefix"
                    ),
                    (None, None) => {}
                    (put, there) => panic!(
                        "{case}: the prefix holds {} where the step left {}",
                        if there.is_some() {
                            "a mount"
                        } else {
                            "nothing"
                        },
                        if put.is_some() { "a mount" } else { "nothing" },
                    ),
                }
                host.shutdown_all().await.unwrap();
            }
        }

        /// A registration of the folder a removal is unregistering, asked
        /// of the library as the desktop's handoff asks it, answers that
        /// the workspace is still releasing while the removal's unregister
        /// has not ended, whether the removal's caller waits or has left,
        /// and the host's keyed registration answers the same. Once the
        /// removal has ended the registration makes a row whose state
        /// stays.
        #[tokio::test]
        async fn a_registration_beside_a_removals_unregister_answers_retry() {
            for caller_left in [false, true] {
                let case = format!("caller_left={caller_left}");
                let named = Named::new();
                let host = Arc::clone(&named.fixture.host);
                let mut held = HeldHop::new(&host, RemovalHop::Unregister);
                let root = named.fixture.root.path().to_path_buf();
                let removing = {
                    let host = Arc::clone(&host);
                    let root = root.clone();
                    tokio::spawn(async move { host.remove_workspace_for_root(&root, false).await })
                };
                tokio::time::timeout(Duration::from_secs(10), held.entered.recv())
                    .await
                    .expect("fixture: the removal never reached its unregister")
                    .expect("the hop's probe");
                let removing = if caller_left {
                    removing.abort();
                    let _ = removing.await;
                    None
                } else {
                    Some(removing)
                };

                let beside = host.library.register_workspace(&root);
                let keyed = host
                    .register_workspace_keyed(&root, &named.fixture.key, None)
                    .await;
                drop(held);
                if let Some(removing) = removing {
                    let removed = removing.await.expect("removal task");
                    assert!(
                        matches!(removed, Ok(WorkspaceLifecycleOutcome::Completed)),
                        "{case}: the removal answered {removed:?}"
                    );
                }
                // A hop whose caller left goes on to its end on the blocking
                // pool: wait for it by the state it wipes and by the
                // registration it refuses until then.
                let bound = tokio::time::Instant::now() + Duration::from_secs(10);
                let fresh = loop {
                    match host.library.register_workspace(&root) {
                        Ok(row) if !named.state.exists() => break row,
                        _ if tokio::time::Instant::now() >= bound => {
                            panic!("{case}: the removal's unregister never ended")
                        }
                        _ => tokio::task::yield_now().await,
                    }
                };

                assert!(
                    matches!(beside, Err(ChanError::WorkspaceAlreadyOpen)),
                    "{case}: a registration beside a removal's unregister answered {beside:?}"
                );
                assert!(
                    matches!(keyed, Err(Error::Core(ChanError::WorkspaceAlreadyOpen))),
                    "{case}: a keyed registration beside a removal's unregister answered {keyed:?}"
                );
                assert_eq!(fresh.root_path, named.row.root_path);
                let kept = state_file(&host, &fresh);
                assert!(kept.is_file(), "{case}: the fresh registration's state");
                assert!(
                    named.fixture.registered(),
                    "{case}: the fresh registration was dropped"
                );
                host.shutdown_all().await.unwrap();
            }
        }

        /// A removal that meets a use of its row, as a mount being
        /// published holds one, answers that the workspace is still
        /// releasing and changes nothing; once the use has ended the same
        /// removal goes through.
        #[tokio::test]
        async fn a_forget_beside_a_use_of_its_row_answers_retry() {
            let named = Named::new();
            let host = Arc::clone(&named.fixture.host);
            let used = match host
                .library
                .use_row(None, std::slice::from_ref(&named.row.root_path))
            {
                WorkspaceAdmission::Admitted(used) => used,
                WorkspaceAdmission::Conflict => panic!("fixture: the use was refused"),
            };

            let outcome = host
                .remove_workspace_for_root(named.fixture.root.path(), false)
                .await;
            assert!(
                matches!(outcome, Err(Error::Core(ChanError::WorkspaceAlreadyOpen))),
                "a forget beside a use of its row answered {outcome:?}"
            );
            named.assert_untouched("beside the use");

            drop(used);
            let outcome = host
                .remove_workspace_for_root(named.fixture.root.path(), false)
                .await;
            assert!(
                matches!(outcome, Ok(WorkspaceLifecycleOutcome::Completed)),
                "a forget once the use has ended answered {outcome:?}"
            );
            assert!(!named.fixture.registered());
        }

        /// The use a mount is published under ends with the host's call:
        /// a removal that follows an open that has returned is admitted,
        /// detaches that mount and forgets the on row the open recorded.
        #[tokio::test]
        async fn a_forget_follows_an_open_that_has_returned() {
            for recorded_on in [false, true] {
                let case = format!("recorded_on={recorded_on}");
                let named = Named::new();
                let host = Arc::clone(&named.fixture.host);
                let root = named.fixture.root.path();
                let config = serve_config(&named.prefix);
                let hosted = if recorded_on {
                    named
                        .fixture
                        .overlay
                        .forget(&named.fixture.key.to_string_lossy());
                    let hosted = host
                        .open_or_get_registered_workspace_on(root, config)
                        .await
                        .expect("mount, recording on");
                    assert_eq!(
                        named.fixture.overlay_row(),
                        Some(true),
                        "{case}: the open recorded no on row"
                    );
                    hosted
                } else {
                    host.open_or_get_registered_workspace(root, config)
                        .await
                        .expect("mount")
                };

                let outcome = host.remove_workspace_for_root(root, false).await;
                assert!(
                    matches!(outcome, Ok(WorkspaceLifecycleOutcome::Completed)),
                    "{case}: a forget after an open had returned answered {outcome:?}"
                );
                assert!(!named.fixture.registered(), "{case}: the row stayed");
                assert!(
                    mounted(&host, &hosted.prefix).is_none(),
                    "{case}: the mount stayed"
                );
                assert_eq!(
                    named.fixture.overlay_row(),
                    None,
                    "{case}: the forget left the workspace's overlay row"
                );
                host.shutdown_all().await.unwrap();
            }
        }

        /// A workspace of the row a removal has committed to is not
        /// published: the open that would publish it answers that the
        /// workspace is still releasing and shuts its tenant down, and the
        /// removal, held meanwhile at its unregister, then completes.
        #[tokio::test]
        async fn a_publication_of_a_row_under_removal_answers_retry() {
            let named = Named::new();
            let host = Arc::clone(&named.fixture.host);
            let root = named.fixture.root.path().to_path_buf();
            // Opened before the removal claims the row, and published after.
            let workspace = host.library.open_workspace(&root).expect("open");
            workspace.stop_open_recovery();
            let mut held = HeldHop::new(&host, RemovalHop::Unregister);
            let removing = {
                let host = Arc::clone(&host);
                let root = root.clone();
                tokio::spawn(async move { host.remove_workspace_for_root(&root, false).await })
            };
            tokio::time::timeout(Duration::from_secs(10), held.entered.recv())
                .await
                .expect("fixture: the removal never reached its unregister")
                .expect("the hop's probe");

            let published = host
                .open_workspace(workspace, serve_config(&named.prefix))
                .await;
            assert!(
                matches!(published, Err(Error::Core(ChanError::WorkspaceAlreadyOpen))),
                "a publication of a row under removal answered {published:?}"
            );
            assert!(
                mounted(&host, &named.prefix).is_none(),
                "a workspace of a row under removal was published"
            );

            drop(held);
            let removed = removing.await.expect("removal task");
            assert!(
                matches!(removed, Ok(WorkspaceLifecycleOutcome::Completed)),
                "the removal behind a refused publication answered {removed:?}"
            );
            assert!(!named.fixture.registered());
        }

        /// A removal that another operation's hold refuses tells an earlier
        /// removal whose unregister has not ended from every other hold by
        /// the host's own list of those unregisters, not by what the root's
        /// row reads. Beside a publication's use it is a conflict, though
        /// the row still carries the retry words an older unregister left
        /// when it failed with its caller gone. Beside an unregister held
        /// with its caller gone it is the error a removal refused after its
        /// own close answers. Once that unregister has ended, the same
        /// removal is admitted.
        #[tokio::test]
        async fn a_refused_removal_reads_the_outstanding_unregister_not_the_rows_words() {
            let named = Named::new();
            let host = Arc::clone(&named.fixture.host);
            let root = named.fixture.root.path().to_path_buf();
            fn answered(
                prepared: &Result<WorkspaceAdmission<PreparedWorkspaceRemoval<'_>>, Error>,
            ) -> String {
                match prepared {
                    Ok(WorkspaceAdmission::Admitted(_)) => "admitted".to_string(),
                    Ok(WorkspaceAdmission::Conflict) => "conflict".to_string(),
                    Err(error) => format!("error: {error}"),
                }
            }

            host.mark_mount_error_by_key(&named.fixture.key, WORKSPACE_STILL_RELEASING.into());
            let used = match host
                .library
                .use_row(None, std::slice::from_ref(&named.row.root_path))
            {
                WorkspaceAdmission::Admitted(used) => used,
                WorkspaceAdmission::Conflict => panic!("fixture: the use was refused"),
            };
            let beside_use = answered(&host.prepare_workspace_removal(&root).await);
            drop(used);
            assert_eq!(
                beside_use, "conflict",
                "a removal beside a publication's use, with stale retry words on its row"
            );

            let mut held = HeldHop::new(&host, RemovalHop::Unregister);
            let abandoned = held
                .answer_or_give_up_soon(host.remove_workspace_for_root(&root, false))
                .await;
            assert!(
                abandoned.is_none(),
                "fixture: the removal did not reach its unregister"
            );
            let beside_unregister = answered(&host.prepare_workspace_removal(&root).await);
            assert!(
                beside_unregister.starts_with("error: ")
                    && matches!(
                        host.prepare_workspace_removal(&root).await,
                        Err(Error::Core(ChanError::WorkspaceAlreadyOpen))
                    ),
                "a removal beside an unregister held with its caller gone answered \
                 {beside_unregister}"
            );

            drop(held);
            // The unregister keeps its claim on the root's paths to its very
            // end, a step after it leaves the host's list of outstanding
            // unregisters, and a removal is admitted only once that claim is
            // gone. The registry says when: it admits a claim on those paths
            // as unregistered once no row goes by them and nothing holds
            // them.
            let asked = [named.fixture.key.clone(), root.clone()];
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let released = matches!(
                        host.library.claim_unregistered(&asked),
                        WorkspaceAdmission::Admitted(_)
                    );
                    if released {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("fixture: the held unregister never let its claim go");
            let listed = host
                .unregisters_outstanding
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len();
            assert_eq!(
                listed, 0,
                "an unregister whose claim is gone is still listed"
            );
            let after = answered(&host.prepare_workspace_removal(&root).await);
            assert_eq!(
                after, "admitted",
                "a removal once the earlier unregister has ended"
            );
        }
    }

    /// What a fake tenant's editors saw of the holds a close took on them:
    /// how many were taken, how many are held now, and whether one was held
    /// when the close cleared the tenant's cell.
    #[derive(Default)]
    struct HoldsSeen {
        taken: std::sync::atomic::AtomicUsize,
        held: std::sync::atomic::AtomicUsize,
        held_at_clear: std::sync::Mutex<Option<bool>>,
    }

    struct SeenHold(Arc<HoldsSeen>);

    impl Drop for SeenHold {
        fn drop(&mut self) {
            self.0
                .held
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// A hold on a fake tenant's editors that says it began, then waits to
    /// be let go, bounded.
    struct HoldGate {
        entered: std::sync::mpsc::Sender<()>,
        release: std::sync::mpsc::Receiver<()>,
    }

    /// A workspace cell whose editors' hold is seen, and finds `unrecorded`
    /// holding text in neither its file nor its record. Its first hold waits
    /// at `gate`, when it has one.
    struct HoldingCell {
        workspace: std::sync::Mutex<Option<Arc<Workspace>>>,
        seen: Arc<HoldsSeen>,
        unrecorded: Vec<String>,
        gate: std::sync::Mutex<Option<HoldGate>>,
    }

    impl WorkspaceCellHandle for HoldingCell {
        fn workspace(&self) -> Option<Arc<Workspace>> {
            self.workspace.lock().ok()?.clone()
        }
        fn cancel_reindex(&self) {}
        fn clear(&self) -> crate::tenant::ClearCell {
            *self.seen.held_at_clear.lock().unwrap() =
                Some(self.seen.held.load(std::sync::atomic::Ordering::SeqCst) > 0);
            Box::pin(let_go_of_on_the_pool(
                self.workspace.lock().ok().and_then(|mut ws| ws.take()),
            ))
        }
        fn hold_editors(&self) -> Option<crate::tenant::PendingHold> {
            let gate = self.gate.lock().unwrap().take();
            let seen = Arc::clone(&self.seen);
            let unrecorded = self.unrecorded.clone();
            Some(Box::pin(async move {
                if let Some(gate) = gate {
                    let _ = tokio::task::spawn_blocking(move || {
                        let _ = gate.entered.send(());
                        let _ = gate.release.recv_timeout(Duration::from_secs(20));
                    })
                    .await;
                }
                seen.taken.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                seen.held.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok((
                    Box::new(SeenHold(seen)) as crate::tenant::EditorHold,
                    unrecorded,
                ))
            }))
        }
    }

    struct HoldingBuilder {
        seen: Arc<HoldsSeen>,
        unrecorded: Vec<String>,
        /// Handed to the first tenant built.
        gate: std::sync::Mutex<Option<HoldGate>>,
    }

    #[async_trait::async_trait]
    impl TenantBuilder for HoldingBuilder {
        async fn build_workspace(
            &self,
            _library: Library,
            workspace: Arc<Workspace>,
            config: &ServeConfig,
            _desktop: DesktopBridge,
            _unserve: UnserveMode,
            _control_identity: Option<String>,
        ) -> Result<TenantArtifacts, Error> {
            let cell: Arc<dyn WorkspaceCellHandle> = Arc::new(HoldingCell {
                workspace: std::sync::Mutex::new(Some(workspace)),
                seen: Arc::clone(&self.seen),
                unrecorded: self.unrecorded.clone(),
                gate: std::sync::Mutex::new(self.gate.lock().unwrap().take()),
            });
            Ok(fake_artifacts(nest(&config.prefix, Router::new()), cell))
        }

        async fn build_terminal(
            &self,
            library: Library,
            config: &ServeConfig,
            desktop: DesktopBridge,
            unserve: UnserveMode,
            options: TerminalTenantOptions,
            control_identity: Option<String>,
        ) -> Result<TenantArtifacts, Error> {
            FakeBuilder
                .build_terminal(library, config, desktop, unserve, options, control_identity)
                .await
        }
    }

    /// A host over a registered, mounted workspace whose editors' hold is
    /// seen, finding `unrecorded` unkept.
    async fn holding_host(
        unrecorded: &[&str],
    ) -> (
        tempfile::TempDir,
        tempfile::TempDir,
        Arc<WorkspaceHost>,
        Arc<HoldsSeen>,
    ) {
        holding_host_gated(unrecorded, None).await
    }

    /// [`holding_host`] whose first mount's first hold waits at `gate`.
    async fn holding_host_gated(
        unrecorded: &[&str],
        gate: Option<HoldGate>,
    ) -> (
        tempfile::TempDir,
        tempfile::TempDir,
        Arc<WorkspaceHost>,
        Arc<HoldsSeen>,
    ) {
        let cfg = tempfile::TempDir::new().expect("config");
        let root = tempfile::TempDir::new().expect("root");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        lib.register_workspace(root.path()).expect("register");
        let seen = Arc::new(HoldsSeen::default());
        let host = Arc::new(WorkspaceHost::new(
            lib,
            Arc::new(HoldingBuilder {
                seen: Arc::clone(&seen),
                unrecorded: unrecorded.iter().map(|path| path.to_string()).collect(),
                gate: std::sync::Mutex::new(gate),
            }),
        ));
        host.open_registered_workspace(root.path(), serve_config("/workspace"))
            .await
            .expect("open");
        (cfg, root, host, seen)
    }

    fn holds(seen: &HoldsSeen) -> (usize, usize, Option<bool>) {
        (
            seen.taken.load(std::sync::atomic::Ordering::SeqCst),
            seen.held.load(std::sync::atomic::Ordering::SeqCst),
            *seen.held_at_clear.lock().unwrap(),
        )
    }

    /// A removal holds the mounted workspace's editors from before it closes
    /// anything until its close has cleared the tenant's cell, and lets go
    /// after.
    #[tokio::test]
    async fn a_removal_holds_the_editors_through_its_close() {
        let (_cfg, root, host, seen) = holding_host(&[]).await;
        assert_eq!(
            host.remove_workspace_for_root(root.path(), false)
                .await
                .expect("remove"),
            WorkspaceLifecycleOutcome::Completed
        );
        assert_eq!(
            holds(&seen),
            (1, 0, Some(true)),
            "(taken, held, held at clear)"
        );
    }

    /// A turn-off holds the mounted workspace's editors as a removal does,
    /// from before it closes anything until its close has cleared the cell.
    #[tokio::test]
    async fn a_turn_off_holds_the_editors_through_its_close() {
        let (_cfg, root, host, seen) = holding_host(&[]).await;
        assert_eq!(
            host.close_workspace_for_root(root.path(), false)
                .await
                .expect("close"),
            WorkspaceLifecycleOutcome::Completed
        );
        assert_eq!(
            holds(&seen),
            (1, 0, Some(true)),
            "(taken, held, held at clear)"
        );
    }

    /// A turn-off whose hold finds text in neither its file nor its record
    /// refuses with the paths before it closes anything: the workspace stays
    /// mounted, and the editors are thawed.
    #[tokio::test]
    async fn a_turn_off_refuses_over_unrecorded_text_and_closes_nothing() {
        let (_cfg, root, host, seen) = holding_host(&["a.md"]).await;
        let closed = host.close_workspace_for_root(root.path(), false).await;
        assert!(
            matches!(&closed, Err(Error::UnwrittenText { paths }) if paths == &["a.md"]),
            "the turn-off answered {closed:?}"
        );
        assert!(
            host.is_root_mounted(root.path()),
            "the refused turn-off unmounted"
        );
        assert_eq!(holds(&seen), (1, 0, None), "(taken, held, held at clear)");
    }

    /// A forced turn-off refuses over text in neither its file nor its
    /// record as an unforced one does: `force` closes over live terminals
    /// alone. The workspace stays mounted and the editors are thawed.
    #[tokio::test]
    async fn a_forced_turn_off_refuses_over_unrecorded_text_and_closes_nothing() {
        let (_cfg, root, host, seen) = holding_host(&["a.md"]).await;
        let closed = host.close_workspace_for_root(root.path(), true).await;
        assert!(
            matches!(&closed, Err(Error::UnwrittenText { paths }) if paths == &["a.md"]),
            "the forced turn-off answered {closed:?}"
        );
        assert!(
            host.is_root_mounted(root.path()),
            "the refused turn-off unmounted"
        );
        assert_eq!(holds(&seen), (1, 0, None), "(taken, held, held at clear)");
    }

    /// A close by prefix detaches only the mount whose editors it held. Its
    /// hold here ends only after another close has taken that mount down
    /// and an open has published a new mount at the prefix: the close
    /// answers `NotFound`, as for a mount that is gone, and the new mount
    /// stays.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_close_by_prefix_detaches_only_the_mount_it_held() {
        let (entered, at_hold) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        let (_cfg, root, host, _seen) = holding_host_gated(
            &[],
            Some(HoldGate {
                entered,
                release: released,
            }),
        )
        .await;
        let first = {
            let host = Arc::clone(&host);
            tokio::spawn(async move { host.close_workspace("/workspace", false).await })
        };
        tokio::task::spawn_blocking(move || at_hold.recv_timeout(Duration::from_secs(20)))
            .await
            .expect("waiting thread")
            .expect("the first close's hold began");
        assert_eq!(
            host.close_workspace("/workspace", false)
                .await
                .expect("the second close"),
            WorkspaceLifecycleOutcome::Completed,
            "fixture: another close took the first mount down"
        );
        host.open_registered_workspace(root.path(), serve_config("/workspace"))
            .await
            .expect("the second mount");
        release.send(()).expect("release the first hold");
        let closed = tokio::time::timeout(Duration::from_secs(20), first)
            .await
            .expect("the first close answered")
            .expect("close task");
        assert_eq!(
            (closed.ok(), host.is_root_mounted(root.path())),
            (Some(WorkspaceLifecycleOutcome::NotFound), true),
            "(the first close's answer, the second mount mounted)"
        );
    }

    /// A workspace builder whose tenants hand their stop to the test.
    struct StopBuilder {
        stops: tokio::sync::mpsc::UnboundedSender<Arc<TenantStop>>,
    }

    #[async_trait::async_trait]
    impl TenantBuilder for StopBuilder {
        async fn build_workspace(
            &self,
            _library: Library,
            workspace: Arc<Workspace>,
            config: &ServeConfig,
            _desktop: DesktopBridge,
            _unserve: UnserveMode,
            _control_identity: Option<String>,
        ) -> Result<TenantArtifacts, Error> {
            let cell: Arc<dyn WorkspaceCellHandle> =
                Arc::new(FakeWorkspaceCell(std::sync::Mutex::new(Some(workspace))));
            let mut artifacts = fake_artifacts(nest(&config.prefix, Router::new()), cell);
            let stop = Arc::new(TenantStop::default());
            artifacts.tasks = TenantTaskOwner::with_stop(
                Arc::new(tokio::sync::watch::channel(false).0),
                Vec::new(),
                Arc::clone(&stop),
            );
            let _ = self.stops.send(stop);
            Ok(artifacts)
        }

        async fn build_terminal(
            &self,
            library: Library,
            config: &ServeConfig,
            desktop: DesktopBridge,
            unserve: UnserveMode,
            options: TerminalTenantOptions,
            control_identity: Option<String>,
        ) -> Result<TenantArtifacts, Error> {
            FakeBuilder
                .build_terminal(library, config, desktop, unserve, options, control_identity)
                .await
        }
    }

    /// A close marks its tenant's stop a close, and a drain, the process's
    /// exit, leaves its tenants' stops exits and waits, within its bound,
    /// for a page still being told of the stop, ending once it is told.
    #[tokio::test]
    async fn a_close_marks_its_stop_and_a_drain_waits_for_the_pages_still_told() {
        let cfg = tempfile::TempDir::new().expect("config");
        let closed_root = tempfile::TempDir::new().expect("closed root");
        let drained_root = tempfile::TempDir::new().expect("drained root");
        let lib = Library::open_at(cfg.path().join("config.toml")).expect("library");
        lib.register_workspace(closed_root.path())
            .expect("register");
        lib.register_workspace(drained_root.path())
            .expect("register");
        let (stops_tx, mut stops) = tokio::sync::mpsc::unbounded_channel();
        let host = Arc::new(WorkspaceHost::new(
            lib,
            Arc::new(StopBuilder { stops: stops_tx }),
        ));
        host.open_registered_workspace(closed_root.path(), serve_config("/closed"))
            .await
            .expect("open");
        let closed_stop = stops.recv().await.expect("the closed tenant's stop");
        host.open_registered_workspace(drained_root.path(), serve_config("/drained"))
            .await
            .expect("open");
        let drained_stop = stops.recv().await.expect("the drained tenant's stop");
        assert_eq!(
            host.close_workspace("/closed", false).await.expect("close"),
            WorkspaceLifecycleOutcome::Completed
        );
        let page = drained_stop.telling();
        let mut drain = Box::pin(host.shutdown_all());
        let waited = tokio::time::timeout(Duration::from_millis(500), &mut drain)
            .await
            .is_err();
        drop(page);
        let drained = tokio::time::timeout(Duration::from_secs(5), drain).await;
        assert_eq!(
            (
                closed_stop.kind(),
                drained_stop.kind(),
                waited,
                matches!(drained, Ok(Ok(()))),
                *drained_stop.tasks_ended().borrow(),
            ),
            (
                crate::tenant::StopKind::Close,
                crate::tenant::StopKind::Exit,
                true,
                true,
                true,
            ),
            "(the closed stop, the drained stop, the drain waited for the page, it ended once \
             the page was told, the drained tasks' end told)"
        );
    }

    /// A removal that discards the unsaved text still holds the editors and
    /// writes what it can, but goes ahead over text in neither its file nor
    /// its record.
    #[tokio::test]
    async fn a_removal_that_discards_holds_the_editors_and_goes_ahead_over_unrecorded_text() {
        let (_cfg, root, host, seen) = holding_host(&["a.md"]).await;
        assert_eq!(
            host.remove_workspace_for_root_with(root.path(), false, UnsavedText::Discard)
                .await
                .expect("remove"),
            WorkspaceLifecycleOutcome::Completed
        );
        assert_eq!(
            holds(&seen),
            (1, 0, Some(true)),
            "(taken, held, held at clear)"
        );
    }

    /// A removal of a mounted workspace whose editor recovery store holds a
    /// record, or whose drafts hold text, refuses before it lets the
    /// workspace go: it stays mounted and registered, its writer lock held,
    /// its editors thawed. A CLI one release behind, told of a refusal, goes
    /// on to unregister the workspace and delete its metadata directory
    /// itself once the writer lock is free, and stops while it is held. A
    /// removal that discards that text goes ahead.
    #[tokio::test]
    async fn a_mounted_removal_refuses_over_recovery_text_before_it_lets_the_workspace_go() {
        for held in ["record", "draft"] {
            let (_cfg, root, host, seen) = holding_host(&[]).await;
            let paths = host
                .library()
                .workspace_paths_for(root.path())
                .expect("registered");
            let text = if held == "record" {
                paths.editor_sessions.join("v1/documents/a.md.json")
            } else {
                paths.drafts.join("kept/draft.md")
            };
            std::fs::create_dir_all(text.parent().unwrap()).unwrap();
            std::fs::write(&text, b"text in no file").unwrap();

            let removed = host.remove_workspace_for_root(root.path(), false).await;
            let lock_held = !chan_workspace::lock::is_free(&paths.lock);
            assert!(
                matches!(
                    &removed,
                    Err(Error::Core(ChanError::UnsavedRecoveryText { .. }))
                ),
                "the removal over a {held} answered {removed:?}"
            );
            assert_eq!(
                (
                    host.is_root_mounted(root.path()),
                    lock_held,
                    holds(&seen),
                    host.library().list_workspaces().len(),
                    text.is_file()
                ),
                (true, true, (1, 0, None), 1, true),
                "(mounted, writer lock held, (taken, held, held at clear), registered rows, the \
                 text kept) after the removal refused over a {held}"
            );
            assert_eq!(
                host.remove_workspace_for_root_with(root.path(), false, UnsavedText::Discard)
                    .await
                    .expect("the removal that discards"),
                WorkspaceLifecycleOutcome::Completed
            );
            assert!(host.library().list_workspaces().is_empty());
        }
    }

    /// A removal and a turn-off that would refuse over live terminals look at
    /// them before they hold the editors, so they freeze nothing.
    #[tokio::test]
    async fn a_close_refused_over_live_terminals_takes_no_hold() {
        let (_cfg, root, host, seen) = holding_host(&[]).await;
        let registry = {
            let workspaces = host.workspaces.read().expect("host lock");
            workspaces
                .get("/workspace")
                .expect("the mount")
                .artifacts
                .terminal_sessions
                .clone()
        };
        registry
            .create(CreateOptions {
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
                command: None,
                profile: None,
                env: Default::default(),
            })
            .expect("spawn PTY");
        let refused = Some(WorkspaceLifecycleOutcome::Refused {
            active_terminals: 1,
        });
        assert_eq!(
            host.remove_workspace_for_root(root.path(), false)
                .await
                .ok(),
            refused
        );
        assert_eq!(
            host.close_workspace_for_root(root.path(), false).await.ok(),
            refused
        );
        assert_eq!(holds(&seen), (0, 0, None), "(taken, held, held at clear)");
    }
}
