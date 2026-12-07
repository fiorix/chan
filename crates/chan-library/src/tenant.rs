//! The seams between the library core and the route layer that builds tenants.
//!
//! Two traits keep `chan-server → chan-library` acyclic while the host and the
//! control socket live here:
//!
//! - [`WorkspaceCellHandle`] -- how the host and the control socket reach a
//!   tenant's live workspace + its indexer, without naming `chan-server`'s
//!   `WorkspaceCell` / `Indexer` (which stay in the route layer). The route
//!   layer hands back an `Arc<dyn WorkspaceCellHandle>` over the shared cell.
//! - [`HostControl`] -- the slice of the host a control-socket connection
//!   reaches through a `Weak` back-reference: unmount a tenant (`chan close`)
//!   and read the library window set (`cs window list`). Lets the control
//!   socket hold `Weak<dyn HostControl>` instead of a concrete `WorkspaceHost`.

use std::any::Any;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Weak};
use std::time::Duration;

use async_trait::async_trait;
use chan_workspace::{Library, Workspace};
use tokio::sync::{broadcast, watch};
use tokio::task::{JoinError, JoinHandle};

use crate::desktop_window_ops::DesktopBridge;
use crate::session_presence::SessionRegistry;
use crate::terminal_sessions::{Registry as TerminalRegistry, TenantProgram};
use crate::window_presence::WindowPresence;
use crate::window_transfers::WindowTransfers;
use crate::windows::WindowRecord;
use crate::{Error, ServeConfig, WorkspaceLifecycleOutcome};

/// A handle to one tenant's live workspace cell, owned by the route layer
/// (it wraps `chan-server`'s `WorkspaceCell`, which holds the search indexer).
/// The host drives tenant teardown + reindex cancellation through this without
/// depending on the route layer's concrete cell type.
pub trait WorkspaceCellHandle: Send + Sync {
    /// The live `Arc<Workspace>`, or `None` for a terminal-only tenant, for a
    /// cell that holds no workspace, and for a cell that a storage reset or a
    /// metadata import holds for its swap.
    ///
    /// Must not wait for the cell: the host calls it from runtime workers and
    /// under its routing map's read guard, which every request takes.
    fn workspace(&self) -> Option<Arc<Workspace>>;

    /// Cancel any in-flight reindex (host shutdown / `cancel_all_reindex`).
    ///
    /// Must not wait for the cell either, for the same callers. Beside a
    /// held cell it cancels nothing: the host follows each cancel with
    /// [`clear`](Self::clear), which cancels the indexer of the cell as it
    /// is then.
    fn cancel_reindex(&self);

    /// Tear the cell down -- cancel the indexer, drop the watcher + the strong
    /// `Arc<Workspace>` -- and answer a `Weak` to the workspace plus its lock
    /// directory so the host can wait for the per-workspace flock to release
    /// before an immediate reopen. `None` when the cell was already cleared.
    ///
    /// The answer is a future: it waits for a cell that a reset or an import
    /// holds without a thread of the blocking pool, and the teardown's
    /// filesystem work (joining the watcher and the recovery worker) is its
    /// own job of the pool.
    fn clear(&self) -> ClearCell;

    /// Claim the tenant's hold on its editors, without waiting, for a removal
    /// or a turn-off that keeps the person's text before it closes anything.
    /// `None` while another hold of the tenant is in flight: one runs at a
    /// time, so a close that comes meanwhile is answered at once.
    ///
    /// The claimed hold is a future that waits without a thread of the
    /// blocking pool, its record and file writes leaf jobs of the pool: it
    /// freezes the tenant's editors, so no edit lands from here on, takes the
    /// workspace's cell within a bound, writes every document's and
    /// drawing's record, then flushes every session with every session open.
    /// It answers a hold that keeps the editors frozen until it drops,
    /// beside the paths whose text reached neither its file nor its recovery
    /// record; a cell another operation holds past the bound answers
    /// [`Error::EditorsStillWriting`], with the freeze let go. A close that
    /// refuses over those paths drops the hold, which thaws the editors with
    /// every session open; one that goes ahead keeps it through its close.
    /// One hold's end lets go of its own share of the freeze only. A hold
    /// whose writes run past the caller's bound keeps the editors frozen
    /// until they end, and the tenant's claim with them. A tenant with no
    /// editors holds nothing.
    fn hold_editors(&self) -> Option<PendingHold> {
        Some(Box::pin(async {
            Ok((Box::new(()) as EditorHold, Vec::new()))
        }))
    }
}

/// What [`WorkspaceCellHandle::clear`] answers: once the cell is torn down, a
/// `Weak` to the workspace it held and its lock directory, or `None` for a
/// cell already cleared.
pub type ClearCell = Pin<Box<dyn Future<Output = Option<(Weak<Workspace>, PathBuf)>> + Send>>;

/// What [`WorkspaceCellHandle::hold_editors`] keeps of a tenant's editors
/// until it drops.
pub type EditorHold = Box<dyn Any + Send>;

/// A claimed hold on a tenant's editors ([`WorkspaceCellHandle::hold_editors`]):
/// a future that answers the hold and the paths whose text reached neither
/// its file nor its record. A caller runs it as a task of its own, so a hold
/// whose writes outlast the caller's wait still ends and lets its freeze go.
pub type PendingHold =
    Pin<Box<dyn Future<Output = Result<(EditorHold, Vec<String>), Error>> + Send>>;

/// How long an exit waits for the editor sockets of the tenants it stops to
/// finish telling their pages what became of their text
/// ([`TenantStop::pages_told_by`]).
pub const EDITOR_PAGES_EXIT_BOUND: Duration = Duration::from_secs(2);

/// What a tenant's stop is to the pages editing in it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopKind {
    /// The process stops (a restart, an upgrade, a quit, a signal): the
    /// pages dial again once it is back, and their live editing goes on.
    Exit,
    /// The workspace is closed here for good (a turn-off, a removal, a
    /// standalone serve's close): the pages' live editing ends.
    Close,
}

/// A tenant's stop as the pages editing in it hear of it, shared by what
/// stops the tenant, which says what kind of stop it is, by its task owner,
/// which says when its tasks have ended, and by the route layer's editor
/// sockets, which tell their pages and are counted until they have.
///
/// A stop is the process's exit unless a closer marks it a close
/// ([`close`](Self::close)) before the tenant is told to stop. Once the
/// tenant's tasks have ended ([`tasks_ended`](Self::tasks_ended)), whether
/// they finished or were aborted at the end of their grace, no session's
/// close will reach a socket still waiting for one, so the socket tells its
/// page at once. An exit waits a short bound for those sockets
/// ([`pages_told_by`](Self::pages_told_by)), so the process does not end
/// before they have spoken.
#[derive(Debug)]
pub struct TenantStop {
    closing: std::sync::atomic::AtomicBool,
    tasks_ended: watch::Sender<bool>,
    telling: watch::Sender<usize>,
}

impl Default for TenantStop {
    fn default() -> Self {
        Self {
            closing: std::sync::atomic::AtomicBool::new(false),
            tasks_ended: watch::Sender::new(false),
            telling: watch::Sender::new(0),
        }
    }
}

impl TenantStop {
    /// Mark the stop a close, before the tenant is told to stop.
    pub fn close(&self) {
        self.closing
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// What the stop is: an exit unless it was marked a close.
    pub fn kind(&self) -> StopKind {
        if self.closing.load(std::sync::atomic::Ordering::SeqCst) {
            StopKind::Close
        } else {
            StopKind::Exit
        }
    }

    /// Whether the tenant's tasks have ended, to wait on.
    pub fn tasks_ended(&self) -> watch::Receiver<bool> {
        self.tasks_ended.subscribe()
    }

    fn end_tasks(&self) {
        self.tasks_ended.send_replace(true);
    }

    /// Count a socket that tells its page of this stop, until the returned
    /// guard drops.
    pub fn telling(self: &Arc<Self>) -> PageTelling {
        self.telling.send_modify(|telling| *telling += 1);
        PageTelling(Arc::clone(self))
    }

    /// Wait until no socket is still telling its page, or until
    /// `deadline`. Answers whether none is.
    pub async fn pages_told_by(&self, deadline: tokio::time::Instant) -> bool {
        let mut telling = self.telling.subscribe();
        let told = tokio::time::timeout_at(deadline, telling.wait_for(|telling| *telling == 0))
            .await
            .is_ok();
        told
    }
}

/// A socket counted as telling its page of its tenant's stop
/// ([`TenantStop::telling`]); dropping it counts the socket out.
#[derive(Debug)]
#[must_use = "the socket is counted only while this is held"]
pub struct PageTelling(Arc<TenantStop>);

impl Drop for PageTelling {
    fn drop(&mut self) {
        self.0.telling.send_modify(|telling| *telling -= 1);
    }
}

/// A tenant's standalone filesystem surface, as the host reaches it.
///
/// The host routes but never resolves: when `cs open` names a path outside its
/// workspace, the workspace tenant hands the absolute path to the host, and the
/// host hands it to whichever tenant actually mounted a filesystem. That tenant
/// resolves it through its own capability root and returns the `/ws` frame to
/// deliver, pre-serialized -- chan-library owns neither `MiniWorkspace` nor
/// `WindowCommand`, and does not need to.
///
/// Installed on [`TenantArtifacts`] only by a tenant that constructed the
/// surface, so `Option::is_some` IS the capability answer: no separate probe to
/// keep in sync with the thing it describes.
pub trait StandaloneFiles: Send + Sync {
    /// Resolve `requested` against this tenant's capability root and produce
    /// the frame that opens it in `window_id`, plus the path to name in the
    /// acknowledgement. `Err` when the path cannot be expressed there (outside
    /// the root, unresolvable, non-UTF-8), or when it names nothing that can
    /// be opened and `missing` refuses to create it -- the caller refuses
    /// rather than opening something other than what was named.
    /// `focus` controls whether the receiving window activates the tab.
    fn open_frame(
        &self,
        window_id: &str,
        requested: &Path,
        missing: MissingPath,
        focus: bool,
    ) -> Result<StandaloneOpenFrame, String>;

    /// The serialized `/ws` frame that opens a terminal tab in `window_id`
    /// starting in `cwd`, an absolute directory resolved against this tenant's
    /// capability root. `Err` when `cwd` is not a real directory there.
    fn term_new_frame(&self, window_id: &str, cwd: &Path) -> Result<String, String>;
}

/// What an open does with a path its filesystem surface cannot lstat: one
/// that is missing, escapes the surface's root, or went away between a
/// caller's check and the open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MissingPath {
    /// Create it empty and open it, as `cs open` does.
    Create,
    /// Refuse it with the surface's own reason and create nothing, for a
    /// caller that opens only what is there.
    Refuse,
}

/// What [`StandaloneFiles::open_frame`] hands back: the wire frame to deliver
/// and the resolved path, so the acknowledgement can name what was opened
/// without the host parsing the frame.
pub struct StandaloneOpenFrame {
    /// A serialized `/ws` `window_command` frame addressed to the window.
    pub frame: String,
    /// The resolved path, for the acknowledgement text.
    pub path: String,
}

/// The host operations a control-socket connection reaches through a `Weak`
/// back-reference (`WorkspaceHost` registers itself via `install_self`). Held
/// as `Weak<dyn HostControl>` so the control socket never names the concrete
/// host type.
#[async_trait]
pub trait HostControl: Send + Sync {
    /// Unmount the hosted tenant whose root matches `root` (the `chan close`
    /// over-the-host path).
    async fn close_workspace_for_root(
        &self,
        root: &Path,
        force: bool,
    ) -> Result<WorkspaceLifecycleOutcome, Error>;

    /// Remove the workspace at `root` from this host: unmount it, UNREGISTER it
    /// from the host library, and forget it from the on/off overlay -- the
    /// over-the-control-socket equivalent of the launcher's `DELETE
    /// /api/library/workspaces/{id}` (`chan workspace forget` / `chan workspace
    /// rm` of a workspace this host serves). Runs IN the host process so the
    /// host's in-memory library + the persisted overlay both reflect it (a
    /// CLI-local `config.toml` edit would leave the host's caches stale and the
    /// workspace lingering in the launcher / surviving a restart). `unsaved`
    /// decides the workspace's editor recovery records, which the removal
    /// refuses over unless the person discards that text.
    async fn remove_workspace_for_root(
        &self,
        root: &Path,
        force: bool,
        unsaved: chan_workspace::UnsavedText,
    ) -> Result<WorkspaceLifecycleOutcome, Error>;

    /// The full library window set -- every window across every tenant, as the
    /// authoritative records `cs window list` and the launcher render. Assembled
    /// from the window registry + live tenant + presence state.
    fn assemble_window_records(&self) -> Vec<WindowRecord>;

    /// Whether this host's registry still owns `window_id` in the named
    /// library and serving tenant. `Ok(false)` is confirmed absence or wrong
    /// ownership; unavailable registry or tenant state is an error. This is
    /// a bounded membership read, not a transaction with a later layout write.
    fn managed_window_exists(
        &self,
        library_id: &str,
        tenant_prefix: &str,
        window_id: &str,
    ) -> Result<bool, Error>;

    /// Authoritatively discard window `window_id`: drop its persisted registry
    /// row, reap its terminal sessions + layout blob, and fire the window watch
    /// so any live native window closes. `Ok(false)` when this host owns no such
    /// row (e.g. the row lives on a connected devserver). The single cleanup
    /// behind `cs window rm`, reached through the host weak so an offline/dead
    /// row is removable even with no desktop attached.
    fn discard_window(&self, window_id: &str) -> Result<bool, Error>;

    /// How many LIVE terminal sessions window `window_id` owns across this host's
    /// tenants -- the read-only count behind the `cs window rm` `--force` guard, so
    /// a removal that would kill running shells is refused unless forced.
    fn live_terminal_count(&self, window_id: &str) -> usize;

    /// Whether this host admits reverse tunnels from its terminal control sockets.
    fn hosts_tunnels(&self) -> bool;

    /// The host's reverse-tunnel registry. `cs tunnel` registers here through
    /// this weak while the desktop-dialed WebSocket routes attach on the
    /// host's launcher router; the shared registry is where a tenant-scoped
    /// command and the host-scoped routes meet.
    fn tunnel_registry(&self) -> Arc<chan_revtunnel::server::TunnelRegistry>;

    /// Open `requested` -- an absolute path outside the calling workspace -- in
    /// a standalone window of this host, reusing a live one and minting one
    /// when there is none. The workspace tenant calls this INSTEAD of refusing
    /// an escaping `cs open`, and never resolves the path itself: only the
    /// tenant that mounted a filesystem knows what that path means.
    ///
    /// `Err` when this host serves no filesystem surface, when the path cannot
    /// be expressed there, or when no window could be minted. Async because
    /// raising the target window goes through the desktop bridge.
    ///
    /// `missing` says what the resolving tenant does with a path that does
    /// not exist there.
    /// `focus` controls both tab selection and the host's desktop raise.
    async fn open_outside_workspace(
        &self,
        requested: &Path,
        caller_window_id: &str,
        missing: MissingPath,
        focus: bool,
    ) -> Result<OpenOutsideAck, Error>;
}

/// The outcome of [`HostControl::open_outside_workspace`], for the CLI line.
pub struct OpenOutsideAck {
    /// The resolved path, as the standalone surface spells it.
    pub path: String,
    /// The window the open went to.
    pub window_id: String,
    /// True when that window was minted for this open (so it has no socket yet
    /// and the frame was parked for its first attach).
    pub minted: bool,
    /// The workspace this path belongs to, when the library already serves one
    /// containing it. Named in the acknowledgement so the user knows an indexed
    /// view exists; the open still lands on the machine surface.
    pub inside_workspace: Option<String>,
    /// Where the window the file went to can be reached, when a browser-origin
    /// caller has no live page holding it. That surface must offer a tab. This
    /// carries the tenant prefix and bearer so the calling page can compose a URL against
    /// its own origin (which behind a gateway the server cannot know).
    pub open_in_browser: Option<BrowserWindowTarget>,
}

/// Enough for a browser tab to open a routed window without a live page.
pub struct BrowserWindowTarget {
    /// Route prefix of the tenant serving the window.
    pub prefix: String,
    /// That tenant's bearer.
    pub token: String,
}

/// How a control socket's process tears down the workspace named by a
/// `ControlRequest::Close` -- the server-decides-scope half of `chan close`.
/// The route layer's tenant builder builds it from an [`UnserveMode`] the
/// embedder picks, and it rides in the control socket's context.
#[derive(Clone)]
pub enum UnserveScope {
    /// A standalone `chan serve <root>`: unserve of `root` holds the
    /// tenant's editors through `editors`, refusing as a host's close does
    /// over text that reached neither its file nor its record, then fires the
    /// process graceful-shutdown signal, so the whole process exits and
    /// releases the flock. `root` guards against unserving a path this
    /// server does not serve.
    Standalone {
        root: PathBuf,
        shutdown_tx: Arc<watch::Sender<bool>>,
        editors: Arc<StandaloneEditors>,
    },
    /// A multi-tenant host (`chan devserver` / chan-desktop) that opted in via
    /// `WorkspaceHost::install_self`: unserve unmounts the matching tenant only
    /// and keeps the process alive. Held as `Weak<dyn HostControl>` so the
    /// control socket never names the concrete host type.
    Host(Weak<dyn HostControl>),
    /// A tenant whose process can't honor a control-socket unserve (a host that
    /// never registered a self-handle, or a standalone terminal with no
    /// workspace): the handler refuses rather than guess.
    Unsupported,
}

/// How a standalone serve's close reaches its tenant's editors: the
/// tenant's cell, installed once the tenant is built, whose
/// [`hold_editors`](WorkspaceCellHandle::hold_editors) the close takes, the
/// hold of a close that went ahead, kept until the process exits so the
/// editors stay frozen through its shutdown, and the tenant's stop, which
/// such a close marks a close before it signals the process to exit.
#[derive(Default)]
pub struct StandaloneEditors {
    cell: std::sync::OnceLock<Arc<dyn WorkspaceCellHandle>>,
    kept: std::sync::Mutex<Option<EditorHold>>,
    stop: Arc<TenantStop>,
}

impl StandaloneEditors {
    /// Editors whose close marks `stop`, the tenant's.
    pub fn with_stop(stop: Arc<TenantStop>) -> Self {
        Self {
            cell: std::sync::OnceLock::new(),
            kept: std::sync::Mutex::new(None),
            stop,
        }
    }

    /// The tenant's stop.
    pub fn stop(&self) -> &TenantStop {
        &self.stop
    }

    /// Install the tenant's cell; a second install is ignored.
    pub fn install(&self, cell: Arc<dyn WorkspaceCellHandle>) {
        let _ = self.cell.set(cell);
    }

    /// The tenant's cell, once installed.
    pub fn cell(&self) -> Option<Arc<dyn WorkspaceCellHandle>> {
        self.cell.get().cloned()
    }

    /// Keep `hold` until this drops, with the tenant at its shutdown.
    pub fn keep(&self, hold: EditorHold) {
        *self.kept.lock().unwrap_or_else(|error| error.into_inner()) = Some(hold);
    }
}

/// The embedder's choice of [`UnserveScope`] kind, passed to the tenant builder
/// (which fills in the standalone shutdown handle). A standalone `chan serve`
/// passes [`UnserveMode::Standalone`]; a `WorkspaceHost` passes
/// [`UnserveMode::Host`] once it registered its self-handle, else
/// [`UnserveMode::Unsupported`].
pub enum UnserveMode {
    Standalone,
    Host(Weak<dyn HostControl>),
    Unsupported,
}

/// Cooperative grace before unfinished tenant tasks are aborted and joined.
pub const TENANT_TASK_SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

/// Owns the background tasks whose lifetime is bounded by one tenant.
///
/// The route layer supplies only its eight existing terminal/session/document/
/// scene task handles (four for a terminal-only tenant) plus a clone of their
/// existing shutdown watch sender. Socket guards, the indexer, router state, and
/// domain session state retain their existing owners.
///
/// It also owns the tenant's [`TenantStop`], which it ends once its tasks are
/// joined, whether they finished within their grace or were aborted.
pub struct TenantTaskOwner {
    shutdown_tx: Arc<watch::Sender<bool>>,
    handles: Vec<JoinHandle<()>>,
    cancelled: bool,
    stop: Arc<TenantStop>,
}

impl TenantTaskOwner {
    /// Bind the existing tenant tasks to their existing cooperative shutdown
    /// signal.
    pub fn new(shutdown_tx: Arc<watch::Sender<bool>>, handles: Vec<JoinHandle<()>>) -> Self {
        Self::with_stop(shutdown_tx, handles, Arc::default())
    }

    /// [`new`](Self::new), with the tenant's `stop`, which its route layer
    /// shares with its editor sockets.
    pub fn with_stop(
        shutdown_tx: Arc<watch::Sender<bool>>,
        handles: Vec<JoinHandle<()>>,
        stop: Arc<TenantStop>,
    ) -> Self {
        Self {
            shutdown_tx,
            handles,
            cancelled: false,
            stop,
        }
    }

    /// The tenant's stop.
    pub fn stop(&self) -> &Arc<TenantStop> {
        &self.stop
    }

    /// Cancel cooperatively, then join every task against one common deadline.
    ///
    /// At the deadline every unfinished task is aborted before any of them is
    /// awaited again. The borrowing guard keeps all not-yet-reaped handles
    /// abort-on-drop if this future itself is cancelled.
    pub async fn shutdown(&mut self) {
        self.shutdown_with_grace(TENANT_TASK_SHUTDOWN_GRACE).await;
    }

    async fn shutdown_with_grace(&mut self, grace: Duration) {
        let mut shutdown = TenantTaskShutdownGuard::new(self);
        shutdown.owner.cancel();
        let deadline = tokio::time::Instant::now() + grace;
        let timed_out = {
            let cooperative = async {
                while !shutdown.owner.handles.is_empty() {
                    let result = (&mut shutdown.owner.handles[0]).await;
                    report_join_error(result);
                    drop(shutdown.owner.handles.swap_remove(0));
                }
            };
            tokio::time::timeout_at(deadline, cooperative)
                .await
                .is_err()
        };

        if timed_out {
            for handle in &shutdown.owner.handles {
                if !handle.is_finished() {
                    handle.abort();
                }
            }
            while !shutdown.owner.handles.is_empty() {
                let result = (&mut shutdown.owner.handles[0]).await;
                report_join_error(result);
                drop(shutdown.owner.handles.swap_remove(0));
            }
        }
        // No task of the tenant runs from here on, so no session's close
        // will reach a socket still waiting for one.
        shutdown.owner.stop.end_tasks();
        shutdown.disarm();
    }

    /// Synchronous fallback for an unwinding or cancelled hosted teardown.
    ///
    /// Callers that also clear a workspace cell invoke this first so no
    /// background task can observe the cleared cell after the fallback begins.
    pub fn cancel_and_abort(&mut self) {
        self.cancel();
        for handle in &self.handles {
            handle.abort();
        }
        self.stop.end_tasks();
    }

    fn cancel(&mut self) {
        if self.cancelled {
            return;
        }
        self.cancelled = true;
        if !*self.shutdown_tx.borrow() {
            let _ = self.shutdown_tx.send(true);
        }
    }

    /// How many task handles this owner joins on shutdown. Test-only: the
    /// route layer's builder pin reads it to prove every per-tenant task is
    /// owned, since a handle that falls out of the list keeps its task
    /// running past the tenant.
    #[cfg(any(test, feature = "test-util"))]
    pub fn task_count(&self) -> usize {
        self.handles.len()
    }
}

impl Drop for TenantTaskOwner {
    fn drop(&mut self) {
        self.cancel_and_abort();
    }
}

struct TenantTaskShutdownGuard<'a> {
    owner: &'a mut TenantTaskOwner,
    armed: bool,
}

impl<'a> TenantTaskShutdownGuard<'a> {
    fn new(owner: &'a mut TenantTaskOwner) -> Self {
        Self { owner, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TenantTaskShutdownGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.owner.cancel_and_abort();
        }
    }
}

fn report_join_error(result: Result<(), JoinError>) {
    if let Err(error) = result {
        if !error.is_cancelled() {
            tracing::error!(%error, "tenant background task panicked during shutdown");
        }
    }
}

/// What the route layer hands back per mounted tenant -- everything the host
/// needs to route to it, reconcile its windows, and tear it down. The
/// router-construction boundary: the host owns these; the route layer builds them
/// via [`TenantBuilder`]. This is the ex-`AppArtifacts`, reduced to the
/// host-facing surface, plus an opaque keep-alive for the route-layer pieces
/// the host only owns for lifetime (the MCP bridge and control socket).
pub struct TenantArtifacts {
    /// The tenant's axum app, dispatched under its route prefix.
    pub app: axum::Router,
    /// Persisted bearer for this tenant (`None` with `--no-token`).
    pub token: Option<String>,
    /// The tenant's PTY registry (window-session checks, scrollback, reap).
    pub terminal_sessions: Arc<TerminalRegistry>,
    /// The bounded owner of the existing terminal/session/document/scene tasks
    /// and their existing cooperative shutdown sender.
    pub tasks: TenantTaskOwner,
    /// Immutable SPA-facing URL prefix, set from the tenant's route prefix
    /// at construction and shared with its `AppState`.
    pub prefix: Arc<str>,
    /// Which window ids hold a live `/ws` socket -- the `connected` source for
    /// the window-record assembly.
    pub window_presence: Arc<WindowPresence>,
    /// The tenant's session registry (leader + followers). The host reads its
    /// `leader()` to gate leader-only mint/discard/visibility per target tenant
    /// and to publish the per-tenant leaders map in the window watch feed; the
    /// host also installs the aggregate change signal on it so a leader change
    /// wakes that feed.
    pub session_registry: Arc<SessionRegistry>,
    /// Window commands parked for a window of this tenant that has no socket
    /// YET, drained by its first `/ws` attach. The host parks here when it
    /// routes an open into a window it just minted; the same map the tenant's
    /// `/ws` handler drains, so the frame reaches the window that was created
    /// for it.
    pub pending_window_commands: Arc<crate::pending_window_commands::PendingWindowCommands>,
    /// This tenant's standalone filesystem surface, when it mounted one. The
    /// host routes an escaping `cs open` through it; `None` is the capability
    /// answer for every tenant that serves terminals alone (and for every
    /// workspace tenant, whose files are its workspace).
    pub standalone_files: Option<Arc<dyn StandaloneFiles>>,
    /// The tenant's `/ws` broadcast channel. The host sends targeted
    /// `window_command` frames for a window's record on it. Only that window's
    /// socket hears its discard, hide, show, or label command; native desktop
    /// windows reconcile their records separately.
    pub events_tx: broadcast::Sender<String>,
    /// Per-window in-flight transfer count -- the desktop close handler's
    /// "is a transfer running?" query (`tenant_has_active_transfer`).
    pub window_transfers: Arc<WindowTransfers>,
    /// Reach the tenant's live workspace + drive teardown/reindex-cancel
    /// without naming the route layer's `WorkspaceCell`.
    pub cell: Arc<dyn WorkspaceCellHandle>,
    /// Route-layer pieces the host only owns for the tenant's lifetime (MCP
    /// bridge, control socket, and app state). Opaque: the host never calls
    /// them. Dropping it unlinks or aborts the custom socket guards.
    pub keepalive: Box<dyn Any + Send + Sync>,
}

/// The route layer's tenant constructor, inverted so `chan-library`'s host
/// drives it without depending on `chan-server`. The route layer
/// (`chan-server`) implements this; the host holds an `Arc<dyn TenantBuilder>`
/// and calls it from `open_*`.
#[async_trait]
pub trait TenantBuilder: Send + Sync {
    /// Build a workspace tenant mounted under `config.prefix`.
    ///
    /// `control_identity` is the host's stable control-socket identity (see
    /// [`WorkspaceHost::install_control_identity`](
    /// crate::WorkspaceHost::install_control_identity)): `Some` makes the
    /// tenant bind its control socket at a path stable across server
    /// restarts, `None` keeps the pid-scoped path of a window-spawned server.
    async fn build_workspace(
        &self,
        library: Library,
        workspace: Arc<Workspace>,
        config: &ServeConfig,
        desktop: DesktopBridge,
        unserve: UnserveMode,
        control_identity: Option<String>,
    ) -> Result<TenantArtifacts, Error>;

    /// Build a workspace-less terminal tenant from `options`: what its PTYs
    /// run and where they start, an optional persisted per-window session
    /// dir, and the draft store root. `control_identity` as in
    /// [`build_workspace`](Self::build_workspace).
    async fn build_terminal(
        &self,
        library: Library,
        config: &ServeConfig,
        desktop: DesktopBridge,
        unserve: UnserveMode,
        options: TerminalTenantOptions,
        control_identity: Option<String>,
    ) -> Result<TenantArtifacts, Error>;

    /// The step a removal's unregister runs on the workspace's editor
    /// recovery store under its writer lock, before the guard looks: it
    /// removes the records that hold no text a file lacks, which the route
    /// layer, owning the records' format, can tell
    /// ([`SettleRecords`](chan_workspace::SettleRecords)). Removes nothing
    /// by default.
    fn settle_recovery_records(&self, _store: &chan_workspace::SidecarStore) {}
}

/// What a terminal tenant's PTYs run and where, and its durable stores.
#[derive(Debug, Clone, Default)]
pub struct TerminalTenantOptions {
    /// The tenant default program; `None` keeps the user's interactive shell.
    pub program: Option<TenantProgram>,
    /// Where the PTYs start, and the tenant root; `None` is the home
    /// directory.
    pub cwd: Option<PathBuf>,
    /// The persisted per-window layout store of a shared terminal tenant,
    /// which is also what lets it serve Files; `None` keeps layouts in
    /// memory.
    pub session_dir: Option<PathBuf>,
    /// The embedder-chosen state root for the tenant's per-library draft
    /// store (the desktop's chan home, a devserver's `devserver/` state dir);
    /// `None` serves no drafts, the posture control and single-purpose
    /// tenants keep. The embedder decides the path because only it knows
    /// which host identity it is, exactly like `session_dir`.
    pub drafts_store_root: Option<PathBuf>,
    /// The file that persists the tenant's bearer token (mode 0600), read
    /// back at every mount and created on the first, so a browser page that
    /// holds the token survives a server restart. The embedder names it and
    /// replaces it when its own bearer rotates; the devserver names one for
    /// its shared terminal tenant. `None` mints a fresh token at each mount.
    pub token_file: Option<PathBuf>,
}

/// The directory a terminal tenant's PTYs start in: `cwd` when the mount
/// names one, else the home directory, else `/`. Single-sourced so the
/// registry root chan-server builds and the hosted root the host reports
/// agree.
pub fn terminal_tenant_root(cwd: Option<&Path>) -> PathBuf {
    cwd.map(Path::to_path_buf)
        .or_else(dirs::home_dir)
        .unwrap_or_else(|| PathBuf::from("/"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::pending;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct DropCount(Arc<AtomicUsize>);

    impl Drop for DropCount {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn shutdown_joins_all_eight_cooperative_tasks() {
        let (shutdown_tx, _) = watch::channel(false);
        let shutdown_tx = Arc::new(shutdown_tx);
        let completed = Arc::new(AtomicUsize::new(0));
        let handles = (0..8)
            .map(|_| {
                let mut shutdown_rx = shutdown_tx.subscribe();
                let completed = Arc::clone(&completed);
                tokio::spawn(async move {
                    let _ = shutdown_rx.changed().await;
                    completed.fetch_add(1, Ordering::SeqCst);
                })
            })
            .collect();
        let mut owner = TenantTaskOwner::new(shutdown_tx, handles);

        owner.shutdown().await;

        assert_eq!(completed.load(Ordering::SeqCst), 8);
        assert!(owner.handles.is_empty());
    }

    // The paused clock makes the grace bound exact on any host: the
    // deadline below fires at precisely `grace` of virtual time, so a
    // loaded CI box cannot stretch `elapsed` into a red. tokio's
    // Instant rides the same paused clock; std's would not.
    #[tokio::test(start_paused = true)]
    async fn one_deadline_aborts_and_joins_every_stuck_task() {
        let (shutdown_tx, _) = watch::channel(false);
        let shutdown_tx = Arc::new(shutdown_tx);
        let dropped = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        let mut cooperative_rx = shutdown_tx.subscribe();
        handles.push(tokio::spawn(async move {
            let _ = cooperative_rx.changed().await;
        }));
        for _ in 0..4 {
            let dropped = Arc::clone(&dropped);
            handles.push(tokio::spawn(async move {
                let _drop = DropCount(dropped);
                pending::<()>().await;
            }));
        }
        let mut owner = TenantTaskOwner::new(shutdown_tx, handles);
        let start = tokio::time::Instant::now();
        let grace = Duration::from_millis(100);

        owner.shutdown_with_grace(grace).await;

        let elapsed = start.elapsed();
        assert!(elapsed >= grace, "deadline fired early: {elapsed:?}");
        assert!(
            elapsed < grace * 3,
            "shutdown multiplied grace by stuck handle count: {elapsed:?}"
        );
        assert_eq!(dropped.load(Ordering::SeqCst), 4);
        assert!(owner.handles.is_empty());
    }

    /// A tenant's stop is an exit until a closer marks it a close; its
    /// tasks' end is told once the owner has joined them, here after it
    /// aborted one at the end of its grace, and not before; and it counts
    /// the sockets still telling their pages until each lets go.
    #[tokio::test]
    async fn a_tenant_stop_says_its_kind_its_tasks_end_and_the_pages_still_told() {
        let (shutdown_tx, _) = watch::channel(false);
        let stuck = tokio::spawn(pending::<()>());
        let stop = Arc::new(TenantStop::default());
        let mut owner =
            TenantTaskOwner::with_stop(Arc::new(shutdown_tx), vec![stuck], Arc::clone(&stop));
        assert_eq!(stop.kind(), StopKind::Exit);
        stop.close();
        assert_eq!(stop.kind(), StopKind::Close);

        let mut ended = stop.tasks_ended();
        assert!(!*ended.borrow_and_update(), "ended before the shutdown");
        owner.shutdown_with_grace(Duration::from_millis(50)).await;
        assert!(
            *ended.borrow(),
            "the tasks' end after the owner aborted them"
        );

        let page = stop.telling();
        let soon = tokio::time::Instant::now() + Duration::from_millis(50);
        assert!(!stop.pages_told_by(soon).await, "a page still being told");
        drop(page);
        let soon = tokio::time::Instant::now() + Duration::from_millis(50);
        assert!(stop.pages_told_by(soon).await, "no page left to tell");
    }

    #[tokio::test]
    async fn cancelling_after_one_reap_keeps_only_unreaped_handles_guarded() {
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let shutdown_tx = Arc::new(shutdown_tx);
        let dropped = Arc::new(AtomicUsize::new(0));
        let task_dropped = Arc::clone(&dropped);
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let fast = tokio::spawn(async {});
        let stuck = tokio::spawn(async move {
            let _drop = DropCount(task_dropped);
            let _ = entered_tx.send(());
            pending::<()>().await;
        });
        entered_rx.await.expect("task entered");
        while !fast.is_finished() {
            tokio::task::yield_now().await;
        }
        let mut owner = TenantTaskOwner::new(shutdown_tx, vec![fast, stuck]);
        let mut shutdown = Box::pin(owner.shutdown_with_grace(Duration::from_secs(60)));
        tokio::select! {
            biased;
            _ = shutdown.as_mut() => panic!("stuck task completed shutdown"),
            _ = tokio::task::yield_now() => {}
        }

        drop(shutdown);
        shutdown_rx.changed().await.expect("shutdown signal");
        assert_eq!(
            owner.handles.len(),
            1,
            "completed handles must be removed before the next cancellable await"
        );
        owner.shutdown_with_grace(Duration::ZERO).await;

        assert!(*shutdown_rx.borrow());
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
        assert!(owner.handles.is_empty());
    }

    #[tokio::test]
    async fn owner_drop_cancels_and_aborts() {
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let shutdown_tx = Arc::new(shutdown_tx);
        let dropped = Arc::new(AtomicUsize::new(0));
        let task_dropped = Arc::clone(&dropped);
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let handle = tokio::spawn(async move {
            let _drop = DropCount(task_dropped);
            let _ = entered_tx.send(());
            pending::<()>().await;
        });
        entered_rx.await.expect("task entered");
        let owner = TenantTaskOwner::new(shutdown_tx, vec![handle]);

        drop(owner);
        shutdown_rx.changed().await.expect("shutdown signal");
        tokio::time::timeout(Duration::from_secs(1), async {
            while dropped.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("aborted task dropped");

        assert!(*shutdown_rx.borrow());
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
    }
}
