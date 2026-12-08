// Workspace: a registered directory exposed as a sandboxed filesystem
// plus search and graph. Reads and writes of user paths route through the
// cap-std `RootedFs` core and the editable-text gate; tree listings walk
// paths from the root, resolving prefixes through
// `fs_ops::resolve_safe_strict`. Per-workspace metadata (index, graph,
// sessions, tokens, trash, report) lives outside the user's notes
// tree under ~/.chan/workspaces/<metadata_key>/.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::dashboard::{self, DashboardConfig, ScreensaverTheme};
use crate::drafts::{self, DraftRef};
use crate::error::{ChanError, Result};
use crate::fs_ops;
use crate::graph::{FileRecord, GraphView};
use crate::index::{
    BuildOptions, BuildSummary, Index, Mode as SearchMode, SearchAggression, SearchResult,
};
use crate::lock::WorkspaceLock;
use crate::markdown;
use crate::paths::{ensure_workspace_metadata_dirs_in, WorkspacePaths};
use crate::registry::KnownWorkspace;
use crate::report::{ReportFanOut, ReportState};
use crate::rooted_fs::{canonical_posix, describe_cap_file_kind, RootedFs, StagedWrite};
use crate::trash::{self, TrashEmptyReport, TrashEntry, TRASH_RETENTION_SECS};
use crate::watch::{WatchCallback, WatchEvent, WatchHandle, WatchKind};
use crate::{Report, ReportScope};

pub use crate::fs_ops::{AtomicWriteKind, AtomicWriteSink};

#[path = "workspace_listed_files.rs"]
mod listed_files;
pub use listed_files::ListedFiles;

/// Canonical editable-content threshold. It caps new `write_text` content,
/// buffered editor opens, and incremental indexing; the server reports this
/// same value as `max_editable_bytes` so those paths cannot disagree.
/// Markdown / txt notes are human-authored; 2 MiB is roughly 2M characters
/// of dense English, far past any realistic note. Anything larger is almost
/// certainly either a bug, a binary file mislabelled with `.md`, or an LLM
/// tool running away. Legacy files above the threshold remain editable only
/// within their existing semantic write budget and stay available through
/// chunked reads, but are not buffered or incrementally indexed.
pub const TEXT_WRITE_LIMIT: u64 = 2 * 1024 * 1024;

/// Chunk size for streaming editable text reads. Large enough to amortize
/// syscalls, small enough that the editor can paint early on large files.
pub const TEXT_READ_CHUNK_SIZE: usize = 64 * 1024;

/// Chunk size for bounded opaque-byte reads.
pub const BINARY_STREAM_CHUNK_SIZE: usize = 64 * 1024;

/// File written to `paths.graph_dir` before `rebuild_graph` starts
/// and removed after `Index::build_all` commits. Its presence at
/// `Workspace::open` time means a previous reindex did not run to
/// completion: the graph may have been rebuilt while the search
/// index never reached `bm25.commit()`, so graph + index can
/// disagree about freshness. The next open seeds a supervised full
/// rebuild while `Workspace::needs_rebuild()` keeps readiness truthful.
const REBUILD_MARKER: &str = "rebuild.inprogress";

/// Persisted form of the in-process rename log, kept under
/// `paths.graph_dir`. Carries every `(old_path -> current_path)`
/// pair the workspace has accumulated since the last `reindex`. The
/// editor batches link rewrites across multiple renames using this
/// table, so losing it on a crash silently breaks the chain: a
/// rename A->B followed by B->C would, on restart, not know that
/// the original A name now points at C. Persisting after every
/// append rebuilds that knowledge on the next open. Cleared
/// together with the in-memory map at the end of `reindex_with`.
const RENAME_LOG_FILE: &str = "rename_log.json";

/// Pending-writes journal: a JSON map of `{rel_path: PendingOp}`
/// kept under `paths.graph_dir`. Every per-file mutation
/// (`index_file`, `forget_file`) adds an entry before touching
/// graph/index and removes it after both backends commit, all
/// serialized via `Workspace.write_serial`. The journal exists because
/// the per-file op is not a single transaction: the graph commit
/// runs first (sqlite), the index commit runs second (tantivy +
/// vectors), and a crash between them leaves graph and index
/// disagreeing about the file. On the next `Workspace::open` any
/// entries still in the journal seed supervised replay, which
/// `needs_replay_writes()` reports.
const PENDING_WRITES_FILE: &str = "pending_writes.json";

/// Store `value` in `slot` and report whether that changed it, the shape
/// every dashboard setter hands to `update_dashboard`.
fn replace_if_changed<T: PartialEq>(slot: &mut T, value: T) -> bool {
    if *slot == value {
        return false;
    }
    *slot = value;
    true
}

/// What `replay_pending_writes` should do for a journaled entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum PendingOp {
    /// The mutation in flight was an upsert. Replay re-runs the
    /// indexer against the file at its current on-disk state. If
    /// the file is gone (deleted between the crash and the replay)
    /// the replay degrades to a forget, since "rel was being
    /// indexed but no longer exists" is unambiguous.
    Index,
    /// The mutation in flight was a forget. Replay re-runs the
    /// forget, idempotent against an already-cleaned backend.
    Forget,
}

/// User-facing search knobs. The mode defaults to Hybrid (BM25 +
/// dense, RRF-fused) when the binary is built with `embeddings`,
/// otherwise the facade falls back to BM25 with `ready: false`.
#[derive(Debug, Clone, Default)]
pub struct SearchOpts {
    pub mode: SearchMode,
    /// Hard cap on results returned. Defaults to 50 when 0.
    pub limit: u32,
    /// Optional subdir scope (relative to workspace root). When set,
    /// only paths under this prefix are returned. None = whole
    /// workspace. Filtering is post-rank: the index doesn't track
    /// scope, the Workspace does.
    pub scope: Option<String>,
}

pub use fs_ops::TreeEntry;

/// One entry of a single-directory listing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DirEntry {
    pub name: String,
    pub is_dir: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileStat {
    pub size: u64,
    /// Last modification time as Unix seconds. Coarse, useful for
    /// display and for the graph DB which stores i64 seconds.
    pub mtime: Option<i64>,
    /// Last modification time as Unix nanoseconds. Fits an i64
    /// until year 2262. The token `write_text_if_unchanged` compares:
    /// on filesystems with sub-second mtime (ext4 / xfs / APFS /
    /// btrfs) it tells apart two edits within the same wall-clock
    /// second, and on filesystems that only carry seconds it resolves
    /// whole seconds only. A timestamp can stay equal across a write, so
    /// the mtime alone never proves the disk is unchanged; callers
    /// that pass the bytes they last observed (`expected_disk`) get a
    /// matching token checked against the file's content too. `None`
    /// when the platform reports no modification time or it does not
    /// fit (before the Unix epoch, past 2262); an existing file with
    /// no token always fails that check as a conflict.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtime_ns: Option<i64>,
    pub is_dir: bool,
}

/// Sandboxed classification of a workspace-relative path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkspacePath {
    Missing,
    Regular(FileStat),
    Directory(FileStat),
    Special(fs_ops::PathKind),
}

/// What [`Workspace::remove_if_empty`] did with its path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmptyRemoval {
    /// The file was empty, and is in the trash.
    Removed,
    /// The path holds something other than an empty regular file, and it
    /// stays at its name.
    Kept,
    /// The file the removal moved aside held something, and another file
    /// took its name meanwhile: it is kept beside that name, at this
    /// root-relative path.
    KeptBeside(String),
}

/// How many free names beside its own a file
/// [`Workspace::remove_if_empty`] moved aside tries when another file took
/// its name, each taken by yet another writer before the rename.
const PUT_BACK_ATTEMPTS: usize = 16;

/// Successful strict write preflight.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WritableFile {
    /// Existing target stat, or `None` when the write will create it.
    pub stat: Option<FileStat>,
}

/// Opaque-byte reader that synchronously reads at most [`BINARY_STREAM_CHUNK_SIZE`] bytes per call on the caller's thread.
pub struct BoundedFileReader {
    pub(crate) stat: FileStat,
    pub(crate) slice: (u64, u64),
    /// Open handle, already positioned at the slice start. Chunks are read on
    /// the consumer's own thread rather than by a producer running ahead of
    /// it, so a bulk transfer costs the lane worker that is already reading it
    /// and no second thread.
    pub(crate) file: Option<cap_std::fs::File>,
    pub(crate) remaining: u64,
}

impl BoundedFileReader {
    /// Metadata from the open file handle that supplies the byte stream.
    pub fn stat(&self) -> &FileStat {
        &self.stat
    }

    /// `(start, len)` of the byte window this reader streams, clamped
    /// against the open handle's size. A whole-file reader reports
    /// `(0, size)`. Callers derive framing (e.g. HTTP `Content-Range`)
    /// from this so their headers always match the bytes streamed.
    pub fn slice(&self) -> (u64, u64) {
        self.slice
    }
}

impl Iterator for BoundedFileReader {
    type Item = Result<Vec<u8>>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining == 0 {
            self.file = None;
            return None;
        }
        use std::io::Read as _;
        let file = self.file.as_mut()?;
        let want = self.remaining.min(BINARY_STREAM_CHUNK_SIZE as u64) as usize;
        let mut chunk = vec![0u8; want];
        let count = match file.read(&mut chunk) {
            // Framing comes from the open handle's stat so callers can declare
            // one stable representation. Growth is ignored after `remaining`
            // reaches zero; shrinkage must fail the consumer instead of
            // silently producing fewer bytes than its declared response or tar
            // entry.
            Ok(0) => {
                let short_by = self.remaining;
                self.remaining = 0;
                self.file = None;
                return Some(Err(ChanError::Io(format!(
                    "file shortened during bounded read with {short_by} bytes remaining"
                ))));
            }
            Ok(count) => count,
            Err(error) => {
                self.remaining = 0;
                self.file = None;
                return Some(Err(ChanError::from(error)));
            }
        };
        chunk.truncate(count);
        self.remaining -= count as u64;
        Some(Ok(chunk))
    }
}

/// Ordered events produced by `Workspace::read_text_with_stat_chunked`.
pub enum TextReadEvent<'a> {
    /// Metadata from the open file handle. This is emitted before
    /// chunks so editor callers can keep the CAS token tied to the
    /// bytes being streamed.
    Meta(&'a FileStat),
    /// A valid UTF-8 chunk from the file.
    Chunk(&'a str),
    /// The file was read to EOF.
    Done,
}

/// A wiki-link resolved to an actual workspace file. `path` is the
/// POSIX rel path of the file that exists today; `anchor` is the
/// `#section` fragment from the original target, passed through
/// unchanged. `kind` is the graph-recorded node kind (file vs
/// contact); callers (the editor) use it to render a kind-aware
/// pill without re-parsing the target's frontmatter. See
/// `Workspace::resolve_link` for the resolution rules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedLink {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor: Option<String>,
    /// Defaults to `File` when the graph hasn't indexed the target
    /// yet (fresh file, indexer behind), or when a future variant
    /// is introduced and an older client deserializes the response.
    /// `#[serde(default)]` keeps wire compatibility with payloads
    /// that omit the field entirely.
    #[serde(default)]
    pub kind: crate::graph::NodeKind,
    /// True when `path` is a directory rather than a file. Directory
    /// links open the file browser at that folder instead of the text
    /// editor. `#[serde(default)]` keeps wire compatibility with older
    /// payloads that omit the field.
    #[serde(default)]
    pub is_dir: bool,
}

/// Result of `Workspace::rename_with_link_rewrite`. Captures both halves
/// of the operation: which files physically moved, and which other
/// files had their content rewritten to keep links valid.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenameOutcome {
    /// Every `(old_path, new_path)` pair the rename moved. For a
    /// file-to-file rename this is a single entry; for a directory
    /// rename it is one entry per regular-file descendant. Sorted
    /// lexicographically by old path so callers can diff stably.
    pub renamed: Vec<(String, String)>,
    /// Source files whose markdown contents were rewritten to point
    /// at the new locations. Workspace-rooted POSIX paths (post-rename).
    pub rewritten: Vec<String>,
    /// Source files where the rewrite was aborted because the file
    /// changed between read and write (CAS conflict). The rename
    /// itself still stands; a follow-up reindex + rewrite-retry can
    /// reconcile these later.
    pub conflicts: Vec<String>,
}

/// Result of `Workspace::copy`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CopyOutcome {
    /// Every destination path created by the copy (workspace-rooted POSIX),
    /// sorted lexicographically. One entry for a file copy; one per
    /// copied regular-file descendant for a subtree copy.
    pub created: Vec<String>,
}

/// What `Workspace::reconcile` did.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReconcileReport {
    /// Files whose graph + index were refreshed because they were
    /// new on disk or had a different mtime than the graph row.
    /// Sorted by path.
    pub upserted: Vec<String>,
    /// Files dropped from graph + index because they no longer
    /// exist on disk. Sorted by path.
    pub forgotten: Vec<String>,
    /// Files that matched the graph and were skipped. Cardinality
    /// only; the path list would dwarf the diff on large workspaces.
    pub unchanged: usize,
    /// Files the pass could not read, so they appear in neither
    /// `upserted` nor `unchanged` and the counts do not add up to the
    /// walk. A file that is not valid UTF-8, a file the process
    /// cannot open, or one removed between the walk and the index.
    /// A `.txt` that does not decode is listed by the pass that
    /// records it and counted as unchanged by later passes.
    /// Sorted by path; each one is also logged at warn with the
    /// underlying error.
    pub failed: Vec<String>,
}

/// Paths attempted by a subtree forget, together with its mutation outcome.
/// A failure can follow a graph commit, so callers invalidating graph views
/// must retain the attempted paths even when `outcome` is an error.
#[derive(Debug)]
pub struct ForgetSubtreeOutcome {
    /// Sorted, deduplicated workspace-relative file paths whose forget began.
    pub paths: Vec<String>,
    /// The first per-file failure, or success after every known path.
    pub outcome: Result<()>,
}

/// Monotonic tag for recovery and policy-convergence work.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct WorkspaceGeneration(u64);

impl WorkspaceGeneration {
    /// The generation before any recovery was requested.
    pub const INITIAL: Self = Self(0);

    /// The raw counter value.
    pub fn get(self) -> u64 {
        self.0
    }

    fn next(self) -> Self {
        Self(self.0.saturating_add(1))
    }
}

/// Recovery work ordered by dominance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryAction {
    Replay,
    Reconcile,
    FullRebuild,
}

/// One immutable unit of recovery work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryPass {
    pub generation: WorkspaceGeneration,
    pub action: RecoveryAction,
}

/// How [`Workspace::finish_recovery`] ends the active pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryOutcome {
    /// The pass action succeeded. While a persisted-report refresh is owed,
    /// `finish_recovery` treats this as [`RecoveryOutcome::Retry`], so it
    /// completes a generation only once no refresh is owed.
    Complete,
    /// Complete the pass's generation although the persisted-report refresh
    /// is still owed.
    ///
    /// This is the only outcome that completes a generation past an owed
    /// refresh. It is for a claimant whose pass action succeeded, whose own
    /// [`Workspace::refresh_persisted_report_if_owed`] calls failed, and which
    /// bounds how often it retries them. Once nothing else is pending the
    /// workspace reports ready over a stale persisted report. The obligation
    /// is not cleared: the sender still owes the refresh and must call it again
    /// on the passes it claims later, and until one succeeds every
    /// `Complete`, from any claimant, keeps being requeued.
    CompleteWithReportRefreshOwed,
    /// The pass action failed in a way running the same pass again cannot
    /// change, such as a listing over its cap: complete the pass's generation
    /// without requeueing it, so readiness reads ready rather than recovering
    /// toward a pass that fails each time it runs. An owed persisted-report
    /// refresh stays owed. The next pass a trigger requests runs the action
    /// again.
    Failed,
    /// Requeue the pass, merged into any pass requested meanwhile, and wake the
    /// installed recovery driver.
    Retry,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PersistedReportRefresh {
    Settled,
    Owed,
    Refreshing,
    /// A refresh is running and a watcher loss arrived after it was claimed.
    /// Its scan may predate the lost events, so it settles nothing.
    RefreshingOwedAgain,
}

/// Owe a rescan of the report, because a watcher loss left rows the warm
/// index cannot tell apart from current ones.
pub(crate) fn owe_persisted_report_refresh(state: &std::sync::Mutex<PersistedReportRefresh>) {
    let mut state = state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *state = match *state {
        PersistedReportRefresh::Settled | PersistedReportRefresh::Owed => {
            PersistedReportRefresh::Owed
        }
        PersistedReportRefresh::Refreshing | PersistedReportRefresh::RefreshingOwedAgain => {
            PersistedReportRefresh::RefreshingOwedAgain
        }
    };
}

struct PersistedReportRefreshGuard<'a> {
    state: &'a std::sync::Mutex<PersistedReportRefresh>,
    settled: bool,
}

impl Drop for PersistedReportRefreshGuard<'_> {
    fn drop(&mut self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *state = if self.settled && *state == PersistedReportRefresh::Refreshing {
            PersistedReportRefresh::Settled
        } else {
            PersistedReportRefresh::Owed
        };
    }
}

/// Executes the recovery passes a workspace parks.
///
/// A parked pass carries no worker of its own. The startup worker drains the
/// plan the workspace was opened with and then exits, and every other executor
/// is driven from outside this crate, so a pass requested afterwards is claimed
/// only if something is listening. Whoever owns that claim installs itself
/// through [`Workspace::set_recovery_driver`] and uninstalls itself through
/// [`Workspace::clear_recovery_driver`] when it stops; a workspace with no
/// driver, or only a closed one, reports its unclaimed passes through
/// [`Workspace::recovery_is_unowned`] instead of parking on them silently.
pub trait RecoveryDriver: Send + Sync {
    /// Announce that a pass is pending and `generation` must be reached.
    ///
    /// Called from the write paths that park passes, so it must not block or
    /// re-enter the workspace.
    fn wake(&self, generation: WorkspaceGeneration);

    /// True once this driver can no longer claim a pass, such as when the
    /// executor its wakes reach has stopped. A closed driver counts as no
    /// driver, so a pass it would have claimed reads as unowned. The same
    /// rule as [`wake`](Self::wake) applies: it must not block or re-enter
    /// the workspace.
    fn is_closed(&self) -> bool {
        false
    }
}

/// Point-in-time state of the workspace recovery coordinator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryStatus {
    /// The newest generation recovery has been asked to reach.
    pub generation: WorkspaceGeneration,
    /// The newest generation a finished pass reached.
    pub completed_generation: WorkspaceGeneration,
    /// The pass running now, if any.
    pub active: Option<RecoveryPass>,
    /// The pass queued behind it, if any.
    pub pending: Option<RecoveryPass>,
}

impl RecoveryStatus {
    /// Ready when no pass is active or pending and the completed generation
    /// has caught up with the requested one.
    pub fn is_ready(self) -> bool {
        self.active.is_none()
            && self.pending.is_none()
            && self.completed_generation >= self.generation
    }

    /// The action of the pending pass, else of the active one.
    pub fn required_action(self) -> Option<RecoveryAction> {
        self.pending.or(self.active).map(|pass| pass.action)
    }

    fn ready() -> Self {
        Self {
            generation: WorkspaceGeneration::INITIAL,
            completed_generation: WorkspaceGeneration::INITIAL,
            active: None,
            pending: None,
        }
    }

    fn seeded(action: RecoveryAction) -> Self {
        let generation = WorkspaceGeneration::INITIAL.next();
        Self {
            generation,
            completed_generation: WorkspaceGeneration::INITIAL,
            active: None,
            pending: Some(RecoveryPass { generation, action }),
        }
    }
}

/// Consumer-facing readiness projection for server, desktop, and CLI.
///
/// This is copied from one recovery-coordinator snapshot and carries no
/// synchronization primitive or worker handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum WorkspaceReadiness {
    Ready {
        generation: WorkspaceGeneration,
    },
    Recovering {
        generation: WorkspaceGeneration,
        completed_generation: WorkspaceGeneration,
        required_action: Option<RecoveryAction>,
        active_generation: Option<WorkspaceGeneration>,
        pending_generation: Option<WorkspaceGeneration>,
    },
}

impl WorkspaceReadiness {
    /// Whether the workspace is `Ready`.
    pub fn is_ready(self) -> bool {
        matches!(self, Self::Ready { .. })
    }
}

impl Default for WorkspaceReadiness {
    fn default() -> Self {
        Self::Ready {
            generation: WorkspaceGeneration::INITIAL,
        }
    }
}

impl From<RecoveryStatus> for WorkspaceReadiness {
    fn from(status: RecoveryStatus) -> Self {
        if status.is_ready() {
            Self::Ready {
                generation: status.generation,
            }
        } else {
            Self::Recovering {
                generation: status.generation,
                completed_generation: status.completed_generation,
                required_action: status.required_action(),
                active_generation: status.active.map(|pass| pass.generation),
                pending_generation: status.pending.map(|pass| pass.generation),
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PersistedStateReadiness {
    Cold,
    Populated,
    Inconsistent,
}

/// Metadata-only startup work derived before `Workspace::open` returns.
///
/// The plan contains no filesystem walk result. It is built from durable
/// recovery markers, the pending-write journal, graph state readiness, the
/// generated scope, and whether a persisted report needs loading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RecoveryPlan {
    generation: WorkspaceGeneration,
    replay_pending_writes: bool,
    action: Option<RecoveryAction>,
}

#[cfg(test)]
#[derive(Debug, Clone)]
pub(crate) struct RecoveryObservation {
    pub(crate) events: std::collections::VecDeque<String>,
    pub(crate) last_result: Option<String>,
    pub(crate) last_error: Option<String>,
}

#[cfg(test)]
impl RecoveryObservation {
    fn new(plan: String) -> Self {
        Self {
            events: std::collections::VecDeque::from([plan]),
            last_result: None,
            last_error: None,
        }
    }

    fn record(&mut self, event: String) {
        if self.events.len() == 24 {
            self.events.pop_front();
        }
        self.events.push_back(event);
    }
}

#[cfg(test)]
struct RecoveryWorkerExit<'a>(&'a Workspace);

#[cfg(test)]
impl Drop for RecoveryWorkerExit<'_> {
    fn drop(&mut self) {
        self.0.observe_recovery(format!(
            "worker exit panicking={}",
            std::thread::panicking()
        ));
    }
}

impl RecoveryPlan {
    fn derive(
        needs_rebuild: bool,
        replay_pending_writes: bool,
        readiness: PersistedStateReadiness,
        refresh_report: bool,
    ) -> (RecoveryStatus, Self) {
        let action = if needs_rebuild || readiness == PersistedStateReadiness::Inconsistent {
            Some(RecoveryAction::FullRebuild)
        } else if replay_pending_writes {
            Some(RecoveryAction::Replay)
        } else if readiness == PersistedStateReadiness::Populated || refresh_report {
            Some(RecoveryAction::Reconcile)
        } else {
            None
        };
        let recovery = action
            .map(RecoveryStatus::seeded)
            .unwrap_or_else(RecoveryStatus::ready);
        (
            recovery,
            Self {
                generation: recovery.generation,
                replay_pending_writes,
                action,
            },
        )
    }

    fn has_work(self) -> bool {
        self.replay_pending_writes || self.action.is_some()
    }
}

struct RecoveryWorker {
    stop: Arc<AtomicBool>,
    worker: std::sync::Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl RecoveryWorker {
    fn new() -> Self {
        Self {
            stop: Arc::new(AtomicBool::new(false)),
            worker: std::sync::Mutex::new(None),
        }
    }

    fn start(&self, workspace: std::sync::Weak<Workspace>, plan: RecoveryPlan) -> Result<()> {
        if !plan.has_work() {
            return Ok(());
        }
        let stop = Arc::clone(&self.stop);
        let worker = std::thread::Builder::new()
            .name("chan-workspace-recovery".to_string())
            .spawn(move || run_open_recovery(workspace, plan, &stop))
            .map_err(|error| {
                ChanError::io_with_context(error, "spawn workspace recovery worker")
            })?;
        *self.worker.lock().unwrap() = Some(worker);
        Ok(())
    }

    /// True while the startup worker thread is still alive. A pending pass is
    /// unowned only once this is false: until then the worker is the claimant.
    fn is_running(&self) -> bool {
        self.worker
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|worker| !worker.is_finished())
    }

    fn stop_and_join(&self) {
        self.stop.store(true, Ordering::Release);
        self.join();
    }

    fn join(&self) {
        let Some(worker) = self.worker.lock().unwrap().take() else {
            return;
        };
        if worker.thread().id() == std::thread::current().id() {
            return;
        }
        if worker.join().is_err() {
            tracing::warn!("workspace recovery worker panicked");
        }
    }
}

impl Drop for RecoveryWorker {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

/// One-shot steps inside [`Workspace::remove_if_empty`], for a test that
/// plays another program writing at a point the removal cannot be paused at
/// from outside.
///
/// Compiled for this crate's tests and for downstream test builds that
/// enable `test-hooks`. A hook is keyed by the file's path under the
/// workspace's root ([`Workspace::root`]) and the step, runs once, when a
/// removal of that file reaches the step, and the guard [`at`] returns
/// removes a hook no removal ran.
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub mod empty_removal_hooks {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex, PoisonError};

    /// Where in the removal a hook runs.
    #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
    pub enum Step {
        /// After the look that found an empty file, before the move aside.
        Looked,
        /// After the move aside, before the moved file is judged.
        MovedAside,
        /// After a file found filled went back to its name, or beside it,
        /// before the removal answers.
        PutBack,
    }

    type Key = (PathBuf, Step);
    type Hook = Box<dyn FnOnce() + Send>;
    static HOOKS: LazyLock<Mutex<HashMap<Key, Hook>>> = LazyLock::new(Default::default);

    /// Removes its hook if no removal ran it.
    pub struct HookGuard(Key);

    impl Drop for HookGuard {
        fn drop(&mut self) {
            HOOKS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&self.0);
        }
    }

    /// Run `hook` once when a removal of the file at `path` reaches `step`.
    pub fn at(path: &Path, step: Step, hook: impl FnOnce() + Send + 'static) -> HookGuard {
        let key = (path.to_path_buf(), step);
        HOOKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.clone(), Box::new(hook));
        HookGuard(key)
    }

    pub(super) fn run(path: &Path, step: Step) {
        let hook = HOOKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&(path.to_path_buf(), step));
        if let Some(hook) = hook {
            hook();
        }
    }
}

/// A test's step inside a compare-and-swap text write
/// ([`Workspace::write_text_if_unchanged`]), after the write's every look at
/// the file and before the rename that publishes it, so the test can put a
/// file at the path in between.
///
/// Compiled for this crate's tests and for downstream test builds that
/// enable `test-hooks`. A hook is keyed by the file's path under the
/// workspace's root ([`Workspace::root`]), runs once, in the next such write
/// of that file, and the guard [`before_publish`] returns removes a hook no
/// write ran.
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub mod cas_write_hooks {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex, PoisonError};

    type Hook = Box<dyn FnOnce() + Send>;
    static HOOKS: LazyLock<Mutex<HashMap<PathBuf, Hook>>> = LazyLock::new(Default::default);

    /// Removes its hook if no write ran it.
    pub struct HookGuard(PathBuf);

    impl Drop for HookGuard {
        fn drop(&mut self) {
            HOOKS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&self.0);
        }
    }

    /// Run `hook` once in the next compare-and-swap write of the file at
    /// `path`, just before its rename.
    pub fn before_publish(path: &Path, hook: impl FnOnce() + Send + 'static) -> HookGuard {
        HOOKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(path.to_path_buf(), Box::new(hook));
        HookGuard(path.to_path_buf())
    }

    pub(crate) fn run(path: &Path) {
        let hook = HOOKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(path);
        if let Some(hook) = hook {
            hook();
        }
    }
}

/// One-shot faults at the pending-write journal's persistence boundary.
///
/// Compiled for this crate's tests and for downstream test builds that
/// enable `test-hooks`, like the startup-recovery pause. A fault is keyed
/// by the workspace's graph directory, the workspace-relative path and the
/// journal operation, so tests over separate workspaces do not interfere.
/// The next journal write for that key fails with the armed error kind
/// before the journal is persisted, the shape a refused or vanished journal
/// directory gives; the guard `fail_next` returns removes a fault no write
/// consumed.
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub mod journal_test_hooks {
    use super::{ChanError, PendingOp, Result, Workspace};
    use std::collections::HashMap;
    use std::io::ErrorKind;
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex};

    #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
    pub enum Operation {
        Index,
        Forget,
    }

    type Key = (PathBuf, String, Operation);
    static FAULTS: LazyLock<Mutex<HashMap<Key, ErrorKind>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));

    pub struct FaultGuard(Key);

    impl Drop for FaultGuard {
        fn drop(&mut self) {
            FAULTS.lock().unwrap().remove(&self.0);
        }
    }

    pub fn fail_next(
        workspace: &Workspace,
        rel: &str,
        operation: Operation,
        kind: ErrorKind,
    ) -> FaultGuard {
        let key = (workspace.paths.graph_dir.clone(), rel.to_owned(), operation);
        assert!(FAULTS.lock().unwrap().insert(key.clone(), kind).is_none());
        FaultGuard(key)
    }

    pub(super) fn before_record(graph_dir: &Path, rel: &str, op: PendingOp) -> Result<()> {
        let operation = match op {
            PendingOp::Index => Operation::Index,
            PendingOp::Forget => Operation::Forget,
        };
        let fault =
            FAULTS
                .lock()
                .unwrap()
                .remove(&(graph_dir.to_path_buf(), rel.to_owned(), operation));
        match fault {
            Some(kind) => Err(ChanError::from(std::io::Error::new(
                kind,
                "injected journal write failure",
            ))),
            None => Ok(()),
        }
    }
}

#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub mod subtree_test_hooks {
    use super::{ChanError, Result, Workspace};
    use std::collections::HashSet;
    use std::path::PathBuf;
    use std::sync::{LazyLock, Mutex};

    static LISTING_FAILURES: LazyLock<Mutex<HashSet<PathBuf>>> =
        LazyLock::new(|| Mutex::new(HashSet::new()));

    pub struct ListingFault(PathBuf);

    impl Drop for ListingFault {
        fn drop(&mut self) {
            LISTING_FAILURES.lock().unwrap().remove(&self.0);
        }
    }

    pub fn fail_next_listing(workspace: &Workspace) -> ListingFault {
        let path = workspace.paths.graph_dir.clone();
        assert!(LISTING_FAILURES.lock().unwrap().insert(path.clone()));
        ListingFault(path)
    }

    pub(super) fn before_listing(workspace: &Workspace) -> Result<()> {
        if LISTING_FAILURES
            .lock()
            .unwrap()
            .remove(&workspace.paths.graph_dir)
        {
            return Err(ChanError::from(std::io::Error::other(
                "injected subtree listing failure",
            )));
        }
        Ok(())
    }
}

/// Lowered bounds on the full rebuild's listing and on the scoped
/// whole-tree walk, so a test can cross either with a few files instead of
/// half a million, and counts of the walks of a workspace's files built and
/// of the reads a [`super::ListedFiles`] makes.
///
/// Compiled for this crate's tests and for downstream test builds that
/// enable `test-hooks`. A bound or a count is keyed by the workspace's
/// graph directory, or a walk by the directory it starts from, so tests
/// over separate workspaces do not interfere. A bound holds until the guard
/// `lower` or `lower_tree_walk` returns is dropped.
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub mod listing_limit_test_hooks {
    use super::Workspace;
    use std::collections::{BTreeMap, HashMap};
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex};

    type Limits = LazyLock<Mutex<HashMap<PathBuf, usize>>>;

    static REBUILD_LIMITS: Limits = LazyLock::new(|| Mutex::new(HashMap::new()));
    static TREE_WALK_LIMITS: Limits = LazyLock::new(|| Mutex::new(HashMap::new()));

    pub struct LimitGuard(&'static Limits, PathBuf);

    impl Drop for LimitGuard {
        fn drop(&mut self) {
            self.0.lock().unwrap().remove(&self.1);
        }
    }

    pub fn lower(workspace: &Workspace, limit: usize) -> LimitGuard {
        lower_in(&REBUILD_LIMITS, workspace, limit)
    }

    /// Lower the bound of [`Workspace::list_tree_filtered_unified`], the
    /// walk the graph and the search catalog read, and not the rebuild's.
    pub fn lower_tree_walk(workspace: &Workspace, limit: usize) -> LimitGuard {
        lower_in(&TREE_WALK_LIMITS, workspace, limit)
    }

    fn lower_in(limits: &'static Limits, workspace: &Workspace, limit: usize) -> LimitGuard {
        let key = workspace.paths.graph_dir.clone();
        assert!(limits.lock().unwrap().insert(key.clone(), limit).is_none());
        LimitGuard(limits, key)
    }

    pub(super) fn rebuild_listing_limit(workspace: &Workspace) -> usize {
        limit_in(&REBUILD_LIMITS, workspace)
    }

    pub(super) fn tree_walk_limit(workspace: &Workspace) -> usize {
        limit_in(&TREE_WALK_LIMITS, workspace)
    }

    static WALKS_BUILT: LazyLock<Mutex<HashMap<PathBuf, usize>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));

    /// How many recursive walks of `workspace`'s files this crate has built,
    /// per directory each starts from, spelled relative to the root (`""`
    /// for the root itself). Each is counted where its walker is built,
    /// whether or not it is then iterated: the listings and the index's
    /// walks (`fs_ops`' scoped, filtered and unfiltered walkers, whole-tree
    /// and subtree), the file browser's spine walk and the report's scan.
    /// The trash's fsync pass and the index directory's wipe walk other
    /// trees and are not counted.
    pub fn walks_built(workspace: &Workspace) -> BTreeMap<String, usize> {
        let root = workspace.root();
        WALKS_BUILT
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(start, count)| {
                let rel = start.strip_prefix(root).ok()?;
                Some((crate::fs_ops::rel_path_text(rel), *count))
            })
            .collect()
    }

    pub(crate) fn record_walk_built(start: &Path) {
        *WALKS_BUILT
            .lock()
            .unwrap()
            .entry(start.to_path_buf())
            .or_default() += 1;
    }

    type PathReads = HashMap<PathBuf, BTreeMap<String, usize>>;

    static LISTED_FILE_READS: LazyLock<Mutex<PathReads>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));

    /// How many times a [`super::ListedFiles`] of `workspace` has read each
    /// path from the disk, a path it was asked about or a directory above
    /// one, each counted as its lstat is made.
    pub fn listed_file_reads(workspace: &Workspace) -> BTreeMap<String, usize> {
        LISTED_FILE_READS
            .lock()
            .unwrap()
            .get(&workspace.paths.graph_dir)
            .cloned()
            .unwrap_or_default()
    }

    pub(super) fn record_listed_file_read(key: &Path, rel: &str) {
        record_path_read(&LISTED_FILE_READS, key, rel);
    }

    static LISTED_FILE_LISTINGS: LazyLock<Mutex<PathReads>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));

    /// How many times a [`super::ListedFiles`] of `workspace` has listed each
    /// directory, `""` for the root, each counted as its listing is read.
    pub fn listed_file_listings(workspace: &Workspace) -> BTreeMap<String, usize> {
        LISTED_FILE_LISTINGS
            .lock()
            .unwrap()
            .get(&workspace.paths.graph_dir)
            .cloned()
            .unwrap_or_default()
    }

    pub(super) fn record_listed_file_listing(key: &Path, dir: &str) {
        record_path_read(&LISTED_FILE_LISTINGS, key, dir);
    }

    fn record_path_read(reads: &Mutex<PathReads>, key: &Path, rel: &str) {
        *reads
            .lock()
            .unwrap()
            .entry(key.to_path_buf())
            .or_default()
            .entry(rel.to_owned())
            .or_default() += 1;
    }

    fn limit_in(limits: &Limits, workspace: &Workspace) -> usize {
        limits
            .lock()
            .unwrap()
            .get(&workspace.paths.graph_dir)
            .copied()
            .unwrap_or(crate::fs_ops::LIST_TREE_LIMIT)
    }
}

#[cfg(any(test, feature = "test-hooks"))]
struct OpenRecoveryPause {
    reached: std::sync::mpsc::SyncSender<()>,
    release: std::sync::mpsc::Receiver<()>,
}

#[cfg(any(test, feature = "test-hooks"))]
static OPEN_RECOVERY_PAUSES: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, OpenRecoveryPause>>,
> = std::sync::OnceLock::new();

/// Arm a one-shot barrier before the startup worker claims recovery.
///
/// Compiled for this crate's own tests and for downstream test builds that
/// enable `test-hooks`: chan-server's unit tests link chan-workspace as a
/// normal dependency, so `cfg(test)` alone would not reach them. Pauses are
/// keyed by canonical workspace root, and a second outstanding armer for the
/// same root panics instead of silently replacing the first. The worker also
/// leaves the barrier when stopped, so teardown does not depend on releasing
/// it.
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub fn arm_open_recovery_pause_for_test(
    root: std::path::PathBuf,
) -> (
    std::sync::mpsc::Receiver<()>,
    std::sync::mpsc::SyncSender<()>,
) {
    let (reached_tx, reached_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    let pauses = OPEN_RECOVERY_PAUSES.get_or_init(Default::default);
    let mut pauses = pauses.lock().unwrap();
    match pauses.entry(root) {
        std::collections::hash_map::Entry::Occupied(entry) => {
            let root = entry.key().display().to_string();
            drop(pauses);
            panic!("open recovery pause already armed for {root}");
        }
        std::collections::hash_map::Entry::Vacant(entry) => {
            entry.insert(OpenRecoveryPause {
                reached: reached_tx,
                release: release_rx,
            });
        }
    }
    (reached_rx, release_tx)
}

#[cfg(any(test, feature = "test-hooks"))]
fn open_recovery_pause_for_test(workspace: &Workspace, stop: &AtomicBool) {
    let Some(pauses) = OPEN_RECOVERY_PAUSES.get() else {
        return;
    };
    let pause = pauses.lock().unwrap().remove(workspace.root());
    let Some(pause) = pause else {
        return;
    };
    let _ = pause.reached.send(());
    while !stop.load(Ordering::Acquire) {
        match pause
            .release
            .recv_timeout(std::time::Duration::from_millis(2))
        {
            Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

#[cfg(test)]
struct IndexCommitPause {
    reached: std::sync::mpsc::SyncSender<()>,
    release: std::sync::mpsc::Receiver<()>,
}

#[cfg(test)]
static INDEX_COMMIT_PAUSES: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, IndexCommitPause>>,
> = std::sync::OnceLock::new();

/// How long a barrier waits for its release before giving up on it.
#[cfg(test)]
const INDEX_COMMIT_PAUSE_BUDGET: std::time::Duration = std::time::Duration::from_secs(60);

/// Arm a one-shot barrier inside `index_file_inner`, between its graph
/// commit and its search-index commit.
///
/// Every caller is one of this crate's own unit tests, so `cfg(test)` is the
/// whole gate and the armer needs no wider visibility. Pauses are keyed by
/// canonical workspace root, and a second outstanding armer for the same root
/// panics instead of silently replacing the first. The caller reads the
/// returned receiver to learn that the mutation has reached the barrier, at
/// which point its journal entry is on disk and the graph carries the new
/// row while the index still carries the old chunks. The barrier waits at most
/// `INDEX_COMMIT_PAUSE_BUDGET` for its release and then proceeds, so a caller
/// that never releases it fails on its own assertions rather than hanging.
#[cfg(test)]
pub(crate) fn arm_index_commit_pause_for_test(
    root: std::path::PathBuf,
) -> (
    std::sync::mpsc::Receiver<()>,
    std::sync::mpsc::SyncSender<()>,
) {
    let (reached_tx, reached_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    let pauses = INDEX_COMMIT_PAUSES.get_or_init(Default::default);
    let mut pauses = pauses.lock().unwrap();
    match pauses.entry(root) {
        std::collections::hash_map::Entry::Occupied(entry) => {
            let root = entry.key().display().to_string();
            drop(pauses);
            panic!("index commit pause already armed for {root}");
        }
        std::collections::hash_map::Entry::Vacant(entry) => {
            entry.insert(IndexCommitPause {
                reached: reached_tx,
                release: release_rx,
            });
        }
    }
    (reached_rx, release_tx)
}

#[cfg(test)]
fn index_commit_pause_for_test(workspace: &Workspace) {
    let Some(pauses) = INDEX_COMMIT_PAUSES.get() else {
        return;
    };
    let pause = pauses.lock().unwrap().remove(workspace.root());
    let Some(pause) = pause else {
        return;
    };
    let _ = pause.reached.send(());
    let _ = pause.release.recv_timeout(INDEX_COMMIT_PAUSE_BUDGET);
}

/// One armed barrier in front of a workspace's index teardown.
#[cfg(test)]
struct IndexTeardownPause {
    reached: std::sync::mpsc::SyncSender<()>,
    release: std::sync::mpsc::Receiver<()>,
    /// Nothing is sent on it: its drop, when the tearing-down thread exits,
    /// is what tells the test the whole workspace is gone.
    exited: std::sync::mpsc::SyncSender<()>,
}

#[cfg(test)]
static INDEX_TEARDOWN_PAUSES: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, IndexTeardownPause>>,
> = std::sync::OnceLock::new();

/// How long a teardown waits at its barrier for a release before going on.
#[cfg(test)]
const INDEX_TEARDOWN_PAUSE_BUDGET: std::time::Duration = std::time::Duration::from_secs(60);

#[cfg(test)]
thread_local! {
    static INDEX_TEARDOWN_EXIT: std::cell::RefCell<Option<std::sync::mpsc::SyncSender<()>>> =
        const { std::cell::RefCell::new(None) };
}

/// A field of `Workspace` declared immediately before `index`, so its drop is
/// the last step of a workspace's teardown before the index goes.
///
/// A barrier armed for the workspace's root holds the teardown there: the last
/// handle is gone, the index and everything declared after it still exist.
/// The wait ends when the test releases the barrier, when the test's end of it
/// is dropped (a failed assertion unwinding), or after
/// `INDEX_TEARDOWN_PAUSE_BUDGET`, so no outcome of a test leaves the thread
/// here. This runs inside a drop, possibly while unwinding, so it never
/// panics.
#[cfg(test)]
struct IndexTeardownGate(std::path::PathBuf);

#[cfg(test)]
impl Drop for IndexTeardownGate {
    fn drop(&mut self) {
        let Some(pauses) = INDEX_TEARDOWN_PAUSES.get() else {
            return;
        };
        let pause = pauses
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.0);
        let Some(pause) = pause else {
            return;
        };
        let _ = pause.reached.send(());
        let _ = pause.release.recv_timeout(INDEX_TEARDOWN_PAUSE_BUDGET);
        let _ = INDEX_TEARDOWN_EXIT.try_with(|exit| *exit.borrow_mut() = Some(pause.exited));
    }
}

struct RecoveryExecutionGuard<'a> {
    workspace: &'a Workspace,
    pass: Option<RecoveryPass>,
}

impl RecoveryExecutionGuard<'_> {
    fn complete(mut self) -> Result<()> {
        if let Some(pass) = self.pass {
            self.workspace
                .finish_recovery(pass, RecoveryOutcome::Complete)?;
            self.pass = None;
        }
        Ok(())
    }
}

impl Drop for RecoveryExecutionGuard<'_> {
    fn drop(&mut self) {
        if let Some(pass) = self.pass.take() {
            if let Err(error) = self.workspace.finish_recovery(pass, RecoveryOutcome::Retry) {
                tracing::warn!(?error, "failed to requeue interrupted recovery pass");
            }
        }
    }
}

/// Draft faults stay local to draft operations, leaving the user root usable.
enum WorkspaceDraftStore {
    Ready(crate::DraftStore),
    Refused(String),
}

/// One open workspace. Holds the writer lock for as long as it lives,
/// so two processes can't both write the same workspace's index/graph.
/// Cheap reads are unlocked; writes go through the locked handle.
pub struct Workspace {
    entry: KnownWorkspace,
    /// Capability-rooted filesystem core: the cap-std root handle, the
    /// canonical root and its unix identity, and the transfer ceiling.
    /// Every user-path filesystem primitive routes through it.
    fs: RootedFs,
    /// Lifecycle store for drafts under this workspace's metadata key.
    /// Neither its content nor its trash belongs to the workspace root.
    draft_store: WorkspaceDraftStore,
    /// Opened lazily once the first draft has materialized `Drafts/`.
    draft_files: std::sync::OnceLock<crate::DraftFiles>,
    /// Per-draft permits ordered with discard and promotion.
    draft_operations: crate::draft_files::DraftOperations,
    paths: WorkspacePaths,
    /// Keeps live Workspace count bounded under descriptor pressure.
    /// This leaves room for editor reads, writes, PTYs, and watchers
    /// even when tests or callers try to open many workspaces at once.
    _fd_permit: crate::fd_budget::WorkspacePermit,
    #[cfg(test)]
    _index_teardown_gate: IndexTeardownGate,
    /// Opened from sidecar metadata during startup readiness probing.
    /// `OnceLock` so a sidecar that failed to open during that probe is
    /// retried on first use.
    index: std::sync::OnceLock<Index>,
    index_options: crate::index::IndexOpenOptions,
    graph: std::sync::OnceLock<GraphView>,
    /// The store of the editor's recovery records in the sidecar directory,
    /// opened on first use.
    editor_sessions: std::sync::OnceLock<crate::SidecarStore>,
    /// Cumulative rename log accumulated since the last `reindex`.
    /// Maps any path the workspace has ever known a file by to its
    /// current on-disk location, transitively closed: after `a -> b`
    /// is appended and then `b -> c`, the log holds both `a -> c`
    /// and `b -> c` so a lookup against either intermediate name
    /// resolves to the same current path.
    ///
    /// Used by `rename_with_link_rewrite` to translate graph src
    /// columns (frozen at last reindex) to the source's current
    /// location, so a file moved in a prior rename still gets its
    /// outgoing links rewritten in subsequent renames. Cleared by
    /// `reindex` (which rebuilds the graph against the live tree,
    /// making every translation a no-op).
    rename_log: std::sync::Mutex<std::collections::HashMap<String, String>>,
    /// Pending per-file write journal. See `PENDING_WRITES_FILE`.
    /// Mutated under `write_serial` so the on-disk JSON always
    /// agrees with the in-memory map: every add-or-remove + persist
    /// pair runs while no other index_file/forget_file can interleave.
    pending_writes: std::sync::Mutex<std::collections::HashMap<String, PendingOp>>,
    /// Single derived-state mutation boundary. Per-file index/forget,
    /// replay, reconcile as a unit, full rebuild, and warm report
    /// watcher updates all take this lock. Report scope refreshes take it
    /// too, including those reached from queries; file I/O alone does not.
    /// The recovery coordinator is a separate short-lived mutex.
    write_serial: Arc<std::sync::Mutex<()>>,
    /// Serializes dashboard snapshots and read-modify-write publication.
    /// This stays separate from `write_serial`: dashboard changes are small
    /// config operations and must not wait behind an index or report walk.
    dashboard_serial: std::sync::Mutex<()>,
    /// Short-lived recovery coordinator state. This mutex is never held
    /// across replay, reconcile, or rebuild work; the derived-state
    /// mutation boundary remains a separate lock.
    recovery: std::sync::Mutex<RecoveryStatus>,
    /// Persisted-report refresh obligation, owed at open when a report file
    /// is present and again by a watcher loss on a warm report (the report
    /// fan-out shares it). Claimants inspect and update it outside the
    /// recovery-coordinator critical section.
    persisted_report_refresh: Arc<std::sync::Mutex<PersistedReportRefresh>>,
    /// One owned startup worker. It executes the metadata-derived recovery
    /// plan off the open caller and joins on ordinary workspace teardown.
    recovery_worker: RecoveryWorker,
    #[cfg(test)]
    recovery_observation: std::sync::Mutex<RecoveryObservation>,
    /// Installed by whatever process claims this workspace's recovery passes,
    /// and woken every time one is parked. The startup worker covers only the
    /// plan derived at open, so without a driver a pass requested later has no
    /// claimant at all.
    recovery_driver: std::sync::RwLock<Option<Arc<dyn RecoveryDriver>>>,
    /// Lazily-initialized SLOC / language / COCOMO report. First
    /// touch (`report()` / `boot()`) does a full scan; further access
    /// reads the cached state, and the watcher fanout keeps it current
    /// incrementally. Kept behind `OnceLock` so workspaces that never
    /// query the report skip the scan entirely. Wrapped in `Arc` so the
    /// watcher's `ReportFanOut` shares the same cell: `watch()` attaches
    /// the fan-out without warming the report, and a later scan fills
    /// this cell for both the query path and the fan-out at once.
    report: Arc<std::sync::OnceLock<Arc<ReportState>>>,
    /// Global directory-name baseline captured from the parent `Library`.
    /// The generated scope unions this with the per-workspace additions;
    /// raw editor listings deliberately bypass both so blocked paths remain
    /// available for explicit open-on-demand operations.
    walk_filter: Arc<fs_ops::WalkFilter>,
    /// Immutable generated scope sampled by every derived-state consumer.
    /// Replacements swap one Arc under a short lock; in-flight work keeps its
    /// generation while newer recovery remains pending.
    scope_policy: Arc<std::sync::RwLock<Arc<fs_ops::IndexScopePolicy>>>,
    /// Admission to this root's sidecars, in this process and across
    /// processes. Declared last because fields drop in declaration order: it
    /// is released only after the index writer, the graph and the recovery
    /// worker are gone, so no opener is admitted beside them.
    _lock: WorkspaceLock,
}

fn run_open_recovery(workspace: std::sync::Weak<Workspace>, plan: RecoveryPlan, stop: &AtomicBool) {
    let Some(workspace) = workspace.upgrade() else {
        return;
    };
    #[cfg(test)]
    let _exit = RecoveryWorkerExit(&workspace);
    #[cfg(test)]
    workspace.observe_recovery("worker preclaim".to_string());
    #[cfg(any(test, feature = "test-hooks"))]
    open_recovery_pause_for_test(&workspace, stop);
    #[cfg(any(test, feature = "test-hooks"))]
    crate::paths::root_stall::stall_point(workspace.root());
    tracing::debug!(
        generation = plan.generation.get(),
        action = ?plan.action,
        replay_pending_writes = plan.replay_pending_writes,
        refresh_report = workspace.persisted_report_refresh_is_owed(),
        "workspace startup recovery worker started",
    );

    if plan.replay_pending_writes
        && plan.action != Some(RecoveryAction::Replay)
        && !stop.load(Ordering::Acquire)
    {
        if let Err(error) = workspace.replay_pending_writes() {
            #[cfg(test)]
            workspace.observe_recovery_result(format!("preclaim replay error: {error:?}"), true);
            tracing::warn!(
                workspace = %workspace.root().display(),
                ?error,
                "startup pending-write replay failed; the plan's pass stays pending for the recovery driver",
            );
            return;
        }
    }

    while !stop.load(Ordering::Acquire) {
        #[cfg(test)]
        workspace.observe_recovery("before claim".to_string());
        let Some(pass) = workspace.begin_recovery() else {
            break;
        };
        #[cfg(test)]
        workspace.observe_recovery(format!("claimed {pass:?}"));
        let mut result = match pass.action {
            RecoveryAction::Replay => workspace.replay_pending_writes().map(|_| ()),
            RecoveryAction::Reconcile => workspace.reconcile().map(|_| ()),
            RecoveryAction::FullRebuild => workspace.reindex(Some(stop)).map(|_| ()),
        };
        #[cfg(test)]
        workspace.observe_recovery_result(format!("action {pass:?}: {result:?}"), result.is_err());
        if result.is_ok() && !stop.load(Ordering::Acquire) {
            result = workspace.refresh_persisted_report_if_owed();
            #[cfg(test)]
            workspace.observe_recovery_result(
                format!("report refresh {pass:?}: {result:?}"),
                result.is_err(),
            );
        }
        let outcome = if result.is_ok() {
            RecoveryOutcome::Complete
        } else {
            RecoveryOutcome::Retry
        };
        let finished = workspace.finish_recovery(pass, outcome);
        #[cfg(test)]
        workspace.observe_recovery_result(
            format!("finish {pass:?} {outcome:?}: {finished:?}"),
            finished.is_err(),
        );
        if let Err(error) = finished {
            tracing::warn!(
                workspace = %workspace.root().display(),
                ?error,
                "startup recovery coordinator completion failed",
            );
            return;
        }
        if let Err(error) = result {
            // The pass was requeued by the `finish_recovery` above, which
            // announced it to the driver. Bailing here hands the retry over
            // rather than stranding it: this worker is the wrong place to
            // retry, since it exists only for the plan derived at open.
            tracing::warn!(
                workspace = %workspace.root().display(),
                generation = pass.generation.get(),
                action = ?pass.action,
                ?error,
                "startup recovery pass failed; handed the requeued pass to the recovery driver",
            );
            return;
        }
    }
}

/// Refresh repository-ignore policy before the report and user callbacks see
/// the `.gitignore` event that invalidated the current generation.
struct ScopePolicyFanOut {
    workspace: std::sync::Weak<Workspace>,
    downstream: Arc<dyn WatchCallback>,
}

impl WatchCallback for ScopePolicyFanOut {
    fn on_event(&self, event: WatchEvent) {
        if event.kind != WatchKind::ProviderError
            && [event.path.as_deref(), event.to.as_deref()]
                .into_iter()
                .flatten()
                .any(is_repository_policy_path)
        {
            if let Some(workspace) = self.workspace.upgrade() {
                if let Err(error) = workspace.refresh_repository_scope() {
                    tracing::warn!(?error, "failed to refresh repository ignore policy");
                }
            }
        }
        self.downstream.on_event(event);
    }
}

fn is_repository_policy_path(rel: &str) -> bool {
    Path::new(rel)
        .file_name()
        .is_some_and(|name| name == ".gitignore")
}

impl std::fmt::Debug for Workspace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Workspace")
            .field("root", &self.entry.root_path)
            .field("metadata_key", &self.entry.metadata_key)
            .finish()
    }
}

impl Workspace {
    pub(crate) fn open(
        entry: KnownWorkspace,
        walk_filter: Arc<fs_ops::WalkFilter>,
        transfer_max_bytes: u64,
        chan_home: &Path,
        index_options: crate::index::IndexOpenOptions,
    ) -> Result<(Arc<Self>, RecoveryPlan)> {
        let fd_permit = crate::fd_budget::acquire_workspace_permit()?;
        let fs = RootedFs::open(entry.root_path.clone(), transfer_max_bytes)?;
        if entry.metadata_key.is_empty() {
            return Err(ChanError::Io(format!(
                "registry entry for {:?} has empty metadata key; open the workspace via Library::open_workspace",
                entry.root_path,
            )));
        }
        let paths = ensure_workspace_metadata_dirs_in(chan_home, &entry.metadata_key)
            .map_err(|e| ChanError::io_with_context(e, "ensure workspace metadata dirs"))?;
        let lock = WorkspaceLock::acquire(&paths.lock, &fs.canonical_root())?;
        // Rescue draft discards an older release nested under a
        // `drafts/` bucket before the sweep below reads that bucket as
        // one meta-less junk entry and reclaims it wholesale. Must run
        // before the first sweep of this open.
        let _ = trash::hoist_nested_entries(&paths.trash, "drafts");
        // Lazy GC: reclaim expired trash entries on every open. The
        // sweep is cheap enough not to need its own thread.
        // Errors are swallowed: a corrupt trash dir must never block
        // a legitimate workspace open.
        let _ = trash::sweep_expired(&paths.trash, TRASH_RETENTION_SECS);
        let draft_store = match crate::DraftStore::open_workspace(&paths.root) {
            Ok(store) => WorkspaceDraftStore::Ready(store),
            Err(error) => {
                tracing::warn!(
                    root = %paths.root.display(),
                    %error,
                    "workspace draft store unavailable"
                );
                WorkspaceDraftStore::Refused(error.to_string())
            }
        };
        // A stale `rebuild.inprogress` marker means the previous
        // reindex did not finish atomically. Promote it to a
        // pending full-rebuild plan. The plan runs on the owned recovery
        // worker after open returns.
        let needs_rebuild = paths.graph_dir.join(REBUILD_MARKER).exists();
        if needs_rebuild {
            tracing::warn!(
                workspace = %entry.root_path.display(),
                "rebuild.inprogress marker found at open; full reindex required",
            );
        }
        // Rehydrate the rename log from disk. A previous process
        // session's renames must remain visible to the link-rewrite
        // path; without this, a chain spanning a crash silently
        // breaks. Best-effort: a missing or malformed file falls
        // back to an empty map (the next reindex would rebuild the
        // graph either way).
        let rename_log = load_rename_log(&paths.graph_dir);
        // Rehydrate the pending-writes journal: any entries still
        // present mean a previous index_file / forget_file crashed
        // between the graph and index commits. The startup plan replays
        // these entries off the open caller. Best-effort against malformed
        // JSON, same rationale as the rename log.
        let pending_writes = load_pending_writes(&paths.graph_dir);
        let needs_replay_writes = !pending_writes.is_empty();
        if needs_replay_writes {
            tracing::warn!(
                workspace = %entry.root_path.display(),
                count = pending_writes.len(),
                "pending_writes journal non-empty at open; replay required",
            );
        }
        // Probe persisted graph and search metadata only. No workspace path is
        // visited. A populated pair needs an offline-change reconcile, an empty
        // pair stays on the existing cold-boot path, and unreadable or
        // graph-populated/search-empty state requests a rebuild.
        let (graph, graph_populated) = match GraphView::open(&paths.graph_db) {
            Ok(graph) => match graph.files() {
                Ok(files) => (Some(graph), Some(!files.is_empty())),
                Err(error) => {
                    tracing::warn!(
                        workspace = %entry.root_path.display(),
                        ?error,
                        "graph readiness probe failed; full rebuild required",
                    );
                    (Some(graph), None)
                }
            },
            Err(error) => {
                tracing::warn!(
                    workspace = %entry.root_path.display(),
                    ?error,
                    "graph open failed during readiness probe; full rebuild required",
                );
                (None, None)
            }
        };
        let index_config = crate::index::config::load(&paths.index)
            .map_err(|error| ChanError::Search(error.to_string()))?;
        let (index, index_populated) =
            match Index::open_with_options(&entry.root_path, &paths.index, index_options.clone()) {
                Ok(index) => {
                    let populated = index.stats().indexed_docs > 0;
                    (Some(index), Some(populated))
                }
                Err(error) => {
                    tracing::warn!(
                        workspace = %entry.root_path.display(),
                        ?error,
                        "search readiness probe failed; full rebuild required",
                    );
                    (None, None)
                }
            };
        let state_readiness = match (graph_populated, index_populated) {
            (Some(false), Some(false)) => PersistedStateReadiness::Cold,
            (Some(true), Some(false)) | (None, _) | (_, None) => {
                PersistedStateReadiness::Inconsistent
            }
            (Some(_), Some(true)) => PersistedStateReadiness::Populated,
        };
        let refresh_report = paths.report.is_file();
        let (recovery, recovery_plan) = RecoveryPlan::derive(
            needs_rebuild,
            needs_replay_writes,
            state_readiness,
            refresh_report,
        );
        let mut configured = walk_filter.excluded_dir_names.clone();
        configured.extend(index_config.excluded_dirs);
        let scope_policy = Arc::new(fs_ops::IndexScopePolicy::new(
            entry.root_path.clone(),
            recovery.generation,
            fs_ops::WalkFilter::new(configured),
        )?);
        if let Some(index) = &index {
            index.set_scope_policy(Arc::clone(&scope_policy));
        }
        let index_cell = {
            let cell = std::sync::OnceLock::new();
            if let Some(index) = index {
                let _ = cell.set(index);
            }
            cell
        };
        let graph_cell = {
            let cell = std::sync::OnceLock::new();
            if let Some(graph) = graph {
                let _ = cell.set(graph);
            }
            cell
        };
        #[cfg(test)]
        let index_teardown_gate = IndexTeardownGate(fs.root().to_path_buf());
        let workspace = Arc::new(Self {
            entry,
            fs,
            draft_store,
            draft_files: std::sync::OnceLock::new(),
            draft_operations: crate::draft_files::DraftOperations::default(),
            paths,
            _fd_permit: fd_permit,
            #[cfg(test)]
            _index_teardown_gate: index_teardown_gate,
            index: index_cell,
            index_options,
            graph: graph_cell,
            editor_sessions: std::sync::OnceLock::new(),
            rename_log: std::sync::Mutex::new(rename_log),
            pending_writes: std::sync::Mutex::new(pending_writes),
            write_serial: Arc::new(std::sync::Mutex::new(())),
            dashboard_serial: std::sync::Mutex::new(()),
            recovery: std::sync::Mutex::new(recovery),
            persisted_report_refresh: Arc::new(std::sync::Mutex::new(if refresh_report {
                PersistedReportRefresh::Owed
            } else {
                PersistedReportRefresh::Settled
            })),
            recovery_worker: RecoveryWorker::new(),
            #[cfg(test)]
            recovery_observation: std::sync::Mutex::new(RecoveryObservation::new(format!(
                "plan needs_rebuild={needs_rebuild} replay_pending_writes={needs_replay_writes} readiness={state_readiness:?} refresh_report={refresh_report} action={:?}",
                recovery_plan.action
            ))),
            recovery_driver: std::sync::RwLock::new(None),
            report: Arc::new(std::sync::OnceLock::new()),
            walk_filter,
            scope_policy: Arc::new(std::sync::RwLock::new(scope_policy)),
            _lock: lock,
        });

        Ok((workspace, recovery_plan))
    }

    pub(crate) fn start_open_recovery(self: &Arc<Self>, plan: RecoveryPlan) -> Result<()> {
        self.recovery_worker.start(Arc::downgrade(self), plan)
    }

    #[cfg(test)]
    fn observe_recovery(&self, event: String) {
        self.recovery_observation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .record(event);
    }

    #[cfg(test)]
    fn observe_recovery_result(&self, result: String, failed: bool) {
        let mut observation = self
            .recovery_observation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if failed {
            observation.last_error = Some(result.clone());
        }
        observation.last_result = Some(result.clone());
        observation.record(result);
    }

    #[cfg(test)]
    pub(crate) fn recovery_observation_for_test(&self) -> RecoveryObservation {
        self.recovery_observation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[cfg(test)]
    pub(crate) fn recovery_worker_running_for_test(&self) -> bool {
        self.recovery_worker.is_running()
    }

    /// Cancel and synchronously join the owned startup recovery worker.
    ///
    /// Hosts call this before dropping their last workspace handle so a
    /// crash-recovery full rebuild cannot retain the workspace flock across
    /// close and block an immediate reopen.
    pub fn stop_open_recovery(&self) {
        self.recovery_worker.stop_and_join();
    }

    /// Rescan the report when a refresh is owed: by the open-time recovery
    /// plan over a persisted report, or by a watcher loss on a warm one.
    ///
    /// Recovery claimants call this after their pass action succeeds and before
    /// they finish the pass. A settled obligation is a no-op, a failed or
    /// unwound refresh remains owed, and a concurrent caller receives an error.
    /// That error is the same `ChanError::Io` a failed rescan returns, so a
    /// caller cannot tell the two apart. Callers that refresh only between
    /// claiming a pass through [`Workspace::begin_recovery`] and finishing it
    /// never meet that error from one another, because `begin_recovery` hands
    /// out one active pass at a time.
    pub fn refresh_persisted_report_if_owed(&self) -> Result<()> {
        {
            let mut refresh = self.persisted_report_refresh.lock().unwrap();
            match *refresh {
                PersistedReportRefresh::Settled => return Ok(()),
                PersistedReportRefresh::Owed => *refresh = PersistedReportRefresh::Refreshing,
                PersistedReportRefresh::Refreshing
                | PersistedReportRefresh::RefreshingOwedAgain => {
                    return Err(ChanError::Io(
                        "persisted report refresh is already running".to_string(),
                    ));
                }
            }
        }
        let mut refresh_guard = PersistedReportRefreshGuard {
            state: &self.persisted_report_refresh,
            settled: false,
        };

        #[cfg(test)]
        let result = report_refresh_probe(self).and_then(|()| self.rescan_persisted_report());
        #[cfg(not(test))]
        let result = self.rescan_persisted_report();
        refresh_guard.settled = result.is_ok();
        result
    }

    fn persisted_report_refresh_is_owed(&self) -> bool {
        *self.persisted_report_refresh.lock().unwrap() != PersistedReportRefresh::Settled
    }

    #[cfg(test)]
    pub(crate) fn join_open_recovery(&self) {
        self.recovery_worker.join();
    }

    /// Latest recovery or policy generation known to this workspace.
    pub fn generation(&self) -> WorkspaceGeneration {
        self.recovery.lock().unwrap().generation
    }

    /// Snapshot the recovery coordinator without waiting for recovery work.
    pub fn recovery_status(&self) -> RecoveryStatus {
        *self.recovery.lock().unwrap()
    }

    /// Consumer-facing readiness without exposing the coordinator lock.
    pub fn readiness(&self) -> WorkspaceReadiness {
        self.recovery_status().into()
    }

    /// Install the process that claims this workspace's recovery passes.
    ///
    /// Replaces any previous driver. A pass that is already pending is
    /// announced to the new driver immediately, so one parked before the
    /// driver existed -- by a policy refresh during boot, or by the startup
    /// worker bailing on a failed pass -- is picked up instead of waiting for
    /// whatever request happens to come along next.
    pub fn set_recovery_driver(&self, driver: Arc<dyn RecoveryDriver>) {
        *self.recovery_driver.write().unwrap() = Some(driver);
        if let Some(pending) = self.recovery_status().pending {
            self.wake_recovery_driver(pending.generation);
        }
    }

    /// Uninstall `driver` if it is still the installed one.
    ///
    /// For a claimant that stops: once it is gone, a pass requeued or parked
    /// reads as unowned instead of waking an executor nobody runs. Only the
    /// driver handed in is removed, so a claimant that stops after a successor
    /// was installed leaves the successor in place.
    pub fn clear_recovery_driver(&self, driver: &Arc<dyn RecoveryDriver>) {
        let mut installed = self.recovery_driver.write().unwrap();
        if installed
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, driver))
        {
            *installed = None;
        }
    }

    /// True when a pending pass has no claimant: nothing is executing it, the
    /// startup worker has exited, and no driver is installed or the installed
    /// one reports itself closed. Such a pass never converges, so consumers
    /// must report it rather than render it as recovery in progress.
    pub fn recovery_is_unowned(&self) -> bool {
        let status = self.recovery_status();
        status.active.is_none()
            && status.pending.is_some()
            && !self.recovery_worker.is_running()
            && !self.has_open_recovery_driver()
    }

    /// Whether an installed driver can still claim a pass. The driver is
    /// foreign code, so it is asked after its lock is released.
    fn has_open_recovery_driver(&self) -> bool {
        let driver = self.recovery_driver.read().unwrap().clone();
        driver.is_some_and(|driver| !driver.is_closed())
    }

    /// Announce a pending generation to the installed driver.
    ///
    /// Never called with the recovery lock held: the driver is foreign code and
    /// may read the coordinator back.
    fn wake_recovery_driver(&self, generation: WorkspaceGeneration) {
        let driver = self.recovery_driver.read().unwrap().clone();
        if let Some(driver) = driver {
            driver.wake(generation);
        }
    }

    /// Request convergence for a lossy signal such as provider overflow.
    ///
    /// Equivalent requests coalesce into the existing pending generation.
    pub fn request_recovery(&self, action: RecoveryAction) -> WorkspaceGeneration {
        let generation = {
            let mut status = self.recovery.lock().unwrap();
            match status.pending {
                Some(mut pending) => {
                    pending.action = std::cmp::max(pending.action, action);
                    status.pending = Some(pending);
                    pending.generation
                }
                None => {
                    let generation = status.generation.next();
                    status.generation = generation;
                    status.pending = Some(RecoveryPass { generation, action });
                    generation
                }
            }
        };
        self.wake_recovery_driver(generation);
        generation
    }

    /// Request convergence for an immutable policy replacement.
    ///
    /// Every policy replacement advances the generation. Pending work can
    /// collapse into the newest generation while retaining action dominance.
    pub fn request_policy_recovery(&self, action: RecoveryAction) -> WorkspaceGeneration {
        let generation = {
            let mut status = self.recovery.lock().unwrap();
            let generation = status.generation.next();
            status.generation = generation;
            let action = status
                .pending
                .map(|pending| std::cmp::max(pending.action, action))
                .unwrap_or(action);
            status.pending = Some(RecoveryPass { generation, action });
            generation
        };
        self.wake_recovery_driver(generation);
        generation
    }

    /// Move pending recovery into the single active slot.
    pub fn begin_recovery(&self) -> Option<RecoveryPass> {
        let mut status = self.recovery.lock().unwrap();
        if status.active.is_some() {
            return None;
        }
        let pass = status.pending.take()?;
        status.active = Some(pass);
        Some(pass)
    }

    /// Complete or requeue one active recovery pass.
    pub fn finish_recovery(
        &self,
        pass: RecoveryPass,
        outcome: RecoveryOutcome,
    ) -> Result<RecoveryStatus> {
        let outcome =
            if outcome == RecoveryOutcome::Complete && self.persisted_report_refresh_is_owed() {
                RecoveryOutcome::Retry
            } else {
                outcome
            };
        let status = {
            let mut status = self.recovery.lock().unwrap();
            if status.active != Some(pass) {
                return Err(ChanError::Io(format!(
                    "recovery pass is not active: generation {}",
                    pass.generation.get()
                )));
            }
            status.active = None;
            match outcome {
                RecoveryOutcome::Complete
                | RecoveryOutcome::CompleteWithReportRefreshOwed
                | RecoveryOutcome::Failed => {
                    status.completed_generation =
                        std::cmp::max(status.completed_generation, pass.generation);
                }
                RecoveryOutcome::Retry => {
                    status.pending = Some(match status.pending {
                        Some(pending) => RecoveryPass {
                            generation: pending.generation,
                            action: std::cmp::max(pending.action, pass.action),
                        },
                        None => pass,
                    });
                }
            }
            *status
        };
        // A requeued pass is pending again with nothing holding it. The caller
        // that just gave it up may be about to exit -- the startup worker does
        // exactly that on a failed pass -- so the driver has to hear about the
        // retry or it never runs.
        if outcome == RecoveryOutcome::Retry {
            if let Some(pending) = status.pending {
                self.wake_recovery_driver(pending.generation);
            }
        }
        Ok(status)
    }

    fn recovery_execution(&self, action: RecoveryAction) -> RecoveryExecutionGuard<'_> {
        let mut status = self.recovery.lock().unwrap();
        let pass = if status.active.is_some()
            || status
                .pending
                .is_some_and(|pending| pending.action > action)
        {
            None
        } else {
            let pass = match status.pending.take() {
                Some(mut pending) => {
                    pending.action = std::cmp::max(pending.action, action);
                    pending
                }
                None => {
                    let generation = status.generation.next();
                    status.generation = generation;
                    RecoveryPass { generation, action }
                }
            };
            status.active = Some(pass);
            Some(pass)
        };
        drop(status);
        RecoveryExecutionGuard {
            workspace: self,
            pass,
        }
    }

    /// True when the last reindex did not run to completion (either
    /// because the process crashed between graph rebuild and BM25
    /// commit, or because a marker from a prior install still
    /// lingers). Startup recovery consumes this automatically; callers
    /// can use the projection to avoid serving a not-yet-ready index.
    pub fn needs_rebuild(&self) -> bool {
        let status = self.recovery_status();
        status
            .active
            .into_iter()
            .chain(status.pending)
            .any(|pass| pass.action == RecoveryAction::FullRebuild)
    }

    /// True while a full-rebuild recovery pass is active. The
    /// Web App / WebSocket fan-out uses this on first connect to
    /// render "indexing..." without having to wait for the next
    /// `ProgressEvent` push; combine with `index_stats()` for the
    /// chunk count and `needs_rebuild()` for the "needs catch-up"
    /// signal. Direct reindex calls own a recovery guard; externally
    /// coordinated calls use the pass begun by their caller.
    pub fn is_reindexing(&self) -> bool {
        self.recovery_status()
            .active
            .is_some_and(|pass| pass.action == RecoveryAction::FullRebuild)
    }

    /// Validate `rel` for use with the cap-std `Dir`. Returns a
    /// pure-Component::Normal PathBuf or a `PathEmpty` / `PathEscape`
    /// error. cap-std would refuse a bad path anyway; this gate
    /// gives crisp error variants.
    fn rel(&self, rel: &str) -> Result<std::path::PathBuf> {
        self.fs.rel(rel)
    }

    /// Resolve a public workspace path to a host path under the user root.
    /// Sidecar drafts use their own capability root.
    pub fn resolve_physical_path(&self, rel: &str) -> Result<std::path::PathBuf> {
        self.fs.resolve_physical_path(rel)
    }

    /// Resolve a promotion target through the workspace file facade.
    /// A missing tail is allowed; the draft store applies no-clobber
    /// publication after this guarded resolution.
    pub fn resolve_write_target(&self, rel: &str) -> Result<(String, std::path::PathBuf)> {
        self.ensure_root_available()?;
        let rel = fs_ops::validate_rel(rel)?;
        let rel = fs_ops::rel_path_text(&rel);
        let abs = self.fs.resolve_physical_path(&rel)?;
        Ok((rel, abs))
    }

    /// Resolve a public chan path to an existing real directory.
    pub fn resolve_physical_dir(&self, rel: &str) -> Result<std::path::PathBuf> {
        self.fs.resolve_physical_dir(rel)
    }

    /// Convert an absolute path under the user root into a workspace path.
    /// Sidecar drafts are outside this mapping.
    pub fn physical_path_to_virtual(&self, path: &std::path::Path) -> Option<String> {
        self.fs.physical_path_to_virtual(path)
    }

    /// The workspace root as registered (see `canonical_root` for the
    /// resolved form).
    pub fn root(&self) -> &std::path::Path {
        self.fs.root()
    }

    /// Transfer ceiling captured from the Library that opened this workspace;
    /// it bounds opaque-byte writes and downloads.
    pub fn transfer_max_bytes(&self) -> u64 {
        self.fs.transfer_max_bytes()
    }

    /// Verify that the workspace root still resolves to the directory this
    /// handle was opened for.
    ///
    /// The capability directory remains usable as an object after its path is
    /// recursively removed on Unix. Callers that are about to publish a tenant
    /// or begin a new root-dependent operation therefore cannot infer path
    /// availability from the open handle alone. This check deliberately uses
    /// the live path and the same file-shape contract as `Workspace::open`:
    /// missing roots are typed, and a root replaced by a symlink or non-
    /// directory is refused.
    pub fn ensure_root_available(&self) -> Result<()> {
        self.fs.ensure_root_available()
    }

    /// Re-check the root's mount and adopt a remount in place, reporting
    /// whether the capability handle was replaced.
    ///
    /// A network filesystem that is remounted underneath a live workspace
    /// leaves this process holding a handle bound to the dead connection:
    /// every operation on it answers `ENOTCONN` forever even though the path
    /// is healthy again, and re-opening the workspace is refused because we
    /// still hold its writer lock. The host's health probe calls this so the
    /// workspace recovers without a restart. A remount is adopted only when
    /// the root still resolves to the same path with the same inode on a new
    /// device; a different directory at the path stays
    /// [`ChanError::WorkspaceRootMissing`].
    pub fn revalidate_root(&self) -> Result<bool> {
        #[cfg(any(test, feature = "test-hooks"))]
        let _step = crate::paths::root_stall::REVALIDATE_ROOT.open();
        self.fs.revalidate()
    }

    /// [`exists`](Self::exists) that reports an unreachable mount instead of
    /// answering "absent". Callers that tear down state on absence must use
    /// this: a transport error (a stalled or dead network mount) is
    /// [`ChanError::RootUnavailable`], never `Ok(false)`.
    pub fn try_exists(&self, rel: &str) -> Result<bool> {
        self.fs.try_exists(rel)
    }

    /// Canonical workspace root captured when the writer handle opened.
    pub fn canonical_root(&self) -> std::path::PathBuf {
        self.fs.canonical_root()
    }

    /// Stable registry key for this workspace's sidecar state.
    pub fn metadata_key(&self) -> &str {
        &self.entry.metadata_key
    }

    /// Effective display label: configured name, then root basename.
    pub fn display_name(&self) -> String {
        self.entry.display_name.clone().unwrap_or_else(|| {
            self.fs
                .canonical_root()
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| self.fs.canonical_root().display().to_string())
        })
    }

    /// Per-workspace paths (sessions, index dir, graph DB, lock).
    /// Exposed for apps that want to put their own state alongside
    /// chan-workspace's.
    pub fn paths(&self) -> &WorkspacePaths {
        &self.paths
    }

    /// The store of the editor's recovery records, under this workspace's
    /// sidecar directory in the chan home
    /// ([`WorkspacePaths::editor_sessions`]) and outside the workspace's own
    /// tree. Opened, and its directory created, on first use.
    pub fn editor_sessions(&self) -> Result<&crate::SidecarStore> {
        if let Some(store) = self.editor_sessions.get() {
            return Ok(store);
        }
        let store = crate::SidecarStore::open(
            self.paths.editor_sessions.clone(),
            self.fs.transfer_max_bytes(),
        )?;
        Ok(self.editor_sessions.get_or_init(|| store))
    }

    /// The directory-name blocklist this Workspace applies to its
    /// reindex walks. Snapshot from the parent Library at open
    /// time; survives across reindex calls. Editor-visible walks
    /// (the file tree, search, trash) do not consult it.
    pub fn walk_filter(&self) -> &fs_ops::WalkFilter {
        &self.walk_filter
    }

    /// Immutable generated scope currently shared by derived-state consumers.
    pub fn scope_policy(&self) -> Arc<fs_ops::IndexScopePolicy> {
        Arc::clone(&self.scope_policy.read().unwrap())
    }

    /// Structural bootstrap snapshot of the workspace root: the immediate
    /// files + directories, each directory carrying its recursive
    /// (filtered) subtree file count and byte total, plus the
    /// whole-workspace aggregate. Stat-only (no content read), filtered by
    /// the same `WalkFilter` the indexer uses. This is the spine the
    /// UI renders before the paced index / report jobs run; deeper
    /// levels load lazily on File Browser expand / Graph depth.
    pub fn bootstrap(&self) -> Result<crate::bootstrap::BootstrapTree> {
        let policy = self.scope_policy();
        crate::bootstrap::bootstrap_root_scoped(self.root(), &policy)
    }

    /// Bootstrap snapshot for a nested directory at workspace-relative
    /// `rel` ("" is the root, equivalent to `bootstrap()`). Same
    /// eager-level shape as `bootstrap`; used when a caller wants the
    /// subtree-stats shape for an expanded directory rather than the
    /// plain per-file listing.
    pub fn bootstrap_dir(&self, rel: &str) -> Result<crate::bootstrap::BootstrapTree> {
        let policy = self.scope_policy();
        crate::bootstrap::bootstrap_dir_scoped(self.root(), rel, &policy)
    }

    // ---- filesystem primitives (path-based, rel-only) ----
    //
    // Every entry point here routes through the cap-std `Dir`
    // opened at `Workspace::open`. cap-std uses openat-per-component
    // with O_NOFOLLOW (or RESOLVE_BENEATH on Linux openat2), so a
    // mid-path symlink swap between path validation and the actual
    // op cannot escape the workspace root. Reads additionally call
    // `ensure_regular_file_in` (lstat) so we never block on a FIFO,
    // drain a device, or follow a symlink off the workspace. Writes
    // that target an existing path use the same classification and
    // temp-file probe through `ensure_writable`.

    /// Classify a workspace-relative path through the capability sandbox.
    ///
    /// A missing leaf is a normal value. Lexical traversal and mid-path
    /// symlink escapes remain typed errors.
    pub fn classify_workspace_path(&self, rel: &str) -> Result<WorkspacePath> {
        self.fs.classify_workspace_path(rel)
    }

    /// Verify that an atomic replacement can create its same-directory temp.
    ///
    /// Existing targets must be writable regular files. Missing targets are
    /// allowed, and their parent directories are created with the same
    /// semantics as the eventual write.
    pub fn ensure_writable(&self, rel: &str) -> Result<WritableFile> {
        self.fs.ensure_writable(rel)
    }

    /// The file a write at `rel` would replace, judged as
    /// [`ensure_writable`](Self::ensure_writable) judges its target, by a
    /// look that makes no folder: for a caller that judges a write before it
    /// commits, so a write refused then leaves no folder behind. A folder on
    /// the way that is missing, or is a file, finds no target.
    pub fn writable_target(&self, rel: &str) -> Result<WritableFile> {
        self.fs.writable_target(rel)
    }

    /// [`write_atomic_stream`](Self::write_atomic_stream) in two steps:
    /// stream the body from `feed` into a temporary beside the file, with
    /// the same gates, budget and UTF-8 policy, and publish nothing. The
    /// caller publishes it with [`commit_staged`](Self::commit_staged), on
    /// any thread, after what must come between the body and the rename
    /// (a lock, a judgment of the write); dropping it removes the temporary.
    pub fn stage_atomic_stream<F>(
        &self,
        rel: &str,
        kind: AtomicWriteKind,
        feed: F,
    ) -> Result<StagedWrite>
    where
        F: FnOnce(&mut dyn AtomicWriteSink) -> Result<()>,
    {
        self.fs.stage_atomic_stream(rel, kind, feed)
    }

    /// Publish a write [`stage_atomic_stream`](Self::stage_atomic_stream)
    /// staged over its file, and stat the file. A write whose folder was
    /// renamed aside, replaced or moved out of the root since it was staged
    /// publishes nothing and is [`ChanError::WriteConflict`], naming the
    /// time of the file at its path now.
    pub fn commit_staged(&self, staged: StagedWrite) -> Result<FileStat> {
        self.fs.commit_staged(staged, fs_ops::Publication::Replace)
    }

    /// [`commit_staged`](Self::commit_staged) for a write judged
    /// create-only: the file takes its name only where nothing has it, by a
    /// rename that refuses an existing destination, so a file another
    /// program put at the path after the caller's look is kept and the write
    /// is [`ChanError::WriteConflict`], naming that file's time.
    pub fn commit_staged_create_only(&self, staged: StagedWrite) -> Result<FileStat> {
        self.fs
            .commit_staged(staged, fs_ops::Publication::CreateOnly)
    }

    /// Whether the folder `staged` was made in is the folder its path names
    /// now, as [`commit_staged`](Self::commit_staged) judges it, by a look
    /// that makes no folder: a caller that would make the path's folders
    /// before the commit (a writability preflight) asks this first, so a
    /// write whose folder moved away leaves no folder at its path.
    pub fn staged_folder_is_named(&self, staged: &StagedWrite) -> Result<bool> {
        self.fs.staged_folder_is_named(staged)
    }

    /// Atomically replace one workspace file from caller-fed chunks.
    ///
    /// The target is untouched unless `feed` returns success and every chunk
    /// satisfies the selected budget and UTF-8 policy.
    pub fn write_atomic_stream<F>(
        &self,
        rel: &str,
        kind: AtomicWriteKind,
        feed: F,
    ) -> Result<FileStat>
    where
        F: FnOnce(&mut dyn AtomicWriteSink) -> Result<()>,
    {
        self.fs.write_atomic_stream(rel, kind, feed)
    }

    /// Open one regular file for synchronous reads of at most [`BINARY_STREAM_CHUNK_SIZE`] bytes on the caller's thread.
    pub fn read_bytes_bounded(&self, rel: &str) -> Result<BoundedFileReader> {
        self.fs.read_bytes_bounded(rel)
    }

    /// Open one regular file and read the byte window `[start, start+len)`
    /// synchronously in chunks of at most [`BINARY_STREAM_CHUNK_SIZE`] bytes
    /// on the caller's thread.
    /// Both bounds are clamped against the open handle's size, so a window
    /// past EOF streams nothing rather than erroring; the effective window
    /// is reported by `BoundedFileReader::slice`. Serves HTTP range reads,
    /// which is why clamping (not rejection) is the contract: the route
    /// decides satisfiability, this layer guarantees bytes-match-framing.
    pub fn read_bytes_bounded_slice(
        &self,
        rel: &str,
        start: u64,
        len: u64,
    ) -> Result<BoundedFileReader> {
        self.fs.read_bytes_bounded_slice(rel, start, len)
    }

    /// Read raw bytes from a file relative to the workspace root. No
    /// editable-text gate: callers like image previews need binary
    /// reads. The path must resolve to a regular file under the
    /// workspace root; symlinks, FIFOs, sockets, and devices are
    /// rejected.
    pub fn read(&self, rel: &str) -> Result<Vec<u8>> {
        self.fs.read(rel)
    }

    /// Sniff whether `rel` is editable text by *content*. Reads up to
    /// `fs_ops::TEXT_SNIFF_BYTES` and applies `fs_ops::looks_like_text`.
    /// This is the fall-back arm of the editable-text gate (and the
    /// file browser's kind resolver): it is what lets the editor open
    /// `.zshrc`, `*.service`, `Kconfig`, and other extensionless /
    /// odd-suffix text files that the path-only `fs_ops::is_editable_text`
    /// refuses. Returns false on any I/O error or non-regular file: a
    /// file we cannot sample stays non-editable.
    pub fn sniff_is_text(&self, rel: &str) -> bool {
        self.fs.sniff_is_text(rel)
    }

    /// Read UTF-8 text. Errors if the file isn't editable text (by
    /// extension or content sniff) or isn't a regular file.
    pub fn read_text(&self, rel: &str) -> Result<String> {
        self.fs.read_text(rel)
    }

    /// Read UTF-8 text and return the file's stat alongside the
    /// content. The stat is taken from the open file handle (fstat)
    /// so the returned mtime corresponds to the bytes returned, with
    /// no second-syscall race window. Pair with `write_text_if_unchanged`
    /// for optimistic-concurrency editor saves.
    pub fn read_text_with_stat(&self, rel: &str) -> Result<(String, FileStat)> {
        self.fs.read_text_with_stat(rel)
    }

    /// Read at most `max_bytes` of UTF-8 text from the start of a file,
    /// behind the editable-text gate `read_text_with_stat` applies, and
    /// return it with the file's stat, taken from the open handle. The read
    /// stops at `max_bytes` or at the size that stat reports, whichever is
    /// smaller, so bytes the file gains after the open are not read, and a
    /// file shorter at the read than its stat gives the bytes it holds. A cut
    /// that falls inside a multibyte character goes back to that
    /// character's first byte. Only the bytes read are validated: an invalid
    /// one among them is the error `read_text_with_stat` returns, and bytes
    /// past the cut are neither read nor validated. The stat's `size` is the
    /// whole file's, so a caller knows its text was cut when that size passes
    /// `max_bytes`.
    pub fn read_text_with_stat_bounded(
        &self,
        rel: &str,
        max_bytes: usize,
    ) -> Result<(String, FileStat)> {
        self.fs.read_text_with_stat_bounded(rel, max_bytes)
    }

    /// Read one UTF-8 page from `offset` within a file, with its open-handle
    /// stat. The offset is a byte position and must start a character. The
    /// read uses at most `max_bytes` including up to three preceding bytes to
    /// check that boundary, so nonzero offsets require a cap of at least seven.
    /// A page at or beyond the file's end is empty and still carries its stat.
    pub fn read_text_with_stat_bounded_from(
        &self,
        rel: &str,
        max_bytes: usize,
        offset: u64,
    ) -> Result<(String, FileStat)> {
        self.fs
            .read_text_with_stat_bounded_from(rel, max_bytes, offset)
    }

    /// Stream UTF-8 text in chunks and include the open-handle stat.
    /// Returns early with `Ok(())` when the callback returns false,
    /// which lets HTTP callers stop disk reads after the client
    /// disconnects without treating it as a storage failure.
    pub fn read_text_with_stat_chunked<F>(
        &self,
        rel: &str,
        chunk_size: usize,
        on_event: F,
    ) -> Result<()>
    where
        F: FnMut(TextReadEvent<'_>) -> bool,
    {
        self.fs
            .read_text_with_stat_chunked(rel, chunk_size, on_event)
    }

    /// Atomically write UTF-8 text. Editable-text gate applies.
    /// Refuses to write through a path whose final component is a
    /// non-regular file (symlink, device, FIFO, socket); the user
    /// must remove the existing entry first if they intend to
    /// replace it.
    pub fn write_text(&self, rel: &str, content: &str) -> Result<()> {
        self.fs.write_text(rel, content)
    }

    /// Create `rel` as a new text file with `content`. Editable-text gate
    /// applies. Refuses with `PathAlreadyExists` when anything exists at the
    /// path by the time of the exclusive create, including an entry that
    /// appeared after the caller's own existence check.
    pub fn create_file(&self, rel: &str, content: &str) -> Result<()> {
        self.fs.create_text_new(rel, content)
    }

    /// Optimistic-concurrency write: succeeds only when the file's
    /// current mtime (nanoseconds) matches `expected_mtime_ns`. The
    /// editor pairs this with `read_text_with_stat`: it reads
    /// (content, stat), the user edits, then it writes back with
    /// `expected_mtime_ns = stat.mtime_ns`. If the file changed under
    /// the editor (another process, another pane), the write fails
    /// with `ChanError::WriteConflict` and the editor can prompt to
    /// reload, merge, or overwrite.
    ///
    /// Why nanoseconds: most filesystems chan runs on (ext4, xfs,
    /// APFS, btrfs) expose nanosecond mtime. Two saves landing within
    /// the same wall-clock second produce identical second-resolution
    /// mtimes; an editor saving on top of an autosave from a tool a
    /// few hundred ms earlier would silently win. Ns resolution
    /// catches that. On filesystems that only carry seconds (FAT,
    /// some SMB mounts), `mtime_ns` is the seconds value times 1e9
    /// and the check degrades gracefully.
    ///
    /// Conventions for `expected_mtime_ns`:
    ///   - `None` + missing file: create, only where no file is by the
    ///     rename: a file another writer put at the path after the check
    ///     keeps its name, and the write is `WriteConflict` naming its
    ///     time.
    ///   - `None` + existing file: `WriteConflict`. The caller did
    ///     not know a file was there; treating that as a silent
    ///     overwrite would be the bug we're trying to prevent.
    ///   - `Some(m)` + current mtime_ns == m: write, subject to
    ///     `expected_disk` below.
    ///   - any other case: `WriteConflict { current_mtime_ns }`.
    ///
    /// A matching mtime is not on its own proof that the disk is
    /// untouched. A filesystem timestamp does not advance on every
    /// write, so an external edit landing inside the window the token
    /// names carries the token's own value, and the equality test
    /// reads it as "nothing changed". `expected_disk` closes that:
    /// callers that know which bytes they last observed pass them, and
    /// a matching mtime is verified against the disk rather than
    /// trusted. Bytes that differ, or a disk that cannot be read to
    /// check, are a `WriteConflict` instead of a silent overwrite.
    /// Callers holding no such belief pass `None` and get the mtime
    /// test alone.
    ///
    /// Residual race: with a token, between the check and the atomic
    /// rename, another writer can land. The window is small (one read at
    /// most between the two) and the next watcher event will surface the
    /// foreign change so the editor can re-prompt. Callers that need
    /// stronger semantics must serialize at a higher level.
    pub fn write_text_if_unchanged(
        &self,
        rel: &str,
        expected_mtime_ns: Option<i64>,
        expected_disk: Option<&str>,
        content: &str,
    ) -> Result<()> {
        self.fs
            .write_text_if_unchanged(rel, expected_mtime_ns, expected_disk, content)
    }

    /// Atomically write raw bytes. Text-class targets still require
    /// valid UTF-8 so a binary upload cannot later be rendered by
    /// the editor as markdown or source text. Same special-file
    /// refusal as `write_text`.
    pub fn write_bytes(&self, rel: &str, content: &[u8]) -> Result<()> {
        self.fs.write_bytes(rel, content)
    }

    /// Atomically publish raw bytes only if the destination is absent.
    ///
    /// Returns `PathAlreadyExists` on collision without replacing the entry.
    /// Applies the path sandbox, transfer ceiling, and editable-text UTF-8
    /// gate. Filesystems without hard-link support return an I/O error.
    pub fn create_bytes(&self, rel: &str, content: &[u8]) -> Result<()> {
        self.fs.create_bytes(rel, content)
    }

    /// Read a symbolic link's stored target without resolving or opening it.
    ///
    /// The link itself must be inside the capability sandbox. Its target may
    /// be dangling or outside that sandbox; the returned path is inert data
    /// for archive headers and must not be used to bypass facade resolution.
    pub fn read_link_contents(&self, rel: &str) -> Result<std::path::PathBuf> {
        self.fs.read_link_contents(rel)
    }

    /// True iff the path resolves under the workspace and refers to a
    /// regular file. Matches the gate `read` / `read_text` apply,
    /// so a `true` return is a strong signal that a read will
    /// succeed.
    pub fn exists(&self, rel: &str) -> bool {
        self.fs.exists(rel)
    }

    /// True iff the path resolves under the workspace and refers to a
    /// directory (not a symlink, which `lstat` reports as non-directory).
    /// `resolve_link` uses it to route a link that points at a folder to
    /// the file browser instead of the text editor.
    pub fn is_dir(&self, rel: &str) -> bool {
        self.fs.is_dir(rel)
    }

    /// True iff every component of `rel`, from the root down, is listed byte
    /// for byte by the directory above it. On a case-insensitive volume a
    /// lookup finds a file under any spelling of its name or of a directory
    /// above it, while each listing holds only the spelling the directory
    /// stores, so this is what tells a stale spelling from the file after a
    /// case-only rename of the file or of any directory on its path. On a
    /// case-sensitive volume it is true exactly when the path exists,
    /// whatever its type. Reads each directory on the path once, the root
    /// alone for a path at the root; a directory that cannot be listed
    /// answers false.
    pub fn parent_lists_name(&self, rel: &str) -> bool {
        ListedNames::new(self.fs.dir()).lists(rel) == Some(true)
    }

    /// Per-path answers to whether [`Self::list_tree_filtered_unified`]
    /// lists a path as a file, read from the disk with no walk; see
    /// [`ListedFiles`] for what each answer reads.
    pub fn listed_files(&self) -> ListedFiles {
        ListedFiles::new(self)
    }

    /// Stat the path using `lstat` semantics (so a symlink reports
    /// as such, not as its target). Refuses paths that escape the
    /// workspace root through a mid-path symlink. Sidecar drafts have
    /// their own file root and are not valid workspace-relative paths.
    pub fn stat(&self, rel: &str) -> Result<FileStat> {
        self.fs.stat(rel)
    }

    /// One-level directory listing. Use `list_tree` for the
    /// recursive variant. Skips workspace-internal noise (`.chan/`,
    /// `.git/`) at the top level and drops atomic-write temporaries and
    /// special entries (FIFOs, sockets, devices) at every level. Symlinks
    /// stay visible to the browser and are classified by the server-side
    /// wire view.
    /// Errors with `ListingTooLarge` past `LIST_DIR_LIMIT`.
    ///
    /// Per-entry errors (a vanished entry mid-iteration, a
    /// permission denied on stat) are logged at warn and the entry
    /// is skipped rather than aborting the listing. Without the log
    /// the editor's tree view would silently miss entries and the
    /// user has no signal anything went wrong; with it, the issue
    /// shows up in `tracing` output and the indexer / status surface
    /// can act on the count later if needed.
    pub fn list(&self, rel: &str) -> Result<Vec<DirEntry>> {
        self.fs.list(rel)
    }

    /// Recursive walk of the whole workspace tree.
    pub fn list_tree(&self) -> Result<Vec<TreeEntry>> {
        fs_ops::list_tree(self.root())
    }

    /// Alias of `list_tree` for chan-llm's MCP tools. It walks only the
    /// user root; sidecar drafts are not terminal or MCP file paths.
    pub fn list_tree_unified(&self) -> Result<Vec<TreeEntry>> {
        self.list_tree()
    }

    /// [`Workspace::list_tree_unified`] that stops at the next walked entry
    /// once `cancel` is set, returning [`ChanError::Cancelled`].
    pub fn list_tree_unified_cancelable(
        &self,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<TreeEntry>> {
        fs_ops::list_tree_cancelable(self.root(), cancel)
    }

    /// Subtree variant of `list_tree`: walk only the descendants of
    /// `prefix` instead of the entire workspace. Returned `TreeEntry.path`
    /// values stay relative to the workspace root, so the caller sees the
    /// same shape as `list_tree`. The prefix entry itself is included
    /// (file: one entry; directory: that directory plus its descendants).
    ///
    /// Same gates as the rest of the Workspace API: `resolve_safe_strict`
    /// rejects `..` traversal and mid-path symlinks pointing outside
    /// the workspace. A non-existent prefix returns `Ok(vec![])` rather
    /// than an error, so model-driven `list_files(prefix=...)` calls
    /// gracefully report an empty listing for typos instead of
    /// surfacing a hard failure.
    ///
    /// Performance: walks only the requested subtree, so on a workspace
    /// with hundreds of thousands of files a narrow prefix returns
    /// promptly. Use `list_tree` when the caller actually wants the
    /// whole workspace.
    pub fn list_tree_prefix(&self, prefix: &str) -> Result<Vec<TreeEntry>> {
        self.list_tree_prefix_cancelable(prefix, None)
    }

    /// [`Workspace::list_tree_prefix`] that stops at the next walked entry
    /// once `cancel` is set, returning [`ChanError::Cancelled`].
    fn list_tree_prefix_cancelable(
        &self,
        prefix: &str,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<TreeEntry>> {
        let resolved = fs_ops::resolve_safe_strict(self.root(), prefix)?;
        fs_ops::list_tree_prefix_cancelable(self.root(), &resolved, cancel)
    }

    /// Subtree variant of `list_tree_unified`. A legacy `.Drafts/...`
    /// prefix is ordinary user content, not a sidecar draft path.
    pub fn list_tree_prefix_unified(&self, prefix: &str) -> Result<Vec<TreeEntry>> {
        self.list_tree_prefix_unified_cancelable(prefix, None)
    }

    /// [`Workspace::list_tree_prefix_unified`] that stops at the next walked
    /// entry once `cancel` is set, returning [`ChanError::Cancelled`].
    pub fn list_tree_prefix_unified_cancelable(
        &self,
        prefix: &str,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<TreeEntry>> {
        self.list_tree_prefix_cancelable(prefix.trim_matches('/'), cancel)
    }

    /// Filtered counterpart of `list_tree_unified`. Applies the
    /// per-workspace `WalkFilter` so blocklisted dirs (`node_modules/`,
    /// `target/`, `venv/`, ...) are excluded, matching the index and
    /// the File Browser spine. The graph layer uses this so the
    /// semantic graph does not surface dependency trees as nodes. The
    /// raw `list_tree_unified` stays unfiltered for the editor's
    /// on-demand open-inside-a-noisy-dir path.
    ///
    /// [`ListedFiles`] answers, path by path and with no walk, whether this
    /// lists a path as a file: a change to what this walk enters or lists
    /// is a change to what it must answer, and its tests compare the two.
    pub fn list_tree_filtered_unified(&self) -> Result<Vec<TreeEntry>> {
        self.list_tree_filtered_unified_cancelable(None)
    }

    /// [`Workspace::list_tree_filtered_unified`] that stops at the next walked
    /// entry once `cancel` is set, returning [`ChanError::Cancelled`].
    pub(crate) fn list_tree_filtered_unified_cancelable(
        &self,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<TreeEntry>> {
        let policy = self.scope_policy();
        #[cfg(any(test, feature = "test-hooks"))]
        let limit = listing_limit_test_hooks::tree_walk_limit(self);
        #[cfg(not(any(test, feature = "test-hooks")))]
        let limit = fs_ops::LIST_TREE_LIMIT;
        fs_ops::list_tree_scoped_cancelable(self.root(), &policy, limit, cancel)
    }

    /// Filtered counterpart of `list_tree_prefix_unified`, still rooted
    /// only at user content. A legacy `.Drafts/...` is an ordinary prefix.
    pub fn list_tree_prefix_filtered_unified(&self, prefix: &str) -> Result<Vec<TreeEntry>> {
        let trimmed = prefix.trim_matches('/');
        let resolved = fs_ops::resolve_safe_strict(self.root(), trimmed)?;
        let policy = self.scope_policy();
        fs_ops::list_tree_prefix_scoped(self.root(), &resolved, &policy)
    }

    /// Create directory `rel` inside the sandbox.
    pub fn create_dir(&self, rel: &str) -> Result<()> {
        self.fs.create_dir(rel)
    }

    /// Soft-delete a file or directory: move it into the per-workspace
    /// trash. `trash_list` / `trash_restore` / `trash_purge` /
    /// `trash_empty` operate on the trash. Expired entries are
    /// GC'd lazily on `Workspace::open` and on every `trash_*` call;
    /// retention is `TRASH_RETENTION_SECS` (30 days at v1).
    ///
    /// Accepted: regular files and real directories (recursively;
    /// the foot-gun guard against recursive delete is satisfied by
    /// the soft-delete + restore path). Rejected with `SpecialFile`:
    /// symlinks, FIFOs, sockets, char/block devices. Users who
    /// really want those gone can `rm` them out-of-band.
    pub fn remove(&self, rel: &str) -> Result<()> {
        let rel_path = self.rel(rel)?;
        // The graph and index keys, and the trash label, use the validated
        // spelling: a caller's `notes/` or `./a.md` names the same path but
        // matches none of the keys it was stored under.
        let rel_key = fs_ops::rel_path_text(&rel_path);
        let rel = rel_key.as_str();
        // cap-std lstat: TOCTOU-free type check. The subsequent
        // trash::move_into still operates path-based (it has to
        // bridge into the trash dir which lives outside the cap-std
        // Workspace sandbox), so the rename itself has a small residual
        // TOCTOU window. The damage if exploited is "wrong file
        // goes to trash" - recoverable via `trash_restore`.
        let meta = self
            .fs
            .dir()
            .symlink_metadata(&rel_path)
            .map_err(ChanError::from)?;
        let ft = meta.file_type();
        let is_dir = ft.is_dir();
        let is_regular_file = ft.is_file() && !ft.is_symlink();
        let abs = self.entry.root_path.join(&rel_path);
        if !(is_dir || is_regular_file) {
            return Err(ChanError::SpecialFile {
                kind: describe_cap_file_kind(&ft).to_string(),
                path: abs,
            });
        }
        // Snapshot every editable-text path under `rel` BEFORE the
        // trash move so the search index has a deterministic delete
        // set. After the move the source paths are gone and a walk
        // would miss them. Non-editable files (images, PDFs) aren't
        // in BM25 / the vector store, so they're skipped here; the
        // graph cleanup below clears their inbound edges via the
        // prefix delete.
        let indexed_paths = self.collect_indexed_paths_for_remove(&abs, rel, is_dir);
        let _ = trash::sweep_expired(&self.paths.trash, TRASH_RETENTION_SECS);
        trash::move_into(&self.paths.trash, &abs, rel, is_dir)?;
        // Best-effort post-move cleanup. The user-visible operation
        // (file disappears, restorable from trash) has already
        // succeeded; failures here would only leave stale rows that
        // the next reindex sweeps away, so they're logged not
        // returned. Order: graph first (a stale BM25 hit pointing at
        // a node-less path is recoverable when the user clicks
        // through; a stale graph row pointing at a no-longer-indexed
        // file is the cosmetic ghost).
        self.cleanup_after_remove(rel, &indexed_paths);
        Ok(())
    }

    /// Soft-delete `rel` only while it is an empty regular file, judged by
    /// the file the removal takes, not by an earlier look at the path. The
    /// caller holds whatever lock orders its own writes to the path.
    ///
    /// A path that is missing is `NotFound`; one that holds a directory, a
    /// special file or a file with bytes in it is kept. An empty file is
    /// first moved aside, by a rename that refuses an existing name, to a
    /// private name in its folder that nothing lists or indexes, so no
    /// program that opens the path from then on reaches it. The moved file
    /// is then judged by its own handle: still an empty regular file, it
    /// goes to the trash recorded under its name; otherwise (another program
    /// wrote to it after the look, in place or by putting a new file at the
    /// path) it goes back to its name, by a rename that refuses an existing
    /// name, and is kept. When another file took the name while it was
    /// aside, it is kept beside that name instead, under the first free
    /// `<stem> copy<ext>` name, and nothing at the name is touched.
    ///
    /// `before_return` runs once, before a file moved aside goes back to its
    /// name or beside it (found filled, or refused by the trash): a caller
    /// that noted the removal for the watcher withdraws that note there, so
    /// the file's return reads as a create by whoever filled it, not as the
    /// caller's write.
    ///
    /// What this cannot see is a program that holds the file open from
    /// before the move and writes to it after the moved file's look: that
    /// text goes to the trash with the file, where `trash_restore` gets it
    /// back.
    pub fn remove_if_empty(&self, rel: &str, before_return: impl FnOnce()) -> Result<EmptyRemoval> {
        let rel_path = self.rel(rel)?;
        let rel_key = fs_ops::rel_path_text(&rel_path);
        let rel = rel_key.as_str();
        let dir = self.fs.dir();
        let meta = match dir.symlink_metadata(&rel_path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(ChanError::NotFound(format!("not found: {rel}")));
            }
            Err(error) => return Err(fs_ops::map_cap_err(error, &rel_path)),
        };
        let file_type = meta.file_type();
        if !file_type.is_file() || file_type.is_symlink() || meta.len() > 0 {
            return Ok(EmptyRemoval::Kept);
        }
        #[cfg(any(test, feature = "test-hooks"))]
        empty_removal_hooks::run(
            &self.root().join(&rel_path),
            empty_removal_hooks::Step::Looked,
        );
        let folder = rel_path.parent().unwrap_or(Path::new(""));
        let aside = match fs_ops::move_aside(folder, |to| self.fs.rename_no_replace(&rel_path, to))
        {
            Ok(aside) => aside,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(ChanError::NotFound(format!("not found: {rel}")));
            }
            Err(error) => return Err(fs_ops::map_cap_err(error, &rel_path)),
        };
        #[cfg(any(test, feature = "test-hooks"))]
        empty_removal_hooks::run(
            &self.root().join(&rel_path),
            empty_removal_hooks::Step::MovedAside,
        );
        let moved_is_empty = dir
            .symlink_metadata(&aside)
            .is_ok_and(|meta| meta.file_type().is_file() && !meta.file_type().is_symlink())
            && dir
                .open(&aside)
                .and_then(|file| file.metadata())
                .is_ok_and(|meta| meta.is_file() && meta.len() == 0);
        if !moved_is_empty {
            before_return();
            return self.put_back(&aside, &rel_path, rel);
        }
        let abs = self.entry.root_path.join(&rel_path);
        let indexed_paths = self.collect_indexed_paths_for_remove(&abs, rel, false);
        let _ = trash::sweep_expired(&self.paths.trash, TRASH_RETENTION_SECS);
        if let Err(error) = trash::move_into(
            &self.paths.trash,
            &self.entry.root_path.join(&aside),
            rel,
            false,
        ) {
            // Nothing in it, but a file left aside is out of sight.
            before_return();
            let _ = self.put_back(&aside, &rel_path, rel);
            return Err(error);
        }
        self.cleanup_after_remove(rel, &indexed_paths);
        Ok(EmptyRemoval::Removed)
    }

    /// Return a file [`Workspace::remove_if_empty`] moved aside to `rel_path`,
    /// or beside it when another file took that name meanwhile.
    fn put_back(&self, aside: &Path, rel_path: &Path, rel: &str) -> Result<EmptyRemoval> {
        let stranded = |error: std::io::Error| {
            ChanError::io_with_context(
                error,
                format!(
                    "{rel} was moved aside to {} and could not be put back",
                    aside.display()
                ),
            )
        };
        #[cfg(any(test, feature = "test-hooks"))]
        let returned = || {
            empty_removal_hooks::run(
                &self.root().join(rel_path),
                empty_removal_hooks::Step::PutBack,
            )
        };
        #[cfg(not(any(test, feature = "test-hooks")))]
        let returned = || {};
        match self.fs.rename_no_replace(aside, rel_path) {
            Ok(()) => {
                returned();
                return Ok(EmptyRemoval::Kept);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(stranded(error)),
        }
        let folder = rel_path
            .parent()
            .map(fs_ops::rel_path_text)
            .unwrap_or_default();
        let leaf = rel_path
            .file_name()
            .and_then(|leaf| leaf.to_str())
            .ok_or(ChanError::PathEmpty)?;
        for _ in 0..PUT_BACK_ATTEMPTS {
            let beside = self.fs.resolve_free_name(&folder, leaf)?;
            match self.fs.rename_no_replace(aside, Path::new(&beside)) {
                Ok(()) if beside == rel => {
                    returned();
                    return Ok(EmptyRemoval::Kept);
                }
                Ok(()) => {
                    returned();
                    return Ok(EmptyRemoval::KeptBeside(beside));
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(stranded(error)),
            }
        }
        Err(stranded(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "every name tried beside it was taken",
        )))
    }

    /// Walk the (still-present) target of a `remove` and collect
    /// the editable-text paths the search index needs to drop. For
    /// a single file this collapses to `[rel]` when editable; for a
    /// directory it walks the subtree, applying the same `.git/` /
    /// `.chan/` filter as the rest of the crate.
    fn collect_indexed_paths_for_remove(
        &self,
        abs: &std::path::Path,
        rel: &str,
        is_dir: bool,
    ) -> Vec<String> {
        if !is_dir {
            return if fs_ops::is_indexable_text(rel) {
                vec![rel.to_string()]
            } else {
                Vec::new()
            };
        }
        // Filtered so we don't waste time collecting paths under
        // `node_modules/` etc. that were never indexed in the first
        // place; symmetric with the filtered index/graph build.
        let policy = self.scope_policy();
        fs_ops::indexable_rel_files(&self.entry.root_path, abs, &policy)
            .map(|(rel_path, _)| rel_path)
            .collect()
    }

    /// Drop graph rows and search-index entries for a path that
    /// `remove` just trashed. Best-effort: `graph()` / `index()` may
    /// not be initialized yet (a remove on a never-opened workspace), or
    /// the underlying store may transiently fail. We log and move on;
    /// the next reindex is the safety net.
    fn cleanup_after_remove(&self, rel: &str, indexed_paths: &[String]) {
        match self.graph() {
            Ok(g) => {
                if let Err(e) = g.forget_under(rel) {
                    tracing::warn!(rel, ?e, "remove: graph forget_under failed");
                }
            }
            Err(e) => {
                tracing::warn!(rel, ?e, "remove: graph unavailable, skipping cleanup");
            }
        }
        if indexed_paths.is_empty() {
            return;
        }
        match self.index() {
            Ok(idx) => {
                if let Err(e) = idx.forget_many(indexed_paths) {
                    tracing::warn!(
                        rel,
                        count = indexed_paths.len(),
                        ?e,
                        "remove: index forget_many failed",
                    );
                }
            }
            Err(e) => {
                tracing::warn!(rel, ?e, "remove: index unavailable, skipping cleanup");
            }
        }
    }

    /// List trashed entries for this workspace, most-recent-first.
    pub fn trash_list(&self) -> Result<Vec<TrashEntry>> {
        let _ = trash::sweep_expired(&self.paths.trash, TRASH_RETENTION_SECS);
        trash::list(&self.paths.trash)
    }

    /// Restore a trashed entry to its original path. Errors with
    /// `TrashOccupied` if the destination already exists; the caller
    /// can rename the live entry first or `trash_purge` the trash
    /// entry to give up.
    ///
    /// After the filesystem restore lands, the graph and search
    /// index are repopulated for every editable-text path that came
    /// back (`remove` cleared them on the way into trash, so this is
    /// the symmetric step). Cleanup of stale entries is best-effort
    /// for the same reason as in `remove`: the trash op already
    /// succeeded from the user's view, and a missed re-index falls
    /// back to the next reindex pass.
    pub fn trash_restore(&self, id: &str) -> Result<()> {
        let _ = trash::sweep_expired(&self.paths.trash, TRASH_RETENTION_SECS);
        let restored = trash::restore(
            &self.paths.trash,
            self.root(),
            &self.fs.canonical_root(),
            id,
        )?;
        self.reindex_after_restore(&restored);
        Ok(())
    }

    /// Walk the freshly-restored target and feed every editable-text
    /// path back into the graph + search index. Best-effort: a
    /// failure here leaves the file on disk but absent from indexes,
    /// which the next reindex rebuilds. We don't propagate the error
    /// because the user's intent ("undo my delete") already
    /// succeeded at the filesystem level.
    fn reindex_after_restore(&self, restored: &trash::RestoredEntry) {
        let abs = self.entry.root_path.join(&restored.rel_path);
        let is_dir = restored.is_dir;
        if !is_dir {
            if !fs_ops::is_indexable_text(&restored.rel_path) {
                return;
            }
            if let Err(e) = self.index_file(&restored.rel_path) {
                tracing::warn!(rel = %restored.rel_path, ?e, "restore: index_file failed");
            }
            return;
        }
        // Filtered so restoring a directory that happens to contain a
        // `node_modules/` / `target/` subtree does not re-index a
        // dependency tree the index deliberately excludes.
        let policy = self.scope_policy();
        for (rel_path, _) in fs_ops::indexable_rel_files(&self.entry.root_path, &abs, &policy) {
            if let Err(e) = self.index_file(&rel_path) {
                tracing::warn!(rel = %rel_path, ?e, "restore: index_file failed");
            }
        }
    }

    /// Permanently delete a single trash entry.
    pub fn trash_purge(&self, id: &str) -> Result<()> {
        let _ = trash::sweep_expired(&self.paths.trash, TRASH_RETENTION_SECS);
        trash::purge_one(&self.paths.trash, id)
    }

    /// Permanently delete every trash entry for this workspace except the
    /// ones holding the only copy of a file, which stay until purged by id
    /// with `trash_purge`. The report counts both.
    pub fn trash_empty(&self) -> Result<TrashEmptyReport> {
        trash::purge_all(&self.paths.trash)
    }

    // ---- drafts ----
    //
    // Workspace drafts live in the metadata-key sidecar, beside their
    // own flat trash. They are not paths through the workspace root.

    /// Sidecar drafts directory. May not exist until the first create.
    pub fn drafts_dir(&self) -> &std::path::Path {
        match &self.draft_store {
            WorkspaceDraftStore::Ready(store) => store.drafts_dir(),
            WorkspaceDraftStore::Refused(_) => &self.paths.drafts,
        }
    }

    fn draft_store(&self) -> Result<&crate::DraftStore> {
        match &self.draft_store {
            WorkspaceDraftStore::Ready(store) => Ok(store),
            WorkspaceDraftStore::Refused(error) => {
                Err(ChanError::Io(format!("draft store unavailable: {error}")))
            }
        }
    }

    /// Persistent identity of a draft in this workspace generation.
    pub fn draft_id(&self, name: &str) -> Result<String> {
        self.ensure_root_available()?;
        self.draft_store()?.draft_id(name)
    }

    /// Draft-only capability facade, tied to this Workspace's lifetime.
    /// It opens lazily because an untouched workspace has no `Drafts/`.
    pub fn draft_files(&self) -> Result<&crate::DraftFiles> {
        self.ensure_root_available()?;
        self.draft_store()?;
        if let Some(files) = self.draft_files.get() {
            return Ok(files);
        }
        let opened = crate::DraftFiles::open(self.drafts_dir(), self.transfer_max_bytes())?;
        let _ = self.draft_files.set(opened);
        Ok(self
            .draft_files
            .get()
            .expect("a draft facade was installed"))
    }

    /// Pin a named draft and this Workspace for one read or mutation.
    pub fn pin_draft(self: &std::sync::Arc<Self>, name: &str, id: &str) -> Result<crate::DraftPin> {
        let actual = match self.draft_id(name) {
            Ok(actual) => actual,
            Err(ChanError::NotFound(_)) => return Err(crate::draft_files::stale_draft(name)),
            Err(error) => return Err(error),
        };
        if actual != id {
            return Err(crate::draft_files::stale_draft(name));
        }
        self.draft_operations.pin(self.clone(), name, id)
    }

    /// Exclude new writers and drain existing ones before a lifecycle move.
    /// The server settles live authority while it owns the returned guard.
    pub fn begin_draft_lifecycle(
        self: &std::sync::Arc<Self>,
        name: &str,
        id: &str,
    ) -> Result<crate::DraftLifecycle> {
        let actual = match self.draft_id(name) {
            Ok(actual) => actual,
            Err(ChanError::NotFound(_)) => return Err(crate::draft_files::stale_draft(name)),
            Err(error) => return Err(error),
        };
        if actual != id {
            return Err(crate::draft_files::stale_draft(name));
        }
        self.draft_operations.begin(self.clone(), name, id)
    }

    /// Create the draft `name` whole in the sidecar, its primary file
    /// `primary_leaf` seeded with `content`, and return its lifetime ID. The
    /// draft is built outside the drafts directory and published by one
    /// rename, so no reader lists it before its marker and primary exist. A
    /// name already taken, or taken while the draft is built, is
    /// `PathAlreadyExists`.
    pub fn create_draft(&self, name: &str, primary_leaf: &str, content: &str) -> Result<String> {
        self.ensure_root_available()?;
        let id = self
            .draft_store()?
            .create_draft(name, primary_leaf, content)?;
        self.ensure_root_available()?;
        Ok(id.expect("a workspace draft store writes a lifetime marker"))
    }

    /// Create an empty draft directory with its lifetime marker in the
    /// sidecar, leaving the user root alone. Until a primary file exists in
    /// it the draft lists as broken, so production creates a draft through
    /// [`Self::create_draft`]; tests use this to build a draft in any state.
    pub fn create_draft_dir(&self, name: &str) -> Result<DraftRef> {
        self.ensure_root_available()?;
        let created = self.draft_store()?.create_draft_dir(name)?;
        self.ensure_root_available()?;
        Ok(created)
    }

    /// Enumerate drafts. Sorted by name. Empty when the drafts
    /// directory does not exist yet. Skips stray non-directory
    /// entries silently.
    pub fn list_drafts(&self) -> Result<Vec<DraftRef>> {
        self.draft_store()?.list()
    }

    /// Inspect drafts and report non-fatal problems that should be
    /// surfaced on workspace boot.
    pub fn draft_preflight(&self) -> Result<Vec<drafts::DraftIssue>> {
        match &self.draft_store {
            WorkspaceDraftStore::Ready(store) => store.preflight(),
            WorkspaceDraftStore::Refused(error) => Ok(vec![drafts::DraftIssue {
                name: String::new(),
                message: format!("draft store unavailable: {error}"),
                source: None,
            }]),
        }
    }

    /// Inspect a draft before save or discard.
    pub fn inspect_draft(&self, name: &str) -> Result<drafts::DraftInspection> {
        self.draft_store()?.inspect(name)
    }

    /// Move a draft to its dedicated flat sidecar trash.
    pub fn discard_draft(&self, name: &str) -> Result<()> {
        self.draft_store()?.discard(name)
    }

    /// Discard a broken sidecar draft without a client-held lifetime ID.
    /// The store checks the marker again under its mutation lock, so a
    /// healthy draft cannot be removed through this recovery path.
    pub fn discard_broken_draft(self: &std::sync::Arc<Self>, name: &str) -> Result<()> {
        match self.draft_id(name) {
            Err(ChanError::DraftBroken { .. }) => {}
            Ok(_) | Err(ChanError::NotFound(_)) => {
                return Err(crate::draft_files::stale_draft(name));
            }
            Err(error) => return Err(error),
        }
        let mut lifecycle = self
            .draft_operations
            .begin(self.clone(), name, "<broken>")?;
        lifecycle.workspace().draft_store()?.discard_broken(name)?;
        lifecycle.retire();
        Ok(())
    }

    /// Promote a draft into the workspace root with no-clobber semantics.
    /// The caller chooses a file path. A lone primary becomes that file;
    /// a draft with companions moves into a directory named after the
    /// chosen file's stem, preserving its internal relative links.
    pub fn promote_draft(
        &self,
        name: &str,
        target_rel: &str,
    ) -> Result<drafts::DraftPromoteReport> {
        let (chosen_rel, _) = self.resolve_write_target(target_rel)?;
        let inspection = self.draft_store()?.inspect(name)?;
        let effective_rel = if inspection.has_attachments {
            if !fs_ops::is_editable_text(&chosen_rel) {
                return Err(ChanError::NotEditableText(chosen_rel));
            }
            if !matches!(
                self.classify_workspace_path(&chosen_rel)?,
                WorkspacePath::Missing
            ) {
                return Err(ChanError::PathAlreadyExists(chosen_rel));
            }
            let chosen = std::path::Path::new(&chosen_rel);
            let stem = chosen
                .file_stem()
                .and_then(|name| name.to_str())
                .filter(|name| !name.is_empty())
                .ok_or(ChanError::PathEmpty)?;
            let parent = chosen.parent().ok_or(ChanError::PathEmpty)?;
            fs_ops::rel_path_text(&parent.join(stem))
        } else {
            chosen_rel
        };
        let (effective_rel, effective_abs) = self.resolve_write_target(&effective_rel)?;
        self.draft_store()?
            .promote_to(name, &effective_abs, &effective_rel)
    }

    /// Pick the smallest unused `untitled-N` name under the drafts
    /// directory. Returns `"untitled"` on the first call (no
    /// `untitled` dir exists); `"untitled-1"` if `untitled` is taken;
    /// `"untitled-2"` if both are taken; etc. The server composes a
    /// tagged draft-root path for the primary file. Race-window note: two concurrent
    /// callers can both observe the same gap and race on
    /// `create_draft_dir`; the loser's `create_draft_dir` errors
    /// with `AlreadyExists` and the caller can retry.
    pub fn next_untitled_draft_name(&self) -> Result<String> {
        self.draft_store()?.next_untitled_name()
    }

    // ---- session blobs ----
    //
    // Per-window opaque JSON owned by the host (window/pane
    // layout, active tabs, scroll positions). chan-workspace stores
    // bytes; the host decides the schema. Hosts (chan-server's session
    // routes) go through these instead of writing blob files, so the
    // atomic-write and key rules live in one place.

    /// Atomically write `content` to the session bucket under
    /// `key`. Bucket dir is created on first call.
    pub fn put_session(&self, key: &str, content: &[u8]) -> Result<()> {
        crate::blob::put(&self.paths.sessions, key, content)
    }

    /// Read a session blob; returns `Ok(None)` when missing.
    pub fn get_session(&self, key: &str) -> Result<Option<Vec<u8>>> {
        crate::blob::get(&self.paths.sessions, key)
    }

    /// Sorted flat session keys for this workspace.
    pub fn list_sessions(&self) -> Result<Vec<String>> {
        crate::blob::list(&self.paths.sessions)
    }

    /// Idempotent delete; missing key is `Ok(())`.
    pub fn delete_session(&self, key: &str) -> Result<()> {
        crate::blob::delete(&self.paths.sessions, key)
    }

    /// Write one markdown note per `Contact` into `dir` (workspace-
    /// relative; created if missing). Each note carries nested
    /// `chan: { kind: contact }` frontmatter so downstream consumers
    /// (graph builder, editor `@` picker) can classify it without a
    /// separate index. Path collisions are handled per `opts`:
    /// either skipped or overwritten.
    ///
    /// All writes go through `write_text`, so the path sandbox,
    /// editable-text gate, and atomic-rename rules apply per file.
    /// One bad contact does not abort the batch; per-file errors
    /// land in the returned `ImportSummary` as `Failed`.
    pub fn import_contacts(
        &self,
        dir: &str,
        contacts: Vec<crate::contacts::Contact>,
        opts: crate::contacts::ImportOpts,
    ) -> Result<crate::contacts::ImportSummary> {
        self.import_contacts_with(dir, contacts, opts, &crate::progress::NoProgress)
    }

    /// `import_contacts` plus a `ProgressCallback`. Fires one
    /// `ProgressStage::Import` event per contact processed (wrote /
    /// overwrote / skipped / failed), with `current` / `total`
    /// counting through the input vec. The CLI's `chan workspace contacts
    /// import` uses this to show live status; the no-arg version is
    /// fine for scripted callers that just want the summary.
    pub fn import_contacts_with(
        &self,
        dir: &str,
        contacts: Vec<crate::contacts::Contact>,
        opts: crate::contacts::ImportOpts,
        progress: &dyn crate::progress::ProgressCallback,
    ) -> Result<crate::contacts::ImportSummary> {
        crate::contacts::import::run(self, dir, contacts, opts, progress)
    }

    /// Rename one path inside the sandbox, rewriting no links (see
    /// `rename_with_link_rewrite`).
    pub fn rename(&self, from: &str, to: &str) -> Result<()> {
        self.fs.rename(from, to)
    }

    /// Copy a regular file or a directory subtree from `from` to `to`,
    /// both workspace-rooted POSIX paths. Unlike `rename` this DUPLICATES:
    /// the source is left untouched and no inbound links are rewritten
    /// (a copy creates new files with their own future identity; the
    /// next reindex picks up whatever links the copies carry).
    ///
    /// Invariants matched to `rename`:
    ///   * Source must be a regular file or a directory; a symlink or
    ///     other special file is refused (`SpecialFile`). Inside a
    ///     subtree copy, any special-file descendant is refused too, so
    ///     a copy can never materialize a symlink/device under the
    ///     workspace.
    ///   * `.chan/`, `.git/`, `.hg/` are skipped inside a subtree copy
    ///     (the same control dirs the walk filter and rename never
    ///     touch); copying them would duplicate VCS / app metadata.
    ///   * Each file write goes through `atomic_write_stream_in` (the same
    ///     atomic + parent-fsync path every user write uses) and honors
    ///     the editable-text UTF-8 gate.
    ///
    /// `to` must NOT already exist (the caller resolves a free name
    /// first via `resolve_free_name` for paste-collision handling).
    ///
    /// Returns the list of created destination paths (workspace-rooted
    /// POSIX), so the server can note them as self-writes and the UI /
    /// graph can react. Sorted for stable diffs.
    pub fn copy(&self, from: &str, to: &str) -> Result<CopyOutcome> {
        self.fs.copy(from, to)
    }

    /// Resolve a non-colliding destination path for pasting `name` into
    /// directory `dest_dir` (workspace-rooted POSIX). If `dest_dir/name` is
    /// free it is returned as-is; otherwise a Finder-style " copy" /
    /// " copy 2" suffix is inserted before the extension until a free
    /// name is found. Used by the server's paste handler so copy AND
    /// cut-into-a-name-collision both resolve to a fresh name rather
    /// than overwriting (we never silently clobber).
    ///
    /// The check is best-effort against the live tree. The copy or rename
    /// that then uses the name commits with a rename that refuses an
    /// existing destination, so a name another writer takes after this
    /// check is kept and the operation is `PathAlreadyExists`; the server's
    /// paste answers that as a conflict rather than retrying.
    pub fn resolve_free_name(&self, dest_dir: &str, name: &str) -> Result<String> {
        self.fs.resolve_free_name(dest_dir, name)
    }

    /// Rename a file or directory and rewrite every inbound link
    /// affected by the move. Atomicity is per-file: the rename is one
    /// filesystem op, then each affected source is rewritten via a
    /// CAS write so concurrent edits surface as a recorded conflict
    /// rather than a silent overwrite. The rename itself stands even
    /// if some rewrites fail; the link-rewrite pass is idempotent and
    /// can be retried later.
    ///
    /// What gets rewritten:
    ///   * `[label](href)` and `![alt](src)` whose normalized target
    ///     (resolved against the source file's pre-rename directory)
    ///     matches an old path that moved.
    ///   * `[[target]]` and `[[target|label]]` wiki links.
    ///   * Sources that were themselves inside the renamed subtree:
    ///     their outgoing relative links may need re-relativization
    ///     even when the target itself did not move, because the
    ///     source's directory changed.
    ///
    /// What does NOT get rewritten:
    ///   * Reference-style links (`[label][ref]` + `[ref]: url`).
    ///   * Bare autolinks (`<https://...>`).
    ///   * Any link with no graph backlink to the moved target. The
    ///     graph is the index of "what points where" and is built by
    ///     `reindex`; a freshly-added link landed since the last
    ///     reindex will not be picked up here. The next reindex pass
    ///     restores accuracy.
    ///
    /// On a stale graph (a freshly-renamed file whose backlinks were
    /// indexed before this call) this method behaves correctly: the
    /// graph still records edges by pre-rename target paths, which is
    /// exactly the lookup key we want.
    pub fn rename_with_link_rewrite(&self, from: &str, to: &str) -> Result<RenameOutcome> {
        self.rename_with_link_rewrite_with(from, to, &crate::progress::NoProgress)
    }

    /// `rename_with_link_rewrite` plus a `ProgressCallback`. One
    /// `ProgressStage::RenameRewrite` event fires per source file
    /// the rewriter visits, with `current` / `total` counting
    /// progress through the sorted source list. The split lets a
    /// directory rename of a 5k-file tree show live status in the
    /// editor instead of looking frozen.
    pub fn rename_with_link_rewrite_with(
        &self,
        from: &str,
        to: &str,
        progress: &dyn crate::progress::ProgressCallback,
    ) -> Result<RenameOutcome> {
        self.rename_with_link_rewrite_with_limit(from, to, progress, fs_ops::LIST_TREE_LIMIT)
    }

    fn rename_with_link_rewrite_with_limit(
        &self,
        from: &str,
        to: &str,
        progress: &dyn crate::progress::ProgressCallback,
        limit: usize,
    ) -> Result<RenameOutcome> {
        use crate::progress::{ProgressEvent, ProgressStage};
        self.fs.preflight_rename(from, to)?;
        // Snapshot mapping BEFORE the rename so the file walker sees
        // the subtree in its old location. Empty mapping is fine
        // (e.g., directory rename with no descendants) and means the
        // rewrite pass is a no-op.
        let from_canon = canonical_posix(from);
        let to_canon = canonical_posix(to);
        let mapping = self.snapshot_rename_mapping(&from_canon, &to_canon, limit)?;

        // Single rename op. From here on the on-disk tree reflects the
        // new layout; the graph is intentionally still stale (rebuilt
        // by the indexer later) and we use that staleness on purpose.
        self.rename(from, to)?;

        if mapping.is_empty() {
            self.rename_log_append(&from_canon, &to_canon);
            return Ok(RenameOutcome {
                renamed: vec![(from_canon, to_canon)],
                rewritten: vec![],
                conflicts: vec![],
            });
        }

        // Effective mapping = prior rename log + this rename. The log
        // captures any moves since the last reindex; combining it with
        // this rename's pairs lets us:
        //   * Translate graph src columns (frozen at last reindex) to
        //     each source's current on-disk location, so a file moved
        //     in a prior rename still gets its outgoing links rewritten
        //     when a later rename touches one of its outgoing targets.
        //   * Translate stale link text whose target moved in a prior
        //     rename to the new current path, so a link that points to
        //     a path no longer on disk still rewrites correctly when
        //     it's brought back into scope by this rename.
        let mut effective: HashMap<String, String> = self.rename_log.lock().unwrap().clone();
        for (old, new) in &mapping {
            redirect(&mut effective, old, new);
        }

        // Wiki-link targets are stored in the graph extensionless
        // (`[[old]]` -> dst "old"), per chan's wiki convention. The
        // markdown rewriter resolves them the same way; `normalize_href`
        // returns the bare stem. Augment the effective mapping with
        // extensionless pairs so both backlinks lookups and the rewrite
        // callback succeed for either form.
        let mut augmented = effective.clone();
        for (old, new) in &effective {
            if let (Some(old_stem), Some(new_stem)) =
                (old.strip_suffix(".md"), new.strip_suffix(".md"))
            {
                augmented.insert(old_stem.to_string(), new_stem.to_string());
            }
        }

        // Collect source files that need a rewrite pass. Two sources of
        // candidates:
        //   1. Backlinks into the (cumulative) renamed set. The graph's
        //      src column is keyed by the path at last-index time; we
        //      translate it through `effective` to find the source's
        //      current on-disk location.
        //   2. Every file that moved in THIS rename. Its outgoing
        //      relative links may need re-relativization because the
        //      source's directory changed, even when the link target
        //      did not move.
        let mut sources_current: HashSet<String> = HashSet::new();
        if let Ok(graph) = self.graph() {
            for old in augmented.keys() {
                if let Ok(edges) = graph.backlinks(old) {
                    for e in edges {
                        let current = effective.get(&e.src).cloned().unwrap_or(e.src);
                        sources_current.insert(current);
                    }
                }
            }
        }
        for new in mapping.values() {
            sources_current.insert(new.clone());
        }

        // Reverse view of this rename's mapping so a source that moved
        // in this op can recover its pre-rename directory for the
        // rewriter's source-dir resolution. Sources that did NOT move
        // in this op fall through to the `unwrap_or` and treat their
        // current dir as the source dir on both sides.
        let inverse_this: HashMap<String, String> = mapping
            .iter()
            .map(|(k, v)| (v.clone(), k.clone()))
            .collect();

        let mut rewritten = Vec::new();
        let mut conflicts = Vec::new();
        let mut sources_sorted: Vec<String> = sources_current.into_iter().collect();
        sources_sorted.sort();
        let total_sources = sources_sorted.len() as u64;
        for (idx, src_current) in sources_sorted.into_iter().enumerate() {
            // Only rewrite markdown-class files (.md / .txt): images,
            // binaries, and arbitrary-text source files can be graph
            // nodes but never carry rewriteable markdown links.
            if !fs_ops::is_indexable_text(&src_current) {
                continue;
            }
            progress.on_progress(ProgressEvent {
                stage: ProgressStage::RenameRewrite,
                current: idx as u64,
                total: total_sources,
                label: Some(src_current.clone()),
                eta_secs: None,
            });
            let (content, stat) = match self.read_text_with_stat(&src_current) {
                Ok(pair) => pair,
                Err(_) => continue,
            };
            let src_old_for_dir = inverse_this
                .get(&src_current)
                .cloned()
                .unwrap_or_else(|| src_current.clone());
            let src_old_dir = parent_dir(&src_old_for_dir);
            let src_new_dir = parent_dir(&src_current);
            let new_content = markdown::links::rewrite_link_targets(&content, |link| {
                rewrite_href_for_move(link, &src_old_dir, &src_new_dir, &augmented)
            });
            if let Some(new_md) = new_content {
                match self.write_text_if_unchanged(&src_current, stat.mtime_ns, None, &new_md) {
                    Ok(()) => rewritten.push(src_current),
                    Err(_) => conflicts.push(src_current),
                }
            }
        }

        // Persist this rename's pairs to the cumulative log so the
        // next rename inside the same reindex window can see through
        // to current locations. The disk sidecar is updated in the
        // same critical section so a crash between the in-memory
        // mutation and the durable write would just drop the last
        // pair (`reindex` would rebuild the graph regardless).
        {
            let mut log = self.rename_log.lock().unwrap();
            for (old, new) in &mapping {
                redirect(&mut log, old, new);
            }
            if let Err(e) = persist_rename_log(&self.paths.graph_dir, &log) {
                tracing::warn!(
                    ?e,
                    "failed to persist rename_log after directory rename; \
                     cross-process chain will rely on reindex to recover",
                );
            }
        }

        let mut renamed: Vec<(String, String)> = mapping.into_iter().collect();
        renamed.sort();
        Ok(RenameOutcome {
            renamed,
            rewritten,
            conflicts,
        })
    }

    /// Append a single pair to the cumulative rename log. Used for
    /// renames that don't go through the directory-snapshot path (e.g.
    /// a file `from` that doesn't exist on disk; rename still fired
    /// and chan-workspace can't know what was on the other side without
    /// re-reading the disk).
    fn rename_log_append(&self, old: &str, new: &str) {
        let mut log = self.rename_log.lock().unwrap();
        redirect(&mut log, old, new);
        // Persist before releasing the mutex so a concurrent reader
        // never sees a divergence between memory and disk. Failure
        // here is logged at warn but does not propagate: the rename
        // already succeeded on the filesystem, the link-rewrite
        // pass already used the (now-updated) in-memory map, and a
        // missed persist degrades to "next process loses cross-call
        // rename memory" -- recoverable via reindex.
        if let Err(e) = persist_rename_log(&self.paths.graph_dir, &log) {
            tracing::warn!(
                ?e,
                "failed to persist rename_log; cross-process chain will rely on reindex to recover",
            );
        }
    }

    /// Pre-rename snapshot of every concrete file under `from`, paired
    /// with its post-rename path. A single file returns its own pair;
    /// directories return one entry per descendant file. The source
    /// subtree's listing budget is checked before anything moves.
    fn snapshot_rename_mapping(
        &self,
        from: &str,
        to: &str,
        limit: usize,
    ) -> Result<HashMap<String, String>> {
        let from_rel = self.rel(from)?;
        let meta = match self.fs.dir().symlink_metadata(&from_rel) {
            Ok(m) => m,
            Err(_) => return Ok(HashMap::new()),
        };
        if meta.is_file() {
            let mut m = HashMap::new();
            m.insert(from.to_string(), to.to_string());
            return Ok(m);
        }
        if !meta.is_dir() {
            return Ok(HashMap::new());
        }
        // Subtree entries stay workspace-relative, including source paths
        // reached through an in-root symlink component.
        let entries = fs_ops::list_tree_prefix_with_limit(
            self.root(),
            &self.root().join(&from_rel),
            limit,
            None,
        )?;
        let prefix = if from.is_empty() {
            String::new()
        } else {
            format!("{from}/")
        };
        let mut out = HashMap::new();
        for e in entries {
            if e.is_dir {
                continue;
            }
            let suffix_opt = if prefix.is_empty() {
                Some(e.path.as_str())
            } else {
                e.path.strip_prefix(&prefix)
            };
            let Some(suffix) = suffix_opt else { continue };
            let new_path = if to.is_empty() {
                suffix.to_string()
            } else {
                format!("{to}/{suffix}")
            };
            out.insert(e.path, new_path);
        }
        Ok(out)
    }

    // ---- search ----

    /// Run a search query against this workspace. Routes through the
    /// hybrid index facade; opens the index lazily on first call.
    /// Scope filtering is applied post-rank: the index doesn't
    /// track scope, so a buffered top-N is fetched and pruned to
    /// the requested limit after the prefix check.
    pub fn search(&self, query: &str, opts: &SearchOpts) -> Result<SearchResult> {
        let limit = if opts.limit == 0 { 50 } else { opts.limit } as usize;
        let fetch = if opts.scope.is_some() {
            limit * 4
        } else {
            limit
        };
        let mut res = self.index()?.search(query, opts.mode, fetch)?;
        if let Some(scope) = &opts.scope {
            res.hits.retain(|h| path_under(&h.path, scope));
        }
        res.hits.truncate(limit);
        Ok(res)
    }

    /// Re-index the whole workspace from scratch: walks the tree,
    /// parses every editable-text file, and rebuilds both the
    /// search index and the graph DB. Synchronous and blocking;
    /// the caller decides whether to spawn a worker. Returns the
    /// search-side build summary; graph-side errors short-circuit
    /// the rebuild.
    ///
    /// `cancel`: if set to true mid-build, the rebuild bails out
    /// with `ChanError::Cancelled`. The graph DB is cleared at the
    /// start so a cancelled rebuild leaves an empty graph (the next
    /// `index_stats()` reports `indexed_docs == 0`, which lets the
    /// server's auto-rebuild trigger re-fire on next boot). The BM25
    /// index is unaffected by cancellation: we never reach the
    /// commit, so tantivy discards every pending write.
    pub fn reindex(&self, cancel: Option<&AtomicBool>) -> Result<BuildSummary> {
        self.reindex_with(cancel, &crate::progress::NoProgress)
    }

    /// Same as `reindex`, but `progress` receives events from both
    /// passes: `ProgressStage::GraphRebuild` while the graph is
    /// being collected and `ProgressStage::IndexFile` /
    /// `ProgressStage::EmbedBatch` while the search index is being
    /// built. Consumers that don't care about progress pass
    /// `&NoProgress`; the no-arg `reindex` does that for them.
    /// A caller holding an `Arc<dyn ProgressCallback>` passes it
    /// deref-coerced to `&dyn ProgressCallback`.
    pub fn reindex_with(
        &self,
        cancel: Option<&AtomicBool>,
        progress: &dyn crate::progress::ProgressCallback,
    ) -> Result<BuildSummary> {
        self.reindex_with_aggression(cancel, progress, SearchAggression::Balanced)
    }

    /// Same as `reindex_with`, with an explicit search indexer
    /// resource profile for the search pass. The graph rebuild stays
    /// unchanged; the aggression level only affects search build
    /// workers, queue depth, embed batching, and server debounce.
    pub fn reindex_with_aggression(
        &self,
        cancel: Option<&AtomicBool>,
        progress: &dyn crate::progress::ProgressCallback,
        aggression: SearchAggression,
    ) -> Result<BuildSummary> {
        let recovery = self.recovery_execution(RecoveryAction::FullRebuild);
        let _serial = self.write_serial.lock().unwrap();
        let policy = self.scope_policy();

        // Graph rebuild walks the tree once for headings + edges.
        // The search facade walks again for chunking + embeddings.
        // Two passes is the trade for a clean separation; per-file
        // I/O cost is trivial against the embedding work.
        //
        // The `rebuild.inprogress` marker spans both passes: it is
        // written before the graph rebuild starts and removed only
        // after the search index commits. A process killed at any
        // point in between leaves the marker on disk, which the
        // next `Workspace::open` promotes into a supervised full rebuild
        // instead of trusting an index that may have skipped its final commit.
        let marker_was_present = self.paths.graph_dir.join(REBUILD_MARKER).exists();
        self.write_rebuild_marker()?;
        if let Err(error) = self.rebuild_graph(cancel, progress, &policy) {
            // A listing over its cap refuses before either store is touched,
            // so the marker goes back to what it was: this pass's own marker
            // would only make the next open run the same refusal again, and
            // one an earlier pass left still means the stores may disagree.
            if matches!(error, ChanError::ListingTooLarge { .. }) && !marker_was_present {
                self.clear_rebuild_marker();
            }
            return Err(error);
        }
        let index = self.index()?;
        // Push the EFFECTIVE filter (global baseline unioned with this
        // workspace's `excluded_dirs` additions) to the index facade so the
        // walk under `build_all` agrees with the graph rebuild on which
        // subtrees to skip. Re-derived here, so a blocklist edit + reindex
        // re-walks against the new set without mutating the shared snapshot.
        index.set_scope_policy(policy);
        // Snapshot the vector epoch BEFORE reading the opt-in flag. A disable
        // flips the flag then bumps the epoch (clear_vectors), so sampling the
        // epoch first guarantees a build that read a stale `true` still observes
        // the bump via its in-build guards and drops the vectors, closing the
        // TOCTOU between the flag read and the build's epoch snapshot.
        // `unwrap_or(false)` fails safe: a dashboard read error yields a
        // BM25-only build, never an accidental embed. When opted in, bypass the
        // file cap so the whole tree embeds rather than falling back to
        // BM25-only above `EMBED_FILE_CAP`.
        let guard_epoch = index.vectors_epoch();
        let include_vectors = self.semantic_enabled().unwrap_or(false);
        let summary = index
            .build_all(
                BuildOptions {
                    include_vectors,
                    aggression,
                    ignore_embed_cap: include_vectors,
                    guard_epoch: Some(guard_epoch),
                },
                progress,
                cancel,
            )
            .map_err(|e| match e {
                crate::index::IndexError::Cancelled => ChanError::Cancelled,
                other => other.into(),
            })?;
        // Every rebuild caller passes here, and several drop the summary, so
        // the skipped files and the index's own failures are named in the log
        // on this thread, apart from each other. A file that vanished during
        // the walk is ordinary churn, not a warning.
        for (rel, error) in &summary.skipped {
            if error.kind() == std::io::ErrorKind::NotFound {
                tracing::debug!(path = %rel, %error, "reindex: source vanished during the read");
            } else {
                tracing::warn!(path = %rel, %error, "reindex: skipped unreadable source file");
            }
        }
        for (rel, error) in &summary.errors {
            tracing::warn!(path = %rel, %error, "reindex: failed to index file");
        }
        self.clear_rebuild_marker();
        // Sidecar drafts are excluded from BM25 and the content graph
        // until promotion. The main walk covers only the user root.
        // Drop the cumulative rename log: the freshly-rebuilt graph
        // already reflects every current path, so any prior in-process
        // translation is now a no-op (and would be wrong if the user
        // re-creates a file at a path we'd previously redirected).
        // Clear the in-memory map and remove the persisted sidecar in
        // the same critical section so a concurrent reader can't see
        // an empty map while the file still claims entries (or vice
        // versa).
        {
            let mut log = self.rename_log.lock().unwrap();
            log.clear();
            let path = self.paths.graph_dir.join(RENAME_LOG_FILE);
            if let Err(e) = std::fs::remove_file(&path) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(
                        path = %path.display(),
                        ?e,
                        "failed to remove persisted rename_log after reindex",
                    );
                }
            }
        }
        recovery.complete()?;
        Ok(summary)
    }

    /// Execute one full-rebuild pass already claimed from the recovery
    /// coordinator. The caller owns the matching `finish_recovery` call.
    pub fn run_full_rebuild_pass(
        &self,
        pass: RecoveryPass,
        cancel: Option<&AtomicBool>,
        progress: &dyn crate::progress::ProgressCallback,
        aggression: SearchAggression,
    ) -> Result<BuildSummary> {
        if pass.action != RecoveryAction::FullRebuild || self.recovery_status().active != Some(pass)
        {
            return Err(ChanError::Io(format!(
                "full rebuild pass is not active: generation {}",
                pass.generation.get()
            )));
        }
        self.reindex_with_aggression(cancel, progress, aggression)
    }

    /// Stamp `paths.graph_dir/rebuild.inprogress`. Atomic write so a
    /// crash during marker creation never leaves a half-written file
    /// that would confuse the next open. The file body carries the
    /// unix timestamp so a stuck marker can be diagnosed against the
    /// workspace's modification history; we don't read the contents on
    /// open (existence is the signal).
    fn write_rebuild_marker(&self) -> Result<()> {
        std::fs::create_dir_all(&self.paths.graph_dir)?;
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let body = format!("started_at = {ts}\n");
        fs_ops::atomic_write(&self.paths.graph_dir.join(REBUILD_MARKER), body.as_bytes())
    }

    /// Remove the marker. Best-effort: a stuck marker is harmless
    /// (next open just re-triggers the rebuild), so a remove failure
    /// here is logged but doesn't fail the reindex.
    fn clear_rebuild_marker(&self) {
        let path = self.paths.graph_dir.join(REBUILD_MARKER);
        if let Err(e) = std::fs::remove_file(&path) {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(
                    path = %path.display(),
                    error = %e,
                    "failed to clear rebuild.inprogress marker; \
                     next open will still re-trigger the rebuild",
                );
            }
        }
    }

    fn rebuild_graph(
        &self,
        cancel: Option<&AtomicBool>,
        progress: &dyn crate::progress::ProgressCallback,
        policy: &fs_ops::IndexScopePolicy,
    ) -> Result<()> {
        use crate::progress::{eta_secs_from, ProgressEvent, ProgressStage};
        #[cfg(test)]
        open_rebuild_probe(self, cancel);
        // Staged-and-swap: parse each file straight into sqlite
        // staging tables, then atomically swap them into the live
        // tables at the end. The staging rows are committed
        // per-file by the writer, so a mid-rebuild crash leaves a
        // durable parse cursor (MAX(rel_path) in staging_nodes).
        // The next reindex reads the cursor and resumes the walk
        // past it, skipping the redo of every already-staged file.
        // The swap is the only point where live tables are
        // mutated, so the previously-committed graph stays visible
        // to readers (autocomplete, backlinks) for the entire
        // duration of the rebuild and atomically flips to the new
        // shape at the end.
        let graph = self.graph()?;
        // Effective filter = global baseline + this workspace's blocklist
        // additions, so the graph rebuild skips the same subtrees the index
        // build does (both re-derive it per reindex). Only the files the
        // index reads are listed, and the cap counts those, so a tree of
        // directories and files the index never reads does not fail it.
        #[cfg(any(test, feature = "test-hooks"))]
        let limit = listing_limit_test_hooks::rebuild_listing_limit(self);
        #[cfg(not(any(test, feature = "test-hooks")))]
        let limit = fs_ops::LIST_TREE_LIMIT;
        let mut entries = fs_ops::list_indexable_files(self.root(), policy, limit, cancel)?;
        // In path order: a pass cut short has then staged every file up to
        // its cursor, the greatest staged path, which the resume skip below
        // relies on. A directory read hands its entries in no such order.
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        // Only Markdown files become graph documents. Plain text gets stat
        // rows for reconcile, replaced atomically with the staged graph.
        let total: u64 = entries
            .iter()
            .filter(|e| !e.is_dir && fs_ops::is_markdown_file(&e.path))
            .count() as u64;

        // Resume-or-fresh decision. A non-empty cursor means a
        // prior reindex crashed mid-parse and left staged rows;
        // those represent honest parse output for the files at or
        // below the cursor and should not be redone. We do
        // sanitize against the current disk file set so a file
        // that was staged but has since been deleted from disk
        // gets purged from staging before the swap.
        let initial_cursor: Option<String> = graph.staging_cursor()?;
        if initial_cursor.is_some() {
            tracing::info!(
                cursor = ?initial_cursor,
                "rebuild_graph: resuming from staged cursor",
            );
            let live: std::collections::HashMap<String, (Option<i64>, Option<i64>)> = entries
                .iter()
                .filter(|e| !e.is_dir && fs_ops::is_markdown_file(&e.path))
                .map(|e| (e.path.clone(), (e.mtime, Some(e.size as i64))))
                .collect();
            let purged = graph.sanitize_staging_against_live(&live, true)?;
            if purged > 0 {
                tracing::info!(
                    purged,
                    "rebuild_graph: removed staged rows stale against disk",
                );
            }
        } else {
            // Belt-and-braces clear in the fresh path: in
            // principle staging is already empty when cursor
            // is None, but a previous swap that committed live
            // but failed to clear staging would leave junk.
            // Cheap to run unconditionally on the no-resume
            // path.
            graph.clear_staging()?;
        }
        // Re-read the cursor AFTER sanitize so the skip below
        // uses the post-purge value. Sanitize can move the cursor
        // backwards (or to None) by deleting the tail of staged
        // rows, and using the pre-sanitize value would cause the
        // walk to skip past files that are no longer represented
        // in staging.
        let cursor: Option<String> = graph.staging_cursor()?;

        let mut seen: u64 = 0;
        let mut text_files = Vec::new();
        let started = std::time::Instant::now();
        for e in &entries {
            if let Some(c) = cancel {
                if c.load(Ordering::Relaxed) {
                    return Err(ChanError::Cancelled);
                }
            }
            if e.is_dir || !fs_ops::is_indexable_text(&e.path) {
                continue;
            }
            if !fs_ops::is_markdown_file(&e.path) {
                if self.read_text(&e.path).is_ok() {
                    text_files.push((e.path.clone(), e.mtime, Some(size_to_i64(e.size))));
                }
                continue;
            }
            // Resume skip: the listing is in path order, so a
            // less-or-equal comparison against the cursor matches
            // every file already staged in a prior session.
            if let Some(c) = cursor.as_deref() {
                if e.path.as_str() <= c {
                    seen += 1;
                    continue;
                }
            }
            progress.on_progress(ProgressEvent {
                stage: ProgressStage::GraphRebuild,
                current: seen,
                total,
                label: Some(e.path.clone()),
                eta_secs: eta_secs_from(started, seen, total),
            });
            seen += 1;
            #[cfg(test)]
            derived_state_read_probe(self, &e.path);
            let content = match self.read_text(&e.path) {
                Ok(s) => s,
                Err(_) => continue,
            };
            let (title, node_kind, headings, edges, emails, aliases) =
                parse_for_graph(&e.path, &content);
            let fg = crate::graph::FileGraph {
                rel: e.path.as_str(),
                title: title.as_deref(),
                mtime: e.mtime,
                size: Some(size_to_i64(e.size)),
                node_kind,
                edges: &edges,
                headings: &headings,
                emails: emails.as_deref(),
                aliases: aliases.as_deref(),
            };
            graph.stage_file(&fg)?;
        }
        if let Some(c) = cancel {
            if c.load(Ordering::Relaxed) {
                return Err(ChanError::Cancelled);
            }
        }
        // Swap staging into the live tables in one atomic txn.
        // Past this commit the previous live state is gone and the
        // new one is visible to readers.
        graph.swap_staging_with_text_files(&text_files)?;
        Ok(())
    }

    /// How many BM25 chunks are currently in the search index.
    /// Lazily opens the index on first call.
    pub fn num_indexed(&self) -> Result<u64> {
        Ok(self.index()?.stats().indexed_docs)
    }

    /// Snapshot of the search index. Used by the server's status
    /// endpoint.
    pub fn index_stats(&self) -> Result<crate::index::IndexStats> {
        Ok(self.index()?.stats())
    }

    /// Sorted workspace-relative file paths currently known to the
    /// persisted full-text index.
    pub fn indexed_paths(&self) -> Result<Vec<String>> {
        Ok(self.index()?.known_paths()?)
    }

    fn dashboard_lock(&self) -> Result<std::sync::MutexGuard<'_, ()>> {
        self.dashboard_serial
            .lock()
            .map_err(|_| ChanError::Io("dashboard config lock poisoned".into()))
    }

    /// Load one coherent dashboard snapshot. The config remains disk-backed,
    /// but snapshots share the same boundary as updates so a reader cannot
    /// observe an update between individual fields.
    pub fn dashboard_snapshot(&self) -> Result<DashboardConfig> {
        let _serial = self.dashboard_lock()?;
        dashboard::load(&self.paths.root)
    }

    /// Apply `mutate` to the dashboard config and persist it only when the
    /// closure reports a change (so the toggles stay idempotent -- re-setting
    /// the current value writes nothing). The lock covers load through durable
    /// publication, so concurrent disjoint changes compose instead of replacing
    /// fields from a stale snapshot.
    fn update_dashboard(
        &self,
        mutate: impl FnOnce(&mut DashboardConfig) -> bool,
    ) -> Result<DashboardConfig> {
        let _serial = self.dashboard_lock()?;
        let mut cfg = dashboard::load(&self.paths.root)?;
        if mutate(&mut cfg) {
            dashboard::save(&self.paths.root, &cfg)?;
        }
        Ok(cfg)
    }

    /// Read the per-workspace Hybrid-search preference.
    /// Mirrors `DashboardConfig::semantic_enabled`; default-false on a
    /// workspace that has never set it via the CLI / API.
    /// Query-path callers consult this when no explicit `Mode` is
    /// passed.
    pub fn semantic_enabled(&self) -> Result<bool> {
        Ok(self.dashboard_snapshot()?.semantic_enabled)
    }

    /// Flip the per-workspace Hybrid-search preference.
    /// Enabling just persists the flag (the server's indexer rebuilds the
    /// vectors); disabling is destructive: it bins the vector store so a later
    /// re-enable rebuilds from scratch, mirroring `set_reports_enabled` dropping
    /// `report.jsonl`. The `chan workspace index enable-semantic` /
    /// `disable-semantic` CLI and the `/api/index/semantic/{enable,disable}`
    /// endpoints both route here; the change persists to `<root>/dashboard.toml`
    /// so a `chan serve` restart honours it.
    pub fn set_semantic_enabled(&self, enabled: bool) -> Result<()> {
        self.update_dashboard(|cfg| replace_if_changed(&mut cfg.semantic_enabled, enabled))?;
        if !enabled {
            // Opting out bins the vectors so a later re-enable rebuilds from
            // scratch. Best-effort: BM25 is untouched, and a wipe error logs and
            // proceeds rather than failing the toggle. The vector epoch (see
            // `Index::clear_vectors`) stops an embed pass that races this wipe
            // from leaving orphan shards, so only an outright filesystem wipe
            // failure (rare, logged) can leave vectors on disk while disabled.
            if let Err(e) = self.clear_semantic_index() {
                tracing::warn!(
                    error = %e,
                    "set_semantic_enabled(false): failed to clear vector store"
                );
            }
        }
        Ok(())
    }

    /// Read the configured embedding model id from the
    /// per-workspace index config. Used by the resolver so the model
    /// name flows through the same source as `set_model`.
    pub fn semantic_model(&self) -> Result<String> {
        Ok(self.index()?.config().model)
    }

    /// Why the workspace's model stands in for one it named that chan does
    /// not offer, for Settings and the CLI; `None` when nothing was replaced.
    pub fn semantic_model_note(&self) -> Result<Option<String>> {
        Ok(self.index()?.config().model_note())
    }

    /// Persist the per-workspace embedding model.
    /// The index layer validates the curated model id, clears stale
    /// vector metadata, and preserves BM25.
    pub fn set_semantic_model(&self, model: &str) -> Result<()> {
        self.index()?.set_model(model.to_owned())?;
        Ok(())
    }

    /// Bin the semantic vector store, leaving BM25 intact. Delegates to
    /// `Index::clear_vectors`. Called by the semantic-search disable path so a
    /// re-enable rebuilds vectors from scratch.
    pub fn clear_semantic_index(&self) -> Result<()> {
        self.index()?.clear_vectors()?;
        Ok(())
    }

    /// Read the per-workspace chan-report opt-in flag.
    /// Mirrors `DashboardConfig::reports_enabled`; default-TRUE for a brand-new
    /// workspace (reports on by default), while an
    /// existing workspace keeps its persisted value. Consumers gate
    /// `Workspace::report()` initialization + the per-workspace
    /// language-graph layer on this flag.
    pub fn reports_enabled(&self) -> Result<bool> {
        Ok(self.dashboard_snapshot()?.reports_enabled)
    }

    /// Flip the per-workspace chan-report opt-in.
    /// Idempotent on re-set. Enabling triggers a lazy
    /// initialization the next time `Workspace::report()` is called
    /// (no eager scan here so a flip from CLI returns fast);
    /// disabling is destructive -- drops the persisted
    /// `report.jsonl` so re-enabling later triggers a fresh
    /// scan. Mirrors `set_semantic_enabled`'s shape.
    pub fn set_reports_enabled(&self, enabled: bool) -> Result<()> {
        self.update_dashboard(|cfg| replace_if_changed(&mut cfg.reports_enabled, enabled))?;
        if !enabled {
            // Drop the persisted JSONL so a re-enable later
            // starts from a fresh scan. Best-effort: a missing
            // file is the desired state; any other error logs +
            // proceeds (next flush would overwrite anyway).
            let jsonl = self.paths.report.clone();
            match std::fs::remove_file(&jsonl) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => tracing::warn!(
                    error = %e,
                    path = %jsonl.display(),
                    "set_reports_enabled(false): failed to drop report jsonl"
                ),
            }
        }
        Ok(())
    }

    /// The global machine-wide directory blocklist baseline (the
    /// `Registry::index_excluded_dirs` snapshot this workspace opened with),
    /// read-only here. The per-workspace CRUD only edits the additions; this
    /// is surfaced so the UI can show the baseline it sits on top of.
    pub fn global_excluded_dirs(&self) -> Vec<String> {
        self.walk_filter.excluded_dir_names.clone()
    }

    /// This workspace's own blocklist ADDITIONS (the editable set), on top of
    /// the global baseline.
    pub fn excluded_dirs(&self) -> Result<Vec<String>> {
        Ok(self.index()?.config().excluded_dirs)
    }

    /// The effective blocklist applied to this workspace's index + graph walk:
    /// union(global baseline, per-workspace additions). What the reindex walk
    /// actually skips.
    pub fn effective_excluded_dirs(&self) -> Result<Vec<String>> {
        Ok(self.scope_policy().configured().excluded_dir_names.clone())
    }

    /// Replace this workspace's blocklist additions. Persists the set, swaps
    /// one new generated scope, requests reconciliation, and synchronously
    /// rescans a warm report. Async callers must offload this entire call,
    /// including its serialized config write. Names are stored as given;
    /// matching is
    /// case-insensitive basename-at-any-depth, so the caller normalizes
    /// (trim / drop blanks / reject path separators / lower-case + dedupe).
    pub fn set_excluded_dirs(&self, dirs: Vec<String>) -> Result<()> {
        let _serial = self.write_serial.lock().unwrap();
        if self.excluded_dirs()? == dirs {
            return Ok(());
        }
        self.index()?.set_excluded_dirs(dirs)?;
        let mut configured = self.walk_filter.excluded_dir_names.clone();
        configured.extend(self.index()?.config().excluded_dirs);
        let policy = {
            let mut current = self.scope_policy.write().unwrap();
            let generation = self.request_policy_recovery(RecoveryAction::Reconcile);
            let policy = Arc::new(fs_ops::IndexScopePolicy::new(
                self.root().to_path_buf(),
                generation,
                fs_ops::WalkFilter::new(configured),
            )?);
            *current = Arc::clone(&policy);
            policy
        };
        if let Some(report) = self.report.get() {
            report.replace_policy(self.root(), policy, None)?;
        }
        Ok(())
    }

    /// Rebuild the generated scope after a repository-ignore file changed.
    ///
    /// Runs from the watcher fan-out, long after the startup worker has gone,
    /// so the pass it parks converges only because `request_policy_recovery`
    /// announces it to the installed driver.
    fn refresh_repository_scope(&self) -> Result<()> {
        let mut current = self.scope_policy.write().unwrap();
        let configured = current.configured().clone();
        let generation = self.request_policy_recovery(RecoveryAction::Reconcile);
        *current = Arc::new(fs_ops::IndexScopePolicy::new(
            self.root().to_path_buf(),
            generation,
            configured,
        )?);
        Ok(())
    }

    /// Read the per-workspace screensaver-enabled flag.
    /// Default-false on workspaces that pre-date the field; SPA arms
    /// the overlay state machine when true.
    pub fn screensaver_enabled(&self) -> Result<bool> {
        Ok(self.dashboard_snapshot()?.screensaver_enabled)
    }

    /// Flip the per-workspace screensaver-enabled flag.
    /// Idempotent. No filesystem side effects (unlike
    /// `set_reports_enabled`'s jsonl drop) -- the overlay state
    /// lives entirely client-side; this just persists the toggle.
    pub fn set_screensaver_enabled(&self, enabled: bool) -> Result<()> {
        self.update_dashboard(|cfg| replace_if_changed(&mut cfg.screensaver_enabled, enabled))
            .map(|_| ())
    }

    /// Read the idle window (seconds) before the
    /// SPA arms the overlay. Default 300.
    pub fn screensaver_timeout_secs(&self) -> Result<u32> {
        Ok(self.dashboard_snapshot()?.screensaver_timeout_secs)
    }

    /// Persist the idle window. SPA enforces a
    /// minimum + maximum client-side; chan-workspace stores whatever
    /// value lands.
    pub fn set_screensaver_timeout_secs(&self, secs: u32) -> Result<()> {
        self.update_dashboard(|cfg| replace_if_changed(&mut cfg.screensaver_timeout_secs, secs))
            .map(|_| ())
    }

    /// Read the persisted visual theme. Default
    /// plain on workspaces that pre-date the field.
    pub fn screensaver_theme(&self) -> Result<ScreensaverTheme> {
        Ok(self.dashboard_snapshot()?.screensaver_theme)
    }

    /// Persist the visual theme.
    pub fn set_screensaver_theme(&self, theme: ScreensaverTheme) -> Result<()> {
        self.update_dashboard(|cfg| replace_if_changed(&mut cfg.screensaver_theme, theme))
            .map(|_| ())
    }

    /// Atomically apply the optional screensaver state fields and return the
    /// resulting dashboard snapshot. Callers validate values before entering
    /// this core persistence boundary.
    pub fn update_screensaver(
        &self,
        enabled: Option<bool>,
        timeout_secs: Option<u32>,
        theme: Option<ScreensaverTheme>,
    ) -> Result<DashboardConfig> {
        self.update_dashboard(|cfg| {
            let mut changed = false;
            if let Some(enabled) = enabled {
                changed |= cfg.screensaver_enabled != enabled;
                cfg.screensaver_enabled = enabled;
            }
            if let Some(timeout_secs) = timeout_secs {
                changed |= cfg.screensaver_timeout_secs != timeout_secs;
                cfg.screensaver_timeout_secs = timeout_secs;
            }
            if let Some(theme) = theme {
                changed |= cfg.screensaver_theme != theme;
                cfg.screensaver_theme = theme;
            }
            changed
        })
    }

    /// Read the persisted PIN hash. `None` means no
    /// PIN is set. The hash bytes themselves NEVER leave the
    /// server in plaintext -- the `/api/screensaver/state` endpoint
    /// reports `pin_set: bool` and the verify endpoint compares
    /// bytes server-side. This getter is for the chan-server route
    /// + tests only.
    pub fn screensaver_pin_hash(&self) -> Result<Option<Vec<u8>>> {
        Ok(self.dashboard_snapshot()?.screensaver_pin_hash)
    }

    /// Persist or clear the PIN hash. `Some(bytes)`
    /// stores them verbatim (SPA does PBKDF2 client-side);
    /// `None` clears the PIN.
    pub fn set_screensaver_pin_hash(&self, hash: Option<Vec<u8>>) -> Result<()> {
        self.update_dashboard(|cfg| replace_if_changed(&mut cfg.screensaver_pin_hash, hash))
            .map(|_| ())
    }

    /// BOOT entry-point. Consumers call this after
    /// `Workspace::open` to kick off the optional indexing layers
    /// (semantic + reports) per the persisted feature flags. The
    /// baseline BM25 + graph + watcher path runs regardless; this
    /// is purely the optional-layer activation. Idempotent -- a
    /// second call is a no-op when the layers are already
    /// initialized. Errors during one layer don't block the
    /// other.
    pub fn boot(&self) -> Result<()> {
        let reports_enabled = self
            .dashboard_snapshot()
            .map(|config| config.reports_enabled)
            .unwrap_or(false);
        if reports_enabled {
            // Lazy initialization: `report_state()` constructs
            // `ReportState`, runs the initial scan if no JSONL
            // is persisted, and primes the watcher fanout. A
            // subsequent `Workspace::report()` consumes the same
            // OnceLock'd state.
            if let Err(e) = self.report_state() {
                tracing::warn!(
                    error = %e,
                    "boot: report_state initialization failed"
                );
            }
        }
        // Semantic-search initialization is already lazy through
        // the index() accessor; no separate boot step needed
        // here. The flag is consulted at query time by
        // `Workspace::search` to decide whether to engage Hybrid
        // mode.
        Ok(())
    }

    /// Re-index a single file, returning source read failures as errors.
    /// Callers that can skip unreadable files use
    /// [`Self::index_file_or_source_error`] to distinguish those failures
    /// from derived-state failures.
    ///
    /// Journal-bracketed: the call records a `PendingOp::Index`
    /// entry for `rel` before touching either backend and removes
    /// it after both commit. A crash mid-call leaves the entry on
    /// disk; the next `Workspace::open` schedules replay and exposes
    /// `needs_replay_writes()` while it remains outstanding.
    pub fn index_file(&self, rel: &str) -> Result<()> {
        match self.index_file_or_source_error(rel)? {
            None => Ok(()),
            Some(error) => Err(error),
        }
    }

    /// Re-index one file, preserving source failures separately from
    /// failures of the graph, search index or pending-writes journal.
    ///
    /// `Ok(None)` applies the file or declines it by extension, scope or
    /// size. `Ok(Some(error))` means its source could not be read or decoded
    /// and journaled cleanup succeeded: text that is not Markdown and does
    /// not decode keeps a stat stamp with no content entry, and any other
    /// failed read forgets the file. `Err(error)` means derived-state
    /// maintenance failed, including cleanup after a failed source read. All
    /// mutations hold `write_serial`.
    pub fn index_file_or_source_error(&self, rel: &str) -> Result<Option<ChanError>> {
        // Watcher-driven indexing sees ordinary saves through this public
        // entry point. Decline oversized included text before taking the
        // workspace mutation lock so it cannot stall unrelated derived-state
        // work. The helper repeats the gate for lock-owning callers
        // and for growth between this stat and lock acquisition.
        if fs_ops::is_indexable_text(rel)
            && self.scope_policy().includes(rel, false)
            && self
                .stat(rel)
                .is_ok_and(|stat| !stat.is_dir && stat.size > TEXT_WRITE_LIMIT)
        {
            return Ok(None);
        }
        let _serial = self.write_serial.lock().unwrap();
        self.index_file_serial_or_source_error(rel)
    }

    /// Index under the mutation lock with the two failure kinds held apart.
    ///
    /// `Ok(None)` indexed the file, or declined it by extension,
    /// scope or size, which are not failures. `Ok(Some(error))` could
    /// not read the user's own file: it is not valid UTF-8, the
    /// process cannot open it, or it vanished under the caller's
    /// walk. `Err` is the graph, the search index or the journal
    /// failing, which skipping one file does not fix.
    ///
    /// A recovery pass needs that split. Aborting the pass on one
    /// unreadable note leaves every file after it in the walk
    /// unindexed and re-parks the pass, and the driver then re-walks
    /// the whole tree and fails again with no cooldown. A failed read
    /// also settles this file's journal entry: a non-Markdown text file
    /// whose bytes do not decode is recorded as seen at its stat, and
    /// any other failure degrades the entry to a forget, so a file that
    /// can never be read stops seeding a failing Replay pass on every
    /// open and a reconcile does not read it again on every pass.
    fn index_file_serial_or_source_error(&self, rel: &str) -> Result<Option<ChanError>> {
        if !fs_ops::is_indexable_text(rel) {
            return Ok(None);
        }
        if !self.scope_policy().includes(rel, false) {
            self.forget_file_serial(rel)?;
            return Ok(None);
        }
        let stat = self.stat(rel).ok();
        if stat
            .as_ref()
            .is_some_and(|stat| !stat.is_dir && stat.size > TEXT_WRITE_LIMIT)
        {
            return Ok(None);
        }
        self.journal_record(rel, PendingOp::Index)?;
        // Stat BEFORE read. If a concurrent writer lands between the
        // two calls, the graph then holds the older (mtime, size)
        // tuple alongside the newer content; reconcile compares the
        // stamped tuple against the live stat on its next pass and
        // catches the drift. The opposite order (read-then-stat)
        // would stamp the post-write (mtime, size) onto the pre-write
        // content, leaving graph.stat == disk.stat and the drift
        // invisible to reconcile.
        #[cfg(test)]
        index_file_between_stat_and_read_hook();
        #[cfg(test)]
        derived_state_read_probe(self, rel);
        let content = match self.read_text(rel) {
            Ok(content) => content,
            Err(error) => {
                // The journal entry says "index this rel", and that
                // can never succeed while the file reads back as
                // garbage or not at all. Text that does not decode is
                // recorded as seen, which is what keeps reconcile from
                // reading it again on every pass. Anything else
                // degrades to a forget so graph and index agree the
                // file is not indexed, and so the entry stops seeding
                // a Replay pass that dies here on every open.
                let recorded = !fs_ops::is_markdown_file(rel)
                    && self.record_undecodable_text_serial(rel, stat.as_ref())?;
                if !recorded {
                    self.forget_file_serial(rel)?;
                }
                return Ok(Some(error));
            }
        };
        let result = self.index_file_inner(rel, stat, &content);
        if result.is_ok() {
            self.journal_clear_one(rel)?;
        }
        result.map(|()| None)
    }

    /// Record a non-Markdown text file whose bytes do not decode as
    /// UTF-8: a stat row at `stat`, marked as putting nothing in the
    /// index, with any entry a decodable earlier version left in the
    /// index dropped and the journal entry cleared. Reconcile then
    /// treats the file as seen until it changes on disk. Returns false,
    /// having recorded nothing, when the bytes cannot be read or do
    /// decode: a file the process cannot open keeps the forget path,
    /// because a chmod that fixes it does not change its stat.
    ///
    /// `read_text` folds the decode failure into an untyped I/O error,
    /// so the bytes are read once more to tell the two apart. That
    /// costs one extra bounded read on the pass that records the file.
    fn record_undecodable_text_serial(&self, rel: &str, stat: Option<&FileStat>) -> Result<bool> {
        let decodes = match self.read(rel) {
            Ok(bytes) => std::str::from_utf8(&bytes).is_ok(),
            Err(_) => return Ok(false),
        };
        if decodes {
            return Ok(false);
        }
        let mtime = stat.and_then(|s| s.mtime);
        let size = stat.map(|s| size_to_i64(s.size));
        let graph = self.graph()?;
        graph.stamp_text_file(rel, mtime, size)?;
        graph.mark_no_index_entry(rel)?;
        self.index()?.forget(rel)?;
        self.journal_clear_one(rel)?;
        Ok(true)
    }

    fn index_file_inner(&self, rel: &str, stat: Option<FileStat>, content: &str) -> Result<()> {
        let mtime = stat.as_ref().and_then(|s| s.mtime);
        let size = stat.as_ref().map(|s| size_to_i64(s.size));
        // Graph first, then search index. The graph is what the
        // editor consults for backlinks and link-autocomplete on
        // every keystroke; a stale graph is the more user-visible
        // failure mode. The search index is queried explicitly and
        // a stale BM25 row gets corrected on the next save or
        // rebuild. If graph succeeds and index_one fails, the
        // resulting drift is "search slightly stale", which the
        // user is less likely to notice and can recover via the
        // server's auto-rebuild trigger. The opposite ordering
        // (search-then-graph) made backlinks the silent victim.
        // The journal entry covers either ordering: the replay
        // path re-runs both so an asymmetric crash converges.
        //
        // Graph is Markdown-only: only `.md` becomes a document node.
        // Plain text has a separate stat row for reconcile. Its outgoing
        // graph data is removed; other notes still own links pointing to it.
        if fs_ops::is_markdown_file(rel) {
            let (title, node_kind, headings, edges, emails, aliases) =
                parse_for_graph(rel, content);
            self.graph()?.replace_file(FileRecord {
                rel,
                title: title.as_deref(),
                mtime,
                size,
                node_kind,
                outgoing: &edges,
                headings: &headings,
                emails: emails.as_deref(),
                aliases: aliases.as_deref(),
            })?;
        } else {
            self.graph()?.stamp_text_file(rel, mtime, size)?;
        }
        #[cfg(test)]
        index_commit_pause_for_test(self);
        // Hand the already-read content to the index so the read goes through
        // the Workspace sandbox exactly once. Snapshot the vector epoch BEFORE
        // reading the opt-in so a disable that races this save is reconciled by
        // index_one's post-write check even if we read a stale `true`. Embed
        // only when opted in; fail-safe to no-embed on a dashboard read error.
        let index = self.index()?;
        let guard_epoch = index.vectors_epoch();
        let include_vectors = self.semantic_enabled().unwrap_or(false);
        let chunks = index.index_one(rel, content, include_vectors, guard_epoch)?;
        if chunks == 0 {
            // The graph row says "seen at this stat" and nothing more.
            // Without the mark, reconcile would read the file on every
            // pass to learn that the index holds nothing for it.
            self.graph()?.mark_no_index_entry(rel)?;
        }
        Ok(())
    }

    /// Link-autocomplete lookup. Pass-through to
    /// `GraphView::link_targets`. The editor's `[[` typeahead binds
    /// to this: an empty `q` returns recent files; a non-empty `q`
    /// returns ranked file + heading matches. See `GraphView::link_targets`
    /// for the ranking and case-folding rules.
    pub fn link_targets(&self, q: &str, limit: u32) -> Result<Vec<crate::graph::LinkTarget>> {
        self.graph()?.link_targets(q, limit)
    }

    /// Resolve a wiki-link target string to an existing workspace
    /// file. The graph stores link dst nodes verbatim from
    /// markdown (e.g. `[[recipes/pasta]]` -> `dst="recipes/pasta"`),
    /// so backlinks queries match the stored form. Consumers that
    /// want to navigate to or read the actual file (the editor's
    /// click-on-link, or an MCP `read_file` call given a wiki target)
    /// call this to find the real path.
    ///
    /// Algorithm:
    ///   1. Split off `#anchor` (everything after the first `#`).
    ///      An empty anchor (target ends in `#`) becomes None.
    ///   2. Try `path.md`, then `path.txt`, then the exact `path`
    ///      (rare case: a file with no extension that matches by
    ///      name). Return the first hit as a regular file.
    ///   3. None when no candidate exists.
    ///
    /// Anchor strings are passed through unchanged; chan-workspace
    /// doesn't validate them against the file's headings (callers
    /// can do that via `GraphView::headings_of`).
    pub fn resolve_link(&self, target: &str) -> Option<ResolvedLink> {
        if target.is_empty() {
            return None;
        }
        let (path, anchor) = match target.split_once('#') {
            Some((p, a)) if !a.is_empty() => (p, Some(a.to_string())),
            // Trailing `#` (empty anchor): strip it; path is the
            // prefix, anchor None.
            Some((p, _)) => (p, None),
            None => (target, None),
        };
        if path.is_empty() {
            return None;
        }
        for candidate in [
            format!("{path}.md"),
            format!("{path}.txt"),
            path.to_string(),
        ] {
            if self.exists(&candidate) {
                // Best-effort kind lookup against the graph. If the
                // graph isn't open yet, the row is missing (file
                // indexed after this resolve, or never indexed), or
                // the query fails for any reason, fall back to
                // `File` so the caller still gets a resolution.
                // Kind-aware rendering is a hint, not a contract.
                let kind = self
                    .graph()
                    .ok()
                    .and_then(|g| g.node_kind(&candidate).ok().flatten())
                    .unwrap_or_default();
                return Some(ResolvedLink {
                    path: candidate,
                    anchor,
                    kind,
                    is_dir: false,
                });
            }
        }
        // A link that points at a directory resolves to the folder
        // itself; the caller opens it in the file browser rather than the
        // editor. Kind is irrelevant here (directories are not graph
        // nodes), so it keeps its default.
        if self.is_dir(path) {
            return Some(ResolvedLink {
                path: path.to_string(),
                anchor,
                kind: crate::graph::NodeKind::default(),
                is_dir: true,
            });
        }
        None
    }

    /// Drop a single file from the search index and graph. Used
    /// when the watcher reports a deletion.
    ///
    /// Graph first, search second, mirroring `index_file`. If the
    /// graph delete succeeds and the search delete fails, queries
    /// surface a "ghost" search hit pointing at a missing file; the
    /// caller then asks `Workspace::read` and gets `NotFound`, which is
    /// recoverable. The reverse ordering (search-then-graph) would,
    /// on a failure or crash between the two steps, leave the
    /// forgotten file's own node and outgoing edges in the graph: the
    /// graph would still list the file and its links would still
    /// show as backlinks on the files it points to, with no search
    /// hit to show anything is wrong until the journal replays the
    /// forget. Inbound edges from other files are not part of this:
    /// the graph keeps them on a forget because they describe the
    /// bodies of the files that hold the links.
    pub fn forget_file(&self, rel: &str) -> Result<()> {
        let _serial = self.write_serial.lock().unwrap();
        self.forget_file_serial(rel)
    }

    /// Drop every graph and search entry at or below a directory path.
    ///
    /// Each file remains journal-bracketed so a crash between the graph and
    /// search commits is replayable on the next open. A listing failure returns
    /// `Err` before any forget begins; a mutation failure travels with the
    /// attempted paths, including the failing path, in the returned outcome.
    pub fn forget_subtree(&self, rel: &str) -> Result<ForgetSubtreeOutcome> {
        let _serial = self.write_serial.lock().unwrap();
        #[cfg(any(test, feature = "test-hooks"))]
        subtree_test_hooks::before_listing(self)?;
        let rel = rel.trim_end_matches('/');
        let mut paths = self.graph()?.files()?;
        paths.extend(self.index()?.known_paths()?);
        if !rel.is_empty() {
            let child_prefix = format!("{rel}/");
            paths.retain(|path| path == rel || path.starts_with(&child_prefix));
        }
        // The empty relative path is the workspace root. Keep every known
        // path so a watcher `Removed { path: \"\", is_dir: true }` clears the
        // entire graph + search catalog instead of matching nothing against
        // the otherwise-invalid child prefix "/".
        paths.sort();
        paths.dedup();
        let mut attempted = 0;
        let outcome = paths.iter().try_for_each(|path| {
            attempted += 1;
            self.forget_file_serial(path)
        });
        paths.truncate(attempted);
        Ok(ForgetSubtreeOutcome { paths, outcome })
    }

    fn forget_file_serial(&self, rel: &str) -> Result<()> {
        self.journal_record(rel, PendingOp::Forget)?;
        let result = self.forget_file_inner(rel);
        if result.is_ok() {
            self.journal_clear_one(rel)?;
        }
        result
    }

    fn forget_file_inner(&self, rel: &str) -> Result<()> {
        self.graph()?.forget_file(rel)?;
        self.index()?.forget(rel)?;
        Ok(())
    }

    /// True while the pending-writes journal still needs replay.
    /// Open schedules replay automatically; callers may also invoke
    /// `replay_pending_writes()` explicitly.
    pub fn needs_replay_writes(&self) -> bool {
        if !self.pending_writes.lock().unwrap().is_empty() {
            return true;
        }
        let status = self.recovery_status();
        status
            .active
            .into_iter()
            .chain(status.pending)
            .any(|pass| pass.action == RecoveryAction::Replay)
    }

    /// Snapshot of the currently-journaled `(rel, op)` pairs.
    /// Exposed mostly for UI ("N pending writes") and tests; the
    /// recovery itself runs through `replay_pending_writes`.
    pub fn pending_writes(&self) -> Vec<(String, &'static str)> {
        self.pending_writes
            .lock()
            .unwrap()
            .iter()
            .map(|(rel, op)| {
                (
                    rel.clone(),
                    match op {
                        PendingOp::Index => "index",
                        PendingOp::Forget => "forget",
                    },
                )
            })
            .collect()
    }

    /// Re-run every journaled per-file op so graph and index
    /// converge to the on-disk truth, then clear the journal.
    /// Idempotent: an empty journal is a no-op, and a partial
    /// replay (errors on some entries) leaves the unprocessed
    /// entries journaled for the next call.
    ///
    /// Per-entry policy:
    ///   - `Index`: if the file still exists on disk, re-run
    ///     `index_file` (re-reads and re-commits both backends).
    ///     If it no longer exists, degrade to `forget_file`,
    ///     since the original mutation's intent (index this rel)
    ///     no longer makes sense against a missing file.
    ///   - `Index` over a file that exists but cannot be read:
    ///     log at warn and carry on. A non-Markdown text file whose
    ///     bytes do not decode is recorded as seen at its stat with
    ///     nothing in the index; a Markdown file that does not decode
    ///     and a file that cannot be opened degrade to `forget_file`.
    ///     The intent cannot be honoured and never will be, so
    ///     failing the pass here would only re-park it and fail
    ///     again on the next open.
    ///   - `Forget`: re-run `forget_file`. Idempotent against
    ///     already-cleaned backends.
    ///
    /// A failure of the graph or the search index itself still
    /// aborts the pass; only the user's own files are skipped.
    ///
    /// Returns the number of entries successfully replayed. An entry
    /// resolved by the unreadable-file degradation is not counted.
    pub fn replay_pending_writes(&self) -> Result<usize> {
        let recovery = self.recovery_execution(RecoveryAction::Replay);
        let _serial = self.write_serial.lock().unwrap();
        let entries: Vec<(String, PendingOp)> = self
            .pending_writes
            .lock()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        let mut replayed = 0usize;
        for (rel, op) in entries {
            // Each replay runs through the journal-bracketed
            // public API, so a crash mid-replay leaves the entry
            // journaled again (in fact, never removed) and the
            // next open will retry.
            match op {
                PendingOp::Index => {
                    if self.exists(&rel) {
                        if let Some(error) = self.index_file_serial_or_source_error(&rel)? {
                            // Resolved rather than replayed: the
                            // entry has been settled by recording
                            // undecodable non-Markdown text or by a
                            // forget, so a file that can never be read
                            // stops failing this pass on every open.
                            tracing::warn!(
                                rel = %rel,
                                ?error,
                                "replay: file could not be read; recorded if non-Markdown text that does not decode, otherwise forgotten",
                            );
                            continue;
                        }
                    } else {
                        self.forget_file_serial(&rel)?;
                    }
                }
                PendingOp::Forget => {
                    self.forget_file_serial(&rel)?;
                }
            }
            replayed += 1;
        }
        recovery.complete()?;
        Ok(replayed)
    }

    /// Diff live files against graph documents, text stamps and index entries.
    /// Emit journaled `index_file` / `forget_file` calls for changed or missing
    /// entries. Unchanged indexed files are skipped, making this cheaper than
    /// a full `reindex`; it converges to that end state when the diff is correct.
    ///
    /// Use cases:
    ///   - Cold open after edits while the process was down: the
    ///     watcher missed every event between the last shutdown and
    ///     this open, so graph + index are stale. Reconcile catches
    ///     up without paying for files that did not change.
    ///   - Watcher overflow (inotify `IN_Q_OVERFLOW`, FSEvents
    ///     coalesce-loss): the consumer cannot trust the event
    ///     stream and falls back to reconcile to converge.
    ///   - Post-recovery sanity pass: after `replay_pending_writes`
    ///     drains the journal, a reconcile picks up any files
    ///     touched outside the journaled set.
    ///
    /// Diff policy compares the `(mtime, size)` tuple stamped on the
    /// graph document or text stamp row against the live `stat()` snapshot:
    ///   - File on disk but not in graph -> `index_file`.
    ///   - File on disk + graph row with different mtime -> `index_file`.
    ///   - File on disk + graph row with same mtime but a different
    ///     non-null size -> `index_file`. Catches same-mtime rewrites
    ///     that mtime alone misses (rapid back-to-back saves on
    ///     coarse-mtime filesystems, or tools that explicitly preserve
    ///     mtime across content edits).
    ///   - Legacy rows (size = NULL, predating the v5 migration) fall
    ///     back to mtime-only; the first `index_file` after upgrade
    ///     backfills the size column.
    ///   - File on disk + matching `(mtime, size)` tuple -> skip, except
    ///     a file missing from the index whose row does not say the
    ///     index has nothing for it is read, Markdown or text, to check
    ///     whether the active chunker would emit entries within the
    ///     incremental size ceiling. If so, `index_file` repairs it; if
    ///     not, the row is marked and no later pass reads the file at
    ///     that stat. Empty, whitespace-only and frontmatter-only
    ///     content stays skipped.
    ///     A failed repair probe is left for a later pass.
    ///   - Graph document, text stamp or index-only path missed by the walk ->
    ///     `forget_file` only if current policy excludes it or capability-relative
    ///     metadata confirms NotFound. Other outcomes retain the derived data.
    ///   - File on disk that needs indexing but cannot be read -> logged at
    ///     warn and listed in `ReconcileReport::failed`. A non-Markdown text
    ///     file whose bytes do not decode is recorded as seen at its stat
    ///     with nothing in the index, so later passes count it unchanged
    ///     until it changes on disk. A Markdown file, or a file that cannot
    ///     be opened or was removed between the walk and the read, is
    ///     dropped from both backends and tried again on the next pass.
    ///     The pass carries on, the way `rebuild_graph` already does for
    ///     the same failures; a failure of the graph or the index itself
    ///     still aborts it.
    ///
    /// Each emitted op runs through the journal-bracketed public
    /// API, so a crash during reconcile leaves a recoverable
    /// pending-writes journal behind. Reconcile is not transactional
    /// across the file set; partial progress is fine.
    ///
    /// Residual false-negative window: a rewrite that leaves both
    /// mtime AND size unchanged still slips by. The next save or full
    /// reindex covers it; closing this gap would require content
    /// hashing, which is far more expensive than the (mtime, size)
    /// stat check.
    pub fn reconcile(&self) -> Result<ReconcileReport> {
        let recovery = self.recovery_execution(RecoveryAction::Reconcile);
        #[cfg(test)]
        self.observe_recovery("reconcile before write_serial".to_string());
        let _serial = self.write_serial.lock().unwrap();
        #[cfg(test)]
        self.observe_recovery("reconcile acquired write_serial".to_string());
        #[cfg(test)]
        open_recovery_probe(self);
        #[cfg(test)]
        let walk_skip = RECONCILE_WALK_SKIP.with(|skip| skip.borrow_mut().take());
        // Snapshot the graph's view of the world: per-file
        // (mtime, size) tuples. Graph stores mtime as Unix
        // seconds and size as bytes (None for either component
        // on legacy rows predating the v5 migration).
        let graph_snapshot: std::collections::HashMap<String, (Option<i64>, Option<i64>)> = self
            .graph()?
            .files_with_stat()?
            .into_iter()
            .map(|(rel, mtime, size)| (rel, (mtime, size)))
            .collect();
        let index = self.index()?;
        let indexed_paths: std::collections::HashSet<String> =
            index.known_paths()?.into_iter().collect();
        // Rows whose content puts nothing in the index at the stamped
        // stat: no chunks, or bytes that do not decode. The repair probe
        // below skips them, so a file the index legitimately lacks is
        // read once, not on every pass.
        let nothing_indexed: std::collections::HashSet<String> = self
            .graph()?
            .paths_without_index_entry()?
            .into_iter()
            .collect();
        let chunking = index.config().chunking;
        // Index-only paths include orphaned text entries without a stat row.
        let known_paths: std::collections::HashSet<String> = graph_snapshot
            .keys()
            .chain(indexed_paths.iter())
            .cloned()
            .collect();

        // Walk the workspace applying the same filter the reindex uses
        // (.git, .chan, plus the per-Library WalkFilter blocklist).
        // Only editable-text files participate; binaries / images
        // are not indexed by either backend and so do not need
        // reconciliation.
        let policy = self.scope_policy();
        let mut disk_files: std::collections::HashMap<String, (Option<i64>, Option<i64>)> =
            std::collections::HashMap::new();
        for (rel, entry) in fs_ops::indexable_rel_files(self.root(), self.root(), &policy) {
            #[cfg(test)]
            if walk_skip.as_deref() == Some(&rel) {
                continue;
            }
            let meta = entry.metadata().ok();
            let mtime = meta
                .as_ref()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64);
            let size = meta.as_ref().map(|m| size_to_i64(m.len()));
            disk_files.insert(rel, (mtime, size));
        }

        let mut upserted: Vec<String> = Vec::new();
        let mut forgotten: Vec<String> = Vec::new();
        let mut failed: Vec<String> = Vec::new();
        let mut unchanged = 0usize;

        // Pass 1: every file currently on disk. New or modified
        // entries trigger an index_file; the pending-writes journal
        // covers crash recovery for each per-file commit pair.
        for (rel, (disk_mtime, disk_size)) in &disk_files {
            let mut needs_index = match graph_snapshot.get(rel) {
                None => true,
                Some((graph_mtime, graph_size)) => {
                    // Tighter diff than mtime alone: a file rewritten
                    // to the same length AND same mtime still slips
                    // by, but a change in either component is caught.
                    // Legacy rows (size = None) treat the size check
                    // as a skip and rely on mtime; a single subsequent
                    // index_file backfills the size column.
                    graph_mtime != disk_mtime
                        || (graph_size.is_some() && disk_size.is_some() && graph_size != disk_size)
                }
            };
            if !needs_index
                && !indexed_paths.contains(rel)
                && !nothing_indexed.contains(rel)
                && disk_size.is_none_or(|size| (1..=size_to_i64(TEXT_WRITE_LIMIT)).contains(&size))
            {
                // A rebuild writes a file's row before the search build reads
                // it, and that read can fail, so a matching row with no index
                // entry is read once, whatever the file's kind: content with
                // chunks is indexed again, content without is marked so no
                // later pass reads it. Respect the incremental indexer's
                // existing size ceiling.
                #[cfg(test)]
                derived_state_read_probe(self, rel);
                match self.read_text(rel) {
                    Ok(content) => {
                        needs_index =
                            !crate::index::chunking::chunk(&content, &chunking).is_empty();
                        if !needs_index {
                            self.graph()?.mark_no_index_entry(rel)?;
                        }
                    }
                    Err(error) => {
                        tracing::debug!(
                            rel = %rel,
                            ?error,
                            "reconcile: could not probe text for a missing index entry; will retry",
                        );
                    }
                }
            }
            if needs_index {
                match self.index_file_serial_or_source_error(rel)? {
                    None => upserted.push(rel.clone()),
                    Some(error) => {
                        // Same policy `rebuild_graph` already applies
                        // to the same failures: one unreadable note
                        // must not strand every file after it in the
                        // walk, nor stop pass 2 from running at all.
                        tracing::warn!(
                            rel = %rel,
                            ?error,
                            "reconcile: file could not be read; recorded if non-Markdown text that does not decode, otherwise forgotten",
                        );
                        failed.push(rel.clone());
                    }
                }
            } else {
                unchanged += 1;
            }
        }

        // Pass 2 also reclaims index-only entries and files excluded by policy.
        let mut listed = ListedNames::new(self.fs.dir());
        for rel in &known_paths {
            if disk_files.contains_key(rel) {
                continue;
            }
            let should_forget = if !policy.includes(rel, false) {
                true
            } else {
                match self.fs.dir().symlink_metadata(rel) {
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
                    // On a case-insensitive volume the lookup also succeeds
                    // for a spelling a case-only rename replaced, of the file
                    // or of a directory above it; only the listings say which
                    // spellings are stored.
                    Ok(_) if listed.lists(rel) == Some(false) => {
                        tracing::debug!(
                            rel = %rel,
                            "reconcile: a listing no longer holds this spelling; forgetting it",
                        );
                        true
                    }
                    Ok(_) => {
                        tracing::debug!(
                            rel = %rel,
                            "reconcile: walk missed an existing path; keeping graph and index",
                        );
                        false
                    }
                    Err(error) => {
                        tracing::debug!(
                            rel = %rel,
                            ?error,
                            "reconcile: could not confirm missing path; keeping graph and index",
                        );
                        false
                    }
                }
            };
            if should_forget {
                self.forget_file_serial(rel)?;
                forgotten.push(rel.clone());
            }
        }

        upserted.sort();
        forgotten.sort();
        failed.sort();
        let report = ReconcileReport {
            upserted,
            forgotten,
            unchanged,
            failed,
        };
        recovery.complete()?;
        Ok(report)
    }

    /// Add an entry to the pending-writes journal and persist it.
    /// Must be called only while `write_serial` is held by the
    /// caller, so the on-disk shape stays in lockstep with the
    /// in-memory map.
    fn journal_record(&self, rel: &str, op: PendingOp) -> Result<()> {
        let snapshot = {
            let mut map = self.pending_writes.lock().unwrap();
            map.insert(rel.to_string(), op);
            map.clone()
        };
        #[cfg(any(test, feature = "test-hooks"))]
        journal_test_hooks::before_record(&self.paths.graph_dir, rel, op)?;
        persist_pending_writes(&self.paths.graph_dir, &snapshot)?;
        // The presence of any journaled entry implies "graph and
        // index may disagree about this rel until replay." A normal
        // in-process call does not request recovery because it clears
        // its own entry before returning. A crash leaves the durable
        // entry for the next open to seed into the coordinator.
        Ok(())
    }

    /// Remove a journaled entry and persist. Same locking
    /// preconditions as `journal_record`.
    fn journal_clear_one(&self, rel: &str) -> Result<()> {
        let snapshot = {
            let mut map = self.pending_writes.lock().unwrap();
            map.remove(rel);
            map.clone()
        };
        persist_pending_writes(&self.paths.graph_dir, &snapshot)?;
        Ok(())
    }

    #[cfg(feature = "embeddings")]
    pub(crate) fn models_dir(&self) -> &Path {
        &self.index_options.models_dir
    }

    fn index(&self) -> Result<&Index> {
        if let Some(idx) = self.index.get() {
            return Ok(idx);
        }
        let idx =
            Index::open_with_options(self.root(), &self.paths.index, self.index_options.clone())?;
        let _ = self.index.set(idx);
        Ok(self.index.get().unwrap())
    }

    // ---- graph ----

    /// View into the workspace's graph DB.
    pub fn graph(&self) -> Result<&GraphView> {
        if let Some(g) = self.graph.get() {
            return Ok(g);
        }
        let g = GraphView::open(&self.paths.graph_db)?;
        let _ = self.graph.set(g);
        Ok(self.graph.get().unwrap())
    }

    /// All contact-kind notes in the workspace, sorted by display name.
    /// Pass-through to `GraphView::contacts`. Convenience for callers
    /// (CLI, tests) that want the full list; the editor `@` picker
    /// and `GET /api/contacts` should call `contacts_filtered`
    /// instead so the case-insensitive contains filter and result cap
    /// run inside SQLite.
    pub fn contacts(&self) -> Result<Vec<crate::graph::ContactNode>> {
        self.graph()?.contacts()
    }

    /// Filtered contact-kind notes. `query` is matched case-
    /// insensitively against title, basename, and the joined email
    /// column inside SQLite, and `limit` caps the row count so
    /// picker keystrokes stay O(limit) regardless of how many
    /// contacts the workspace holds. `query` of `None` or empty returns
    /// up to `limit` contacts in display-name order.
    pub fn contacts_filtered(
        &self,
        query: Option<&str>,
        limit: usize,
    ) -> Result<Vec<crate::graph::ContactNode>> {
        self.graph()?.contacts_filtered(query, limit)
    }

    // ---- watch ----

    /// Start a recursive filesystem watcher on the workspace. Drop
    /// the returned `WatchHandle` to stop. Events for `.chan/`
    /// and `.git/` are filtered out.
    ///
    /// This does not warm the SLOC / language / COCOMO report: that full
    /// content scan is the biggest cold-boot cost and must not gate watcher
    /// registration, so `watch()` performs only the notify registration. The
    /// report is wired through a lazy fan-out keyed on the shared `self.report`
    /// cell: once a scan fills the cell (via `report()` / `boot()`) the watcher
    /// keeps the report current incrementally; until then report events are
    /// dropped, since the scan reflects the on-disk state regardless. Callers
    /// that need a warm report call `report()` / `boot()`.
    pub fn watch(self: &Arc<Self>, cb: Arc<dyn WatchCallback>) -> Result<WatchHandle> {
        let report_fan: Arc<dyn WatchCallback> = ReportFanOut::new(
            cb,
            Arc::clone(&self.report),
            Arc::clone(&self.write_serial),
            Arc::clone(&self.persisted_report_refresh),
        );
        let fan: Arc<dyn WatchCallback> = Arc::new(ScopePolicyFanOut {
            workspace: Arc::downgrade(self),
            downstream: report_fan,
        });
        // Single recursive watcher for user content. Sidecar drafts are
        // edited through their own root and do not enter this watch feed.
        let roots = [crate::watch::WatchRoot::workspace(self.root())];
        // Same unified ignore set the bootstrap/index walk uses, so a
        // node_modules/target/venv/.git storm never reaches the
        // broadcast bus or the indexer.
        WatchHandle::start(&roots, Arc::clone(&self.scope_policy), fan)
    }

    /// Start the built-in graph indexer on this workspace. Returns a
    /// handle; drop or `stop()` to tear down. The indexer attaches
    /// its own watcher, debounces per-path with `debounce_ms`, and
    /// drives `index_file` / `forget_file` / `reconcile` so a consumer
    /// does not have to write its own indexing loop. Nothing outside
    /// chan-workspace calls it; chan-server runs its own indexer.
    pub fn start_graph_indexer(
        self: &Arc<Self>,
        debounce_ms: u64,
    ) -> Result<crate::indexer::GraphIndexer> {
        crate::indexer::GraphIndexer::start_on(Arc::clone(self), debounce_ms)
    }

    // ---- report ----

    /// Snapshot of the workspace's code/SLOC report covering every
    /// indexed file. Lazy on first call (full scan). Returned
    /// `Report` is a plain serde value; clone-and-shape is the
    /// caller's job.
    pub fn report(&self) -> Result<Report> {
        self.report_cancelable(None)
    }

    /// [`Workspace::report`] whose scan, cold or after a scope change, stops
    /// at the next walked entry or counted file once `cancel` is set,
    /// returning [`ChanError::Cancelled`]. A cancelled scan leaves the cached
    /// report as it was, so the next call scans again.
    pub fn report_cancelable(&self, cancel: Option<&AtomicBool>) -> Result<Report> {
        Ok(self
            .report_state_cancelable(cancel)?
            .snapshot(&ReportScope::All))
    }

    /// Return a maintained report snapshot without initializing a cold report.
    /// A warm report captured under an older scope generation is rescanned
    /// before it is returned.
    pub fn report_if_available(&self) -> Result<Option<Report>> {
        self.report_if_available_cancelable(None)
    }

    /// [`Workspace::report_if_available`] whose rescan stops as
    /// [`Workspace::report_cancelable`]'s scan does.
    pub(crate) fn report_if_available_cancelable(
        &self,
        cancel: Option<&AtomicBool>,
    ) -> Result<Option<Report>> {
        if self.report.get().is_some() {
            return Ok(Some(
                self.report_state_cancelable(cancel)?
                    .snapshot(&ReportScope::All),
            ));
        }
        if !self.reports_enabled()? {
            return Ok(None);
        }
        crate::report::load_snapshot_if_available(
            self.root(),
            &self.paths.report,
            self.scope_policy(),
        )
    }

    /// Snapshot of the report restricted to a workspace-relative
    /// POSIX prefix. Empty `prefix` is equivalent to `report()`.
    /// Missing files in the prefix produce empty roll-ups.
    pub fn report_for_prefix(&self, prefix: &str) -> Result<Report> {
        self.report_for_prefix_cancelable(prefix, None)
    }

    /// [`Workspace::report_for_prefix`] whose scan stops as
    /// [`Workspace::report_cancelable`]'s does.
    pub fn report_for_prefix_cancelable(
        &self,
        prefix: &str,
        cancel: Option<&AtomicBool>,
    ) -> Result<Report> {
        Ok(self
            .report_state_cancelable(cancel)?
            .snapshot(&ReportScope::Prefix(prefix.to_string())))
    }

    /// Snapshot of the report restricted to an explicit list of
    /// workspace-relative paths. Paths absent from the index are
    /// silently ignored.
    pub fn report_for_files(&self, paths: &[String]) -> Result<Report> {
        self.report_for_files_cancelable(paths, None)
    }

    /// [`Workspace::report_for_files`] whose scan stops as
    /// [`Workspace::report_cancelable`]'s does.
    pub fn report_for_files_cancelable(
        &self,
        paths: &[String],
        cancel: Option<&AtomicBool>,
    ) -> Result<Report> {
        Ok(self
            .report_state_cancelable(cancel)?
            .snapshot(&ReportScope::Files(paths.to_vec())))
    }

    /// O(1) lookup of the maintained per-directory aggregation
    /// cache. `dir` is workspace-relative POSIX with no leading
    /// slash; trailing slashes are stripped. Empty string maps
    /// to the workspace root.
    ///
    /// Returns `Ok(None)` when no tracked file lives at or under
    /// the requested directory (so callers can serve a clean 404
    /// instead of an empty roll-up that looks indistinguishable
    /// from "real but empty"). The returned `Report` carries
    /// `totals`, `by_language`, and `cocomo` from the cache;
    /// `files` is left empty (dir queries do not enumerate
    /// per-file rows). Mirrors the shape `report_for_prefix`
    /// returns so chan-server can use the same response type for
    /// both endpoints.
    pub fn report_for_dir(&self, dir: &str) -> Result<Option<Report>> {
        Ok(self.report_state()?.dir_snapshot(dir))
    }

    /// Path to the persisted JSONL form of the report on disk.
    /// chan-workspace's writer thread keeps this file in sync with
    /// the in-memory index via debounced atomic writes.
    pub fn report_jsonl_path(&self) -> Result<std::path::PathBuf> {
        Ok(self.report_state()?.jsonl_path().to_path_buf())
    }

    fn report_state(&self) -> Result<&Arc<ReportState>> {
        self.report_state_cancelable(None)
    }

    fn report_state_cancelable(&self, cancel: Option<&AtomicBool>) -> Result<&Arc<ReportState>> {
        if let Some(s) = self.report.get() {
            self.refresh_report_scope_if_needed(s, cancel)?;
            return Ok(s);
        }
        // The report's initial `Index::scan` walks the workspace and
        // reads every file (one descriptor at a time, but a full pass).
        // When it warms concurrently with a cold-boot search reindex it
        // adds to the descriptor pressure. Gate the scan start behind
        // the same reserve the reindex workers honor so the report walk
        // yields the table to editing + the terminal when fds are
        // tight. Cheap and best-effort: clear headroom returns at once.
        let _pacing_steps = crate::fd_budget::pace_reindex_worker(cancel);
        #[cfg(all(test, target_os = "linux"))]
        tests::record_report_pacing(self, _pacing_steps);
        let state =
            ReportState::open(self.root(), &self.paths.report, self.scope_policy(), cancel)?;
        #[cfg(test)]
        tests::cancel_after_report_open(self, cancel);
        // OnceLock::set is racy with a concurrent caller; the
        // loser drops its state cleanly, which terminates its
        // writer thread via Drop. The winner's state stays.
        let _ = self.report.set(state);
        let state = self.report.get().expect("report state just set");
        self.refresh_report_scope_if_needed(state, cancel)?;
        Ok(state)
    }

    fn refresh_report_scope_if_needed(
        &self,
        report: &ReportState,
        cancel: Option<&AtomicBool>,
    ) -> Result<()> {
        let policy = self.scope_policy();
        if report.policy_generation() == Some(policy.generation().get()) {
            return Ok(());
        }
        let _serial = self.write_serial.lock().unwrap();
        let policy = self.scope_policy();
        if report.policy_generation() != Some(policy.generation().get()) {
            report.replace_policy(self.root(), policy, cancel)?;
        }
        Ok(())
    }

    fn rescan_persisted_report(&self) -> Result<()> {
        let report = self.report_state()?;
        let _serial = self.write_serial.lock().unwrap();
        report.replace_policy(self.root(), self.scope_policy(), None)
    }
}

/// Semantic text-write budget for a target with optional existing content.
///
/// New files use `TEXT_WRITE_LIMIT`. A legacy file already above that cap may
/// be rewritten up to its current size but may not grow.
pub fn semantic_write_budget(existing_file_size: Option<u64>) -> u64 {
    std::cmp::max(existing_file_size.unwrap_or(0), TEXT_WRITE_LIMIT)
}

/// `u64` byte counts (from `Metadata::len()` / `TreeEntry.size`)
/// projected into the `i64` column the graph uses for `size`.
/// Saturates instead of wrapping; a real-world file will never come
/// close to `i64::MAX` (9.22 EB), and a saturating value is still
/// usable for the reconcile `(mtime, size)` equality check.
fn size_to_i64(size: u64) -> i64 {
    i64::try_from(size).unwrap_or(i64::MAX)
}

#[cfg(test)]
#[derive(Default)]
struct ReportRefreshProbe {
    attempts: usize,
    fail_next: bool,
    panic_next: bool,
}

#[cfg(test)]
static REPORT_REFRESH_PROBES: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, ReportRefreshProbe>>,
> = std::sync::OnceLock::new();

#[cfg(test)]
fn arm_report_refresh_probe(root: std::path::PathBuf, fail_next: bool) {
    REPORT_REFRESH_PROBES
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .insert(
            root,
            ReportRefreshProbe {
                attempts: 0,
                fail_next,
                panic_next: false,
            },
        );
}

#[cfg(test)]
fn arm_report_refresh_panic_probe(root: std::path::PathBuf) {
    REPORT_REFRESH_PROBES
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .insert(
            root,
            ReportRefreshProbe {
                attempts: 0,
                fail_next: false,
                panic_next: true,
            },
        );
}

#[cfg(test)]
fn report_refresh_probe(workspace: &Workspace) -> Result<()> {
    let probes = REPORT_REFRESH_PROBES.get_or_init(Default::default);
    let (panic_next, fail_next) = {
        let mut probes = probes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(probe) = probes.get_mut(workspace.root()) else {
            return Ok(());
        };
        probe.attempts += 1;
        (
            std::mem::take(&mut probe.panic_next),
            std::mem::take(&mut probe.fail_next),
        )
    };
    if panic_next {
        panic!("injected persisted report refresh panic");
    }
    if fail_next {
        return Err(ChanError::Io(
            "injected persisted report refresh failure".to_string(),
        ));
    }
    Ok(())
}

#[cfg(test)]
fn take_report_refresh_attempts(root: &Path) -> usize {
    REPORT_REFRESH_PROBES
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .remove(root)
        .map(|probe| probe.attempts)
        .unwrap_or(0)
}

#[cfg(test)]
struct OpenRecoveryProbe {
    root: std::path::PathBuf,
    tx: std::sync::mpsc::Sender<std::thread::ThreadId>,
}

#[cfg(test)]
static OPEN_RECOVERY_PROBE: std::sync::OnceLock<std::sync::Mutex<Option<OpenRecoveryProbe>>> =
    std::sync::OnceLock::new();

#[cfg(test)]
fn open_recovery_probe(workspace: &Workspace) {
    let slot = OPEN_RECOVERY_PROBE.get_or_init(|| std::sync::Mutex::new(None));
    let mut probe = slot.lock().unwrap();
    if probe
        .as_ref()
        .is_some_and(|probe| probe.root == workspace.root())
    {
        if let Some(probe) = probe.take() {
            let _ = probe.tx.send(std::thread::current().id());
        }
    }
}

#[cfg(test)]
fn arm_open_recovery_probe(
    root: std::path::PathBuf,
    tx: std::sync::mpsc::Sender<std::thread::ThreadId>,
) {
    let slot = OPEN_RECOVERY_PROBE.get_or_init(|| std::sync::Mutex::new(None));
    *slot.lock().unwrap() = Some(OpenRecoveryProbe { root, tx });
}

/// Every file a workspace reads to feed the graph or the search index,
/// for the roots a test has armed. Both lanes record here: the per-file
/// `index_file` path that reconcile and replay drive, and the full graph
/// rebuild, which reads every Markdown file before the search build does.
/// A test can therefore tell a pass that skipped a file from one that read
/// it again, whichever lane ran.
#[cfg(test)]
static DERIVED_STATE_READS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, Vec<String>>>,
> = std::sync::OnceLock::new();

#[cfg(test)]
fn derived_state_read_probe(workspace: &Workspace, rel: &str) {
    let slot = DERIVED_STATE_READS.get_or_init(Default::default);
    if let Some(reads) = slot.lock().unwrap().get_mut(workspace.root()) {
        reads.push(rel.to_string());
    }
}

#[cfg(test)]
pub(crate) fn arm_derived_state_read_probe(root: std::path::PathBuf) {
    let slot = DERIVED_STATE_READS.get_or_init(Default::default);
    slot.lock().unwrap().insert(root, Vec::new());
}

/// Disarm the probe for `root` and return what it recorded, sorted.
#[cfg(test)]
pub(crate) fn take_derived_state_reads(root: &Path) -> Vec<String> {
    let slot = DERIVED_STATE_READS.get_or_init(Default::default);
    let mut reads = slot.lock().unwrap().remove(root).unwrap_or_default();
    reads.sort();
    reads
}

#[cfg(test)]
struct OpenRebuildProbe {
    root: std::path::PathBuf,
    started: std::sync::mpsc::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
}

#[cfg(test)]
static OPEN_REBUILD_PROBE: std::sync::OnceLock<std::sync::Mutex<Option<OpenRebuildProbe>>> =
    std::sync::OnceLock::new();

#[cfg(test)]
fn open_rebuild_probe(workspace: &Workspace, cancel: Option<&AtomicBool>) {
    let slot = OPEN_REBUILD_PROBE.get_or_init(|| std::sync::Mutex::new(None));
    let probe = {
        let mut probe = slot.lock().unwrap();
        if probe
            .as_ref()
            .is_some_and(|probe| probe.root == workspace.root())
        {
            probe.take()
        } else {
            None
        }
    };
    let Some(probe) = probe else {
        return;
    };
    let _ = probe.started.send(());
    loop {
        if cancel.is_some_and(|cancel| cancel.load(Ordering::Acquire)) {
            return;
        }
        match probe
            .release
            .recv_timeout(std::time::Duration::from_millis(2))
        {
            Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

#[cfg(test)]
fn arm_open_rebuild_probe(
    root: std::path::PathBuf,
    started: std::sync::mpsc::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
) {
    let slot = OPEN_REBUILD_PROBE.get_or_init(|| std::sync::Mutex::new(None));
    *slot.lock().unwrap() = Some(OpenRebuildProbe {
        root,
        started,
        release,
    });
}

// Test-only hook fired by `index_file_inner` between the `stat`
// and `read` syscalls so tests can deterministically simulate a
// concurrent writer landing in that window. The hook is a
// thread-local one-shot: `take()`'d on fire so a single
// `index_file` invocation triggers it at most once. In production
// builds the entire helper is `cfg(test)`-gated and there is no
// call site.
#[cfg(test)]
thread_local! {
    static INDEX_FILE_STAT_READ_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

// The next reconcile on this thread omits one path from its disk snapshot,
// simulating a walk error or a file beneath a filesystem boundary.
#[cfg(test)]
thread_local! {
    static RECONCILE_WALK_SKIP: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn index_file_between_stat_and_read_hook() {
    let hook = INDEX_FILE_STAT_READ_HOOK.with(|h| h.borrow_mut().take());
    if let Some(f) = hook {
        f();
    }
}

/// Arm the one-shot stat/read interleave hook for tests. The next
/// `index_file_inner` call on this thread fires `f` after the stat
/// and before the read, then clears the slot.
#[cfg(test)]
fn arm_index_file_stat_read_hook(f: Box<dyn FnOnce()>) {
    INDEX_FILE_STAT_READ_HOOK.with(|h| *h.borrow_mut() = Some(f));
}

/// Parse a file's content into the graph-side structures: the
/// title (for the graph node), the heading list (for graph
/// headings), the outgoing edges (links + tokens), and, for
/// contact-kind files, the joined email list and alias list
/// (both space-separated, lowercased). The search-side chunking is
/// done separately by the index facade.
//
// clippy's `type_complexity` lint fires because the return tuple is
// 6-wide. Folding into a struct would churn every call site in
// `rebuild_graph` + `index_file` for a style win; we keep the
// shape and silence the lint locally.
#[allow(clippy::type_complexity)]
fn parse_for_graph(
    rel: &str,
    raw: &str,
) -> (
    Option<String>,
    crate::graph::NodeKind,
    Vec<markdown::Heading>,
    Vec<crate::graph::Edge>,
    Option<String>,
    Option<String>,
) {
    let fm = markdown::parse_frontmatter(raw);
    let body_src = &raw[fm.body_offset..];
    let headings = markdown::parse_headings(body_src);
    let title = fm
        .data
        .get("title")
        .and_then(|v| v.as_str())
        .map(str::to_owned)
        .or_else(|| {
            headings
                .iter()
                .find(|h| h.level == 1)
                .map(|h| h.text.clone())
        });
    // `chan.kind` lives under the chan namespace so user frontmatter
    // (which may already carry a `kind:` of its own for app-specific
    // reasons) cannot accidentally tip a regular note into a typed
    // surface. The registry is the extension point for future kinds.
    let node_kind = markdown::chan_kind(&fm.data)
        .map(|spec| spec.node_kind)
        .unwrap_or(crate::graph::NodeKind::File);
    let links = markdown::extract_links(body_src);
    let tokens = if fs_ops::is_markdown_file(rel) {
        markdown::extract_tokens(body_src)
    } else {
        Vec::new()
    };
    let edges = build_edges(rel, &links, &tokens);
    // Email extraction runs only for contact-kind files: a regular
    // note that mentions an email in passing should not get its
    // address mirrored into a `nodes.emails` column the picker can
    // surface, and skipping the scan for File-kind keeps the
    // hot-path cost zero on normal indexes.
    let emails = if matches!(node_kind, crate::graph::NodeKind::Contact) {
        let list = crate::contacts::extract_emails(body_src);
        if list.is_empty() {
            None
        } else {
            Some(list.join(" "))
        }
    } else {
        None
    };
    // Alias extraction: the `aliases:` top-level
    // frontmatter array names alternate strings that `@@<alias>`
    // mentions should resolve to this contact. Skip for File-kind
    // nodes (regular notes have no resolver semantics tied to the
    // word "aliases"); for contacts, lowercase + space-join so the
    // picker / mention resolver can run a single LIKE against the
    // column, mirroring the `emails` pattern.
    let aliases = if matches!(node_kind, crate::graph::NodeKind::Contact) {
        let list = fm
            .data
            .get("aliases")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str())
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if list.is_empty() {
            None
        } else {
            Some(list.join(" "))
        }
    } else {
        None
    };
    (title, node_kind, headings, edges, emails, aliases)
}

/// Whether `path` lies under the `prefix` directory. POSIX
/// separators on both sides; ASCII case-insensitive comparison.
///
/// Why case-insensitive: scope filters live in the search/UI layer
/// and reflect the user's mental model of directories, not the
/// filesystem's strict casing. APFS (default) and NTFS are
/// case-insensitive, so a scope of `"Notes"` matching a stored path
/// of `"notes/foo.md"` is what the user wants. ext4 is technically
/// case-sensitive, so the over-match here is theoretical: a user
/// would have to maintain `Notes/` and `notes/` as distinct directories
/// AND ask the search to scope into one without bleeding the other.
/// We accept that minor risk in exchange for predictable UX across
/// platforms. ASCII-only fold (no Unicode) matches the rest of the
/// crate's case-folding policy.
fn path_under(path: &str, prefix: &str) -> bool {
    let prefix = prefix.trim_end_matches('/');
    if prefix.is_empty() {
        return true;
    }
    if path.eq_ignore_ascii_case(prefix) {
        return true;
    }
    // Byte-level check sidesteps any UTF-8 boundary risk if a path
    // contains multibyte chars. We're comparing ASCII, so this is
    // safe and equivalent to the str form.
    let pb = prefix.as_bytes();
    let path_b = path.as_bytes();
    if path_b.len() < pb.len() + 1 {
        return false;
    }
    path_b[..pb.len()].eq_ignore_ascii_case(pb) && path_b[pb.len()] == b'/'
}

/// Transitive close: entries targeting `old` are redirected to `new` before
/// inserting the pair. `new` is used verbatim, even if it is already a key.
fn redirect(map: &mut HashMap<String, String>, old: &str, new: &str) {
    for v in map.values_mut() {
        if v == old {
            *v = new.to_string();
        }
    }
    map.insert(old.to_string(), new.to_string());
}

/// Read the persisted rename log from `graph_dir/rename_log.json`.
/// Best-effort: a missing file returns an empty map (fresh workspace,
/// or a clean reindex landed since the last process exit), and a
/// malformed file is logged and discarded rather than blocking
/// `Workspace::open`. The downside of "drop on parse error" is a one-
/// time loss of cross-process rename chain memory; the next reindex
/// rebuilds the graph from the live tree and the log becomes
/// irrelevant anyway.
fn load_rename_log(graph_dir: &std::path::Path) -> HashMap<String, String> {
    let path = graph_dir.join(RENAME_LOG_FILE);
    let raw = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return HashMap::new(),
        Err(e) => {
            tracing::warn!(path = %path.display(), ?e, "failed to read rename_log; starting empty");
            return HashMap::new();
        }
    };
    match serde_json::from_slice::<HashMap<String, String>>(&raw) {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!(
                path = %path.display(),
                ?e,
                "rename_log decode failed; starting empty (next reindex rebuilds anyway)",
            );
            HashMap::new()
        }
    }
}

/// Atomically persist the rename log so the on-disk copy never
/// observes a half-written body. We hold the in-memory mutex while
/// calling this (see `rename_log_append`), so the serialization
/// snapshot is consistent. Atomic-write is required: tearing under
/// power loss would leave a truncated JSON file that
/// `load_rename_log` would refuse and silently drop on next open.
fn persist_rename_log(graph_dir: &std::path::Path, log: &HashMap<String, String>) -> Result<()> {
    std::fs::create_dir_all(graph_dir)?;
    let body =
        serde_json::to_vec(log).map_err(|e| ChanError::Io(format!("rename_log encode: {e}")))?;
    fs_ops::atomic_write(&graph_dir.join(RENAME_LOG_FILE), &body)
}

/// Read the pending-writes journal from
/// `graph_dir/pending_writes.json`. Same best-effort semantics as
/// the rename log: missing file -> empty map; malformed -> warn +
/// empty map. A dropped journal under malformed-JSON is worse than
/// for the rename log (the consumer never replays the journaled
/// op), but the cost of refusing to open the workspace is higher; the
/// next per-file write or full reindex still converges. The next
/// per-file write or `reindex_with` repopulates a consistent
/// state.
fn load_pending_writes(graph_dir: &std::path::Path) -> HashMap<String, PendingOp> {
    let path = graph_dir.join(PENDING_WRITES_FILE);
    let raw = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return HashMap::new(),
        Err(e) => {
            tracing::warn!(
                path = %path.display(),
                ?e,
                "failed to read pending_writes; starting empty",
            );
            return HashMap::new();
        }
    };
    match serde_json::from_slice::<HashMap<String, PendingOp>>(&raw) {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!(
                path = %path.display(),
                ?e,
                "pending_writes decode failed; starting empty (any drift will surface at next save or full reindex)",
            );
            HashMap::new()
        }
    }
}

/// Atomically persist the pending-writes journal. Removes the file
/// entirely when the map is empty so the next `load_pending_writes`
/// short-circuits without a parse, and so an external eye on the
/// graph_dir sees "clean state" instead of "{}".
fn persist_pending_writes(
    graph_dir: &std::path::Path,
    map: &HashMap<String, PendingOp>,
) -> Result<()> {
    let path = graph_dir.join(PENDING_WRITES_FILE);
    if map.is_empty() {
        match std::fs::remove_file(&path) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(ChanError::io_with_context(e, "remove pending_writes")),
        }
    }
    std::fs::create_dir_all(graph_dir)?;
    let body = serde_json::to_vec(map)
        .map_err(|e| ChanError::Io(format!("pending_writes encode: {e}")))?;
    fs_ops::atomic_write(&path, &body)
}

/// Parent directory of a workspace-rooted POSIX path. Returns the empty
/// string for files at the root (`"foo.md"` -> `""`). Used to seed
/// `normalize_href` so relative link resolution matches the rules in
/// `chan_workspace::markdown::links::normalize_href`.
fn parent_dir(rel: &str) -> String {
    match rel.rfind('/') {
        Some(i) => rel[..i].to_string(),
        None => String::new(),
    }
}

/// Compute a POSIX relative path from `source_dir` to `target`. Both
/// inputs are workspace-rooted (no leading slash). Walks up the source's
/// path until a common prefix with the target is reached, then
/// descends into the target. Returns `"."` if the two are equal.
fn relative_from(source_dir: &str, target: &str) -> String {
    let src_parts: Vec<&str> = if source_dir.is_empty() {
        Vec::new()
    } else {
        source_dir.split('/').collect()
    };
    let tgt_parts: Vec<&str> = if target.is_empty() {
        Vec::new()
    } else {
        target.split('/').collect()
    };
    let mut common = 0usize;
    while common < src_parts.len()
        && common < tgt_parts.len()
        && src_parts[common] == tgt_parts[common]
    {
        common += 1;
    }
    let ups = src_parts.len() - common;
    let mut out = String::new();
    for _ in 0..ups {
        out.push_str("../");
    }
    if common < tgt_parts.len() {
        out.push_str(&tgt_parts[common..].join("/"));
    }
    if out.is_empty() {
        ".".to_string()
    } else {
        out.trim_end_matches('/').to_string()
    }
}

/// Rewrite-callback wired to `Workspace::rename_with_link_rewrite`. Given
/// one link surfaced by the markdown scanner, returns `Some(new_href)`
/// to replace it. Resolves the link against the source's PRE-rename
/// directory (so a self-referential link inside a moved file still
/// resolves to the right target), maps the resolved target through
/// the rename, and reconstructs the href preserving its flavor
/// (workspace-rooted vs. `./` explicit vs. bare vs. `../`-rooted) and
/// the `?query` / `#anchor` suffix.
fn rewrite_href_for_move(
    link: markdown::links::LinkRef<'_>,
    src_old_dir: &str,
    src_new_dir: &str,
    mapping: &HashMap<String, String>,
) -> Option<String> {
    let href = link.href;
    // Split path vs ?query / #anchor.
    let (path_part, suffix) = split_path_suffix(href);
    if path_part.is_empty() {
        return None;
    }
    // Wiki convention (mirrors `build_edges`): a bare or `/`-prefixed
    // wiki target is workspace-rooted, NOT source-relative. Only `./` or
    // `../` prefixes flip it to source-relative. Standard markdown
    // hrefs follow ordinary relative-path semantics.
    let normalized_target = if matches!(link.kind, markdown::links::LinkRefKind::Wiki)
        && !path_part.starts_with("./")
        && !path_part.starts_with("../")
    {
        format!("/{}", path_part.trim_start_matches('/'))
    } else {
        path_part.to_string()
    };
    let resolved_old = markdown::links::normalize_href(&normalized_target, src_old_dir)?;
    let resolved_new = mapping
        .get(&resolved_old)
        .cloned()
        .unwrap_or_else(|| resolved_old.clone());
    // If the target didn't move AND the source didn't move, nothing
    // to do; bail before allocating the replacement string.
    if resolved_old == resolved_new && src_old_dir == src_new_dir {
        return None;
    }
    // Reconstruct the href as a relative path. Workspace-rooted forms
    // (markdown `/path` and wiki bare `[[name]]`) read as filesystem-
    // rooted to anything that isn't chan's own renderer (browsers,
    // GitHub, Obsidian on export), so every rewrite pass migrates
    // them to the round-trippable relative form. Wiki bare `[[name]]`
    // resolves to workspace root by chan's pre-existing convention, so
    // wiki rewrites MUST use an explicit `./` or `../` prefix to be
    // unambiguous as relative.
    let rel = relative_from(src_new_dir, &resolved_new);
    let new_path = match link.kind {
        markdown::links::LinkRefKind::Wiki => {
            if rel.starts_with("../") || rel == "." {
                rel
            } else {
                format!("./{rel}")
            }
        }
        markdown::links::LinkRefKind::Markdown => {
            // Same shape as wiki except the bare form is meaningful
            // for standard markdown links (it's a sibling-relative
            // path), so we only emit the `./` prefix when the original
            // had it OR when the original was workspace-rooted.
            let dot_explicit = path_part.starts_with('/') || path_part.starts_with("./");
            if dot_explicit && !rel.starts_with("../") && rel != "." {
                format!("./{rel}")
            } else {
                rel
            }
        }
    };
    let new_href = format!("{new_path}{suffix}");
    if new_href == href {
        None
    } else {
        Some(new_href)
    }
}

/// Split a link href into (path, suffix) where suffix is the first
/// `?query` / `#anchor` and everything after it. Either side may be
/// empty; whichever delimiter appears first wins.
fn split_path_suffix(href: &str) -> (&str, &str) {
    let q = href.find('?');
    let a = href.find('#');
    let cut = match (q, a) {
        (Some(qi), Some(ai)) => Some(qi.min(ai)),
        (Some(qi), None) => Some(qi),
        (None, Some(ai)) => Some(ai),
        (None, None) => None,
    };
    match cut {
        Some(i) => (&href[..i], &href[i..]),
        None => (href, ""),
    }
}

#[cfg(test)]
mod cap_err_tests {
    use crate::error::ChanError;
    use crate::fs_ops::map_cap_err;
    use std::io;
    use std::path::Path;

    #[test]
    fn missing_kind_survives_cap_error_mapping() {
        for message in [
            "The system cannot find the file specified. (os error 2)",
            "The system cannot find the path specified. (os error 3)",
        ] {
            let mapped = map_cap_err(
                io::Error::new(io::ErrorKind::NotFound, message),
                Path::new("notes/x.md"),
            );
            assert_eq!(mapped.to_string(), format!("io error: {message}"));
            assert!(
                matches!(mapped, ChanError::NotFound(_)),
                "kind lost: {mapped:?}"
            );
        }
    }

    /// Pin the cap-std error-string match. If cap-std ever rewords
    /// the message we use to detect a sandbox escape, this test
    /// fails and we fix the matcher in `map_cap_err`. Without this
    /// pin a silent regression would let "you tried to escape" land
    /// as a generic `Io` and break `ChanError::SymlinkEscape`
    /// callers.
    #[test]
    fn maps_cap_std_escape_message_to_symlink_escape() {
        let e = io::Error::other("a path led outside of the filesystem");
        let mapped = map_cap_err(e, Path::new("notes/x.md"));
        assert!(matches!(mapped, ChanError::SymlinkEscape(_)));
    }

    #[test]
    fn maps_other_io_errors_passthrough_to_io() {
        let e = io::Error::new(io::ErrorKind::PermissionDenied, "denied");
        let mapped = map_cap_err(e, Path::new("notes/x.md"));
        assert!(matches!(mapped, ChanError::Io(_)));
    }
}

#[cfg(test)]
mod path_under_tests {
    use super::path_under;

    #[test]
    fn matches_exact_and_descendant() {
        assert!(path_under("notes", "notes"));
        assert!(path_under("notes/a.md", "notes"));
        assert!(path_under("notes/sub/a.md", "notes"));
    }

    #[test]
    fn empty_prefix_matches_anything() {
        assert!(path_under("any/thing.md", ""));
        assert!(path_under("any/thing.md", "/"));
    }

    #[test]
    fn rejects_sibling_prefix_share() {
        // "notes-archive" must not match scope "notes".
        assert!(!path_under("notes-archive/a.md", "notes"));
    }

    #[test]
    fn case_insensitive_ascii() {
        assert!(path_under("Notes/a.md", "notes"));
        assert!(path_under("notes/a.md", "NOTES"));
        assert!(path_under("Notes/Sub/a.md", "notes/sub"));
    }

    #[test]
    fn trailing_slash_on_prefix_is_normalized() {
        assert!(path_under("notes/a.md", "notes/"));
        assert!(path_under("notes", "notes/"));
    }

    #[test]
    fn does_not_panic_on_multibyte_paths() {
        // Real-world: a directory named with non-ASCII. The byte-level
        // boundary check shouldn't trip.
        assert!(path_under("Café/a.md", "Café"));
        assert!(!path_under("Other/a.md", "Café"));
    }
}

/// Convert links + tokens into graph edges. Wiki links and
/// internal markdown links produce `Link` edges; tokens produce
/// `Tag` / `Mention` edges. External links (http://, mailto:) are
/// dropped because they don't connect to anything else in the
/// workspace's graph.
///
/// Markdown link hrefs (`[label](href)`) and image embeds
/// (`![alt](src)`) are run through `markdown::normalize_href` so
/// `/abs` and `../rel` write the same workspace-relative dst as the
/// equivalent bare path. Wiki-link targets (`[[name]]`) keep the
/// existing workspace-rooted-by-default convention; an explicit `./`
/// or `..` prefix opts into source-relative resolution.
fn build_edges(
    src: &str,
    links: &[markdown::Link],
    tokens: &[markdown::Token],
) -> Vec<crate::graph::Edge> {
    use crate::graph::{Edge, EdgeKind};
    let source_dir = match src.rfind('/') {
        Some(i) => &src[..i],
        None => "",
    };
    let mut out = Vec::new();
    for l in links {
        // Wiki-link convention: bare `[[name]]` and `[[a/b]]` are
        // workspace-rooted (the picker has always inserted them this
        // way). An explicit `./` / `..` prefix flips to source-
        // relative. Markdown links use standard relative semantics.
        let normalize_target = if l.wiki && !is_relative_marker(&l.target) {
            format!("/{}", l.target.trim_start_matches('/'))
        } else {
            l.target.clone()
        };
        let Some(dst) = markdown::normalize_href(&normalize_target, source_dir) else {
            continue;
        };
        // Anchors only mean something for markdown targets (heading
        // refs like `note.md#section`). For images/PDFs/etc. the `#`
        // suffix is an Obsidian-style param (`img.png#width=300`),
        // not a heading anchor, so drop it.
        let (_, anchor) = split_anchor(&l.target);
        let anchor = if dst.ends_with(".md") { anchor } else { None };
        out.push(Edge {
            src: src.to_string(),
            dst,
            kind: EdgeKind::Link,
            anchor,
        });
    }
    for t in tokens {
        match t {
            markdown::Token::Tag { name } => out.push(Edge {
                src: src.to_string(),
                dst: format!("#{name}"),
                kind: EdgeKind::Tag,
                anchor: None,
            }),
            markdown::Token::Mention { name } => out.push(Edge {
                src: src.to_string(),
                dst: format!("@@{name}"),
                kind: EdgeKind::Mention,
                anchor: None,
            }),
        }
    }
    out
}

/// True when a wiki-link target opts into source-relative resolution
/// via a leading `./` or `..` segment. Plain `[[name]]` and `[[a/b]]`
/// stay workspace-rooted (the picker's existing convention).
fn is_relative_marker(target: &str) -> bool {
    target == "." || target == ".." || target.starts_with("./") || target.starts_with("../")
}

/// Split a link target into (path, anchor). `path#section` becomes
/// `("path", Some("section"))`; a target without `#` returns
/// `(target, None)`.
fn split_anchor(target: &str) -> (String, Option<String>) {
    match target.split_once('#') {
        Some((p, a)) if !a.is_empty() => (p.to_string(), Some(a.to_string())),
        _ => (target.to_string(), None),
    }
}

/// Directory listings, each read once, for asking of many paths whether
/// every component is listed byte for byte by the directory above it (see
/// [`Workspace::parent_lists_name`]). A pass that checks paths under few
/// directories pays one `read_dir` per directory, not one per path.
struct ListedNames {
    dir: Arc<cap_std::fs::Dir>,
    /// Entry names by directory path, `""` for the root; `None` for a
    /// directory that could not be listed.
    parents: HashMap<String, Option<HashSet<std::ffi::OsString>>>,
    /// The key the test hooks count this value's listings under, set by a
    /// [`ListedFiles`] that owns it, which counts its own lstats under it.
    #[cfg(any(test, feature = "test-hooks"))]
    hooks_key: Option<std::path::PathBuf>,
}

impl ListedNames {
    fn new(dir: Arc<cap_std::fs::Dir>) -> Self {
        Self {
            dir,
            parents: HashMap::new(),
            #[cfg(any(test, feature = "test-hooks"))]
            hooks_key: None,
        }
    }

    /// Whether every component of `rel`, from the root down, is listed byte
    /// for byte by the directory above it, or `None` when a directory on the
    /// way cannot be listed. It stops at the first component its directory
    /// does not list, so it never lists a directory under a spelling the
    /// directory above does not hold; a path at the root reads the root
    /// alone.
    fn lists(&mut self, rel: &str) -> Option<bool> {
        let dir = &self.dir;
        #[cfg(any(test, feature = "test-hooks"))]
        let hooks_key = self.hooks_key.as_deref();
        let mut start = 0;
        loop {
            let end = rel[start..].find('/').map_or(rel.len(), |at| start + at);
            let parent = if start == 0 { "" } else { &rel[..start - 1] };
            let names = self
                .parents
                .entry(parent.to_owned())
                .or_insert_with(|| {
                    #[cfg(any(test, feature = "test-hooks"))]
                    if let Some(key) = hooks_key {
                        listing_limit_test_hooks::record_listed_file_listing(key, parent);
                    }
                    list_names(dir, parent)
                })
                .as_ref()?;
            if !names.contains(std::ffi::OsStr::new(&rel[start..end])) {
                return Some(false);
            }
            if end == rel.len() {
                return Some(true);
            }
            start = end + 1;
        }
    }
}

fn list_names(dir: &cap_std::fs::Dir, parent: &str) -> Option<HashSet<std::ffi::OsString>> {
    let entries = if parent.is_empty() {
        dir.entries()
    } else {
        dir.read_dir(parent)
    }
    .ok()?;
    entries
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<std::io::Result<_>>()
        .ok()
}

/// The case-folding directory named by `CHAN_CASEFOLD_TEST_DIR`, for the
/// tests that need a case-insensitive volume, or `None` when it is unset.
/// The skip reason goes straight to stderr, past the test harness's output
/// capture, so a skipped run says so in the log instead of reading as a
/// pass. A directory that does not fold case fails the test.
#[cfg(test)]
pub(crate) fn casefold_test_dir(test: &str) -> Option<std::path::PathBuf> {
    use std::io::Write;
    let Some(dir) = std::env::var_os("CHAN_CASEFOLD_TEST_DIR") else {
        let _ = writeln!(
            std::io::stderr(),
            "{test}: skipped, CHAN_CASEFOLD_TEST_DIR names no case-folding directory"
        );
        return None;
    };
    let dir = std::path::PathBuf::from(dir);
    let probe = tempfile::TempDir::new_in(&dir).unwrap();
    std::fs::write(probe.path().join("Probe"), b"").unwrap();
    assert!(
        probe.path().join("probe").exists(),
        "CHAN_CASEFOLD_TEST_DIR={} does not fold case",
        dir.display()
    );
    Some(dir)
}

/// Rename `from` to `to` inside `dir` where the two differ only in case. A
/// Linux case-folding directory keeps the stored name on a direct rename
/// between two spellings of one name, so this goes through a temporary name
/// and leaves `to` stored, the state APFS reaches in one rename.
#[cfg(test)]
pub(crate) fn rename_case_only(dir: &Path, from: &str, to: &str) {
    let hop = dir.join("case-only-rename-hop");
    std::fs::rename(dir.join(from), &hop).unwrap();
    std::fs::rename(&hop, dir.join(to)).unwrap();
}

#[cfg(test)]
#[path = "workspace_rebuild_skip_tests.rs"]
mod rebuild_skip_tests;

#[cfg(test)]
#[path = "workspace_listing_cap_tests.rs"]
mod listing_cap_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::Library;
    use crate::rooted_fs::split_name_ext;
    use tempfile::TempDir;

    fn fixture() -> (TempDir, TempDir, Arc<Workspace>) {
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        (cfg, workspace_dir, workspace)
    }

    /// A workspace whose effective transfer ceiling is `cap`, so a boundary
    /// test can cross it without writing gigabytes. The ceiling is
    /// configuration now, which is exactly what makes this possible.
    fn fixture_with_transfer_cap(cap: u64) -> (TempDir, TempDir, Arc<Workspace>) {
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let config_path = cfg.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!("workspaces = []\n[transfer]\nmax_bytes = {cap}\n"),
        )
        .unwrap();
        let lib = Library::open_at(config_path).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        (cfg, workspace_dir, workspace)
    }

    fn await_recovery_ready(workspace: &Workspace) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !workspace.recovery_status().is_ready() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(
            workspace.recovery_status().is_ready(),
            "background startup recovery did not converge: {:?}",
            workspace.recovery_status()
        );
    }

    fn persisted_report_fixture() -> (TempDir, TempDir, Library, KnownWorkspace) {
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        let entry = lib.register_workspace(workspace_dir.path()).unwrap();
        std::fs::write(workspace_dir.path().join("baseline.md"), "# Baseline\n").unwrap();
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        workspace.report().unwrap();
        let report_path = workspace.paths().report.clone();
        drop(workspace);
        assert!(report_path.is_file(), "baseline report was not persisted");
        (cfg, workspace_dir, lib, entry)
    }

    fn open_without_starting_recovery(
        lib: &Library,
        entry: KnownWorkspace,
    ) -> (Arc<Workspace>, RecoveryPlan) {
        open_without_starting_recovery_with_index_options(
            lib,
            entry,
            crate::index::IndexOpenOptions::default(),
        )
    }

    fn open_without_starting_recovery_with_index_options(
        lib: &Library,
        entry: KnownWorkspace,
        index_options: crate::index::IndexOpenOptions,
    ) -> (Arc<Workspace>, RecoveryPlan) {
        let chan_home = lib.config_path().parent().unwrap().to_path_buf();
        Workspace::open(
            entry,
            lib.walk_filter(),
            lib.transfer_max_bytes(),
            &chan_home,
            index_options,
        )
        .unwrap()
    }

    #[cfg(feature = "embeddings")]
    #[test]
    fn lazy_index_reopen_retains_the_model_cache_directory() {
        let cfg = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let models = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        let entry = lib.register_workspace(root.path()).unwrap();
        let (mut workspace, _plan) = open_without_starting_recovery_with_index_options(
            &lib,
            entry,
            crate::index::IndexOpenOptions {
                models_dir: models.path().to_path_buf(),
            },
        );
        let workspace = Arc::get_mut(&mut workspace).unwrap();
        assert!(workspace.index.take().is_some());
        assert!(workspace.index.get().is_none());
        assert_eq!(
            workspace.index().unwrap().models_dir_for_test(),
            models.path()
        );
    }

    #[test]
    fn open_recovery_pause_rejects_a_duplicate_root_without_poisoning() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (_reached, _release) = arm_open_recovery_pause_for_test(root.clone());

        let duplicate = std::panic::catch_unwind(|| {
            arm_open_recovery_pause_for_test(root.clone());
        });
        assert!(duplicate.is_err());

        let removed = OPEN_RECOVERY_PAUSES
            .get()
            .unwrap()
            .lock()
            .unwrap()
            .remove(&root);
        assert!(removed.is_some());
    }

    #[test]
    fn persisted_report_recovery_survives_a_stopped_open_worker() {
        let (_cfg, root, lib, _entry) = persisted_report_fixture();
        std::fs::write(root.path().join("offline.md"), "# Offline\n").unwrap();
        let (worker_reached, worker_release) =
            arm_open_recovery_pause_for_test(root.path().canonicalize().unwrap());
        let workspace = lib.open_workspace(root.path()).unwrap();
        worker_reached
            .recv_timeout(std::time::Duration::from_secs(20))
            .expect("startup worker did not reach the pre-claim barrier");
        assert!(workspace.persisted_report_refresh_is_owed());

        let (stopped_tx, stopped_rx) = std::sync::mpsc::sync_channel(1);
        let workspace_for_stop = workspace.clone();
        let stopper = std::thread::spawn(move || {
            workspace_for_stop.stop_open_recovery();
            let _ = stopped_tx.send(());
        });
        if stopped_rx
            .recv_timeout(std::time::Duration::from_secs(20))
            .is_err()
        {
            let _ = worker_release.send(());
            stopper.join().unwrap();
            panic!("startup worker did not stop at the pre-claim barrier");
        }
        stopper.join().unwrap();
        assert!(workspace.persisted_report_refresh_is_owed());

        let pass = workspace.begin_recovery().expect("open pass is pending");
        assert_eq!(pass.action, RecoveryAction::Reconcile);
        workspace.reconcile().unwrap();
        workspace.refresh_persisted_report_if_owed().unwrap();
        workspace
            .finish_recovery(pass, RecoveryOutcome::Complete)
            .unwrap();

        assert!(!workspace.persisted_report_refresh_is_owed());
        assert!(workspace
            .report()
            .unwrap()
            .files
            .iter()
            .any(|file| file.path == "offline.md"));
    }

    #[test]
    fn persisted_report_recovery_failure_stays_owed_and_requeues() {
        let (_cfg, _root, lib, entry) = persisted_report_fixture();
        let (workspace, _plan) = open_without_starting_recovery(&lib, entry);
        let pass = workspace.begin_recovery().expect("open pass is pending");
        workspace.reconcile().unwrap();
        arm_report_refresh_probe(workspace.root().to_path_buf(), true);

        let error = workspace
            .refresh_persisted_report_if_owed()
            .expect_err("injected refresh must fail");
        assert!(error
            .to_string()
            .contains("injected persisted report refresh failure"));
        workspace
            .finish_recovery(pass, RecoveryOutcome::Retry)
            .unwrap();

        assert!(workspace.persisted_report_refresh_is_owed());
        assert_eq!(workspace.recovery_status().pending, Some(pass));
        assert_eq!(take_report_refresh_attempts(workspace.root()), 1);
    }

    #[test]
    fn startup_recovery_observation_retains_error_and_isolates_roots() {
        let (_healthy_cfg, healthy_root, healthy_lib, _entry) = persisted_report_fixture();
        let healthy = healthy_lib.open_workspace(healthy_root.path()).unwrap();
        healthy.join_open_recovery();
        let healthy_before = healthy.recovery_observation_for_test();

        let (_cfg, root, lib, _entry) = persisted_report_fixture();
        arm_report_refresh_probe(root.path().canonicalize().unwrap(), true);
        let workspace = lib.open_workspace(root.path()).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while workspace.recovery_worker_running_for_test() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(!workspace.recovery_worker_running_for_test());
        let status = workspace.recovery_status();
        let observed = workspace.recovery_observation_for_test();
        assert!(workspace.recovery_is_unowned(), "{status:?} {observed:?}");
        assert_eq!(status.pending.unwrap().action, RecoveryAction::Reconcile);
        assert!(
            observed
                .last_error
                .as_deref()
                .is_some_and(|error| error.contains("injected persisted report refresh failure")),
            "{observed:?}"
        );
        assert!(
            observed
                .events
                .iter()
                .any(|event| event.contains("finish") && event.contains("Retry")),
            "{observed:?}"
        );
        assert!(
            observed
                .events
                .iter()
                .any(|event| event == "worker exit panicking=false"),
            "{observed:?}"
        );
        let healthy_after = healthy.recovery_observation_for_test();
        assert_eq!(healthy_after.events, healthy_before.events);
        assert_eq!(healthy_after.last_result, healthy_before.last_result);
        assert_eq!(healthy_after.last_error, healthy_before.last_error);
        assert_eq!(take_report_refresh_attempts(workspace.root()), 1);
    }

    #[test]
    fn startup_recovery_observation_distinguishes_active_write_lock_wait() {
        let (_cfg, root, lib, _entry) = persisted_report_fixture();
        let (reached, release) =
            arm_open_recovery_pause_for_test(root.path().canonicalize().unwrap());
        let workspace = lib.open_workspace(root.path()).unwrap();
        reached
            .recv_timeout(std::time::Duration::from_secs(20))
            .expect("startup worker did not reach preclaim pause");
        let serial = workspace.write_serial.lock().unwrap();
        release.send(()).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !workspace
            .recovery_observation_for_test()
            .events
            .iter()
            .any(|event| event == "reconcile before write_serial")
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let observed = workspace.recovery_observation_for_test();
        assert!(
            observed
                .events
                .iter()
                .any(|event| event == "reconcile before write_serial"),
            "{observed:?}"
        );
        assert!(
            !observed
                .events
                .iter()
                .any(|event| event == "reconcile acquired write_serial"),
            "{observed:?}"
        );
        assert!(workspace.recovery_status().active.is_some());
        assert!(workspace.recovery_worker_running_for_test());
        assert!(!workspace.recovery_is_unowned());
        drop(serial);
        workspace.join_open_recovery();
        assert!(workspace.recovery_status().is_ready());
    }

    #[test]
    fn persisted_report_recovery_refreshes_only_once() {
        let (_cfg, _root, lib, entry) = persisted_report_fixture();
        let (workspace, _plan) = open_without_starting_recovery(&lib, entry);
        let pass = workspace.begin_recovery().expect("open pass is pending");
        workspace.reconcile().unwrap();
        arm_report_refresh_probe(workspace.root().to_path_buf(), false);

        workspace.refresh_persisted_report_if_owed().unwrap();
        workspace
            .finish_recovery(pass, RecoveryOutcome::Complete)
            .unwrap();

        let later_generation = workspace.request_recovery(RecoveryAction::Reconcile);
        let later = workspace.begin_recovery().expect("later pass is pending");
        assert_eq!(later.generation, later_generation);
        workspace.reconcile().unwrap();
        workspace.refresh_persisted_report_if_owed().unwrap();
        workspace
            .finish_recovery(later, RecoveryOutcome::Complete)
            .unwrap();

        assert!(!workspace.persisted_report_refresh_is_owed());
        assert_eq!(take_report_refresh_attempts(workspace.root()), 1);
    }

    #[cfg(unix)]
    #[test]
    fn persisted_report_refresh_probe_uses_the_workspace_canonical_root() {
        use std::os::unix::fs::symlink;

        let cfg = TempDir::new().unwrap();
        let real_root = TempDir::new().unwrap();
        let raw_root = cfg.path().join("workspace-alias");
        symlink(real_root.path(), &raw_root).unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        let entry = lib.register_workspace(&raw_root).unwrap();
        std::fs::write(real_root.path().join("baseline.md"), "# Baseline\n").unwrap();
        let workspace = lib.open_workspace(&raw_root).unwrap();
        workspace.report().unwrap();
        drop(workspace);

        let (workspace, _plan) = open_without_starting_recovery(&lib, entry);
        assert_ne!(workspace.root(), raw_root);
        arm_report_refresh_probe(workspace.root().to_path_buf(), false);
        workspace.refresh_persisted_report_if_owed().unwrap();

        assert_eq!(take_report_refresh_attempts(workspace.root()), 1);
    }

    #[test]
    fn persisted_report_refresh_restores_the_obligation_after_unwind() {
        let (_cfg, _root, lib, entry) = persisted_report_fixture();
        let (workspace, _plan) = open_without_starting_recovery(&lib, entry);
        arm_report_refresh_panic_probe(workspace.root().to_path_buf());

        let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            workspace.refresh_persisted_report_if_owed().unwrap();
        }));
        assert!(unwind.is_err(), "the panic probe did not fire");
        assert!(workspace.persisted_report_refresh_is_owed());

        workspace
            .refresh_persisted_report_if_owed()
            .expect("the next claimant must be able to retry after an unwind");
        assert!(!workspace.persisted_report_refresh_is_owed());
        assert_eq!(take_report_refresh_attempts(workspace.root()), 2);
    }

    #[test]
    fn recovery_generation_signal_during_active_forces_follow_up() {
        let (_cfg, _root, workspace) = fixture();
        assert!(workspace.recovery_status().is_ready());

        let first_generation = workspace.request_policy_recovery(RecoveryAction::Reconcile);
        let first = workspace.begin_recovery().unwrap();
        assert_eq!(first.generation, first_generation);
        assert_eq!(first.action, RecoveryAction::Reconcile);

        let second_generation = workspace.request_policy_recovery(RecoveryAction::FullRebuild);
        assert!(second_generation > first_generation);
        let during = workspace.recovery_status();
        assert_eq!(during.active, Some(first));
        assert_eq!(
            during.pending,
            Some(RecoveryPass {
                generation: second_generation,
                action: RecoveryAction::FullRebuild,
            })
        );
        assert!(!during.is_ready());

        let after_first = workspace
            .finish_recovery(first, RecoveryOutcome::Complete)
            .unwrap();
        assert_eq!(after_first.completed_generation, first_generation);
        assert_eq!(
            after_first.required_action(),
            Some(RecoveryAction::FullRebuild)
        );

        let second = workspace.begin_recovery().unwrap();
        workspace
            .finish_recovery(second, RecoveryOutcome::Complete)
            .unwrap();
        assert!(workspace.recovery_status().is_ready());
    }

    #[test]
    fn readiness_projection_exposes_active_and_follow_up_generations() {
        let (_cfg, _root, workspace) = fixture();
        let first_generation = workspace.request_policy_recovery(RecoveryAction::Reconcile);
        let first = workspace.begin_recovery().unwrap();
        let required_generation = workspace.request_policy_recovery(RecoveryAction::FullRebuild);

        let readiness = workspace.readiness();
        assert_eq!(
            serde_json::to_value(readiness).unwrap(),
            serde_json::json!({
                "state": "recovering",
                "generation": required_generation.get(),
                "completed_generation": 0,
                "required_action": "full_rebuild",
                "active_generation": first_generation.get(),
                "pending_generation": required_generation.get(),
            })
        );

        workspace
            .finish_recovery(first, RecoveryOutcome::Complete)
            .unwrap();
    }

    #[test]
    fn recovery_generation_provider_errors_coalesce_one_pending_pass() {
        let (_cfg, _root, workspace) = fixture();
        workspace.request_recovery(RecoveryAction::Reconcile);
        let active = workspace.begin_recovery().unwrap();

        let pending_generation = workspace.request_recovery(RecoveryAction::Reconcile);
        assert_eq!(
            workspace.request_recovery(RecoveryAction::Reconcile),
            pending_generation
        );
        assert_eq!(
            workspace.request_recovery(RecoveryAction::FullRebuild),
            pending_generation
        );

        let status = workspace.recovery_status();
        assert_eq!(status.generation, pending_generation);
        assert_eq!(
            status.pending,
            Some(RecoveryPass {
                generation: pending_generation,
                action: RecoveryAction::FullRebuild,
            })
        );

        workspace
            .finish_recovery(active, RecoveryOutcome::Complete)
            .unwrap();
        let follow_up = workspace.begin_recovery().unwrap();
        assert_eq!(follow_up.generation, pending_generation);
        assert_eq!(follow_up.action, RecoveryAction::FullRebuild);
    }

    #[test]
    fn recovery_generation_policy_requests_advance_and_discard_stale_tag() {
        let (_cfg, _root, workspace) = fixture();
        let stale_generation = workspace.request_policy_recovery(RecoveryAction::Replay);
        let current_generation = workspace.request_policy_recovery(RecoveryAction::Reconcile);

        assert!(current_generation > stale_generation);
        assert_eq!(workspace.generation(), current_generation);
        let current = workspace.begin_recovery().unwrap();
        assert_eq!(current.generation, current_generation);
        assert_eq!(current.action, RecoveryAction::Reconcile);
        assert!(workspace
            .finish_recovery(
                RecoveryPass {
                    generation: stale_generation,
                    action: RecoveryAction::Replay,
                },
                RecoveryOutcome::Complete,
            )
            .is_err());
        assert_eq!(workspace.recovery_status().active, Some(current));
    }

    fn assert_waits_for_write_serial(
        workspace: &Arc<Workspace>,
        operation: impl FnOnce(Arc<Workspace>) + Send + 'static,
    ) {
        let guard = workspace.write_serial.lock().unwrap();
        let worker_workspace = Arc::clone(workspace);
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (completed_tx, completed_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            operation(worker_workspace);
            completed_tx.send(()).unwrap();
        });

        started_rx.recv().unwrap();
        assert!(
            completed_rx
                .recv_timeout(std::time::Duration::from_millis(250))
                .is_err(),
            "derived-state mutation bypassed write_serial"
        );
        drop(guard);
        completed_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("derived-state mutation did not resume after write_serial released");
        worker.join().unwrap();
    }

    #[test]
    fn serialize_all_derived_mutations_share_write_serial() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("a.md", "# a\nserial-token\n").unwrap();

        assert_waits_for_write_serial(&workspace, |workspace| {
            workspace.index_file("a.md").unwrap();
        });
        assert_waits_for_write_serial(&workspace, |workspace| {
            workspace.replay_pending_writes().unwrap();
        });
        assert_waits_for_write_serial(&workspace, |workspace| {
            workspace.reconcile().unwrap();
        });
        assert_waits_for_write_serial(&workspace, |workspace| {
            workspace.reindex(None).unwrap();
        });
    }

    #[test]
    fn oversized_incremental_index_declines_before_write_serial() {
        let (_cfg, root, workspace) = fixture();
        let path = root.path().join("oversized.md");
        std::fs::File::create(&path)
            .unwrap()
            .set_len(TEXT_WRITE_LIMIT + 1)
            .unwrap();

        let guard = workspace.write_serial.lock().unwrap();
        let worker_workspace = Arc::clone(&workspace);
        let (completed_tx, completed_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let result = worker_workspace.index_file("oversized.md");
            completed_tx.send(result).unwrap();
        });

        let result = completed_rx.recv_timeout(std::time::Duration::from_millis(250));
        drop(guard);
        worker.join().unwrap();
        result
            .expect("oversized stat gate waited for write_serial")
            .unwrap();
        assert!(!workspace
            .graph()
            .unwrap()
            .files()
            .unwrap()
            .contains(&"oversized.md".to_string()));
    }

    struct ChannelWatchCallback(std::sync::Mutex<std::sync::mpsc::Sender<crate::WatchEvent>>);

    impl crate::WatchCallback for ChannelWatchCallback {
        fn on_event(&self, event: crate::WatchEvent) {
            let _ = self.0.lock().unwrap().send(event);
        }
    }

    #[test]
    fn serialize_report_mutation_uses_write_serial() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("report.md", "# before\n").unwrap();
        workspace.report().unwrap();

        let (event_tx, event_rx) = std::sync::mpsc::channel();
        let callback: Arc<dyn crate::WatchCallback> =
            Arc::new(ChannelWatchCallback(std::sync::Mutex::new(event_tx)));
        let fan = ReportFanOut::new(
            callback,
            Arc::clone(&workspace.report),
            Arc::clone(&workspace.write_serial),
            Arc::clone(&workspace.persisted_report_refresh),
        );

        let guard = workspace.write_serial.lock().unwrap();
        workspace.write_text("report.md", "# after\n").unwrap();
        let generation = workspace.generation();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            fan.on_event(crate::WatchEvent::file(
                crate::WatchKind::Modified,
                "report.md",
                generation,
            ));
        });
        started_rx.recv().unwrap();
        assert!(
            event_rx
                .recv_timeout(std::time::Duration::from_millis(250))
                .is_err(),
            "report mutation bypassed write_serial"
        );
        drop(guard);
        event_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("report mutation did not resume after write_serial released");
        worker.join().unwrap();
    }

    #[test]
    fn a_watcher_loss_rescans_the_report_on_the_pass_it_requests() {
        let (_cfg, root, workspace) = fixture();
        await_recovery_ready(&workspace);
        workspace.write_text("seen.md", "# Seen\n").unwrap();
        workspace.report().unwrap();
        // Written behind the watcher's back: the loss below stands for the
        // event the provider dropped.
        std::fs::write(root.path().join("unseen.md"), "# Unseen\n").unwrap();
        let (event_tx, _event_rx) = std::sync::mpsc::channel();
        let callback: Arc<dyn crate::WatchCallback> =
            Arc::new(ChannelWatchCallback(std::sync::Mutex::new(event_tx)));
        let fan = ReportFanOut::new(
            callback,
            Arc::clone(&workspace.report),
            Arc::clone(&workspace.write_serial),
            Arc::clone(&workspace.persisted_report_refresh),
        );
        let listed = |workspace: &Workspace| {
            workspace
                .report()
                .unwrap()
                .files
                .iter()
                .any(|file| file.path == "unseen.md")
        };

        fan.on_event(crate::WatchEvent::loss(workspace.generation()));
        assert!(!listed(&workspace), "no event named unseen.md");

        // The pass the loss requests, claimed and run the way chan-server's
        // recovery coordinator runs it.
        let required = workspace.request_recovery(RecoveryAction::FullRebuild);
        let pass = workspace
            .begin_recovery()
            .expect("the loss's pass is pending");
        assert_eq!(pass.generation, required);
        workspace
            .run_full_rebuild_pass(
                pass,
                None,
                &crate::progress::NoProgress,
                SearchAggression::Balanced,
            )
            .unwrap();
        workspace.refresh_persisted_report_if_owed().unwrap();
        workspace
            .finish_recovery(pass, RecoveryOutcome::Complete)
            .unwrap();

        assert!(workspace.recovery_status().is_ready());
        assert!(
            listed(&workspace),
            "the recovery pass a watcher loss requested left the report stale"
        );
    }

    #[test]
    fn a_watcher_loss_during_a_report_refresh_leaves_the_refresh_owed() {
        let (_cfg, _root, workspace) = fixture();
        await_recovery_ready(&workspace);
        workspace.report().unwrap();
        let (event_tx, _event_rx) = std::sync::mpsc::channel();
        let callback: Arc<dyn crate::WatchCallback> =
            Arc::new(ChannelWatchCallback(std::sync::Mutex::new(event_tx)));
        let fan = ReportFanOut::new(
            callback,
            Arc::clone(&workspace.report),
            Arc::clone(&workspace.write_serial),
            Arc::clone(&workspace.persisted_report_refresh),
        );

        // A refresh claimed before the loss arrived, whose scan may predate
        // the events the provider dropped.
        *workspace.persisted_report_refresh.lock().unwrap() = PersistedReportRefresh::Refreshing;
        let mut refresh = PersistedReportRefreshGuard {
            state: &workspace.persisted_report_refresh,
            settled: false,
        };
        fan.on_event(crate::WatchEvent::loss(workspace.generation()));
        refresh.settled = true;
        drop(refresh);

        assert!(
            workspace.persisted_report_refresh_is_owed(),
            "a refresh that overlapped a watcher loss settled the obligation"
        );
    }

    /// A watcher loss during a refresh keeps the refresh exclusive: a second
    /// caller is refused while the first still runs, rather than starting a
    /// rescan beside it.
    #[test]
    fn a_watcher_loss_during_a_report_refresh_keeps_it_exclusive() {
        let (_cfg, _root, workspace) = fixture();
        await_recovery_ready(&workspace);
        workspace.report().unwrap();
        let (event_tx, _event_rx) = std::sync::mpsc::channel();
        let callback: Arc<dyn crate::WatchCallback> =
            Arc::new(ChannelWatchCallback(std::sync::Mutex::new(event_tx)));
        let fan = ReportFanOut::new(
            callback,
            Arc::clone(&workspace.report),
            Arc::clone(&workspace.write_serial),
            Arc::clone(&workspace.persisted_report_refresh),
        );

        *workspace.persisted_report_refresh.lock().unwrap() = PersistedReportRefresh::Refreshing;
        let refresh = PersistedReportRefreshGuard {
            state: &workspace.persisted_report_refresh,
            settled: false,
        };
        fan.on_event(crate::WatchEvent::loss(workspace.generation()));
        let second = workspace.refresh_persisted_report_if_owed();
        assert!(
            second
                .as_ref()
                .is_err_and(|error| error.to_string().contains("already running")),
            "a second refresh started beside the first after a watcher loss: {second:?}"
        );
        drop(refresh);
    }

    #[test]
    fn serialize_queries_and_file_streams_remain_lock_free() {
        let (_cfg, _root, workspace) = fixture();
        workspace
            .write_text("query.md", "# query\nlock-free-token\n")
            .unwrap();
        workspace.index_file("query.md").unwrap();
        workspace.report().unwrap();

        let guard = workspace.write_serial.lock().unwrap();
        let worker_workspace = Arc::clone(&workspace);
        let (completed_tx, completed_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            assert_eq!(
                worker_workspace.read_text("query.md").unwrap(),
                "# query\nlock-free-token\n"
            );
            let bytes = worker_workspace
                .read_bytes_bounded("query.md")
                .unwrap()
                .collect::<Result<Vec<_>>>()
                .unwrap()
                .concat();
            assert_eq!(bytes, b"# query\nlock-free-token\n");
            assert!(!worker_workspace
                .search(
                    "lock-free-token",
                    &SearchOpts {
                        mode: crate::SearchMode::Bm25,
                        limit: 10,
                        scope: None,
                    },
                )
                .unwrap()
                .hits
                .is_empty());
            assert!(!worker_workspace
                .graph()
                .unwrap()
                .files()
                .unwrap()
                .is_empty());
            assert!(worker_workspace.report_if_available().unwrap().is_some());
            completed_tx.send(()).unwrap();
        });
        completed_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("query or file stream waited for write_serial");
        drop(guard);
        worker.join().unwrap();
    }

    #[test]
    fn write_then_read_text_round_trips() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("notes/a.md", "hello").unwrap();
        assert_eq!(workspace.read_text("notes/a.md").unwrap(), "hello");
    }

    #[test]
    fn bounded_reader_reports_shrink_instead_of_short_success() {
        let (_cfg, root, workspace) = fixture();
        let path = root.path().join("shrinking.bin");
        std::fs::File::create(&path)
            .unwrap()
            .set_len((BINARY_STREAM_CHUNK_SIZE * 24) as u64)
            .unwrap();
        let mut reader = workspace.read_bytes_bounded("shrinking.bin").unwrap();
        assert_eq!(
            reader.next().unwrap().unwrap().len(),
            BINARY_STREAM_CHUNK_SIZE
        );

        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_len(0)
            .unwrap();

        let remainder: Vec<_> = reader.collect();
        assert!(
            remainder.iter().any(Result::is_err),
            "a short body would disagree with the declared open-time size"
        );
    }

    #[test]
    fn read_text_sniffs_unknown_extension_text() {
        // B11: the editable-text gate falls back to a content sniff for
        // files the extension classifier types as Other. A UTF-8,
        // NUL-free `.service` file opens; a NUL-bearing one does not.
        let (_cfg, root, workspace) = fixture();
        std::fs::write(root.path().join("app.service"), "[Unit]\nX=1\n").unwrap();
        std::fs::write(root.path().join("blob.weird"), [b'o', b'k', 0u8, 9]).unwrap();

        assert!(workspace.sniff_is_text("app.service"));
        assert_eq!(workspace.read_text("app.service").unwrap(), "[Unit]\nX=1\n");

        assert!(!workspace.sniff_is_text("blob.weird"));
        assert!(matches!(
            workspace.read_text("blob.weird"),
            Err(ChanError::NotEditableText(_))
        ));
    }

    #[test]
    fn rename_log_redirect_closes_chains_without_resolving_destination_keys() {
        let mut log = HashMap::new();
        redirect(&mut log, "a", "b");
        redirect(&mut log, "b", "c");
        assert_eq!(
            log,
            HashMap::from([
                ("a".to_string(), "c".to_string()),
                ("b".to_string(), "c".to_string()),
            ])
        );

        redirect(&mut log, "d", "a");
        assert_eq!(
            log,
            HashMap::from([
                ("a".to_string(), "c".to_string()),
                ("b".to_string(), "c".to_string()),
                ("d".to_string(), "a".to_string()),
            ])
        );
    }

    #[test]
    fn rename_log_persists_across_workspace_reopen() {
        // Simulate "process kill after a rename, restart": rename
        // A.md -> B.md once, drop the workspace (and so the in-memory
        // log), then re-open. The persisted sidecar must hydrate
        // the new in-memory log so a subsequent rename B.md -> C.md
        // still knows that A.md once mapped to B.md.
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();

        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        // Resolve paths after register so the lookup uses the
        // registry-assigned metadata key rather than guessing from
        // the path.
        let paths = lib.workspace_paths_for(workspace_dir.path()).unwrap();
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        workspace.write_text("A.md", "# A\n").unwrap();
        workspace.rename_with_link_rewrite("A.md", "B.md").unwrap();

        // Sidecar must exist with the (A -> B) entry.
        let log_path = paths.graph_dir.join(RENAME_LOG_FILE);
        assert!(
            log_path.exists(),
            "rename_log.json should exist after first rename"
        );
        let raw = std::fs::read(&log_path).unwrap();
        let parsed: std::collections::HashMap<String, String> =
            serde_json::from_slice(&raw).unwrap();
        assert_eq!(parsed.get("A.md").map(String::as_str), Some("B.md"));

        // Drop and re-open: in-memory log starts empty, hydrates
        // from the sidecar.
        drop(workspace);
        let workspace2 = lib.open_workspace(workspace_dir.path()).unwrap();
        {
            let mem = workspace2.rename_log.lock().unwrap();
            assert_eq!(
                mem.get("A.md").map(String::as_str),
                Some("B.md"),
                "rename log should reload from disk: {:?}",
                *mem,
            );
        }
        // A follow-up rename transitively updates both old and new
        // names so the entry rewrite covers the cross-process chain.
        workspace2.rename_with_link_rewrite("B.md", "C.md").unwrap();
        {
            let mem = workspace2.rename_log.lock().unwrap();
            assert_eq!(mem.get("A.md").map(String::as_str), Some("C.md"));
            assert_eq!(mem.get("B.md").map(String::as_str), Some("C.md"));
        }
        let raw2 = std::fs::read(&log_path).unwrap();
        let parsed2: std::collections::HashMap<String, String> =
            serde_json::from_slice(&raw2).unwrap();
        assert_eq!(parsed2.get("A.md").map(String::as_str), Some("C.md"));
        assert_eq!(parsed2.get("B.md").map(String::as_str), Some("C.md"));

        // A successful reindex clears both the in-memory map and the
        // sidecar so a stale name doesn't outlive its usefulness.
        workspace2.reindex(None).unwrap();
        assert!(workspace2.rename_log.lock().unwrap().is_empty());
        assert!(
            !log_path.exists(),
            "rename_log.json should be removed after reindex",
        );
    }

    #[test]
    fn needs_rebuild_flag_tracks_marker() {
        // Pre-stamp the rebuild.inprogress marker as if a prior
        // reindex had been killed between graph rebuild and BM25
        // commit. Workspace::open must schedule a full rebuild without
        // performing it on the caller.
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();

        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        // Stamp the marker AFTER register so the metadata key is
        // known. Open then drop the workspace once to let the metadata
        // skeleton (graph_dir) come into existence before we plant
        // the marker; otherwise create_dir_all does the same work
        // but explicit-open is the production code path.
        let paths = lib.workspace_paths_for(workspace_dir.path()).unwrap();
        std::fs::create_dir_all(&paths.graph_dir).unwrap();
        let marker = paths.graph_dir.join(REBUILD_MARKER);
        std::fs::write(&marker, b"started_at = 1\n").unwrap();

        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        await_recovery_ready(&workspace);
        assert!(
            !workspace.needs_rebuild(),
            "startup recovery should clear needs_rebuild()",
        );
        assert!(
            !marker.exists(),
            "marker file should be gone after a clean reindex",
        );

        // Sanity: a fresh workspace without a marker reports false from
        // the start so consumers don't reindex every time they open
        // a known-clean workspace.
        let workspace2_dir = TempDir::new().unwrap();
        lib.register_workspace(workspace2_dir.path()).unwrap();
        let workspace2 = lib.open_workspace(workspace2_dir.path()).unwrap();
        assert!(!workspace2.needs_rebuild());
    }

    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "recovery-worker begin-probe timing is sensitive to macOS CI scheduling; recovery correctness is covered by the other recovery tests on all platforms"
    )]
    fn stopping_seeded_full_rebuild_releases_workspace_for_reopen() {
        use std::sync::mpsc::RecvTimeoutError;
        use std::time::Duration;

        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let root = workspace_dir.path();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        let registered_root = lib.register_workspace(root).unwrap().root_path;
        std::fs::write(root.join("a.md"), "# A\nbody\n").unwrap();
        let paths = lib.workspace_paths_for(root).unwrap();
        std::fs::create_dir_all(&paths.graph_dir).unwrap();
        std::fs::write(
            paths.graph_dir.join(REBUILD_MARKER),
            b"started_at = simulated\n",
        )
        .unwrap();

        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        arm_open_rebuild_probe(registered_root, started_tx, release_rx);
        let workspace = lib.open_workspace(root).unwrap();
        started_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("seeded full rebuild did not begin");

        let (stopped_tx, stopped_rx) = std::sync::mpsc::channel();
        let workspace_for_stop = Arc::clone(&workspace);
        let stopper = std::thread::spawn(move || {
            workspace_for_stop.stop_open_recovery();
            let _ = stopped_tx.send(());
        });
        let stopped = stopped_rx.recv_timeout(Duration::from_millis(500));
        if stopped == Err(RecvTimeoutError::Timeout) {
            let _ = release_tx.send(());
        }
        stopper.join().unwrap();
        assert!(
            stopped.is_ok(),
            "startup full rebuild ignored the recovery worker stop signal"
        );

        let weak = Arc::downgrade(&workspace);
        drop(workspace);
        assert_eq!(
            weak.strong_count(),
            0,
            "stopped recovery worker retained the workspace"
        );
        assert!(
            crate::lock::is_free(&paths.lock),
            "stopped recovery worker retained the workspace flock"
        );

        let reopened = lib
            .open_workspace(root)
            .expect("workspace should reopen immediately after recovery teardown");
        reopened.stop_open_recovery();
    }

    /// A test's end of one armed index-teardown barrier. Dropping it lets the
    /// teardown go on and waits, within the barrier's budget, for the thread
    /// that ran it to exit, so a failed assertion strands no thread and no
    /// temporary directory is removed under a teardown still running.
    struct IndexTeardownBarrier {
        root: std::path::PathBuf,
        reached: std::sync::mpsc::Receiver<()>,
        release: Option<std::sync::mpsc::SyncSender<()>>,
        exited: std::sync::mpsc::Receiver<()>,
    }

    impl IndexTeardownBarrier {
        fn arm(root: &std::path::Path) -> Self {
            let (reached_tx, reached) = std::sync::mpsc::sync_channel(1);
            let (release, release_rx) = std::sync::mpsc::sync_channel(1);
            let (exited_tx, exited) = std::sync::mpsc::sync_channel(1);
            let replaced = INDEX_TEARDOWN_PAUSES
                .get_or_init(Default::default)
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(
                    root.to_path_buf(),
                    IndexTeardownPause {
                        reached: reached_tx,
                        release: release_rx,
                        exited: exited_tx,
                    },
                );
            assert!(
                replaced.is_none(),
                "index teardown barrier already armed for {}",
                root.display()
            );
            Self {
                root: root.to_path_buf(),
                reached,
                release: Some(release),
                exited,
            }
        }

        fn wait_reached(&self) {
            self.reached
                .recv_timeout(INDEX_TEARDOWN_PAUSE_BUDGET)
                .expect("no teardown reached the index barrier");
        }

        /// Let the teardown go on and wait for its thread to exit; true when
        /// it exited within the budget. A barrier no teardown reached is
        /// disarmed, which reads as an exit at once.
        fn release_and_join(&mut self) -> bool {
            self.release = None;
            if let Some(pauses) = INDEX_TEARDOWN_PAUSES.get() {
                pauses
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&self.root);
            }
            self.exited.recv_timeout(INDEX_TEARDOWN_PAUSE_BUDGET)
                == Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
        }
    }

    impl Drop for IndexTeardownBarrier {
        fn drop(&mut self) {
            self.release_and_join();
        }
    }

    /// What the rest of the process sees of a workspace whose last handle is
    /// gone and whose index is about to be torn down.
    #[derive(Debug, PartialEq, Eq)]
    struct AtIndexTeardown {
        workspace_upgrades: bool,
        index_writer_held: bool,
        direct_admission: String,
        library_open: String,
    }

    #[derive(Clone, Copy)]
    enum FinalOwner {
        OrdinaryThread,
        StartupRecoveryWorker,
    }

    const TEARDOWN_NOTE: &str = "# teardown\nadmission-teardown-token stays searchable\n";

    /// A same-root open admitted while the previous handle's index writer is
    /// still alive finds that writer's lock held and cannot recover its
    /// index, so admission has to outlast the index. `owner` is the thread
    /// that drops the last handle and so runs the teardown.
    fn assert_admission_outlives_index_teardown(owner: FinalOwner) {
        let cfg = TempDir::new().unwrap();
        let root_dir = TempDir::new().unwrap();
        let root = root_dir.path().canonicalize().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(&root).unwrap();
        let paths = lib.workspace_paths_for(&root).unwrap();
        let initial = lib.open_workspace(&root).unwrap();
        initial.stop_open_recovery();
        initial.write_text("note.md", TEARDOWN_NOTE).unwrap();
        initial.reindex(None).unwrap();
        assert!(initial.recovery_status().is_ready());

        let (old, worker_release) = match owner {
            FinalOwner::OrdinaryThread => (initial, None),
            FinalOwner::StartupRecoveryWorker => {
                drop(initial);
                let (reached, release) = arm_open_recovery_pause_for_test(root.clone());
                let old = lib.open_workspace(&root).unwrap();
                reached
                    .recv_timeout(std::time::Duration::from_secs(20))
                    .expect("the startup worker did not reach its claim");
                // The worker's join handle stays in its slot, so the teardown
                // it runs meets its own thread there.
                assert!(old.recovery_worker.worker.lock().unwrap().is_some());
                (old, Some(release))
            }
        };
        let indexed_docs = old.index.get().map(|index| index.stats().indexed_docs);
        assert!(
            indexed_docs.is_some_and(|docs| docs > 0),
            "the old index is not initialized and populated: {indexed_docs:?}"
        );
        let mut barrier = IndexTeardownBarrier::arm(old.root());
        let weak = Arc::downgrade(&old);
        let dropper = match worker_release {
            Some(release) => {
                drop(old);
                assert_eq!(
                    weak.strong_count(),
                    1,
                    "the startup worker does not hold the last handle"
                );
                release.send(()).unwrap();
                None
            }
            None => {
                assert_eq!(Arc::strong_count(&old), 1);
                Some(std::thread::spawn(move || drop(old)))
            }
        };

        barrier.wait_reached();
        let observed = AtIndexTeardown {
            workspace_upgrades: weak.upgrade().is_some(),
            index_writer_held: Index::open(&root, &paths.index)
                .err()
                .is_some_and(|error| format!("{error:?}").contains("LockBusy")),
            direct_admission: match WorkspaceLock::acquire(&paths.lock, &root) {
                Ok(lock) => {
                    drop(lock);
                    "admitted".to_string()
                }
                Err(error) => format!("refused: {error:?}"),
            },
            library_open: match lib.open_workspace(&root) {
                Ok(admitted) => {
                    admitted.stop_open_recovery();
                    "admitted".to_string()
                }
                Err(error) => format!("refused: {error:?}"),
            },
        };
        assert_eq!(
            observed,
            AtIndexTeardown {
                workspace_upgrades: false,
                index_writer_held: true,
                direct_admission: "refused: WorkspaceAlreadyOpen".to_string(),
                library_open: "refused: WorkspaceAlreadyOpen".to_string(),
            },
            "admission was given up before the index teardown"
        );

        assert!(
            barrier.release_and_join(),
            "the thread running the teardown did not exit"
        );
        if let Some(dropper) = dropper {
            dropper.join().unwrap();
        }
        assert!(
            crate::lock::is_free(&paths.lock),
            "a finished teardown kept admission"
        );

        let reopened = lib
            .open_workspace(&root)
            .expect("the root reopens once the teardown is over");
        let indexed_docs = reopened.index.get().map(|index| index.stats().indexed_docs);
        assert!(
            indexed_docs.is_some_and(|docs| docs > 0),
            "the reopen did not get the populated index: {indexed_docs:?}"
        );
        await_recovery_ready(&reopened);
        let recovery = reopened.recovery_observation_for_test();
        assert!(
            recovery.events.front().is_some_and(|plan| {
                plan.contains("readiness=Populated") && plan.contains("action=Some(Reconcile)")
            }),
            "the reopen did not plan an ordinary reconcile: {recovery:?}"
        );
        assert_eq!(recovery.last_error, None, "{recovery:?}");
        let opts = SearchOpts {
            mode: crate::SearchMode::Bm25,
            limit: 10,
            scope: None,
        };
        let hits = reopened.search("admission-teardown-token", &opts).unwrap();
        assert!(hits.hits.iter().any(|hit| hit.path == "note.md"));
        assert_eq!(reopened.read_text("note.md").unwrap(), TEARDOWN_NOTE);
    }

    #[test]
    fn admission_outlives_index_teardown_run_by_an_ordinary_thread() {
        assert_admission_outlives_index_teardown(FinalOwner::OrdinaryThread);
    }

    #[test]
    fn admission_outlives_index_teardown_run_by_the_startup_worker() {
        assert_admission_outlives_index_teardown(FinalOwner::StartupRecoveryWorker);
    }

    /// Snapshot of the queryable end state of a workspace. Two workspaces
    /// (or two states of the same workspace) are "converged" when these
    /// fields match: same graph node set, same search results for a
    /// known token. Used by the crash-recovery tests below as a
    /// convergence oracle.
    #[derive(Debug, PartialEq, Eq)]
    struct RecoveryState {
        graph_files: Vec<String>,
        hit_paths: Vec<String>,
    }

    fn capture_recovery_state(workspace: &Workspace, probe_token: &str) -> RecoveryState {
        let mut graph_files = workspace.graph().unwrap().files().unwrap();
        graph_files.sort();
        let opts = crate::workspace::SearchOpts {
            mode: crate::SearchMode::Bm25,
            limit: 100,
            scope: None,
        };
        let mut hit_paths: Vec<String> = workspace
            .search(probe_token, &opts)
            .unwrap()
            .hits
            .into_iter()
            .map(|h| h.path)
            .collect();
        hit_paths.sort();
        hit_paths.dedup();
        RecoveryState {
            graph_files,
            hit_paths,
        }
    }

    /// Stand up a workspace with a fixed content set so the
    /// crash-recovery tests can compare "what a clean reindex
    /// produces" against "what a post-crash reindex produces."
    fn populate_recoverable_workspace(lib: &Library, root: &std::path::Path) -> &'static str {
        let workspace = lib.open_workspace(root).unwrap();
        workspace
            .write_text("alpha.md", "# alpha\n[[beta]] crash-probe-token in alpha\n")
            .unwrap();
        workspace
            .write_text("beta.md", "# beta\nback to [[alpha]]\n")
            .unwrap();
        workspace
            .write_text("notes/sub.md", "# sub\ncrash-probe-token here too\n")
            .unwrap();
        "crash-probe-token"
    }

    #[test]
    fn reindex_converges_after_marker_only_crash() {
        // Simulate the simplest crash shape: previous run finished
        // building the index but died before clearing the marker.
        // The recovery action ("reindex once more") must produce the
        // same end state as the original clean build. If it does
        // not, recovery is destructive (loses data) or non-idempotent
        // (visible churn between two equivalent states).
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        let probe = populate_recoverable_workspace(&lib, workspace_dir.path());
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        workspace.reindex(None).unwrap();
        let baseline = capture_recovery_state(&workspace, probe);
        drop(workspace);

        // Plant the marker as if the previous reindex had not
        // managed to clear it. Don't touch any other state; we want
        // to isolate the "marker present, store intact" recovery.
        let paths = lib.workspace_paths_for(workspace_dir.path()).unwrap();
        let marker = paths.graph_dir.join(REBUILD_MARKER);
        std::fs::write(&marker, b"started_at = simulated\n").unwrap();

        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        await_recovery_ready(&workspace);
        assert!(
            !workspace.needs_rebuild(),
            "background reindex must clear the flag"
        );
        let recovered = capture_recovery_state(&workspace, probe);
        assert_eq!(
            recovered, baseline,
            "post-crash reindex must converge to the clean-build state",
        );
    }

    #[test]
    fn reindex_converges_after_partial_index_corruption() {
        // Harder crash shape: previous run died between the graph
        // commit and the BM25 commit. We simulate by tearing down
        // the on-disk BM25 segments and re-stamping the marker,
        // leaving the graph DB intact. Reopening must surface the
        // marker, and a follow-up reindex must rebuild BM25 to the
        // same shape as a clean build.
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        let probe = populate_recoverable_workspace(&lib, workspace_dir.path());
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        workspace.reindex(None).unwrap();
        let baseline = capture_recovery_state(&workspace, probe);
        drop(workspace);

        // Simulate the crash: nuke the on-disk BM25 dir + plant
        // the marker. The graph DB stays (graph rebuild ran first
        // and committed), index config stays, vector store stays.
        let paths = lib.workspace_paths_for(workspace_dir.path()).unwrap();
        let bm25_dir = paths.index.join("bm25");
        if bm25_dir.exists() {
            std::fs::remove_dir_all(&bm25_dir).unwrap();
        }
        std::fs::create_dir_all(&paths.graph_dir).unwrap();
        std::fs::write(
            paths.graph_dir.join(REBUILD_MARKER),
            b"started_at = simulated\n",
        )
        .unwrap();

        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        await_recovery_ready(&workspace);
        let recovered = capture_recovery_state(&workspace, probe);
        assert_eq!(
            recovered, baseline,
            "post-crash reindex must rebuild BM25 to the same shape",
        );
        assert!(!workspace.needs_rebuild());
    }

    #[test]
    fn reset_workspace_completes_after_partial_wipe() {
        // Simulate "reset_workspace crashed after wiping some subsystem
        // dirs but before getting to others." Calling reset_workspace
        // again must complete the wipe without erroring on the
        // already-missing dirs. Resumability of destructive ops is
        // load-bearing: a UI that retries on transient failure
        // would otherwise refuse to ever cleanly reset.
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        {
            let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
            workspace.write_text("a.md", "alpha\n").unwrap();
            workspace.reindex(None).unwrap();
            workspace.put_session("win-1", b"layout").unwrap();
        }

        let paths = lib.workspace_paths_for(workspace_dir.path()).unwrap();
        assert!(paths.index.exists());
        assert!(paths.graph_db.parent().unwrap().exists());
        assert!(paths.sessions.exists());

        // Simulate the crash: index + sessions removed, graph still
        // there. reset_workspace(State) must mop up the rest without
        // tripping over the missing dirs.
        std::fs::remove_dir_all(&paths.index).unwrap();
        std::fs::remove_dir_all(&paths.sessions).unwrap();
        assert!(paths.graph_db.parent().unwrap().exists());

        let report = lib
            .reset_workspace(workspace_dir.path(), crate::ResetMode::State)
            .unwrap();
        // removed_entries reflects what THIS reset actually wiped;
        // we don't pin a number, only that the operation completed
        // and the post-condition is a clean state.
        let _ = report;
        assert!(!paths.index.exists());
        assert!(!paths.graph_db.parent().unwrap().exists());
        assert!(!paths.sessions.exists());

        // Registry row survives a State-mode reset (Everything would
        // drop it). The workspace is reopenable and reindexes from
        // scratch with no leaked state.
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        workspace.reindex(None).unwrap();
        assert!(!workspace.needs_rebuild());
    }

    #[test]
    fn reindex_consumes_pending_rename_log_after_reopen() {
        // Cross-process rename chain: a rename produces a durable
        // log entry; if the process dies before the next reindex,
        // the next open hydrates that log and the next reindex must
        // converge the graph to the post-rename tree. End state must
        // match what a clean build of the renamed tree would produce.
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        let probe = "rename-recovery-token";
        {
            let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
            workspace
                .write_text("orig.md", &format!("# orig\n{probe} body\n"))
                .unwrap();
            workspace.reindex(None).unwrap();
            workspace
                .rename_with_link_rewrite("orig.md", "renamed.md")
                .unwrap();
        }
        // After drop, the rename_log sidecar must still be present.
        let paths = lib.workspace_paths_for(workspace_dir.path()).unwrap();
        let log_path = paths.graph_dir.join(RENAME_LOG_FILE);
        assert!(
            log_path.exists(),
            "rename_log must persist across drop so the next process can replay it",
        );

        // Reopen + reindex; the recovered state must show the
        // renamed file and only the renamed file, with no trace of
        // the original.
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        workspace.reindex(None).unwrap();
        let recovered = capture_recovery_state(&workspace, probe);
        assert!(
            recovered.graph_files.iter().any(|f| f == "renamed.md"),
            "graph must reflect the renamed path: {:?}",
            recovered.graph_files,
        );
        assert!(
            !recovered.graph_files.iter().any(|f| f == "orig.md"),
            "graph must not retain the pre-rename path: {:?}",
            recovered.graph_files,
        );
        assert_eq!(
            recovered.hit_paths,
            vec!["renamed.md".to_string()],
            "search must hit only the renamed file",
        );
        assert!(
            !log_path.exists(),
            "rename_log must be cleared after a successful reindex",
        );
    }

    #[test]
    fn pending_writes_journal_is_empty_on_a_clean_path() {
        // A successful index_file must leave no trace in the
        // journal: enter -> record -> graph -> index -> clear.
        // Without this, every save would leak a journal entry and
        // the next open would always flag needs_replay_writes.
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        workspace.write_text("a.md", "# a\nbody\n").unwrap();
        workspace.index_file("a.md").unwrap();
        assert!(workspace.pending_writes().is_empty());
        assert!(!workspace.needs_replay_writes());

        // Persisted form: the JSON file should be gone (empty map
        // is serialized as "no file" so the journal dir stays
        // visually clean across normal use).
        let paths = lib.workspace_paths_for(workspace_dir.path()).unwrap();
        assert!(!paths.graph_dir.join(PENDING_WRITES_FILE).exists());
    }

    #[test]
    fn write_text_does_not_wait_for_indexer_serial_lock() {
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();

        // Hold the indexer serialization lock, then race a small write
        // against it. write_text must NOT acquire write_serial, so the
        // write completes while we still hold the guard.
        //
        // The recv timeout is a DEADLOCK BACKSTOP, not a latency budget.
        // If write_text wrongly took write_serial it would block forever
        // (we hold the lock), so the test needs *some* ceiling to fail
        // instead of hang. It is deliberately generous so scheduling jitter on
        // a loaded CI runner cannot trip a false failure. A correct write
        // finishes in microseconds; only the bug path approaches this ceiling.
        let guard = workspace.write_serial.lock().unwrap();
        let workspace_for_write = workspace.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            workspace_for_write
                .write_text("fast.md", "# fast\nbody\n")
                .unwrap();
            tx.send(()).unwrap();
        });

        let completed = rx.recv_timeout(std::time::Duration::from_secs(10));
        drop(guard);
        writer.join().unwrap();
        completed.expect("write_text blocked on the indexer serial lock (deadlock backstop hit)");
        assert_eq!(workspace.read_text("fast.md").unwrap(), "# fast\nbody\n");
    }

    #[test]
    fn pending_writes_journal_replay_converges_after_simulated_crash() {
        // Simulate the crash window: a journal entry is left behind
        // as if index_file had committed graph but died before the
        // search index commit (or before journal_clear). Reopen,
        // verify the flag, replay, verify convergence.
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        let probe = "pending-recovery-token";
        {
            let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
            workspace
                .write_text("a.md", &format!("# a\n{probe} body\n"))
                .unwrap();
            // Stamp a journal entry as if index_file had crashed
            // mid-call, BEFORE running any backend commits. The
            // file's content is fresh on disk; neither graph nor
            // index have seen it yet.
            let mut map = HashMap::new();
            map.insert("a.md".to_string(), PendingOp::Index);
            persist_pending_writes(&workspace.paths.graph_dir, &map).unwrap();
        }

        // Reopen schedules the durable journal replay off the caller.
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        await_recovery_ready(&workspace);
        assert!(!workspace.needs_replay_writes());
        assert!(workspace.pending_writes().is_empty());

        let opts = crate::workspace::SearchOpts {
            mode: crate::SearchMode::Bm25,
            limit: 10,
            scope: None,
        };
        let hits = workspace.search(probe, &opts).unwrap();
        assert_eq!(hits.hits.len(), 1);
        assert_eq!(hits.hits[0].path, "a.md");
        assert!(workspace
            .graph()
            .unwrap()
            .files()
            .unwrap()
            .iter()
            .any(|f| f == "a.md"));
    }

    #[test]
    fn pending_writes_replay_degrades_index_op_to_forget_when_file_is_gone() {
        // index_file was journaled before the crash, but between
        // the crash and the replay the user deleted the file from
        // disk. Replay must degrade to forget so the journal entry
        // does not perpetually fail trying to index a missing file.
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        {
            let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
            workspace.write_text("ghost.md", "# ghost\nbody\n").unwrap();
            // Index the file so graph + BM25 see it...
            workspace.index_file("ghost.md").unwrap();
            // ...then plant a journal entry as if a follow-up
            // index_file had crashed, and remove the file from
            // disk to simulate "user also deleted it before
            // process restart."
            std::fs::remove_file(workspace_dir.path().join("ghost.md")).unwrap();
            let mut map = HashMap::new();
            map.insert("ghost.md".to_string(), PendingOp::Index);
            persist_pending_writes(&workspace.paths.graph_dir, &map).unwrap();
        }

        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        await_recovery_ready(&workspace);
        assert!(!workspace.needs_replay_writes());

        // After replay the entry should be gone from both backends.
        let opts = crate::workspace::SearchOpts {
            mode: crate::SearchMode::Bm25,
            limit: 10,
            scope: None,
        };
        assert!(workspace.search("ghost", &opts).unwrap().hits.is_empty());
        assert!(!workspace
            .graph()
            .unwrap()
            .files()
            .unwrap()
            .iter()
            .any(|f| f == "ghost.md"));
    }

    #[test]
    fn pending_writes_journal_handles_forget_op() {
        // Symmetric to the index_op replay test: a forget_file
        // call that crashed mid-flight has its journal entry
        // replayed and the backends converge to "no entry."
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        {
            let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
            workspace
                .write_text("doomed.md", "# doomed\nbody\n")
                .unwrap();
            workspace.index_file("doomed.md").unwrap();
            // Simulate: forget_file was about to run but crashed
            // after journaling. File is still on disk; journal
            // says "forget."
            let mut map = HashMap::new();
            map.insert("doomed.md".to_string(), PendingOp::Forget);
            persist_pending_writes(&workspace.paths.graph_dir, &map).unwrap();
        }

        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        await_recovery_ready(&workspace);

        let opts = crate::workspace::SearchOpts {
            mode: crate::SearchMode::Bm25,
            limit: 10,
            scope: None,
        };
        assert!(workspace.search("doomed", &opts).unwrap().hits.is_empty());
        assert!(!workspace
            .graph()
            .unwrap()
            .files()
            .unwrap()
            .iter()
            .any(|f| f == "doomed.md"));
    }

    #[test]
    fn reconcile_repairs_txt_with_stamp_but_no_index_entry() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("notes.txt", "repairtoken\n").unwrap();
        workspace.reindex(None).unwrap();
        let stamps = workspace.graph().unwrap().files_with_stat().unwrap();
        assert_eq!(stamps.len(), 1);
        assert_eq!(stamps[0].0, "notes.txt");
        let opts = SearchOpts {
            mode: crate::SearchMode::Bm25,
            ..SearchOpts::default()
        };
        assert_eq!(
            workspace.search("repairtoken", &opts).unwrap().hits.len(),
            1
        );
        workspace.index().unwrap().forget("notes.txt").unwrap();
        assert!(workspace
            .search("repairtoken", &opts)
            .unwrap()
            .hits
            .is_empty());
        assert_eq!(
            workspace.graph().unwrap().files_with_stat().unwrap(),
            stamps
        );

        let report = workspace.reconcile().unwrap();
        let hits = workspace.search("repairtoken", &opts).unwrap().hits;
        assert_eq!(
            hits.len(),
            1,
            "missing index entry was not repaired: {report:?}"
        );
        assert_eq!(hits[0].path, "notes.txt");
        assert_eq!(report.upserted, ["notes.txt"]);
        assert!(workspace.reconcile().unwrap().upserted.is_empty());
    }

    #[test]
    fn reconcile_is_noop_for_txt_without_chunks() {
        let (_cfg, _root, workspace) = fixture();
        for (rel, text) in [
            ("empty.txt", ""),
            ("whitespace.txt", " \t\r\n\n"),
            ("frontmatter.txt", "---\ntitle: Metadata only\n---\n\n"),
        ] {
            workspace.write_text(rel, text).unwrap();
        }
        workspace.reindex(None).unwrap();
        assert!(workspace.index().unwrap().known_paths().unwrap().is_empty());
        assert_eq!(
            workspace.graph().unwrap().files_with_stat().unwrap().len(),
            3
        );
        for pass in 0..2 {
            arm_derived_state_read_probe(workspace.root().to_path_buf());
            let report = workspace.reconcile().unwrap();
            let reads = take_derived_state_reads(workspace.root());
            assert!(report.upserted.is_empty(), "{report:?}");
            assert!(report.forgotten.is_empty(), "{report:?}");
            assert!(report.failed.is_empty(), "{report:?}");
            assert_eq!(report.unchanged, 3);
            // The rebuild stamps text without settling what the index holds
            // for it, so the first pass may read a stamped file once to learn
            // that its content has no chunks. Later passes must not.
            if pass == 1 {
                assert!(
                    reads.is_empty(),
                    "second pass re-read chunkless text: {reads:?}"
                );
            }
        }
    }

    /// The pass that discovers a `.txt` it cannot decode records it, and the
    /// next pass leaves it alone: no read, no index write, no failure entry.
    /// `warm` runs the discovery after a full rebuild, which is how a cold
    /// open reaches reconcile; otherwise the graph starts empty.
    fn assert_undecodable_txt_is_recorded_once(warm: bool) {
        let (_cfg, root, workspace) = fixture();
        workspace
            .write_text("good.md", "# good\ngoodtoken\n")
            .unwrap();
        std::fs::write(root.path().join("bad.txt"), [0xffu8, 0xfe, 0xfd]).unwrap();
        if warm {
            workspace.reindex(None).unwrap();
        }
        let opts = SearchOpts {
            mode: crate::SearchMode::Bm25,
            ..SearchOpts::default()
        };

        arm_derived_state_read_probe(workspace.root().to_path_buf());
        let first = workspace.reconcile().unwrap();
        let first_reads = take_derived_state_reads(workspace.root());
        // Positive control for the instrument: the discovering pass reads
        // the file, so an empty second read list means something.
        assert!(
            first_reads.contains(&"bad.txt".to_string()),
            "{first_reads:?}; {first:?}"
        );
        assert_eq!(first.failed, ["bad.txt"], "{first:?}");
        assert!(workspace
            .index()
            .unwrap()
            .known_paths()
            .unwrap()
            .iter()
            .all(|path| path != "bad.txt"));

        arm_derived_state_read_probe(workspace.root().to_path_buf());
        let second = workspace.reconcile().unwrap();
        let second_reads = take_derived_state_reads(workspace.root());
        assert!(
            !second_reads.contains(&"bad.txt".to_string()),
            "second pass read the undecodable file again: {second_reads:?}; {second:?}"
        );
        assert!(second.failed.is_empty(), "{second:?}");
        assert!(second.upserted.is_empty(), "{second:?}");
        assert_eq!(second.unchanged, 2, "{second:?}");
        assert_eq!(workspace.search("goodtoken", &opts).unwrap().hits.len(), 1);

        // Recorded is not ignored: a rewrite that decodes is picked up. The
        // size differs, so this holds even within the same mtime second.
        std::fs::write(root.path().join("bad.txt"), "rewrittentoken\n").unwrap();
        let third = workspace.reconcile().unwrap();
        assert_eq!(third.upserted, ["bad.txt"], "{third:?}");
        assert_eq!(
            workspace.search("rewrittentoken", &opts).unwrap().hits[0].path,
            "bad.txt"
        );
    }

    #[test]
    fn reconcile_records_an_undecodable_txt_once() {
        assert_undecodable_txt_is_recorded_once(false);
    }

    #[test]
    fn reconcile_records_an_undecodable_txt_once_after_a_rebuild() {
        assert_undecodable_txt_is_recorded_once(true);
    }

    fn assert_reconcile_retains_existing_file_missed_by_walk(rel: &str) {
        let (_cfg, root, workspace) = fixture();
        workspace.write_text(rel, "walkgaptoken\n").unwrap();
        workspace
            .write_text("source.md", &format!("[target]({rel})\n"))
            .unwrap();
        workspace.reindex(None).unwrap();
        let opts = SearchOpts {
            mode: crate::SearchMode::Bm25,
            ..SearchOpts::default()
        };
        assert_eq!(
            workspace.search("walkgaptoken", &opts).unwrap().hits.len(),
            1
        );
        assert_eq!(workspace.graph().unwrap().backlinks(rel).unwrap().len(), 1);

        RECONCILE_WALK_SKIP.with(|skip| *skip.borrow_mut() = Some(rel.to_owned()));
        let report = workspace.reconcile().unwrap();
        assert!(root.path().join(rel).is_file());
        let hits = workspace.search("walkgaptoken", &opts).unwrap().hits;
        let backlinks = workspace.graph().unwrap().backlinks(rel).unwrap();
        assert_eq!(
            (hits.len(), backlinks.len()),
            (1, 1),
            "existing file lost derived data: {hits:?}; {backlinks:?}; {report:?}"
        );
        assert_eq!(hits[0].path, rel);
        assert!(report.forgotten.is_empty(), "{report:?}");
        assert!(report.upserted.is_empty(), "{report:?}");
    }

    #[test]
    fn reconcile_retains_existing_txt_missed_by_walk() {
        assert_reconcile_retains_existing_file_missed_by_walk("nested/notes.txt");
    }

    #[test]
    fn reconcile_retains_existing_markdown_missed_by_walk() {
        assert_reconcile_retains_existing_file_missed_by_walk("nested/notes.md");
    }

    #[test]
    fn reconcile_is_noop_for_unchanged_txt() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("notes.txt", "plain text\n").unwrap();
        workspace.reindex(None).unwrap();
        for _ in 0..2 {
            let report = workspace.reconcile().unwrap();
            assert!(report.upserted.is_empty(), "{report:?}");
            assert!(report.forgotten.is_empty(), "{report:?}");
            assert_eq!(report.unchanged, 1);
        }
        assert!(workspace.graph().unwrap().files().unwrap().is_empty());
    }

    #[test]
    fn reconcile_forgets_txt_removed_offline() {
        let (_cfg, root, workspace) = fixture();
        workspace
            .write_text("notes.txt", "vanishedtoken\n")
            .unwrap();
        workspace.reindex(None).unwrap();
        let opts = SearchOpts {
            mode: crate::SearchMode::Bm25,
            ..SearchOpts::default()
        };
        assert_eq!(
            workspace.search("vanishedtoken", &opts).unwrap().hits.len(),
            1
        );
        std::fs::remove_file(root.path().join("notes.txt")).unwrap();
        let report = workspace.reconcile().unwrap();
        let hits = workspace.search("vanishedtoken", &opts).unwrap().hits;
        assert!(
            hits.is_empty(),
            "deleted text remains searchable: {hits:?}; {report:?}"
        );
        assert_eq!(report.forgotten, ["notes.txt"]);
    }

    #[test]
    fn reconcile_forgets_txt_orphaned_in_index() {
        let (_cfg, root, workspace) = fixture();
        workspace.write_text("orphan.txt", "orphantoken\n").unwrap();
        workspace.index_file("orphan.txt").unwrap();
        workspace
            .graph()
            .unwrap()
            .forget_file("orphan.txt")
            .unwrap();
        std::fs::remove_file(root.path().join("orphan.txt")).unwrap();
        let report = workspace.reconcile().unwrap();
        assert!(
            workspace.index().unwrap().known_paths().unwrap().is_empty(),
            "{report:?}"
        );
        assert_eq!(report.forgotten, ["orphan.txt"]);
    }

    #[test]
    fn reconcile_picks_up_modified_txt() {
        let (_cfg, root, workspace) = fixture();
        workspace.write_text("notes.txt", "oldtoken\n").unwrap();
        workspace.reindex(None).unwrap();
        std::fs::write(
            root.path().join("notes.txt"),
            "replacementtoken with a new size\n",
        )
        .unwrap();
        let report = workspace.reconcile().unwrap();
        assert_eq!(report.upserted, ["notes.txt"]);
        let opts = SearchOpts {
            mode: crate::SearchMode::Bm25,
            ..SearchOpts::default()
        };
        assert!(workspace.search("oldtoken", &opts).unwrap().hits.is_empty());
        assert_eq!(
            workspace.search("replacementtoken", &opts).unwrap().hits[0].path,
            "notes.txt"
        );
        assert!(workspace.reconcile().unwrap().upserted.is_empty());
    }

    #[test]
    fn txt_reindex_keeps_inbound_markdown_backlinks() {
        let (_cfg, _root, workspace) = fixture();
        workspace
            .write_text("source.md", "[notes](notes.txt)\n")
            .unwrap();
        workspace.write_text("notes.txt", "plain text\n").unwrap();
        workspace.reindex(None).unwrap();
        let graph = workspace.graph().unwrap();
        assert_eq!(graph.backlinks("notes.txt").unwrap().len(), 1);
        workspace.reconcile().unwrap();
        let after_reconcile = graph.backlinks("notes.txt").unwrap();
        // Restore the source edge so the save check independently observes loss.
        workspace.index_file("source.md").unwrap();
        workspace
            .write_text("notes.txt", "saved plain text\n")
            .unwrap();
        workspace.index_file("notes.txt").unwrap();
        let after_save = graph.backlinks("notes.txt").unwrap();
        assert_eq!(
            (after_reconcile.len(), after_save.len()),
            (1, 1),
            "backlinks after reconcile: {after_reconcile:?}; after save: {after_save:?}"
        );
    }

    /// A note linking to a `.txt` whose bytes do not decode keeps that
    /// backlink across reconcile passes, and the `.txt` keeps its
    /// recorded row: stamped at its stat and marked as putting nothing
    /// in the index.
    #[test]
    fn reconcile_keeps_backlinks_to_an_undecodable_txt() {
        let (_cfg, root, workspace) = fixture();
        std::fs::write(root.path().join("bad.txt"), [0xffu8, 0xfe, 0xfd]).unwrap();
        workspace
            .write_text("note.md", "# note\n[bad](bad.txt)\n")
            .unwrap();
        let graph = workspace.graph().unwrap();
        for pass in 1..=2 {
            let report = workspace.reconcile().unwrap();
            let backlinks = graph.backlinks("bad.txt").unwrap();
            assert_eq!(
                backlinks.iter().map(|e| e.src.as_str()).collect::<Vec<_>>(),
                ["note.md"],
                "pass {pass}: backlinks to bad.txt: {backlinks:?}; {report:?}"
            );
            assert_eq!(
                graph.paths_without_index_entry().unwrap(),
                ["bad.txt"],
                "pass {pass}: bad.txt has no recorded row; {report:?}"
            );
        }
    }

    #[test]
    fn forget_file_keeps_inbound_markdown_links() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("a.md", "# a\n[b](b.md)\n").unwrap();
        workspace
            .write_text("b.md", "# b\nforgettoken\n[c](c.md)\n")
            .unwrap();
        workspace.write_text("c.md", "# c\n").unwrap();
        workspace.reindex(None).unwrap();
        let graph = workspace.graph().unwrap();
        assert_eq!(graph.backlinks("b.md").unwrap().len(), 1);
        assert_eq!(graph.neighbors("b.md").unwrap().len(), 1);

        workspace.forget_file("b.md").unwrap();

        let inbound = graph.backlinks("b.md").unwrap();
        assert_eq!(
            inbound.len(),
            1,
            "a.md's link into b.md did not survive the forget: {inbound:?}"
        );
        assert_eq!(inbound[0].src, "a.md");
        let outgoing = graph.neighbors("b.md").unwrap();
        assert!(
            outgoing.is_empty(),
            "b.md's own links survived the forget: {outgoing:?}"
        );
        assert!(graph.backlinks("c.md").unwrap().is_empty());
        assert!(!graph.files().unwrap().contains(&"b.md".to_string()));
        let opts = SearchOpts {
            mode: crate::SearchMode::Bm25,
            ..SearchOpts::default()
        };
        assert!(workspace
            .search("forgettoken", &opts)
            .unwrap()
            .hits
            .is_empty());
    }

    #[test]
    fn reconcile_keeps_inbound_links_across_scope_exclusion() {
        let (_cfg, _root, workspace) = fixture();
        workspace
            .write_text("notes/a.md", "# a\n[atticked](../attic/b.md)\n")
            .unwrap();
        workspace
            .write_text("attic/b.md", "# b\nattictoken\n")
            .unwrap();
        workspace.reindex(None).unwrap();
        let graph = workspace.graph().unwrap();
        let opts = SearchOpts {
            mode: crate::SearchMode::Bm25,
            ..SearchOpts::default()
        };
        assert_eq!(graph.backlinks("attic/b.md").unwrap().len(), 1);
        assert_eq!(workspace.search("attictoken", &opts).unwrap().hits.len(), 1);

        workspace
            .set_excluded_dirs(vec!["attic".to_string()])
            .unwrap();
        let excluded = workspace.reconcile().unwrap();
        assert_eq!(excluded.forgotten, ["attic/b.md"], "{excluded:?}");
        assert!(workspace
            .search("attictoken", &opts)
            .unwrap()
            .hits
            .is_empty());
        let inbound = graph.backlinks("attic/b.md").unwrap();
        assert_eq!(
            inbound.len(),
            1,
            "excluding attic/ dropped notes/a.md's link into it: {inbound:?}"
        );

        workspace.set_excluded_dirs(vec![]).unwrap();
        let included = workspace.reconcile().unwrap();
        assert_eq!(included.upserted, ["attic/b.md"], "{included:?}");
        assert_eq!(graph.backlinks("attic/b.md").unwrap().len(), 1);
        assert_eq!(workspace.search("attictoken", &opts).unwrap().hits.len(), 1);
    }

    #[test]
    fn reconcile_repairs_markdown_with_node_but_no_index_entry() {
        let (_cfg, _root, workspace) = fixture();
        workspace
            .write_text("notes.md", "# notes\nrepairmdtoken\n")
            .unwrap();
        workspace.index_file("notes.md").unwrap();
        let opts = SearchOpts {
            mode: crate::SearchMode::Bm25,
            ..SearchOpts::default()
        };
        assert_eq!(
            workspace.search("repairmdtoken", &opts).unwrap().hits.len(),
            1
        );
        workspace.index().unwrap().forget("notes.md").unwrap();
        assert!(workspace
            .search("repairmdtoken", &opts)
            .unwrap()
            .hits
            .is_empty());
        assert_eq!(workspace.graph().unwrap().files().unwrap(), ["notes.md"]);

        let report = workspace.reconcile().unwrap();
        let hits = workspace.search("repairmdtoken", &opts).unwrap().hits;
        assert_eq!(
            hits.len(),
            1,
            "markdown file with a node and no index entry was not repaired: {report:?}"
        );
        assert_eq!(hits[0].path, "notes.md");
        assert_eq!(report.upserted, ["notes.md"]);

        arm_derived_state_read_probe(workspace.root().to_path_buf());
        let second = workspace.reconcile().unwrap();
        let reads = take_derived_state_reads(workspace.root());
        assert!(second.upserted.is_empty(), "{second:?}");
        assert!(reads.is_empty(), "repaired file read again: {reads:?}");
    }

    #[test]
    fn reconcile_does_not_reread_markdown_without_chunks() {
        let (_cfg, _root, workspace) = fixture();
        for (rel, text) in [
            ("blank.md", "\n\n"),
            ("frontmatter.md", "---\ntitle: Metadata only\n---\n"),
        ] {
            workspace.write_text(rel, text).unwrap();
        }
        workspace.reindex(None).unwrap();
        assert!(workspace.index().unwrap().known_paths().unwrap().is_empty());
        assert_eq!(workspace.graph().unwrap().files().unwrap().len(), 2);
        for pass in 0..2 {
            arm_derived_state_read_probe(workspace.root().to_path_buf());
            let report = workspace.reconcile().unwrap();
            let reads = take_derived_state_reads(workspace.root());
            assert!(report.upserted.is_empty(), "{report:?}");
            assert!(report.forgotten.is_empty(), "{report:?}");
            assert!(report.failed.is_empty(), "{report:?}");
            assert_eq!(report.unchanged, 2);
            // The rebuild writes a document row without settling what the
            // index holds for it, so the first pass may read each file once
            // to learn that its content has no chunks. Later passes must not.
            if pass == 1 {
                assert!(
                    reads.is_empty(),
                    "second pass re-read chunkless markdown: {reads:?}"
                );
            }
        }
    }

    #[test]
    fn reconcile_is_noop_when_disk_matches_graph() {
        // Steady state after a clean reindex: every file on disk
        // has a graph row with matching mtime. Reconcile must
        // touch nothing and report all-unchanged.
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        workspace.write_text("a.md", "# a\nalpha\n").unwrap();
        workspace.write_text("b.md", "# b\nbeta\n").unwrap();
        workspace.reindex(None).unwrap();

        let report = workspace.reconcile().unwrap();
        assert!(report.upserted.is_empty());
        assert!(report.forgotten.is_empty());
        assert_eq!(report.unchanged, 2);
    }

    #[test]
    fn reconcile_picks_up_files_added_offline() {
        // Simulate "user added files while the watcher was down":
        // the graph snapshot is missing entries that exist on disk.
        // Reconcile must index them and end state must match a
        // fresh reindex.
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        workspace.write_text("a.md", "# a\nalpha\n").unwrap();
        workspace.reindex(None).unwrap();
        // Add a file directly through write_text (skip index_file
        // to mimic "watcher missed it").
        workspace
            .write_text("c.md", "# c\nreconcile-token gamma\n")
            .unwrap();

        let report = workspace.reconcile().unwrap();
        assert_eq!(report.upserted, vec!["c.md".to_string()]);
        assert!(report.forgotten.is_empty());
        assert_eq!(report.unchanged, 1);

        // End state matches a clean reindex: search hits c.md.
        let opts = crate::workspace::SearchOpts {
            mode: crate::SearchMode::Bm25,
            limit: 10,
            scope: None,
        };
        let hits = workspace.search("reconcile-token", &opts).unwrap();
        assert_eq!(hits.hits.len(), 1);
        assert_eq!(hits.hits[0].path, "c.md");
    }

    #[test]
    fn reconcile_forgets_files_removed_offline() {
        // Symmetric to the add case: a file in the graph is gone
        // from disk. Reconcile drops it from both backends.
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        workspace
            .write_text("doomed.md", "# doomed\nbye-token\n")
            .unwrap();
        workspace
            .write_text("kept.md", "# kept\nkeep-token\n")
            .unwrap();
        workspace.reindex(None).unwrap();

        // Remove the file directly (mimic watcher miss / external rm).
        std::fs::remove_file(workspace_dir.path().join("doomed.md")).unwrap();

        let report = workspace.reconcile().unwrap();
        assert!(report.upserted.is_empty());
        assert_eq!(report.forgotten, vec!["doomed.md".to_string()]);
        assert_eq!(report.unchanged, 1);

        let opts = crate::workspace::SearchOpts {
            mode: crate::SearchMode::Bm25,
            limit: 10,
            scope: None,
        };
        assert!(workspace
            .search("bye-token", &opts)
            .unwrap()
            .hits
            .is_empty());
        assert!(!workspace
            .graph()
            .unwrap()
            .files()
            .unwrap()
            .iter()
            .any(|f| f == "doomed.md"));
    }

    #[test]
    fn reconcile_skips_an_unreadable_file_and_finishes_the_pass() {
        // A `.md` that is not valid UTF-8 is an ordinary thing to
        // find in an imported note tree, and it must not strand
        // every other file in the walk.
        let (_cfg, root, workspace) = fixture();
        // A graph row whose file is gone. Pass 2 is what forgets it,
        // and pass 2 is what an abort in pass 1 costs, so its
        // presence in the graph afterwards is the deterministic
        // proof the pass stopped early: pass 1 walks a HashMap, so
        // which good files it reaches before the bad one is not.
        workspace
            .write_text("doomed.md", "# doomed\ngone-token\n")
            .unwrap();
        workspace.index_file("doomed.md").unwrap();
        std::fs::remove_file(root.path().join("doomed.md")).unwrap();
        workspace
            .write_text("a-good.md", "# a\nalpha-token\n")
            .unwrap();
        workspace
            .write_text("z-good.md", "# z\nzulu-token\n")
            .unwrap();
        std::fs::write(root.path().join("m-bad.md"), [0xffu8, 0xfe, 0xfd]).unwrap();

        let report = workspace.reconcile().unwrap();

        assert_eq!(
            report.upserted,
            vec!["a-good.md".to_string(), "z-good.md".to_string()]
        );
        assert_eq!(report.failed, vec!["m-bad.md".to_string()]);
        assert_eq!(report.forgotten, vec!["doomed.md".to_string()]);
        assert_eq!(report.unchanged, 0);

        let files = workspace.graph().unwrap().files().unwrap();
        assert!(files.contains(&"a-good.md".to_string()), "{files:?}");
        assert!(files.contains(&"z-good.md".to_string()), "{files:?}");
        assert!(!files.contains(&"doomed.md".to_string()), "{files:?}");
        assert!(!files.contains(&"m-bad.md".to_string()), "{files:?}");

        let opts = crate::workspace::SearchOpts {
            mode: crate::SearchMode::Bm25,
            limit: 10,
            scope: None,
        };
        assert_eq!(
            workspace.search("alpha-token", &opts).unwrap().hits.len(),
            1
        );
        assert_eq!(workspace.search("zulu-token", &opts).unwrap().hits.len(), 1);
        assert!(workspace
            .search("gone-token", &opts)
            .unwrap()
            .hits
            .is_empty());

        // The pass has to converge. A pass left pending re-parks
        // itself, and the chan-server driver re-walks the whole tree
        // with no cooldown while readiness stays `Recovering`.
        let status = workspace.recovery_status();
        assert!(status.active.is_none(), "pass left active: {status:?}");
        assert!(status.pending.is_none(), "pass left pending: {status:?}");
        assert!(status.is_ready(), "workspace not ready: {status:?}");
        assert!(workspace.pending_writes().is_empty());
    }

    #[test]
    fn replay_resolves_an_unreadable_journal_entry() {
        // A journal entry for a file that can never be read would
        // otherwise fail the Replay pass on every open: the pass
        // re-parks itself and the entry is still there next time.
        let (_cfg, root, workspace) = fixture();
        workspace
            .write_text("good.md", "# good\nreplay-token\n")
            .unwrap();
        std::fs::write(root.path().join("bad.md"), [0xffu8, 0xfe, 0xfd]).unwrap();
        // Exactly what a crash between the journal write and the
        // index commit leaves behind.
        {
            let _serial = workspace.write_serial.lock().unwrap();
            workspace
                .journal_record("bad.md", PendingOp::Index)
                .unwrap();
            workspace
                .journal_record("good.md", PendingOp::Index)
                .unwrap();
        }

        let replayed = workspace.replay_pending_writes().unwrap();

        assert_eq!(replayed, 1, "only the readable entry replays");
        assert!(
            workspace.pending_writes().is_empty(),
            "journal still holds {:?}",
            workspace.pending_writes()
        );
        assert!(!workspace.needs_replay_writes());
        let opts = crate::workspace::SearchOpts {
            mode: crate::SearchMode::Bm25,
            limit: 10,
            scope: None,
        };
        assert_eq!(
            workspace.search("replay-token", &opts).unwrap().hits.len(),
            1
        );
        let status = workspace.recovery_status();
        assert!(status.is_ready(), "workspace not ready: {status:?}");
    }

    #[test]
    fn reconcile_picks_up_modified_files() {
        // A file's mtime changed since the last index but the
        // watcher missed the modify event. Reconcile detects the
        // mtime diff and refreshes the indices. Content from the
        // post-modify body must be searchable after.
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        workspace
            .write_text("a.md", "# a\noriginal-content-token\n")
            .unwrap();
        workspace.reindex(None).unwrap();

        // Sleep past the 1-second mtime granularity floor of HFS+
        // / older ext4 so the modify is observable via stat. APFS
        // and modern ext4 are nanosecond, but the lowest common
        // denominator drives the test sleep.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        std::fs::write(
            workspace_dir.path().join("a.md"),
            "# a\nreplaced-content-token\n",
        )
        .unwrap();

        let report = workspace.reconcile().unwrap();
        assert_eq!(report.upserted, vec!["a.md".to_string()]);
        assert!(report.forgotten.is_empty());

        let opts = crate::workspace::SearchOpts {
            mode: crate::SearchMode::Bm25,
            limit: 10,
            scope: None,
        };
        assert!(workspace
            .search("replaced-content-token", &opts)
            .unwrap()
            .hits
            .iter()
            .any(|h| h.path == "a.md"));
        assert!(workspace
            .search("original-content-token", &opts)
            .unwrap()
            .hits
            .is_empty());
    }

    #[test]
    fn reconcile_catches_same_mtime_different_size_rewrite() {
        // A same-mtime rewrite with different content is caught by the
        // size column. We forcibly stamp the graph's
        // mtime back onto the file after editing so reconcile
        // cannot rely on mtime to spot the change; the size delta
        // is the only signal.
        use std::fs;
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        workspace
            .write_text("twin.md", "# twin\noriginal-token short\n")
            .unwrap();
        workspace.reindex(None).unwrap();

        let file_path = workspace_dir.path().join("twin.md");
        let original_modified = fs::metadata(&file_path).unwrap().modified().unwrap();

        // Rewrite with different length, then stamp the original
        // mtime back. A pure-mtime reconcile would skip this file.
        fs::write(
            &file_path,
            "# twin\nreplaced-token much much longer body to flip the size signal\n",
        )
        .unwrap();
        let f = fs::OpenOptions::new().write(true).open(&file_path).unwrap();
        f.set_modified(original_modified).unwrap();
        drop(f);

        // The mtime restore is load-bearing: without it, this test
        // would pass even with a mtime-only reconcile. Assert it
        // landed (futimens on Unix / SetFileTime on Windows round-
        // trip exactly on every filesystem we target) instead of
        // silently no-opping if it didn't.
        let stamped = fs::metadata(&file_path).unwrap().modified().unwrap();
        assert_eq!(
            stamped, original_modified,
            "File::set_modified must round-trip exactly; without it the size \
             column is unobservable via this test",
        );
        let report = workspace.reconcile().unwrap();
        assert!(
            report.upserted.iter().any(|p| p == "twin.md"),
            "size check should detect content rewrite with restored mtime; got {:?}",
            report,
        );
        let opts = crate::workspace::SearchOpts {
            mode: crate::SearchMode::Bm25,
            limit: 10,
            scope: None,
        };
        assert!(workspace
            .search("replaced-token", &opts)
            .unwrap()
            .hits
            .iter()
            .any(|h| h.path == "twin.md"));
    }

    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "recovery-worker begin-probe timing is sensitive to macOS CI scheduling; recovery correctness is covered by the other recovery tests on all platforms"
    )]
    fn nonblocking_open_recovery_reconciles_offline_tree_changes() {
        use std::fs;
        use std::time::{Duration, Instant};

        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let root = workspace_dir.path();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        let registered_root = lib.register_workspace(root).unwrap().root_path;

        let workspace = lib.open_workspace(root).unwrap();
        for index in 0..128 {
            fs::write(
                root.join(format!("bulk-{index:03}.md")),
                format!("# bulk {index}\nfixture-token-{index}\n"),
            )
            .unwrap();
        }
        fs::write(root.join("modified.md"), "# modified\nbefore-modify\n").unwrap();
        fs::write(root.join("same-mtime.md"), "# same\nbefore-size\n").unwrap();
        fs::write(root.join("rename-old.md"), "# rename\nrename-token\n").unwrap();
        fs::write(root.join("removed.md"), "# remove\nremove-token\n").unwrap();
        workspace.reindex(None).unwrap();
        workspace.report().unwrap();
        let report_path = workspace.paths().report.clone();
        let report_deadline = Instant::now() + Duration::from_secs(5);
        while !report_path.exists() && Instant::now() < report_deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(report_path.exists(), "baseline report was not persisted");

        let same_mtime_path = root.join("same-mtime.md");
        let original_modified = fs::metadata(&same_mtime_path).unwrap().modified().unwrap();
        drop(workspace);

        fs::write(
            root.join("created.md"),
            "# created\ncreated-offline-token\n",
        )
        .unwrap();
        fs::write(
            root.join("modified.md"),
            "# modified\nmodified-offline-token with a changed length\n",
        )
        .unwrap();
        fs::write(
            &same_mtime_path,
            "# same\nsame-mtime-offline-token with a much longer body\n",
        )
        .unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&same_mtime_path)
            .unwrap()
            .set_modified(original_modified)
            .unwrap();
        fs::rename(root.join("rename-old.md"), root.join("rename-new.md")).unwrap();
        fs::remove_file(root.join("removed.md")).unwrap();

        let (probe_tx, probe_rx) = std::sync::mpsc::channel();
        arm_open_recovery_probe(registered_root, probe_tx);
        let caller = std::thread::current().id();
        let reopened = lib.open_workspace(root).unwrap();
        let recovery_thread = probe_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("startup recovery did not begin");
        assert_ne!(
            recovery_thread, caller,
            "Workspace::open walked the populated tree on its caller"
        );

        await_recovery_ready(&reopened);
        reopened.join_open_recovery();

        let graph_files = reopened.graph().unwrap().files().unwrap();
        for expected in [
            "created.md",
            "modified.md",
            "same-mtime.md",
            "rename-new.md",
        ] {
            assert!(
                graph_files.iter().any(|path| path == expected),
                "background recovery missed {expected}: {graph_files:?}"
            );
        }
        for stale in ["rename-old.md", "removed.md"] {
            assert!(
                !graph_files.iter().any(|path| path == stale),
                "background recovery retained {stale}: {graph_files:?}"
            );
        }

        let opts = SearchOpts {
            mode: SearchMode::Bm25,
            limit: 10,
            scope: None,
        };
        for token in [
            "created-offline-token",
            "modified-offline-token",
            "same-mtime-offline-token",
            "rename-token",
        ] {
            assert_eq!(
                reopened.search(token, &opts).unwrap().hits.len(),
                1,
                "background recovery did not index {token}"
            );
        }
        assert!(
            reopened
                .search("remove-token", &opts)
                .unwrap()
                .hits
                .is_empty(),
            "background recovery retained removed content"
        );

        let report_paths: Vec<String> = reopened
            .report()
            .unwrap()
            .files
            .into_iter()
            .map(|file| file.path)
            .collect();
        for expected in [
            "created.md",
            "modified.md",
            "same-mtime.md",
            "rename-new.md",
        ] {
            assert!(
                report_paths.iter().any(|path| path == expected),
                "background report recovery missed {expected}: {report_paths:?}"
            );
        }
        for stale in ["rename-old.md", "removed.md"] {
            assert!(
                !report_paths.iter().any(|path| path == stale),
                "background report recovery retained {stale}: {report_paths:?}"
            );
        }
    }

    #[test]
    fn index_file_stamps_pre_read_stat_so_concurrent_writes_stay_visible() {
        // TOCTOU between `stat` and `read_text` inside
        // `index_file_inner`. We use a test-only thread-local hook
        // that fires AFTER stat returns and BEFORE read_text begins
        // to deterministically simulate a concurrent writer landing
        // in that window.
        //
        // Required invariant: the graph row ends up with the
        // POST-write content (because read_text runs after the hook)
        // alongside the PRE-write `(mtime, size)` stamp (because
        // stat ran before the hook). Reconcile, comparing the
        // stamped tuple against the live disk stat, must then see
        // the size delta and trigger a reindex on its next pass.
        //
        // The opposite ordering (read-then-stat) would stamp the
        // POST-write `(mtime, size)` onto the PRE-write content;
        // reconcile would see graph.stat == disk.stat and skip,
        // leaving the drift in place. That regression is exactly
        // what this test pins.
        use std::fs;
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();

        workspace
            .write_text("race.md", "# race\nv1 small\n")
            .unwrap();
        workspace.index_file("race.md").unwrap();

        let pre_stat = workspace.stat("race.md").unwrap();
        let pre_size = pre_stat.size;

        // Arm the one-shot hook: between stat and read inside the
        // next `index_file_inner`, overwrite the file with a body
        // that differs in size so the graph ends up with the
        // pre-write stat + post-write content if the ordering is
        // correct.
        let file_path = workspace_dir.path().join("race.md");
        let new_body = b"# race\nv2 with a noticeably larger payload than v1\n";
        let new_body_len = new_body.len() as u64;
        super::arm_index_file_stat_read_hook(Box::new(move || {
            fs::write(&file_path, new_body).unwrap();
        }));

        workspace.index_file("race.md").unwrap();

        // Post-conditions: the file on disk is the new body, and the
        // graph row carries the pre-write size. The size delta is
        // the load-bearing observable proof of stat-before-read.
        let disk_size = fs::metadata(workspace_dir.path().join("race.md"))
            .unwrap()
            .len();
        assert_eq!(disk_size, new_body_len, "writer hook must have run");
        let graph_rows = workspace.graph().unwrap().files_with_stat().unwrap();
        let (_, _graph_mtime, graph_size) = graph_rows
            .into_iter()
            .find(|(rel, _, _)| rel == "race.md")
            .expect("race.md must have a graph row after index_file");
        assert_eq!(
            graph_size,
            Some(size_to_i64(pre_size)),
            "graph must hold the PRE-write size; got {:?} (pre={pre_size}, post={new_body_len})",
            graph_size,
        );

        // Reconcile must catch the drift (graph size != disk size)
        // and reindex the file on its next pass.
        let report = workspace.reconcile().unwrap();
        assert!(
            report.upserted.iter().any(|p| p == "race.md"),
            "reconcile should detect the stat/content drift; got {:?}",
            report,
        );
    }

    #[test]
    fn reconcile_on_empty_graph_indexes_everything_like_a_fresh_reindex() {
        // Edge case: graph is empty (fresh workspace, or after a
        // reset_workspace). Reconcile sees every disk file as "new"
        // and indexes them all. End state must match what a
        // direct reindex would produce.
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        workspace.write_text("a.md", "# a\nshared-token\n").unwrap();
        workspace.write_text("b.md", "# b\nshared-token\n").unwrap();
        // Skip the initial reindex so the graph stays empty.

        let report = workspace.reconcile().unwrap();
        assert_eq!(
            report.upserted,
            vec!["a.md".to_string(), "b.md".to_string()]
        );
        assert!(report.forgotten.is_empty());
        assert_eq!(report.unchanged, 0);

        let opts = crate::workspace::SearchOpts {
            mode: crate::SearchMode::Bm25,
            limit: 10,
            scope: None,
        };
        let mut hit_paths: Vec<String> = workspace
            .search("shared-token", &opts)
            .unwrap()
            .hits
            .into_iter()
            .map(|h| h.path)
            .collect();
        hit_paths.sort();
        assert_eq!(hit_paths, vec!["a.md".to_string(), "b.md".to_string()]);
    }

    #[test]
    fn open_picks_up_nested_file_added_offline() {
        // Guards the startup path: a markdown file dropped into a nested
        // subdir while no server was watching must be in the graph after the
        // next `open`. Drive the real consumer entry point
        // (`Library::open_workspace` -> `Workspace::open`), not a direct
        // `reconcile()` call, to verify open schedules recovery even when the
        // graph is non-empty.
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();

        {
            let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
            workspace
                .write_text("top.md", "# top\nalready-indexed\n")
                .unwrap();
            workspace.reindex(None).unwrap();
            // Sanity: the graph knows about the pre-existing file but
            // not (yet) the nested one we are about to drop offline.
            let files = workspace.graph().unwrap().files().unwrap();
            assert!(files.iter().any(|f| f == "top.md"));
            // Drop the handle so the flock + live-workspace weak ref
            // release; the re-open below then takes the same path a
            // fresh `chan serve` would.
        }

        // Simulate "added while no server watched": write the nested
        // .md straight to disk, bypassing index_file/reconcile. This
        // mirrors `new-team-1/journals/journal-Lead.md` landing while
        // the workspace was offline. Tests may touch the temp tree
        // directly; production user-content writes still route through
        // Workspace.
        let nested_dir = workspace_dir.path().join("new-team-1").join("journals");
        std::fs::create_dir_all(&nested_dir).unwrap();
        std::fs::write(
            nested_dir.join("journal-Lead.md"),
            "# journal\noffline-nested-token\n",
        )
        .unwrap();

        // Re-open via the real startup entry point.
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        await_recovery_ready(&workspace);
        let files = workspace.graph().unwrap().files().unwrap();
        assert!(
            files
                .iter()
                .any(|f| f == "new-team-1/journals/journal-Lead.md"),
            "offline-added nested file missing from graph after open: {files:?}"
        );

        // And it must be searchable, matching a fresh reindex.
        let opts = crate::workspace::SearchOpts {
            mode: crate::SearchMode::Bm25,
            limit: 10,
            scope: None,
        };
        let hits = workspace.search("offline-nested-token", &opts).unwrap();
        assert_eq!(hits.hits.len(), 1);
        assert_eq!(hits.hits[0].path, "new-team-1/journals/journal-Lead.md");
    }

    #[test]
    fn reindex_resumes_from_staged_cursor_after_simulated_crash() {
        // Simulate a reindex that crashed mid-parse: pre-stage some
        // of the files via graph.stage_file (bypassing the full
        // reindex), leave the marker, then call reindex. The
        // resume path must skip the already-staged files (no second
        // parse) and the final live graph must include both the
        // pre-staged and the newly-parsed entries.
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        workspace.write_text("a.md", "# a\n").unwrap();
        workspace.write_text("b.md", "# b\n").unwrap();
        workspace.write_text("c.md", "# c\n").unwrap();
        // Stage a.md and b.md as if a prior reindex got that far
        // and crashed before reaching c.md.
        let graph = workspace.graph().unwrap();
        for rel in ["a.md", "b.md"] {
            let meta = std::fs::metadata(workspace_dir.path().join(rel)).unwrap();
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64);
            let fg = crate::graph::FileGraph {
                rel,
                title: Some("staged-title-must-be-overwritten"),
                mtime,
                size: Some(meta.len() as i64),
                node_kind: crate::graph::NodeKind::File,
                edges: &[],
                headings: &[],
                emails: None,
                aliases: None,
            };
            graph.stage_file(&fg).unwrap();
        }
        assert_eq!(graph.staging_cursor().unwrap().as_deref(), Some("b.md"));

        // Reindex: should skip a.md + b.md (already staged) and
        // parse c.md only. Swap then promotes the staged set.
        workspace.reindex(None).unwrap();
        // Live graph contains all three.
        let mut files = workspace.graph().unwrap().files().unwrap();
        files.sort();
        assert_eq!(files, vec!["a.md", "b.md", "c.md"]);
        // Staging is empty after the swap.
        assert!(workspace
            .graph()
            .unwrap()
            .staging_cursor()
            .unwrap()
            .is_none());
    }

    #[test]
    fn a_rebuild_cut_short_resumes_with_every_file_whatever_the_read_order() {
        // The pass is cancelled after it staged two notes, then run again.
        // The notes are created out of order, so a directory read that
        // hands them in creation order, or in reverse, or by hash, puts a
        // late name first; the resumed pass must still stage every note.
        struct CancelAtSecond(Arc<AtomicBool>);
        impl crate::progress::ProgressCallback for CancelAtSecond {
            fn on_progress(&self, event: crate::progress::ProgressEvent) {
                if event.stage == crate::progress::ProgressStage::GraphRebuild && event.current >= 1
                {
                    self.0.store(true, Ordering::Relaxed);
                }
            }
        }
        let (_cfg, workspace_dir, workspace) = fixture();
        workspace.stop_open_recovery();
        let names = ["m", "c", "x", "a", "q", "f", "z", "k"];
        for name in names {
            std::fs::write(
                workspace_dir.path().join(format!("{name}.md")),
                format!("# {name}\n"),
            )
            .unwrap();
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let cut = workspace.reindex_with(Some(&cancel), &CancelAtSecond(cancel.clone()));
        assert!(matches!(cut, Err(ChanError::Cancelled)), "{cut:?}");
        assert!(
            workspace
                .graph()
                .unwrap()
                .staging_cursor()
                .unwrap()
                .is_some(),
            "the cut pass left its staged notes"
        );

        workspace.reindex(None).unwrap();

        let mut files = workspace.graph().unwrap().files().unwrap();
        files.sort();
        let mut expected: Vec<String> = names.iter().map(|name| format!("{name}.md")).collect();
        expected.sort();
        assert_eq!(files, expected);
    }

    #[test]
    fn reindex_resume_reparses_staged_file_changed_by_checkout() {
        // Checkout-storm hardening: a prior run staged a.md and
        // crashed. Before the next process resumes, the working tree
        // changes a.md in place. Resume must not trust the stale
        // staged row just because its path is <= the cursor; the
        // staging stat tuple no longer matches disk, so the row is
        // purged and parsed again.
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        workspace
            .write_text("a.md", "# old\nold-checkout-token\n")
            .unwrap();
        workspace.write_text("b.md", "# b\n").unwrap();

        let graph = workspace.graph().unwrap();
        let fg = crate::graph::FileGraph {
            rel: "a.md",
            title: Some("old"),
            mtime: Some(1),
            size: Some(1),
            node_kind: crate::graph::NodeKind::File,
            edges: &[],
            headings: &[],
            emails: None,
            aliases: None,
        };
        graph.stage_file(&fg).unwrap();
        assert_eq!(graph.staging_cursor().unwrap().as_deref(), Some("a.md"));

        std::fs::write(
            workspace_dir.path().join("a.md"),
            "# new\nnew-checkout-token after checkout\n",
        )
        .unwrap();
        workspace.reindex(None).unwrap();

        let opts = crate::workspace::SearchOpts {
            mode: crate::SearchMode::Bm25,
            limit: 10,
            scope: None,
        };
        assert!(
            workspace
                .search("old-checkout-token", &opts)
                .unwrap()
                .hits
                .is_empty(),
            "stale staged content must not survive resume",
        );
        let hits = workspace.search("new-checkout-token", &opts).unwrap().hits;
        assert_eq!(hits.first().map(|h| h.path.as_str()), Some("a.md"));
    }

    #[test]
    fn reindex_after_simulated_checkout_matches_fresh_full_reindex() {
        // Simulate a checkout by replacing a tracked set of files
        // through atomic renames outside Workspace's write APIs. Once the
        // full rebuild settles, graph + search must match a fresh
        // workspace built directly from the post-checkout tree.
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let fresh_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        lib.register_workspace(fresh_dir.path()).unwrap();

        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        workspace
            .write_text("keep.md", "# keep\nshared-token\n")
            .unwrap();
        workspace
            .write_text("swap.md", "# old\nold-token\n")
            .unwrap();
        workspace
            .write_text("delete.md", "# delete\nold-token\n")
            .unwrap();
        workspace.reindex(None).unwrap();

        std::fs::write(
            workspace_dir.path().join("swap.tmp"),
            "# new\ncheckout-token shared-token\n",
        )
        .unwrap();
        std::fs::rename(
            workspace_dir.path().join("swap.tmp"),
            workspace_dir.path().join("swap.md"),
        )
        .unwrap();
        std::fs::remove_file(workspace_dir.path().join("delete.md")).unwrap();
        std::fs::write(
            workspace_dir.path().join("add.md"),
            "# add\ncheckout-token\n",
        )
        .unwrap();
        workspace.reindex(None).unwrap();

        std::fs::write(fresh_dir.path().join("keep.md"), "# keep\nshared-token\n").unwrap();
        std::fs::write(
            fresh_dir.path().join("swap.md"),
            "# new\ncheckout-token shared-token\n",
        )
        .unwrap();
        std::fs::write(fresh_dir.path().join("add.md"), "# add\ncheckout-token\n").unwrap();
        let fresh = lib.open_workspace(fresh_dir.path()).unwrap();
        fresh.reindex(None).unwrap();

        assert_eq!(
            capture_recovery_state(&workspace, "checkout-token"),
            capture_recovery_state(&fresh, "checkout-token"),
        );
    }

    #[test]
    #[ignore = "manual checkout/resume profile; not a CI benchmark"]
    fn checkout_and_resume_profile() {
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        for i in 0..80 {
            workspace
                .write_text(
                    &format!("notes/note-{i:03}.md"),
                    &format!("# note {i}\n\nseed-token {i}\n"),
                )
                .unwrap();
        }

        let started = std::time::Instant::now();
        workspace.reindex(None).unwrap();
        let initial = started.elapsed();

        let started = std::time::Instant::now();
        for i in 0..20 {
            let rel = format!("notes/note-{i:03}.md");
            let tmp = workspace_dir.path().join(format!("notes/.swap-{i:03}.md"));
            std::fs::write(&tmp, format!("# note {i}\n\ncheckout-token {i}\n")).unwrap();
            std::fs::rename(tmp, workspace_dir.path().join(&rel)).unwrap();
        }
        workspace.reindex(None).unwrap();
        let checkout = started.elapsed();

        let graph = workspace.graph().unwrap();
        for i in 0..20 {
            let rel = format!("notes/note-{i:03}.md");
            let meta = std::fs::metadata(workspace_dir.path().join(&rel)).unwrap();
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64);
            let fg = crate::graph::FileGraph {
                rel: &rel,
                title: Some("profile-staged"),
                mtime,
                size: Some(meta.len() as i64),
                node_kind: crate::graph::NodeKind::File,
                edges: &[],
                headings: &[],
                emails: None,
                aliases: None,
            };
            graph.stage_file(&fg).unwrap();
        }
        let started = std::time::Instant::now();
        workspace.reindex(None).unwrap();
        let resume = started.elapsed();

        println!(
            "checkout_profile files=80 touched=20 initial_ms={} checkout_settle_ms={} resume_ms={}",
            initial.as_millis(),
            checkout.as_millis(),
            resume.as_millis(),
        );
    }

    #[test]
    fn reindex_sanitizes_staging_when_files_disappear_between_runs() {
        // Pre-stage a file that's no longer on disk; reindex must
        // purge it before the swap so the live graph does not end
        // up with a ghost row pointing at a missing file.
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        workspace.write_text("alive.md", "# alive\n").unwrap();
        // Stage a row for a file that does not exist on disk.
        let fg = crate::graph::FileGraph {
            rel: "ghost.md",
            title: None,
            mtime: Some(1),
            size: None,
            node_kind: crate::graph::NodeKind::File,
            edges: &[],
            headings: &[],
            emails: None,
            aliases: None,
        };
        workspace.graph().unwrap().stage_file(&fg).unwrap();
        assert_eq!(
            workspace
                .graph()
                .unwrap()
                .staging_cursor()
                .unwrap()
                .as_deref(),
            Some("ghost.md"),
        );

        workspace.reindex(None).unwrap();
        let files = workspace.graph().unwrap().files().unwrap();
        assert!(files.iter().any(|f| f == "alive.md"));
        assert!(
            !files.iter().any(|f| f == "ghost.md"),
            "sanitize must drop staged files not on disk: {files:?}",
        );
    }

    #[test]
    fn write_text_rejects_non_text_extensions() {
        let (_cfg, _root, workspace) = fixture();
        let err = workspace.write_text("img.png", "x").unwrap_err();
        assert!(matches!(err, ChanError::NotEditableText(_)));
    }

    #[test]
    fn read_text_with_stat_returns_content_and_mtime() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("a.md", "hello").unwrap();
        let (content, stat) = workspace.read_text_with_stat("a.md").unwrap();
        assert_eq!(content, "hello");
        assert_eq!(stat.size, 5);
        assert!(stat.mtime.is_some());
        assert!(stat.mtime_ns.is_some());
        assert!(!stat.is_dir);
    }

    #[test]
    fn read_text_with_stat_bounded_returns_a_file_within_the_bound_whole() {
        let (_cfg, _root, workspace) = fixture();
        let text = "hello \u{e9}\u{20ac}";
        workspace.write_text("a.md", text).unwrap();
        let (_, whole) = workspace.read_text_with_stat("a.md").unwrap();
        for bound in [text.len(), text.len() + 1, 1 << 20] {
            let (content, stat) = workspace
                .read_text_with_stat_bounded("a.md", bound)
                .unwrap();
            assert_eq!(content, text, "bound {bound}");
            assert_eq!(stat, whole, "bound {bound}");
        }
    }

    #[test]
    fn read_text_with_stat_bounded_cuts_at_the_bound_or_the_character_before_it() {
        let (_cfg, root, workspace) = fixture();
        // A three-byte character at bytes 3..6.
        let text = "abc\u{20ac}def";
        std::fs::write(root.path().join("a.md"), text).unwrap();
        for (bound, expected) in [
            (3, "abc"),
            (4, "abc"),
            (5, "abc"),
            (6, "abc\u{20ac}"),
            (7, "abc\u{20ac}d"),
        ] {
            let (content, stat) = workspace
                .read_text_with_stat_bounded("a.md", bound)
                .unwrap();
            assert_eq!(content, expected, "bound {bound}");
            assert_eq!(stat.size, text.len() as u64, "bound {bound}");
        }
        // Bytes past the bound are neither read nor validated.
        std::fs::write(root.path().join("b.md"), [b'a', b'b', b'c', 0xff, 0xfe]).unwrap();
        let (content, stat) = workspace.read_text_with_stat_bounded("b.md", 3).unwrap();
        assert_eq!(content, "abc");
        assert_eq!(stat.size, 5);
    }

    #[test]
    fn read_text_with_stat_bounded_from_reads_one_page_and_checks_its_offset() {
        let (_cfg, _root, workspace) = fixture();
        let text = "abc\u{20ac}def";
        workspace.write_text("a.md", text).unwrap();
        let (page, stat) = workspace
            .read_text_with_stat_bounded_from("a.md", 8, 3)
            .unwrap();
        assert_eq!(page, "\u{20ac}de");
        assert_eq!(stat.size, text.len() as u64);
        for offset in [4, 5] {
            let error = workspace
                .read_text_with_stat_bounded_from("a.md", 8, offset)
                .unwrap_err()
                .to_string();
            assert!(error.contains(&format!("offset {offset}")), "{error}");
            assert!(error.contains("byte 3"), "{error}");
        }
        for offset in [text.len() as u64, text.len() as u64 + 1] {
            let (page, end_stat) = workspace
                .read_text_with_stat_bounded_from("a.md", 8, offset)
                .unwrap();
            assert!(page.is_empty());
            assert_eq!(end_stat.size, text.len() as u64);
        }
    }

    #[test]
    fn bounded_text_offsets_name_the_start_of_multibyte_characters() {
        let (_cfg, _root, workspace) = fixture();
        let text = "a\u{e9}b\u{20ac}c\u{10348}d";
        workspace.write_text("a.md", text).unwrap();
        for (offset, start) in [(2, 1), (5, 4), (9, 8), (10, 8), (11, 8)] {
            let error = workspace
                .read_text_with_stat_bounded_from("a.md", 16, offset)
                .unwrap_err()
                .to_string();
            assert!(error.contains(&format!("offset {offset}")), "{error}");
            assert!(error.contains(&format!("byte {start}")), "{error}");
        }
    }

    #[test]
    fn read_text_with_stat_bounded_refuses_invalid_utf8_it_reads_as_read_text_with_stat_does() {
        let (_cfg, root, workspace) = fixture();
        // An invalid byte inside the bound, and a file whose last character
        // is cut short by its own end rather than by the bound.
        for (name, bytes) in [
            ("bad.md", &[b'a', 0xff, b'b'][..]),
            ("short.md", &[b'a', 0xe2, 0x82][..]),
        ] {
            std::fs::write(root.path().join(name), bytes).unwrap();
            let expected = workspace.read_text_with_stat(name).unwrap_err();
            let err = workspace.read_text_with_stat_bounded(name, 16).unwrap_err();
            assert_eq!(err.to_string(), expected.to_string(), "{name}");
        }
    }

    #[test]
    fn read_text_with_stat_bounded_refuses_a_path_that_is_not_editable_text() {
        let (_cfg, root, workspace) = fixture();
        std::fs::write(root.path().join("image.bin"), [0, 1, 2, 3]).unwrap();
        assert!(matches!(
            workspace.read_text_with_stat("image.bin").unwrap_err(),
            ChanError::NotEditableText(_)
        ));
        let err = workspace
            .read_text_with_stat_bounded("image.bin", 16)
            .unwrap_err();
        assert!(matches!(err, ChanError::NotEditableText(_)), "{err:?}");
    }

    #[test]
    fn read_text_with_stat_chunked_preserves_utf8_boundaries() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("a.md", "aé€𐍈z").unwrap();
        let mut saw_meta = false;
        let mut saw_done = false;
        let mut chunks = Vec::new();

        workspace
            .read_text_with_stat_chunked("a.md", 1, |event| {
                match event {
                    TextReadEvent::Meta(stat) => {
                        saw_meta = true;
                        assert_eq!(stat.size, "aé€𐍈z".len() as u64);
                        assert!(stat.mtime_ns.is_some());
                    }
                    TextReadEvent::Chunk(chunk) => chunks.push(chunk.to_string()),
                    TextReadEvent::Done => saw_done = true,
                }
                true
            })
            .unwrap();

        assert!(saw_meta);
        assert!(saw_done);
        assert_eq!(chunks.concat(), "aé€𐍈z");
    }

    #[test]
    fn read_text_with_stat_chunked_rejects_invalid_utf8() {
        let (_cfg, root, workspace) = fixture();
        std::fs::write(root.path().join("bad.md"), [b'a', 0xff]).unwrap();

        let err = workspace
            .read_text_with_stat_chunked("bad.md", 1, |_| true)
            .unwrap_err();

        assert!(err.to_string().contains("invalid UTF-8"));
    }

    #[test]
    fn read_text_with_stat_chunked_rejects_non_editable_paths() {
        let (_cfg, root, workspace) = fixture();
        std::fs::write(root.path().join("image.bin"), [0, 1, 2, 3]).unwrap();

        let err = workspace
            .read_text_with_stat_chunked("image.bin", TEXT_READ_CHUNK_SIZE, |_| true)
            .unwrap_err();

        assert!(matches!(err, ChanError::NotEditableText(_)));
    }

    #[cfg(unix)]
    #[test]
    fn read_text_with_stat_chunked_rejects_symlink_target() {
        use std::os::unix::fs::symlink;
        let (_cfg, root, workspace) = fixture();
        std::fs::write(root.path().join("real.md"), "hi").unwrap();
        symlink("real.md", root.path().join("alias.md")).unwrap();

        let err = workspace
            .read_text_with_stat_chunked("alias.md", TEXT_READ_CHUNK_SIZE, |_| true)
            .unwrap_err();

        assert!(matches!(err, ChanError::SpecialFile { .. }));
    }

    #[test]
    fn read_text_with_stat_chunked_stops_when_callback_returns_false() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("a.md", "abcdef").unwrap();
        let mut chunks = 0usize;

        workspace
            .read_text_with_stat_chunked("a.md", 1, |event| match event {
                TextReadEvent::Meta(_) => true,
                TextReadEvent::Chunk(_) => {
                    chunks += 1;
                    false
                }
                TextReadEvent::Done => panic!("done should not be emitted after cancellation"),
            })
            .unwrap();

        assert_eq!(chunks, 1);
    }

    #[test]
    fn write_text_if_unchanged_creates_when_missing_with_none() {
        let (_cfg, _root, workspace) = fixture();
        workspace
            .write_text_if_unchanged("a.md", None, None, "v1")
            .unwrap();
        assert_eq!(workspace.read_text("a.md").unwrap(), "v1");
    }

    #[test]
    fn write_text_if_unchanged_conflicts_when_none_but_file_exists() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("a.md", "v1").unwrap();
        let err = workspace
            .write_text_if_unchanged("a.md", None, None, "v2")
            .unwrap_err();
        assert!(matches!(
            err,
            ChanError::WriteConflict {
                current_mtime_ns: Some(_)
            }
        ));
        assert_eq!(workspace.read_text("a.md").unwrap(), "v1");
    }

    #[test]
    fn write_text_if_unchanged_conflicts_when_expected_but_missing() {
        let (_cfg, _root, workspace) = fixture();
        let err = workspace
            .write_text_if_unchanged("a.md", Some(0), None, "v1")
            .unwrap_err();
        assert!(matches!(
            err,
            ChanError::WriteConflict {
                current_mtime_ns: None
            }
        ));
        assert!(!workspace.exists("a.md"));
    }

    #[test]
    fn write_text_if_unchanged_succeeds_with_matching_mtime() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("a.md", "v1").unwrap();
        let (_, stat) = workspace.read_text_with_stat("a.md").unwrap();
        workspace
            .write_text_if_unchanged("a.md", stat.mtime_ns, None, "v2")
            .unwrap();
        assert_eq!(workspace.read_text("a.md").unwrap(), "v2");
    }

    #[test]
    fn write_text_if_unchanged_conflicts_with_stale_mtime() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("a.md", "v1").unwrap();
        let stale = Some(0i64);
        let err = workspace
            .write_text_if_unchanged("a.md", stale, None, "v2")
            .unwrap_err();
        match err {
            ChanError::WriteConflict { current_mtime_ns } => {
                assert!(current_mtime_ns.is_some());
                assert_ne!(current_mtime_ns, stale);
            }
            other => panic!("expected WriteConflict, got {other:?}"),
        }
        assert_eq!(workspace.read_text("a.md").unwrap(), "v1");
    }

    /// Two saves landing within the same wall-clock second must still
    /// produce a conflict when the second writer presents the first
    /// writer's stat token. The sub-second gap is stamped rather than
    /// waited for, because a mount whose mtime does not advance
    /// between two writes is the case this claim is about: racing the
    /// filesystem for one and giving up makes the assertion disappear
    /// on exactly the systems that need it. A mount too coarse to hold
    /// the stamp fails here by name instead of passing silently.
    #[test]
    fn write_text_if_unchanged_detects_subsecond_conflict() {
        let (_cfg, root, workspace) = fixture();
        workspace.write_text("a.md", "v1").unwrap();
        let stale_ns = workspace.stat("a.md").unwrap().mtime_ns;

        workspace.write_text("a.md", "v2").unwrap();
        force_mtime_ns(&root, "a.md", stale_ns.unwrap() + 1);
        assert_ne!(
            workspace.stat("a.md").unwrap().mtime_ns,
            stale_ns,
            "the sub-second gap this test exists for did not stage"
        );

        let err = workspace
            .write_text_if_unchanged("a.md", stale_ns, None, "v3")
            .unwrap_err();
        assert!(matches!(err, ChanError::WriteConflict { .. }));
        assert_eq!(workspace.read_text("a.md").unwrap(), "v2");
    }

    /// Stamp `rel`'s mtime to an exact value, so a test can stage the
    /// collision the CAS has to survive instead of waiting for the
    /// filesystem to produce one.
    fn force_mtime_ns(root: &TempDir, rel: &str, mtime_ns: i64) {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(root.path().join(rel))
            .unwrap();
        let stamp = std::time::UNIX_EPOCH + std::time::Duration::from_nanos(mtime_ns as u64);
        file.set_times(std::fs::FileTimes::new().set_modified(stamp))
            .unwrap();
    }

    /// The load-bearing case: a filesystem timestamp does not advance
    /// on every write, so an external edit can carry the very token
    /// the caller captured. The mtime test alone reads that as "the
    /// disk is untouched" and overwrites a file nobody looked at.
    #[test]
    fn write_text_if_unchanged_conflicts_when_an_external_edit_kept_the_mtime() {
        let (_cfg, root, workspace) = fixture();
        workspace.write_text("a.md", "baseline").unwrap();
        let token = workspace.stat("a.md").unwrap().mtime_ns;

        workspace.write_text("a.md", "external").unwrap();
        force_mtime_ns(&root, "a.md", token.unwrap());
        assert_eq!(
            workspace.stat("a.md").unwrap().mtime_ns,
            token,
            "the collision this test exists for did not stage"
        );

        let err = workspace
            .write_text_if_unchanged("a.md", token, Some("baseline"), "mine")
            .unwrap_err();
        assert!(matches!(err, ChanError::WriteConflict { .. }));
        assert_eq!(
            workspace.read_text("a.md").unwrap(),
            "external",
            "the external edit must survive"
        );
    }

    /// The same equality, with the disk genuinely untouched, still
    /// writes. Verification must not turn every save into a conflict.
    #[test]
    fn write_text_if_unchanged_writes_when_the_disk_still_holds_the_expected_bytes() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("a.md", "baseline").unwrap();
        let token = workspace.stat("a.md").unwrap().mtime_ns;
        workspace
            .write_text_if_unchanged("a.md", token, Some("baseline"), "mine")
            .unwrap();
        assert_eq!(workspace.read_text("a.md").unwrap(), "mine");
    }

    /// A caller with no belief about the disk keeps the mtime-only
    /// contract, since it has nothing to be verified against.
    #[test]
    fn write_text_if_unchanged_without_an_expectation_stays_mtime_only() {
        let (_cfg, root, workspace) = fixture();
        workspace.write_text("a.md", "baseline").unwrap();
        let token = workspace.stat("a.md").unwrap().mtime_ns;
        workspace.write_text("a.md", "external").unwrap();
        force_mtime_ns(&root, "a.md", token.unwrap());

        workspace
            .write_text_if_unchanged("a.md", token, None, "mine")
            .unwrap();
        assert_eq!(workspace.read_text("a.md").unwrap(), "mine");
    }

    /// A disk that cannot be read cannot be shown to be safe, so the
    /// write is refused rather than risked.
    #[test]
    fn write_text_if_unchanged_conflicts_when_the_disk_cannot_be_verified() {
        let (_cfg, root, workspace) = fixture();
        workspace.write_text("a.md", "baseline").unwrap();
        let token = workspace.stat("a.md").unwrap().mtime_ns;

        std::fs::write(root.path().join("a.md"), [0xff, 0xfe, 0x00]).unwrap();
        force_mtime_ns(&root, "a.md", token.unwrap());

        let err = workspace
            .write_text_if_unchanged("a.md", token, Some("baseline"), "mine")
            .unwrap_err();
        assert!(matches!(err, ChanError::WriteConflict { .. }));
    }

    #[test]
    fn write_bytes_allows_binary() {
        let (_cfg, _root, workspace) = fixture();
        workspace
            .write_bytes("img.png", &[0xff, 0xd8, 0xff])
            .unwrap();
        assert_eq!(workspace.read("img.png").unwrap(), vec![0xff, 0xd8, 0xff]);
    }

    #[test]
    fn write_bytes_replaces_a_file_open_by_another_handle() {
        use std::io::Read;

        let (_cfg, root, workspace) = fixture();
        workspace.write_bytes("shared.bin", b"old-bytes").unwrap();
        let mut reader = std::fs::File::open(root.path().join("shared.bin")).unwrap();
        workspace.write_bytes("shared.bin", b"new-bytes").unwrap();
        let mut old = Vec::new();
        reader.read_to_end(&mut old).unwrap();
        assert_eq!(old, b"old-bytes", "open reader did not keep the old bytes");
        assert_eq!(
            workspace.read("shared.bin").unwrap(),
            b"new-bytes",
            "fresh open did not see the replacement"
        );
    }

    #[test]
    fn write_bytes_rejects_binary_for_editable_text_path() {
        let (_cfg, _root, workspace) = fixture();

        let err = workspace.write_bytes("note.md", &[0xff, 0xfe]).unwrap_err();

        assert!(matches!(err, ChanError::NonUtf8EditableText(_)), "{err:?}");
        assert!(err
            .to_string()
            .contains("non-UTF-8 bytes to editable text file"));
        assert!(!workspace.exists("note.md"));
    }

    #[test]
    fn write_bytes_treats_legacy_dot_drafts_as_user_content() {
        let (_cfg, root, workspace) = fixture();
        workspace.create_draft_dir("untitled-1").unwrap();
        std::fs::create_dir_all(root.path().join(".Drafts/untitled-1")).unwrap();
        // The old user directory is ordinary content. A workspace-root
        // write to it cannot touch a new draft in the sidecar.
        workspace
            .write_bytes(".Drafts/untitled-1/pasted.png", &[0x89, b'P', b'N', b'G'])
            .unwrap();

        assert_eq!(
            workspace.read(".Drafts/untitled-1/pasted.png").unwrap(),
            vec![0x89, b'P', b'N', b'G']
        );
        assert!(!workspace
            .drafts_dir()
            .join("untitled-1/pasted.png")
            .exists());
        assert!(root.path().join(".Drafts/untitled-1/pasted.png").is_file());
    }

    #[test]
    fn write_text_rejects_oversize_content_for_new_file() {
        let (_cfg, _root, workspace) = fixture();
        // One byte over the cap. Allocating 2 MiB+1 is fine; the
        // guard rejects before any I/O.
        let big = "x".repeat(TEXT_WRITE_LIMIT as usize + 1);
        let err = workspace.write_text("a.md", &big).unwrap_err();
        match err {
            ChanError::WriteTooLarge { kind, size, limit } => {
                assert_eq!(kind, "text");
                assert_eq!(limit, TEXT_WRITE_LIMIT);
                assert_eq!(size, TEXT_WRITE_LIMIT + 1);
            }
            other => panic!("unexpected error: {other:?}"),
        }
        assert!(!workspace.exists("a.md"));
    }

    /// Both sides of the configured ceiling: the last write that fits is
    /// accepted and the first byte past it is refused. Asserting only the
    /// refusal would pass against a ceiling lower than the test believes.
    #[test]
    fn write_bytes_accepts_the_exact_ceiling_and_refuses_one_byte_over() {
        let cap = 4096;
        let (_cfg, _root, workspace) = fixture_with_transfer_cap(cap);

        workspace
            .write_bytes("exact.bin", &vec![0u8; cap as usize])
            .unwrap();
        assert_eq!(workspace.stat("exact.bin").unwrap().size, cap);

        let err = workspace
            .write_bytes("over.bin", &vec![0u8; cap as usize + 1])
            .unwrap_err();
        assert!(matches!(
            err,
            ChanError::WriteTooLarge {
                kind: "bytes",
                size,
                limit,
            } if size == cap + 1 && limit == cap
        ));
        assert!(!workspace.exists("over.bin"));
    }

    /// The ceiling is configuration rather than a constant, which only a
    /// second workspace at a different value can show: each must refuse at its
    /// own boundary and accept what the other refuses.
    #[test]
    fn two_workspaces_enforce_their_own_configured_ceilings() {
        let (_small_cfg, _small_root, small) = fixture_with_transfer_cap(1024);
        let (_large_cfg, _large_root, large) = fixture_with_transfer_cap(8192);

        assert_eq!(small.transfer_max_bytes(), 1024);
        assert_eq!(large.transfer_max_bytes(), 8192);

        let payload = vec![0u8; 4096];
        assert!(matches!(
            small.write_bytes("blob.bin", &payload).unwrap_err(),
            ChanError::WriteTooLarge { limit: 1024, .. }
        ));
        large.write_bytes("blob.bin", &payload).unwrap();
        assert_eq!(large.stat("blob.bin").unwrap().size, 4096);
    }

    /// A pre-cap file (or a binary mistakenly named `.md`) larger
    /// than the configured limit must remain editable: writes up to
    /// its current size go through, only growth beyond it is
    /// rejected. Without this rule, shipping the cap would silently
    /// turn every legacy big file read-only on next save.
    #[test]
    fn write_text_allows_edits_to_legacy_oversize_file() {
        let (_cfg, root, workspace) = fixture();
        // Plant a 3 MiB file directly via std (bypasses the cap).
        let path = root.path().join("legacy.md");
        let big = "y".repeat(TEXT_WRITE_LIMIT as usize + 1024 * 1024);
        std::fs::write(&path, &big).unwrap();
        // Editing the file at the same size succeeds.
        let same_size = "z".repeat(big.len());
        workspace.write_text("legacy.md", &same_size).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len() as usize, big.len());
        // Shrinking succeeds (well within max(prev, limit)).
        workspace.write_text("legacy.md", "shrunk").unwrap();
        assert_eq!(workspace.read_text("legacy.md").unwrap(), "shrunk");
    }

    /// Growing a legacy oversize file past its current size IS
    /// rejected: the effective limit is max(prev_size, configured
    /// limit), so a 3 MiB file caps at 3 MiB on the next write.
    #[test]
    fn write_text_rejects_growth_past_legacy_size() {
        let (_cfg, root, workspace) = fixture();
        let path = root.path().join("legacy.md");
        let prev = "y".repeat(TEXT_WRITE_LIMIT as usize + 1024);
        std::fs::write(&path, &prev).unwrap();
        // One byte over the existing size, well above the configured cap.
        let grown = "z".repeat(prev.len() + 1);
        let err = workspace.write_text("legacy.md", &grown).unwrap_err();
        match err {
            ChanError::WriteTooLarge { limit, size, .. } => {
                assert_eq!(limit, prev.len() as u64, "effective limit = prev size");
                assert_eq!(size, grown.len() as u64);
            }
            other => panic!("unexpected error: {other:?}"),
        }
        // File on disk unchanged.
        assert_eq!(std::fs::metadata(&path).unwrap().len() as usize, prev.len());
    }

    #[test]
    fn list_skips_chan_and_git_at_top_level() {
        let (_cfg, root, workspace) = fixture();
        std::fs::create_dir_all(root.path().join(".chan")).unwrap();
        std::fs::create_dir_all(root.path().join(".git")).unwrap();
        std::fs::write(root.path().join("note.md"), "hi").unwrap();
        let entries = workspace.list("").unwrap();
        let names: Vec<_> = entries.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains(&"note.md"));
        assert!(!names.contains(&".chan"));
        assert!(!names.contains(&".git"));
    }

    #[test]
    fn rename_moves_file() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("a.md", "x").unwrap();
        workspace.rename("a.md", "b/c.md").unwrap();
        assert!(!workspace.exists("a.md"));
        assert!(workspace.exists("b/c.md"));
    }

    // A second open of the same root in THIS process is refused: the writer
    // flock is held by our own pid, so it surfaces `WorkspaceAlreadyOpen` (this
    // chan already has it), not the cross-process `WorkspaceLocked`. The refusal
    // -- no second writer -- is the load-bearing invariant; only the error type
    // distinguishes our own process from a foreign holder (a separate process,
    // a different pid, still yields `WorkspaceLocked`). A fresh `Library` handle
    // has an empty live_workspaces map, so the open reaches the flock rather
    // than the map's pre-check. (`lock::is_contended` maps the Windows
    // LockFileEx error to contention too, so this holds on Windows as on Unix.)
    #[test]
    fn second_open_in_same_process_is_already_open() {
        let (cfg, root, _workspace) = fixture();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        let err = lib.open_workspace(root.path()).unwrap_err();
        assert!(matches!(err, ChanError::WorkspaceAlreadyOpen));
    }

    /// Defensive: if the registered workspace path has been replaced by
    /// a symlink (or a regular file) between registration and the
    /// next open, refuse rather than carry on as if it were still a
    /// real directory.
    #[cfg(unix)]
    #[test]
    fn open_refuses_when_root_is_symlink() {
        use std::os::unix::fs::symlink;
        let cfg = TempDir::new().unwrap();
        let real = TempDir::new().unwrap();
        let staging = TempDir::new().unwrap();
        // Register a real directory ...
        let registered_path = staging.path().join("workspace");
        std::fs::create_dir(&registered_path).unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(&registered_path).unwrap();
        // ... then swap it for a symlink to a different directory.
        std::fs::remove_dir(&registered_path).unwrap();
        symlink(real.path(), &registered_path).unwrap();
        let err = lib.open_workspace(&registered_path).unwrap_err();
        assert!(matches!(err, ChanError::SpecialFile { .. }));
    }

    #[test]
    fn open_refuses_when_root_is_regular_file() {
        let cfg = TempDir::new().unwrap();
        let staging = TempDir::new().unwrap();
        let registered_path = staging.path().join("workspace");
        std::fs::create_dir(&registered_path).unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(&registered_path).unwrap();
        // Replace the directory with a regular file.
        std::fs::remove_dir(&registered_path).unwrap();
        std::fs::write(&registered_path, b"not a workspace").unwrap();
        let err = lib.open_workspace(&registered_path).unwrap_err();
        assert!(matches!(err, ChanError::SpecialFile { .. }));
    }

    #[cfg(unix)]
    #[test]
    fn read_text_rejects_symlink_target() {
        use std::os::unix::fs::symlink;
        let (_cfg, root, workspace) = fixture();
        std::fs::write(root.path().join("real.md"), "hi").unwrap();
        symlink("real.md", root.path().join("alias.md")).unwrap();
        let err = workspace.read_text("alias.md").unwrap_err();
        assert!(matches!(err, ChanError::SpecialFile { .. }));
    }

    #[cfg(unix)]
    #[test]
    fn read_rejects_unix_socket() {
        use std::os::unix::net::UnixListener;
        let (_cfg, root, workspace) = fixture();
        let _l = UnixListener::bind(root.path().join("s")).unwrap();
        let err = workspace.read("s").unwrap_err();
        assert!(matches!(err, ChanError::SpecialFile { .. }));
    }

    #[cfg(unix)]
    #[test]
    fn write_text_refuses_to_clobber_symlink() {
        use std::os::unix::fs::symlink;
        let (_cfg, root, workspace) = fixture();
        std::fs::write(root.path().join("target.md"), "v1").unwrap();
        symlink("target.md", root.path().join("today.md")).unwrap();
        let err = workspace.write_text("today.md", "v2").unwrap_err();
        assert!(matches!(err, ChanError::SpecialFile { .. }));
        // Both the symlink and its target are intact.
        assert_eq!(
            std::fs::read_to_string(root.path().join("target.md")).unwrap(),
            "v1"
        );
    }

    #[cfg(unix)]
    #[test]
    fn write_refuses_through_midpath_symlink_to_outside() {
        use std::os::unix::fs::symlink;
        let outside = TempDir::new().unwrap();
        let (_cfg, root, workspace) = fixture();
        symlink(outside.path(), root.path().join("Backup")).unwrap();
        let err = workspace.write_text("Backup/today.md", "x").unwrap_err();
        assert!(matches!(err, ChanError::SymlinkEscape(_)));
        // The escape path was never written.
        assert!(!outside.path().join("today.md").exists());
    }

    #[cfg(unix)]
    #[test]
    fn list_tree_drops_symlinks_and_sockets() {
        use std::os::unix::fs::symlink;
        use std::os::unix::net::UnixListener;
        let (_cfg, root, workspace) = fixture();
        std::fs::write(root.path().join("note.md"), "hi").unwrap();
        symlink("note.md", root.path().join("alias.md")).unwrap();
        let _l = UnixListener::bind(root.path().join("sock")).unwrap();
        let entries = workspace.list_tree().unwrap();
        let paths: Vec<_> = entries.iter().map(|e| e.path.clone()).collect();
        assert!(paths.contains(&"note.md".to_string()));
        assert!(!paths.iter().any(|p| p == "alias.md"));
        assert!(!paths.iter().any(|p| p == "sock"));
    }

    #[cfg(unix)]
    #[test]
    fn list_keeps_symlink_entries_visible() {
        use std::os::unix::fs::symlink;
        use std::os::unix::net::UnixListener;
        let (_cfg, root, workspace) = fixture();
        std::fs::write(root.path().join("note.md"), "hi").unwrap();
        symlink("note.md", root.path().join("alias.md")).unwrap();
        let _l = UnixListener::bind(root.path().join("sock")).unwrap();

        let entries = workspace.list("").unwrap();
        let names: Vec<_> = entries.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains(&"note.md"));
        assert!(names.contains(&"alias.md"));
        assert!(!names.contains(&"sock"));
    }

    #[test]
    fn list_tree_prefix_scopes_walk_and_keeps_root_relative_paths() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("notes/a.md", "a").unwrap();
        workspace.write_text("notes/deep/b.md", "b").unwrap();
        workspace.write_text("other/c.md", "c").unwrap();
        workspace.write_text("top.md", "t").unwrap();

        let entries = workspace.list_tree_prefix("notes").unwrap();
        let paths: Vec<_> = entries.iter().map(|e| e.path.as_str()).collect();
        // Prefix entry plus everything under it; nothing outside.
        assert!(paths.contains(&"notes"));
        assert!(paths.contains(&"notes/a.md"));
        assert!(paths.contains(&"notes/deep"));
        assert!(paths.contains(&"notes/deep/b.md"));
        assert!(!paths.contains(&"top.md"));
        assert!(!paths.iter().any(|p| p.starts_with("other")));
    }

    #[test]
    fn list_tree_prefix_with_trailing_slash_normalizes() {
        // The list_files tool trims a trailing slash before calling
        // us; verify the workspace method itself accepts both shapes so
        // host-direct callers don't trip on the slash.
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("notes/a.md", "a").unwrap();
        let with_slash = workspace.list_tree_prefix("notes/").unwrap();
        let without = workspace.list_tree_prefix("notes").unwrap();
        assert_eq!(
            with_slash.iter().map(|e| &e.path).collect::<Vec<_>>(),
            without.iter().map(|e| &e.path).collect::<Vec<_>>(),
        );
    }

    #[cfg(unix)]
    #[test]
    fn list_tree_prefix_rejects_midpath_symlink_outside_workspace() {
        use std::os::unix::fs::symlink;
        let (_cfg, root, workspace) = fixture();
        let outside = TempDir::new().unwrap();
        std::fs::create_dir_all(outside.path().join("victim")).unwrap();
        std::fs::write(outside.path().join("victim/leak.md"), "secret").unwrap();
        // Create a symlink inside the workspace that points outside it.
        // resolve_safe_strict canonicalizes the deepest existing
        // ancestor and rejects anything that lands above the workspace
        // root, so list_tree_prefix must error rather than walk into
        // the foreign tree.
        symlink(outside.path(), root.path().join("escape")).unwrap();
        let err = workspace.list_tree_prefix("escape/victim").unwrap_err();
        assert!(matches!(err, ChanError::SymlinkEscape(_)), "got {err:?}");
    }

    #[test]
    fn list_tree_prefix_rejects_dotdot() {
        let (_cfg, _root, workspace) = fixture();
        let err = workspace.list_tree_prefix("../escape").unwrap_err();
        assert!(matches!(err, ChanError::PathEscape), "got {err:?}");
    }

    #[test]
    fn list_tree_unified_includes_legacy_dot_drafts_as_user_content() {
        let (_cfg, root, workspace) = fixture();
        workspace.write_text("notes/intro.md", "# intro\n").unwrap();
        workspace.create_draft_dir("untitled-1").unwrap();
        std::fs::create_dir_all(root.path().join(".Drafts/untitled-1")).unwrap();
        workspace
            .write_text(".Drafts/untitled-1/draft.md", "# draft\n")
            .unwrap();
        workspace
            .write_bytes(".Drafts/untitled-1/pasted.png", &[1, 2, 3])
            .unwrap();

        // The old user directory appears as ordinary content. The new
        // sidecar draft has no workspace-relative tree path.
        let entries = workspace.list_tree_unified().unwrap();
        let paths: Vec<_> = entries.iter().map(|entry| entry.path.as_str()).collect();
        assert!(paths.contains(&"notes/intro.md"));
        assert!(paths.contains(&".Drafts"));
        assert!(paths.contains(&".Drafts/untitled-1"));
        assert!(paths.contains(&".Drafts/untitled-1/draft.md"));
        assert!(paths.contains(&".Drafts/untitled-1/pasted.png"));
        assert!(!paths.iter().any(|path| path.starts_with("Drafts/")));
    }

    #[test]
    fn list_tree_prefix_unified_scopes_legacy_dot_drafts() {
        let (_cfg, root, workspace) = fixture();
        workspace.create_draft_dir("untitled-1").unwrap();
        workspace.create_draft_dir("untitled-2").unwrap();
        std::fs::create_dir_all(root.path().join(".Drafts/untitled-1")).unwrap();
        std::fs::create_dir_all(root.path().join(".Drafts/untitled-2")).unwrap();
        workspace
            .write_text(".Drafts/untitled-1/draft.md", "# draft\n")
            .unwrap();
        workspace
            .write_text(".Drafts/untitled-2/draft.md", "# other\n")
            .unwrap();

        let entries = workspace
            .list_tree_prefix_unified(".Drafts/untitled-1")
            .unwrap();
        let paths: Vec<_> = entries.iter().map(|entry| entry.path.as_str()).collect();
        assert!(paths.contains(&".Drafts/untitled-1"));
        assert!(paths.contains(&".Drafts/untitled-1/draft.md"));
        assert!(!paths
            .iter()
            .any(|path| path.starts_with(".Drafts/untitled-2")));
    }

    #[cfg(unix)]
    #[test]
    fn remove_rejects_symlink_with_special_file_error() {
        use std::os::unix::fs::symlink;
        let (_cfg, root, workspace) = fixture();
        std::fs::write(root.path().join("real.md"), "hi").unwrap();
        symlink("real.md", root.path().join("alias.md")).unwrap();
        // Trash refuses to swallow non-regular non-directory entries:
        // restoring a symlink across a cross-fs trash is fragile, and
        // chan-workspace never creates them on its own. Users delete them
        // out-of-band if they really want them gone.
        let err = workspace.remove("alias.md").unwrap_err();
        assert!(matches!(err, ChanError::SpecialFile { .. }));
        // Both the symlink and its target are intact.
        assert!(root.path().join("alias.md").symlink_metadata().is_ok());
        assert!(root.path().join("real.md").exists());
    }

    #[test]
    fn index_file_writes_one_bm25_chunk_per_heading_section() {
        let (_cfg, _root, workspace) = fixture();
        workspace
            .write_text(
                "sections.md",
                "# One\n\nalphaterm body\n\n# Two\n\nbetaterm body\n\n# Three\n\ngammaterm body\n",
            )
            .unwrap();
        workspace.index_file("sections.md").unwrap();
        let opts = SearchOpts::default();
        let mut chunk_ids = Vec::new();
        for term in ["alphaterm", "betaterm", "gammaterm"] {
            let hits = workspace.search(term, &opts).unwrap().hits;
            assert_eq!(
                hits.len(),
                1,
                "{term} must live in exactly one chunk: {hits:?}"
            );
            assert_eq!(hits[0].path, "sections.md");
            chunk_ids.push(hits[0].chunk_id.clone());
        }
        chunk_ids.sort();
        chunk_ids.dedup();
        assert_eq!(
            chunk_ids,
            ["h-0", "h-1", "h-2"],
            "one BM25 chunk per ATX section, none duplicated"
        );
    }

    #[test]
    fn remove_then_restore_round_trips() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("notes/a.md", "hello").unwrap();
        workspace.remove("notes/a.md").unwrap();
        assert!(!workspace.exists("notes/a.md"));
        let entries = workspace.trash_list().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].original_path, "notes/a.md");
        workspace.trash_restore(&entries[0].id).unwrap();
        assert_eq!(workspace.read_text("notes/a.md").unwrap(), "hello");
        assert!(workspace.trash_list().unwrap().is_empty());
    }

    #[test]
    fn remove_forgets_the_graph_rows_of_a_non_canonical_spelling() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("notes/a.md", "a").unwrap();
        workspace.write_text("b.md", "b").unwrap();
        workspace.reindex(None).unwrap();
        let graph_files = |workspace: &Workspace| {
            let mut files = workspace.graph().unwrap().files().unwrap();
            files.sort();
            files
        };
        assert_eq!(graph_files(&workspace), vec!["b.md", "notes/a.md"]);

        workspace.remove("notes/").unwrap();
        workspace.remove("./b.md").unwrap();

        assert!(
            graph_files(&workspace).is_empty(),
            "{:?}",
            graph_files(&workspace)
        );
        let mut labels: Vec<String> = workspace
            .trash_list()
            .unwrap()
            .into_iter()
            .map(|entry| entry.original_path)
            .collect();
        labels.sort();
        assert_eq!(labels, vec!["b.md", "notes"]);
    }

    #[test]
    fn remove_recursive_directory() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("notes/a.md", "a").unwrap();
        workspace.write_text("notes/sub/b.md", "bb").unwrap();
        workspace.remove("notes").unwrap();
        assert!(!workspace.exists("notes/a.md"));
        let entries = workspace.trash_list().unwrap();
        assert_eq!(entries.len(), 1);
        assert!(entries[0].is_dir);
        workspace.trash_restore(&entries[0].id).unwrap();
        assert_eq!(workspace.read_text("notes/a.md").unwrap(), "a");
        assert_eq!(workspace.read_text("notes/sub/b.md").unwrap(), "bb");
    }

    #[test]
    fn trash_restore_refuses_when_dest_exists() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("a.md", "v1").unwrap();
        workspace.remove("a.md").unwrap();
        workspace.write_text("a.md", "v2").unwrap();
        let id = workspace.trash_list().unwrap()[0].id.clone();
        let err = workspace.trash_restore(&id).unwrap_err();
        assert!(matches!(err, ChanError::TrashOccupied(_)));
        assert_eq!(workspace.read_text("a.md").unwrap(), "v2");
        assert_eq!(workspace.trash_list().unwrap().len(), 1);
    }

    #[test]
    fn trash_purge_and_empty() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("a.md", "x").unwrap();
        workspace.write_text("b.md", "y").unwrap();
        workspace.remove("a.md").unwrap();
        workspace.remove("b.md").unwrap();
        let entries = workspace.trash_list().unwrap();
        assert_eq!(entries.len(), 2);
        workspace.trash_purge(&entries[0].id).unwrap();
        assert_eq!(workspace.trash_list().unwrap().len(), 1);
        assert_eq!(
            workspace.trash_empty().unwrap(),
            TrashEmptyReport {
                removed: 1,
                kept_for_recovery: 0
            }
        );
        assert!(workspace.trash_list().unwrap().is_empty());
    }

    #[test]
    fn trash_empty_keeps_an_entry_marked_for_recovery() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("ordinary.md", "x").unwrap();
        workspace.remove("ordinary.md").unwrap();
        // The meta write fails and the undo is blocked, so the trash entry
        // holds the only copy of keep.md and carries the recovery marker.
        workspace.write_text("keep.md", "the only copy").unwrap();
        trash::inject_test_meta_write_failure(
            &workspace.paths.trash,
            Some(&workspace.root().join("keep.md")),
        );
        workspace.remove("keep.md").unwrap_err();
        let marked = trash::recovery_marked_ids(&workspace.paths.trash);
        assert_eq!(marked.len(), 1);
        let payload = workspace.paths.trash.join(&marked[0]).join("payload");

        let report = workspace.trash_empty().unwrap();

        assert_eq!(
            report,
            TrashEmptyReport {
                removed: 1,
                kept_for_recovery: 1
            }
        );
        assert!(workspace.trash_list().unwrap().is_empty());
        assert_eq!(
            std::fs::read_to_string(&payload).ok().as_deref(),
            Some("the only copy"),
            "empty trash destroyed the only remaining copy"
        );

        workspace.trash_purge(&marked[0]).unwrap();
        assert!(!payload.exists());
        assert!(trash::recovery_marked_ids(&workspace.paths.trash).is_empty());
    }

    // ---- drafts ----

    #[test]
    fn workspace_draft_creation_uses_sidecar_without_changing_user_root() {
        let (_cfg, root, workspace) = fixture();
        let user_drafts = root.path().join(".Drafts");
        std::fs::create_dir(&user_drafts).unwrap();
        std::fs::write(user_drafts.join("old.md"), "old user text").unwrap();
        let sidecar_drafts = workspace
            .paths()
            .root
            .canonicalize()
            .unwrap()
            .join("Drafts");

        let created = workspace.create_draft_dir("untitled-1").unwrap();

        assert_eq!(created.abs, sidecar_drafts.join("untitled-1"));
        assert!(created.abs.is_dir());
        assert_eq!(
            std::fs::read_to_string(user_drafts.join("old.md")).unwrap(),
            "old user text"
        );
        assert!(!user_drafts.join("untitled-1").exists());
    }

    #[test]
    fn workspace_draft_reuse_gets_a_new_private_identity() {
        let (_cfg, _root, workspace) = fixture();
        let first = workspace.create_draft_dir("untitled").unwrap();
        let first_id = std::fs::read_to_string(first.abs.join(".chan-draft-id"))
            .expect("a workspace draft must have a durable private identity");
        assert!(!first_id.trim().is_empty());
        std::fs::write(first.abs.join("draft.md"), "# first\n").unwrap();
        let inspection = workspace.inspect_draft("untitled").unwrap();
        assert_eq!(inspection.file_count, 1);
        assert_eq!(inspection.primary_path, "draft.md");
        assert!(!inspection.has_attachments);

        workspace.discard_draft("untitled").unwrap();
        let second = workspace.create_draft_dir("untitled").unwrap();
        let second_id = std::fs::read_to_string(second.abs.join(".chan-draft-id"))
            .expect("a reused name must get its own identity");
        assert_ne!(first_id, second_id);
    }

    #[test]
    fn draft_lifecycle_waits_for_a_pinned_writer_and_retires_the_old_id() {
        let (_cfg, _root, workspace) = fixture();
        workspace.create_draft_dir("untitled").unwrap();
        let old_id = workspace.draft_id("untitled").unwrap();
        let held = workspace.pin_draft("untitled", &old_id).unwrap();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let closing = workspace.clone();
        let closing_id = old_id.clone();
        let worker = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            let mut lifecycle = closing
                .begin_draft_lifecycle("untitled", &closing_id)
                .unwrap();
            closing.discard_draft("untitled").unwrap();
            lifecycle.retire();
            done_tx.send(()).unwrap();
        });
        started_rx
            .recv_timeout(std::time::Duration::from_secs(1))
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if matches!(
                workspace.pin_draft("untitled", &old_id),
                Err(ChanError::StaleDraft { .. })
            ) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "lifecycle never closed admission"
            );
            std::thread::yield_now();
        }
        assert!(matches!(
            done_rx.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));
        drop(held);
        done_rx
            .recv_timeout(std::time::Duration::from_secs(15))
            .unwrap();
        worker.join().unwrap();

        workspace.create_draft_dir("untitled").unwrap();
        let new_id = workspace.draft_id("untitled").unwrap();
        assert_ne!(old_id, new_id);
        assert!(workspace.pin_draft("untitled", &old_id).is_err());
        assert!(workspace.pin_draft("untitled", &new_id).is_ok());
    }

    #[test]
    fn workspace_draft_discard_uses_flat_sidecar_trash() {
        let (_cfg, root, workspace) = fixture();
        let created = workspace.create_draft_dir("untitled-1").unwrap();
        std::fs::write(created.abs.join("draft.md"), "unsaved draft").unwrap();

        workspace.discard_draft("untitled-1").unwrap();

        let store = crate::DraftStore::open(&workspace.paths().root).unwrap();
        let entries = store.trash_list().unwrap();
        assert_eq!(
            entries.len(),
            1,
            "discard did not enter the sidecar draft trash"
        );
        assert_eq!(entries[0].original_path, "Drafts/untitled-1");
        assert!(!root.path().join(".Drafts/untitled-1").exists());
        assert!(workspace.trash_list().unwrap().is_empty());
    }

    #[test]
    fn drafts_dir_created_lazily_on_first_draft() {
        let (_cfg, root, workspace) = fixture();
        assert_eq!(
            workspace.drafts_dir(),
            workspace
                .paths()
                .root
                .canonicalize()
                .unwrap()
                .join("Drafts"),
            "drafts dir should be under the metadata-key sidecar"
        );
        assert!(
            !workspace.drafts_dir().exists(),
            "drafts dir should not exist before the first draft"
        );
        assert!(workspace.list_drafts().unwrap().is_empty());

        workspace.create_draft_dir("untitled-1").unwrap();
        assert!(
            workspace.drafts_dir().is_dir(),
            "drafts dir should materialize after the first draft"
        );
        assert!(!root.path().join(".Drafts").exists());
    }

    #[test]
    fn discarded_draft_is_a_restorable_trash_entry() {
        let (_cfg, _root, workspace) = fixture();
        workspace.create_draft_dir("untitled-1").unwrap();
        let store = crate::DraftStore::open(&workspace.paths().root).unwrap();
        store
            .write_primary("untitled-1", "draft.md", "# keep me\n")
            .unwrap();

        workspace.discard_draft("untitled-1").unwrap();

        // A flat entry in the dedicated draft trash, not workspace trash.
        let entries = store.trash_list().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].original_path, "Drafts/untitled-1");
        assert!(entries[0].is_dir);
        assert!(workspace.trash_list().unwrap().is_empty());
        store.trash_restore(&entries[0].id).unwrap();
        assert_eq!(
            std::fs::read_to_string(workspace.drafts_dir().join("untitled-1/draft.md")).unwrap(),
            "# keep me\n"
        );
    }

    #[test]
    fn discarded_draft_survives_reopen_and_nested_legacy_discards_are_hoisted() {
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();

        workspace.create_draft_dir("untitled-1").unwrap();
        let store = crate::DraftStore::open(&workspace.paths().root).unwrap();
        store
            .write_primary("untitled-1", "draft.md", "# fresh\n")
            .unwrap();
        workspace.discard_draft("untitled-1").unwrap();

        // Plant an entry in the nested `drafts/` bucket older releases
        // wrote, so the reopen exercises the hoist ahead of its sweep.
        let paths =
            crate::paths::workspace_paths_for_metadata_key_in(cfg.path(), workspace.metadata_key());
        let legacy_src = cfg.path().join("legacy-draft");
        std::fs::create_dir_all(&legacy_src).unwrap();
        std::fs::write(legacy_src.join("draft.md"), b"# legacy\n").unwrap();
        trash::move_into(
            &paths.trash.join("drafts"),
            &legacy_src,
            ".Drafts/untitled-2",
            true,
        )
        .unwrap();

        drop(workspace);
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();

        let labels: Vec<String> = crate::DraftStore::open(&workspace.paths().root)
            .unwrap()
            .trash_list()
            .unwrap()
            .into_iter()
            .map(|e| e.original_path)
            .collect();
        assert_eq!(labels, ["Drafts/untitled-1"]);
        let legacy: Vec<String> = workspace
            .trash_list()
            .unwrap()
            .into_iter()
            .map(|e| e.original_path)
            .collect();
        assert_eq!(legacy, [".Drafts/untitled-2"]);
    }

    #[test]
    fn draft_creation_refuses_missing_workspace_root_without_recreating_it() {
        let (_cfg, _root, workspace) = fixture();
        let root_path = workspace.root().to_path_buf();
        std::fs::remove_dir_all(&root_path).expect("remove harness-owned workspace");
        assert!(!root_path.exists(), "workspace root survived deletion");

        let error = workspace
            .create_draft_dir("untitled-1")
            .expect_err("missing workspace root must reject a new draft");
        assert!(
            matches!(
                error,
                ChanError::WorkspaceRootMissing(ref missing) if missing == &root_path
            ),
            "unexpected draft error: {error}"
        );
        assert!(
            !root_path.exists(),
            "draft creation recreated the deleted workspace root"
        );
    }

    #[test]
    fn text_write_refuses_missing_workspace_root_without_recreating_it() {
        let (_cfg, _root, workspace) = fixture();
        let root_path = workspace.root().to_path_buf();
        std::fs::remove_dir_all(&root_path).expect("remove harness-owned workspace");

        let error = workspace
            .write_text("new.md", "must not land in an orphaned capability")
            .expect_err("missing workspace root must reject a text write");
        assert!(
            matches!(
                error,
                ChanError::WorkspaceRootMissing(ref missing) if missing == &root_path
            ),
            "unexpected write error: {error}"
        );
        assert!(
            !root_path.exists(),
            "text write recreated the deleted workspace root"
        );
    }

    #[cfg(unix)]
    #[test]
    fn open_handle_refuses_a_replacement_at_the_same_root_path() {
        let (_cfg, _root, workspace) = fixture();
        let root_path = workspace.root().to_path_buf();
        std::fs::remove_dir_all(&root_path).expect("remove original workspace root");
        std::fs::create_dir(&root_path).expect("create replacement workspace root");

        let error = workspace
            .write_text("new.md", "must not land in the unlinked original")
            .expect_err("an open handle must reject a replacement root");
        assert!(
            matches!(
                error,
                ChanError::WorkspaceRootMissing(ref missing) if missing == &root_path
            ),
            "unexpected replacement error: {error}"
        );
        assert!(
            !root_path.join("new.md").exists(),
            "write crossed from the original capability into its replacement"
        );
    }

    #[cfg(unix)]
    #[test]
    fn atomic_text_write_reports_root_removed_during_stream() {
        let (_cfg, _root, workspace) = fixture();
        let root_path = workspace.root().to_path_buf();
        workspace.write_text("note.md", "before").unwrap();

        let error = workspace
            .write_atomic_stream("note.md", AtomicWriteKind::Text, |sink| {
                sink.write_chunk(b"after")?;
                std::fs::remove_dir_all(&root_path)?;
                Ok(())
            })
            .expect_err("a write racing root deletion must not report success");
        assert!(
            matches!(
                error,
                ChanError::WorkspaceRootMissing(ref missing) if missing == &root_path
            ),
            "unexpected write error: {error}"
        );
        assert!(!root_path.exists(), "workspace root survived deletion");
    }

    #[test]
    fn drafts_create_list_and_promote_roundtrip() {
        // Round-trip: create two drafts, list them,
        // promote one into the workspace root + verify the directory
        // moved + the draft is no longer listed.
        let (_cfg, root, workspace) = fixture();
        let a = workspace.create_draft_dir("untitled-1").unwrap();
        // An arbitrary non-`untitled` draft dir: listing must not
        // assume the Cmd+N prefix.
        let b = workspace.create_draft_dir("scratch-2").unwrap();
        assert!(a.abs.is_dir());
        assert!(b.abs.is_dir());

        // Seed a draft.md plus companion content so promotion treats
        // this as a directory draft.
        std::fs::write(a.abs.join("draft.md"), b"# hello\n").unwrap();
        std::fs::write(a.abs.join("pasted.png"), [1, 2, 3]).unwrap();

        let listed = workspace.list_drafts().unwrap();
        assert_eq!(listed.len(), 2);
        // Sorted by name.
        assert_eq!(listed[0].name, "scratch-2");
        assert_eq!(listed[1].name, "untitled-1");

        // Promote untitled-1 into the workspace root.
        workspace
            .promote_draft("untitled-1", "untitled-1.md")
            .unwrap();
        assert!(root.path().join("untitled-1").is_dir());
        assert!(root.path().join("untitled-1").join("draft.md").is_file());
        assert!(root.path().join("untitled-1").join("pasted.png").is_file());
        assert!(!workspace.drafts_dir().join("untitled-1").exists());

        // scratch-2 still listed; untitled-1 gone.
        let after = workspace.list_drafts().unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].name, "scratch-2");
    }

    #[test]
    fn draft_promotion_uses_chosen_file_stem_for_companions() {
        let (_cfg, root, workspace) = fixture();
        std::fs::create_dir(root.path().join("notes")).unwrap();
        let draft = workspace.create_draft_dir("untitled").unwrap();
        std::fs::write(draft.abs.join("draft.md"), "![image](./image.png)\n").unwrap();
        std::fs::write(draft.abs.join("image.png"), [1, 2, 3]).unwrap();

        let report = workspace
            .promote_draft("untitled", "notes/report.md")
            .unwrap();

        assert_eq!(report.target_path, "notes/report");
        assert_eq!(report.primary_path, "notes/report/draft.md");
        assert!(root.path().join("notes/report/draft.md").is_file());
        assert_eq!(
            std::fs::read(root.path().join("notes/report/image.png")).unwrap(),
            [1, 2, 3]
        );
        assert!(!root.path().join("notes/report/.chan-draft-id").exists());
        assert!(!draft.abs.exists());
    }

    #[test]
    fn drawing_with_companion_keeps_its_primary_on_promotion() {
        let (_cfg, root, workspace) = fixture();
        std::fs::create_dir(root.path().join("boards")).unwrap();
        let draft = workspace.create_draft_dir("untitled-1").unwrap();
        std::fs::write(draft.abs.join("untitled-1.excalidraw"), "{}\n").unwrap();
        std::fs::write(draft.abs.join("image.png"), [7, 8]).unwrap();

        let report = workspace
            .promote_draft("untitled-1", "boards/sketch.excalidraw")
            .unwrap();

        assert_eq!(report.target_path, "boards/sketch");
        assert_eq!(report.primary_path, "boards/sketch/untitled-1.excalidraw");
        assert!(root
            .path()
            .join("boards/sketch/untitled-1.excalidraw")
            .is_file());
        assert_eq!(
            std::fs::read(root.path().join("boards/sketch/image.png")).unwrap(),
            [7, 8]
        );
        assert!(!draft.abs.exists());
    }

    #[test]
    fn companion_promotion_refuses_an_occupied_chosen_file() {
        let (_cfg, root, workspace) = fixture();
        std::fs::create_dir(root.path().join("notes")).unwrap();
        std::fs::write(root.path().join("notes/report.md"), "already here\n").unwrap();
        let draft = workspace.create_draft_dir("untitled").unwrap();
        std::fs::write(draft.abs.join("draft.md"), "![image](./image.png)\n").unwrap();
        std::fs::write(draft.abs.join("image.png"), [1, 2, 3]).unwrap();

        let error = workspace
            .promote_draft("untitled", "notes/report.md")
            .unwrap_err();

        assert!(matches!(error, ChanError::PathAlreadyExists(_)));
        assert_eq!(
            std::fs::read_to_string(root.path().join("notes/report.md")).unwrap(),
            "already here\n"
        );
        assert!(draft.abs.join("draft.md").is_file());
        assert!(!root.path().join("notes/report").exists());
    }

    #[cfg(unix)]
    #[test]
    fn draft_promotion_refuses_a_target_through_an_outbound_symlink() {
        use std::os::unix::fs::symlink;

        let (_cfg, root, workspace) = fixture();
        let outside = TempDir::new().unwrap();
        symlink(outside.path(), root.path().join("outside")).unwrap();
        let draft = workspace.create_draft_dir("untitled").unwrap();
        std::fs::write(draft.abs.join("draft.md"), "# keep me\n").unwrap();

        let error = workspace
            .promote_draft("untitled", "outside/escaped.md")
            .unwrap_err();

        assert!(matches!(error, ChanError::SymlinkEscape(_)));
        assert!(!outside.path().join("escaped.md").exists());
        assert!(draft.abs.join("draft.md").is_file());
    }

    #[test]
    fn draft_collision_workspace_is_typed() {
        let (_cfg, _root, workspace) = fixture();
        workspace.create_draft_dir("occupied").unwrap();
        let error = workspace.create_draft_dir("occupied").unwrap_err();
        assert!(
            matches!(error, ChanError::PathAlreadyExists(ref path) if path == "occupied"),
            "unexpected collision: {error:?}"
        );
    }

    #[test]
    fn rename_into_subtree_is_refused_without_mutation() {
        let (_cfg, root, workspace) = fixture();
        workspace.write_text("a/file.md", "# source\n").unwrap();
        let result = workspace.rename("a", "a/x/y");
        let created_parent = root.path().join("a/x").exists();
        assert!(
            matches!(&result, Err(ChanError::DestinationInsideSource(path)) if path == "a/x/y")
                && !created_parent,
            "result={result:?}; destination parent created inside source={created_parent}"
        );
        assert_eq!(workspace.read_text("a/file.md").unwrap(), "# source\n");
    }

    #[test]
    fn rename_snapshot_walks_only_the_source_subtree() {
        let (_cfg, root, workspace) = fixture();
        let limit = 4;
        workspace.write_text("small/a.md", "# a\n").unwrap();
        workspace.write_bytes("small/b.bin", b"b").unwrap();
        for n in 0..=limit {
            workspace
                .write_text(&format!("large/{n}.md"), "large\n")
                .unwrap();
        }
        let small = workspace.rename_with_link_rewrite_with_limit(
            "small",
            "moved",
            &crate::progress::NoProgress,
            limit,
        );
        let oversized = workspace.rename_with_link_rewrite_with_limit(
            "large",
            "oversized",
            &crate::progress::NoProgress,
            limit,
        );
        assert!(
            matches!(oversized, Err(ChanError::ListingTooLarge { limit: 4, .. })),
            "{oversized:?}"
        );
        assert!(!root.path().join("oversized").exists());
        assert_eq!(
            std::fs::read_dir(root.path().join("large"))
                .unwrap()
                .count(),
            limit + 1
        );
        let outcome = small.expect("a large sibling must not consume the source listing budget");
        assert_eq!(
            outcome.renamed,
            [
                ("small/a.md".to_string(), "moved/a.md".to_string()),
                ("small/b.bin".to_string(), "moved/b.bin".to_string()),
            ]
        );
        assert!(!root.path().join("small").exists());
        assert_eq!(workspace.read_text("moved/a.md").unwrap(), "# a\n");
        assert_eq!(workspace.read("moved/b.bin").unwrap(), b"b");
        assert!(!workspace
            .rename_log
            .lock()
            .unwrap()
            .contains_key("large/0.md"));
    }

    #[cfg(unix)]
    #[test]
    fn rename_snapshot_tracks_a_source_with_a_symlink_component() {
        let (_cfg, root, workspace) = fixture();
        workspace
            .write_text("real/source/file.md", "# source\n")
            .unwrap();
        std::os::unix::fs::symlink("real", root.path().join("alias")).unwrap();
        let outcome = workspace
            .rename_with_link_rewrite("alias/source", "moved")
            .unwrap();
        assert_eq!(
            outcome.renamed,
            [(
                "alias/source/file.md".to_string(),
                "moved/file.md".to_string()
            )]
        );
        assert_eq!(workspace.read_text("moved/file.md").unwrap(), "# source\n");
        assert!(!root.path().join("real/source").exists());
    }

    #[cfg(unix)]
    #[test]
    fn rename_snapshot_refuses_alias_before_listing() {
        let (_cfg, root, workspace) = fixture();
        workspace.write_text("a/sub/file.md", "# source\n").unwrap();
        std::os::unix::fs::symlink("a/sub", root.path().join("link")).unwrap();
        let result = workspace.rename_with_link_rewrite_with_limit(
            "a",
            "link/x/y",
            &crate::progress::NoProgress,
            0,
        );
        assert!(
            matches!(result, Err(ChanError::DestinationInsideSource(_))),
            "{result:?}"
        );
        assert!(!root.path().join("a/sub/x").exists());
        assert!(workspace.rename_log.lock().unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn rename_through_symlink_alias_preserves_rename_log() {
        let (_cfg, root, workspace) = fixture();
        workspace.write_text("a/file.md", "# source\n").unwrap();
        workspace.write_text("old.md", "old\n").unwrap();
        workspace
            .rename_with_link_rewrite("old.md", "new.md")
            .unwrap();
        std::os::unix::fs::symlink("a", root.path().join("link")).unwrap();
        let before = workspace.rename_log.lock().unwrap().clone();
        let persisted = std::fs::read(workspace.paths.graph_dir.join("rename_log.json")).unwrap();
        let result = workspace.rename_with_link_rewrite("a", "link/x/y");
        let stray = root.path().join("a/x").exists();
        assert!(
            matches!(&result, Err(ChanError::DestinationInsideSource(_))) && !stray,
            "rename={result:?}; stray source directory={stray}"
        );
        assert_eq!(*workspace.rename_log.lock().unwrap(), before);
        assert_eq!(
            std::fs::read(workspace.paths.graph_dir.join("rename_log.json")).unwrap(),
            persisted
        );
        assert_eq!(workspace.read_text("a/file.md").unwrap(), "# source\n");
    }

    #[test]
    fn rename_with_link_rewrite_into_subtree_preserves_state() {
        let (_cfg, root, workspace) = fixture();
        workspace.write_text("a/file.md", "# source\n").unwrap();
        workspace
            .write_text("ref.md", "[source](a/file.md)\n")
            .unwrap();
        let log_before = workspace.rename_log.lock().unwrap().clone();
        let result = workspace.rename_with_link_rewrite("a", "a/x/y");
        let created_parent = root.path().join("a/x").exists();
        assert!(
            matches!(&result, Err(ChanError::DestinationInsideSource(path)) if path == "a/x/y")
                && !created_parent,
            "result={result:?}; destination parent created inside source={created_parent}"
        );
        assert_eq!(*workspace.rename_log.lock().unwrap(), log_before);
        assert_eq!(
            workspace.read_text("ref.md").unwrap(),
            "[source](a/file.md)\n"
        );
        assert_eq!(workspace.read_text("a/file.md").unwrap(), "# source\n");
    }

    #[test]
    fn rename_same_path_preserves_directory_and_file() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("a/file.md", "# source\n").unwrap();
        workspace.rename("a", "a").unwrap();
        workspace.rename("a/file.md", "a/file.md").unwrap();
        assert_eq!(workspace.read_text("a/file.md").unwrap(), "# source\n");
    }

    #[test]
    fn drafts_reject_traversal_and_existing() {
        // Name validation + collision detection.
        let (_cfg, _root, workspace) = fixture();
        assert!(workspace.create_draft_dir("").is_err());
        assert!(workspace.create_draft_dir("..").is_err());
        assert!(workspace.create_draft_dir("a/b").is_err());

        workspace.create_draft_dir("untitled-1").unwrap();
        assert!(workspace.create_draft_dir("untitled-1").is_err());
    }

    #[test]
    fn graph_mentions_aggregates_unique_handles_by_count() {
        // graph::mentions() enumerates unique
        // `@@<Name>` mention edges, sorted by count desc + label
        // asc (mirrors tags() shape). Consumed by chan-server's
        // /api/mentions for editor mention-completion.
        let (_cfg, root, workspace) = fixture();
        // 3 files: 2 mention @@Bob, 1 mentions @@Alice
        // + @@Bob, so @@Bob count = 3, @@Alice = 1. The
        // higher-count handle sorts LAST alphabetically, so the
        // expected order proves count-desc dominates label-asc.
        workspace
            .write_text("notes/a.md", "Met @@Bob today.\n")
            .unwrap();
        workspace
            .write_text("notes/b.md", "Discussed with @@Bob.\n")
            .unwrap();
        workspace
            .write_text("notes/c.md", "@@Alice and @@Bob synced on the design.\n")
            .unwrap();
        workspace.reindex(None).unwrap();
        assert!(root.path().join("notes/a.md").is_file());

        let graph = workspace.graph().unwrap();
        let mentions = graph.mentions().unwrap();
        // The bare names (no `@@` sigil) come back in count-desc
        // + label-asc order. Bob = 3 > Alice = 1.
        assert_eq!(mentions.len(), 2, "got {mentions:?}");
        assert_eq!(mentions[0].name, "Bob");
        assert_eq!(mentions[0].count, 3);
        assert_eq!(mentions[1].name, "Alice");
        assert_eq!(mentions[1].count, 1);
    }

    #[test]
    fn reindex_excludes_sidecar_drafts_and_indexes_legacy_user_files() {
        let (_cfg, root, workspace) = fixture();
        workspace.create_draft_dir("untitled-1").unwrap();
        std::fs::write(
            workspace.drafts_dir().join("untitled-1").join("draft.md"),
            "# hello\nsidecar-only-marker here\n",
        )
        .unwrap();
        std::fs::create_dir_all(root.path().join(".Drafts/old")).unwrap();
        std::fs::write(
            root.path().join(".Drafts/old/draft.md"),
            "# old user text\nlegacy-user-marker here\n",
        )
        .unwrap();

        workspace.reindex(None).unwrap();

        let opts = crate::workspace::SearchOpts {
            mode: SearchMode::Bm25,
            limit: 10,
            scope: None,
        };
        let hits = workspace.search("sidecar-only-marker", &opts).unwrap();
        assert!(
            hits.hits.is_empty(),
            "boot walk indexed sidecar draft content: {:?}",
            hits.hits
        );
        let hits = workspace.search("legacy-user-marker", &opts).unwrap();
        assert!(hits.hits.iter().any(|h| h.path == ".Drafts/old/draft.md"));

        let graph = workspace.graph().unwrap();
        let files = graph.files().unwrap();
        assert!(!files.iter().any(|p| p.contains("untitled-1/draft.md")));
        assert!(files.iter().any(|p| p == ".Drafts/old/draft.md"));
    }

    #[test]
    fn stat_routes_in_root_drafts_paths_through_root_handle() {
        // Drafts are in-root files, so stat on `.Drafts/...` resolves
        // through the workspace-root handle like any other path.
        let (_cfg, _root, workspace) = fixture();
        workspace.create_draft_dir("untitled-1").unwrap();
        workspace
            .write_text(".Drafts/untitled-1/draft.md", "# hello\n")
            .unwrap();

        // Stat the drafts directory.
        let root_stat = workspace.stat(".Drafts").unwrap();
        assert!(root_stat.is_dir, "drafts root should stat as is_dir");

        let dir_stat = workspace.stat(".Drafts/untitled-1").unwrap();
        assert!(dir_stat.is_dir, "draft directory should stat as is_dir");

        // Stat a file inside the draft directory.
        let file_stat = workspace.stat(".Drafts/untitled-1/draft.md").unwrap();
        assert!(!file_stat.is_dir);
        // "# hello\n" is 8 bytes.
        assert_eq!(file_stat.size, 8);

        // Workspace-root path continues to route through the workspace
        // handle (regression check).
        workspace.write_text("notes/intro.md", "hello\n").unwrap();
        let workspace_stat = workspace.stat("notes/intro.md").unwrap();
        assert!(!workspace_stat.is_dir);
        assert_eq!(workspace_stat.size, 6);
    }

    #[test]
    fn physical_path_resolution_maps_in_root_drafts() {
        let (_cfg, _root, workspace) = fixture();
        workspace.create_draft_dir("untitled-1").unwrap();
        workspace
            .write_text(".Drafts/untitled-1/draft.md", "# hello\n")
            .unwrap();
        workspace.write_text("notes/intro.md", "# intro\n").unwrap();

        let root_canon = workspace.root().canonicalize().unwrap();
        assert_eq!(workspace.resolve_physical_path("").unwrap(), root_canon);
        // Drafts resolve under the root like any other in-tree path.
        assert_eq!(
            workspace.resolve_physical_path(".Drafts").unwrap(),
            root_canon.join(".Drafts")
        );
        assert_eq!(
            workspace
                .resolve_physical_dir(".Drafts/untitled-1")
                .unwrap(),
            root_canon.join(".Drafts").join("untitled-1")
        );
        assert_eq!(
            workspace
                .physical_path_to_virtual(&root_canon.join(".Drafts").join("untitled-1"))
                .unwrap(),
            ".Drafts/untitled-1"
        );
        assert_eq!(
            workspace
                .physical_path_to_virtual(&workspace.root().join("notes"))
                .unwrap(),
            "notes"
        );
    }

    #[test]
    fn list_routes_legacy_dot_drafts_through_root_handle() {
        let (_cfg, root, workspace) = fixture();
        workspace.create_draft_dir("untitled-1").unwrap();
        workspace.create_draft_dir("untitled-2").unwrap();
        std::fs::create_dir_all(root.path().join(".Drafts/untitled-1")).unwrap();
        std::fs::create_dir_all(root.path().join(".Drafts/untitled-2")).unwrap();
        workspace
            .write_text(".Drafts/untitled-1/draft.md", "# hello\n")
            .unwrap();
        std::fs::write(
            root.path().join(".Drafts/untitled-1/pasted.png"),
            b"\x89PNG\r\n",
        )
        .unwrap();

        // List the drafts directory via ".Drafts/".
        let drafts_root_listing = workspace.list(".Drafts/").unwrap();
        let mut names: Vec<String> = drafts_root_listing.iter().map(|e| e.name.clone()).collect();
        names.sort();
        assert_eq!(names, ["untitled-1", "untitled-2"]);

        // Same via bare ".Drafts" (no trailing slash).
        let bare = workspace.list(".Drafts").unwrap();
        assert_eq!(bare.len(), 2);

        // List inside a draft directory.
        let inside = workspace.list(".Drafts/untitled-1").unwrap();
        let mut leaves: Vec<String> = inside.iter().map(|e| e.name.clone()).collect();
        leaves.sort();
        assert_eq!(leaves, ["draft.md", "pasted.png"]);

        // Workspace-root list: backward-compat regression check.
        workspace.write_text("notes/intro.md", "# intro\n").unwrap();
        let workspace_root_listing = workspace.list("notes").unwrap();
        let workspace_leaves: Vec<&str> = workspace_root_listing
            .iter()
            .map(|e| e.name.as_str())
            .collect();
        assert_eq!(workspace_leaves, ["intro.md"]);
        assert!(root.path().join("notes/intro.md").is_file());
    }

    #[test]
    fn list_drafts_empty_when_no_drafts() {
        // Drafts are created lazily: a fresh workspace has no `.Drafts`
        // directory at all, so `list_drafts()` (the draft enumeration
        // API) returns empty and the directory is absent on disk.
        let (_cfg, _root, workspace) = fixture();
        assert!(workspace.list_drafts().unwrap().is_empty());
        assert!(!workspace.drafts_dir().exists());
    }

    #[test]
    fn in_root_draft_path_read_write_roundtrip() {
        // A `.Drafts/<name>/<file>` rel reads/writes through the same
        // path machinery as any in-root file, so the editor's autosave
        // path can target drafts without API branching.
        let (_cfg, _root, workspace) = fixture();
        workspace.create_draft_dir("untitled-1").unwrap();

        let rel = ".Drafts/untitled-1/draft.md";
        workspace
            .write_text(rel, "# hello from a draft\n")
            .expect("write_text should land in the in-root drafts dir");
        let content = workspace
            .read_text(rel)
            .expect("read_text should read back the in-root draft");
        assert_eq!(content, "# hello from a draft\n");
    }

    #[test]
    fn in_root_draft_path_write_text_atomic() {
        // Atomic-write parity: overwriting an existing draft file via
        // write_text replaces atomically, same as any in-root file.
        let (_cfg, _root, workspace) = fixture();
        workspace.create_draft_dir("untitled-1").unwrap();
        let rel = ".Drafts/untitled-1/draft.md";
        workspace.write_text(rel, "v1").unwrap();
        workspace.write_text(rel, "v2").unwrap();
        let content = workspace.read_text(rel).unwrap();
        assert_eq!(content, "v2");
    }

    #[test]
    fn drafts_dir_itself_is_not_a_valid_file_target() {
        // The drafts directory itself is a directory, not a file, so
        // read/write against it fails like any directory path.
        let (_cfg, _root, workspace) = fixture();
        workspace.create_draft_dir("untitled-1").unwrap();
        assert!(workspace.read_text(".Drafts/").is_err());
        assert!(workspace.write_text(".Drafts/", "anything").is_err());
    }

    #[test]
    fn non_draft_paths_land_outside_drafts_dir() {
        // Regression check: paths outside `.Drafts/` continue to route
        // through the workspace-root handle and land under the root,
        // not inside the drafts dir.
        let (_cfg, root, workspace) = fixture();
        workspace.write_text("notes/intro.md", "# intro\n").unwrap();
        assert_eq!(workspace.read_text("notes/intro.md").unwrap(), "# intro\n");
        assert!(root.path().join("notes/intro.md").is_file());
        assert!(!workspace.drafts_dir().join("notes").exists());
    }

    #[test]
    fn screensaver_primitives_round_trip_and_default_correctly() {
        // The 6 Workspace::screensaver_* methods round-trip
        // through IndexConfig + atomic write. Defaults: enabled
        // false, timeout 300, pin_hash None.
        let (_cfg, _root, workspace) = fixture();

        // Defaults.
        assert!(!workspace.screensaver_enabled().unwrap());
        assert_eq!(workspace.screensaver_timeout_secs().unwrap(), 300);
        assert_eq!(
            workspace.screensaver_theme().unwrap(),
            ScreensaverTheme::Plain
        );
        assert!(workspace.screensaver_pin_hash().unwrap().is_none());

        // Flip enabled.
        workspace.set_screensaver_enabled(true).unwrap();
        assert!(workspace.screensaver_enabled().unwrap());

        // Update timeout.
        workspace.set_screensaver_timeout_secs(60).unwrap();
        assert_eq!(workspace.screensaver_timeout_secs().unwrap(), 60);

        // Update theme.
        workspace
            .set_screensaver_theme(ScreensaverTheme::Matrix)
            .unwrap();
        assert_eq!(
            workspace.screensaver_theme().unwrap(),
            ScreensaverTheme::Matrix
        );

        // Set PIN.
        let pin_bytes = vec![0xDE, 0xAD, 0xBE, 0xEF, 0x42];
        workspace
            .set_screensaver_pin_hash(Some(pin_bytes.clone()))
            .unwrap();
        assert_eq!(workspace.screensaver_pin_hash().unwrap(), Some(pin_bytes));

        // Clear PIN (None).
        workspace.set_screensaver_pin_hash(None).unwrap();
        assert!(workspace.screensaver_pin_hash().unwrap().is_none());

        // Idempotent re-set (same value).
        workspace.set_screensaver_enabled(true).unwrap();
        workspace.set_screensaver_timeout_secs(60).unwrap();
        workspace
            .set_screensaver_theme(ScreensaverTheme::Matrix)
            .unwrap();
        workspace.set_screensaver_pin_hash(None).unwrap();
    }

    mod dashboard_concurrency {
        use super::*;

        fn run_concurrent_dashboard_updates(
            first: fn(&mut DashboardConfig),
            second: fn(&mut DashboardConfig),
        ) -> DashboardConfig {
            let (_cfg, _root, workspace) = fixture();
            let (first_loaded_tx, first_loaded_rx) = std::sync::mpsc::sync_channel(1);
            let (release_first_tx, release_first_rx) = std::sync::mpsc::sync_channel(1);
            let first_workspace = Arc::clone(&workspace);
            let first_thread = std::thread::spawn(move || {
                first_workspace
                    .update_dashboard(|config| {
                        first_loaded_tx.send(()).unwrap();
                        release_first_rx.recv().unwrap();
                        first(config);
                        true
                    })
                    .unwrap();
            });
            first_loaded_rx.recv().unwrap();

            let (second_loaded_tx, second_loaded_rx) = std::sync::mpsc::sync_channel(1);
            let second_workspace = Arc::clone(&workspace);
            let second_thread = std::thread::spawn(move || {
                second_workspace
                    .update_dashboard(|config| {
                        second_loaded_tx.send(()).unwrap();
                        second(config);
                        true
                    })
                    .unwrap();
            });

            match second_loaded_rx.recv_timeout(std::time::Duration::from_secs(1)) {
                Ok(()) => {
                    second_thread.join().unwrap();
                    release_first_tx.send(()).unwrap();
                    first_thread.join().unwrap();
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    release_first_tx.send(()).unwrap();
                    first_thread.join().unwrap();
                    second_thread.join().unwrap();
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    panic!("second dashboard update disconnected before mutation")
                }
            }

            workspace.dashboard_snapshot().unwrap()
        }

        #[test]
        fn concurrent_semantic_and_screensaver_updates_both_survive() {
            let config = run_concurrent_dashboard_updates(
                |config| config.semantic_enabled = true,
                |config| config.screensaver_enabled = true,
            );

            assert!(config.semantic_enabled);
            assert!(config.screensaver_enabled);
        }

        #[test]
        fn concurrent_reports_and_pin_updates_both_survive() {
            let config = run_concurrent_dashboard_updates(
                |config| config.reports_enabled = false,
                |config| config.screensaver_pin_hash = Some(vec![1, 2, 3, 4]),
            );

            assert!(!config.reports_enabled);
            assert_eq!(config.screensaver_pin_hash, Some(vec![1, 2, 3, 4]));
        }

        #[test]
        fn concurrent_dashboard_same_field_follows_serial_completion_order() {
            let config = run_concurrent_dashboard_updates(
                |config| config.screensaver_enabled = true,
                |config| config.screensaver_enabled = false,
            );

            assert!(!config.screensaver_enabled);
        }
    }

    #[test]
    fn dashboard_multi_field_screensaver_update_saves_once() {
        let (_cfg, _root, workspace) = fixture();
        dashboard::reset_test_save_probe(&workspace.paths.root);

        let config = workspace
            .update_screensaver(Some(true), Some(60), Some(ScreensaverTheme::Matrix))
            .unwrap();

        assert!(config.screensaver_enabled);
        assert_eq!(config.screensaver_timeout_secs, 60);
        assert_eq!(config.screensaver_theme, ScreensaverTheme::Matrix);
        assert_eq!(dashboard::test_save_calls(&workspace.paths.root), 1);
    }

    #[test]
    fn dashboard_malformed_toml_is_not_overwritten() {
        let (_cfg, _root, workspace) = fixture();
        let path = dashboard::config_path(&workspace.paths.root);
        let malformed = "screensaver_enabled = [\n";
        std::fs::write(&path, malformed).unwrap();

        let error = workspace
            .update_screensaver(Some(true), None, None)
            .unwrap_err();

        assert!(matches!(error, ChanError::ConfigDecode { .. }));
        assert_eq!(std::fs::read_to_string(path).unwrap(), malformed);
    }

    #[test]
    fn dashboard_injected_save_failure_preserves_prior_file() {
        let (_cfg, _root, workspace) = fixture();
        workspace
            .update_screensaver(Some(true), Some(60), None)
            .unwrap();
        let before = workspace.dashboard_snapshot().unwrap();
        dashboard::reset_test_save_probe(&workspace.paths.root);
        dashboard::inject_test_save_failure(&workspace.paths.root);

        let error = workspace
            .update_screensaver(None, Some(120), None)
            .unwrap_err();

        assert!(error
            .to_string()
            .contains("injected dashboard save failure"));
        assert_eq!(workspace.dashboard_snapshot().unwrap(), before);
        assert_eq!(dashboard::test_save_calls(&workspace.paths.root), 1);
    }

    #[test]
    fn semantic_model_setter_rejects_unknown_and_preserves_bm25() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("note.md", "alpha beta\n").unwrap();
        workspace.reindex(None).unwrap();
        let opts = SearchOpts {
            mode: SearchMode::Bm25,
            limit: 10,
            scope: None,
        };
        assert_eq!(workspace.search("alpha", &opts).unwrap().hits.len(), 1);

        let embeddings_dir = workspace.paths.index.join("embeddings");
        std::fs::create_dir_all(&embeddings_dir).unwrap();
        std::fs::write(embeddings_dir.join("stale.bin"), b"stale").unwrap();

        let before = workspace.semantic_model().unwrap();
        let err = workspace.set_semantic_model("not-a-model").unwrap_err();
        assert!(
            err.to_string().contains("unknown embedding model"),
            "unexpected error: {err}",
        );
        assert_eq!(workspace.semantic_model().unwrap(), before);

        workspace
            .set_semantic_model("BAAI/bge-base-en-v1.5")
            .unwrap();
        assert_eq!(workspace.semantic_model().unwrap(), "BAAI/bge-base-en-v1.5");
        assert!(
            !embeddings_dir.join("stale.bin").exists(),
            "switching models must clear stale embeddings",
        );
        assert_eq!(workspace.search("alpha", &opts).unwrap().hits.len(), 1);
    }

    #[test]
    fn reindex_disabled_writes_no_vectors_but_indexes_bm25() {
        // A workspace with semantic search OFF (the default) must never embed
        // on reindex: BM25 is populated and searchable, the vector count stays
        // zero. This is the opt-out guarantee: a cached model on disk is not a
        // reason to index.
        let (_cfg, _root, workspace) = fixture();
        assert!(
            !workspace.semantic_enabled().unwrap(),
            "a new workspace defaults to semantic OFF",
        );
        workspace
            .write_text("note.md", "alpha beta gamma\n")
            .unwrap();
        workspace.reindex(None).unwrap();

        let stats = workspace.index_stats().unwrap();
        assert!(stats.indexed_docs > 0, "BM25 must be populated");
        assert_eq!(
            stats.indexed_vectors, 0,
            "semantic off must produce zero vectors",
        );
        let opts = SearchOpts {
            mode: SearchMode::Bm25,
            limit: 10,
            scope: None,
        };
        assert_eq!(workspace.search("alpha", &opts).unwrap().hits.len(), 1);
    }

    #[test]
    fn per_file_index_disabled_writes_no_vectors() {
        // The incremental per-file path honours the same opt-out: a save while
        // semantic is off writes BM25 only, no vector shard.
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("note.md", "alpha beta\n").unwrap();
        workspace.index_file("note.md").unwrap();
        assert_eq!(
            workspace.index_stats().unwrap().indexed_vectors,
            0,
            "per-file save with semantic off must not embed",
        );
        let opts = SearchOpts {
            mode: SearchMode::Bm25,
            limit: 10,
            scope: None,
        };
        assert_eq!(workspace.search("alpha", &opts).unwrap().hits.len(), 1);
    }

    #[test]
    fn disabling_semantic_bins_the_vector_store() {
        // Toggling semantic OFF is destructive: it wipes the vector store so a
        // later re-enable rebuilds from scratch, while BM25 is preserved.
        // A planted shard exposes the wipe. No embedder loads because the
        // test never indexes while semantic search is on.
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("note.md", "alpha beta\n").unwrap();
        workspace.reindex(None).unwrap();
        workspace.set_semantic_enabled(true).unwrap();
        assert!(workspace.semantic_enabled().unwrap());

        // Stand in for real embeddings: drop a shard file the wipe must remove.
        let embeddings_dir = workspace.paths.index.join("embeddings");
        std::fs::create_dir_all(&embeddings_dir).unwrap();
        std::fs::write(embeddings_dir.join("stale.bin"), b"stale").unwrap();

        workspace.set_semantic_enabled(false).unwrap();
        assert!(!workspace.semantic_enabled().unwrap());
        assert!(
            !embeddings_dir.join("stale.bin").exists(),
            "disabling semantic must bin the vector store",
        );

        // BM25 survives the wipe.
        let opts = SearchOpts {
            mode: SearchMode::Bm25,
            limit: 10,
            scope: None,
        };
        assert_eq!(workspace.search("alpha", &opts).unwrap().hits.len(), 1);

        // Re-enabling flips the flag back (non-destructive; the server's
        // indexer rebuilds the vectors from scratch).
        workspace.set_semantic_enabled(true).unwrap();
        assert!(workspace.semantic_enabled().unwrap());
    }

    #[test]
    fn reports_enabled_defaults_true_round_trips_and_boot_kicks_off_initial_scan() {
        // Workspace::reports_enabled defaults
        // TRUE for a new workspace (reports on by default); boot kicks off the
        // initial scan when the flag is on so the first `Workspace::report()`
        // consumer sees populated data; set_reports_enabled round-trips the
        // flag; disable drops the persisted jsonl.
        let (_cfg, _root, workspace) = fixture();
        assert!(
            workspace.reports_enabled().unwrap(),
            "a new workspace defaults to reports ON"
        );

        // On by default, so boot kicks the initial scan. boot() is idempotent.
        workspace.boot().unwrap();
        workspace.boot().unwrap(); // re-call no-op
                                   // Confirm the report state was initialized (the persisted
                                   // jsonl now exists after boot's initial scan + flush). The
                                   // writer thread flushes async, so give it a small window.
        for _ in 0..50 {
            if workspace.paths().report.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }

        // Disable drops the persisted jsonl + round-trips the flag off.
        workspace.set_reports_enabled(false).unwrap();
        assert!(!workspace.reports_enabled().unwrap());
        assert!(
            !workspace.paths().report.exists(),
            "disable should drop the persisted report.jsonl"
        );

        // Re-enable round-trips back on.
        workspace.set_reports_enabled(true).unwrap();
        assert!(workspace.reports_enabled().unwrap());
    }

    #[test]
    fn excluded_dirs_additions_union_with_the_global_baseline() {
        // Per-workspace blocklist additions union
        // with the global baseline; the effective set drives the reindex walk.
        let (_cfg, _root, workspace) = fixture();
        // Fresh workspace: no additions; effective == the global baseline.
        assert!(workspace.excluded_dirs().unwrap().is_empty());
        let base = workspace.global_excluded_dirs();
        assert_eq!(workspace.effective_excluded_dirs().unwrap(), base);

        // Add a per-workspace dir: persisted, and effective = base + addition.
        workspace
            .set_excluded_dirs(vec!["vendor".to_string()])
            .unwrap();
        assert_eq!(
            workspace.excluded_dirs().unwrap(),
            vec!["vendor".to_string()]
        );
        let eff = workspace.effective_excluded_dirs().unwrap();
        assert!(eff.contains(&"vendor".to_string()), "addition in effective");
        for b in &base {
            assert!(eff.contains(b), "baseline {b} preserved in effective");
        }

        // Round-trips back to empty (clearing the additions).
        workspace.set_excluded_dirs(vec![]).unwrap();
        assert!(workspace.excluded_dirs().unwrap().is_empty());
        assert_eq!(workspace.effective_excluded_dirs().unwrap(), base);
    }

    #[test]
    fn boot_is_noop_when_features_disabled() {
        // boot() with both feature flags off is a
        // pure no-op. No report scan kicked off; no eager
        // initialization that would slow down chan-server startup
        // on a lean workspace. Reports default ON, so
        // explicitly turn it off to exercise the both-off no-op path.
        let (_cfg, _root, workspace) = fixture();
        workspace.set_reports_enabled(false).unwrap();
        assert!(!workspace.semantic_enabled().unwrap());
        assert!(!workspace.reports_enabled().unwrap());
        workspace.boot().unwrap();
        // No-op: report jsonl never created since reports_enabled
        // stayed false.
        assert!(!workspace.paths().report.exists());
    }

    #[test]
    fn next_untitled_draft_name_counts_up_through_gaps() {
        // Smallest-unused-N picker. First call
        // returns bare `untitled`. After `untitled` exists the
        // picker returns `untitled-1`, then `untitled-2`, etc.
        // Gaps in the existing-set ARE filled (smallest unused,
        // not always last+1) -- the caller of create_draft_dir is
        // free to skip-number names by hand.
        let (_cfg, _root, workspace) = fixture();
        assert_eq!(workspace.next_untitled_draft_name().unwrap(), "untitled");
        workspace.create_draft_dir("untitled").unwrap();
        assert_eq!(workspace.next_untitled_draft_name().unwrap(), "untitled-1");
        workspace.create_draft_dir("untitled-1").unwrap();
        workspace.create_draft_dir("untitled-3").unwrap();
        // Gap: untitled-2 free → that's the next pick.
        assert_eq!(workspace.next_untitled_draft_name().unwrap(), "untitled-2");
    }

    #[test]
    fn in_root_draft_path_write_text_if_unchanged() {
        // Optimistic-concurrency parity: in-root draft edits get the
        // same WriteConflict semantics as any other in-root edit.
        let (_cfg, _root, workspace) = fixture();
        workspace.create_draft_dir("untitled-1").unwrap();
        let rel = ".Drafts/untitled-1/draft.md";
        // First write: file doesn't exist; expected_mtime=None
        // succeeds.
        workspace
            .write_text_if_unchanged(rel, None, None, "v1")
            .unwrap();
        let (_, stat) = workspace.read_text_with_stat(rel).unwrap();
        // Stale-mtime write: rejected.
        let err = workspace
            .write_text_if_unchanged(rel, Some(stat.mtime_ns.unwrap_or(0) + 1), None, "v2")
            .unwrap_err();
        assert!(matches!(err, ChanError::WriteConflict { .. }));
        // Current-mtime write: accepted.
        workspace
            .write_text_if_unchanged(rel, stat.mtime_ns, None, "v2")
            .unwrap();
        assert_eq!(workspace.read_text(rel).unwrap(), "v2");
    }

    #[test]
    fn drafts_promote_rejects_when_target_exists() {
        // promote_draft refuses to clobber an existing workspace-root
        // file/directory. The draft remains in place for the caller to
        // retry under a different target.
        let (_cfg, root, workspace) = fixture();
        workspace.create_draft_dir("untitled-1").unwrap();
        workspace
            .write_text(".Drafts/untitled-1/draft.md", "# draft\n")
            .unwrap();
        workspace
            .write_bytes(".Drafts/untitled-1/pasted.png", &[1, 2, 3])
            .unwrap();
        workspace.write_text("untitled-1/sentinel.md", "x").unwrap();
        workspace
            .write_text("untitled-1/draft.md", "existing")
            .unwrap();
        assert!(workspace.promote_draft("untitled-1", "untitled-1").is_err());
        // Draft still exists; nothing in the workspace's untitled-1
        // dir was disturbed.
        assert!(workspace.drafts_dir().join("untitled-1").is_dir());
        assert!(root.path().join("untitled-1").join("sentinel.md").is_file());
    }

    #[cfg(unix)]
    #[test]
    fn remove_rejects_unix_socket() {
        use std::os::unix::net::UnixListener;
        let (_cfg, root, workspace) = fixture();
        let _l = UnixListener::bind(root.path().join("s")).unwrap();
        let err = workspace.remove("s").unwrap_err();
        assert!(matches!(err, ChanError::SpecialFile { .. }));
        // Socket survives the rejected remove.
        assert!(root.path().join("s").symlink_metadata().is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn stat_uses_lstat_for_symlinks() {
        use std::os::unix::fs::symlink;
        let (_cfg, root, workspace) = fixture();
        std::fs::create_dir(root.path().join("d")).unwrap();
        symlink("d", root.path().join("link_to_dir")).unwrap();
        // lstat reports the symlink itself, which is a symlink (not
        // a directory). is_dir is false because symlink_metadata
        // does not follow.
        let st = workspace.stat("link_to_dir").unwrap();
        assert!(!st.is_dir);
    }

    #[test]
    fn link_targets_finds_file_after_index() {
        let (_cfg, _root, workspace) = fixture();
        workspace
            .write_text("recipes/carbonara.md", "# Carbonara\n\n## Ingredients\n")
            .unwrap();
        workspace.index_file("recipes/carbonara.md").unwrap();
        let hits = workspace.link_targets("carb", 10).unwrap();
        assert!(hits
            .iter()
            .any(|h| h.path == "recipes/carbonara.md"
                && h.kind == crate::graph::LinkTargetKind::File));
        // Heading is also searchable by the same surface.
        let hits = workspace.link_targets("ingred", 10).unwrap();
        assert!(hits
            .iter()
            .any(|h| h.kind == crate::graph::LinkTargetKind::Heading
                && h.heading.as_deref() == Some("Ingredients")));
    }

    #[test]
    fn graph_handle_is_stable_after_metadata_open() {
        let (_cfg, _root, workspace) = fixture();
        // Calling graph() twice returns the same handle; this is
        // the contract the editor relies on for incremental
        // updates from the watcher.
        let _g1 = workspace.graph().unwrap();
        let _g2 = workspace.graph().unwrap();
    }

    #[test]
    fn session_blob_round_trip() {
        let (_cfg, _root, workspace) = fixture();
        workspace.put_session("win-1", b"layout-v1").unwrap();
        assert_eq!(
            workspace.get_session("win-1").unwrap().unwrap(),
            b"layout-v1"
        );
        workspace.put_session("win-1", b"layout-v2").unwrap();
        workspace.put_session("win-2", b"other").unwrap();
        let mut keys = workspace.list_sessions().unwrap();
        keys.sort();
        assert_eq!(keys, vec!["win-1", "win-2"]);
        workspace.delete_session("win-1").unwrap();
        assert!(workspace.get_session("win-1").unwrap().is_none());
        // Idempotent.
        workspace.delete_session("win-1").unwrap();
    }

    #[test]
    fn workspace_open_preserves_opaque_session_bytes() {
        let (cfg, root, workspace) = fixture();
        workspace.put_session("host-session", b"null").unwrap();
        drop(workspace);

        let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
        let reopened = library.open_workspace(root.path()).unwrap();
        assert_eq!(
            reopened.get_session("host-session").unwrap().as_deref(),
            Some(&b"null"[..]),
        );
    }

    #[test]
    fn blob_key_validation_blocks_traversal() {
        let (_cfg, _root, workspace) = fixture();
        let err = workspace.put_session("../escape", b"x").unwrap_err();
        assert!(matches!(err, ChanError::InvalidKey(_)));
    }

    // ---- resolve_link ----

    fn link_fixture() -> (TempDir, TempDir, Arc<Workspace>) {
        let (cfg, root, workspace) = fixture();
        std::fs::create_dir_all(root.path().join("recipes")).unwrap();
        std::fs::write(root.path().join("recipes").join("pasta.md"), "# Pasta\n").unwrap();
        std::fs::write(root.path().join("intro.md"), "# Intro\n").unwrap();
        std::fs::write(root.path().join("note.txt"), "plain\n").unwrap();
        std::fs::write(root.path().join("README"), "no ext\n").unwrap();
        (cfg, root, workspace)
    }

    #[test]
    fn resolve_link_md_extension() {
        let (_cfg, _root, workspace) = link_fixture();
        let r = workspace.resolve_link("recipes/pasta").unwrap();
        assert_eq!(r.path, "recipes/pasta.md");
        assert_eq!(r.anchor, None);
        assert!(!r.is_dir);
    }

    #[test]
    fn resolve_link_directory_resolves_to_folder_with_is_dir() {
        let (_cfg, _root, workspace) = link_fixture();
        // `recipes` is a directory, not a file: no `.md`/`.txt`/exact
        // file candidate matches, so it resolves to the folder itself.
        let r = workspace.resolve_link("recipes").unwrap();
        assert_eq!(r.path, "recipes");
        assert!(r.is_dir);
    }

    #[test]
    fn resolve_link_file_is_not_dir() {
        let (_cfg, _root, workspace) = link_fixture();
        assert!(!workspace.resolve_link("intro").unwrap().is_dir);
    }

    #[test]
    fn resolve_link_with_anchor() {
        let (_cfg, _root, workspace) = link_fixture();
        let r = workspace.resolve_link("recipes/pasta#ingredients").unwrap();
        assert_eq!(r.path, "recipes/pasta.md");
        assert_eq!(r.anchor.as_deref(), Some("ingredients"));
    }

    #[test]
    fn resolve_link_txt_fallback() {
        let (_cfg, _root, workspace) = link_fixture();
        let r = workspace.resolve_link("note").unwrap();
        assert_eq!(r.path, "note.txt");
    }

    #[test]
    fn resolve_link_exact_match_no_extension() {
        let (_cfg, _root, workspace) = link_fixture();
        let r = workspace.resolve_link("README").unwrap();
        assert_eq!(r.path, "README");
    }

    #[test]
    fn resolve_link_prefers_md_over_txt() {
        let (_cfg, root, workspace) = link_fixture();
        // both intro.md AND intro.txt exist -> .md wins
        std::fs::write(root.path().join("intro.txt"), "plain\n").unwrap();
        let r = workspace.resolve_link("intro").unwrap();
        assert_eq!(r.path, "intro.md");
    }

    // ---- .txt is searchable but not a graph document ----

    /// Only Markdown (.md) is a graph document; .txt stays editable +
    /// BM25-searchable but is never a graph node. A full reindex must
    /// stage the .md node and skip the .txt, while BM25 still indexes the
    /// .txt content so a shared token finds both files.
    #[test]
    fn reindex_txt_searchable_but_not_a_graph_document() {
        let (_cfg, root, workspace) = fixture();
        std::fs::write(root.path().join("note.md"), "# Note\n\nzebraword\n").unwrap();
        std::fs::write(root.path().join("plain.txt"), "zebraword in plain text\n").unwrap();
        workspace.reindex(None).unwrap();

        let graph_files = workspace.graph().unwrap().files().unwrap();
        assert!(
            graph_files.iter().any(|p| p == "note.md"),
            "markdown must be a graph document: {graph_files:?}"
        );
        assert!(
            !graph_files.iter().any(|p| p == "plain.txt"),
            ".txt must not be a graph document: {graph_files:?}"
        );

        let opts = crate::workspace::SearchOpts {
            mode: crate::SearchMode::Bm25,
            limit: 100,
            scope: None,
        };
        let hits: Vec<String> = workspace
            .search("zebraword", &opts)
            .unwrap()
            .hits
            .into_iter()
            .map(|h| h.path)
            .collect();
        assert!(
            hits.iter().any(|p| p == "plain.txt"),
            ".txt must stay BM25-searchable: {hits:?}"
        );
        assert!(
            hits.iter().any(|p| p == "note.md"),
            ".md must stay BM25-searchable: {hits:?}"
        );
    }

    /// The incremental per-file path keeps the same split: `index_file`
    /// on a .md creates a graph node, on a .txt it does not (but BM25
    /// still indexes it).
    #[test]
    fn index_file_txt_skips_graph_node() {
        let (_cfg, _root, workspace) = fixture();
        workspace
            .write_text("a.md", "# A\n\nmarkertoken\n")
            .unwrap();
        workspace
            .write_text("b.txt", "markertoken in plain text\n")
            .unwrap();
        workspace.index_file("a.md").unwrap();
        workspace.index_file("b.txt").unwrap();

        let graph_files = workspace.graph().unwrap().files().unwrap();
        assert!(
            graph_files.iter().any(|p| p == "a.md"),
            "markdown must be a graph node: {graph_files:?}"
        );
        assert!(
            !graph_files.iter().any(|p| p == "b.txt"),
            ".txt must not be a graph node: {graph_files:?}"
        );
    }

    #[test]
    fn resolve_link_nonexistent_returns_none() {
        let (_cfg, _root, workspace) = link_fixture();
        assert!(workspace.resolve_link("does/not/exist").is_none());
    }

    #[test]
    fn resolve_link_empty_target_returns_none() {
        let (_cfg, _root, workspace) = link_fixture();
        assert!(workspace.resolve_link("").is_none());
    }

    #[test]
    fn resolve_link_trailing_hash_drops_anchor() {
        let (_cfg, _root, workspace) = link_fixture();
        // `target#` (empty anchor) resolves the path with anchor None.
        let r = workspace.resolve_link("recipes/pasta#").unwrap();
        assert_eq!(r.path, "recipes/pasta.md");
        assert_eq!(r.anchor, None);
    }

    #[test]
    fn resolve_link_path_escape_rejected() {
        let (_cfg, _root, workspace) = link_fixture();
        // resolve_link goes through Workspace::exists which rejects
        // path traversal. Should return None, not panic.
        assert!(workspace.resolve_link("../etc/passwd").is_none());
    }

    /// The graph row drives the kind. An unindexed file still
    /// resolves (we found it on disk) but the kind defaults to
    /// `File` so the editor can render a generic doc pill while the
    /// indexer catches up.
    #[test]
    fn resolve_link_kind_defaults_to_file_when_unindexed() {
        let (_cfg, _root, workspace) = link_fixture();
        let r = workspace.resolve_link("recipes/pasta").unwrap();
        assert_eq!(r.kind, crate::graph::NodeKind::File);
    }

    /// After indexing a contact-frontmatter file, resolve_link's kind
    /// matches what the picker put in the graph. This is the path
    /// that drives the editor's kind-aware pill rendering.
    #[test]
    fn resolve_link_returns_contact_kind_for_contact_node() {
        let (_cfg, root, workspace) = link_fixture();
        std::fs::create_dir_all(root.path().join("Contacts")).unwrap();
        let contact = "---\nchan:\n  kind: contact\n---\n\n# Alice Anderson\n\n- **Email**: alice@example.com\n";
        std::fs::write(root.path().join("Contacts").join("Alice.md"), contact).unwrap();
        workspace.index_file("Contacts/Alice.md").unwrap();
        let r = workspace.resolve_link("Contacts/Alice").unwrap();
        assert_eq!(r.path, "Contacts/Alice.md");
        assert_eq!(r.kind, crate::graph::NodeKind::Contact);
    }

    /// Plain markdown files index as `NodeKind::File`; round-trip
    /// resolve_link to confirm the kind reflects the indexed value
    /// (not a constant default).
    #[test]
    fn resolve_link_returns_file_kind_for_plain_note() {
        let (_cfg, _root, workspace) = link_fixture();
        workspace.index_file("recipes/pasta.md").unwrap();
        let r = workspace.resolve_link("recipes/pasta").unwrap();
        assert_eq!(r.kind, crate::graph::NodeKind::File);
    }

    #[test]
    fn resolve_link_path_with_md_extension_unchanged() {
        let (_cfg, _root, workspace) = link_fixture();
        // If the user already wrote `[[recipes/pasta.md]]`, our
        // first probe is `recipes/pasta.md.md` which doesn't
        // exist; second is `.txt`; third is the exact path which
        // does. Resolves to the original verbatim.
        let r = workspace.resolve_link("recipes/pasta.md").unwrap();
        assert_eq!(r.path, "recipes/pasta.md");
    }

    #[test]
    fn non_markdown_text_has_no_tag_or_mention_edges() {
        let (_, _, _, edges, _, _) = parse_for_graph("notes.txt", "#tag @@name");
        assert!(edges.is_empty());
    }

    // ---- build_edges (link normalization) ----

    fn md_link(target: &str) -> markdown::Link {
        markdown::Link {
            target: target.to_string(),
            label: None,
            wiki: false,
        }
    }

    fn wiki_link(target: &str) -> markdown::Link {
        markdown::Link {
            target: target.to_string(),
            label: None,
            wiki: true,
        }
    }

    fn dsts(edges: &[crate::graph::Edge]) -> Vec<&str> {
        edges.iter().map(|e| e.dst.as_str()).collect()
    }

    #[test]
    fn build_edges_normalizes_workspace_rooted_markdown_link() {
        // `[link](/images/foo.png)` from notes/post.md should land
        // at dst=images/foo.png, not /images/foo.png.
        let edges = build_edges("notes/post.md", &[md_link("/images/foo.png")], &[]);
        assert_eq!(dsts(&edges), vec!["images/foo.png"]);
    }

    #[test]
    fn build_edges_normalizes_parent_relative_markdown_link() {
        // `[link](../images/foo.png)` from notes/post.md collapses
        // lexically to images/foo.png.
        let edges = build_edges("notes/post.md", &[md_link("../images/foo.png")], &[]);
        assert_eq!(dsts(&edges), vec!["images/foo.png"]);
    }

    #[test]
    fn build_edges_skips_external_markdown_link() {
        let edges = build_edges("notes/post.md", &[md_link("https://example.com/x")], &[]);
        assert!(edges.is_empty());
    }

    #[test]
    fn build_edges_skips_fragment_only_link() {
        let edges = build_edges("notes/post.md", &[md_link("#section")], &[]);
        assert!(edges.is_empty());
    }

    #[test]
    fn build_edges_skips_workspace_escape() {
        // `../../x.md` from a depth-1 file pops past the workspace root.
        let edges = build_edges("notes/post.md", &[md_link("../../x.md")], &[]);
        assert!(edges.is_empty());
    }

    #[test]
    fn build_edges_preserves_anchor_column() {
        let edges = build_edges("notes/post.md", &[md_link("/a.md#sec")], &[]);
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].dst, "a.md");
        assert_eq!(edges[0].anchor.as_deref(), Some("sec"));
    }

    #[test]
    fn build_edges_drops_anchor_for_non_markdown_target() {
        // `![alt](img.png#width=300)` is the Obsidian image-sizing
        // syntax; the `#...` suffix is a render hint, not a heading
        // anchor. The graph edge must point at `img.png` with an
        // empty anchor so the inspector's backlinks query and the
        // anchor column itself stay semantically clean.
        let edges = build_edges("notes/post.md", &[md_link("img.png#width=300")], &[]);
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].dst, "notes/img.png");
        assert!(edges[0].anchor.is_none(), "got: {:?}", edges[0].anchor);
    }

    #[test]
    fn build_edges_wiki_default_workspace_rooted() {
        // Plain `[[Contacts/Jane Doe]]` from any source dir resolves
        // to the workspace root. Matches the picker's existing insertion
        // form and keeps the smoke-test invariant.
        let edges = build_edges("notes/post.md", &[wiki_link("Contacts/Jane Doe")], &[]);
        assert_eq!(dsts(&edges), vec!["Contacts/Jane Doe"]);
    }

    #[test]
    fn build_edges_wiki_explicit_absolute() {
        let edges = build_edges("notes/post.md", &[wiki_link("/Contacts/Jane Doe")], &[]);
        assert_eq!(dsts(&edges), vec!["Contacts/Jane Doe"]);
    }

    #[test]
    fn build_edges_wiki_relative_walks_up() {
        // `[[../foo]]` from notes/post.md walks up to workspace root.
        let edges = build_edges("notes/post.md", &[wiki_link("../foo")], &[]);
        assert_eq!(dsts(&edges), vec!["foo"]);
    }

    #[test]
    fn build_edges_wiki_dot_relative_resolves_to_source_dir() {
        let edges = build_edges("notes/post.md", &[wiki_link("./sibling")], &[]);
        assert_eq!(dsts(&edges), vec!["notes/sibling"]);
    }

    // ---- rename_with_link_rewrite ---------------------------------------

    /// Set up two files and reindex so the graph knows about the
    /// `src -> dst` link. Returns the fixture handles plus the path
    /// strings so tests can rename and assert.
    fn rename_fixture(
        src_rel: &str,
        src_body: &str,
        dst_rel: &str,
        dst_body: &str,
    ) -> (TempDir, TempDir, Arc<Workspace>) {
        let (cfg, root, workspace) = fixture();
        // Create parent directories as needed (write_text only creates
        // the immediate parent at the cap-std layer).
        for p in [src_rel, dst_rel] {
            if let Some(slash) = p.rfind('/') {
                std::fs::create_dir_all(root.path().join(&p[..slash])).unwrap();
            }
        }
        workspace.write_text(dst_rel, dst_body).unwrap();
        workspace.write_text(src_rel, src_body).unwrap();
        // Build the graph so `backlinks` returns the right edge.
        workspace.reindex(None).unwrap();
        (cfg, root, workspace)
    }

    #[test]
    fn rename_with_link_rewrite_updates_inbound_markdown_link() {
        let (_cfg, _root, workspace) = rename_fixture(
            "src.md",
            "see [target](./old.md) for context\n",
            "old.md",
            "# Old\n",
        );
        let outcome = workspace
            .rename_with_link_rewrite("old.md", "new.md")
            .unwrap();
        assert_eq!(outcome.renamed, vec![("old.md".into(), "new.md".into())]);
        assert_eq!(outcome.rewritten, vec!["src.md".to_string()]);
        assert!(outcome.conflicts.is_empty());
        assert_eq!(
            workspace.read_text("src.md").unwrap(),
            "see [target](./new.md) for context\n",
        );
    }

    #[test]
    fn rename_with_link_rewrite_preserves_anchor() {
        let (_cfg, _root, workspace) = rename_fixture(
            "src.md",
            "see [target](./old.md#section-2) for context\n",
            "old.md",
            "# Old\n\n## Section 2\n",
        );
        workspace
            .rename_with_link_rewrite("old.md", "new.md")
            .unwrap();
        assert_eq!(
            workspace.read_text("src.md").unwrap(),
            "see [target](./new.md#section-2) for context\n",
        );
    }

    #[test]
    fn rename_with_link_rewrite_demotes_workspace_rooted_markdown_to_relative() {
        // Workspace-rooted markdown links (`/foo.md`) read as filesystem-
        // rooted in any renderer that isn't chan's own (browsers,
        // GitHub, Obsidian on export). We use every rewrite pass as
        // an opportunity to migrate them to the relative form so the
        // markdown round-trips outside chan.
        let (_cfg, _root, workspace) = rename_fixture(
            "notes/src.md",
            "see [target](/old.md) for context\n",
            "old.md",
            "# Old\n",
        );
        workspace
            .rename_with_link_rewrite("old.md", "deep/new.md")
            .unwrap();
        assert_eq!(
            workspace.read_text("notes/src.md").unwrap(),
            "see [target](../deep/new.md) for context\n",
        );
    }

    #[test]
    fn rename_with_link_rewrite_demotes_workspace_rooted_when_source_moves() {
        // Demotion also kicks in when the source file itself moves
        // and the target hadn't: the link is now relative-eligible
        // because the source's directory changed even if the target
        // didn't.
        let (_cfg, root, workspace) = fixture();
        std::fs::create_dir_all(root.path().join("notes")).unwrap();
        workspace.write_text("home.md", "# Home\n").unwrap();
        workspace
            .write_text("notes/src.md", "see [home](/home.md) tail\n")
            .unwrap();
        workspace.reindex(None).unwrap();
        workspace
            .rename_with_link_rewrite("notes/src.md", "archive/src.md")
            .unwrap();
        assert_eq!(
            workspace.read_text("archive/src.md").unwrap(),
            "see [home](../home.md) tail\n",
        );
    }

    #[test]
    fn rename_with_link_rewrite_handles_wiki_link() {
        // Wiki rewrites emit an explicit `./` or `../` prefix because
        // the bare `[[name]]` form means workspace-rooted by chan
        // convention; relativization needs the prefix to disambiguate.
        let (_cfg, _root, workspace) =
            rename_fixture("src.md", "see [[old]] for context\n", "old.md", "# Old\n");
        workspace
            .rename_with_link_rewrite("old.md", "archive/old.md")
            .unwrap();
        assert_eq!(
            workspace.read_text("src.md").unwrap(),
            "see [[./archive/old]] for context\n",
        );
    }

    #[test]
    fn rename_with_link_rewrite_handles_image_ref() {
        let (_cfg, _root, workspace) = fixture();
        std::fs::create_dir_all(_root.path().join("images")).unwrap();
        std::fs::write(
            _root.path().join("images").join("cat.png"),
            b"\x89PNG\r\n\x1a\n",
        )
        .unwrap();
        workspace
            .write_text("src.md", "![cat](images/cat.png) ok\n")
            .unwrap();
        workspace.reindex(None).unwrap();
        workspace
            .rename_with_link_rewrite("images/cat.png", "img/cat.png")
            .unwrap();
        assert_eq!(
            workspace.read_text("src.md").unwrap(),
            "![cat](img/cat.png) ok\n",
        );
    }

    #[test]
    fn rename_with_link_rewrite_directory_rewrites_all_inbound() {
        let (_cfg, root, workspace) = fixture();
        std::fs::create_dir_all(root.path().join("A")).unwrap();
        workspace.write_text("A/x.md", "# X\n").unwrap();
        workspace.write_text("A/y.md", "# Y\n").unwrap();
        workspace
            .write_text("src.md", "links: [x](A/x.md) and [y](A/y.md) end\n")
            .unwrap();
        workspace.reindex(None).unwrap();
        workspace.rename_with_link_rewrite("A", "B").unwrap();
        assert_eq!(
            workspace.read_text("src.md").unwrap(),
            "links: [x](B/x.md) and [y](B/y.md) end\n",
        );
    }

    #[test]
    fn rename_with_link_rewrite_does_not_touch_external_links() {
        let (_cfg, _root, workspace) = rename_fixture(
            "src.md",
            "ext [a](https://example.com/old.md) and [b](./old.md)\n",
            "old.md",
            "# Old\n",
        );
        workspace
            .rename_with_link_rewrite("old.md", "new.md")
            .unwrap();
        assert_eq!(
            workspace.read_text("src.md").unwrap(),
            "ext [a](https://example.com/old.md) and [b](./new.md)\n",
        );
    }

    #[test]
    fn rename_with_link_rewrite_self_referential_relative_link() {
        // src lives inside the moved subtree; a relative link inside src
        // pointing at a sibling that ALSO moves with the rename should
        // stay valid (./sib.md still resolves correctly post-rename),
        // so no rewrite is required.
        let (_cfg, root, workspace) = fixture();
        std::fs::create_dir_all(root.path().join("A")).unwrap();
        workspace
            .write_text("A/x.md", "see [sib](./sib.md)\n")
            .unwrap();
        workspace.write_text("A/sib.md", "# Sib\n").unwrap();
        workspace.reindex(None).unwrap();
        workspace.rename_with_link_rewrite("A", "B").unwrap();
        assert_eq!(
            workspace.read_text("B/x.md").unwrap(),
            "see [sib](./sib.md)\n",
        );
    }

    #[test]
    fn rename_with_link_rewrite_self_to_external_target() {
        // src moves but a link inside it points at a file OUTSIDE the
        // moved subtree. The relative reference must be re-relativized.
        let (_cfg, root, workspace) = fixture();
        std::fs::create_dir_all(root.path().join("A")).unwrap();
        std::fs::create_dir_all(root.path().join("shared")).unwrap();
        workspace
            .write_text("A/x.md", "see [s](../shared/note.md)\n")
            .unwrap();
        workspace
            .write_text("shared/note.md", "# Shared\n")
            .unwrap();
        workspace.reindex(None).unwrap();
        workspace.rename_with_link_rewrite("A", "deep/B").unwrap();
        // Source is now at deep/B/x.md. Relative to that, the target
        // is at ../../shared/note.md.
        assert_eq!(
            workspace.read_text("deep/B/x.md").unwrap(),
            "see [s](../../shared/note.md)\n",
        );
    }

    #[test]
    fn rename_with_link_rewrite_wiki_workspace_rooted_from_subdir() {
        // A wiki link `[[friends/alice]]` from a source file that lives in
        // `friends/` must resolve to the workspace-rooted `friends/alice`, not
        // to `friends/friends/alice` as plain `normalize_href` would do for a
        // bare relative path. build_edges applies this rule on the index side;
        // the rewrite callback mirrors it. After resolution, emit the new path
        // as an up-relative wiki target.
        let (_cfg, root, workspace) = fixture();
        std::fs::create_dir_all(root.path().join("friends")).unwrap();
        workspace
            .write_text("friends/alice.md", "# Alice\n")
            .unwrap();
        workspace
            .write_text("friends/bob.md", "see [[friends/alice]] end\n")
            .unwrap();
        workspace.reindex(None).unwrap();
        workspace
            .rename_with_link_rewrite("friends/alice.md", "archive/alice.md")
            .unwrap();
        assert_eq!(
            workspace.read_text("friends/bob.md").unwrap(),
            "see [[../archive/alice]] end\n",
        );
    }

    #[test]
    fn rename_with_link_rewrite_wiki_workspace_rooted_in_moved_source() {
        // When the source moves, its outgoing wiki links re-anchor
        // against the new source dir: `[[index]]` from a file moved
        // to `friends/` becomes `[[../index]]` so it still points at
        // the same file outside chan's renderer too.
        let (_cfg, root, workspace) = fixture();
        std::fs::create_dir_all(root.path().join("friends")).unwrap();
        workspace.write_text("index.md", "# Index\n").unwrap();
        workspace
            .write_text("alice.md", "ref [[index]] tail\n")
            .unwrap();
        workspace.reindex(None).unwrap();
        workspace
            .rename_with_link_rewrite("alice.md", "friends/alice.md")
            .unwrap();
        assert_eq!(
            workspace.read_text("friends/alice.md").unwrap(),
            "ref [[../index]] tail\n",
        );
    }

    #[test]
    fn rename_with_link_rewrite_chain_of_renames_on_same_file() {
        // Rename the same file twice between reindexes. The second
        // rename must still find the inbound backlink even though the
        // graph's src column was indexed against the original path.
        let (_cfg, _root, workspace) =
            rename_fixture("src.md", "see [a](./a.md) end\n", "a.md", "# A\n");
        workspace.rename_with_link_rewrite("a.md", "b.md").unwrap();
        // After the first rename, src.md points at ./b.md.
        assert_eq!(
            workspace.read_text("src.md").unwrap(),
            "see [a](./b.md) end\n",
        );
        // Now rename b.md to c.md WITHOUT reindexing. The graph still
        // records the inbound edge against the original "a.md" path,
        // so the second rename must use the cumulative log to find
        // src.md as a backlink source via the original name.
        workspace.rename_with_link_rewrite("b.md", "c.md").unwrap();
        assert_eq!(
            workspace.read_text("src.md").unwrap(),
            "see [a](./c.md) end\n",
        );
    }

    #[test]
    fn rename_with_link_rewrite_source_moved_in_prior_rename() {
        // The original failing scenario: source file moves first
        // (friends/alice.md -> archive/alice-2.md), then a target the
        // source references moves (notes/beta.md -> archive/beta.md).
        // The graph's backlinks query for the moved target returns the
        // source's ORIGINAL path; without the log we'd read at that
        // stale path, fail, and skip the rewrite. With the log we
        // translate to the source's current path and update the link.
        let (_cfg, root, workspace) = fixture();
        std::fs::create_dir_all(root.path().join("notes")).unwrap();
        std::fs::create_dir_all(root.path().join("friends")).unwrap();
        workspace.write_text("notes/beta.md", "# Beta\n").unwrap();
        workspace
            .write_text("friends/alice.md", "ref [beta](../notes/beta.md)\n")
            .unwrap();
        workspace.reindex(None).unwrap();
        // Move 1: source moves.
        workspace
            .rename_with_link_rewrite("friends/alice.md", "archive/alice-2.md")
            .unwrap();
        // Move 2: target moves. alice-2.md's `../notes/beta.md` must be
        // rewritten, which needs the graph to know alice's post-move src
        // path.
        workspace
            .rename_with_link_rewrite("notes/beta.md", "archive/beta.md")
            .unwrap();
        // Original href was `../notes/beta.md` (up-relative, no `./`),
        // so the rewritten bare-relative form is `beta.md`; the
        // dot-explicit prefix is only added when the original used it.
        assert_eq!(
            workspace.read_text("archive/alice-2.md").unwrap(),
            "ref [beta](beta.md)\n",
        );
    }

    #[test]
    fn rename_with_link_rewrite_log_cleared_by_reindex() {
        // After a reindex the graph is fresh and the cumulative log
        // becomes a liability (it could redirect a path the user has
        // re-created with new content). Reindex must clear it.
        let (_cfg, _root, workspace) =
            rename_fixture("src.md", "see [a](./a.md) end\n", "a.md", "# A\n");
        workspace.rename_with_link_rewrite("a.md", "b.md").unwrap();
        // Reindex now sees the fresh tree.
        workspace.reindex(None).unwrap();
        // Recreate a fresh file at the original name `a.md`. Without
        // the clear, the log would translate "a.md" to "b.md" and a
        // future rename of the FRESH a.md would behave wrongly.
        workspace.write_text("a.md", "# fresh A\n").unwrap();
        workspace
            .write_text("src2.md", "see [a](./a.md) end\n")
            .unwrap();
        workspace.reindex(None).unwrap();
        // Renaming the fresh a.md to z.md should rewrite src2.md
        // without confusion from the prior log entry.
        workspace.rename_with_link_rewrite("a.md", "z.md").unwrap();
        assert_eq!(
            workspace.read_text("src2.md").unwrap(),
            "see [a](./z.md) end\n",
        );
    }

    #[test]
    fn rename_with_link_rewrite_returns_empty_outcome_for_no_backlinks() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("old.md", "# Old\n").unwrap();
        workspace.reindex(None).unwrap();
        let outcome = workspace
            .rename_with_link_rewrite("old.md", "new.md")
            .unwrap();
        assert_eq!(outcome.renamed, vec![("old.md".into(), "new.md".into())]);
        assert!(outcome.rewritten.is_empty());
        assert!(outcome.conflicts.is_empty());
    }

    // ---- FB capabilities: copy + collision resolution -------------------

    #[test]
    fn copy_duplicates_a_file_and_leaves_the_source() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("notes/a.md", "hello").unwrap();
        let out = workspace.copy("notes/a.md", "notes/b.md").unwrap();
        assert_eq!(out.created, vec!["notes/b.md".to_string()]);
        // Source untouched, destination a faithful duplicate.
        assert_eq!(workspace.read_text("notes/a.md").unwrap(), "hello");
        assert_eq!(workspace.read_text("notes/b.md").unwrap(), "hello");
    }

    #[test]
    fn copy_duplicates_a_directory_subtree_skipping_control_dirs() {
        let (_cfg, root, workspace) = fixture();
        workspace.write_text("proj/a.md", "a").unwrap();
        workspace.write_text("proj/sub/b.md", "b").unwrap();
        // A .git control dir inside the source must NOT be duplicated.
        // Seed it directly on disk (write_text refuses control-dir
        // paths, which is exactly the gate we are NOT testing here).
        let git_dir = root.path().join("proj/.git");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(git_dir.join("HEAD"), "ref: x").unwrap();
        let out = workspace.copy("proj", "proj-copy").unwrap();
        assert_eq!(
            out.created,
            vec![
                "proj-copy/a.md".to_string(),
                "proj-copy/sub/b.md".to_string()
            ],
        );
        assert_eq!(workspace.read_text("proj-copy/a.md").unwrap(), "a");
        assert_eq!(workspace.read_text("proj-copy/sub/b.md").unwrap(), "b");
        // The control dir was skipped: its file does not exist in the copy.
        assert!(!workspace.exists("proj-copy/.git/HEAD"));
        // Source subtree is intact.
        assert_eq!(workspace.read_text("proj/a.md").unwrap(), "a");
    }

    #[test]
    fn a_destination_inside_the_source_is_refused_on_the_workspace_lane() {
        let (_cfg, root, workspace) = fixture();
        workspace.write_text("proj/f.md", "f").unwrap();
        workspace.write_text("proj/sub/g.md", "g").unwrap();

        // The File Browser's own paste-into-itself: copy `proj`, enter it,
        // paste. `fs_transfer_batch_sync` reaches `Workspace::copy` with
        // exactly this pair and no containment check of its own. Without
        // the guard the destination is created first, then read back as one
        // of the source's entries, and the walk never ends.
        let dest = workspace.resolve_free_name("proj/sub", "proj").unwrap();
        assert_eq!(dest, "proj/sub/proj");
        assert!(matches!(
            workspace.copy("proj", &dest),
            Err(ChanError::DestinationInsideSource(path)) if path == "proj/sub/proj"
        ));
        assert!(matches!(
            workspace.copy("proj", "proj/deep/deeper"),
            Err(ChanError::DestinationInsideSource(_))
        ));

        // Refused before anything is written: no partial destination, not
        // even the destination's own parent.
        assert!(!workspace.exists("proj/sub/proj"));
        assert!(!workspace.exists("proj/deep"));
        assert!(!root.path().join("proj/sub/proj").exists());
        let mut kids: Vec<String> = std::fs::read_dir(root.path().join("proj"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        kids.sort();
        assert_eq!(kids, vec!["f.md".to_string(), "sub".to_string()]);

        // Copying onto itself is not this rule's case: it terminates on its
        // own and the already-exists refusal names it more accurately.
        assert!(matches!(
            workspace.copy("proj", "proj"),
            Err(ChanError::PathAlreadyExists(_))
        ));

        // A sibling whose name merely shares the source's prefix is not a
        // descendant, and still copies.
        workspace.copy("proj", "projector").unwrap();
        assert_eq!(workspace.read_text("projector/f.md").unwrap(), "f");
        assert_eq!(workspace.read_text("projector/sub/g.md").unwrap(), "g");
    }

    #[test]
    fn copy_refuses_an_existing_destination() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("a.md", "x").unwrap();
        workspace.write_text("b.md", "y").unwrap();
        let err = workspace.copy("a.md", "b.md").unwrap_err();
        assert!(
            matches!(err, ChanError::PathAlreadyExists(ref path) if path == "b.md"),
            "an existing destination is a conflict: {err:?}"
        );
        // b.md was not clobbered.
        assert_eq!(workspace.read_text("b.md").unwrap(), "y");
    }

    #[test]
    fn copy_refuses_above_binary_budget_without_partial_destination() {
        let cap = 4096;
        let (_cfg, root, workspace) = fixture_with_transfer_cap(cap);
        std::fs::File::create(root.path().join("huge.bin"))
            .unwrap()
            .set_len(cap + 1)
            .unwrap();

        let error = workspace.copy("huge.bin", "copy.bin").unwrap_err();

        assert!(matches!(
            error,
            ChanError::WriteTooLarge {
                kind: "bytes",
                size,
                limit,
            } if size == cap + 1 && limit == cap
        ));
        assert!(!workspace.exists("copy.bin"));
        // Read the directory itself: listings hide the writer's temporaries.
        assert_eq!(
            std::fs::read_dir(root.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<Vec<_>>(),
            vec![std::ffi::OsString::from("huge.bin")],
            "a rejected copy must remove its same-directory temp"
        );
    }

    #[test]
    fn resolve_free_name_suffixes_on_collision_before_extension() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("notes/a.md", "x").unwrap();
        // No collision: returns the bare path.
        assert_eq!(
            workspace.resolve_free_name("notes", "new.md").unwrap(),
            "notes/new.md"
        );
        // First collision -> " copy" before the extension.
        assert_eq!(
            workspace.resolve_free_name("notes", "a.md").unwrap(),
            "notes/a copy.md"
        );
        // Second collision -> " copy 2".
        workspace.write_text("notes/a copy.md", "x").unwrap();
        assert_eq!(
            workspace.resolve_free_name("notes", "a.md").unwrap(),
            "notes/a copy 2.md"
        );
    }

    #[test]
    fn resolve_free_name_at_workspace_root_has_no_prefix() {
        let (_cfg, _root, workspace) = fixture();
        assert_eq!(workspace.resolve_free_name("", "top.md").unwrap(), "top.md");
    }

    #[test]
    fn split_name_ext_handles_dotfiles_and_no_extension() {
        assert_eq!(split_name_ext("foo.md"), ("foo".into(), ".md".into()));
        assert_eq!(
            split_name_ext("archive.tar.gz"),
            ("archive.tar".into(), ".gz".into())
        );
        // Dotfile: the leading dot is a prefix, not an extension.
        assert_eq!(
            split_name_ext(".gitignore"),
            (".gitignore".into(), String::new())
        );
        // No dot: whole name is the stem.
        assert_eq!(split_name_ext("README"), ("README".into(), String::new()));
        // Trailing dot stays part of the stem.
        assert_eq!(split_name_ext("weird."), ("weird.".into(), String::new()));
    }

    /// Records every generation announced to it, standing in for the server's
    /// indexer coordinator.
    #[derive(Default)]
    struct RecordingDriver {
        woken: std::sync::Mutex<Vec<WorkspaceGeneration>>,
        closed: AtomicBool,
    }

    impl RecordingDriver {
        fn woken(&self) -> Vec<WorkspaceGeneration> {
            self.woken.lock().unwrap().clone()
        }
    }

    impl RecoveryDriver for RecordingDriver {
        fn wake(&self, generation: WorkspaceGeneration) {
            self.woken.lock().unwrap().push(generation);
        }

        fn is_closed(&self) -> bool {
            self.closed.load(Ordering::Relaxed)
        }
    }

    #[test]
    fn a_parked_pass_is_announced_to_the_driver() {
        // The defect: `request_policy_recovery` parked a pass and notified
        // nothing, so a `.gitignore` write left a generation that no worker
        // was ever told to claim.
        let (_cfg, _root, workspace) = fixture();
        let driver = Arc::new(RecordingDriver::default());
        workspace.set_recovery_driver(driver.clone());

        let policy = workspace.request_policy_recovery(RecoveryAction::Reconcile);
        assert_eq!(
            driver.woken(),
            vec![policy],
            "a policy-parked pass must reach the driver"
        );

        let lossy = workspace.request_recovery(RecoveryAction::FullRebuild);
        assert_eq!(
            driver.woken(),
            vec![policy, lossy],
            "a coalesced request must still announce the generation it landed on"
        );
    }

    #[test]
    fn installing_a_driver_announces_a_pass_parked_before_it() {
        // Covers the boot window: a pass can be parked between `open` and the
        // server installing its coordinator, and the wake-up for it would
        // otherwise have been sent to nobody and lost.
        let (_cfg, _root, workspace) = fixture();
        let generation = workspace.request_policy_recovery(RecoveryAction::Reconcile);

        let driver = Arc::new(RecordingDriver::default());
        workspace.set_recovery_driver(driver.clone());

        assert_eq!(driver.woken(), vec![generation]);
    }

    #[test]
    fn a_requeued_pass_is_announced_to_the_driver() {
        // The startup worker's bail path requeues the failed pass and then
        // returns for good. The requeue is the last thing it does, so unless
        // it announces, the pass is left pending with the only thread that
        // was executing it gone.
        let (_cfg, _root, workspace) = fixture();
        let driver = Arc::new(RecordingDriver::default());
        workspace.set_recovery_driver(driver.clone());

        let generation = workspace.request_policy_recovery(RecoveryAction::Reconcile);
        let pass = workspace.begin_recovery().expect("pass is claimable");
        assert!(workspace.recovery_status().pending.is_none());

        let status = workspace
            .finish_recovery(pass, RecoveryOutcome::Retry)
            .unwrap();

        assert_eq!(status.pending, Some(pass), "a retry requeues the pass");
        assert_eq!(
            driver.woken(),
            vec![generation, generation],
            "the requeue must be announced as well as the original request"
        );
    }

    #[test]
    fn a_completed_pass_is_not_announced() {
        // Waking on completion would hand the driver a generation with nothing
        // to do, and for the server's coordinator that is a spurious loop.
        let (_cfg, _root, workspace) = fixture();
        let driver = Arc::new(RecordingDriver::default());
        workspace.set_recovery_driver(driver.clone());

        let generation = workspace.request_policy_recovery(RecoveryAction::Reconcile);
        let pass = workspace.begin_recovery().unwrap();
        workspace
            .finish_recovery(pass, RecoveryOutcome::Complete)
            .unwrap();

        assert_eq!(driver.woken(), vec![generation]);
    }

    #[test]
    fn a_pending_pass_is_unowned_only_when_nothing_can_claim_it() {
        let (_cfg, _root, workspace) = fixture();
        // The startup worker for this fixture has no plan work, so a ready
        // workspace has no claimant -- and nothing to claim either.
        assert!(!workspace.recovery_is_unowned(), "nothing is pending");

        workspace.request_policy_recovery(RecoveryAction::Reconcile);
        assert!(
            workspace.recovery_is_unowned(),
            "pending, nothing active, no driver: this pass converges nowhere"
        );

        let pass = workspace.begin_recovery().unwrap();
        assert!(
            !workspace.recovery_is_unowned(),
            "an active pass is held by whoever began it"
        );

        workspace
            .finish_recovery(pass, RecoveryOutcome::Retry)
            .unwrap();
        assert!(workspace.recovery_is_unowned(), "requeued with no driver");

        workspace.set_recovery_driver(Arc::new(RecordingDriver::default()));
        assert!(
            !workspace.recovery_is_unowned(),
            "a driver is exactly what makes the pass claimable"
        );
    }

    #[test]
    fn parent_lists_name_answers_by_the_stored_spelling() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("Note.md", "# Note\n").unwrap();
        workspace.write_text("sub/Deep.md", "# Deep\n").unwrap();

        assert!(workspace.parent_lists_name("Note.md"));
        assert!(workspace.parent_lists_name("sub/Deep.md"));
        assert!(
            workspace.parent_lists_name("sub"),
            "a directory is listed by its parent"
        );
        assert!(!workspace.parent_lists_name("missing.md"));
        assert!(
            !workspace.parent_lists_name("gone/Deep.md"),
            "a path under a directory the root does not list is not listed"
        );
        assert!(
            !workspace.parent_lists_name("note.md"),
            "a spelling that differs only in case is not the listed name"
        );
        assert!(!workspace.parent_lists_name("sub/deep.md"));
    }

    #[test]
    fn listed_names_reads_each_parent_once() {
        let (_cfg, root, workspace) = fixture();
        workspace.write_text("a/one.md", "# One\n").unwrap();
        let mut listed = ListedNames::new(workspace.fs.dir());

        assert_eq!(listed.lists("a/one.md"), Some(true));
        std::fs::write(root.path().join("a/two.md"), "# Two\n").unwrap();

        assert_eq!(
            listed.lists("a/two.md"),
            Some(false),
            "the parent was listed once, before two.md existed"
        );
        assert_eq!(
            listed.lists("a/one.md/x"),
            None,
            "a listed entry that cannot be read as a directory leaves the answer unknown"
        );
    }

    /// A case-only rename made with no events, as while nothing was
    /// watching, is what a cold open's reconcile meets. On a case-insensitive
    /// volume the old spelling still resolves, so only the directory listing
    /// says it is gone.
    #[test]
    fn reconcile_forgets_a_spelling_its_directory_no_longer_lists() {
        let Some(base) =
            casefold_test_dir("reconcile_forgets_a_spelling_its_directory_no_longer_lists")
        else {
            return;
        };
        let cfg = TempDir::new().unwrap();
        let root = TempDir::new_in(&base).unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        workspace.write_text("Note.md", "# Note\nbody\n").unwrap();
        workspace.reindex(None).unwrap();
        rename_case_only(root.path(), "Note.md", "note.md");

        let report = workspace.reconcile().unwrap();

        assert_eq!(
            workspace.graph().unwrap().files().unwrap(),
            vec!["note.md"],
            "reconcile must keep only the spelling the directory lists: {report:?}"
        );
        assert_eq!(workspace.indexed_paths().unwrap(), vec!["note.md"]);
        assert_eq!(report.forgotten, vec!["Note.md"]);
    }

    /// Every component of a stored path is a spelling the directory above it
    /// has to list, not only the file name.
    #[test]
    fn listed_names_checks_every_component() {
        let (_cfg, _root, workspace) = fixture();
        workspace.write_text("a/b.md", "# B\n").unwrap();
        let mut listed = ListedNames::new(workspace.fs.dir());

        assert_eq!(
            listed.lists("A/b.md"),
            Some(false),
            "the root lists `a`, not `A`, so `A/b.md` is not listed rather than unknown"
        );
        assert_eq!(listed.lists("a/b.md"), Some(true));
        assert!(workspace.parent_lists_name("a/b.md"));
        assert!(!workspace.parent_lists_name("A/b.md"));
    }

    /// The directory form of the cold-open case-only rename: `Docs` becomes
    /// `docs` with no events. A lookup of `Docs/a.md` still succeeds, and the
    /// directory it resolves to lists `a.md`, so only the root's listing says
    /// the stored `Docs` is gone.
    #[test]
    fn reconcile_forgets_rows_under_a_directory_spelling_no_longer_listed() {
        let Some(base) =
            casefold_test_dir("reconcile_forgets_rows_under_a_directory_spelling_no_longer_listed")
        else {
            return;
        };
        let cfg = TempDir::new().unwrap();
        let root = TempDir::new_in(&base).unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        workspace.write_text("Docs/a.md", "# A\nbody\n").unwrap();
        workspace.reindex(None).unwrap();
        rename_case_only(root.path(), "Docs", "docs");

        let report = workspace.reconcile().unwrap();

        assert_eq!(
            workspace.graph().unwrap().files().unwrap(),
            vec!["docs/a.md"],
            "reconcile must keep only rows under the directory spelling the root lists: {report:?}"
        );
        assert_eq!(workspace.indexed_paths().unwrap(), vec!["docs/a.md"]);
        assert_eq!(report.forgotten, vec!["Docs/a.md"]);
    }

    #[test]
    fn a_closed_driver_leaves_a_pending_pass_unowned() {
        let (_cfg, _root, workspace) = fixture();
        let driver = Arc::new(RecordingDriver::default());
        workspace.set_recovery_driver(driver.clone());
        workspace.request_policy_recovery(RecoveryAction::Reconcile);
        assert!(!workspace.recovery_is_unowned(), "an open driver claims it");

        driver.closed.store(true, Ordering::Relaxed);

        assert!(
            workspace.recovery_is_unowned(),
            "a driver that can no longer claim a pass counts as none"
        );
    }

    #[test]
    fn clearing_a_driver_removes_only_that_driver() {
        let (_cfg, _root, workspace) = fixture();
        let earlier: Arc<dyn RecoveryDriver> = Arc::new(RecordingDriver::default());
        let later = Arc::new(RecordingDriver::default());
        workspace.set_recovery_driver(earlier.clone());
        workspace.set_recovery_driver(later.clone());

        workspace.clear_recovery_driver(&earlier);
        let generation = workspace.request_policy_recovery(RecoveryAction::Reconcile);

        assert_eq!(
            later.woken(),
            vec![generation],
            "clearing a replaced driver must leave its successor installed"
        );
        assert!(!workspace.recovery_is_unowned());

        let later: Arc<dyn RecoveryDriver> = later;
        workspace.clear_recovery_driver(&later);
        assert!(
            workspace.recovery_is_unowned(),
            "clearing the installed driver uninstalls it"
        );
    }

    #[cfg(target_os = "linux")]
    static REPORT_PACING: std::sync::Mutex<Option<(std::path::PathBuf, Option<u32>)>> =
        std::sync::Mutex::new(None);

    #[cfg(target_os = "linux")]
    pub(super) fn record_report_pacing(workspace: &Workspace, steps: u32) {
        let mut observation = REPORT_PACING.lock().unwrap();
        if let Some((root, observed)) = observation.as_mut() {
            if root == workspace.root() {
                *observed = Some(steps);
            }
        }
    }

    // Descriptor limits belong to a process. The child changes only its own
    // limit, and observes the real pacing call's returned step count.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_report_cancel_skips_descriptor_pressure_pacing() {
        const CHILD: &str = "CHAN_TEST_REPORT_CANCEL_PACING_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let caller = std::thread::current()
                .name()
                .expect("libtest caller name")
                .to_owned();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "workspace::tests::a_report_cancel_skips_descriptor_pressure_pacing",
                    "--nocapture",
                    "--test-threads=2",
                    "--color=never",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "descriptor-pressure child failed:\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                stdout.contains("test result: ok. 1 passed;"),
                "descriptor-pressure child did not run one test:\n{stdout}"
            );
            let passed = format!("test {caller} ... ok");
            assert!(
                stdout.lines().any(|line| line == passed),
                "descriptor-pressure child did not run its caller: {caller}\n{stdout}"
            );
            return;
        }

        let (_cfg, _root, workspace) = fixture();
        workspace.stop_open_recovery();
        workspace.write_text("a.rs", "fn a() {}\n").unwrap();
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: limit is a writable rlimit and remains live for the call.
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) },
            0
        );
        let original = limit;
        // Keep enough room for the cancelled scan to open its root while
        // leaving less than the pacing reserve, including the SQLite pool.
        limit.rlim_cur = 256.min(limit.rlim_max);
        // SAFETY: this child owns its descriptor limit; the hard limit stays.
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
        let mut fillers = Vec::new();
        loop {
            let snapshot = crate::fd_budget::snapshot().unwrap();
            if snapshot.limit.saturating_sub(snapshot.open) <= 16 {
                break;
            }
            fillers.push(std::fs::File::open("/dev/null").unwrap());
        }
        *REPORT_PACING.lock().unwrap() = Some((workspace.root().to_path_buf(), None));
        let cancel = AtomicBool::new(true);
        let result = workspace.report_cancelable(Some(&cancel));
        let steps = REPORT_PACING.lock().unwrap().take().unwrap().1;
        let control_steps = crate::fd_budget::pace_reindex_worker(None);
        drop(fillers);
        // SAFETY: original is the child process's unchanged hard limit and
        // saved soft limit. Restore before asserting or dropping the fixture.
        assert_eq!(
            unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &original) },
            0
        );
        assert!(
            control_steps > 0,
            "the child did not establish descriptor pressure"
        );
        assert_eq!(
            steps,
            Some(0),
            "a cancelled report waited for descriptor headroom"
        );
        assert!(matches!(result, Err(ChanError::Cancelled)), "{result:?}");
        assert!(workspace.report.get().is_none());
    }

    static CANCEL_AFTER_REPORT_OPEN: std::sync::Mutex<Vec<std::path::PathBuf>> =
        std::sync::Mutex::new(Vec::new());

    pub(super) fn cancel_after_report_open(workspace: &Workspace, cancel: Option<&AtomicBool>) {
        let armed = {
            let mut roots = CANCEL_AFTER_REPORT_OPEN.lock().unwrap();
            roots
                .iter()
                .position(|root| root == workspace.root())
                .map(|index| roots.swap_remove(index))
        };
        if armed.is_some() {
            workspace.refresh_repository_scope().unwrap();
            cancel.unwrap().store(true, Ordering::Relaxed);
        }
    }

    #[test]
    fn a_report_cancel_reaches_the_refresh_after_initialization() {
        let (_cfg, _root, workspace) = fixture();
        workspace.stop_open_recovery();
        workspace.write_text("a.rs", "fn a() {}\n").unwrap();
        let scanned = workspace.scope_policy().generation().get();
        CANCEL_AFTER_REPORT_OPEN
            .lock()
            .unwrap()
            .push(workspace.root().to_path_buf());
        let cancel = AtomicBool::new(false);
        let result = workspace.report_cancelable(Some(&cancel));
        assert!(
            matches!(result, Err(ChanError::Cancelled)),
            "the refresh after report initialization ignored cancellation: {result:?}"
        );
        assert!(cancel.load(Ordering::Relaxed));
        assert_eq!(
            workspace.report.get().unwrap().policy_generation(),
            Some(scanned)
        );
        assert_ne!(workspace.scope_policy().generation().get(), scanned);
        assert_eq!(workspace.report().unwrap().files.len(), 1);
        assert_eq!(
            workspace.report.get().unwrap().policy_generation(),
            Some(workspace.scope_policy().generation().get())
        );
    }

    #[test]
    fn a_search_cancel_reaches_its_report_rescan() {
        use crate::workspace_search::{WorkspaceSearchDomain, WorkspaceSearchRequest};

        let (_cfg, _root, workspace) = fixture();
        workspace.stop_open_recovery();
        workspace.write_text("a.rs", "fn a() {}\n").unwrap();
        assert_eq!(workspace.report().unwrap().files.len(), 1);
        let scanned = workspace.report.get().unwrap().policy_generation();
        workspace.refresh_repository_scope().unwrap();
        workspace.reconcile().unwrap();
        assert!(workspace.readiness().is_ready());
        assert_eq!(workspace.report.get().unwrap().policy_generation(), scanned);
        crate::workspace_search::CANCEL_BEFORE_REPORT
            .lock()
            .unwrap()
            .push(workspace.root().to_path_buf());
        let cancel = AtomicBool::new(false);
        // An absent match produces no seed that could mask an ignored flag.
        let result = workspace.workspace_search_cancelable(
            &WorkspaceSearchRequest {
                query: Some("absent-token".into()),
                domains: vec![WorkspaceSearchDomain::File],
                ..WorkspaceSearchRequest::default()
            },
            Some(&cancel),
        );
        assert!(
            matches!(result, Err(ChanError::Cancelled)),
            "the search's report rescan ignored cancellation: {result:?}"
        );
        assert!(cancel.load(Ordering::Relaxed));
        assert_eq!(workspace.report.get().unwrap().policy_generation(), scanned);
    }

    // Both scans the report runs on a caller's behalf stop on its flag: the
    // cold one and the rescan after a scope change. Neither leaves a
    // replacement behind, so the next call scans again.
    #[test]
    fn a_cancelled_report_scan_keeps_the_cached_report() {
        let (_cfg, _dir, workspace) = fixture();
        workspace.stop_open_recovery();
        workspace.write_text("a.rs", "fn a() {}\n").unwrap();
        let cancel = AtomicBool::new(true);
        let cold = workspace.report_cancelable(Some(&cancel));
        assert!(
            matches!(cold, Err(ChanError::Cancelled)),
            "a cancelled cold scan returned {:?}",
            cold.as_ref().map(|report| report.files.len())
        );
        assert!(
            workspace.report.get().is_none(),
            "a cancelled cold scan cached a report"
        );
        assert_eq!(workspace.report().unwrap().files.len(), 1);
        let scanned = workspace.report.get().unwrap().policy_generation();
        workspace.refresh_repository_scope().unwrap();
        let rescan = workspace.report_for_prefix_cancelable("", Some(&cancel));
        assert!(
            matches!(rescan, Err(ChanError::Cancelled)),
            "a cancelled rescan returned {:?}",
            rescan.as_ref().map(|report| report.files.len())
        );
        assert_eq!(
            workspace.report.get().unwrap().policy_generation(),
            scanned,
            "a cancelled rescan replaced the cached report"
        );
        assert_eq!(workspace.report().unwrap().files.len(), 1);
        assert_ne!(workspace.report.get().unwrap().policy_generation(), scanned);
    }
}
