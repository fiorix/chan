// Background indexer driven by the existing watcher bridge.
//
// Two responsibilities:
//
//   1. On server start, kick off a full `Workspace::reindex` if the
//      workspace's index is empty (cold workspace / fresh schema bump).
//      Runs on the tokio blocking pool so the rest of `chan serve`
//      keeps responding.
//   2. Subscribe to the watcher's `WatchEvent` broadcast and
//      debounce per-path file changes into incremental
//      `Workspace::index_file_or_source_error` /
//      `Workspace::forget_file` calls.
//
// Status is exposed through a `Mutex<IndexStatus>` snapshot the
// `/api/index/status` endpoint reads for pollers, and every progress
// tick also rides the `/ws` progress broadcast
// (`bus::make_progress_broadcast`), so an open window follows it
// without polling.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chan_workspace::{
    ProgressCallback, ProgressEvent, ProgressStage, RecoveryAction, RecoveryOutcome, RecoveryPass,
    RecoveryStatus, SearchAggression, VcsKind, WatchEvent, WatchKind, Workspace,
    WorkspaceGeneration,
};
use serde::Serialize;
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;

const VCS_BURST_REBUILD_THRESHOLD: usize = 64;

/// Background embedding progress carried on `IndexStatus::Idle`. File-
/// based and monotonic: `done` is the number of files drained so far,
/// `total` the workspace file count. `done <= total` always (the
/// producer's per-batch chunk counters overshoot, so we report file
/// progress instead). Serialized camelCase to match the SPA.
///
/// `file` is the workspace-relative path of the last file the build reported
/// progress on. It carries the same live label the foreground build stamps on
/// `Building.file`, so the indexing-state endpoint can pulse the one directory
/// being embedded instead of the whole spine. The indexer publishes it as
/// `Some` for the whole sweep: a batch flush keeps the path of the file
/// reported before it.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct EmbedProgress {
    pub done: u32,
    pub total: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
}

/// Background-embed progress, owned independently of `IndexStatus`. The cold
/// build's embed pass writes it;
/// `set_idle` reads it when stamping `Idle`; the coordinator clears it when
/// the build resolves. Decoupling it from the status enum is what stops a
/// watcher reindex (status -> Reindexing -> Idle) from clobbering the embed
/// chip mid-pass: `set_idle` re-attaches the still-running progress instead
/// of forcing `embedding: None`.
type BgEmbed = Arc<Mutex<Option<EmbedProgress>>>;

/// Snapshot of indexer state. Returned verbatim by
/// `/api/index/status` (the frontend's IndexStatus tagged union).
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum IndexStatus {
    /// Initial scan in progress. `current` is 1-based, `total`
    /// counts the markdown files we found at scan start.
    Building {
        current: usize,
        total: usize,
        file: String,
    },
    /// One incremental re-index after a watcher event.
    Reindexing { file: String },
    /// Steady state. Counters mirror `Workspace::index_stats`.
    ///
    /// `embedding` is `Some` while a build's embedding pass is running and
    /// `None` once the pass returns. The status becomes
    /// `Idle { embedding: Some }` on the build's first embed batch, which
    /// follows a BM25 commit of the files indexed so far and can arrive long
    /// before the drain reaches the last file. Under that state the rest of
    /// the tree may still be being read, chunked and BM25-committed while
    /// vectors land, so search covers only what the latest commit holds.
    /// The status flips early because the status chip and the search
    /// route's indexing state read the flip; a long cold reindex would
    /// otherwise sit at `Building` until the whole build returns.
    Idle {
        indexed_docs: u64,
        indexed_vectors: u64,
        model: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        embedding: Option<EmbedProgress>,
    },
    /// The last operation failed; users are still allowed to query
    /// (over the previous index state).
    Error { message: String },
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum IndexerHealthStatus {
    Idle,
    Settling,
    Rebuilding,
    Error,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct IndexerHealth {
    pub status: IndexerHealthStatus,
    pub queue_depth: usize,
    pub last_event_at: Option<i64>,
    pub last_settled_at: Option<i64>,
    pub coalesced_rebuild: bool,
}

#[derive(Debug)]
struct IndexerTelemetry {
    queue_depth: usize,
    last_event_at: Option<i64>,
    last_settled_at: Option<i64>,
    coalesced_rebuild: bool,
}

#[derive(Clone)]
struct IndexerShared {
    status: Arc<Mutex<IndexStatus>>,
    telemetry: Arc<Mutex<IndexerTelemetry>>,
    bg_embed: BgEmbed,
    cancel: Arc<AtomicBool>,
    search_aggression: SearchAggression,
    /// The status message of the last full rebuild when it failed for good
    /// (a listing over its cap). The status keeps reading that error, past
    /// the per-file applies and reconciles that settle beside it, until the
    /// next full rebuild starts: none of them builds what the pass did not.
    final_failure: Arc<Mutex<Option<String>>>,
}

/// Handle to the background indexer. Drop it (or call `shutdown`)
/// to stop both the watcher loop and the in-flight initial build.
pub struct Indexer {
    status: Arc<Mutex<IndexStatus>>,
    telemetry: Arc<Mutex<IndexerTelemetry>>,
    rebuild_requester: RebuildRequester,
    /// Set to true on shutdown so the in-flight `Workspace::reindex`
    /// blocking task bails at its next per-file check. Without this
    /// the runtime drop after `serve()` returns would have to wait
    /// for the rebuild to finish naturally; on a large workspace that's
    /// minutes. Cancelled rebuilds leave the index in a clean
    /// "empty" state (no commit, graph cleared but not refilled),
    /// so the on-boot `indexed_docs == 0` trigger re-fires next run.
    cancel: Arc<AtomicBool>,
    /// Held weakly, as the coordinator and watcher tasks hold it, so that
    /// dropping the indexer can still reach the workspace to uninstall
    /// `recovery_driver` without keeping it alive.
    workspace: Weak<Workspace>,
    /// The driver installed at spawn. Uninstalled on drop, so the workspace
    /// stops counting on a coordinator that is gone.
    recovery_driver: Arc<dyn chan_workspace::RecoveryDriver>,
    /// Held to keep the spawned tasks alive for as long as the
    /// indexer is. Aborted on drop.
    _watcher_task: JoinHandle<()>,
    _coordinator_task: JoinHandle<()>,
}

impl std::fmt::Debug for Indexer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Indexer").finish()
    }
}

impl Drop for Indexer {
    fn drop(&mut self) {
        // Before the coordinator goes, so a pass requeued from here on reads
        // as unowned instead of waking a channel nobody drains. Only this
        // indexer's driver is removed: one a later spawn installed over the
        // same workspace stays.
        if let Some(workspace) = self.workspace.upgrade() {
            workspace.clear_recovery_driver(&self.recovery_driver);
        }
        self.cancel.store(true, Ordering::Relaxed);
        self._watcher_task.abort();
        self._coordinator_task.abort();
    }
}

impl Indexer {
    /// Spawn the indexer over `workspace`, tied to `watch_events`. If
    /// `initial_build` is true and the workspace's index reports zero
    /// chunks, kicks off a full rebuild on boot. `progress_sink` is
    /// the WS fan-out (see `bus::make_progress_broadcast`); per-file
    /// progress events forward there in addition to updating the
    /// local `IndexStatus` mutex behind `/api/index/status`.
    /// `events_tx` carries graph invalidations after each watcher apply.
    pub fn spawn(
        workspace: Arc<Workspace>,
        watch_events: broadcast::Receiver<WatchEvent>,
        initial_build: bool,
        search_aggression: SearchAggression,
        progress_sink: Arc<dyn ProgressCallback>,
        events_tx: broadcast::Sender<String>,
    ) -> Self {
        let stats = workspace.index_stats().unwrap_or_else(|e| {
            tracing::warn!("indexer: initial stats failed: {e}");
            chan_workspace::IndexStats {
                ready: false,
                indexed_docs: 0,
                indexed_vectors: 0,
                model: chan_workspace::DEFAULT_MODEL.to_owned(),
            }
        });
        let status = Arc::new(Mutex::new(IndexStatus::Idle {
            indexed_docs: stats.indexed_docs,
            indexed_vectors: stats.indexed_vectors,
            model: stats.model.clone(),
            embedding: None,
        }));
        // Shared embed-progress signal. Lives outside the
        // IndexStatus mutex so the watcher's Reindexing -> Idle transitions
        // never drop the cold-build embed chip.
        let bg_embed: BgEmbed = Arc::new(Mutex::new(None));
        let telemetry = Arc::new(Mutex::new(IndexerTelemetry {
            queue_depth: 0,
            last_event_at: None,
            last_settled_at: Some(now_unix()),
            coalesced_rebuild: false,
        }));
        let watch_context = WatchContext {
            vcs_kind: chan_workspace::detect_workspace_vcs(workspace.root()),
        };

        // Coordinator task: serializes "rebuild now" requests so
        // the watcher loop and the on-boot trigger can't both ask
        // for a full rebuild concurrently. Listening on an
        // unbounded mpsc since the bursts are tiny (one or two
        // requests per session) and dropping a request would just
        // leave the index stale.
        let cancel = Arc::new(AtomicBool::new(false));
        let shared = IndexerShared {
            status: status.clone(),
            telemetry: telemetry.clone(),
            bg_embed: bg_embed.clone(),
            cancel: cancel.clone(),
            search_aggression,
            final_failure: Arc::new(Mutex::new(None)),
        };
        let (rebuild_tx, rebuild_rx) = mpsc::unbounded_channel::<WorkspaceGeneration>();
        let workspace_weak = Arc::downgrade(&workspace);
        let rebuild_requester = RebuildRequester {
            workspace: workspace_weak.clone(),
        };
        let coordinator_task = spawn_coordinator(
            workspace_weak.clone(),
            shared.clone(),
            rebuild_rx,
            progress_sink.clone(),
            REBUILD_COOLDOWN,
        );
        // Install the driver before anything requests work, and before the
        // first poll can observe readiness. Installing also announces whatever
        // is already pending, which covers the passes parked between
        // `Workspace::open` and here.
        let recovery_driver: Arc<dyn chan_workspace::RecoveryDriver> =
            Arc::new(CoordinatorDriver { tx: rebuild_tx });
        workspace.set_recovery_driver(recovery_driver.clone());
        // Trigger a full rebuild when either side of the index is
        // empty. Checking BM25 alone misses the case where a prior
        // rebuild was killed mid-graph-pass: the graph DB stays
        // empty (cancellation leaves it cleared, see Workspace::reindex
        // doc) while BM25 still carries data from a much earlier
        // run, so without the graph check the server would never
        // notice and `/api/graph` would keep returning 0 nodes.
        let graph_empty = workspace
            .graph()
            .and_then(|g| g.files().map(|fs| fs.is_empty()))
            .unwrap_or_else(|e| {
                tracing::warn!("indexer: initial graph check failed: {e}");
                false
            });
        if initial_build && (stats.indexed_docs == 0 || graph_empty) {
            rebuild_requester.request();
        }
        // Drafts are real in-root files under the configured drafts dir
        // now, so the normal `Workspace::reindex` walk and the watcher
        // pick them up like any other path. No dedicated drafts boot
        // walk is needed.

        let watcher_task = spawn_watcher_loop(
            workspace_weak,
            shared,
            watch_events,
            rebuild_requester.clone(),
            watch_context,
            events_tx,
        );

        Self {
            status,
            telemetry,
            rebuild_requester,
            cancel,
            workspace: Arc::downgrade(&workspace),
            recovery_driver,
            _watcher_task: watcher_task,
            _coordinator_task: coordinator_task,
        }
    }

    /// Signal an in-flight rebuild to bail. Idempotent. Safe to call
    /// from any task; takes effect on the rebuild's next per-file
    /// check.
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    /// Whether a rebuild has been told to bail.
    #[cfg(test)]
    pub(crate) fn cancel_requested(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    /// Snapshot the current status. Cheap.
    pub fn snapshot(&self) -> IndexStatus {
        self.status.lock().unwrap().clone()
    }

    /// Snapshot the lightweight health view used by `/api/health`.
    pub fn health_snapshot(&self) -> IndexerHealth {
        let status = self.status.lock().unwrap().clone();
        let telemetry = self.telemetry.lock().unwrap();
        health_from(&status, &telemetry)
    }

    /// Ask the indexer to run a full rebuild. Returns immediately;
    /// the actual work runs on the blocking pool. The status flips
    /// to `Building` when the worker picks the request up.
    pub fn request_rebuild(&self) {
        self.rebuild_requester.request();
    }
}

#[derive(Clone)]
struct RebuildRequester {
    workspace: Weak<Workspace>,
}

impl RebuildRequester {
    /// Park a full rebuild. The coordinator hears about it through the
    /// workspace's recovery driver, so this path cannot request work the
    /// coordinator is never told to claim.
    fn request(&self) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        workspace.request_recovery(RecoveryAction::FullRebuild);
    }
}

/// The workspace's recovery driver, installed at spawn.
///
/// Every pass the workspace parks arrives here and is forwarded to the
/// coordinator, which is the only claimant a served workspace has. Routing all
/// of them through one channel is what stops a pass from being parked by a path
/// that forgot to poke the coordinator: no caller has to remember the poke.
///
/// A later `Indexer::spawn` over the same workspace replaces this driver rather
/// than stacking on it, and dropping an indexer uninstalls its own driver while
/// leaving a successor's in place. A coordinator that stops with its driver
/// still installed closes the channel: sends then fail, and the driver reports
/// itself closed so the workspace counts the pass as unowned.
struct CoordinatorDriver {
    tx: mpsc::UnboundedSender<WorkspaceGeneration>,
}

impl chan_workspace::RecoveryDriver for CoordinatorDriver {
    fn wake(&self, generation: WorkspaceGeneration) {
        // A failed send means the receiver is gone, which `is_closed` reports.
        let _ = self.tx.send(generation);
    }

    fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }
}

/// Minimum spacing between consecutive full rebuilds. The rebuild
/// triggers (watcher-channel lag, the VCS-burst threshold, provider
/// errors, `.git/HEAD` writes) are level-triggered: under a sustained
/// build storm they keep arriving. Without a cooldown, one trigger
/// per rebuild-duration keeps full-tree rebuilds running back-to-back
/// forever (the buckos livelock). 30 s bounds the damage to two full
/// walks a minute while a storm runs; ordinary one-shot rebuilds
/// (boot, manual reindex) never notice it. The per-file debounced
/// path is unaffected.
const REBUILD_COOLDOWN: Duration = Duration::from_secs(30);

/// Refresh failures per coordinator activation: the first requeues the pass for
/// one retry, and the second, or any later one, completes the generation with
/// the refresh still owed. The count starts at zero each time the idle
/// coordinator takes a wake and again after a pass completes with nothing
/// owed. A failed pass action neither adds to it nor resets it, so an action
/// failure between two refresh failures does not buy another retry. Persistent
/// report-write failures must not keep the single recovery coordinator busy
/// forever; the obligation outlives the activation, and the next claimed pass
/// whose action succeeds tries the refresh again.
const MAX_REPORT_REFRESH_ATTEMPTS: usize = 2;

/// A recovery pass this coordinator claimed and has not finished.
///
/// The coordinator task can be aborted at any await while it holds a pass
/// (dropping an `Indexer` aborts it), and a blocking run it already spawned
/// keeps going to completion regardless. Dropping an unfinished claim hands the
/// pass back as a retry, so the workspace's single active slot is released and
/// the next claimant over the workspace can make progress. The claim travels
/// into the blocking run and back, so the slot is released only once that run
/// has ended and two runs of one workspace's recovery never overlap.
struct ClaimedPass {
    workspace: Weak<Workspace>,
    pass: Option<RecoveryPass>,
}

impl ClaimedPass {
    fn finish(
        mut self,
        workspace: &Workspace,
        outcome: RecoveryOutcome,
    ) -> chan_workspace::Result<RecoveryStatus> {
        let pass = self.pass.take().expect("a claimed pass is finished once");
        workspace.finish_recovery(pass, outcome)
    }
}

impl Drop for ClaimedPass {
    fn drop(&mut self) {
        let Some(pass) = self.pass.take() else {
            return;
        };
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        if let Err(error) = workspace.finish_recovery(pass, RecoveryOutcome::Retry) {
            tracing::warn!(?error, "failed to requeue an abandoned recovery pass");
        }
    }
}

enum RecoveryPassResult {
    Complete,
    ActionFailed(chan_workspace::ChanError),
    ReportRefreshFailed(chan_workspace::ChanError),
}

#[cfg(test)]
static COORDINATOR_RETRY_FAILURE: std::sync::OnceLock<Mutex<Option<std::path::PathBuf>>> =
    std::sync::OnceLock::new();

#[cfg(test)]
fn arm_coordinator_retry_failure(root: std::path::PathBuf) {
    *COORDINATOR_RETRY_FAILURE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap() = Some(root);
}

#[cfg(test)]
fn take_coordinator_retry_failure(root: &std::path::Path) -> bool {
    let mut failure = COORDINATOR_RETRY_FAILURE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap();
    if failure.as_deref() == Some(root) {
        failure.take();
        true
    } else {
        false
    }
}

#[cfg(test)]
struct CoordinatorRefreshFailure {
    passes: usize,
    refreshes: usize,
    /// When each pass, counted from 1, began running on the blocking pool.
    started: Vec<Instant>,
    /// Passes, counted from 1, whose action fails instead of running.
    failed_actions: Vec<usize>,
    /// Request a reconcile once, from the coordinator, after `finish_recovery`
    /// completes a pass with the refresh still owed and before the coordinator
    /// drains its wake channel.
    reconcile_after_owed_completion: bool,
    pass_tx: tokio::sync::mpsc::UnboundedSender<usize>,
}

#[cfg(test)]
static COORDINATOR_REFRESH_FAILURES: std::sync::OnceLock<
    Mutex<HashMap<std::path::PathBuf, CoordinatorRefreshFailure>>,
> = std::sync::OnceLock::new();

#[cfg(test)]
fn arm_coordinator_refresh_failure(
    root: std::path::PathBuf,
    pass_tx: tokio::sync::mpsc::UnboundedSender<usize>,
) {
    let previous = COORDINATOR_REFRESH_FAILURES
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .insert(
            root,
            CoordinatorRefreshFailure {
                passes: 0,
                refreshes: 0,
                started: Vec::new(),
                failed_actions: Vec::new(),
                reconcile_after_owed_completion: false,
                pass_tx,
            },
        );
    assert!(
        previous.is_none(),
        "coordinator refresh probe already armed"
    );
}

#[cfg(test)]
fn fail_coordinator_action_on_pass(root: &std::path::Path, pass: usize) {
    COORDINATOR_REFRESH_FAILURES
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .get_mut(root)
        .expect("coordinator refresh probe is not armed")
        .failed_actions
        .push(pass);
}

#[cfg(test)]
fn request_reconcile_after_owed_completion(root: &std::path::Path) {
    COORDINATOR_REFRESH_FAILURES
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .get_mut(root)
        .expect("coordinator refresh probe is not armed")
        .reconcile_after_owed_completion = true;
}

/// Report whether an armed probe scripted a reconcile request after this owed
/// completion, clearing the script so the request is made once.
#[cfg(test)]
fn take_reconcile_after_owed_completion(root: &std::path::Path) -> bool {
    COORDINATOR_REFRESH_FAILURES
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .get_mut(root)
        .is_some_and(|probe| std::mem::take(&mut probe.reconcile_after_owed_completion))
}

/// Count a coordinator pass for an armed probe, and report whether the probe
/// scripted that pass's action to fail.
#[cfg(test)]
fn record_coordinator_refresh_failure_pass(root: &std::path::Path) -> bool {
    let mut probes = COORDINATOR_REFRESH_FAILURES
        .get_or_init(Default::default)
        .lock()
        .unwrap();
    let Some(probe) = probes.get_mut(root) else {
        return false;
    };
    probe.passes += 1;
    probe.started.push(Instant::now());
    let _ = probe.pass_tx.send(probe.passes);
    probe.failed_actions.contains(&probe.passes)
}

#[cfg(test)]
fn fail_coordinator_report_refresh(root: &std::path::Path) -> bool {
    let mut probes = COORDINATOR_REFRESH_FAILURES
        .get_or_init(Default::default)
        .lock()
        .unwrap();
    let Some(probe) = probes.get_mut(root) else {
        return false;
    };
    probe.refreshes += 1;
    true
}

#[cfg(test)]
fn take_coordinator_refresh_failure(root: &std::path::Path) -> (usize, usize) {
    COORDINATOR_REFRESH_FAILURES
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .remove(root)
        .map(|probe| (probe.passes, probe.refreshes))
        .unwrap_or_default()
}

/// When each probed pass began, removing nothing: the probe stays armed.
#[cfg(test)]
fn coordinator_pass_starts(root: &std::path::Path) -> Vec<Instant> {
    COORDINATOR_REFRESH_FAILURES
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .get(root)
        .map(|probe| probe.started.clone())
        .unwrap_or_default()
}

#[cfg(test)]
struct CoordinatorPassPause {
    reached: std::sync::mpsc::SyncSender<()>,
    release: std::sync::mpsc::Receiver<()>,
}

#[cfg(test)]
static COORDINATOR_PASS_PAUSES: std::sync::OnceLock<
    Mutex<HashMap<std::path::PathBuf, CoordinatorPassPause>>,
> = std::sync::OnceLock::new();

#[cfg(test)]
static COORDINATOR_AFTER_FINISH_PAUSES: std::sync::OnceLock<
    Mutex<HashMap<std::path::PathBuf, CoordinatorFinishPause>>,
> = std::sync::OnceLock::new();

#[cfg(test)]
static COORDINATOR_BEFORE_FINISH_PAUSES: std::sync::OnceLock<
    Mutex<HashMap<std::path::PathBuf, CoordinatorFinishPause>>,
> = std::sync::OnceLock::new();

#[cfg(test)]
struct CoordinatorFinishPause {
    outcome: RecoveryOutcome,
    pause: CoordinatorPassPause,
}

#[cfg(test)]
fn arm_coordinator_after_finish_pause(
    root: std::path::PathBuf,
    outcome: RecoveryOutcome,
) -> (
    std::sync::mpsc::Receiver<()>,
    std::sync::mpsc::SyncSender<()>,
) {
    let (reached_tx, reached_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    let previous = COORDINATOR_AFTER_FINISH_PAUSES
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .insert(
            root,
            CoordinatorFinishPause {
                outcome,
                pause: CoordinatorPassPause {
                    reached: reached_tx,
                    release: release_rx,
                },
            },
        );
    assert!(
        previous.is_none(),
        "coordinator after-finish pause already armed"
    );
    (reached_rx, release_tx)
}

#[cfg(test)]
fn coordinator_after_finish_pause(root: &std::path::Path, outcome: RecoveryOutcome) {
    let mut pauses = COORDINATOR_AFTER_FINISH_PAUSES
        .get_or_init(Default::default)
        .lock()
        .unwrap();
    let pause = if pauses
        .get(root)
        .is_some_and(|pause| pause.outcome == outcome)
    {
        pauses.remove(root)
    } else {
        None
    };
    drop(pauses);
    if let Some(pause) = pause {
        let _ = pause.pause.reached.send(());
        let _ = pause.pause.release.recv();
    }
}

#[cfg(test)]
fn arm_coordinator_before_finish_pause(
    root: std::path::PathBuf,
    outcome: RecoveryOutcome,
) -> (
    std::sync::mpsc::Receiver<()>,
    std::sync::mpsc::SyncSender<()>,
) {
    let (reached_tx, reached_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    let previous = COORDINATOR_BEFORE_FINISH_PAUSES
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .insert(
            root,
            CoordinatorFinishPause {
                outcome,
                pause: CoordinatorPassPause {
                    reached: reached_tx,
                    release: release_rx,
                },
            },
        );
    assert!(
        previous.is_none(),
        "coordinator before-finish pause already armed"
    );
    (reached_rx, release_tx)
}

#[cfg(test)]
fn coordinator_before_finish_pause(root: &std::path::Path, outcome: RecoveryOutcome) {
    let mut pauses = COORDINATOR_BEFORE_FINISH_PAUSES
        .get_or_init(Default::default)
        .lock()
        .unwrap();
    let pause = if pauses
        .get(root)
        .is_some_and(|pause| pause.outcome == outcome)
    {
        pauses.remove(root)
    } else {
        None
    };
    drop(pauses);
    if let Some(pause) = pause {
        let _ = pause.pause.reached.send(());
        let _ = pause.pause.release.recv();
    }
}

/// Hold the next coordinator pass over `root` on the blocking pool, after it
/// is claimed and before its action runs, until the returned sender releases
/// it (or is dropped). The receiver hears when the pass reaches the hold.
#[cfg(test)]
fn arm_coordinator_pass_pause(
    root: std::path::PathBuf,
) -> (
    std::sync::mpsc::Receiver<()>,
    std::sync::mpsc::SyncSender<()>,
) {
    let (reached_tx, reached_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    let previous = COORDINATOR_PASS_PAUSES
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .insert(
            root,
            CoordinatorPassPause {
                reached: reached_tx,
                release: release_rx,
            },
        );
    assert!(previous.is_none(), "coordinator pass pause already armed");
    (reached_rx, release_tx)
}

#[cfg(test)]
fn coordinator_pass_pause(root: &std::path::Path) {
    let pause = COORDINATOR_PASS_PAUSES
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .remove(root);
    if let Some(pause) = pause {
        let _ = pause.reached.send(());
        let _ = pause.release.recv();
    }
}

/// Coordinator task: drains recovery requests to the newest required
/// workspace generation and keeps claiming and running passes until that
/// generation is complete. It executes every action the workspace can park
/// (replay, reconcile, full rebuild), because for a served workspace it is the
/// only claimant there is: a pass it declines converges nowhere. Its progress
/// callback updates the local status mutex AND forwards each tick to the WS
/// fan-out so the frontend's status pill animates in real time. Without the WS
/// forward we'd be polling `/api/index/status` at a coarse cadence; with it we
/// get every per-file event.
fn spawn_coordinator(
    workspace: Weak<Workspace>,
    shared: IndexerShared,
    mut rx: mpsc::UnboundedReceiver<WorkspaceGeneration>,
    progress_sink: Arc<dyn ProgressCallback>,
    cooldown: Duration,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut next_start_at = Instant::now();
        // Set when a pass action fails: the requeued pass is not claimed again
        // before this, so a persistent failure retries once per cooldown
        // instead of back to back.
        let mut retry_at: Option<Instant> = None;
        while let Some(mut required_generation) = rx.recv().await {
            let mut report_refresh_attempts = 0;
            required_generation = drain_required_generation(&mut rx, required_generation);
            loop {
                if shared.cancel.load(Ordering::Relaxed) {
                    break;
                }
                let Some(workspace_w) = workspace.upgrade() else {
                    return;
                };
                required_generation = drain_required_generation(&mut rx, required_generation);
                let recovery = workspace_w.recovery_status();
                if recovery.completed_generation >= required_generation
                    && recovery.active.is_none()
                    && recovery.pending.is_none()
                {
                    reconcile_idle(&workspace, &shared);
                    break;
                }
                if recovery.active.is_some() {
                    drop(workspace_w);
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    continue;
                }
                if let Some(at) = retry_at {
                    let delay = at.saturating_duration_since(Instant::now());
                    if !delay.is_zero() {
                        drop(workspace_w);
                        tokio::time::sleep(delay).await;
                        continue;
                    }
                }
                let Some(pass) = workspace_w.begin_recovery() else {
                    drop(workspace_w);
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    continue;
                };
                let claim = ClaimedPass {
                    workspace: workspace.clone(),
                    pass: Some(pass),
                };
                let full_rebuild = pass.action == RecoveryAction::FullRebuild;
                drop(workspace_w);
                // Only full rebuilds ride the storm cooldown. A reconcile or a
                // replay is bounded work over derived state, and holding one
                // back keeps the workspace in `recovering` for no gain.
                if full_rebuild {
                    let delay = next_start_at.saturating_duration_since(Instant::now());
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                }

                let Some(workspace_for_pass) = workspace.upgrade() else {
                    return;
                };
                let status_w = shared.status.clone();
                let cancel_w = shared.cancel.clone();
                let progress_w = progress_sink.clone();
                let bg_embed_w = shared.bg_embed.clone();
                let aggression = shared.search_aggression;
                // A reconcile or replay leaves the status alone: neither
                // reports per-file progress, and readiness already says the
                // workspace is recovering.
                if full_rebuild {
                    *shared.final_failure.lock().unwrap() = None;
                    *status_w.lock().unwrap() = IndexStatus::Building {
                        current: 0,
                        total: 0,
                        file: String::new(),
                    };
                }
                let workspace_weak = Arc::downgrade(&workspace_for_pass);
                let joined = tokio::task::spawn_blocking(move || {
                    let run = move || {
                        let progress = StatusUpdater {
                            status: status_w,
                            forward: progress_w,
                            workspace: workspace_weak,
                            embed: Mutex::new(EmbedPhaseState::default()),
                            bg_embed: bg_embed_w,
                        };
                        #[cfg(test)]
                        coordinator_pass_pause(workspace_for_pass.root());
                        #[cfg(test)]
                        if record_coordinator_refresh_failure_pass(workspace_for_pass.root()) {
                            return RecoveryPassResult::ActionFailed(
                                chan_workspace::ChanError::Io(
                                    "injected coordinator action failure".to_string(),
                                ),
                            );
                        }
                        #[cfg(test)]
                        if take_coordinator_retry_failure(workspace_for_pass.root()) {
                            return RecoveryPassResult::ActionFailed(
                                chan_workspace::ChanError::Io(
                                    "injected coordinator retry".to_string(),
                                ),
                            );
                        }
                        // Every action the workspace can park is executed here.
                        // Refusing one strands it: the coordinator is the only
                        // claimant a served workspace has, so a refusal is
                        // terminal for that pass rather than a deferral.
                        let result = match pass.action {
                            RecoveryAction::FullRebuild => workspace_for_pass
                                .run_full_rebuild_pass(pass, Some(&cancel_w), &progress, aggression)
                                .map(|_| ()),
                            RecoveryAction::Reconcile => workspace_for_pass.reconcile().map(|_| ()),
                            RecoveryAction::Replay => {
                                workspace_for_pass.replay_pending_writes().map(|_| ())
                            }
                        };
                        if let Err(error) = result {
                            return RecoveryPassResult::ActionFailed(error);
                        }
                        #[cfg(test)]
                        if fail_coordinator_report_refresh(workspace_for_pass.root()) {
                            return RecoveryPassResult::ReportRefreshFailed(
                                chan_workspace::ChanError::Io(
                                    "injected persistent report refresh failure".to_string(),
                                ),
                            );
                        }
                        match workspace_for_pass.refresh_persisted_report_if_owed() {
                            Ok(()) => RecoveryPassResult::Complete,
                            Err(error) => RecoveryPassResult::ReportRefreshFailed(error),
                        }
                    };
                    (run(), claim)
                })
                .await;
                let (result, claim) = match joined {
                    Ok((result, claim)) => (Ok(result), Some(claim)),
                    Err(error) => (Err(error), None),
                };

                *shared.bg_embed.lock().unwrap() = None;
                let outcome = match &result {
                    Ok(RecoveryPassResult::Complete) => {
                        report_refresh_attempts = 0;
                        RecoveryOutcome::Complete
                    }
                    Ok(RecoveryPassResult::ReportRefreshFailed(_)) => {
                        report_refresh_attempts += 1;
                        if report_refresh_attempts >= MAX_REPORT_REFRESH_ATTEMPTS {
                            RecoveryOutcome::CompleteWithReportRefreshOwed
                        } else {
                            RecoveryOutcome::Retry
                        }
                    }
                    Ok(RecoveryPassResult::ActionFailed(error))
                        if action_failure_is_final(error) =>
                    {
                        RecoveryOutcome::Failed
                    }
                    Ok(RecoveryPassResult::ActionFailed(_)) | Err(_) => RecoveryOutcome::Retry,
                };
                let Some(workspace_w) = workspace.upgrade() else {
                    return;
                };
                required_generation = drain_required_generation(&mut rx, required_generation);
                let before = workspace_w.recovery_status();
                let final_pass = before.pending.is_none()
                    && before
                        .active
                        .is_some_and(|active| active.generation >= required_generation);
                // A ready generation must never expose the prior pass's Building
                // or Error status. Publish the terminal status before finish_recovery
                // makes that generation ready.
                let mut published_idle_stats = false;
                let final_status_published = match (&result, outcome) {
                    (Ok(RecoveryPassResult::Complete), RecoveryOutcome::Complete)
                    | (
                        Ok(RecoveryPassResult::ReportRefreshFailed(_)),
                        RecoveryOutcome::CompleteWithReportRefreshOwed,
                    ) if final_pass => {
                        published_idle_stats = publish_idle_status(&workspace_w, &shared);
                        true
                    }
                    (Ok(RecoveryPassResult::ActionFailed(error)), RecoveryOutcome::Failed) => {
                        let message = action_error_message(error);
                        if full_rebuild {
                            tracing::warn!(%message, "indexer: full rebuild failed for this pass");
                            *shared.final_failure.lock().unwrap() = Some(message.clone());
                        }
                        *shared.status.lock().unwrap() = IndexStatus::Error { message };
                        true
                    }
                    _ => false,
                };
                #[cfg(test)]
                coordinator_before_finish_pause(workspace_w.root(), outcome);
                let finished = match claim {
                    Some(claim) => claim.finish(&workspace_w, outcome),
                    // The run panicked or never started, and dropping its
                    // claim on the way out has already requeued the pass.
                    None => Ok(workspace_w.recovery_status()),
                };
                let recovery = match finished {
                    Ok(recovery) => recovery,
                    Err(error) => {
                        *shared.status.lock().unwrap() = IndexStatus::Error {
                            message: error.to_string(),
                        };
                        break;
                    }
                };
                // A request can arrive after the final-pass snapshot. Only the
                // completed recovery state can justify a settled timestamp.
                if published_idle_stats && recovery.is_ready() {
                    stamp_settled(&shared.telemetry);
                }
                #[cfg(test)]
                coordinator_after_finish_pause(workspace_w.root(), outcome);
                if full_rebuild {
                    next_start_at = Instant::now() + cooldown;
                }
                retry_at = match &result {
                    Ok(RecoveryPassResult::ActionFailed(chan_workspace::ChanError::Cancelled)) => {
                        None
                    }
                    Ok(RecoveryPassResult::ActionFailed(error))
                        if action_failure_is_final(error) =>
                    {
                        None
                    }
                    Ok(RecoveryPassResult::ActionFailed(_)) | Err(_) => {
                        Some(Instant::now() + cooldown)
                    }
                    Ok(_) => None,
                };
                #[cfg(test)]
                if outcome == RecoveryOutcome::CompleteWithReportRefreshOwed
                    && take_reconcile_after_owed_completion(workspace_w.root())
                {
                    workspace_w.request_recovery(RecoveryAction::Reconcile);
                }
                required_generation = drain_required_generation(&mut rx, required_generation);

                match &result {
                    Ok(RecoveryPassResult::Complete) => {
                        if recovery.is_ready()
                            && recovery.completed_generation >= required_generation
                        {
                            if !final_status_published {
                                reconcile_idle(&workspace, &shared);
                            }
                        } else {
                            mark_coalesced_rebuild(&shared.telemetry);
                            *shared.status.lock().unwrap() = IndexStatus::Building {
                                current: 0,
                                total: 0,
                                file: String::new(),
                            };
                        }
                    }
                    Ok(RecoveryPassResult::ActionFailed(chan_workspace::ChanError::Cancelled)) => {
                        tracing::info!("indexer: rebuild cancelled");
                        if recovery.is_ready() {
                            reconcile_idle(&workspace, &shared);
                        }
                    }
                    Ok(RecoveryPassResult::ActionFailed(error)) => {
                        if !final_status_published {
                            let message = action_error_message(error);
                            *shared.status.lock().unwrap() = IndexStatus::Error { message };
                        }
                    }
                    Ok(RecoveryPassResult::ReportRefreshFailed(error)) => {
                        tracing::warn!(
                            attempt = report_refresh_attempts,
                            max_attempts = MAX_REPORT_REFRESH_ATTEMPTS,
                            ?error,
                            "persisted report refresh failed"
                        );
                        if recovery.is_ready() {
                            if !final_status_published {
                                reconcile_idle(&workspace, &shared);
                            }
                        } else {
                            *shared.status.lock().unwrap() = IndexStatus::Error {
                                message: error.to_string(),
                            };
                        }
                    }
                    Err(error) => {
                        *shared.status.lock().unwrap() = IndexStatus::Error {
                            message: format!("rebuild task: {error}"),
                        };
                    }
                }
                if matches!(
                    &result,
                    Ok(RecoveryPassResult::ActionFailed(
                        chan_workspace::ChanError::Cancelled
                    ))
                ) || shared.cancel.load(Ordering::Relaxed)
                {
                    break;
                }
                // `recovery` is the status `finish_recovery` read, and the drain
                // above ran after that read. A generation requested in between
                // shows only in `required_generation`, and the drain consumed
                // its wake, so this activation must claim it. Any result that
                // gets here ends the activation only once that generation is
                // complete and nothing is pending.
                if recovery.completed_generation >= required_generation
                    && recovery.pending.is_none()
                {
                    break;
                }
            }
        }
    })
}

/// Whether a failed pass action fails the same way however often the pass
/// runs. A listing over its cap does: the tree has to change, or the excluded
/// directories, before a pass can pass, and both start a pass of their own.
/// Such a pass is finished as failed rather than retried on the cooldown.
fn action_failure_is_final(error: &chan_workspace::ChanError) -> bool {
    matches!(error, chan_workspace::ChanError::ListingTooLarge { .. })
}

/// The index status message for a failed pass action. A listing over its cap
/// is the one failure a setting fixes, so its message names the setting: the
/// directories the index leaves out.
fn action_error_message(error: &chan_workspace::ChanError) -> String {
    match error {
        chan_workspace::ChanError::ListingTooLarge { limit, .. } => format!(
            "the search index has more than {} files to read; add the directories it \
             should skip under Settings > This workspace > Excluded directories",
            grouped(*limit)
        ),
        other => other.to_string(),
    }
}

/// `n` with a comma between each group of three digits, as the chip reads
/// it: 500,000.
fn grouped(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

fn drain_required_generation(
    rx: &mut mpsc::UnboundedReceiver<WorkspaceGeneration>,
    mut required: WorkspaceGeneration,
) -> WorkspaceGeneration {
    while let Ok(generation) = rx.try_recv() {
        required = std::cmp::max(required, generation);
    }
    required
}

const GRAPH_APPLIED_MAX_WAIT: Duration = Duration::from_secs(10);

#[derive(Default)]
struct GraphAppliedBatch {
    paths: Vec<String>,
    deadline: Option<Instant>,
}

impl GraphAppliedBatch {
    fn push(&mut self, paths: Vec<String>, received: Instant) {
        if paths.is_empty() {
            return;
        }
        self.deadline
            .get_or_insert(received + GRAPH_APPLIED_MAX_WAIT);
        self.paths.extend(paths);
    }

    fn flush_if_due(&mut self, now: Instant) -> Vec<String> {
        if self.deadline.is_some_and(|deadline| now >= deadline) {
            self.take()
        } else {
            Vec::new()
        }
    }

    fn take(&mut self) -> Vec<String> {
        self.deadline = None;
        std::mem::take(&mut self.paths)
    }
}

/// Listen to the watcher and re-index per file with a 1 s debounce.
/// Multiple events for the same path inside the window collapse
/// into one re-index.
fn spawn_watcher_loop(
    workspace: Weak<Workspace>,
    shared: IndexerShared,
    mut rx: broadcast::Receiver<WatchEvent>,
    rebuild_requester: RebuildRequester,
    watch_context: WatchContext,
    events_tx: broadcast::Sender<String>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let pending: Arc<Mutex<HashMap<String, PendingChange>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let pending_w = pending.clone();
        let workspace_w = workspace.clone();
        let shared_w = shared.clone();

        // Worker: every 200 ms, drain paths whose last event is at
        // least the configured debounce in the past and apply them.
        // If the listener task is aborted, this worker exits on the
        // shared cancel flag and only holds a weak workspace reference.
        let worker = tokio::spawn(async move {
            let debounce = shared_w.search_aggression.debounce();
            loop {
                tokio::time::sleep(Duration::from_millis(200)).await;
                if shared_w.cancel.load(Ordering::Relaxed) {
                    return;
                }
                let due = collect_due(&pending_w, debounce);
                update_queue_depth(&pending_w, &shared_w.telemetry);
                #[cfg(test)]
                let test_root = (!due.is_empty())
                    .then(|| {
                        workspace_w
                            .upgrade()
                            .map(|workspace| workspace.root().to_path_buf())
                    })
                    .flatten();
                let mut applied_paths = GraphAppliedBatch::default();
                for change in due {
                    *shared_w.status.lock().unwrap() = IndexStatus::Reindexing {
                        file: change.path.clone(),
                    };
                    let Some(workspace2) = workspace_w.upgrade() else {
                        return;
                    };
                    #[cfg(test)]
                    let test_path = workspace2.root().join(&change.path);
                    let pending_change = change.clone();
                    let mut apply = tokio::task::spawn_blocking(move || {
                        apply_pending_change(&workspace2, &pending_change)
                    });
                    let result = loop {
                        if let Some(deadline) = applied_paths.deadline {
                            tokio::select! {
                                biased;
                                _ = tokio::time::sleep_until(deadline.into()) => {
                                    crate::bus::send_graph_applied(
                                        &events_tx,
                                        applied_paths.flush_if_due(Instant::now()),
                                    );
                                }
                                result = &mut apply => break result,
                            }
                        } else {
                            break apply.await;
                        }
                    };
                    #[cfg(test)]
                    test_hooks::after_apply(&test_path).await;
                    let result = result.map(|applied| {
                        applied_paths.push(applied.paths, Instant::now());
                        applied.outcome
                    });
                    #[cfg(test)]
                    let test_result = format!("{result:?}");
                    match result {
                        // Every outcome drops back to Idle. Symlinks/FIFOs/
                        // sockets/devices and "the file was gone by the
                        // time we looked" are not index health signals,
                        // so the dashboard does not flash "search is
                        // broken" on a legitimate watcher event.
                        Ok(Ok(_)) => {
                            if let Some(workspace) = workspace_w.upgrade() {
                                set_idle(&workspace, &shared_w);
                            } else {
                                return;
                            }
                        }
                        Ok(Err(e)) => {
                            tracing::warn!(
                                path = %change.path,
                                error = %e,
                                "indexer: per-file apply failed"
                            );
                            *shared_w.status.lock().unwrap() = IndexStatus::Error {
                                message: format!("{}: {e}", change.path),
                            };
                        }
                        Err(e) => {
                            *shared_w.status.lock().unwrap() = IndexStatus::Error {
                                message: format!("join error: {e}"),
                            };
                        }
                    }
                    #[cfg(test)]
                    let test_status = shared_w.status.lock().unwrap().clone();
                    #[cfg(test)]
                    test_hooks::apply_settled(&test_path, test_result, test_status);
                }
                crate::bus::send_graph_applied(&events_tx, applied_paths.take());
                #[cfg(test)]
                if let Some(root) = test_root {
                    test_hooks::drain_settled(&root);
                }
            }
        });

        // Listener: feed `pending` from the watcher channel.
        loop {
            match rx.recv().await {
                Ok(event) => {
                    record_watcher_event(&shared.telemetry);
                    match classify_watch_event(&event, watch_context) {
                        WatchAction::Changes(changes) => {
                            let mut p = pending.lock().unwrap();
                            for change in changes {
                                let entry = p
                                    .entry(change.path.clone())
                                    .or_insert_with(|| change.clone());
                                // Latest event wins on the deleted flag:
                                // a create-then-delete burst should end
                                // as a delete.
                                entry.deleted = change.deleted;
                                entry.is_dir = change.is_dir;
                                // Any lone rename in the window asks for the
                                // name check, which a path spelled as its
                                // directories store it passes.
                                entry.lone_rename |= change.lone_rename;
                                entry.last_seen = change.last_seen;
                            }
                            if should_rebuild_for_vcs_burst(watch_context, p.len()) {
                                p.clear();
                                mark_coalesced_rebuild(&shared.telemetry);
                                tracing::warn!(
                                threshold = VCS_BURST_REBUILD_THRESHOLD,
                                "indexer: VCS-aware watcher burst exceeded threshold; requesting rebuild"
                            );
                                rebuild_requester.request();
                            }
                            #[cfg(test)]
                            if let Some(workspace) = workspace.upgrade() {
                                test_hooks::pending_changed(workspace.root(), &mut p);
                            }
                            drop(p);
                            update_queue_depth(&pending, &shared.telemetry);
                        }
                        WatchAction::Rebuild { reason } => {
                            pending.lock().unwrap().clear();
                            mark_coalesced_rebuild(&shared.telemetry);
                            update_queue_depth(&pending, &shared.telemetry);
                            tracing::warn!(
                                reason,
                                "indexer: watcher event stream lost scope; requesting rebuild"
                            );
                            rebuild_requester.request();
                        }
                        WatchAction::Ignore => {}
                    }
                }
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    // Dropped events; we've missed `n` of them. The
                    // safest catch-up is a full rebuild request,
                    // which the coordinator coalesces with anything
                    // already queued.
                    mark_coalesced_rebuild(&shared.telemetry);
                    tracing::warn!(
                        "indexer: watcher channel lagged ({n} events); requesting rebuild"
                    );
                    rebuild_requester.request();
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
        worker.abort();
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingChange {
    path: String,
    deleted: bool,
    is_dir: bool,
    /// The path came from a rename that named it alone, so it is present
    /// only when each of its components is listed byte for byte by the
    /// directory above it.
    lone_rename: bool,
    last_seen: Instant,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct WatchContext {
    vcs_kind: Option<VcsKind>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum WatchAction {
    Changes(Vec<PendingChange>),
    Rebuild { reason: &'static str },
    Ignore,
}

/// Result of applying one debounced watcher change. Distinguishes
/// real index updates from "the path was never indexable to begin
/// with" cases so the status reporter can stay calm. A user dropping
/// a symlink into their workspace must not park the indexer in `Error`
/// forever.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ApplyOutcome {
    /// Per-file indexing succeeded or declined the file by policy.
    Indexed,
    /// `Workspace::forget_file` succeeded (delete event, or cleanup for
    /// a vanished / replaced-by-symlink path).
    Forgotten,
    /// Path exists but is not a regular file (symlink, FIFO, socket,
    /// device, directory). The chan-workspace walker already drops these
    /// from cold-boot indexing; the watch path mirrors that here.
    /// Any prior index entry for the path is best-effort cleared via
    /// `forget_file` in case a regular file was just replaced by a
    /// symlink.
    SkippedSpecial,
    /// Path no longer exists by the time we looked (typical for a
    /// quick create-then-delete burst). Same semantics as a Removed
    /// event: forget any prior index entry.
    SkippedMissing,
    /// The source could not be read or decoded; its journaled cleanup succeeded.
    SkippedSource,
}

#[cfg(test)]
pub(crate) mod test_hooks {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex};

    use super::{IndexStatus, PendingChange};

    type PendingHook = Box<dyn FnOnce(&mut HashMap<String, PendingChange>) + Send>;
    static AFTER_PENDING: LazyLock<Mutex<HashMap<PathBuf, PendingHook>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));

    pub(super) fn on_pending_changed(
        root: &Path,
        hook: impl FnOnce(&mut HashMap<String, PendingChange>) + Send + 'static,
    ) {
        assert!(AFTER_PENDING
            .lock()
            .unwrap()
            .insert(root.to_path_buf(), Box::new(hook))
            .is_none());
    }

    pub(super) fn pending_changed(root: &Path, pending: &mut HashMap<String, PendingChange>) {
        let hook = AFTER_PENDING.lock().unwrap().remove(root);
        if let Some(hook) = hook {
            hook(pending);
        }
    }

    type MetadataHook = Box<dyn FnOnce() + Send>;
    static AFTER_DRAIN: LazyLock<Mutex<HashMap<PathBuf, MetadataHook>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));

    pub(crate) fn on_drain_settled(root: &Path, hook: impl FnOnce() + Send + 'static) {
        assert!(AFTER_DRAIN
            .lock()
            .unwrap()
            .insert(root.to_path_buf(), Box::new(hook))
            .is_none());
    }

    pub(super) fn drain_settled(root: &Path) {
        let hook = AFTER_DRAIN.lock().unwrap().remove(root);
        if let Some(hook) = hook {
            hook();
        }
    }
    type SettledHook = Box<dyn FnOnce(String, IndexStatus) + Send>;
    type ApplyGate = (
        tokio::sync::oneshot::Sender<()>,
        tokio::sync::oneshot::Receiver<()>,
    );

    static AFTER_METADATA: LazyLock<Mutex<HashMap<PathBuf, MetadataHook>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));
    static AFTER_SETTLED: LazyLock<Mutex<HashMap<PathBuf, SettledHook>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));
    static AFTER_APPLY: LazyLock<Mutex<HashMap<PathBuf, ApplyGate>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));

    pub(crate) fn on_after_apply(path: &Path, gate: ApplyGate) {
        assert!(AFTER_APPLY
            .lock()
            .unwrap()
            .insert(path.to_path_buf(), gate)
            .is_none());
    }

    pub(super) async fn after_apply(path: &Path) {
        let gate = AFTER_APPLY.lock().unwrap().remove(path);
        if let Some((arrived, release)) = gate {
            let _ = arrived.send(());
            let _ = release.await;
        }
    }

    pub(crate) fn on_after_metadata(path: &Path, hook: impl FnOnce() + Send + 'static) {
        assert!(AFTER_METADATA
            .lock()
            .unwrap()
            .insert(path.to_path_buf(), Box::new(hook))
            .is_none());
    }

    pub(crate) fn on_apply_settled(
        path: &Path,
        hook: impl FnOnce(String, IndexStatus) + Send + 'static,
    ) {
        assert!(AFTER_SETTLED
            .lock()
            .unwrap()
            .insert(path.to_path_buf(), Box::new(hook))
            .is_none());
    }

    pub(super) fn after_metadata(path: &Path) {
        let hook = AFTER_METADATA.lock().unwrap().remove(path);
        if let Some(hook) = hook {
            hook();
        }
    }

    pub(super) fn apply_settled(path: &Path, result: String, status: IndexStatus) {
        let hook = AFTER_SETTLED.lock().unwrap().remove(path);
        if let Some(hook) = hook {
            hook(result, status);
        }
    }
}

struct AppliedChange {
    paths: Vec<String>,
    outcome: chan_workspace::Result<ApplyOutcome>,
}

/// Apply one debounced change. A lone rename's path is present only when
/// each of its components is listed byte for byte by the directory above
/// it: on a case-insensitive volume a lookup also finds the old spelling of
/// a case-only rename, which the listings no longer hold, so that spelling
/// is forgotten as gone. A subtree deletion retains its attempted file list;
/// other changes go to [`apply_watch_change`].
fn apply_pending_change(workspace: &Workspace, change: &PendingChange) -> AppliedChange {
    if change.deleted && change.is_dir {
        return match workspace.forget_subtree(&change.path) {
            Ok(report) => AppliedChange {
                paths: report.paths,
                outcome: report.outcome.map(|()| ApplyOutcome::Forgotten),
            },
            Err(error) => AppliedChange {
                paths: Vec::new(),
                outcome: Err(error),
            },
        };
    }
    let outcome =
        if change.lone_rename && !change.deleted && !workspace.parent_lists_name(&change.path) {
            workspace
                .forget_file(&change.path)
                .map(|()| ApplyOutcome::Forgotten)
        } else {
            apply_watch_change(workspace, &change.path, change.deleted, change.is_dir)
        };
    AppliedChange {
        paths: vec![change.path.clone()],
        outcome,
    }
}

/// Per-file watch apply. Performs an explicit `std::fs::symlink_metadata`
/// check on the workspace-relative path and dispatches accordingly.
///
/// Symmetric with `chan_workspace::fs_ops::walk_workspace_with`; the cold-
/// boot walker drops symlinks/specials, and this helper does the
/// same for the watch path. Without this gate a single user-created
/// symlink would come back from `Workspace::index_file_or_source_error`
/// as a `SpecialFile` source failure and be logged as an unreadable file
/// on every event; a path that is not a regular file is skipped quietly.
fn apply_watch_change(
    workspace: &Workspace,
    path: &str,
    deleted: bool,
    is_dir: bool,
) -> chan_workspace::Result<ApplyOutcome> {
    if deleted {
        if is_dir {
            workspace.forget_subtree(path)?.outcome?;
        } else {
            workspace.forget_file(path)?;
        }
        return Ok(ApplyOutcome::Forgotten);
    }
    // Drafts are real in-root files under the configured drafts dir, so a
    // `<drafts_dir>/...` watcher event is a normal in-root path: the
    // generic resolve and per-file index below handle it with no special
    // casing.
    let abs = match chan_workspace::fs_ops::resolve_safe(workspace.root(), path) {
        Ok(abs) => abs,
        Err(_) => return Ok(ApplyOutcome::SkippedMissing),
    };
    match std::fs::symlink_metadata(&abs) {
        Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => {
            #[cfg(test)]
            test_hooks::after_metadata(&abs);
            match workspace.index_file_or_source_error(path)? {
                None => Ok(ApplyOutcome::Indexed),
                Some(chan_workspace::ChanError::NotFound(_)) => Ok(ApplyOutcome::SkippedMissing),
                Some(error) => {
                    tracing::warn!(
                        path = %path,
                        error = %error,
                        "indexer: skipped unreadable source file"
                    );
                    Ok(ApplyOutcome::SkippedSource)
                }
            }
        }
        Ok(_) => {
            // Path exists but is not indexable. Drop any stale row
            // in case the path used to be a regular markdown file.
            // forget_file is tolerant of "no such row".
            let _ = workspace.forget_file(path);
            Ok(ApplyOutcome::SkippedSpecial)
        }
        Err(_) => {
            // Vanished between the watcher event and our wake-up.
            let _ = workspace.forget_file(path);
            Ok(ApplyOutcome::SkippedMissing)
        }
    }
}

/// Translate a watcher event into indexer work. `Workspace::watch` has
/// already warmed chan-report and runs its report fan-out before the
/// event reaches this scheduler; full rebuilds run graph-first inside
/// `Workspace::reindex_with`, so provider-loss recovery preserves the
/// graph/report-before-search priority boundary.
fn classify_watch_event(event: &WatchEvent, context: WatchContext) -> WatchAction {
    if context.vcs_kind.is_some() && watch_event_touches_vcs_control(event) {
        return WatchAction::Rebuild {
            reason: "vcs-control",
        };
    }
    let now = Instant::now();
    match event.kind {
        WatchKind::ProviderError => WatchAction::Rebuild {
            reason: "provider-error",
        },
        WatchKind::Created | WatchKind::Modified | WatchKind::Removed => {
            let Some(path) = event.path.as_deref() else {
                // macOS FSEvents can emit ordinary path-less
                // create/modify/remove notifications during metadata
                // churn. ProviderError and channel lag are the actual
                // loss-of-scope signals; rebuilding here makes normal
                // Team Work workspace activity look broken.
                return WatchAction::Ignore;
            };
            if event.is_dir && event.kind == WatchKind::Removed {
                return WatchAction::Changes(vec![PendingChange {
                    path: path.to_owned(),
                    deleted: true,
                    is_dir: true,
                    lone_rename: false,
                    last_seen: now,
                }]);
            }
            if event.is_dir || !chan_workspace::fs_ops::is_indexable_text(path) {
                return WatchAction::Ignore;
            }
            WatchAction::Changes(vec![PendingChange {
                path: path.to_owned(),
                deleted: matches!(event.kind, WatchKind::Removed),
                is_dir: false,
                lone_rename: false,
                last_seen: now,
            }])
        }
        WatchKind::Renamed => {
            if event.is_dir {
                return WatchAction::Rebuild {
                    reason: "directory-rename",
                };
            }
            let mut changes = Vec::with_capacity(2);
            if let Some(from) = event.path.as_deref() {
                if chan_workspace::fs_ops::is_indexable_text(from) {
                    // A rename that names one path can name either end:
                    // FSEvents reports each end of a move, and the target of
                    // an editor's atomic save, as its own event with the path
                    // in this slot. Queued as a lone-rename change, not a
                    // delete, it is checked when applied: a file whose every
                    // component its directory lists byte for byte is indexed,
                    // and anything else is forgotten, including the old
                    // spelling of a case-only rename that a lookup still
                    // finds on a case-insensitive volume. Only a paired
                    // rename's source is known to be gone.
                    changes.push(PendingChange {
                        path: from.to_owned(),
                        deleted: event.to.is_some(),
                        is_dir: false,
                        lone_rename: event.to.is_none(),
                        last_seen: now,
                    });
                }
            }
            if let Some(to) = event.to.as_deref() {
                if chan_workspace::fs_ops::is_indexable_text(to) {
                    changes.push(PendingChange {
                        path: to.to_owned(),
                        deleted: false,
                        is_dir: false,
                        lone_rename: false,
                        last_seen: now,
                    });
                }
            }
            if changes.is_empty() {
                WatchAction::Ignore
            } else {
                WatchAction::Changes(changes)
            }
        }
    }
}

fn watch_event_touches_vcs_control(event: &WatchEvent) -> bool {
    event
        .path
        .as_deref()
        .is_some_and(chan_workspace::is_vcs_control_path)
        || event
            .to
            .as_deref()
            .is_some_and(chan_workspace::is_vcs_control_path)
}

fn should_rebuild_for_vcs_burst(context: WatchContext, pending_len: usize) -> bool {
    context.vcs_kind.is_some() && pending_len >= VCS_BURST_REBUILD_THRESHOLD
}

/// Pull paths whose last event is older than `window` and remove
/// them from the pending map.
fn collect_due(
    pending: &Mutex<HashMap<String, PendingChange>>,
    window: Duration,
) -> Vec<PendingChange> {
    let now = Instant::now();
    let mut p = pending.lock().unwrap();
    let due_paths: Vec<String> = p
        .iter()
        .filter(|(_, c)| now.duration_since(c.last_seen) >= window)
        .map(|(k, _)| k.clone())
        .collect();
    let mut out = Vec::with_capacity(due_paths.len());
    for k in due_paths {
        if let Some(v) = p.remove(&k) {
            out.push(v);
        }
    }
    // Deletions first: stale graph/search rows disappear before any
    // upserts from the same burst add new rows.
    out.sort_by_key(|c| !c.deleted);
    out
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn health_from(status: &IndexStatus, telemetry: &IndexerTelemetry) -> IndexerHealth {
    let status = match status {
        IndexStatus::Error { .. } => IndexerHealthStatus::Error,
        IndexStatus::Building { .. } | IndexStatus::Reindexing { .. } => {
            IndexerHealthStatus::Rebuilding
        }
        IndexStatus::Idle { .. } if telemetry.queue_depth > 0 => IndexerHealthStatus::Settling,
        IndexStatus::Idle { .. } if telemetry.coalesced_rebuild => IndexerHealthStatus::Rebuilding,
        IndexStatus::Idle { .. } => IndexerHealthStatus::Idle,
    };
    IndexerHealth {
        status,
        queue_depth: telemetry.queue_depth,
        last_event_at: telemetry.last_event_at,
        last_settled_at: telemetry.last_settled_at,
        coalesced_rebuild: telemetry.coalesced_rebuild,
    }
}

fn record_watcher_event(telemetry: &Mutex<IndexerTelemetry>) {
    telemetry.lock().unwrap().last_event_at = Some(now_unix());
}

fn mark_coalesced_rebuild(telemetry: &Mutex<IndexerTelemetry>) {
    let mut telemetry = telemetry.lock().unwrap();
    telemetry.coalesced_rebuild = true;
    telemetry.queue_depth = 0;
}

fn update_queue_depth(
    pending: &Mutex<HashMap<String, PendingChange>>,
    telemetry: &Mutex<IndexerTelemetry>,
) {
    telemetry.lock().unwrap().queue_depth = pending.lock().unwrap().len();
}

/// `ProgressCallback` wrapper that mirrors progress events into two
/// places: the local `IndexStatus` mutex (so `/api/index/status`
/// reflects the in-flight build for clients that poll instead of
/// subscribing to /ws) AND a forwarded sink (the WS broadcast). The
/// status flips to `Building` on file / graph stages; other stages
/// (model load, contact import, reset) are forwarded to /ws but
/// don't override the indexer status; they live on their own
/// frontend surfaces.
struct StatusUpdater {
    status: Arc<Mutex<IndexStatus>>,
    forward: Arc<dyn ProgressCallback>,
    /// Live workspace handle for reading index stats when the status flips
    /// to Idle mid-build, on the first embed flush of a pass, so the chip
    /// shows the growing index. Weak so the updater never keeps the
    /// workspace alive past reset/shutdown.
    workspace: Weak<Workspace>,
    /// Latch + last file progress for the background-embed flip. Once the
    /// first EmbedBatch fires in a pass, BM25 is committed and searchable
    /// (facade.rs commits before each embed flush), so we report
    /// Idle{embedding:Some} and stop reverting to Building on the
    /// interleaved IndexFile ticks.
    embed: Mutex<EmbedPhaseState>,
    /// The shared embed signal this pass publishes to. set_idle (driven by
    /// the watcher) reads it so a concurrent reindex re-attaches the chip
    /// instead of dropping it.
    bg_embed: BgEmbed,
}

#[derive(Default)]
struct EmbedPhaseState {
    started: bool,
    files_done: u32,
    files_total: u32,
    /// Last per-file label seen on an IndexFile tick. Carried onto the
    /// embed chip so a batch flush (which has no file of its own) still
    /// reports the directory it just drained.
    file: Option<String>,
}

impl ProgressCallback for StatusUpdater {
    fn on_progress(&self, event: ProgressEvent) {
        match event.stage {
            ProgressStage::GraphRebuild | ProgressStage::IndexFile => {
                // Clamp so the pill never shows current > total. Display-only.
                let total = event.total as usize;
                let current = (event.current as usize).min(total);
                // Keep the file-progress counters + the current label fresh
                // for the background-embed chip, and read the latch.
                let started = {
                    let mut p = self.embed.lock().unwrap();
                    p.files_done = current as u32;
                    p.files_total = total as u32;
                    p.file = event.label.clone();
                    p.started
                };
                // Before the first embed flush this is the foreground
                // BM25/graph pass, and the status reads Building with its
                // counter. After it, BM25 is searchable and embeddings are a
                // background refinement on the idle status's embedding chip,
                // so an interleaved IndexFile tick must NOT put the status
                // back to Building, which would turn the chip back to
                // indexing on every tick.
                if !started {
                    let file = event.label.clone().unwrap_or_default();
                    if let Ok(mut s) = self.status.lock() {
                        *s = IndexStatus::Building {
                            current,
                            total,
                            file,
                        };
                    }
                } else {
                    // CHIP UX: post-embed-start IndexFile ticks fire between
                    // the (slow, infrequent) embed flushes. Publish the chip
                    // progress to the SHARED signal so it ADVANCES per file
                    // during the fast drain windows (the embed flushes on a
                    // big workspace are minutes apart and made the chip look
                    // frozen) AND survives a concurrent watcher reindex. Cap
                    // `done` below `total` so the chip never reads done==total
                    // while the tail embed still runs; the coordinator clears
                    // the signal when the pass returns.
                    let done = current.min(total.saturating_sub(1)) as u32;
                    let progress = EmbedProgress {
                        done,
                        total: total as u32,
                        // The live label of the file this drain tick is
                        // embedding; lets the indexing spine pulse one dir.
                        file: event.label.clone(),
                    };
                    *self.bg_embed.lock().unwrap() = Some(progress.clone());
                    // Mirror onto the live status when it is Idle (the common
                    // case). A transient Reindexing from a concurrent watcher
                    // event resolves back through set_idle, which re-reads the
                    // same signal, so the chip is not lost either way.
                    if let Ok(mut s) = self.status.lock() {
                        if let IndexStatus::Idle { embedding, .. } = &mut *s {
                            *embedding = Some(progress);
                        }
                    }
                }
            }
            // Each EmbedBatch follows a BM25 commit of what the build has
            // indexed so far (build_all commits before every embed flush).
            // The first one comes from the drain loop once the queued chunks
            // fill a batch, which can be long before the drain reaches the
            // last file; otherwise it is the tail flush after the drain.
            // Flip the status to Idle with `embedding: Some` carrying
            // file-based progress and the last tick's file for the status
            // chip, and latch `started` so later IndexFile ticks update the
            // chip instead of reverting the status to Building. The
            // coordinator clears the shared signal when the pass returns, so
            // the Idle reconcile_idle stamps then carries `embedding: None`.
            ProgressStage::EmbedBatch => {
                let (done, total, file) = {
                    let mut p = self.embed.lock().unwrap();
                    p.started = true;
                    (p.files_done, p.files_total, p.file.clone())
                };
                let embedding = Some(EmbedProgress { done, total, file });
                // Publish to the shared signal too, so a concurrent watcher
                // reindex that lands in set_idle re-attaches this same chip.
                *self.bg_embed.lock().unwrap() = embedding.clone();
                // Read live stats so the chip shows the growing index. If
                // the workspace is gone (reset/shutdown) fall back to a
                // zeroed Idle rather than dropping the embedding signal.
                let stats = self
                    .workspace
                    .upgrade()
                    .and_then(|ws| ws.index_stats().ok());
                let idle = match stats {
                    Some(st) => IndexStatus::Idle {
                        indexed_docs: st.indexed_docs,
                        indexed_vectors: st.indexed_vectors,
                        model: st.model,
                        embedding,
                    },
                    None => idle_unknown(embedding),
                };
                if let Ok(mut s) = self.status.lock() {
                    *s = idle;
                }
            }
            // Model load, contact import, reset, rename rewrite,
            // heartbeat: WS subscribers see the event; the local index
            // status mutex stays where it is. Imports have their own
            // status field on the frontend (driven by the import
            // wizard).
            _ => {}
        }
        self.forward.on_progress(event);
    }
}

/// Move the status out of `Building` when a rebuild resolves, for the
/// coordinator, whether or not the workspace `Weak`
/// still upgrades. With a live workspace this reads fresh stats via
/// `set_idle`. If the workspace was dropped (reset/shutdown swapped the
/// cell), there is nothing to query, but we still must not leave the
/// pill frozen on `Building` for the brief window before the indexer
/// itself is dropped, so we stamp a zeroed idle. Either way the pill
/// hides (it is visible only on non-idle states).
fn reconcile_idle(workspace: &Weak<Workspace>, shared: &IndexerShared) {
    match workspace.upgrade() {
        Some(workspace) => set_idle(&workspace, shared),
        None => {
            if let Ok(mut s) = shared.status.lock() {
                *s = idle_unknown(None);
            }
        }
    }
}

/// An `Idle` status with zeroed counts, for when the index cannot be read.
fn idle_unknown(embedding: Option<EmbedProgress>) -> IndexStatus {
    IndexStatus::Idle {
        indexed_docs: 0,
        indexed_vectors: 0,
        model: chan_workspace::DEFAULT_MODEL.to_owned(),
        embedding,
    }
}

fn set_idle(workspace: &Workspace, shared: &IndexerShared) {
    if publish_idle_status(workspace, shared) {
        stamp_settled(&shared.telemetry);
    }
}

fn stamp_settled(telemetry: &Mutex<IndexerTelemetry>) {
    let mut telemetry = telemetry.lock().unwrap();
    telemetry.last_settled_at = Some(now_unix());
    telemetry.coalesced_rebuild = false;
}

fn publish_idle_status(workspace: &Workspace, shared: &IndexerShared) -> bool {
    // Read the shared embed signal rather than forcing None: if a cold-build
    // embed pass is still running, an incremental watcher reindex that lands
    // here must RE-ATTACH the chip, not drop it. The coordinator clears the
    // signal when the build resolves, so a settled index reads None here.
    let embedding = shared.bg_embed.lock().unwrap().clone();
    let final_failure = shared.final_failure.lock().unwrap().clone();
    match workspace.index_stats() {
        Ok(s) => {
            *shared.status.lock().unwrap() = match final_failure {
                Some(message) => IndexStatus::Error { message },
                None => IndexStatus::Idle {
                    indexed_docs: s.indexed_docs,
                    indexed_vectors: s.indexed_vectors,
                    model: s.model,
                    embedding,
                },
            };
            true
        }
        Err(e) => {
            *shared.status.lock().unwrap() = IndexStatus::Error {
                message: format!("stats: {e}"),
            };
            false
        }
    }
}

#[cfg(test)]
mod source_error_tests;

#[cfg(test)]
#[path = "graph_applied_tests.rs"]
mod graph_applied_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use chan_workspace::{Library, RecoveryAction, SearchMode, SearchOpts};
    use std::fs;
    use std::sync::atomic::AtomicUsize;
    use tempfile::TempDir;

    /// Bound for waits on real filesystem policy delivery and the coordinator's
    /// rebuild pipeline (pass start signals and rebuild completions). A paused
    /// Tokio clock cannot advance notify delivery, `spawn_blocking` scheduling,
    /// disk work, or the index build itself. These waits only detect a lost or
    /// stuck generation, so the value must absorb that work on a contended host
    /// instead of racing it: a tight bound reads scheduler load as a lost
    /// generation. 30 s matches the rebuild smoke budget in chan-workspace's
    /// index facade.
    const CONVERGENCE_BUDGET: Duration = Duration::from_secs(30);

    fn setup_workspace() -> (TempDir, TempDir, Arc<Workspace>) {
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        (cfg, workspace_dir, workspace)
    }

    fn idle_status() -> Arc<Mutex<IndexStatus>> {
        Arc::new(Mutex::new(IndexStatus::Idle {
            indexed_docs: 0,
            indexed_vectors: 0,
            model: "bm25".to_string(),
            embedding: None,
        }))
    }

    fn test_shared(status: Arc<Mutex<IndexStatus>>) -> IndexerShared {
        IndexerShared {
            status,
            telemetry: Arc::new(Mutex::new(IndexerTelemetry {
                queue_depth: 0,
                last_event_at: None,
                last_settled_at: None,
                coalesced_rebuild: false,
            })),
            bg_embed: Arc::new(Mutex::new(None)),
            cancel: Arc::new(AtomicBool::new(false)),
            search_aggression: SearchAggression::Conservative,
            final_failure: Arc::new(Mutex::new(None)),
        }
    }

    /// The watcher fan-out needs a downstream callback; nothing in these tests
    /// reads the events themselves, only the policy refresh they trigger.
    struct DiscardEvents;

    impl chan_workspace::WatchCallback for DiscardEvents {
        fn on_event(&self, _event: WatchEvent) {}
    }

    async fn await_ready(workspace: &Arc<Workspace>, required: WorkspaceGeneration) -> bool {
        tokio::time::timeout(CONVERGENCE_BUDGET, async {
            loop {
                let recovery = workspace.recovery_status();
                if recovery.is_ready() && recovery.completed_generation >= required {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .is_ok()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_gitignore_write_converges_without_an_external_rebuild() {
        // The reported defect, end to end: writing `.gitignore` in a served
        // workspace parks a Reconcile from the watcher fan-out. Before the
        // driver existed nothing was told to claim it, and the workspace sat
        // in `recovering` until someone called POST /api/index/rebuild by
        // hand. Nothing in this test calls a rebuild.
        let (_cfg, dir, workspace) = setup_workspace();
        fs::write(dir.path().join("a.md"), "# A\nbody\n").unwrap();

        let (_events_tx, events_rx) = broadcast::channel(64);
        let _indexer = Indexer::spawn(
            workspace.clone(),
            events_rx,
            false,
            SearchAggression::Conservative,
            Arc::new(chan_workspace::NoProgress),
            tokio::sync::broadcast::channel(1).0,
        );
        let _watch = workspace.watch(Arc::new(DiscardEvents)).unwrap();
        assert!(
            workspace.recovery_status().is_ready(),
            "the workspace must start settled or the convergence below proves nothing: {:?}",
            workspace.recovery_status()
        );

        let before = workspace.generation();
        fs::write(dir.path().join(".gitignore"), "target/\n").unwrap();

        // First that the write actually reached the policy path: without this
        // the convergence assert would pass on a workspace that never left
        // `ready` because the watcher missed the file entirely.
        let bumped = tokio::time::timeout(CONVERGENCE_BUDGET, async {
            loop {
                if workspace.generation() > before {
                    break workspace.generation();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the .gitignore write never reached the scope-policy path");

        assert!(
            await_ready(&workspace, bumped).await,
            "the parked pass never converged; recovery={:?}",
            workspace.recovery_status()
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_coordinator_runs_a_reconcile_instead_of_erroring_on_it() {
        // The coordinator must run a non-rebuild pass rather than refuse it:
        // refusing would requeue the pass and flip the indexer to Error, which
        // is terminal for that generation. It is the only claimant a served
        // workspace has, so refusing is stranding.
        let (_cfg, dir, workspace) = setup_workspace();
        fs::write(dir.path().join("a.md"), "# A\nbody\n").unwrap();
        let status = idle_status();
        let (tx, rx) = mpsc::unbounded_channel::<WorkspaceGeneration>();
        let coordinator = spawn_coordinator(
            Arc::downgrade(&workspace),
            test_shared(status.clone()),
            rx,
            Arc::new(chan_workspace::NoProgress),
            Duration::from_millis(50),
        );

        let required = workspace.request_policy_recovery(RecoveryAction::Reconcile);
        tx.send(required).unwrap();

        assert!(
            await_ready(&workspace, required).await,
            "a Reconcile pass did not converge; recovery={:?}, status={:?}",
            workspace.recovery_status(),
            status.lock().unwrap()
        );
        assert!(
            !matches!(*status.lock().unwrap(), IndexStatus::Error { .. }),
            "claiming a Reconcile must not fault the indexer: {:?}",
            status.lock().unwrap()
        );

        drop(tx);
        coordinator.await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_coordinator_runs_a_replay_instead_of_erroring_on_it() {
        // Same branch, the other action that reaches it. A Replay parked by a
        // crash-recovery path is claimed and executed rather than refused.
        let (_cfg, _dir, workspace) = setup_workspace();
        let status = idle_status();
        let (tx, rx) = mpsc::unbounded_channel::<WorkspaceGeneration>();
        let coordinator = spawn_coordinator(
            Arc::downgrade(&workspace),
            test_shared(status.clone()),
            rx,
            Arc::new(chan_workspace::NoProgress),
            Duration::from_millis(50),
        );

        let required = workspace.request_recovery(RecoveryAction::Replay);
        tx.send(required).unwrap();

        assert!(
            await_ready(&workspace, required).await,
            "a Replay pass did not converge; recovery={:?}, status={:?}",
            workspace.recovery_status(),
            status.lock().unwrap()
        );
        assert!(
            !matches!(*status.lock().unwrap(), IndexStatus::Error { .. }),
            "claiming a Replay must not fault the indexer: {:?}",
            status.lock().unwrap()
        );

        drop(tx);
        coordinator.await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn persisted_report_recovery_runs_when_coordinator_claims_open_pass() {
        let cfg = TempDir::new().unwrap();
        let dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(dir.path()).unwrap();
        fs::write(dir.path().join("baseline.md"), "# Baseline\n").unwrap();
        let workspace = lib.open_workspace(dir.path()).unwrap();
        workspace.report().unwrap();
        let report_path = workspace.paths().report.clone();
        drop(workspace);
        assert!(report_path.is_file(), "baseline report was not persisted");

        fs::write(dir.path().join("offline.md"), "# Offline\n").unwrap();
        let (worker_reached, worker_release) =
            chan_workspace::workspace::arm_open_recovery_pause_for_test(
                dir.path().canonicalize().unwrap(),
            );
        let workspace = lib.open_workspace(dir.path()).unwrap();
        worker_reached
            .recv_timeout(CONVERGENCE_BUDGET)
            .expect("startup worker did not reach the pre-claim barrier");

        let (stopped_tx, stopped_rx) = std::sync::mpsc::sync_channel(1);
        let workspace_for_stop = workspace.clone();
        let stopper = std::thread::spawn(move || {
            workspace_for_stop.stop_open_recovery();
            let _ = stopped_tx.send(());
        });
        if stopped_rx.recv_timeout(CONVERGENCE_BUDGET).is_err() {
            let _ = worker_release.send(());
            stopper.join().unwrap();
            panic!("startup worker did not stop at the pre-claim barrier");
        }
        stopper.join().unwrap();
        let required = workspace.recovery_status().generation;
        assert!(workspace.recovery_status().pending.is_some());

        let (_events_tx, events_rx) = broadcast::channel(64);
        let indexer = Indexer::spawn(
            workspace.clone(),
            events_rx,
            false,
            SearchAggression::Conservative,
            Arc::new(chan_workspace::NoProgress),
            tokio::sync::broadcast::channel(1).0,
        );
        assert!(
            await_ready(&workspace, required).await,
            "the coordinator did not finish the open pass: {:?}",
            workspace.recovery_status()
        );

        assert!(workspace
            .report()
            .unwrap()
            .files
            .iter()
            .any(|file| file.path == "offline.md"));
        drop(indexer);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn persistent_report_refresh_failure_has_a_bounded_pass_count() {
        let cfg = TempDir::new().unwrap();
        let dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(dir.path()).unwrap();
        fs::write(dir.path().join("baseline.md"), "# Baseline\n").unwrap();
        let workspace = lib.open_workspace(dir.path()).unwrap();
        workspace.report().unwrap();
        drop(workspace);

        let canonical_root = dir.path().canonicalize().unwrap();
        let (worker_reached, worker_release) =
            chan_workspace::workspace::arm_open_recovery_pause_for_test(canonical_root.clone());
        let workspace = lib.open_workspace(dir.path()).unwrap();
        worker_reached
            .recv_timeout(CONVERGENCE_BUDGET)
            .expect("startup worker did not reach the pre-claim barrier");
        let (stopped_tx, stopped_rx) = std::sync::mpsc::sync_channel(1);
        let workspace_for_stop = workspace.clone();
        let stopper = std::thread::spawn(move || {
            workspace_for_stop.stop_open_recovery();
            let _ = stopped_tx.send(());
        });
        if stopped_rx.recv_timeout(CONVERGENCE_BUDGET).is_err() {
            let _ = worker_release.send(());
            stopper.join().unwrap();
            panic!("startup worker did not stop at the pre-claim barrier");
        }
        stopper.join().unwrap();

        let required = workspace.recovery_status().generation;
        let status = idle_status();
        let shared = test_shared(status.clone());
        let cancel = shared.cancel.clone();
        let (pass_tx, mut pass_rx) = tokio::sync::mpsc::unbounded_channel();
        arm_coordinator_refresh_failure(canonical_root.clone(), pass_tx);
        let (finished, release) = arm_coordinator_after_finish_pause(
            canonical_root.clone(),
            RecoveryOutcome::CompleteWithReportRefreshOwed,
        );
        let (tx, rx) = mpsc::unbounded_channel::<WorkspaceGeneration>();
        let coordinator = spawn_coordinator(
            Arc::downgrade(&workspace),
            shared,
            rx,
            Arc::new(chan_workspace::NoProgress),
            Duration::from_millis(10),
        );
        tx.send(required).unwrap();
        tokio::task::spawn_blocking(move || finished.recv_timeout(CONVERGENCE_BUDGET))
            .await
            .unwrap()
            .expect("the refresh-owed pass did not finish");
        let recovery = workspace.recovery_status();
        let status_at_finish = status.lock().unwrap().clone();
        release.send(()).unwrap();
        assert!(
            recovery.is_ready() && recovery.completed_generation >= required,
            "the refresh-owed generation was not complete at the pause: {recovery:?}"
        );
        assert!(
            matches!(&status_at_finish, IndexStatus::Idle { .. }),
            "the refresh-owed pass left a ready generation with {status_at_finish:?}"
        );

        let observed = tokio::time::timeout(CONVERGENCE_BUDGET, async {
            loop {
                if workspace.recovery_status().is_ready() {
                    break None;
                }
                tokio::select! {
                    pass = pass_rx.recv() => {
                        if pass.is_some_and(|pass| pass > 2) {
                            break pass;
                        }
                    }
                    () = tokio::time::sleep(Duration::from_millis(10)) => {}
                }
            }
        })
        .await
        .expect("coordinator neither converged nor exceeded the pass bound");
        if observed.is_some() {
            cancel.store(true, Ordering::Relaxed);
        }
        let counts = take_coordinator_refresh_failure(&canonical_root);
        assert!(
            observed.is_none(),
            "persistent refresh failure exceeded two passes: {counts:?}"
        );
        assert_eq!(counts, (2, 2));

        drop(tx);
        coordinator.await.unwrap();
    }

    /// A workspace whose open-time pass is pending with the persisted-report
    /// refresh owed and no startup worker left to claim it: the report is
    /// persisted, and the reopened workspace's worker is stopped at its
    /// pre-claim barrier.
    fn workspace_with_an_owed_open_pass() -> (TempDir, TempDir, Library, Arc<Workspace>) {
        let cfg = TempDir::new().unwrap();
        let dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(dir.path()).unwrap();
        fs::write(dir.path().join("baseline.md"), "# Baseline\n").unwrap();
        let workspace = lib.open_workspace(dir.path()).unwrap();
        workspace.report().unwrap();
        let root = workspace.root().to_path_buf();
        drop(workspace);

        let (worker_reached, worker_release) =
            chan_workspace::workspace::arm_open_recovery_pause_for_test(root);
        let workspace = lib.open_workspace(dir.path()).unwrap();
        worker_reached
            .recv_timeout(CONVERGENCE_BUDGET)
            .expect("startup worker did not reach the pre-claim barrier");
        let (stopped_tx, stopped_rx) = std::sync::mpsc::sync_channel(1);
        let workspace_for_stop = workspace.clone();
        let stopper = std::thread::spawn(move || {
            workspace_for_stop.stop_open_recovery();
            let _ = stopped_tx.send(());
        });
        if stopped_rx.recv_timeout(CONVERGENCE_BUDGET).is_err() {
            let _ = worker_release.send(());
            stopper.join().unwrap();
            panic!("startup worker did not stop at the pre-claim barrier");
        }
        stopper.join().unwrap();
        assert!(
            workspace.recovery_status().pending.is_some(),
            "the open pass must still be pending: {:?}",
            workspace.recovery_status()
        );
        (cfg, dir, lib, workspace)
    }

    /// Wait until the coordinator settles, or return the first pass number
    /// above `max_pass` it starts. Settled means the workspace is ready and the
    /// status is `Idle`, and both halves are read live on every poll. Reading
    /// both is what makes this sound: a pass that leaves a ready workspace
    /// publishes `Idle` even when its activation goes on to claim a generation
    /// requested while it was completing, so `Idle` alone does not mean the
    /// coordinator has stopped.
    async fn settle_or_exceed(
        workspace: &Arc<Workspace>,
        status: &Arc<Mutex<IndexStatus>>,
        pass_rx: &mut tokio::sync::mpsc::UnboundedReceiver<usize>,
        max_pass: usize,
    ) -> Option<usize> {
        tokio::time::timeout(CONVERGENCE_BUDGET, async {
            loop {
                if workspace.recovery_status().is_ready()
                    && matches!(*status.lock().unwrap(), IndexStatus::Idle { .. })
                {
                    break None;
                }
                tokio::select! {
                    pass = pass_rx.recv() => {
                        if pass.is_some_and(|pass| pass > max_pass) {
                            break pass;
                        }
                    }
                    () = tokio::time::sleep(Duration::from_millis(10)) => {}
                }
            }
        })
        .await
        .expect("coordinator neither settled nor exceeded the pass bound")
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_action_failure_between_refresh_failures_does_not_buy_another_retry() {
        // One activation: the first pass's refresh fails and requeues it, the
        // retry's action fails, and the pass after that refreshes and fails
        // again. That second refresh failure completes the generation.
        // Restarting the count on the action failure would buy a third
        // refresh and a fourth pass.
        let (_cfg, _dir, _lib, workspace) = workspace_with_an_owed_open_pass();
        let root = workspace.root().to_path_buf();
        let required = workspace.recovery_status().generation;
        let status = idle_status();
        let shared = test_shared(status.clone());
        let cancel = shared.cancel.clone();
        let (pass_tx, mut pass_rx) = tokio::sync::mpsc::unbounded_channel();
        arm_coordinator_refresh_failure(root.clone(), pass_tx);
        fail_coordinator_action_on_pass(&root, 2);
        let (tx, rx) = mpsc::unbounded_channel::<WorkspaceGeneration>();
        let coordinator = spawn_coordinator(
            Arc::downgrade(&workspace),
            shared,
            rx,
            Arc::new(chan_workspace::NoProgress),
            Duration::from_millis(10),
        );
        tx.send(required).unwrap();

        let exceeded = settle_or_exceed(&workspace, &status, &mut pass_rx, 3).await;
        if exceeded.is_some() {
            cancel.store(true, Ordering::Relaxed);
        }
        let counts = take_coordinator_refresh_failure(&root);
        assert!(
            exceeded.is_none(),
            "the action failure bought another refresh retry: (passes, refreshes) = {counts:?}"
        );
        assert_eq!(counts, (3, 2), "(passes, refreshes)");

        drop(tx);
        coordinator.await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_driven_coordinator_bounds_refresh_retries_per_wake() {
        // Through `Indexer::spawn`, so the coordinator's driver is installed
        // and every `Retry` it finishes wakes it again on its own channel. The
        // running activation must absorb that wake: restarting the refresh
        // count on it would requeue the pass for as long as the refresh keeps
        // failing. A later request shows the bound is per wake rather than per
        // process: the obligation is still owed, so it spends two passes again.
        let (_cfg, _dir, _lib, workspace) = workspace_with_an_owed_open_pass();
        let root = workspace.root().to_path_buf();
        let (pass_tx, mut pass_rx) = tokio::sync::mpsc::unbounded_channel();
        arm_coordinator_refresh_failure(root.clone(), pass_tx);
        let (_events_tx, events_rx) = broadcast::channel(64);
        // Installing the driver announces the pending open pass.
        let indexer = Indexer::spawn(
            workspace.clone(),
            events_rx,
            false,
            SearchAggression::Conservative,
            Arc::new(chan_workspace::NoProgress),
            tokio::sync::broadcast::channel(1).0,
        );

        let exceeded = settle_or_exceed(&workspace, &indexer.status, &mut pass_rx, 2).await;
        if exceeded.is_some() {
            indexer.cancel();
        }
        assert!(
            exceeded.is_none(),
            "the coordinator's own retry wake restarted the refresh count: pass {exceeded:?}"
        );

        let later = workspace.request_recovery(RecoveryAction::Reconcile);
        let exceeded = settle_or_exceed(&workspace, &indexer.status, &mut pass_rx, 4).await;
        if exceeded.is_some() {
            indexer.cancel();
        }
        let counts = take_coordinator_refresh_failure(&root);
        assert!(
            exceeded.is_none(),
            "the later wake spent more than two passes: (passes, refreshes) = {counts:?}"
        );
        assert!(workspace.recovery_status().completed_generation >= later);
        assert_eq!(counts, (4, 4), "(passes, refreshes) across two wakes");
        drop(indexer);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_coordinator_claims_a_generation_requested_as_a_pass_completes() {
        // The coordinator drains its wake channel after `finish_recovery`
        // reads the status, so a request made in between has its wake consumed
        // by the running activation: until another wake arrives, only that
        // activation can claim it. The probe makes the request there, after
        // the second pass completes the open generation with the refresh still
        // owed, when the status that `finish_recovery` read has nothing
        // pending.
        let (_cfg, _dir, _lib, workspace) = workspace_with_an_owed_open_pass();
        let root = workspace.root().to_path_buf();
        let open_generation = workspace.recovery_status().generation;
        let (pass_tx, _pass_rx) = tokio::sync::mpsc::unbounded_channel();
        arm_coordinator_refresh_failure(root.clone(), pass_tx);
        request_reconcile_after_owed_completion(&root);
        let (_events_tx, events_rx) = broadcast::channel(64);
        // Installing the driver announces the pending open pass and routes the
        // probe's request to the coordinator's channel.
        let indexer = Indexer::spawn(
            workspace.clone(),
            events_rx,
            false,
            SearchAggression::Conservative,
            Arc::new(chan_workspace::NoProgress),
            tokio::sync::broadcast::channel(1).0,
        );

        let claimed = tokio::time::timeout(CONVERGENCE_BUDGET, async {
            loop {
                let recovery = workspace.recovery_status();
                if recovery.is_ready() && recovery.completed_generation > open_generation {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .is_ok();
        let recovery = workspace.recovery_status();
        let unowned = workspace.recovery_is_unowned();
        let counts = take_coordinator_refresh_failure(&root);
        assert!(
            claimed,
            "the generation requested as the pass completed was never claimed: \
             recovery={recovery:?} unowned={unowned} (passes, refreshes)={counts:?}"
        );
        // The activation spent its refresh retry on the open generation, so the
        // claimed generation completes after one pass.
        assert_eq!(counts, (3, 3), "(passes, refreshes)");
        drop(indexer);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn spawning_the_indexer_claims_a_pass_parked_before_it() {
        // The boot window, and the startup worker's bail path with it: a pass
        // parked before the coordinator exists is announced when the driver
        // goes in, so no wake-up is lost to a driver that was not there yet.
        let (_cfg, dir, workspace) = setup_workspace();
        fs::write(dir.path().join("a.md"), "# A\nbody\n").unwrap();
        let required = workspace.request_policy_recovery(RecoveryAction::Reconcile);
        // The request parks synchronously, and this cold workspace starts no
        // recovery worker. This ownership check is not a wait for a spawned
        // task to release the pass.
        assert!(
            workspace.recovery_is_unowned(),
            "the pass must be unowned before the indexer exists: {:?}",
            workspace.recovery_status()
        );

        let (_events_tx, events_rx) = broadcast::channel(64);
        let _indexer = Indexer::spawn(
            workspace.clone(),
            events_rx,
            false,
            SearchAggression::Conservative,
            Arc::new(chan_workspace::NoProgress),
            tokio::sync::broadcast::channel(1).0,
        );

        assert!(
            await_ready(&workspace, required).await,
            "the pass parked before spawn was never claimed; recovery={:?}",
            workspace.recovery_status()
        );
    }

    fn ev(kind: WatchKind, path: Option<&str>, to: Option<&str>) -> WatchEvent {
        let generation = chan_workspace::WorkspaceGeneration::default();
        match (kind, path, to) {
            (WatchKind::ProviderError, Some(message), _) => {
                WatchEvent::provider_error(message, generation)
            }
            (WatchKind::ProviderError, None, _) => WatchEvent::loss(generation),
            (WatchKind::Renamed, from, to) => WatchEvent::rename(
                from.map(str::to_owned),
                to.map(str::to_owned),
                false,
                None,
                generation,
            ),
            (kind, Some(path), _) => WatchEvent::file(kind, path, generation),
            (kind, None, _) => {
                let mut event = WatchEvent::file(kind, "", generation);
                event.path = None;
                event
            }
        }
    }

    fn classify(event: &WatchEvent) -> WatchAction {
        classify_watch_event(event, WatchContext::default())
    }

    fn classify_vcs(event: &WatchEvent) -> WatchAction {
        classify_watch_event(
            event,
            WatchContext {
                vcs_kind: Some(VcsKind::Git),
            },
        )
    }

    #[test]
    fn classify_watch_event_uses_chan_workspace_indexable_gate() {
        match classify(&ev(WatchKind::Modified, Some("notes/a.txt"), None)) {
            WatchAction::Changes(changes) => {
                assert_eq!(changes.len(), 1);
                assert_eq!(changes[0].path, "notes/a.txt");
                assert!(!changes[0].deleted);
            }
            other => panic!("expected .txt change, got {other:?}"),
        }

        assert!(matches!(
            classify(&ev(WatchKind::Modified, Some("src/lib.rs"), None)),
            WatchAction::Ignore
        ));
    }

    #[test]
    fn classify_watch_event_requests_rebuild_on_provider_loss() {
        assert!(matches!(
            classify(&ev(WatchKind::ProviderError, Some("overflow"), None)),
            WatchAction::Rebuild {
                reason: "provider-error"
            }
        ));
    }

    #[test]
    fn classify_watch_event_ignores_pathless_non_provider_noise() {
        assert!(matches!(
            classify(&ev(WatchKind::Modified, None, None)),
            WatchAction::Ignore
        ));
        assert!(matches!(
            classify(&ev(WatchKind::Renamed, None, None)),
            WatchAction::Ignore
        ));
    }

    #[test]
    fn classify_watch_event_splits_indexable_rename() {
        match classify(&ev(WatchKind::Renamed, Some("old.md"), Some("new.txt"))) {
            WatchAction::Changes(changes) => {
                assert_eq!(changes.len(), 2);
                assert_eq!(changes[0].path, "old.md");
                assert!(changes[0].deleted);
                assert_eq!(changes[1].path, "new.txt");
                assert!(!changes[1].deleted);
            }
            other => panic!("expected rename changes, got {other:?}"),
        }
    }

    #[test]
    fn classify_directory_rename_requires_subtree_recovery() {
        let event = WatchEvent::rename(
            Some("old".to_string()),
            Some("moved".to_string()),
            true,
            Some(9),
            chan_workspace::WorkspaceGeneration::default(),
        );
        assert!(
            !matches!(classify(&event), WatchAction::Ignore),
            "directory rename must not be treated as a non-indexable file"
        );
    }

    #[test]
    fn classify_watch_event_requests_rebuild_on_vcs_control_paths() {
        assert!(matches!(
            classify_vcs(&ev(WatchKind::Modified, Some(".git/HEAD"), None)),
            WatchAction::Rebuild {
                reason: "vcs-control"
            }
        ));
        assert!(matches!(
            classify_vcs(&ev(WatchKind::Renamed, Some("tmp"), Some(".hg/dirstate"))),
            WatchAction::Rebuild {
                reason: "vcs-control"
            }
        ));
        assert!(matches!(
            classify(&ev(WatchKind::Modified, Some(".git/HEAD"), None)),
            WatchAction::Ignore
        ));
    }

    #[test]
    fn vcs_burst_threshold_only_applies_to_vcs_aware_workspaces() {
        assert!(!should_rebuild_for_vcs_burst(
            WatchContext::default(),
            VCS_BURST_REBUILD_THRESHOLD
        ));
        assert!(!should_rebuild_for_vcs_burst(
            WatchContext {
                vcs_kind: Some(VcsKind::Git),
            },
            VCS_BURST_REBUILD_THRESHOLD - 1,
        ));
        assert!(should_rebuild_for_vcs_burst(
            WatchContext {
                vcs_kind: Some(VcsKind::Git),
            },
            VCS_BURST_REBUILD_THRESHOLD,
        ));
    }

    #[test]
    fn collect_due_applies_deletions_before_upserts() {
        let pending = Mutex::new(HashMap::from([
            (
                "new.md".to_string(),
                PendingChange {
                    path: "new.md".to_string(),
                    deleted: false,
                    is_dir: false,
                    lone_rename: false,
                    last_seen: Instant::now() - Duration::from_secs(2),
                },
            ),
            (
                "old.md".to_string(),
                PendingChange {
                    path: "old.md".to_string(),
                    deleted: true,
                    is_dir: false,
                    lone_rename: false,
                    last_seen: Instant::now() - Duration::from_secs(2),
                },
            ),
        ]));

        let due = collect_due(&pending, Duration::from_secs(1));
        assert_eq!(due.len(), 2);
        assert_eq!(due[0].path, "old.md");
        assert!(due[0].deleted);
        assert_eq!(due[1].path, "new.md");
        assert!(!due[1].deleted);
    }

    #[test]
    fn health_snapshot_reports_settling_and_rebuilding_transitions() {
        let idle = IndexStatus::Idle {
            indexed_docs: 3,
            indexed_vectors: 0,
            model: "bm25".to_string(),
            embedding: None,
        };
        let mut telemetry = IndexerTelemetry {
            queue_depth: 0,
            last_event_at: None,
            last_settled_at: Some(10),
            coalesced_rebuild: false,
        };
        assert_eq!(
            health_from(&idle, &telemetry).status,
            IndexerHealthStatus::Idle
        );

        telemetry.queue_depth = 2;
        telemetry.last_event_at = Some(11);
        assert_eq!(
            health_from(&idle, &telemetry),
            IndexerHealth {
                status: IndexerHealthStatus::Settling,
                queue_depth: 2,
                last_event_at: Some(11),
                last_settled_at: Some(10),
                coalesced_rebuild: false,
            }
        );

        telemetry.queue_depth = 0;
        telemetry.coalesced_rebuild = true;
        assert_eq!(
            health_from(&idle, &telemetry).status,
            IndexerHealthStatus::Rebuilding
        );
        assert_eq!(
            health_from(
                &IndexStatus::Reindexing {
                    file: "note.md".to_string()
                },
                &telemetry
            )
            .status,
            IndexerHealthStatus::Rebuilding
        );
    }

    #[test]
    fn apply_watch_change_indexes_regular_file() {
        let (_cfg, dir, workspace) = setup_workspace();
        fs::write(dir.path().join("a.md"), "# A\n\nbody\n").unwrap();
        let outcome = apply_watch_change(&workspace, "a.md", false, false).unwrap();
        assert_eq!(outcome, ApplyOutcome::Indexed);
    }

    /// Classifies `event` and applies what it yields, the way the watcher
    /// loop does once the debounce elapses.
    fn classify_and_apply(workspace: &Workspace, event: &WatchEvent) {
        match classify(event) {
            WatchAction::Changes(changes) => {
                for change in changes {
                    apply_pending_change(workspace, &change).outcome.unwrap();
                }
            }
            WatchAction::Ignore => {}
            other => panic!("expected per-file changes, got {other:?}"),
        }
    }

    fn bm25_paths(workspace: &Workspace, query: &str) -> Vec<String> {
        let opts = SearchOpts {
            mode: SearchMode::Bm25,
            limit: 10,
            scope: None,
        };
        let hits = workspace.search(query, &opts).unwrap().hits;
        hits.into_iter().map(|hit| hit.path).collect()
    }

    // FSEvents reports each end of a rename as its own event with one path,
    // which the watcher leaves in the source slot, so `mv a.md b.md` arrives
    // as two lone renames. The one naming the destination must index it.
    #[test]
    fn a_lone_rename_whose_path_exists_is_indexed() {
        let (_cfg, dir, workspace) = setup_workspace();
        fs::write(dir.path().join("a.md"), "# A\nloneindextoken\n").unwrap();
        workspace.index_file("a.md").unwrap();
        fs::rename(dir.path().join("a.md"), dir.path().join("b.md")).unwrap();

        for path in ["a.md", "b.md"] {
            classify_and_apply(&workspace, &ev(WatchKind::Renamed, Some(path), None));
        }

        assert_eq!(
            workspace.graph().unwrap().files().unwrap(),
            vec!["b.md"],
            "the rename destination must be indexed and its source forgotten"
        );
        assert_eq!(bm25_paths(&workspace, "loneindextoken"), vec!["b.md"]);
    }

    /// The case-folding directory named by `CHAN_CASEFOLD_TEST_DIR`, or `None`
    /// with the skip reason written straight to stderr, past the harness's
    /// output capture, so a skipped run does not read as a pass. A directory
    /// that does not fold case fails the test.
    fn casefold_test_dir(test: &str) -> Option<std::path::PathBuf> {
        use std::io::Write;
        let Some(dir) = std::env::var_os("CHAN_CASEFOLD_TEST_DIR") else {
            let _ = writeln!(
                std::io::stderr(),
                "{test}: skipped, CHAN_CASEFOLD_TEST_DIR names no case-folding directory"
            );
            return None;
        };
        let dir = std::path::PathBuf::from(dir);
        let probe = TempDir::new_in(&dir).unwrap();
        fs::write(probe.path().join("Probe"), b"").unwrap();
        assert!(
            probe.path().join("probe").exists(),
            "CHAN_CASEFOLD_TEST_DIR={} does not fold case",
            dir.display()
        );
        Some(dir)
    }

    // A case-only rename on a case-insensitive volume arrives as two lone
    // renames, and a lookup finds the file under either name. Only the name
    // the directory lists may stay in the served index. A Linux case-folding
    // directory keeps the stored name on a direct rename between two
    // spellings, so the rename goes through a temporary name, which leaves
    // `note.md` stored as APFS does in one step.
    #[test]
    fn a_case_only_rename_leaves_one_served_row() {
        let Some(base) = casefold_test_dir("a_case_only_rename_leaves_one_served_row") else {
            return;
        };
        let cfg = TempDir::new().unwrap();
        let root = TempDir::new_in(&base).unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        fs::write(root.path().join("Note.md"), "# Note\ncasefoldtoken\n").unwrap();
        workspace.reindex(None).unwrap();
        fs::rename(root.path().join("Note.md"), root.path().join("hop")).unwrap();
        fs::rename(root.path().join("hop"), root.path().join("note.md")).unwrap();

        for path in ["Note.md", "note.md"] {
            classify_and_apply(&workspace, &ev(WatchKind::Renamed, Some(path), None));
        }

        assert_eq!(
            workspace.graph().unwrap().files().unwrap(),
            vec!["note.md"],
            "a case-only rename must leave one served row, under the listed name"
        );
        assert_eq!(bm25_paths(&workspace, "casefoldtoken"), vec!["note.md"]);
    }

    // An editor's atomic save renames a temporary file over the target, which
    // FSEvents reports as a lone rename of the target. The target stays.
    #[test]
    fn an_atomic_save_seen_as_a_lone_rename_keeps_the_file() {
        let (_cfg, dir, workspace) = setup_workspace();
        fs::write(dir.path().join("a.md"), "# A\noldsavetoken\n").unwrap();
        workspace.index_file("a.md").unwrap();
        fs::write(dir.path().join("a.md.tmp"), "# A\nnewsavetoken\n").unwrap();
        fs::rename(dir.path().join("a.md.tmp"), dir.path().join("a.md")).unwrap();

        for path in ["a.md.tmp", "a.md"] {
            classify_and_apply(&workspace, &ev(WatchKind::Renamed, Some(path), None));
        }

        assert_eq!(
            bm25_paths(&workspace, "newsavetoken"),
            vec!["a.md"],
            "a file saved by a rename over it must stay indexed, with its new content"
        );
        assert!(bm25_paths(&workspace, "oldsavetoken").is_empty());
    }

    #[test]
    fn apply_watch_change_directory_delete_forgets_subtree() {
        let (_cfg, dir, workspace) = setup_workspace();
        for (path, body) in [
            ("old/a.md", "# A\nold-a-token\n"),
            ("old/nested/b.md", "# B\nold-b-token\n"),
            ("keep.md", "# Keep\nkeep-token\n"),
        ] {
            workspace.write_text(path, body).unwrap();
        }
        workspace.reindex(None).unwrap();
        fs::rename(dir.path().join("old"), dir.path().join("moved")).unwrap();

        apply_watch_change(&workspace, "old", true, true).unwrap();

        let graph_paths = workspace.graph().unwrap().files().unwrap();
        let index_paths = workspace.indexed_paths().unwrap();
        assert!(
            graph_paths.iter().all(|path| !path.starts_with("old/")),
            "directory event left stale graph rows: {graph_paths:?}"
        );
        assert!(
            index_paths.iter().all(|path| !path.starts_with("old/")),
            "directory event left stale search rows: {index_paths:?}"
        );

        let opts = SearchOpts {
            mode: SearchMode::Bm25,
            limit: 10,
            scope: None,
        };
        for query in ["old-a-token", "old-b-token"] {
            let hits = workspace.search(query, &opts).unwrap().hits;
            assert!(
                hits.is_empty(),
                "directory event left stale BM25 hits for {query}: {hits:?}"
            );
        }
        let keep_hits = workspace.search("keep-token", &opts).unwrap().hits;
        assert!(
            keep_hits.iter().any(|hit| hit.path == "keep.md"),
            "directory event removed the retained BM25 hit: {keep_hits:?}"
        );
    }

    #[test]
    fn apply_watch_change_workspace_root_delete_forgets_every_indexed_path() {
        let (_cfg, _dir, workspace) = setup_workspace();
        for (path, body) in [
            ("a.md", "# A\nroot-a-token\n"),
            ("nested/b.md", "# B\nroot-b-token\n"),
        ] {
            workspace.write_text(path, body).unwrap();
        }
        workspace.reindex(None).unwrap();

        let outcome = apply_watch_change(&workspace, "", true, true).unwrap();

        assert_eq!(outcome, ApplyOutcome::Forgotten);
        assert!(
            workspace.graph().unwrap().files().unwrap().is_empty(),
            "root deletion left stale graph rows"
        );
        assert!(
            workspace.indexed_paths().unwrap().is_empty(),
            "root deletion left stale search rows"
        );
    }

    struct BlockingRebuildProgress {
        passes: AtomicUsize,
        started: tokio::sync::mpsc::UnboundedSender<usize>,
        release_first: Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl ProgressCallback for BlockingRebuildProgress {
        fn on_progress(&self, event: ProgressEvent) {
            if event.stage != ProgressStage::GraphRebuild || event.current != 0 {
                return;
            }
            let pass = self.passes.fetch_add(1, Ordering::SeqCst) + 1;
            let _ = self.started.send(pass);
            if pass == 1 {
                let _ = self.release_first.lock().unwrap().recv();
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn retry_with_pending_runs_without_a_new_channel_signal() {
        let (_cfg, dir, workspace) = setup_workspace();
        fs::write(dir.path().join("a.md"), "# A\nbody\n").unwrap();
        arm_coordinator_retry_failure(workspace.root().to_path_buf());

        let shared = IndexerShared {
            status: Arc::new(Mutex::new(IndexStatus::Idle {
                indexed_docs: 0,
                indexed_vectors: 0,
                model: "bm25".to_string(),
                embedding: None,
            })),
            telemetry: Arc::new(Mutex::new(IndexerTelemetry {
                queue_depth: 0,
                last_event_at: None,
                last_settled_at: None,
                coalesced_rebuild: false,
            })),
            bg_embed: Arc::new(Mutex::new(None)),
            cancel: Arc::new(AtomicBool::new(false)),
            search_aggression: SearchAggression::Conservative,
            final_failure: Arc::new(Mutex::new(None)),
        };
        let status = shared.status.clone();
        let (tx, rx) = mpsc::unbounded_channel::<WorkspaceGeneration>();
        let coordinator = spawn_coordinator(
            Arc::downgrade(&workspace),
            shared,
            rx,
            Arc::new(chan_workspace::NoProgress),
            Duration::from_millis(200),
        );

        let required_generation = workspace.request_recovery(RecoveryAction::FullRebuild);
        tx.send(required_generation).unwrap();
        tokio::time::timeout(CONVERGENCE_BUDGET, async {
            loop {
                if matches!(*status.lock().unwrap(), IndexStatus::Error { .. }) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("first rebuild did not reach the injected retry");
        let recovery = workspace.recovery_status();
        assert!(
            recovery.pending.is_some() || recovery.active.is_some(),
            "failed rebuild should remain queued or already be reclaimed: {recovery:?}"
        );

        let convergence = tokio::time::timeout(CONVERGENCE_BUDGET, async {
            loop {
                let recovery = workspace.recovery_status();
                if recovery.is_ready() && recovery.completed_generation >= required_generation {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(
            convergence.is_ok(),
            "pending retry did not converge without a new channel signal; recovery={:?}, status={:?}",
            workspace.recovery_status(),
            status.lock().unwrap()
        );

        drop(tx);
        coordinator.await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn trigger_during_active_rebuild_forces_one_follow_up_generation() {
        let cooldown = Duration::from_millis(75);
        let (_cfg, _dir, workspace) = setup_workspace();
        workspace.write_text("a.md", "# A\nbody\n").unwrap();
        let status = Arc::new(Mutex::new(IndexStatus::Idle {
            indexed_docs: 0,
            indexed_vectors: 0,
            model: "bm25".to_string(),
            embedding: None,
        }));
        let telemetry = Arc::new(Mutex::new(IndexerTelemetry {
            queue_depth: 0,
            last_event_at: None,
            last_settled_at: None,
            coalesced_rebuild: false,
        }));
        let shared = IndexerShared {
            status,
            telemetry,
            bg_embed: Arc::new(Mutex::new(None)),
            cancel: Arc::new(AtomicBool::new(false)),
            search_aggression: SearchAggression::Conservative,
            final_failure: Arc::new(Mutex::new(None)),
        };
        let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
        let progress = Arc::new(BlockingRebuildProgress {
            passes: AtomicUsize::new(0),
            started: started_tx,
            release_first: Mutex::new(release_rx),
        });
        let (tx, rx) = mpsc::unbounded_channel::<WorkspaceGeneration>();
        let coordinator = spawn_coordinator(
            Arc::downgrade(&workspace),
            shared,
            rx,
            progress.clone(),
            cooldown,
        );

        let first_generation = workspace.request_recovery(RecoveryAction::FullRebuild);
        tx.send(first_generation).unwrap();
        assert_eq!(
            tokio::time::timeout(CONVERGENCE_BUDGET, started_rx.recv())
                .await
                .unwrap(),
            Some(1)
        );

        let required_generation = workspace.request_recovery(RecoveryAction::FullRebuild);
        assert!(required_generation > first_generation);
        for _ in 0..3 {
            assert_eq!(
                workspace.request_recovery(RecoveryAction::FullRebuild),
                required_generation
            );
            tx.send(required_generation).unwrap();
        }
        // Stamped before the release: the send does not wait, and pass 1 can
        // finish and start the cooldown before this thread runs again.
        let released_at = Instant::now();
        release_tx.send(()).unwrap();

        // Pass 1 must finish real work before the follow-up starts, so the
        // wait rides the convergence budget; a swallowed generation is the
        // only way it elapses.
        assert_eq!(
            tokio::time::timeout(CONVERGENCE_BUDGET, started_rx.recv())
                .await
                .expect("mid-rebuild generation was swallowed"),
            Some(2)
        );
        assert!(
            released_at.elapsed() >= cooldown,
            "follow-up rebuild started before the cooldown floor"
        );
        tokio::time::timeout(CONVERGENCE_BUDGET, async {
            loop {
                let recovery = workspace.recovery_status();
                if recovery.is_ready() && recovery.completed_generation >= required_generation {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("follow-up generation did not complete");
        assert_eq!(progress.passes.load(Ordering::SeqCst), 2);
        drop(tx);
        coordinator.await.unwrap();
    }

    fn progress_event(
        stage: ProgressStage,
        current: u64,
        total: u64,
        label: &str,
    ) -> ProgressEvent {
        ProgressEvent {
            stage,
            current,
            total,
            label: Some(label.to_owned()),
            eta_secs: None,
        }
    }

    #[test]
    fn embed_batch_flips_to_idle_background_embedding() {
        // The first EmbedBatch flips the status from Building to
        // Idle{embedding:Some} and latches the embed phase, so a later
        // IndexFile tick advances the chip instead of reverting the status
        // to Building. The chip's file progress comes from the preceding
        // IndexFile ticks, not from the batch's chunk counts.
        let status = Arc::new(Mutex::new(IndexStatus::Building {
            current: 0,
            total: 0,
            file: String::new(),
        }));
        let updater = StatusUpdater {
            status: status.clone(),
            forward: Arc::new(chan_workspace::NoProgress),
            // No live workspace: the EmbedBatch arm falls back to a zeroed
            // Idle but still carries the embedding signal.
            workspace: Weak::new(),
            embed: Mutex::new(EmbedPhaseState::default()),
            bg_embed: Arc::new(Mutex::new(None)),
        };
        // Before any EmbedBatch, an IndexFile tick sets Building and seeds
        // the file counters.
        updater.on_progress(progress_event(
            ProgressStage::IndexFile,
            120,
            512,
            "notes/note-120.md",
        ));
        assert!(matches!(
            &*status.lock().unwrap(),
            IndexStatus::Building {
                current: 120,
                total: 512,
                ..
            }
        ));
        // The first EmbedBatch flips the status to Idle+embedding.
        updater.on_progress(progress_event(
            ProgressStage::EmbedBatch,
            4096,
            8192,
            "files=512 last=notes/note-511.md",
        ));
        match status.lock().unwrap().clone() {
            IndexStatus::Idle {
                embedding: Some(p), ..
            } => {
                assert_eq!(p.done, 120, "file-based embed progress, not chunk count");
                assert_eq!(p.total, 512);
                // The flush keeps the file the preceding tick reported, not
                // its own summary label.
                assert_eq!(p.file.as_deref(), Some("notes/note-120.md"));
            }
            other => panic!("expected Idle+embedding after EmbedBatch, got {other:?}"),
        }
        // A later interleaved IndexFile tick must NOT revert to Building
        // once the embed phase has started; it only advances the counters.
        updater.on_progress(progress_event(
            ProgressStage::IndexFile,
            300,
            512,
            "notes/note-300.md",
        ));
        assert!(
            matches!(&*status.lock().unwrap(), IndexStatus::Idle { .. }),
            "interleaved IndexFile after embed start must stay Idle"
        );
    }

    #[test]
    fn model_load_progress_does_not_clobber_the_index_status() {
        // ModelLoad is a phase boundary on its own surface; it must not
        // overwrite an in-flight Building status.
        let status = Arc::new(Mutex::new(IndexStatus::Building {
            current: 10,
            total: 100,
            file: "x.md".to_owned(),
        }));
        let updater = StatusUpdater {
            status: status.clone(),
            forward: Arc::new(chan_workspace::NoProgress),
            workspace: Weak::new(),
            embed: Mutex::new(EmbedPhaseState::default()),
            bg_embed: Arc::new(Mutex::new(None)),
        };
        updater.on_progress(progress_event(ProgressStage::ModelLoad, 1, 3, "resolve"));
        assert!(matches!(
            &*status.lock().unwrap(),
            IndexStatus::Building {
                current: 10,
                total: 100,
                ..
            }
        ));
    }

    #[test]
    fn reconcile_idle_clears_pill_when_workspace_is_gone() {
        // A rebuild that resolves after the workspace
        // cell was swapped out (reset/shutdown) must still leave the
        // status out of `Building`, or the pill is stuck forever.
        let status = Arc::new(Mutex::new(IndexStatus::Building {
            current: 5,
            total: 10,
            file: "y.md".to_owned(),
        }));
        let telemetry = Arc::new(Mutex::new(IndexerTelemetry {
            queue_depth: 0,
            last_event_at: None,
            last_settled_at: None,
            coalesced_rebuild: true,
        }));
        // A Weak that never upgrades: nothing to query, but the status
        // must not stay Building.
        let dead: Weak<Workspace> = Weak::new();
        let shared = IndexerShared {
            status: status.clone(),
            telemetry,
            bg_embed: Arc::new(Mutex::new(None)),
            cancel: Arc::new(AtomicBool::new(false)),
            search_aggression: chan_workspace::SearchAggression::Conservative,
            final_failure: Arc::new(Mutex::new(None)),
        };
        reconcile_idle(&dead, &shared);
        assert!(matches!(&*status.lock().unwrap(), IndexStatus::Idle { .. }));
    }

    #[test]
    fn reconcile_idle_reads_live_stats_when_workspace_present() {
        let (_cfg, dir, workspace) = setup_workspace();
        fs::write(dir.path().join("a.md"), "# A\n\nbody token\n").unwrap();
        // The apply includes the per-file index's synchronous commit and
        // reader reload, so the live stats below need no convergence wait.
        apply_watch_change(&workspace, "a.md", false, false).unwrap();
        let status = Arc::new(Mutex::new(IndexStatus::Building {
            current: 0,
            total: 1,
            file: String::new(),
        }));
        let telemetry = Arc::new(Mutex::new(IndexerTelemetry {
            queue_depth: 3,
            last_event_at: Some(1),
            last_settled_at: None,
            coalesced_rebuild: true,
        }));
        let weak = Arc::downgrade(&workspace);
        let shared = IndexerShared {
            status: status.clone(),
            telemetry: telemetry.clone(),
            bg_embed: Arc::new(Mutex::new(None)),
            cancel: Arc::new(AtomicBool::new(false)),
            search_aggression: chan_workspace::SearchAggression::Conservative,
            final_failure: Arc::new(Mutex::new(None)),
        };
        reconcile_idle(&weak, &shared);
        let snapshot = status.lock().unwrap().clone();
        match snapshot {
            IndexStatus::Idle { indexed_docs, .. } => assert!(indexed_docs >= 1),
            other => panic!("expected Idle, got {other:?}"),
        }
        // set_idle also resets the coalesced-rebuild flag.
        assert!(!telemetry.lock().unwrap().coalesced_rebuild);
    }

    #[test]
    fn set_idle_reattaches_the_embed_chip_from_the_shared_signal() {
        // An incremental reindex that lands in set_idle while a cold-build
        // embed pass is still running must reattach the chip from the shared
        // signal. With the signal cleared (the coordinator clears it when the
        // build settles), set_idle reports embedding: None.
        let (_cfg, dir, workspace) = setup_workspace();
        fs::write(dir.path().join("a.md"), "# A\n\nbody token\n").unwrap();
        apply_watch_change(&workspace, "a.md", false, false).unwrap();
        let status = Arc::new(Mutex::new(IndexStatus::Reindexing {
            file: "a.md".to_owned(),
        }));
        let telemetry = Arc::new(Mutex::new(IndexerTelemetry {
            queue_depth: 0,
            last_event_at: None,
            last_settled_at: None,
            coalesced_rebuild: false,
        }));

        // A cold-build embed is in flight: the shared signal carries progress.
        let bg_embed: BgEmbed = Arc::new(Mutex::new(Some(EmbedProgress {
            done: 3,
            total: 10,
            file: Some("notes/a.md".to_owned()),
        })));
        let shared = IndexerShared {
            status: status.clone(),
            telemetry,
            bg_embed: bg_embed.clone(),
            cancel: Arc::new(AtomicBool::new(false)),
            search_aggression: chan_workspace::SearchAggression::Conservative,
            final_failure: Arc::new(Mutex::new(None)),
        };
        set_idle(&workspace, &shared);
        match status.lock().unwrap().clone() {
            IndexStatus::Idle { embedding, .. } => {
                assert_eq!(
                    embedding,
                    Some(EmbedProgress {
                        done: 3,
                        total: 10,
                        file: Some("notes/a.md".to_owned()),
                    })
                );
            }
            other => panic!("expected Idle re-attaching the chip, got {other:?}"),
        }

        // Build settled -> the coordinator cleared the signal -> no chip.
        *bg_embed.lock().unwrap() = None;
        set_idle(&workspace, &shared);
        let settled = status.lock().unwrap().clone();
        match settled {
            IndexStatus::Idle { embedding, .. } => assert_eq!(embedding, None),
            other => panic!("expected settled Idle, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn idle_indexer_does_not_keep_workspace_handle_alive() {
        let (_cfg, _dir, workspace) = setup_workspace();
        let (_events_tx, events_rx) = tokio::sync::broadcast::channel(1);
        let indexer = super::Indexer::spawn(
            workspace.clone(),
            events_rx,
            false,
            chan_workspace::SearchAggression::Conservative,
            Arc::new(chan_workspace::NoProgress),
            tokio::sync::broadcast::channel(1).0,
        );
        // Spawn downgrades the workspace before either task is created and the
        // handle stores no strong workspace reference. This count is a
        // synchronous ownership invariant, not an eventual-release wait.
        assert_eq!(Arc::strong_count(&workspace), 1);

        drop(indexer);
        assert_eq!(Arc::strong_count(&workspace), 1);
    }

    #[test]
    fn apply_watch_change_indexes_legacy_user_root_drafts_path() {
        let (_cfg, root, workspace) = setup_workspace();
        fs::create_dir_all(root.path().join(".Drafts/untitled-1")).unwrap();
        fs::write(
            root.path().join(".Drafts/untitled-1/draft.md"),
            "# hello\napply-watch-marker here\n",
        )
        .unwrap();

        let outcome =
            apply_watch_change(&workspace, ".Drafts/untitled-1/draft.md", false, false).unwrap();
        assert_eq!(outcome, ApplyOutcome::Indexed);

        // The old spelling is ordinary user content and follows the
        // workspace watcher and indexer path.
        let graph = workspace.graph().unwrap();
        let files = graph.files().unwrap();
        assert!(
            files.iter().any(|p| p == ".Drafts/untitled-1/draft.md"),
            "graph should know the user-root path; got {files:?}"
        );

        let opts = chan_workspace::SearchOpts {
            mode: chan_workspace::SearchMode::Bm25,
            limit: 10,
            scope: None,
        };
        let hits = workspace.search("apply-watch-marker", &opts).unwrap();
        assert!(
            hits.hits
                .iter()
                .any(|h| h.path == ".Drafts/untitled-1/draft.md"),
            "BM25 should return the user-root hit; got {:?}",
            hits.hits
        );
    }

    #[test]
    fn create_event_admits_new_indexable_file_into_bm25() {
        let (_cfg, dir, workspace) = setup_workspace();
        fs::write(
            dir.path().join("brand.md"),
            "# Brand\n\nnew doc with keyword brandnewprobe\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("brand.txt"),
            "plain text with keyword brandnewprobetxt\n",
        )
        .unwrap();

        for path in ["brand.md", "brand.txt"] {
            let change = match classify(&ev(WatchKind::Created, Some(path), None)) {
                WatchAction::Changes(mut changes) => {
                    assert_eq!(changes.len(), 1);
                    changes.remove(0)
                }
                other => panic!("expected created change for {path}, got {other:?}"),
            };
            assert_eq!(
                apply_watch_change(&workspace, &change.path, change.deleted, change.is_dir)
                    .unwrap(),
                ApplyOutcome::Indexed
            );
        }

        let stats = workspace.index_stats().unwrap();
        assert_eq!(stats.indexed_docs, 2);

        let opts = SearchOpts {
            mode: SearchMode::Bm25,
            limit: 10,
            scope: None,
        };
        assert!(workspace
            .search("brandnewprobe", &opts)
            .unwrap()
            .hits
            .iter()
            .any(|hit| hit.path == "brand.md"));
        assert!(workspace
            .search("brandnewprobetxt", &opts)
            .unwrap()
            .hits
            .iter()
            .any(|hit| hit.path == "brand.txt"));
    }

    #[test]
    fn rapid_modify_burst_indexes_latest_file_body() {
        let (_cfg, dir, workspace) = setup_workspace();
        let path = dir.path().join("rapid.md");
        fs::write(&path, "# Rapid\n\nrapid-token-00\n").unwrap();
        // Each apply commits and reloads the index reader synchronously, so the
        // searches after the burst must observe the latest body immediately.
        assert_eq!(
            apply_watch_change(&workspace, "rapid.md", false, false).unwrap(),
            ApplyOutcome::Indexed
        );

        for n in 1..=5 {
            fs::write(&path, format!("# Rapid\n\nrapid-token-{n:02}\n")).unwrap();
        }
        assert_eq!(
            apply_watch_change(&workspace, "rapid.md", false, false).unwrap(),
            ApplyOutcome::Indexed
        );

        let opts = SearchOpts {
            mode: SearchMode::Bm25,
            limit: 10,
            scope: None,
        };
        let latest = workspace.search("rapid-token-05", &opts).unwrap();
        assert!(
            latest.hits.iter().any(|hit| hit.path == "rapid.md"),
            "latest rapid edit should be searchable; got {:?}",
            latest.hits
        );
        let stale = workspace.search("rapid-token-00", &opts).unwrap();
        assert!(
            stale.hits.is_empty(),
            "stale rapid edit token should not survive; got {:?}",
            stale.hits
        );
    }

    #[test]
    fn apply_watch_change_forgets_on_delete_flag() {
        let (_cfg, _dir, workspace) = setup_workspace();
        let outcome = apply_watch_change(&workspace, "gone.md", true, false).unwrap();
        assert_eq!(outcome, ApplyOutcome::Forgotten);
    }

    #[test]
    fn apply_watch_change_skips_missing_path() {
        let (_cfg, _dir, workspace) = setup_workspace();
        let outcome = apply_watch_change(&workspace, "never-existed.md", false, false).unwrap();
        assert_eq!(outcome, ApplyOutcome::SkippedMissing);
    }

    #[cfg(unix)]
    #[test]
    fn apply_watch_change_skips_symlink_to_existing_target() {
        let (_cfg, dir, workspace) = setup_workspace();
        fs::write(dir.path().join("real.md"), "# Real\n").unwrap();
        std::os::unix::fs::symlink("real.md", dir.path().join("alias.md")).unwrap();
        let outcome = apply_watch_change(&workspace, "alias.md", false, false).unwrap();
        assert_eq!(outcome, ApplyOutcome::SkippedSpecial);
    }

    #[cfg(unix)]
    #[test]
    fn apply_watch_change_skips_broken_symlink() {
        let (_cfg, dir, workspace) = setup_workspace();
        std::os::unix::fs::symlink("does-not-exist.md", dir.path().join("broken.md")).unwrap();
        let outcome = apply_watch_change(&workspace, "broken.md", false, false).unwrap();
        assert_eq!(outcome, ApplyOutcome::SkippedSpecial);
    }

    #[cfg(unix)]
    #[test]
    fn apply_watch_change_skips_fifo() {
        // `apply_watch_change` must classify a FIFO by file type before the
        // per-file index runs. An indexable FIFO such as `notes.md` would fail
        // the read with `SpecialFile` and be logged as an unreadable source.
        // `attach.fifo` is not indexable text, so the per-file index would
        // decline it by extension; this fixture pins only file-type
        // classification. Probe with `mkfifo`; skip the assertion if the
        // binary is unavailable so tests on minimal containers stay green.
        let (_cfg, dir, workspace) = setup_workspace();
        let fifo_path = dir.path().join("attach.fifo");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo_path)
            .status();
        match status {
            Ok(s) if s.success() => {}
            _ => return,
        }
        let outcome = apply_watch_change(&workspace, "attach.fifo", false, false).unwrap();
        assert_eq!(outcome, ApplyOutcome::SkippedSpecial);
    }

    #[cfg(unix)]
    #[test]
    fn apply_watch_change_special_clears_prior_index_entry() {
        // Replacing a regular .md with a symlink of the same name must clear the
        // prior index row instead of leaving it stale.
        let (_cfg, dir, workspace) = setup_workspace();
        fs::write(dir.path().join("a.md"), "# A\n").unwrap();
        assert_eq!(
            apply_watch_change(&workspace, "a.md", false, false).unwrap(),
            ApplyOutcome::Indexed
        );
        let before = workspace.index_stats().unwrap().indexed_docs;
        fs::remove_file(dir.path().join("a.md")).unwrap();
        fs::write(dir.path().join("real.md"), "# Real\n").unwrap();
        std::os::unix::fs::symlink("real.md", dir.path().join("a.md")).unwrap();
        assert_eq!(
            apply_watch_change(&workspace, "a.md", false, false).unwrap(),
            ApplyOutcome::SkippedSpecial
        );
        // Best-effort cleanup ran: the prior `a.md` row is gone.
        let after = workspace.index_stats().unwrap().indexed_docs;
        assert!(
            after < before,
            "expected indexed_docs to drop after symlink replacement; before={before} after={after}"
        );
    }

    #[test]
    fn drain_required_generation_keeps_newest_obligation() {
        let generation_1: WorkspaceGeneration = serde_json::from_str("1").unwrap();
        let generation_2: WorkspaceGeneration = serde_json::from_str("2").unwrap();
        let generation_3: WorkspaceGeneration = serde_json::from_str("3").unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        tx.send(generation_2).unwrap();
        tx.send(generation_2).unwrap();
        tx.send(generation_3).unwrap();

        assert_eq!(
            drain_required_generation(&mut rx, generation_1),
            generation_3
        );
    }

    // Dropping an `Indexer` aborts its coordinator while the pass it claimed
    // is still running on the blocking pool. The pass must be handed back when
    // that run ends, or the workspace's single active slot stays claimed and
    // every later coordinator over the workspace waits on it forever.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dropped_indexer_releases_the_pass_it_claimed() {
        let (_cfg, dir, workspace) = setup_workspace();
        fs::write(dir.path().join("a.md"), "# A\nbody\n").unwrap();
        let (reached, release) = arm_coordinator_pass_pause(workspace.root().to_path_buf());
        let (_first_events, events_rx) = broadcast::channel(64);
        let first = Indexer::spawn(
            workspace.clone(),
            events_rx,
            false,
            SearchAggression::Conservative,
            Arc::new(chan_workspace::NoProgress),
            tokio::sync::broadcast::channel(1).0,
        );
        let claimed = workspace.request_recovery(RecoveryAction::Reconcile);
        tokio::task::spawn_blocking(move || reached.recv_timeout(CONVERGENCE_BUDGET))
            .await
            .unwrap()
            .expect("the first coordinator never claimed the pass");
        assert_eq!(
            workspace
                .recovery_status()
                .active
                .map(|pass| pass.generation),
            Some(claimed),
            "the first coordinator holds the pass mid-run"
        );

        drop(first);
        let (_second_events, events_rx) = broadcast::channel(64);
        let second = Indexer::spawn(
            workspace.clone(),
            events_rx,
            false,
            SearchAggression::Conservative,
            Arc::new(chan_workspace::NoProgress),
            tokio::sync::broadcast::channel(1).0,
        );
        release.send(()).unwrap();
        let later = workspace.request_recovery(RecoveryAction::Reconcile);

        assert!(
            await_ready(&workspace, later).await,
            "the later coordinator never claimed and completed a pass; recovery={:?}",
            workspace.recovery_status()
        );
        assert!(workspace.recovery_status().completed_generation >= claimed);
        drop(second);
    }

    // A workspace outlives its indexer whenever something else still holds it:
    // the reset and metadata-import cell swaps drop the indexer and keep the
    // workspace across their drain, and a run the coordinator started keeps it
    // until the run ends and requeues its pass. A pass requeued then has no
    // claimant, and must say so rather than wake a channel nobody drains.
    //
    // Two things can make it read unowned: the drop uninstalling the driver,
    // and the aborted coordinator dropping its receiver, which closes the
    // driver. On a current-thread runtime the aborted task is not dropped
    // until the test first yields, so the read below sees the uninstall alone.
    #[tokio::test(flavor = "current_thread")]
    async fn a_pass_requeued_after_its_indexer_drops_is_unowned_until_claimed() {
        let (_cfg, dir, workspace) = setup_workspace();
        fs::write(dir.path().join("a.md"), "# A\nbody\n").unwrap();
        // Claimed before the indexer exists, standing in for a run that
        // outlives the coordinator it was started under.
        let required = workspace.request_recovery(RecoveryAction::Reconcile);
        let pass = workspace.begin_recovery().expect("the pass is claimable");
        let (_first_events, events_rx) = broadcast::channel(64);
        let first = Indexer::spawn(
            workspace.clone(),
            events_rx,
            false,
            SearchAggression::Conservative,
            Arc::new(chan_workspace::NoProgress),
            tokio::sync::broadcast::channel(1).0,
        );
        drop(first);

        workspace
            .finish_recovery(pass, RecoveryOutcome::Retry)
            .unwrap();

        assert!(
            workspace.recovery_is_unowned(),
            "the pass requeued after its indexer dropped has no claimant: {:?}",
            workspace.recovery_status()
        );
        let (_later_events, events_rx) = broadcast::channel(64);
        let later = Indexer::spawn(
            workspace.clone(),
            events_rx,
            false,
            SearchAggression::Conservative,
            Arc::new(chan_workspace::NoProgress),
            tokio::sync::broadcast::channel(1).0,
        );
        assert!(
            await_ready(&workspace, required).await,
            "a later indexer never claimed the requeued pass; recovery={:?}",
            workspace.recovery_status()
        );
        drop(later);
    }

    // `install_workspace_cell` spawns a second indexer over the same workspace
    // when a reset or import drain fails, and a handler's clone of the first
    // `Arc<Indexer>` (`AppState::try_indexer`) can drop after that. The first
    // indexer's drop must leave the second one's driver installed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropping_an_earlier_indexer_keeps_a_later_ones_driver() {
        let (_cfg, dir, workspace) = setup_workspace();
        fs::write(dir.path().join("a.md"), "# A\nbody\n").unwrap();
        let (_first_events, events_rx) = broadcast::channel(64);
        let first = Indexer::spawn(
            workspace.clone(),
            events_rx,
            false,
            SearchAggression::Conservative,
            Arc::new(chan_workspace::NoProgress),
            tokio::sync::broadcast::channel(1).0,
        );
        let (_second_events, events_rx) = broadcast::channel(64);
        let second = Indexer::spawn(
            workspace.clone(),
            events_rx,
            false,
            SearchAggression::Conservative,
            Arc::new(chan_workspace::NoProgress),
            tokio::sync::broadcast::channel(1).0,
        );
        drop(first);

        let required = workspace.request_recovery(RecoveryAction::Reconcile);

        assert!(
            !workspace.recovery_is_unowned(),
            "the later indexer's driver must survive the earlier one's drop: {:?}",
            workspace.recovery_status()
        );
        assert!(
            await_ready(&workspace, required).await,
            "the later indexer never claimed the pass; recovery={:?}",
            workspace.recovery_status()
        );
        drop(second);
    }

    // The coordinator can stop while its driver is still installed, which
    // closes the channel the driver sends on. Every wake after that fails, so
    // a pending pass has no claimant.
    #[test]
    fn a_driver_whose_coordinator_is_gone_leaves_the_pass_unowned() {
        let (_cfg, _dir, workspace) = setup_workspace();
        let (tx, rx) = mpsc::unbounded_channel();
        drop(rx);
        workspace.set_recovery_driver(Arc::new(CoordinatorDriver { tx }));

        workspace.request_recovery(RecoveryAction::Reconcile);

        assert!(
            workspace.recovery_is_unowned(),
            "a pass announced to a closed channel has no claimant: {:?}",
            workspace.recovery_status()
        );
    }

    // A pass whose action keeps failing is requeued each time. The retries
    // are spaced by the coordinator's cooldown rather than claimed back to
    // back, and meanwhile the workspace publishes an `Error` index status and
    // a `recovering` readiness.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_persistently_failing_reconcile_is_spaced_by_the_cooldown() {
        let cooldown = Duration::from_millis(150);
        let (_cfg, dir, workspace) = setup_workspace();
        fs::write(dir.path().join("a.md"), "# A\nbody\n").unwrap();
        let root = workspace.root().to_path_buf();
        let (pass_tx, mut pass_rx) = tokio::sync::mpsc::unbounded_channel();
        arm_coordinator_refresh_failure(root.clone(), pass_tx);
        for pass in 1..=4 {
            fail_coordinator_action_on_pass(&root, pass);
        }
        let status = idle_status();
        let shared = test_shared(status.clone());
        let cancel = shared.cancel.clone();
        let (tx, rx) = mpsc::unbounded_channel::<WorkspaceGeneration>();
        let coordinator = spawn_coordinator(
            Arc::downgrade(&workspace),
            shared,
            rx,
            Arc::new(chan_workspace::NoProgress),
            cooldown,
        );
        let required = workspace.request_policy_recovery(RecoveryAction::Reconcile);
        tx.send(required).unwrap();

        let mut published = None;
        tokio::time::timeout(CONVERGENCE_BUDGET, async {
            loop {
                let pass = pass_rx.recv().await.expect("probe stays armed");
                if pass == 2 {
                    published = Some((status.lock().unwrap().clone(), workspace.readiness()));
                }
                if pass >= 4 {
                    break;
                }
            }
        })
        .await
        .expect("the failing reconcile was not retried four times");
        cancel.store(true, Ordering::Relaxed);
        let starts = coordinator_pass_starts(&root);
        take_coordinator_refresh_failure(&root);
        drop(tx);
        coordinator.await.unwrap();

        let gaps: Vec<Duration> = starts[..4]
            .windows(2)
            .map(|pair| pair[1].duration_since(pair[0]))
            .collect();
        assert!(
            gaps.iter().all(|gap| *gap >= cooldown),
            "failed passes were retried inside the {cooldown:?} cooldown: gaps {gaps:?}"
        );
        let (index_status, readiness) = published.expect("pass 2 was observed");
        assert!(
            matches!(index_status, IndexStatus::Error { .. }),
            "a failing pass publishes an error status: {index_status:?}"
        );
        assert!(
            !readiness.is_ready(),
            "a failing pass keeps the workspace recovering: {readiness:?}"
        );
    }

    // The spacing is for failed actions only. A reconcile does not ride the
    // rebuild cooldown, and a failed report refresh keeps its bounded retry
    // with no wait, so with an hour-long cooldown the owed open pass still
    // settles after exactly two passes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn refresh_retries_and_reconciles_are_not_held_by_the_cooldown() {
        let (_cfg, _dir, _lib, workspace) = workspace_with_an_owed_open_pass();
        let root = workspace.root().to_path_buf();
        let required = workspace.recovery_status().generation;
        let status = idle_status();
        let shared = test_shared(status.clone());
        let cancel = shared.cancel.clone();
        let (pass_tx, mut pass_rx) = tokio::sync::mpsc::unbounded_channel();
        arm_coordinator_refresh_failure(root.clone(), pass_tx);
        let (tx, rx) = mpsc::unbounded_channel::<WorkspaceGeneration>();
        let coordinator = spawn_coordinator(
            Arc::downgrade(&workspace),
            shared,
            rx,
            Arc::new(chan_workspace::NoProgress),
            Duration::from_secs(3600),
        );
        tx.send(required).unwrap();

        let exceeded = settle_or_exceed(&workspace, &status, &mut pass_rx, 2).await;
        if exceeded.is_some() {
            cancel.store(true, Ordering::Relaxed);
        }
        let counts = take_coordinator_refresh_failure(&root);
        assert!(
            exceeded.is_none(),
            "the refresh retry bound changed: (passes, refreshes) = {counts:?}"
        );
        assert_eq!(counts, (2, 2), "(passes, refreshes)");

        drop(tx);
        coordinator.await.unwrap();
    }

    /// The index status the coordinator over `status` publishes next as an
    /// error, read within the convergence budget.
    async fn next_error(status: &Arc<Mutex<IndexStatus>>) -> String {
        tokio::time::timeout(CONVERGENCE_BUDGET, async {
            loop {
                let current = status.lock().unwrap().clone();
                if let IndexStatus::Error { message } = current {
                    break message;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the index status never read as an error")
    }

    // A full rebuild over more indexable files than the listing holds fails,
    // and the index status the chip shows names the setting that fixes it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_listing_over_the_cap_names_its_fix_on_the_index_status() {
        let (_cfg, dir, workspace) = setup_workspace();
        for n in 0..3 {
            fs::write(dir.path().join(format!("n{n}.md")), "# N\n").unwrap();
        }
        let _limit = chan_workspace::workspace::listing_limit_test_hooks::lower(&workspace, 2);
        let status = idle_status();
        let (tx, rx) = mpsc::unbounded_channel::<WorkspaceGeneration>();
        let coordinator = spawn_coordinator(
            Arc::downgrade(&workspace),
            test_shared(status.clone()),
            rx,
            Arc::new(chan_workspace::NoProgress),
            Duration::from_millis(50),
        );
        tx.send(workspace.request_recovery(RecoveryAction::FullRebuild))
            .unwrap();

        let message = next_error(&status).await;
        coordinator.abort();

        assert!(message.contains("more than 2 files"), "{message}");
        assert!(
            message.contains("Settings > This workspace > Excluded directories"),
            "{message}"
        );
    }

    #[test]
    fn the_listing_cap_reads_with_its_digits_grouped() {
        let message = action_error_message(&chan_workspace::ChanError::ListingTooLarge {
            observed: 500_000,
            limit: 500_000,
        });
        assert!(message.contains("more than 500,000 files"), "{message}");
        assert_eq!(grouped(2), "2");
        assert_eq!(grouped(1_000), "1,000");
        assert_eq!(grouped(12_345_678), "12,345,678");
    }

    /// Wait until recovery is ready with `generation` complete.
    async fn await_generation(workspace: &Workspace, generation: WorkspaceGeneration) {
        tokio::time::timeout(CONVERGENCE_BUDGET, async {
            loop {
                let recovery = workspace.recovery_status();
                if recovery.is_ready() && recovery.completed_generation >= generation {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "generation {} never completed: {:?}",
                generation.get(),
                workspace.recovery_status()
            )
        });
    }

    // A full rebuild over more indexable files than the listing holds fails
    // the same way however often it runs, so the pass ends there: it is not
    // retried on the cooldown, the workspace reads ready, the rebuild marker
    // is gone and the error stays on the status past an apply that settles
    // beside it. A later trigger runs the rebuild again, and one under the cap
    // builds.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_listing_over_the_cap_is_final_for_its_pass() {
        let cooldown = Duration::from_millis(50);
        let (_cfg, dir, workspace) = setup_workspace();
        for n in 0..3 {
            fs::write(dir.path().join(format!("n{n}.md")), "# N\n").unwrap();
        }
        let root = workspace.root().to_path_buf();
        let marker = workspace.paths().graph_dir.join("rebuild.inprogress");
        let limit = chan_workspace::workspace::listing_limit_test_hooks::lower(&workspace, 2);
        let (pass_tx, _pass_rx) = tokio::sync::mpsc::unbounded_channel();
        arm_coordinator_refresh_failure(root.clone(), pass_tx);
        let status = idle_status();
        let shared = test_shared(status.clone());
        let (tx, rx) = mpsc::unbounded_channel::<WorkspaceGeneration>();
        let coordinator = spawn_coordinator(
            Arc::downgrade(&workspace),
            shared.clone(),
            rx,
            Arc::new(chan_workspace::NoProgress),
            cooldown,
        );

        let (failed_finished, failed_release) =
            arm_coordinator_after_finish_pause(root.clone(), RecoveryOutcome::Failed);
        let first = workspace.request_recovery(RecoveryAction::FullRebuild);
        tx.send(first).unwrap();
        tokio::task::spawn_blocking(move || failed_finished.recv_timeout(CONVERGENCE_BUDGET))
            .await
            .unwrap()
            .expect("the failed pass did not finish");
        let failed_recovery = workspace.recovery_status();
        let failed_status = status.lock().unwrap().clone();
        failed_release.send(()).unwrap();
        assert!(
            failed_recovery.is_ready() && failed_recovery.completed_generation >= first,
            "the failed generation was not complete at the pause: {failed_recovery:?}"
        );
        assert!(
            matches!(&failed_status, IndexStatus::Error { message } if message.contains("Excluded directories")),
            "the failed pass left a ready generation with {failed_status:?}"
        );
        let message = next_error(&status).await;
        assert!(message.contains("Excluded directories"), "{message}");
        let recovery = workspace.recovery_status();
        assert!(
            recovery.is_ready() && recovery.completed_generation >= first,
            "the failed pass was requeued: {recovery:?}"
        );
        assert!(!marker.exists(), "the failed pass left its rebuild marker");
        tokio::time::sleep(cooldown * 6).await;
        assert_eq!(
            coordinator_pass_starts(&root).len(),
            1,
            "the failed pass ran again on the cooldown"
        );
        assert!(workspace.recovery_status().is_ready());

        // What a per-file apply calls once it settles.
        set_idle(&workspace, &shared);
        assert!(
            matches!(&*status.lock().unwrap(), IndexStatus::Error { message: m } if *m == message),
            "an apply beside the failed pass cleared its error: {:?}",
            status.lock().unwrap()
        );

        // The Rebuild index command requests a full rebuild as this does.
        let second = workspace.request_recovery(RecoveryAction::FullRebuild);
        tx.send(second).unwrap();
        await_generation(&workspace, second).await;
        assert_eq!(
            coordinator_pass_starts(&root).len(),
            2,
            "a new trigger ran no pass"
        );
        assert!(matches!(
            &*status.lock().unwrap(),
            IndexStatus::Error { .. }
        ));

        take_coordinator_refresh_failure(&root);
        drop(limit);
        let (finished, release) =
            arm_coordinator_after_finish_pause(root.clone(), RecoveryOutcome::Complete);
        let third = workspace.request_recovery(RecoveryAction::FullRebuild);
        tx.send(third).unwrap();
        tokio::task::spawn_blocking(move || finished.recv_timeout(CONVERGENCE_BUDGET))
            .await
            .unwrap()
            .expect("the third pass did not finish");
        let recovery = workspace.recovery_status();
        let status_at_finish = status.lock().unwrap().clone();
        release.send(()).unwrap();
        assert!(
            recovery.is_ready() && recovery.completed_generation >= third,
            "the third generation was not complete at the pause: {recovery:?}"
        );
        assert!(
            matches!(
                &status_at_finish,
                IndexStatus::Idle { indexed_docs, .. } if *indexed_docs >= 3
            ),
            "a rebuild under the cap did not build: {status_at_finish:?}"
        );

        drop(tx);
        coordinator.await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_final_pass_publishes_status_before_finish_but_stamps_after_readiness() {
        let (_cfg, dir, workspace) = setup_workspace();
        fs::write(dir.path().join("a.md"), "# A\n").unwrap();
        let root = workspace.root().to_path_buf();
        let status = idle_status();
        let shared = test_shared(status.clone());
        let telemetry = shared.telemetry.clone();
        let (reached, release) =
            arm_coordinator_before_finish_pause(root.clone(), RecoveryOutcome::Complete);
        let (finished, finish_release) =
            arm_coordinator_after_finish_pause(root, RecoveryOutcome::Complete);
        let (tx, rx) = mpsc::unbounded_channel::<WorkspaceGeneration>();
        let coordinator = spawn_coordinator(
            Arc::downgrade(&workspace),
            shared,
            rx,
            Arc::new(chan_workspace::NoProgress),
            Duration::from_millis(10),
        );
        let first = workspace.request_recovery(RecoveryAction::FullRebuild);
        tx.send(first).unwrap();
        tokio::task::spawn_blocking(move || reached.recv_timeout(CONVERGENCE_BUDGET))
            .await
            .unwrap()
            .expect("the first pass did not reach finish");

        let recovery = workspace.recovery_status();
        let status_before_finish = status.lock().unwrap().clone();
        let settled_before_finish = telemetry.lock().unwrap().last_settled_at;
        assert_eq!(recovery.active.map(|pass| pass.generation), Some(first));
        assert!(!recovery.is_ready(), "the pass finished before its pause");
        assert!(
            matches!(status_before_finish, IndexStatus::Idle { .. }),
            "the final status was not published before finish: {status_before_finish:?}"
        );
        assert_eq!(
            settled_before_finish, None,
            "an active pass must not have a settled timestamp"
        );

        let second = workspace.request_recovery(RecoveryAction::FullRebuild);
        tx.send(second).unwrap();
        release.send(()).unwrap();
        tokio::task::spawn_blocking(move || finished.recv_timeout(CONVERGENCE_BUDGET))
            .await
            .unwrap()
            .expect("the first pass did not finish");
        let after_first = workspace.recovery_status();
        let settled_after_first = telemetry.lock().unwrap().last_settled_at;
        finish_release.send(()).unwrap();
        assert_eq!(
            after_first.pending.map(|pass| pass.generation),
            Some(second)
        );
        assert!(!after_first.is_ready(), "the queued pass was lost");
        assert_eq!(
            settled_after_first, None,
            "a nonfinal pass was stamped settled"
        );
        await_generation(&workspace, second).await;
        drop(tx);
        coordinator.await.unwrap();
        assert!(telemetry.lock().unwrap().last_settled_at.is_some());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_queued_pass_does_not_publish_the_active_pass_as_final() {
        let (_cfg, dir, workspace) = setup_workspace();
        fs::write(dir.path().join("a.md"), "# A\n").unwrap();
        let root = workspace.root().to_path_buf();
        let status = idle_status();
        let shared = test_shared(status.clone());
        let (running, resume_run) = arm_coordinator_pass_pause(root.clone());
        let (finishing, resume_finish) =
            arm_coordinator_before_finish_pause(root, RecoveryOutcome::Complete);
        let (tx, rx) = mpsc::unbounded_channel::<WorkspaceGeneration>();
        let coordinator = spawn_coordinator(
            Arc::downgrade(&workspace),
            shared,
            rx,
            Arc::new(chan_workspace::NoProgress),
            Duration::from_millis(10),
        );
        let first = workspace.request_recovery(RecoveryAction::FullRebuild);
        tx.send(first).unwrap();
        tokio::task::spawn_blocking(move || running.recv_timeout(CONVERGENCE_BUDGET))
            .await
            .unwrap()
            .expect("the first pass did not start");
        let second = workspace.request_recovery(RecoveryAction::FullRebuild);
        tx.send(second).unwrap();
        resume_run.send(()).unwrap();
        tokio::task::spawn_blocking(move || finishing.recv_timeout(CONVERGENCE_BUDGET))
            .await
            .unwrap()
            .expect("the first pass did not reach finish");

        let recovery = workspace.recovery_status();
        let status_before_finish = status.lock().unwrap().clone();
        assert_eq!(recovery.active.map(|pass| pass.generation), Some(first));
        assert_eq!(recovery.pending.map(|pass| pass.generation), Some(second));
        assert!(
            matches!(status_before_finish, IndexStatus::Building { .. }),
            "a queued pass was published as final: {status_before_finish:?}"
        );

        resume_finish.send(()).unwrap();
        await_generation(&workspace, second).await;
        drop(tx);
        coordinator.await.unwrap();
    }
}
