//! Live document sessions: the server-side authority for collaborative
//! editing over `@codemirror/collab`'s update-log model.
//!
//! One `DocSession` per attached workspace-relative path. Clients push
//! `{version, updates}` batches; the authority accepts a batch only at
//! the matching version (a stale push is answered `push-stale` and the
//! client rebases), applies it all-or-nothing through the pure UTF-16
//! applier in [`changes`], appends to a bounded update log, and fans
//! the committed updates to every attachment, including the sender
//! (the own-clientID echo is the sender's confirmation). The authority
//! never transforms.
//!
//! A version counts the updates of one `DocSession` object and says
//! nothing of another's. A path gets a new object, numbered from the disk
//! or from a recovery record, whenever its session is built again, so every
//! object mints an opaque `epoch` and puts it on each versioned frame and
//! HTTP view. A client that names the epoch it holds is answered
//! incrementally only by the object that issued its version, and its push
//! or write is refused by any other. See [`DocSession::epoch`].
//!
//! Fan-out uses one unbounded mpsc outbox per attachment, and every
//! server->client frame is enqueued while the session state lock is
//! held: doc updates are keystroke-scale and must never drop or
//! reorder (a lost update permanently desyncs a client), so each
//! socket sees a strict per-session FIFO consistent with version
//! order. The wire shapes come from `crate::routes::doc`, the single
//! source for the doc ws contract.
//!
//! While a session is live the server is the single writer to disk:
//! the flusher debounces dirty sessions to atomic CAS writes, and the
//! reconciler adopts clean external writes as synthetic `$disk`
//! updates and retains dirty divergence for three-way resolution.
//! Because a
//! filesystem's mtime and read-after-write cannot be trusted to
//! identify our own flush echoes (network FUSE mounts re-stamp mtime
//! and serve stale/empty reads), the reconciler also checks disk
//! content against the session's [`DiskEchoRing`] and defers
//! suspicious fold-ins until a second observation corroborates them.
//!
//! State locks are std mutexes with short critical sections, never
//! held across await; lock order is registry map, then session state.
//! Each session additionally has an async `io_lock` serializing its
//! flush and reconcile disk IO end to end (token capture through
//! commit), acquired before any state lock and held across those
//! awaits; without it a reconcile can classify the disk between a
//! flush's write and its token commit and mistake the flush's own
//! echo for an external edit. A flush's write of the file hands the lock's
//! guard to the blocking job that writes, which takes in the write (token,
//! baseline, echo) before it lets go, so a caller dropped mid-write cannot
//! split the write from what the session knows of it. A move of a session's
//! file holds the lock from its last write of the session through its
//! rename, the session marked removed meanwhile ([`Leaving`]).
//!
//! Every write and removal of a session's recovery record runs under the
//! session's async `record_lock`, which also covers the capture that decides
//! it: the record is written for a dirty or conflicted state and removed for
//! a clean or removed one, as the state reads under that lock. The order is
//! `io_lock`, then `record_lock`, then the state lock; the flusher tick's
//! record write takes `record_lock` alone. Records therefore land in the
//! order their states were captured, and a removal decided for a clean state
//! can never delete the record of a newer, dirty one.
//!
//! A path's session is built under that path's lock ([`PathLocks`]), held
//! from before the disk read through the insert, which a classic write on the
//! disk path takes around its last check and rename. When a workspace opens,
//! [`DocRegistry::load_recoveries`] turns the records a previous process left
//! into detached sessions before the workspace serves a request, so no path
//! whose text the file lacks is ever treated as free.

pub mod changes;
#[cfg(test)]
pub(crate) mod held_cell;
pub(crate) mod recovery;

use crate::collab_sessions::CloseEnd;
use chan_library::StopKind;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chan_workspace::{
    semantic_write_budget, ChanError, FileStat, WatchEvent, WatchKind, Workspace, WorkspacePath,
    TEXT_WRITE_LIMIT,
};
use rand::RngCore;
use tokio::sync::{broadcast, mpsc, watch, Notify};

#[cfg(test)]
use crate::collab_sessions::MergeOutcome;
use crate::collab_sessions::{
    keep_notices, look_at_disk, unreadable_disk_hash, ClosedSessions, DurableBaseline, FreezeHold,
    Freezes, HttpReadView, HttpWriteView, KeptNotice, RecoveryNotice, SessionConflict,
    SessionState, REMOVED_DISK_MARKER, UNREADABLE_DISK_MARKER,
};
pub(crate) use crate::collab_sessions::{ChosenOver, HttpReplaceOutcome, Resolution};
use crate::collab_sessions::{FlushWrite, IoGuard};
use crate::disk_echo::{content_hash, DiskEchoRing};
use crate::doc_sessions::recovery::{
    GoneFiles, RecoveryAuthority, RecoveryBaseline, RecoveryConflict, RecoveryKind, RecoveryRecord,
    RecoveryState,
};
use crate::path_locks::PathLocks;
use crate::routes::doc::{PeerCursor, ServerFrame};
use crate::self_writes::{
    check_write_preconditions_based, LiveAuthority, PathLook, SelfWrites, WritePreconditionError,
    WritePreconditions,
};
use crate::state::WorkspaceCellLock;
use changes::{
    changeset_cost, Applied, ApplyError, ChangeSetJson, ChangedLines, DiffBudget, UpdateJson,
};

/// Update-log ring caps. Attached clients never need the log (their
/// outboxes are lossless); it serves only `pull` requests and
/// `?version=` reconnects, so a bounded ring with snapshot fallback
/// below the base is enough.
const DOC_LOG_MAX_UPDATES: usize = 512;
const DOC_LOG_MAX_BYTES: usize = 256 * 1024;

/// How many times a disk fold or a reload diffs off the state lock before
/// it diffs under it. An attempt is thrown away when an update lands while
/// it diffs, so a session that keeps changing still takes the disk's text.
const OFF_LOCK_ATTEMPTS: usize = 3;

/// Line hunks and the one span over the same changed lines insert the same
/// new lines, so the hunks cost more of the log only where the lines kept
/// between them are shorter than the sections the hunks spend around them.
/// Past this multiple of the one span's cost the one span is logged.
const HUNKS_COST_FACTOR: usize = 2;

/// Runs between a replacement's diff off the state lock and the commit that
/// takes the lock again.
#[cfg(test)]
type OffLockProbe = Box<dyn FnMut(&DocSession) + Send>;

/// Runs inside `synthetic_changes` each time it diffs for the client id it
/// was set for, wherever that call is made.
#[cfg(test)]
type DiffHook = Box<dyn FnMut() + Send>;

/// The diff hooks set, by client id. Tests run in parallel, so each names a
/// client id of its own.
#[cfg(test)]
static DIFF_HOOKS: Mutex<Vec<(String, DiffHook)>> = Mutex::new(Vec::new());

#[cfg(test)]
fn run_diff_hook(client_id: &str) {
    let mut hooks = DIFF_HOOKS.lock().unwrap_or_else(|error| error.into_inner());
    if let Some((_, hook)) = hooks.iter_mut().find(|(id, _)| id == client_id) {
        hook();
    }
}

/// Debounce between a session turning dirty and its disk flush; parity
/// with the SPA's classic autosave debounce.
const DOC_FLUSH_DEBOUNCE: Duration = Duration::from_millis(800);

/// How long a fully detached session survives before the reaper drops
/// it. A browser reload reattaches well within the grace window and
/// takes the cheap incremental-catch-up path instead of a snapshot.
const DOC_DETACH_GRACE: Duration = Duration::from_secs(30);

/// A divergent disk observation that cannot be verified as our own
/// echo must hold this long, unchanged, before it folds into the
/// session. One flusher tick past this re-observes and settles it, so
/// an honest external edit lands within ~two ticks of this; a transient
/// (an in-flight-upload artifact, a non-atomic replace gap) changes or
/// resolves within it and never destroys live state.
const CORROBORATE_AFTER: Duration = Duration::from_millis(300);

/// Flusher wake cadence; the debounce is measured against
/// `dirty_since`, the tick only bounds how late a flush can start.
const FLUSH_TICK: Duration = Duration::from_millis(200);

/// Reserved synthetic-participant prefix. Client pushes carrying it
/// are rejected so a peer can never impersonate the disk or HTTP
/// reconcilers.
const RESERVED_CLIENT_PREFIX: char = '$';
const DISK_CLIENT: &str = "$disk";
static NEXT_CONFLICT_ID: AtomicU64 = AtomicU64::new(1);

/// All live doc sessions, keyed by workspace-relative POSIX path.
pub struct DocRegistry {
    sessions: Mutex<HashMap<String, Arc<DocSession>>>,
    /// Wakes the flusher out of its tick sleep (detach and forced
    /// flushes want sub-tick latency).
    flush_wake: Notify,
    next_attach_id: AtomicU64,
    /// Held by a removal, a reset, an import and every close for its span:
    /// while any holds, every push is refused, and so is every classic
    /// write a session would take.
    freezes: Arc<Freezes>,
    /// The tenant's per-path locks, shared with the drawing registry and
    /// the disk path of the files route.
    path_locks: Arc<PathLocks>,
    /// What the open-time loads of recovery records recovered as a
    /// conflict or a draft, for the person to be told.
    notices: Mutex<Vec<KeptNotice>>,
    #[cfg(test)]
    build_gate: Mutex<Option<RecordGate>>,
    #[cfg(test)]
    read_gate: Mutex<Option<RecordGate>>,
}

/// One live document: the authority text plus everything needed to
/// serve attaches, pushes, and the disk integration.
pub struct DocSession {
    /// Workspace-relative POSIX path; the registry key.
    pub path: String,
    /// The id of this session object: 128 bits from the operating system's
    /// generator, minted when the object is built and printed as hex.
    ///
    /// `DocState::version` counts this object's updates, so the number
    /// means something only beside this id. It is fixed for the object's
    /// life, through every logged update, disk merge and log eviction: each
    /// path that changes the authority text logs an update, so one object
    /// is one continuous history. It is never a counter and never written
    /// to the recovery record or anywhere else: an object rebuilt from a
    /// record can be behind what its predecessor issued under the same
    /// numbers, and a fresh id is what tells a client so. Clients compare
    /// it for equality and read nothing else from it.
    epoch: String,
    state: Mutex<DocState>,
    /// Mirror of `state.attaches.len()` maintained on attach/detach,
    /// readable without the state lock.
    attach_count: AtomicUsize,
    /// Unix millis stamped when the last attachment dropped; 0 while
    /// attached. The reaper ages fully detached sessions from here.
    detached_at: AtomicI64,
    /// Set under the state lock by the reaper and `close_all`; a
    /// closed session accepts nothing and is (being) removed from the
    /// registry map.
    closed: AtomicBool,
    /// Serializes this session's disk IO: a flush (token capture
    /// through commit) and a reconcile (stat through merge) never
    /// interleave. Acquired before any state lock, held across the
    /// blocking-IO awaits; see the module doc. Shared so that the blocking
    /// job of a flush's file write owns its guard until the session has
    /// taken in the write.
    io_lock: Arc<tokio::sync::Mutex<()>>,
    /// Serializes this session's recovery record: each write or removal and
    /// the capture that decides it. Taken after `io_lock` when both are held
    /// and before the state lock; see the module doc. Shared so that the
    /// blocking job of a record write owns its guard until its IO lands.
    record_lock: Arc<tokio::sync::Mutex<()>>,
    #[cfg(test)]
    fail_after_preflight: AtomicBool,
    #[cfg(test)]
    off_lock_probe: std::sync::Mutex<Option<OffLockProbe>>,
    #[cfg(test)]
    off_lock_gate: Mutex<Option<StoreGate>>,
    #[cfg(test)]
    record_gate: Mutex<Option<RecordGate>>,
    #[cfg(test)]
    write_gate: Mutex<Option<RecordGate>>,
    #[cfg(test)]
    store_gate: Mutex<Option<StoreGate>>,
    #[cfg(test)]
    resolve_gate: Mutex<Option<RecordGate>>,
    #[cfg(test)]
    file_write_gate: Mutex<Option<StoreGate>>,
}

/// A test's hold on one step: the next record write or removal, between the
/// capture that decides it and its IO, the next write of a session's file,
/// between the capture that decides it and the write, or the next first
/// attach, between its disk read and its insert. The step says it is there,
/// then waits.
#[cfg(test)]
pub(crate) struct RecordGate {
    pub(crate) entered: tokio::sync::oneshot::Sender<()>,
    pub(crate) release: tokio::sync::oneshot::Receiver<()>,
}

/// A test's hold on the IO of the next record write or removal, inside the
/// blocking job that does it: the job says it is there, waits for its
/// release (within a bound, so a test that never releases it still ends),
/// then says when its IO has landed.
#[cfg(test)]
pub(crate) struct StoreGate {
    pub(crate) entered: std::sync::mpsc::Sender<()>,
    pub(crate) release: std::sync::mpsc::Receiver<()>,
    pub(crate) landed: std::sync::mpsc::Sender<()>,
}

#[cfg(test)]
impl StoreGate {
    /// Inside the blocking job, before its IO.
    pub(crate) fn hold(&self) {
        let _ = self.entered.send(());
        let _ = self.release.recv_timeout(Duration::from_secs(10));
    }

    /// Inside the blocking job, once its IO has landed.
    pub(crate) fn landed(&self) {
        let _ = self.landed.send(());
    }
}

/// A test's ends of a [`StoreGate`] inside the next write of a session's
/// file: the write says it is there, waits for its release, and says when
/// its job has ended. Its waits block the calling worker, so a test that
/// uses it runs on a multi-threaded runtime.
#[cfg(test)]
pub(crate) struct HeldWrite {
    entered: std::sync::mpsc::Receiver<()>,
    release: std::sync::mpsc::Sender<()>,
    landed: std::sync::mpsc::Receiver<()>,
}

#[cfg(test)]
impl HeldWrite {
    pub(crate) fn new() -> (Self, StoreGate) {
        let (entered_tx, entered) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        let (landed_tx, landed) = std::sync::mpsc::channel();
        (
            Self {
                entered,
                release,
                landed,
            },
            StoreGate {
                entered: entered_tx,
                release: release_rx,
                landed: landed_tx,
            },
        )
    }

    /// Whether the write reached its gate within ten seconds.
    pub(crate) fn entered(&self) -> bool {
        tokio::task::block_in_place(|| self.entered.recv_timeout(Duration::from_secs(10)).is_ok())
    }

    /// Let the write go, and say whether its job ended within ten seconds.
    pub(crate) fn release_and_end(&self) -> bool {
        let _ = self.release.send(());
        tokio::task::block_in_place(|| self.landed.recv_timeout(Duration::from_secs(10)).is_ok())
    }
}

/// Whether `lock` is free within five seconds: a job that owns its guard
/// keeps it until the job's output is dropped.
#[cfg(test)]
pub(crate) async fn io_free(lock: &tokio::sync::Mutex<()>) -> bool {
    tokio::time::timeout(Duration::from_secs(5), async {
        while lock.try_lock().is_err() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok()
}

/// A session's `io_lock`, for a test outside this module that waits for it.
#[cfg(test)]
impl DocSession {
    pub(crate) fn test_io_lock(&self) -> &tokio::sync::Mutex<()> {
        &self.io_lock
    }
}

/// Flush `session` until it holds no unwritten text, folding in a disk
/// observation as soon as it is seen, as the flusher and the reconciler do
/// over their ticks: what a session's next flush comes to. A conflicted
/// session writes nothing, so it stays as it is.
#[cfg(test)]
pub(crate) async fn settle(
    session: &Arc<DocSession>,
    workspace: &Arc<Workspace>,
    self_writes: &SelfWrites,
) {
    for _ in 0..4 {
        let observed = {
            let mut st = session.lock_state();
            st.session_state
                .content_observation_mut()
                .map(|seen| {
                    *seen = Instant::now()
                        .checked_sub(CORROBORATE_AFTER + Duration::from_millis(50))
                        .unwrap();
                })
                .is_some()
        };
        if observed {
            reconcile_session(session, workspace).await;
        }
        if !session.holds_unwritten_text() {
            return;
        }
        flush_session(session, workspace, self_writes).await;
    }
}

struct AttachSink {
    outbox: mpsc::UnboundedSender<String>,
    window_id: String,
}

struct CursorPos {
    window_id: String,
    anchor: u64,
    head: u64,
    version: u64,
}

struct LoggedUpdate {
    client_id: String,
    changes: ChangeSetJson,
    /// Approximate wire cost, counted against `DOC_LOG_MAX_BYTES`.
    cost: usize,
}

/// The update that turns `old` into `new` for `client_id`: its line hunks
/// (`ChangedLines::hunks`) when the diff fits `budget`, they cost at most
/// `HUNKS_COST_FACTOR` times the one span over the same changed lines
/// (`ChangedLines::span`), and the log holds them whenever it holds the one
/// span; otherwise that one span. Both replace whole lines. The span's cost
/// is counted without building it, so it is built only when it is the
/// update. An update the log cannot hold evicts itself and every update
/// before it, and a client one version behind then needs a snapshot.
fn synthetic_changes(old: &str, new: &str, client_id: &str, budget: DiffBudget) -> ChangeSetJson {
    #[cfg(test)]
    run_diff_hook(client_id);
    let lines = ChangedLines::of(old, new);
    let Some(hunks) = lines.hunks(budget) else {
        return lines.span();
    };
    let (hunks_cost, span_cost) = (changeset_cost(&hunks), lines.span_cost());
    let fits_log = |cost: usize| cost + client_id.len() <= DOC_LOG_MAX_BYTES;
    if hunks_cost > HUNKS_COST_FACTOR * span_cost || (!fits_log(hunks_cost) && fits_log(span_cost))
    {
        lines.span()
    } else {
        hunks
    }
}

/// A change set computed off the state lock for the authority at `version`.
/// A commit uses it only while the authority is still at that version.
struct Prepared {
    version: u64,
    changes: ChangeSetJson,
}

/// What a disk fold is computed from: the authority's version, the durable
/// baseline and the dirty flag. A fold computed off the state lock is
/// committed only while the session still holds all three.
#[derive(Clone, Copy, PartialEq, Eq)]
struct FoldKey {
    version: u64,
    baseline: u64,
    dirty: bool,
}

impl FoldKey {
    fn of(st: &DocState) -> Self {
        Self {
            version: st.version,
            baseline: st.baseline.content_hash,
            dirty: st.session_state.is_dirty(),
        }
    }
}

/// A disk fold computed off the state lock from the session at `key`.
struct PreparedFold {
    key: FoldKey,
    fold: DiskFold,
}

/// What folding a disk text into the session does.
enum DiskFold {
    /// Adopt the disk text, with the change set that turns the authority
    /// into it when they differ.
    Adopt(Option<ChangeSetJson>),
    /// Take the three-way merge of the dirty authority and the disk text.
    Merged(MergedText),
    /// Retain both sides and ask.
    Conflict,
}

/// A merged text and, when it differs from the authority, the change set
/// that turns the authority into it.
struct MergedText {
    text: String,
    changes: Option<ChangeSetJson>,
}

impl MergedText {
    fn new(authority: &str, text: String, budget: DiffBudget) -> Self {
        let changes =
            (text != authority).then(|| synthetic_changes(authority, &text, DISK_CLIENT, budget));
        Self { text, changes }
    }
}

/// How `disk` folds into the authority: a clean session adopts it, and a
/// dirty one, whose last durable text is `dirty_baseline`, takes the
/// three-way merge within `merge` or, on overlapping edits or past that
/// budget, the conflict. The update that turns the authority into what it
/// takes is diffed within `diff`.
fn plan_disk_fold(
    authority: &str,
    disk: &str,
    dirty_baseline: Option<&str>,
    merge: DiffBudget,
    diff: DiffBudget,
) -> DiskFold {
    match dirty_baseline {
        Some(baseline) if disk != authority => {
            match merge_text_snapshots(baseline, authority, disk, merge) {
                Some(merged) => {
                    DiskFold::Merged(MergedText::new(authority, normalize_lf(merged), diff))
                }
                None => DiskFold::Conflict,
            }
        }
        _ => DiskFold::Adopt(
            (disk != authority).then(|| synthetic_changes(authority, disk, DISK_CLIENT, diff)),
        ),
    }
}

struct DocState {
    /// Authority text. Invariants: valid UTF-8 (a `String`) and no
    /// larger than `write_budget`.
    text: String,
    /// Semantic cap derived from the last durable file size. Legacy
    /// oversized text may shrink but cannot grow.
    write_budget: u64,
    /// Cached UTF-16 length of `text`, kept incrementally.
    len16: u64,
    /// Count of accepted updates since session creation.
    version: u64,
    /// Updates for versions `[log_base, version)`, oldest first.
    log: VecDeque<Arc<LoggedUpdate>>,
    log_base: u64,
    log_bytes: usize,
    attaches: HashMap<u64, AttachSink>,
    cursors: HashMap<u64, CursorPos>,
    /// Explicit lifecycle state. Disk observations preserve the
    /// independent dirty clock; conflicts retain all three inputs and
    /// pause automatic writes.
    session_state: SessionState,
    /// Last content known to have reached disk. This remains unchanged
    /// while observations or conflicts are pending, preserving the
    /// common ancestor for three-way merges.
    baseline: DurableBaseline,
    /// Skip the debounce on the next flusher pass (detach, forced
    /// flush).
    flush_now: bool,
    /// The record does not hold the session's state: an edit or a change
    /// of state since the last record capture, or a record write that
    /// failed. Record capture clears this under the state lock before IO,
    /// so a push or a change landing during persistence remains pending.
    recovery_pending: bool,
    /// CAS token of the last flushed (or adopted) disk state. None
    /// when the file is gone or the token is unknown; a CAS write
    /// against None creates the file.
    flushed_mtime_ns: Option<i64>,
    /// Size paired with the flushed token when its disk stat is known.
    flushed_size: Option<u64>,
    /// Version captured by the flush in flight; a commit only clears
    /// `dirty_since` when the version still matches, so edits landing
    /// mid-flush keep the session dirty.
    flush_epoch_version: u64,
    /// Consecutive flush failures. Each one fans its error, the first
    /// included: a page waiting on its save hears it at once.
    flush_failures: u32,
    /// The error of the last failed flush, while failures persist. An
    /// attach's answer restates it, so a page that attaches or resumes
    /// meanwhile hears that the file lacks the text.
    last_flush_error: Option<String>,
    /// Hashes of content this session itself put on (or adopted from)
    /// disk. A reconcile read matching the ring is our own bytes under
    /// a re-stamped mtime, never an external edit.
    disk_echo: DiskEchoRing,
    /// When the last attach that was answered with a snapshot was
    /// registered. A changed classic write that arrived before that instant
    /// is refused; see `apply_http_replace`.
    snapshot_fence: Option<Instant>,
    /// While a move of the file holds the session, from the move's write to
    /// its settle: the state the move's removed mark replaced, which the
    /// settle puts back where the rename failed ([`Leaving`]). A push
    /// meanwhile is refused `moving`, not `removed`, so its page dials again
    /// and meets the settled session rather than take its file for gone.
    move_mark: Option<SessionState>,
    /// The bytes an overwrite's look found in the file, which its forced
    /// flush expects there in place of the baseline's: the write replaces
    /// the file only while it still holds them, at the time the conflict
    /// names, so a write that kept the file's time is not written over.
    /// Taken by the next flush, the overwrite's own.
    overwrite_over: Option<String>,
}

impl DocState {
    /// The disk is in step again: no failure to report or restate.
    fn clear_flush_failures(&mut self) {
        self.flush_failures = 0;
        self.last_flush_error = None;
    }
}

/// A registered attachment. Dropping it detaches: the outbox and
/// cursor are removed (peers see `cursor-gone`), and the last drop
/// stamps the detach time and requests a prompt flush.
pub struct DocAttachHandle {
    registry: Arc<DocRegistry>,
    session: Arc<DocSession>,
    attach_id: u64,
    frames: Option<mpsc::UnboundedReceiver<String>>,
}

#[derive(Debug, thiserror::Error)]
pub enum AttachError {
    /// Path validation or the seeding disk read failed (missing file,
    /// not editable text, non-UTF-8, oversized, ...).
    #[error(transparent)]
    Workspace(#[from] ChanError),
    #[error("doc session read task failed: {0}")]
    Task(String),
    /// The document's recovery record would not fit its budget, so the
    /// session could not keep its unsaved text across a restart. The route
    /// answers `doc-too-large`, which stops the page's live editing.
    #[error(
        "this document is too large to keep a recovery copy of its unsaved text; \
         it is edited without live editing"
    )]
    RecordTooLarge,
}

/// A push the route must answer with an `error` frame and close the
/// attachment. A stale base version is NOT an error (the session
/// answers `push-stale` itself). Every variant refuses the batch whole:
/// nothing of it is applied, logged or fanned.
#[derive(Debug, thiserror::Error)]
pub enum PushError {
    #[error("reserved client id {0:?}")]
    ReservedClientId(String),
    #[error(transparent)]
    Apply(#[from] ApplyError),
    #[error("session closed")]
    Closed,
    /// The push names a session object other than the one this attachment
    /// is bound to: its base version was read from another object.
    #[error("the push names another session object")]
    WrongEpoch,
    /// A storage reset is under way: the registry takes no edit until it
    /// ends, so nothing enters between its flush check and its close. The
    /// page keeps the edit and sends it again once it can attach.
    #[error("the workspace is being reset; the edit was not applied and is sent again later")]
    Resetting,
    /// The session is in the removed state: its file is gone, and it takes no
    /// edit until a file is back at the path, put there by a classic write
    /// that creates it (Save here) or by another program. An edit taken now
    /// would be text the file lacks, which a flush would write as the file
    /// again with nobody asked. The page keeps the edit as unsaved text.
    #[error("the file is gone; the edit was not applied, and none is until the file is back")]
    Removed,
    /// A move of the file holds the session, from the move's write to its
    /// settle ([`DocRegistry::write_for_move`]), and it takes no edit then.
    /// The refusal passes: the page keeps the edit and dials again, and the
    /// dial waits for the move and meets the session as the move left it,
    /// the same session at the path where the rename failed and a removed
    /// one where the file went.
    #[error("the file is being moved; the edit was not applied and is sent again later")]
    Moving,
}

/// Where a reconnecting client asks to resume: the version it has
/// confirmed and, when it holds one, the id of the session object that
/// issued that version.
#[derive(Clone, Copy, Debug)]
pub struct Resume<'a> {
    pub version: u64,
    pub epoch: Option<&'a str>,
}

/// Mint a session object's id: 128 bits from the operating system's
/// generator, as 32 lowercase hex digits.
fn mint_epoch() -> String {
    let mut bytes = [0u8; 16];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    format!("{:032x}", u128::from_be_bytes(bytes))
}

/// Normalize CRLF and lone CR to LF. Every text ingress point (the
/// session-creation seed, the reconciler's disk read and a classic write's
/// body) passes through here, so the authority text never contains `\r`: CodeMirror
/// LF-normalizes on input, and a `\r` reaching a client would desync
/// its length accounting into an error/close/resnapshot cycle. The
/// conversion is NOT proactively flushed; it lands on disk with the
/// first real edit's flush, matching the classic save path's
/// LF-converts-on-first-save semantics.
fn normalize_lf(text: String) -> String {
    if !text.contains('\r') {
        return text;
    }
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// The hash a document conflict holds of a file's text: of the text with
/// its line ends folded, as the reconcile takes the file in.
fn document_disk_hash(text: &str) -> u64 {
    content_hash(&normalize_lf(text.to_string()))
}

/// Merge an external snapshot with the live authority from their last
/// durable ancestor. The line-oriented pass is cheap and produces the
/// least surprising result for ordinary prose. If both sides touched
/// different positions on the same line, retry with one Unicode scalar
/// per synthetic line so independent in-line edits still commute.
///
/// The scalar pass is deliberately still a diff3: edits to the same
/// scalar range remain a retained conflict instead of picking a winner.
///
/// Each pass diffs the ancestor against both sides and runs only when both
/// diffs fit `budget`; past it the edits stay a retained conflict, so a
/// merge too costly to run asks the user instead of losing either side.
fn merge_text_snapshots(
    ancestor: &str,
    authority: &str,
    disk: &str,
    budget: DiffBudget,
) -> Option<String> {
    const SCALAR_MERGE_MAX_CHANGED_SCALARS: usize = 256 * 1024;

    if authority == disk {
        return Some(authority.to_string());
    }
    if ancestor == authority {
        return Some(disk.to_string());
    }
    if ancestor == disk {
        return Some(authority.to_string());
    }
    if !changes::line_diff_fits(ancestor, authority, budget)
        || !changes::line_diff_fits(ancestor, disk, budget)
    {
        return None;
    }
    if let Ok(merged) = diffy::merge(ancestor, authority, disk) {
        return Some(merged);
    }

    // Strip context shared by all three snapshots before scalar expansion.
    // This keeps a localized same-line edit cheap even in a large document,
    // while a truly huge divergent span stays a retained conflict instead of
    // allocating millions of synthetic lines on the reconciler.
    let prefix_len = ancestor
        .chars()
        .zip(authority.chars())
        .zip(disk.chars())
        .take_while(|((ancestor, authority), disk)| ancestor == authority && ancestor == disk)
        .map(|((scalar, _), _)| scalar.len_utf8())
        .sum::<usize>();
    let ancestor_tail = &ancestor[prefix_len..];
    let authority_tail = &authority[prefix_len..];
    let disk_tail = &disk[prefix_len..];
    let suffix_len = ancestor_tail
        .chars()
        .rev()
        .zip(authority_tail.chars().rev())
        .zip(disk_tail.chars().rev())
        .take_while(|((ancestor, authority), disk)| ancestor == authority && ancestor == disk)
        .map(|((scalar, _), _)| scalar.len_utf8())
        .sum::<usize>();
    let ancestor_core = &ancestor_tail[..ancestor_tail.len() - suffix_len];
    let authority_core = &authority_tail[..authority_tail.len() - suffix_len];
    let disk_core = &disk_tail[..disk_tail.len() - suffix_len];
    let changed_scalars = ancestor_core
        .chars()
        .count()
        .checked_add(authority_core.chars().count())?
        .checked_add(disk_core.chars().count())?;
    if changed_scalars > SCALAR_MERGE_MAX_CHANGED_SCALARS {
        return None;
    }
    if !changes::scalar_diff_fits(ancestor_core, authority_core, budget)
        || !changes::scalar_diff_fits(ancestor_core, disk_core, budget)
    {
        return None;
    }

    let encoded_ancestor = encode_scalar_lines(ancestor_core);
    let encoded_authority = encode_scalar_lines(authority_core);
    let encoded_disk = encode_scalar_lines(disk_core);
    let encoded_merged = diffy::merge(&encoded_ancestor, &encoded_authority, &encoded_disk).ok()?;
    let merged_core = decode_scalar_lines(&encoded_merged)?;
    let mut merged = String::with_capacity(prefix_len + merged_core.len() + suffix_len);
    merged.push_str(&ancestor[..prefix_len]);
    merged.push_str(&merged_core);
    merged.push_str(&ancestor_tail[ancestor_tail.len() - suffix_len..]);
    Some(merged)
}

fn encode_scalar_lines(text: &str) -> String {
    use std::fmt::Write as _;

    let mut encoded = String::with_capacity(text.chars().count().saturating_mul(7));
    for scalar in text.chars() {
        writeln!(&mut encoded, "{:06x}", scalar as u32)
            .expect("writing a Unicode scalar into a String cannot fail");
    }
    encoded
}

fn decode_scalar_lines(encoded: &str) -> Option<String> {
    if !encoded.is_empty() && !encoded.ends_with('\n') {
        return None;
    }
    let mut decoded = String::with_capacity(encoded.len() / 7);
    for token in encoded.lines() {
        if token.len() != 6 {
            return None;
        }
        decoded.push(char::from_u32(u32::from_str_radix(token, 16).ok()?)?);
    }
    Some(decoded)
}

fn now_unix_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Serialization of the doc wire frames cannot fail: every shape is
/// string-keyed plain data. The pin tests in routes/doc.rs would catch
/// a change that breaks this before it could panic here.
fn serialize(frame: &ServerFrame) -> String {
    serde_json::to_string(frame).expect("serialize doc server frame")
}

fn updates_frame<'a>(
    epoch: &str,
    base: u64,
    entries: impl Iterator<Item = &'a Arc<LoggedUpdate>>,
) -> String {
    let updates = entries
        .map(|e| UpdateJson {
            client_id: e.client_id.clone(),
            changes: e.changes.clone(),
        })
        .collect();
    serialize(&ServerFrame::Updates {
        version: base,
        epoch: epoch.to_string(),
        updates,
    })
}

fn snapshot_frame(session: &DocSession, st: &DocState) -> String {
    let cursors = st
        .cursors
        .iter()
        .map(|(id, c)| PeerCursor {
            id: *id,
            w: c.window_id.clone(),
            anchor: c.anchor,
            head: c.head,
            version: c.version,
        })
        .collect();
    serialize(&ServerFrame::Snapshot {
        path: session.path.clone(),
        version: st.version,
        epoch: session.epoch.clone(),
        doc: st.text.clone(),
        dirty: st.session_state.is_dirty(),
        conflicted: matches!(st.session_state, SessionState::Conflicted(_)),
        conflict_disk_mtime_ns: st
            .session_state
            .conflict_disk_mtime_ns()
            .map(|side| side.map(|ns| ns.to_string())),
        conflict_disk_side: st.session_state.conflict_disk_side(),
        mtime_ns: st.flushed_mtime_ns.map(|n| n.to_string()),
        size: st.flushed_size,
        cursors,
    })
}

fn flush_frame(st: &DocState) -> String {
    serialize(&ServerFrame::Flush {
        dirty: st.session_state.is_dirty(),
        mtime_ns: st.flushed_mtime_ns.map(|n| n.to_string()),
        size: st.flushed_size,
        error: None,
    })
}

/// The `conflict` frame that tells pages the session holds `conflict`, by
/// its disk side's time and name: the time and the name an overwrite names.
fn held_conflict_frame(conflict: &SessionConflict) -> String {
    serialize(&ServerFrame::Conflict {
        active: true,
        disk_mtime_ns: conflict.disk_mtime_ns.map(|n| n.to_string()),
        disk_side: Some(conflict.disk_side()),
    })
}

/// The `conflict` frame that tells pages the session's conflict ended, with
/// the file's time where it names one.
fn ended_conflict_frame(disk_mtime_ns: Option<i64>) -> String {
    serialize(&ServerFrame::Conflict {
        active: false,
        disk_mtime_ns: disk_mtime_ns.map(|n| n.to_string()),
        disk_side: None,
    })
}

impl DocState {
    fn fan(&self, json: &str) {
        for sink in self.attaches.values() {
            // A send only fails when the pump died; its handle drop
            // cleans the attach up.
            let _ = sink.outbox.send(json.to_owned());
        }
    }

    fn fan_except(&self, skip: u64, json: &str) {
        for (id, sink) in &self.attaches {
            if *id != skip {
                let _ = sink.outbox.send(json.to_owned());
            }
        }
    }

    fn send_to(&self, id: u64, json: String) {
        if let Some(sink) = self.attaches.get(&id) {
            let _ = sink.outbox.send(json);
        }
    }

    fn mark_dirty(&mut self) {
        self.session_state.mark_dirty(self.version);
    }

    /// Move the session to `state`, answering the state it left. Every
    /// change of state leaves the session's record due (`recovery_pending`),
    /// under this state lock: the record still holds the state the session
    /// left until a record step writes or removes it, so a caller dropped
    /// before its own record step (a cancelled request) leaves that to the
    /// flusher's next tick, and the reaper leaves the session until then.
    fn set_session_state(&mut self, state: SessionState) -> SessionState {
        self.recovery_pending = true;
        std::mem::replace(&mut self.session_state, state)
    }

    /// A flush wrote every edit it captured: the session is dirty no more,
    /// and its record is due, as for any change of state.
    fn clear_after_flush(&mut self) {
        self.session_state.clear_after_flush();
        self.recovery_pending = true;
    }

    fn append_log(&mut self, entry: Arc<LoggedUpdate>) {
        self.version += 1;
        self.log_bytes += entry.cost;
        self.log.push_back(entry);
        while self.log.len() > DOC_LOG_MAX_UPDATES || self.log_bytes > DOC_LOG_MAX_BYTES {
            let Some(evicted) = self.log.pop_front() else {
                break;
            };
            self.log_base += 1;
            self.log_bytes -= evicted.cost;
        }
    }
}

impl DocSession {
    fn new(path: &str, text: String, stat: &FileStat) -> Self {
        let len16 = changes::utf16_len(&text);
        let baseline = DurableBaseline {
            content_hash: content_hash(&text),
            content: text.clone(),
            mtime_ns: stat.mtime_ns,
            authority_version: 0,
            // The seed is newline normalised; a CRLF file does not
            // match it byte for byte.
            verbatim: false,
        };
        // The seed is disk-adopted content: a stale read serving it
        // back later must count as an echo, not an external edit.
        let mut disk_echo = DiskEchoRing::new();
        disk_echo.note_adopted(content_hash(&text));
        Self {
            path: path.to_string(),
            epoch: mint_epoch(),
            state: Mutex::new(DocState {
                text,
                write_budget: semantic_write_budget(Some(stat.size)),
                len16,
                version: 0,
                log: VecDeque::new(),
                log_base: 0,
                log_bytes: 0,
                attaches: HashMap::new(),
                cursors: HashMap::new(),
                session_state: SessionState::Clean,
                baseline,
                flush_now: false,
                recovery_pending: false,
                flushed_mtime_ns: stat.mtime_ns,
                flushed_size: stat.mtime_ns.map(|_| stat.size),
                flush_epoch_version: 0,
                flush_failures: 0,
                last_flush_error: None,
                disk_echo,
                snapshot_fence: None,
                move_mark: None,
                overwrite_over: None,
            }),
            attach_count: AtomicUsize::new(0),
            detached_at: AtomicI64::new(0),
            closed: AtomicBool::new(false),
            io_lock: Arc::new(tokio::sync::Mutex::new(())),
            record_lock: Arc::new(tokio::sync::Mutex::new(())),
            #[cfg(test)]
            fail_after_preflight: AtomicBool::new(false),
            #[cfg(test)]
            off_lock_probe: std::sync::Mutex::new(None),
            #[cfg(test)]
            off_lock_gate: Mutex::new(None),
            #[cfg(test)]
            record_gate: Mutex::new(None),
            #[cfg(test)]
            write_gate: Mutex::new(None),
            #[cfg(test)]
            store_gate: Mutex::new(None),
            #[cfg(test)]
            resolve_gate: Mutex::new(None),
            #[cfg(test)]
            file_write_gate: Mutex::new(None),
        }
    }

    /// The session `record` and the disk settle on. Its record is due for a
    /// write or a removal at the flusher's next tick whatever state it
    /// settled in: the record on disk is the previous process's, and a
    /// session that settled clean, merged or in conflict must not leave it
    /// as it is.
    fn from_recovery(
        path: &str,
        disk: Option<(String, FileStat)>,
        unreadable_disk: Option<(u64, Option<i64>)>,
        record: RecoveryRecord,
    ) -> Result<Self, String> {
        #[cfg(test)]
        crate::collab_sessions::worked_on::note(path);
        let mut session = Self::settle_recovery(path, disk, unreadable_disk, record)?;
        session
            .state
            .get_mut()
            .unwrap_or_else(|error| error.into_inner())
            .recovery_pending = true;
        Ok(session)
    }

    fn settle_recovery(
        path: &str,
        disk: Option<(String, FileStat)>,
        unreadable_disk: Option<(u64, Option<i64>)>,
        record: RecoveryRecord,
    ) -> Result<Self, String> {
        // `normalize_lf` rewrites nothing exactly when the raw bytes hold no
        // `\r`, so that one predicate also answers whether the normalized text
        // is still byte-for-byte the file. Captured here because the raw string
        // is consumed by the normalization.
        let (disk_text, disk_stat, disk_verbatim) = match disk {
            Some((text, stat)) => {
                let verbatim = !text.contains('\r');
                (normalize_lf(text), Some(stat), verbatim)
            }
            None => (String::new(), None, false),
        };
        let disk_mtime_ns = disk_stat
            .as_ref()
            .and_then(|stat| stat.mtime_ns)
            .or_else(|| unreadable_disk.and_then(|(_, mtime_ns)| mtime_ns));
        let disk_present = disk_stat.is_some();
        let authority = normalize_lf(record.authority.content);
        let baseline_content = normalize_lf(record.baseline.content);
        let baseline_hash = content_hash(&baseline_content);
        if baseline_hash != record.baseline.content_hash {
            return Err("document recovery baseline hash mismatch".into());
        }
        if record.baseline.authority_version > record.authority.version {
            return Err("document recovery baseline version is ahead of authority".into());
        }
        if authority.len() as u64 > record.authority.write_budget {
            return Err("document recovery authority exceeds its write budget".into());
        }

        let disk_hash = if disk_present {
            content_hash(&disk_text)
        } else if let Some((version, _)) = unreadable_disk {
            version
        } else {
            content_hash(REMOVED_DISK_MARKER)
        };
        let mut version = record.authority.version;
        let mut authority = authority;
        let mut write_budget = record.authority.write_budget;
        let mut baseline = DurableBaseline {
            content: baseline_content,
            content_hash: baseline_hash,
            mtime_ns: record.baseline.mtime_ns,
            authority_version: record.baseline.authority_version,
            // A restored record does not carry the raw disk bytes.
            verbatim: false,
        };
        let disk_budget = disk_stat
            .as_ref()
            .map(|stat| semantic_write_budget(Some(stat.size)));
        // An outside edit made while the server was down is merged as the
        // live session merges it (`merge_disk`), with its guards: a file
        // that is present, an empty read that is not the baseline never
        // merged, and a result within the file's write budget.
        let merged = match &record.lifecycle {
            RecoveryState::Dirty
                if disk_present
                    && disk_text != authority
                    && disk_text != baseline.content
                    && !disk_text.is_empty() =>
            {
                merge_text_snapshots(
                    &baseline.content,
                    &authority,
                    &disk_text,
                    DiffBudget::OffLock,
                )
                .map(normalize_lf)
                .filter(|merged| disk_budget.is_some_and(|budget| merged.len() as u64 <= budget))
            }
            _ => None,
        };
        if let Some(merged) = merged {
            // The merged text is new to every page, so it is numbered past
            // the record and the log starts there: a resume at the record's
            // version, naming no object, gets the snapshot. The disk the
            // merge read is the new baseline, so the session never holds the
            // disk's time with a baseline the disk no longer has, and the
            // flusher's compare-and-swap checks the bytes it merged.
            let stat = disk_stat.as_ref().expect("a merge needs the disk");
            version += 1;
            baseline = DurableBaseline {
                content: disk_text.clone(),
                content_hash: disk_hash,
                mtime_ns: stat.mtime_ns,
                authority_version: version,
                verbatim: disk_verbatim,
            };
            write_budget = semantic_write_budget(Some(stat.size));
            tracing::info!(
                path = %path,
                "document recovery merged an outside edit made while the server was down"
            );
            let session_state = if merged == disk_text {
                SessionState::Clean
            } else {
                SessionState::Dirty {
                    since: Instant::now(),
                }
            };
            authority = merged;
            return Ok(Self::recovered(
                path,
                authority,
                version,
                write_budget,
                session_state,
                baseline,
                disk_hash,
                disk_mtime_ns,
                disk_stat.as_ref().map(|stat| stat.size),
            ));
        }
        let session_state = match record.lifecycle {
            RecoveryState::Clean if disk_present => {
                return Ok(Self::new(
                    path,
                    disk_text,
                    disk_stat.as_ref().expect("present disk has stat"),
                ));
            }
            RecoveryState::Clean => {
                return Err("document recovery is clean but the source file is missing".into())
            }
            RecoveryState::Dirty if disk_present && disk_text == authority => SessionState::Clean,
            RecoveryState::Dirty if disk_present && disk_text == baseline.content => {
                SessionState::Dirty {
                    since: Instant::now(),
                }
            }
            RecoveryState::Dirty => SessionState::Conflicted(SessionConflict {
                id: format!("doc-{}", NEXT_CONFLICT_ID.fetch_add(1, Ordering::Relaxed)),
                baseline_version: baseline_hash,
                disk_version: disk_hash,
                authority_version: version,
                disk_mtime_ns,
                pending: None,
            }),
            RecoveryState::Conflicted { conflict } => {
                if conflict.baseline_version != baseline_hash
                    || conflict.authority_version != version
                {
                    return Err("document recovery conflict version mismatch".into());
                }
                let collapsed = if disk_present && disk_text == authority {
                    Some(("clean", SessionState::Clean))
                } else if disk_present && disk_text == baseline.content {
                    Some((
                        "dirty",
                        SessionState::Dirty {
                            since: Instant::now(),
                        },
                    ))
                } else {
                    None
                };
                if let Some((collapsed_to, state)) = collapsed {
                    tracing::info!(
                        path = %path,
                        collapsed_to,
                        "document recovery conflict matches live disk"
                    );
                    state
                } else {
                    SessionState::Conflicted(SessionConflict {
                        id: conflict.id,
                        baseline_version: baseline_hash,
                        disk_version: disk_hash,
                        authority_version: version,
                        disk_mtime_ns,
                        pending: None,
                    })
                }
            }
            RecoveryState::Removed if disk_present => {
                return Ok(Self::new(
                    path,
                    disk_text,
                    disk_stat.as_ref().expect("present disk has stat"),
                ));
            }
            RecoveryState::Removed => {
                return Err("document recovery source file is still missing".into());
            }
        };

        let baseline = if matches!(session_state, SessionState::Clean) {
            DurableBaseline {
                content: disk_text.clone(),
                content_hash: disk_hash,
                mtime_ns: disk_mtime_ns,
                authority_version: version,
                verbatim: disk_verbatim,
            }
        } else {
            baseline
        };
        Ok(Self::recovered(
            path,
            authority,
            version,
            write_budget,
            session_state,
            baseline,
            disk_hash,
            disk_mtime_ns,
            disk_stat.as_ref().map(|stat| stat.size),
        ))
    }

    /// The object `from_recovery` settled on.
    #[allow(clippy::too_many_arguments)]
    fn recovered(
        path: &str,
        authority: String,
        version: u64,
        write_budget: u64,
        session_state: SessionState,
        baseline: DurableBaseline,
        disk_hash: u64,
        disk_mtime_ns: Option<i64>,
        disk_size: Option<u64>,
    ) -> Self {
        let mut disk_echo = DiskEchoRing::new();
        disk_echo.note_written(baseline.content_hash);
        disk_echo.note_adopted(disk_hash);
        Self {
            path: path.to_string(),
            // A new id, never the record's: the record holds none, and it
            // can be behind what the object it was written by issued.
            epoch: mint_epoch(),
            state: Mutex::new(DocState {
                len16: changes::utf16_len(&authority),
                text: authority,
                write_budget,
                version,
                log: VecDeque::new(),
                log_base: version,
                log_bytes: 0,
                attaches: HashMap::new(),
                cursors: HashMap::new(),
                session_state,
                baseline,
                flush_now: false,
                recovery_pending: false,
                flushed_mtime_ns: disk_mtime_ns,
                flushed_size: disk_mtime_ns.and(disk_size),
                flush_epoch_version: version,
                flush_failures: 0,
                last_flush_error: None,
                disk_echo,
                snapshot_fence: None,
                move_mark: None,
                overwrite_over: None,
            }),
            attach_count: AtomicUsize::new(0),
            detached_at: AtomicI64::new(0),
            closed: AtomicBool::new(false),
            io_lock: Arc::new(tokio::sync::Mutex::new(())),
            record_lock: Arc::new(tokio::sync::Mutex::new(())),
            #[cfg(test)]
            fail_after_preflight: AtomicBool::new(false),
            #[cfg(test)]
            off_lock_probe: std::sync::Mutex::new(None),
            #[cfg(test)]
            off_lock_gate: Mutex::new(None),
            #[cfg(test)]
            record_gate: Mutex::new(None),
            #[cfg(test)]
            write_gate: Mutex::new(None),
            #[cfg(test)]
            store_gate: Mutex::new(None),
            #[cfg(test)]
            resolve_gate: Mutex::new(None),
            #[cfg(test)]
            file_write_gate: Mutex::new(None),
        }
    }

    /// The record this session's state calls for: `None` when the state is
    /// clean or removed, since the file then holds everything the session
    /// does and a record would only be stale. Clears `recovery_pending`:
    /// the caller writes or removes under `record_lock`, so a later change
    /// stays pending for the next capture.
    fn record_capture(&self) -> Option<RecoveryRecord> {
        let mut st = self.lock_state();
        let _ = std::mem::take(&mut st.recovery_pending);
        let lifecycle = match &st.session_state {
            SessionState::Clean | SessionState::Removed => return None,
            SessionState::Dirty { .. } => RecoveryState::Dirty,
            SessionState::Observing { dirty_since, .. } => {
                if dirty_since.is_some() {
                    RecoveryState::Dirty
                } else {
                    return None;
                }
            }
            SessionState::Conflicted(conflict) => RecoveryState::Conflicted {
                conflict: RecoveryConflict {
                    id: conflict.id.clone(),
                    baseline_version: conflict.baseline_version,
                    disk_version: conflict.disk_version,
                    authority_version: conflict.authority_version,
                    disk_mtime_ns: conflict.disk_mtime_ns,
                },
            },
        };
        Some(RecoveryRecord::new(
            RecoveryKind::Document,
            self.path.clone(),
            RecoveryAuthority {
                content: st.text.clone(),
                version: st.version,
                write_budget: st.write_budget,
                flushed_mtime_ns: st.flushed_mtime_ns,
            },
            RecoveryBaseline {
                content: st.baseline.content.clone(),
                content_hash: st.baseline.content_hash,
                mtime_ns: st.baseline.mtime_ns,
                authority_version: st.baseline.authority_version,
            },
            lifecycle,
        ))
    }

    /// Whether this session's record, with its text in both copies, fits the
    /// record budget. Sized without writing.
    fn record_fits(&self) -> bool {
        let st = self.lock_state();
        recovery::fits(&RecoveryRecord::new(
            RecoveryKind::Document,
            self.path.clone(),
            RecoveryAuthority {
                content: st.text.clone(),
                version: st.version,
                write_budget: st.write_budget,
                flushed_mtime_ns: st.flushed_mtime_ns,
            },
            RecoveryBaseline {
                content: st.baseline.content.clone(),
                content_hash: st.baseline.content_hash,
                mtime_ns: st.baseline.mtime_ns,
                authority_version: st.baseline.authority_version,
            },
            RecoveryState::Dirty,
        ))
    }

    /// Write or remove this session's record for its state now, under
    /// `record_lock` from the capture through the IO. The only place a
    /// session's record is written or removed. A write or removal that fails
    /// leaves `recovery_pending` set: the record does not hold the state, and
    /// the flusher's next tick tries again.
    ///
    /// A closed session writes nothing: its close set `closed` under this
    /// lock after its own last record write, so a reconcile, a flush or a
    /// resolve that still holds it cannot remove or write over the record of
    /// the session that took its path since.
    ///
    /// The lock's guard is the blocking job's, which drops it only once its
    /// IO has landed: a caller dropped while the IO runs (a cancelled
    /// request, a task aborted at a grace's end) lets no close and no reap
    /// past the lock before then, so the write, captured from the state
    /// before, never lands after the record of what took the path since.
    async fn persist_record(self: &Arc<Self>, workspace: &Arc<Workspace>) -> Result<(), String> {
        let record_lock = Arc::clone(&self.record_lock).lock_owned().await;
        if self.closed.load(Ordering::SeqCst) {
            return Ok(());
        }
        let record = self.record_capture();
        #[cfg(test)]
        self.wait_at_record_gate().await;
        let workspace = Arc::clone(workspace);
        let session = Arc::clone(self);
        #[cfg(test)]
        let store_gate = self
            .store_gate
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        tokio::task::spawn_blocking(move || {
            let _record = record_lock;
            #[cfg(test)]
            if let Some(gate) = &store_gate {
                gate.hold();
            }
            let stored = match record {
                Some(record) => recovery::store(&workspace, &record),
                None => recovery::remove(&workspace, RecoveryKind::Document, &session.path),
            };
            #[cfg(test)]
            if let Some(gate) = &store_gate {
                gate.landed();
            }
            // Still under the lock: the record does not hold the state, and
            // the flusher's next tick tries again.
            if stored.is_err() {
                session.lock_state().recovery_pending = true;
            }
            stored.map_err(|error| error.to_string())
        })
        .await
        .unwrap_or_else(|error| {
            self.lock_state().recovery_pending = true;
            Err(format!("document recovery write task failed: {error}"))
        })
    }

    #[cfg(test)]
    async fn wait_at_record_gate(&self) {
        let gate = self
            .record_gate
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if let Some(gate) = gate {
            let _ = gate.entered.send(());
            let _ = gate.release.await;
        }
    }

    /// Hold this session's next record write or removal at its gate.
    #[cfg(test)]
    pub(crate) fn test_hold_next_record(&self, gate: RecordGate) {
        *self
            .record_gate
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(gate);
    }

    /// Hold this session's next reload that resolves between its change of
    /// the session and its record step.
    #[cfg(test)]
    pub(crate) fn test_hold_after_resolve(&self, gate: RecordGate) {
        *self
            .resolve_gate
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(gate);
    }

    #[cfg(test)]
    async fn wait_at_resolve_gate(&self) {
        let gate = self
            .resolve_gate
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if let Some(gate) = gate {
            let _ = gate.entered.send(());
            let _ = gate.release.await;
        }
    }

    /// Hold the IO of this session's next record write or removal inside its
    /// blocking job.
    #[cfg(test)]
    pub(crate) fn test_hold_next_store(&self, gate: StoreGate) {
        *self
            .store_gate
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(gate);
    }

    /// Hold this session's next write of its file inside the blocking job
    /// that does it, once the file holds the text and before the session
    /// takes in what the write left; the job says when it has ended.
    /// Hold the next off-lock job that owns this session's io lock (a disk
    /// fold's or a reload's diff) at a gate inside it, before its work.
    #[cfg(test)]
    pub(crate) fn test_hold_in_next_off_lock_job(&self, gate: StoreGate) {
        *self
            .off_lock_gate
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(gate);
    }

    #[cfg(test)]
    pub(crate) fn test_hold_in_next_write(&self, gate: StoreGate) {
        *self
            .file_write_gate
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(gate);
    }

    /// Mark this session's record as not holding its state, as a record
    /// write or removal that failed leaves it.
    #[cfg(test)]
    pub(crate) fn test_mark_record_pending(&self) {
        self.lock_state().recovery_pending = true;
    }

    /// Hold this session's next write of its file at its gate, after the
    /// capture that decides it and before the write.
    #[cfg(test)]
    pub(crate) fn test_hold_next_write(&self, gate: RecordGate) {
        *self
            .write_gate
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(gate);
    }

    #[cfg(test)]
    async fn wait_at_write_gate(&self) {
        let gate = self
            .write_gate
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if let Some(gate) = gate {
            let _ = gate.entered.send(());
            let _ = gate.release.await;
        }
    }

    /// The flusher tick's record write: what a push left pending, under
    /// `record_lock` alone, so it never waits behind a slow disk write.
    async fn persist_pending_recovery(self: &Arc<Self>, workspace: &Arc<Workspace>) {
        if !self.lock_state().recovery_pending {
            return;
        }
        if let Err(error) = self.persist_record(workspace).await {
            tracing::warn!(
                path = self.path,
                %error,
                "document recovery persistence degraded"
            );
        }
    }

    #[cfg(test)]
    pub(crate) async fn persist_recovery(self: &Arc<Self>, workspace: &Arc<Workspace>) {
        let _io = self.io_lock.lock().await;
        if let Err(error) = self.persist_record(workspace).await {
            tracing::warn!(
                path = self.path,
                %error,
                "document recovery persistence degraded"
            );
        }
    }

    /// Take this session's io lock, for as long as the caller, or a blocking
    /// job it hands the guard to, keeps the guard.
    async fn lock_io(&self) -> IoGuard {
        Arc::clone(&self.io_lock).lock_owned().await
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, DocState> {
        // Session state remains memory-safe after a panicking writer; recover
        // so cleanup and later requests continue from the state it left.
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    // Test-surface accessor; production code reads the atomic directly.
    #[cfg(test)]
    pub fn attach_count(&self) -> usize {
        self.attach_count.load(Ordering::Relaxed)
    }

    /// Swap the echo ring for one with a short TTL so tests can
    /// observe expiry without waiting through the production window.
    /// Discards existing entries; call before the writes under test.
    #[cfg(test)]
    fn test_set_disk_echo_ttl(&self, ttl: Duration) {
        self.lock_state().disk_echo = DiskEchoRing::with_ttls(ttl, ttl);
    }

    #[cfg(test)]
    fn test_age_disk_echo(&self, age: Duration) {
        self.lock_state().disk_echo.test_age_by(age);
    }

    /// Age the pending absence past CORROBORATE_AFTER so the next
    /// reconcile confirms the removal; for route-level tests that
    /// exercise the removed flow without sleeping.
    #[cfg(test)]
    pub(crate) fn test_backdate_pending_removal(&self) {
        let mut st = self.lock_state();
        let pending = st
            .session_state
            .removal_observation_mut()
            .expect("a pending removal to age");
        *pending = Instant::now()
            .checked_sub(CORROBORATE_AFTER + Duration::from_millis(50))
            .unwrap();
    }

    #[cfg(test)]
    pub(crate) fn test_force_conflict(&self, disk_text: String, stat: &FileStat) {
        self.apply_merge_outcome(disk_text, stat, MergeOutcome::Conflict);
    }

    #[cfg(test)]
    pub(crate) fn test_fail_after_preflight(&self) {
        self.fail_after_preflight.store(true, Ordering::Relaxed);
    }

    /// Current authority text plus the session CAS token, for the GET
    /// divert: a client about to attach sees exactly the bytes its
    /// snapshot will carry, under a token consistent with the session.
    #[cfg(test)]
    pub fn authority_view(&self) -> (String, Option<i64>) {
        let st = self.lock_state();
        (st.text.clone(), st.flushed_mtime_ns)
    }

    /// Atomic GET view: authority bytes and every piece of metadata
    /// the client must retain for a subsequent CAS write.
    pub(crate) fn http_read_view(&self) -> HttpReadView {
        let st = self.lock_state();
        HttpReadView {
            content: st.text.clone(),
            disk_mtime_ns: st.flushed_mtime_ns,
            authority_version: st.version,
            epoch: Some(self.epoch.clone()),
            disk_conflicted: st.session_state.conflict_disk_mtime_ns().is_some(),
            conflict_mtime_ns: st.session_state.conflict_disk_mtime_ns(),
            conflict_disk_side: st.session_state.conflict_disk_side(),
        }
    }

    /// Atomic PUT preflight view: authority, session token, and an
    /// outer conflict marker carrying the retained disk token.
    pub(crate) fn http_write_view(&self) -> HttpWriteView {
        let st = self.lock_state();
        HttpWriteView {
            disk_mtime_ns: st.flushed_mtime_ns,
            authority_version: st.version,
            epoch: Some(self.epoch.clone()),
            conflict_mtime_ns: st.session_state.conflict_disk_mtime_ns(),
            conflict_disk_side: st.session_state.conflict_disk_side(),
            write_budget: st.write_budget,
        }
    }

    /// The id of this session object; see the field.
    pub(crate) fn epoch(&self) -> &str {
        &self.epoch
    }

    /// Whether a PUT must stay on the session path. Only an explicitly
    /// removed session falls through so the classic path can recreate
    /// the file; a conflict remains session-owned even when the
    /// conflicting disk token is absent.
    pub(crate) fn diverts_http_write(&self) -> bool {
        !matches!(&self.lock_state().session_state, SessionState::Removed)
    }

    /// Session CAS token for the PUT divert's conflict check.
    #[cfg(test)]
    pub fn token(&self) -> Option<i64> {
        self.lock_state().flushed_mtime_ns
    }

    /// Replace the whole authority text as a synthetic update from
    /// `client_id`, diffed under the state lock within its budget. Fans like
    /// any edit and marks the session dirty; the caller decides when to
    /// flush.
    #[cfg(test)]
    pub fn apply_replace(&self, client_id: &str, new_text: &str) -> Result<(), ApplyError> {
        let mut st = self.lock_state();
        if new_text.len() as u64 > st.write_budget {
            return Err(ApplyError::DocTooLarge {
                bytes: new_text.len() as u64,
                limit: st.write_budget,
            });
        }
        if new_text != st.text {
            let changes = synthetic_changes(&st.text, new_text, client_id, DiffBudget::UnderLock);
            self.replace_locked(&mut st, client_id, new_text.to_string(), changes);
            st.mark_dirty();
            // No record holds this text until the write that follows records
            // it: a close in between keeps the session rather than let it go.
            st.recovery_pending = true;
        }
        Ok(())
    }

    /// Apply an HTTP replacement only while automatic persistence is
    /// permitted. Collaborative updates remain live during conflicts;
    /// PUT must instead direct the caller to explicit resolution
    /// without mutating authority.
    ///
    /// The update is diffed off the state lock against the authority the
    /// write's preconditions were checked on, and everything is checked
    /// again under the lock before it commits. A write that names the version
    /// it read is stale once an update lands while it diffs; one that names
    /// its base hash is judged by the text alone, as at its first look.
    ///
    /// A write that names no file token, the session holding no file time,
    /// is held against what its route found at the path
    /// ([`WritePreconditions::at_path`]), whatever else it names (its version
    /// alone, a base hash, the session's own text): over a regular file the
    /// session has not met it is refused ([`HttpReplaceOutcome::FileAtPath`]),
    /// and with nothing looked for it misses its precondition. Only no file
    /// lets it apply, and its flush then creates the file.
    ///
    /// The attach fence: a changed write that reached the server before the
    /// last attach answered with a snapshot is refused as stale, whatever
    /// object, version or base hash it names. It was sent before a page
    /// judged that snapshot, which may hold the same edit as unsent text:
    /// applied, the page's push of it would land a second time. A version
    /// does not tell such a write apart, since a new object counts from
    /// zero and one object's text can return to an earlier state, and a
    /// matching base hash says only that the snapshot's text is what the
    /// write was based on, which is exactly the doubling case. The write
    /// either is in the snapshot or never lands; a save made after the
    /// attach, from a tab that left live editing, arrived after it and is
    /// judged as any other. An arrival in the same clock tick as the attach
    /// counts as before it: a refusal costs a retry, a doubled edit does
    /// not undo itself.
    ///
    /// While the registry's `editors` are frozen nothing is applied, and the
    /// write is refused as frozen whether or not a close took the session
    /// meanwhile: a removal, a reset, an import or a close is between its
    /// look at this text and its close, or past the close and in its
    /// teardown, and a write taken now, here or judged again on the disk
    /// path, could land over the text the close wrote. Read under the state
    /// lock, as a push reads it, so a write that passed this before a
    /// holder took its share is in the text that holder's capture sees.
    ///
    /// A session a close took after the route looked it up, with no freeze
    /// held (the reaper's close), takes nothing
    /// ([`HttpReplaceOutcome::Closed`]): the route judges the write again by
    /// what holds the path now. Read under the state lock, under which every
    /// close sets `closed`, so a write applied before is in the text the
    /// close saw.
    ///
    /// Nor does a session that turned removed after the route looked it up
    /// ([`HttpReplaceOutcome::Removed`]), read under the same lock as the
    /// reconcile that removes it: the write goes to the disk path, where the
    /// path's lock orders it with any other write that recreates the file,
    /// and a write applied here would give the session text the file lacks
    /// while that other write publishes the path, or answer 200 over no file.
    pub(crate) async fn apply_http_replace(
        &self,
        client_id: &str,
        new_text: &str,
        preconditions: WritePreconditions,
        editors: &Freezes,
    ) -> Result<HttpReplaceOutcome, ApplyError> {
        // The body enters the authority as every other text does, its line
        // ends LF ([`normalize_lf`]): a CR would reach every page, and an
        // unchanged save that spells the lines with CRLF is the text itself.
        let normalized;
        let new_text = if new_text.contains('\r') {
            normalized = normalize_lf(new_text.to_owned());
            normalized.as_str()
        } else {
            new_text
        };
        let (version, authority) = {
            let st = self.lock_state();
            if let Some(refused) =
                self.http_replace_refusal(&st, new_text, &preconditions, editors)?
            {
                return Ok(refused);
            }
            if new_text == st.text {
                return Ok(HttpReplaceOutcome::Applied {
                    version: st.version,
                });
            }
            (st.version, st.text.clone())
        };
        let prepared = self
            .diff_off_lock(version, authority, new_text.to_owned(), client_id)
            .await;
        let mut st = self.lock_state();
        if let Some(refused) = self.http_replace_refusal(&st, new_text, &preconditions, editors)? {
            return Ok(refused);
        }
        if new_text == st.text {
            return Ok(HttpReplaceOutcome::Applied {
                version: st.version,
            });
        }
        let changes = match prepared {
            Some(prepared) if prepared.version == st.version => prepared.changes,
            // When the blocking task failed (it panicked, or the runtime is
            // shutting down), or when the version moved and the write still
            // passed above: only a base hash admits a write over another
            // version, and only while the text is back at that base, so this
            // diffs the text the write replaces.
            _ => synthetic_changes(&st.text, new_text, client_id, DiffBudget::UnderLock),
        };
        self.replace_locked(&mut st, client_id, new_text.to_owned(), changes);
        st.mark_dirty();
        // No record holds this text until the write that follows records
        // it: a close in between keeps the session rather than let it go.
        st.recovery_pending = true;
        Ok(HttpReplaceOutcome::Applied {
            version: st.version,
        })
    }

    /// The answer an HTTP replacement gets from the session as it stands
    /// without touching the authority: frozen editors, a close that took it,
    /// a removed file, a retained conflict, preconditions that do not hold,
    /// or a text past the write budget. None lets it apply.
    fn http_replace_refusal(
        &self,
        st: &DocState,
        new_text: &str,
        preconditions: &WritePreconditions,
        editors: &Freezes,
    ) -> Result<Option<HttpReplaceOutcome>, ApplyError> {
        if editors.held() {
            return Ok(Some(HttpReplaceOutcome::Frozen));
        }
        // A close took this session: it takes and writes nothing.
        if self.closed.load(Ordering::SeqCst) {
            return Ok(Some(HttpReplaceOutcome::Closed));
        }
        if matches!(st.session_state, SessionState::Removed) {
            return Ok(Some(HttpReplaceOutcome::Removed));
        }
        if let SessionState::Conflicted(conflict) = &st.session_state {
            return Ok(Some(HttpReplaceOutcome::Conflicted {
                disk_mtime_ns: conflict.disk_mtime_ns,
                disk_side: conflict.disk_side(),
            }));
        }
        let content_equal = new_text == st.text;
        let fenced = st
            .snapshot_fence
            .is_some_and(|at| preconditions.arrived.is_some_and(|arrived| arrived <= at));
        if fenced && !content_equal {
            return Ok(Some(HttpReplaceOutcome::Stale {
                current_version: st.version,
                disk_mtime_ns: st.flushed_mtime_ns,
            }));
        }
        // The authority text is LF already: its hash is the normalized one.
        let base_matches = preconditions
            .base_sha256
            .map(|base| chan_workspace::loaded_text_sha256(&st.text) == base);
        match check_write_preconditions_based(
            st.flushed_mtime_ns,
            Some(LiveAuthority {
                version: st.version,
                epoch: Some(&self.epoch),
            }),
            content_equal,
            base_matches,
            preconditions,
        ) {
            Ok(()) => {}
            Err(WritePreconditionError::Required) => {
                return Ok(Some(HttpReplaceOutcome::PreconditionRequired {
                    current_version: st.version,
                    disk_mtime_ns: st.flushed_mtime_ns,
                }));
            }
            Err(WritePreconditionError::Conflict) => {
                return Ok(Some(HttpReplaceOutcome::Stale {
                    current_version: st.version,
                    disk_mtime_ns: st.flushed_mtime_ns,
                }));
            }
        }
        // A session that holds no file time has not read whatever file is at
        // its path now, and a write that names no file token says nothing of
        // one, whatever else it names (a version, the base hash of this text,
        // this very text): such a write is held against what its route found
        // at the path under the path's lock.
        if st.flushed_mtime_ns.is_none() && !preconditions.names_a_file_token() {
            match preconditions.at_path {
                PathLook::NoFile => {}
                PathLook::File { mtime_ns } => {
                    return Ok(Some(HttpReplaceOutcome::FileAtPath {
                        current_version: st.version,
                        disk_mtime_ns: mtime_ns,
                    }));
                }
                PathLook::NotLooked => {
                    return Ok(Some(HttpReplaceOutcome::PreconditionRequired {
                        current_version: st.version,
                        disk_mtime_ns: None,
                    }));
                }
            }
        }
        if new_text.len() as u64 > st.write_budget {
            return Err(ApplyError::DocTooLarge {
                bytes: new_text.len() as u64,
                limit: st.write_budget,
            });
        }
        Ok(None)
    }

    /// Diff `new` against the authority text `authority` read at `version`
    /// on a blocking thread, so neither the state lock nor a runtime worker
    /// is held while it runs. None when the blocking task failed.
    async fn diff_off_lock(
        &self,
        version: u64,
        authority: String,
        new: String,
        client_id: &str,
    ) -> Option<Prepared> {
        let client_id = client_id.to_owned();
        let changes = tokio::task::spawn_blocking(move || {
            synthetic_changes(&authority, &new, &client_id, DiffBudget::OffLock)
        })
        .await
        .ok();
        #[cfg(test)]
        self.run_off_lock_probe();
        changes.map(|changes| Prepared { version, changes })
    }

    /// [`Self::diff_off_lock`] for a reload, whose caller holds `io_lock`:
    /// its job owns the guard `io` while it runs and answers it back.
    async fn diff_off_lock_held(
        &self,
        version: u64,
        authority: String,
        new: String,
        io: IoGuard,
    ) -> (Option<Prepared>, IoGuard) {
        let (changes, io) = self
            .off_lock_held(io, move || {
                synthetic_changes(&authority, &new, DISK_CLIENT, DiffBudget::OffLock)
            })
            .await;
        #[cfg(test)]
        self.run_off_lock_probe();
        (changes.map(|changes| Prepared { version, changes }), io)
    }

    /// Plan a disk fold on a blocking thread from the session as `key`,
    /// `authority` and `dirty_baseline` saw it, its job owning the caller's
    /// `io_lock` guard `io` while it runs and answering it back. None when
    /// the blocking task failed.
    async fn fold_off_lock(
        &self,
        key: FoldKey,
        authority: String,
        dirty_baseline: Option<String>,
        disk: String,
        io: IoGuard,
    ) -> (Option<PreparedFold>, IoGuard) {
        let (fold, io) = self
            .off_lock_held(io, move || {
                plan_disk_fold(
                    &authority,
                    &disk,
                    dirty_baseline.as_deref(),
                    DiffBudget::OffLock,
                    DiffBudget::OffLock,
                )
            })
            .await;
        #[cfg(test)]
        self.run_off_lock_probe();
        (fold.map(|fold| PreparedFold { key, fold }), io)
    }

    /// Run `job` on the blocking pool with this session's `io_lock` guard
    /// `io` owned by the job, as a flush's write job owns it, and answer the
    /// guard back: the lock is held for as long as the job runs, whether or
    /// not its caller is still there to wait for it. None when the job failed
    /// (it panicked, or a stopping runtime cancelled it before it ran); the
    /// guard went with it and is taken again.
    async fn off_lock_held<T: Send + 'static>(
        &self,
        io: IoGuard,
        job: impl FnOnce() -> T + Send + 'static,
    ) -> (Option<T>, IoGuard) {
        #[cfg(test)]
        let gate = self
            .off_lock_gate
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        let ran = tokio::task::spawn_blocking(move || {
            #[cfg(test)]
            if let Some(gate) = &gate {
                gate.hold();
            }
            let out = job();
            #[cfg(test)]
            if let Some(gate) = &gate {
                gate.landed();
            }
            (out, io)
        })
        .await;
        match ran {
            Ok((out, io)) => (Some(out), io),
            Err(_) => (None, self.lock_io().await),
        }
    }

    #[cfg(test)]
    fn run_off_lock_probe(&self) {
        let taken = self
            .off_lock_probe
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if let Some(mut probe) = taken {
            probe(self);
            *self
                .off_lock_probe
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = Some(probe);
        }
    }

    /// Commit `new_text` as a synthetic update under an already-held
    /// state lock: log `changes`, which turn the authority into it, fan
    /// them, bump the version. Leaves dirty/token handling to the caller
    /// (the `$disk` and `$http` paths differ there).
    fn replace_locked(
        &self,
        st: &mut DocState,
        client_id: &str,
        new_text: String,
        changes: ChangeSetJson,
    ) {
        let cost = changeset_cost(&changes) + client_id.len();
        let entry = Arc::new(LoggedUpdate {
            client_id: client_id.to_string(),
            changes,
            cost,
        });
        let frame = updates_frame(&self.epoch, st.version, std::iter::once(&entry));
        st.len16 = changes::utf16_len(&new_text);
        st.text = new_text;
        st.append_log(entry);
        st.fan(&frame);
    }

    /// Apply a result supplied by the deterministic three-way merge
    /// gate, diffed under the state lock within its budget.
    #[cfg(test)]
    fn apply_merge_outcome(&self, disk_text: String, stat: &FileStat, outcome: MergeOutcome) {
        let disk_verbatim = !disk_text.contains('\r');
        let disk_text = normalize_lf(disk_text);
        let mut st = self.lock_state();
        let merged = match outcome {
            MergeOutcome::Merged(text) => Some(MergedText::new(
                &st.text,
                normalize_lf(text),
                DiffBudget::UnderLock,
            )),
            MergeOutcome::Conflict => None,
        };
        self.apply_merge_outcome_locked(&mut st, disk_text, stat, disk_verbatim, merged);
    }

    /// Take `merged` (None is the conflict) for the disk text `disk_text`.
    /// `disk_verbatim` is whether `disk_text` is still byte-for-byte what the
    /// file holds; the normalization that produced it happens at the read, so
    /// the answer has to be carried in rather than guessed from the argument.
    fn apply_merge_outcome_locked(
        &self,
        st: &mut DocState,
        disk_text: String,
        stat: &FileStat,
        disk_verbatim: bool,
        merged: Option<MergedText>,
    ) {
        let disk_hash = content_hash(&disk_text);
        match merged {
            Some(MergedText { text, changes }) => {
                let dirty_since = st.session_state.dirty_since().unwrap_or_else(Instant::now);
                st.disk_echo.note_adopted(disk_hash);
                st.flushed_mtime_ns = stat.mtime_ns;
                st.flushed_size = stat.mtime_ns.map(|_| stat.size);
                if let Some(changes) = changes {
                    self.replace_locked(st, DISK_CLIENT, text, changes);
                }
                st.baseline = DurableBaseline {
                    content: disk_text,
                    content_hash: disk_hash,
                    mtime_ns: stat.mtime_ns,
                    authority_version: st.version,
                    verbatim: disk_verbatim,
                };
                st.write_budget = semantic_write_budget(Some(stat.size));
                let merged = if st.text == st.baseline.content {
                    SessionState::Clean
                } else {
                    SessionState::Dirty { since: dirty_since }
                };
                st.set_session_state(merged);
                st.flush_now = st.session_state.is_dirty();
                st.clear_flush_failures();
            }
            None => {
                DocSession::enter_conflict_locked(st, disk_hash, stat.mtime_ns);
            }
        }
    }

    fn enter_conflict_locked(st: &mut DocState, disk_version: u64, disk_mtime_ns: Option<i64>) {
        let baseline_version = st.baseline.content_hash;
        // The time of the disk side held where this enters the conflict the
        // session holds again, over the same side.
        let held_time = match &st.session_state {
            SessionState::Conflicted(conflict)
                if conflict.baseline_version == baseline_version
                    && conflict.disk_version == disk_version =>
            {
                Some(conflict.disk_mtime_ns)
            }
            _ => None,
        };
        let reentered = held_time.is_some();
        let id = match &st.session_state {
            SessionState::Conflicted(conflict) if reentered => conflict.id.clone(),
            _ => format!("doc-{}", NEXT_CONFLICT_ID.fetch_add(1, Ordering::Relaxed)),
        };
        let conflict = SessionConflict {
            id,
            baseline_version,
            disk_version,
            authority_version: st.version,
            disk_mtime_ns,
            pending: None,
        };
        // Announce entry, and every change of the retained side, its bytes
        // or its time, to every attachment: an overwrite names the side its
        // page was told. An identical re-entry has nothing new to say.
        let frame = (held_time != Some(disk_mtime_ns)).then(|| held_conflict_frame(&conflict));
        st.set_session_state(SessionState::Conflicted(conflict));
        st.flush_now = false;
        if let Some(frame) = frame {
            st.fan(&frame);
        }
    }

    /// Fold clean external disk content into the session. Dirty
    /// divergence runs a deterministic three-way merge from the
    /// durable baseline.
    ///
    /// The fold is planned off the state lock (the merge and the update's
    /// diff) and committed under it while the session still holds what it
    /// was planned from; otherwise it is planned again, and after
    /// `OFF_LOCK_ATTEMPTS` lost races it is planned under the lock: the merge
    /// within the budget off it, paid once, so edits that merge off the lock
    /// still merge, and the update's diff within the budget under it, past
    /// which the update is one span.
    ///
    /// It takes the caller's `io_lock` guard `io` and answers it back, so the
    /// lock is held throughout, every attempt included: each attempt's job
    /// owns the guard while it runs off the state lock.
    ///
    /// `disk_verbatim` says whether `disk_text` is byte-for-byte what the file
    /// holds. The reconciler normalizes at the read, so only the reader knows;
    /// a baseline stamped verbatim over LF-folded CRLF bytes makes the next CAS
    /// write compare an LF expectation against raw CRLF on disk, and that write
    /// is then refused on every tick forever.
    ///
    /// `corroborated` says whether the read has held unchanged for
    /// `CORROBORATE_AFTER`, as a dirty session's read has before it folds; a
    /// clean session's folds at once. A read that has not held merges into
    /// no dirty text: where the session has turned dirty, as it can while an
    /// attempt diffs, the read is recorded as an observation instead, and a
    /// later reconcile merges it once it has held.
    async fn merge_disk(
        &self,
        disk_text: String,
        stat: &FileStat,
        disk_verbatim: bool,
        corroborated: bool,
        mut io: IoGuard,
    ) -> IoGuard {
        let disk_text = normalize_lf(disk_text);
        let mut prepared: Option<PreparedFold> = None;
        let mut attempts = 0;
        loop {
            let (key, authority, dirty_baseline) = {
                let mut st = self.lock_state();
                let key = FoldKey::of(&st);
                if key.dirty && !corroborated && disk_text != st.text {
                    let hash = content_hash(&disk_text);
                    if !matches!(
                        st.session_state.content_observation(),
                        Some((pending_hash, pending_mtime, _))
                            if pending_hash == hash && pending_mtime == stat.mtime_ns
                    ) {
                        st.session_state.observe_content(hash, stat.mtime_ns);
                    }
                    return io;
                }
                let dirty_baseline = key.dirty.then_some(st.baseline.content.as_str());
                let fold = match prepared.take() {
                    _ if disk_text == st.text => Some(DiskFold::Adopt(None)),
                    Some(prepared) if prepared.key == key => Some(prepared.fold),
                    _ if attempts == OFF_LOCK_ATTEMPTS => Some(plan_disk_fold(
                        &st.text,
                        &disk_text,
                        dirty_baseline,
                        DiffBudget::OffLock,
                        DiffBudget::UnderLock,
                    )),
                    _ => None,
                };
                if let Some(fold) = fold {
                    self.commit_disk_fold(&mut st, disk_text, stat, disk_verbatim, fold);
                    return io;
                }
                let dirty_baseline = dirty_baseline.map(str::to_owned);
                (key, st.text.clone(), dirty_baseline)
            };
            let (next, back) = self
                .fold_off_lock(key, authority, dirty_baseline, disk_text.clone(), io)
                .await;
            (prepared, io) = (next, back);
            attempts += 1;
        }
    }

    /// [`Self::merge_disk`] with this session's io lock taken first, as every
    /// caller holds it, and let go after.
    #[cfg(test)]
    async fn merge_disk_now(
        &self,
        disk_text: String,
        stat: &FileStat,
        disk_verbatim: bool,
        corroborated: bool,
    ) {
        let io = self.lock_io().await;
        drop(
            self.merge_disk(disk_text, stat, disk_verbatim, corroborated, io)
                .await,
        );
    }

    fn commit_disk_fold(
        &self,
        st: &mut DocState,
        disk_text: String,
        stat: &FileStat,
        disk_verbatim: bool,
        fold: DiskFold,
    ) {
        let changes = match fold {
            DiskFold::Adopt(changes) => changes,
            DiskFold::Merged(merged) => {
                self.apply_merge_outcome_locked(st, disk_text, stat, disk_verbatim, Some(merged));
                return;
            }
            DiskFold::Conflict => {
                self.apply_merge_outcome_locked(st, disk_text, stat, disk_verbatim, None);
                return;
            }
        };
        // Adopted disk content joins the echo ring: a stale read
        // serving these bytes again is not a fresh external edit.
        let disk_hash = content_hash(&disk_text);
        st.disk_echo.note_adopted(disk_hash);
        if let Some(changes) = changes {
            self.replace_locked(st, DISK_CLIENT, disk_text.clone(), changes);
        }
        st.flushed_mtime_ns = stat.mtime_ns;
        st.flushed_size = stat.mtime_ns.map(|_| stat.size);
        st.baseline = DurableBaseline {
            content: disk_text,
            content_hash: disk_hash,
            mtime_ns: stat.mtime_ns,
            authority_version: st.version,
            verbatim: disk_verbatim,
        };
        st.write_budget = semantic_write_budget(Some(stat.size));
        st.set_session_state(SessionState::Clean);
        st.clear_flush_failures();
    }

    /// The file vanished from disk. Forget the token, stop the flush
    /// clock (a deliberate delete is never resurrected: the session takes
    /// no edit until a file is back at the path, which folds it back in),
    /// and tell every client.
    fn mark_removed(&self) {
        let mut st = self.lock_state();
        if st.session_state.is_dirty() {
            Self::enter_conflict_locked(&mut st, content_hash(REMOVED_DISK_MARKER), None);
            return;
        }
        Self::removed_locked(&mut st);
    }

    /// The removal of a session that holds no text its file lacks: what
    /// [`Self::mark_removed`] does to a clean session, and a move to each
    /// session whose file it took away.
    fn removed_locked(st: &mut DocState) {
        st.flushed_mtime_ns = None;
        st.flushed_size = None;
        st.write_budget = TEXT_WRITE_LIMIT;
        st.set_session_state(SessionState::Removed);
        st.flush_now = false;
        // Nothing to write is left, so no write is failing.
        st.clear_flush_failures();
        st.fan(&serialize(&ServerFrame::Removed));
    }

    /// Force the authority to adopt the CURRENT on-disk content: the
    /// explicit "reload from disk", valid in every session state. A
    /// retained conflict resolves in favor of the live disk (never the
    /// capture, which may lag further external writes), unflushed
    /// authority edits are discarded, and the baseline re-roots at the
    /// adopted read. A vanished file routes into the removed flow when
    /// a conflict retained a removal; any other unreadable disk leaves
    /// the session untouched and answers that the reload failed, for an
    /// honest error. While `editors` is frozen the session takes nothing, as
    /// it takes no push or classic write then.
    ///
    /// The reload takes the disk only while the session holds what the
    /// person chose over (`chosen`), judged under the state lock where the
    /// reload commits: an edit that reached the session after the choice
    /// (another window's push, or one a page sent after giving up on its
    /// request) makes it [`Resolution::Stale`], with nothing discarded.
    ///
    /// A reload that resolves records the state it leaves (a clean or a
    /// removed session's record removed) before it lets go of `io_lock`,
    /// which the reaper must take: a session the reload left clean is never
    /// reaped with the record of its conflict still in the store.
    pub(crate) async fn reload_from_disk(
        self: &Arc<Self>,
        workspace: &Arc<Workspace>,
        editors: &Freezes,
        chosen: &ChosenOver,
    ) -> Resolution {
        let io = self.lock_io().await;
        let (resolution, _io) = self.reload_locked(workspace, editors, chosen, io).await;
        if resolution == Resolution::Resolved {
            #[cfg(test)]
            self.wait_at_resolve_gate().await;
            if let Err(error) = self.persist_record(workspace).await {
                tracing::warn!(error = %error, path = %self.path, "persist document recovery failed");
            }
        }
        resolution
    }

    /// [`Self::reload_from_disk`] with the caller's `io_lock` guard `io`,
    /// answered back.
    async fn reload_locked(
        self: &Arc<Self>,
        workspace: &Arc<Workspace>,
        editors: &Freezes,
        chosen: &ChosenOver,
        mut io: IoGuard,
    ) -> (Resolution, IoGuard) {
        let ws = Arc::clone(workspace);
        let path = self.path.clone();
        let read = tokio::task::spawn_blocking(move || ws.read_text_with_stat(&path)).await;
        let Ok(read) = read else {
            return (Resolution::Failed, io);
        };
        let (disk_text, disk_stat) = match read {
            Ok(read) => read,
            Err(_) => {
                let ws = Arc::clone(workspace);
                let probe_path = self.path.clone();
                // `try_exists`, not `exists`: an unreachable mount must not
                // read as "absent" on a path that tears session state down.
                let exists =
                    tokio::task::spawn_blocking(move || ws.try_exists(&probe_path).unwrap_or(true))
                        .await
                        .unwrap_or(true);
                if exists {
                    // Present but unreadable (non-UTF-8, oversized):
                    // nothing safe to adopt.
                    return (Resolution::Failed, io);
                }
                let mut st = self.lock_state();
                if editors.held() {
                    return (Resolution::Frozen, io);
                }
                // A close took this session: it takes and writes nothing.
                if self.closed.load(Ordering::SeqCst) {
                    return (Resolution::Closed, io);
                }
                if chosen.passed_by(st.version, Some(self.epoch())) {
                    return (Resolution::Stale, io);
                }
                let was_conflicted = matches!(st.session_state, SessionState::Conflicted(_));
                st.flushed_mtime_ns = None;
                st.flushed_size = None;
                st.write_budget = TEXT_WRITE_LIMIT;
                st.set_session_state(SessionState::Removed);
                st.flush_now = false;
                st.clear_flush_failures();
                if was_conflicted {
                    let frame = ended_conflict_frame(None);
                    st.fan(&frame);
                }
                st.fan(&serialize(&ServerFrame::Removed));
                return (Resolution::Resolved, io);
            }
        };
        let disk_verbatim = !disk_text.contains('\r');
        let disk_text = normalize_lf(disk_text);
        // The update is diffed off the state lock and committed while the
        // authority is still the text it was diffed against; otherwise it is
        // diffed again, and after `OFF_LOCK_ATTEMPTS` lost races under the
        // lock within the budget the lock allows.
        let mut prepared: Option<Prepared> = None;
        let mut attempts = 0;
        loop {
            let (version, authority) = {
                let mut st = self.lock_state();
                if editors.held() {
                    return (Resolution::Frozen, io);
                }
                // A close took this session: it takes and writes nothing.
                if self.closed.load(Ordering::SeqCst) {
                    return (Resolution::Closed, io);
                }
                if chosen.passed_by(st.version, Some(self.epoch())) {
                    return (Resolution::Stale, io);
                }
                if disk_text == st.text {
                    self.commit_reload_locked(&mut st, disk_text, &disk_stat, disk_verbatim, None);
                    return (Resolution::Resolved, io);
                }
                let changes = match prepared.take() {
                    Some(prepared) if prepared.version == st.version => Some(prepared.changes),
                    _ if attempts == OFF_LOCK_ATTEMPTS => Some(synthetic_changes(
                        &st.text,
                        &disk_text,
                        DISK_CLIENT,
                        DiffBudget::UnderLock,
                    )),
                    _ => None,
                };
                if let Some(changes) = changes {
                    self.commit_reload_locked(
                        &mut st,
                        disk_text,
                        &disk_stat,
                        disk_verbatim,
                        Some(changes),
                    );
                    return (Resolution::Resolved, io);
                }
                (st.version, st.text.clone())
            };
            let (next, back) = self
                .diff_off_lock_held(version, authority, disk_text.clone(), io)
                .await;
            (prepared, io) = (next, back);
            attempts += 1;
        }
    }

    /// The rest of a reload, under the state lock: log `changes`, which turn
    /// the authority into the disk text (None when it already is that text),
    /// re-root the baseline at the disk text, leave the session clean and
    /// tell every attachment.
    fn commit_reload_locked(
        &self,
        st: &mut DocState,
        disk_text: String,
        disk_stat: &FileStat,
        disk_verbatim: bool,
        changes: Option<ChangeSetJson>,
    ) {
        let disk_hash = content_hash(&disk_text);
        let was_conflicted = matches!(st.session_state, SessionState::Conflicted(_));
        let changed = changes.is_some();
        if let Some(changes) = changes {
            self.replace_locked(st, DISK_CLIENT, disk_text.clone(), changes);
        }
        st.disk_echo.note_adopted(disk_hash);
        st.flushed_mtime_ns = disk_stat.mtime_ns;
        st.flushed_size = disk_stat.mtime_ns.map(|_| disk_stat.size);
        st.baseline = DurableBaseline {
            content: disk_text,
            content_hash: disk_hash,
            mtime_ns: disk_stat.mtime_ns,
            authority_version: st.version,
            verbatim: disk_verbatim,
        };
        st.write_budget = semantic_write_budget(Some(disk_stat.size));
        st.set_session_state(SessionState::Clean);
        st.flush_now = false;
        st.clear_flush_failures();
        if was_conflicted {
            let frame = ended_conflict_frame(disk_stat.mtime_ns);
            st.fan(&frame);
        }
        if changed {
            // The $disk update already carried the content; the flush
            // frame lands the clean state and the adopted CAS token.
            let frame = flush_frame(st);
            st.fan(&frame);
        } else {
            let frame = snapshot_frame(self, st);
            st.fan(&frame);
        }
    }

    /// Resolve a conflict in favor of the live authority. The
    /// retained disk token becomes the CAS expectation, the existing
    /// flush path writes safely, and a successful commit re-broadcasts
    /// the current authority.
    ///
    /// A write that fails resolves nothing, a write conflict with a file
    /// changed again since included: the session is conflicted again over
    /// the disk side it held, at the version its text is at, its pages are
    /// told so, and its record says so, unless the failed write met a newer
    /// conflict or the file's removal, which the session then holds instead.
    /// While `editors` is frozen, and once a close took the session, the
    /// session takes nothing, and so it does where it no longer holds what the
    /// person chose over (`chosen`, [`Resolution::Stale`]): a version it has
    /// passed, another object, or, where the request names the disk side it
    /// was shown, a file another program wrote, removed or created since.
    pub(crate) async fn overwrite_conflict(
        self: &Arc<Self>,
        workspace: &Arc<Workspace>,
        self_writes: &SelfWrites,
        editors: &Freezes,
        chosen: &ChosenOver,
    ) -> Resolution {
        let io = self.lock_io().await;
        // Under the io lock, which every reconcile takes, so the conflict
        // takes no other disk side between the look and the write.
        let found = look_at_disk(workspace, &self.path, document_disk_hash).await;
        let (conflict, flushed_mtime_ns, flushed_size, verbatim) = {
            let mut st = self.lock_state();
            if editors.held() {
                return Resolution::Frozen;
            }
            // A close took this session: it takes and writes nothing.
            if self.closed.load(Ordering::SeqCst) {
                return Resolution::Closed;
            }
            let held = match &st.session_state {
                SessionState::Conflicted(conflict) => Some(conflict),
                _ => None,
            };
            if chosen.passed_by(st.version, Some(self.epoch()))
                || !chosen.finds(found.as_ref(), held)
            {
                return Resolution::Stale;
            }
            if !matches!(st.session_state, SessionState::Conflicted(_)) {
                return Resolution::Failed;
            }
            let SessionState::Conflicted(conflict) = st.set_session_state(SessionState::Dirty {
                since: Instant::now(),
            }) else {
                unreachable!("the session was seen in conflict under its state lock");
            };
            let kept = (st.flushed_mtime_ns, st.flushed_size, st.baseline.verbatim);
            st.flushed_mtime_ns = conflict.disk_mtime_ns;
            st.flushed_size = None;
            // Keep-mine overwrites the disk side the conflict holds, not the
            // baseline: the forced flush writes over the file only while it
            // holds the bytes the look found there, at that side's time.
            st.baseline.verbatim = false;
            st.overwrite_over = found.and_then(|found| found.text);
            st.flush_now = true;
            let frame = ended_conflict_frame(conflict.disk_mtime_ns);
            st.fan(&frame);
            (conflict, kept.0, kept.1, kept.2)
        };
        let (written, _io) = flush_session_locked(self, workspace, self_writes, io).await;
        if !written {
            let mut st = self.lock_state();
            // Dirty still, or observing the disk the failed write met (a
            // write conflict reconciles first): the session holds this
            // conflict's text over the disk side it chose against.
            if matches!(
                st.session_state,
                SessionState::Dirty { .. }
                    | SessionState::Observing {
                        dirty_since: Some(_),
                        ..
                    }
            ) {
                let frame = held_conflict_frame(&conflict);
                st.flushed_mtime_ns = flushed_mtime_ns;
                st.flushed_size = flushed_size;
                st.baseline.verbatim = verbatim;
                // Pushes during the write moved the text on; the conflict
                // holds the text as it is now, as a push in a conflict moves
                // it, so its record names the version its text is at.
                let mut conflict = conflict;
                conflict.authority_version = st.version;
                st.set_session_state(SessionState::Conflicted(conflict));
                st.flush_now = false;
                st.fan(&frame);
            }
        }
        if let Err(error) = self.persist_record(workspace).await {
            tracing::warn!(error = %error, path = %self.path, "persist document recovery failed");
        }
        if !written {
            return Resolution::Failed;
        }
        let st = self.lock_state();
        let frame = snapshot_frame(self, &st);
        st.fan(&frame);
        Resolution::Resolved
    }

    /// First half of a flush: capture the text and token under the
    /// lock. Returns None when there is nothing to flush. Clears
    /// `flush_now` either way.
    fn begin_flush(&self) -> Option<FlushJob> {
        let mut st = self.lock_state();
        st.flush_now = false;
        // An overwrite's bytes are its own flush's alone, written or not.
        let overwrite_over = st.overwrite_over.take();
        st.session_state.dirty_since()?;
        st.flush_epoch_version = st.version;
        // The baseline names the bytes last committed to or adopted
        // from disk, and is what makes a matching mtime verifiable.
        // Only offer it while it is byte-for-byte the file and its
        // token still agrees with the session's: the reconcile echo
        // path adopts a fresh token without moving the baseline, and
        // claiming stale bytes are on disk would manufacture a
        // conflict out of nothing.
        let expected_disk = overwrite_over.or_else(|| {
            (st.baseline.verbatim && st.baseline.mtime_ns == st.flushed_mtime_ns)
                .then(|| st.baseline.content.clone())
        });
        Some(FlushJob {
            text: st.text.clone(),
            expected_mtime_ns: st.flushed_mtime_ns,
            expected_disk,
            epoch: st.version,
        })
    }

    /// Second half of a successful flush: adopt the fresh token, note
    /// the flushed content in the echo ring, clear dirty only if no
    /// edit landed while the write was in flight, and fan the flush
    /// state.
    fn finish_flush(&self, epoch: u64, stat: &FileStat, content: &str) {
        let mut st = self.lock_state();
        st.flushed_mtime_ns = stat.mtime_ns;
        st.flushed_size = stat.mtime_ns.map(|_| stat.size);
        let flushed_hash = content_hash(content);
        st.disk_echo.note_written(flushed_hash);
        st.clear_flush_failures();
        st.baseline = DurableBaseline {
            content: content.to_string(),
            content_hash: flushed_hash,
            mtime_ns: stat.mtime_ns,
            authority_version: epoch,
            // We wrote exactly these bytes.
            verbatim: true,
        };
        st.write_budget = semantic_write_budget(Some(stat.size));
        if st.version == epoch {
            st.clear_after_flush();
        }
        let frame = flush_frame(&st);
        st.fan(&frame);
    }

    /// A flush did not reach the disk. Every attachment hears it now, from
    /// the first failure: a page that waits on its save, or that thinks its
    /// text written, learns at once that the file lacks it. The error is
    /// kept for attaches until a flush or an adopted disk state clears it.
    fn note_flush_failure(&self, message: String) {
        let mut st = self.lock_state();
        st.flush_failures += 1;
        st.fan(&flush_error_frame(&message));
        st.last_flush_error = Some(message);
    }

    /// Whether the session's text is not settled on disk: dirty, or held
    /// in a conflict.
    fn holds_unwritten_text(&self) -> bool {
        self.lock_state().session_state.is_dirty()
    }

    /// Whether the file this session held is gone and the session holds no
    /// text it lacks: the state in which it takes no edit, lets a classic
    /// write recreate the file and serves no read.
    pub(crate) fn is_removed(&self) -> bool {
        matches!(self.lock_state().session_state, SessionState::Removed)
    }

    /// The baseline hash of the conflict the session holds, if it holds one.
    fn conflict_baseline(&self) -> Option<u64> {
        match &self.lock_state().session_state {
            SessionState::Conflicted(conflict) => Some(conflict.baseline_version),
            _ => None,
        }
    }
}

/// The flush frame that reports a write that did not reach the disk.
fn flush_error_frame(message: &str) -> String {
    serialize(&ServerFrame::Flush {
        dirty: true,
        mtime_ns: None,
        size: None,
        error: Some(message.to_string()),
    })
}

/// What a conflicted session's flush says: it writes nothing until the
/// conflict is resolved.
const CONFLICT_FLUSH_ERROR: &str =
    "the file changed on disk and conflicts with this text; nothing is written until the conflict is resolved";

/// What `close_all` says of a session whose text it could not write.
const CLOSED_UNWRITTEN_ERROR: &str =
    "the document session closed before its text was written to the file";

/// What `close_all` says of a session it keeps open, its text in neither
/// its file nor its record.
const KEPT_UNWRITTEN_ERROR: &str =
    "the text is not written to the file and no recovery copy holds it; the session stays open";

/// What a socket says at the end of its shutdown grace of a session whose
/// close has not reached it and whose text its file does not hold: nothing
/// told the page whether the server kept that text. At the process's exit.
const UNCONFIRMED_AT_SHUTDOWN_ERROR: &str = "the server shut down before it could say whether \
     this text reached its file or a recovery copy: it may be lost on the server, and this page \
     may hold the only copy; copy it out to keep it";

/// [`UNCONFIRMED_AT_SHUTDOWN_ERROR`] at a close of the workspace (a
/// turn-off, a removal), where the server lives on.
const UNCONFIRMED_AT_CLOSE_ERROR: &str = "the workspace closed before the server could say \
     whether this text reached its file or a recovery copy: it may be lost on the server, and \
     this page may hold the only copy; copy it out to keep it";

/// What a shutdown's close says of a session whose text reached neither its
/// file nor its record, before `closed`: the server lets it go, and the page
/// holds the only copy.
const LOST_UNWRITTEN_ERROR: &str = "the workspace closed before this text reached its file or a \
     recovery copy: the text is lost on the server, and this page holds the only copy; copy it \
     out to keep it";

/// [`LOST_UNWRITTEN_ERROR`] at the process's exit (a restart, an upgrade, a
/// quit), where the workspace is not closed and the page dials again.
const LOST_AT_EXIT_ERROR: &str = "the server shut down before this text reached its file or a \
     recovery copy: the text is lost on the server, and this page holds the only copy; copy it \
     out to keep it";

struct FlushJob {
    text: String,
    expected_mtime_ns: Option<i64>,
    /// The bytes the session believes are on disk, when it can vouch
    /// for them; the CAS verifies a matching mtime against these.
    expected_disk: Option<String>,
    epoch: u64,
}

impl DocAttachHandle {
    /// The flush error a socket sends its page at the end of its shutdown
    /// grace when the session's close has not reached it: `None` while the
    /// file holds the session's text, else words that say the text may be
    /// lost on the server, since nothing told the page that it is kept, and
    /// that say what stopped: the server, at an exit, or the workspace, at a
    /// close.
    pub(crate) fn unconfirmed_at_shutdown(&self, stop: StopKind) -> Option<String> {
        let st = self.session.lock_state();
        st.session_state.is_dirty().then(|| {
            flush_error_frame(match stop {
                StopKind::Exit => UNCONFIRMED_AT_SHUTDOWN_ERROR,
                StopKind::Close => UNCONFIRMED_AT_CLOSE_ERROR,
            })
        })
    }

    #[cfg(test)]
    pub fn attach_id(&self) -> u64 {
        self.attach_id
    }

    #[cfg(test)]
    pub fn session(&self) -> &Arc<DocSession> {
        &self.session
    }

    /// The per-attachment frame stream, taken once by the socket pump.
    /// Every frame is a complete serialized `ServerFrame`.
    pub fn take_frames(&mut self) -> mpsc::UnboundedReceiver<String> {
        self.frames.take().expect("doc attach frames taken twice")
    }

    /// Version-gated batch push. A base-version mismatch is answered
    /// with `push-stale` on this attachment's own stream and returns
    /// Ok. On success the committed updates fan to every attachment
    /// (sender included), then `push-ok` to the sender, both enqueued
    /// under the same lock. An Err means the route should answer an
    /// `error` frame and drop this attachment; the authority text is
    /// untouched (the batch is all-or-nothing).
    ///
    /// `epoch` is the id of the session object the client read
    /// `base_version` from, when it names one. Another object's id is
    /// refused before the version is read: an equal number of two objects
    /// is a coincidence, not a base. So is every push into a session in the
    /// removed state ([`PushError::Removed`]), and every push while a move
    /// holds the session ([`PushError::Moving`]).
    pub fn push(
        &self,
        base_version: u64,
        epoch: Option<&str>,
        updates: Vec<UpdateJson>,
    ) -> Result<(), PushError> {
        // The changes are already grammar-checked (UpdateJson carries a
        // typed ChangeSetJson from frame decode); only the reserved
        // synthetic-participant ids are ours to police.
        for update in &updates {
            if update.client_id.starts_with(RESERVED_CLIENT_PREFIX) {
                return Err(PushError::ReservedClientId(update.client_id.clone()));
            }
        }

        let mut st = self.session.lock_state();
        if self.session.closed.load(Ordering::Relaxed) {
            return Err(PushError::Closed);
        }
        if self.registry.freezes.held() {
            return Err(PushError::Resetting);
        }
        if epoch.is_some_and(|named| named != self.session.epoch) {
            return Err(PushError::WrongEpoch);
        }
        // A move holds the session: the page dials again, and its attach
        // waits for the move and meets the session it left.
        if st.move_mark.is_some() {
            return Err(PushError::Moving);
        }
        // A removed session takes no edit, whatever version the push names:
        // a stale answer would have the page rebase and send it again into
        // the same refusal.
        if matches!(st.session_state, SessionState::Removed) {
            return Err(PushError::Removed);
        }
        if st.version != base_version {
            let frame = serialize(&ServerFrame::PushStale {
                version: st.version,
                epoch: self.session.epoch.clone(),
            });
            st.send_to(self.attach_id, frame);
            return Ok(());
        }

        // All-or-nothing: apply the whole batch against locals; only
        // then commit.
        let mut applied: Option<Applied> = None;
        for update in &updates {
            let (text, len16) = match &applied {
                Some(a) => (a.text.as_str(), a.len16),
                None => (st.text.as_str(), st.len16),
            };
            applied = Some(changes::apply_with_limit(
                text,
                len16,
                &update.changes,
                st.write_budget,
            )?);
        }

        if let Some(a) = applied {
            let base = st.version;
            st.text = a.text;
            st.len16 = a.len16;
            let entries: Vec<Arc<LoggedUpdate>> = updates
                .into_iter()
                .map(|update| {
                    let cost = changeset_cost(&update.changes) + update.client_id.len();
                    Arc::new(LoggedUpdate {
                        client_id: update.client_id,
                        changes: update.changes,
                        cost,
                    })
                })
                .collect();
            let frame = updates_frame(&self.session.epoch, base, entries.iter());
            for entry in entries {
                st.append_log(entry);
            }
            st.mark_dirty();
            st.recovery_pending = true;
            st.fan(&frame);
        }
        let ok = serialize(&ServerFrame::PushOk {
            version: st.version,
            epoch: self.session.epoch.clone(),
        });
        st.send_to(self.attach_id, ok);
        Ok(())
    }

    /// Explicit catch-up: inside the log answers the missing updates,
    /// outside it answers a fresh snapshot; at the current version
    /// answers nothing. A version named with another object's id is
    /// outside this object's log whatever the number, as on a resume; one
    /// named with no id is read as this object's, the one the pulling
    /// socket is attached to, where a resume would answer a snapshot.
    pub fn pull(&self, version: u64, epoch: Option<&str>) {
        let st = self.session.lock_state();
        let same_object = epoch.is_none_or(|named| named == self.session.epoch);
        if same_object && version >= st.log_base && version <= st.version {
            if version < st.version {
                let frame = updates_frame(
                    &self.session.epoch,
                    version,
                    st.log.iter().skip((version - st.log_base) as usize),
                );
                st.send_to(self.attach_id, frame);
            }
        } else {
            let frame = snapshot_frame(&self.session, &st);
            st.send_to(self.attach_id, frame);
        }
    }

    /// Selection moved: clamp to the document, stamp the current
    /// version, store for future snapshots, and fan to the OTHER
    /// attachments (the owner knows its own selection).
    pub fn cursor(&self, anchor: u64, head: u64) {
        let mut st = self.session.lock_state();
        let Some(window_id) = st
            .attaches
            .get(&self.attach_id)
            .map(|s| s.window_id.clone())
        else {
            return;
        };
        let anchor = anchor.min(st.len16);
        let head = head.min(st.len16);
        let version = st.version;
        st.cursors.insert(
            self.attach_id,
            CursorPos {
                window_id: window_id.clone(),
                anchor,
                head,
                version,
            },
        );
        let frame = serialize(&ServerFrame::Cursor {
            id: self.attach_id,
            w: window_id,
            anchor,
            head,
            version,
        });
        st.fan_except(self.attach_id, &frame);
    }
}

impl Drop for DocAttachHandle {
    fn drop(&mut self) {
        let mut st = self.session.lock_state();
        st.attaches.remove(&self.attach_id);
        if st.cursors.remove(&self.attach_id).is_some() {
            let frame = serialize(&ServerFrame::CursorGone { id: self.attach_id });
            st.fan(&frame);
        }
        let last = st.attaches.is_empty();
        if last && !self.session.closed.load(Ordering::Relaxed) {
            self.session
                .detached_at
                .store(now_unix_millis(), Ordering::Relaxed);
            st.flush_now = true;
        }
        drop(st);
        self.session.attach_count.fetch_sub(1, Ordering::Relaxed);
        if last {
            self.registry.flush_wake.notify_one();
        }
    }
}

impl Default for DocRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// What a session for a path is built from: its recovery record, when it
/// has one, and the disk.
struct Seed {
    disk: Option<(String, FileStat)>,
    /// The marker and token of a file present but unreadable as text, read
    /// only beside a record (without one, that file refuses the attach).
    unreadable_disk: Option<(u64, Option<i64>)>,
    recovery: Option<RecoveryRecord>,
}

/// Read the disk for a session of `path` beside its `recovery` record: the
/// seeding read of an attach and of the open-time loader. Blocking.
fn seed_read(
    ws: &Workspace,
    path: &str,
    recovery: Option<RecoveryRecord>,
) -> Result<Seed, ChanError> {
    // Beside a record, a path through a file where a directory was names a
    // gone file, as the loader judges it, so the record's text is held.
    let classified = if recovery.is_some() {
        recovery::classify_recorded_file(ws, path)?
    } else {
        ws.classify_workspace_path(path)?
    };
    let (disk, unreadable_disk) = match classified {
        WorkspacePath::Missing => (None, None),
        WorkspacePath::Regular(stat) | WorkspacePath::Directory(stat) => {
            match ws.read_text_with_stat(path) {
                Ok(read) => (Some(read), None),
                Err(error) if recovery.is_some() => (
                    None,
                    Some((unreadable_disk_hash(&stat, &error), stat.mtime_ns)),
                ),
                Err(error) => return Err(error),
            }
        }
        WorkspacePath::Special(kind) if recovery.is_some() => {
            let marker = format!("{UNREADABLE_DISK_MARKER}:special:{kind:?}");
            (None, Some((content_hash(&marker), None)))
        }
        WorkspacePath::Special(_) => {
            return Err(ChanError::Io(
                "document session source is not a regular file".into(),
            ));
        }
    };
    Ok(Seed {
        disk,
        unreadable_disk,
        recovery,
    })
}

/// The session a first attach of `path` builds from its `seed`: from its
/// recovery record, merged with the disk as the live path merges, or from
/// the disk. Blocking.
fn build_attached(path: &str, seed: Seed) -> Result<DocSession, AttachError> {
    match seed {
        Seed {
            recovery: Some(record),
            disk,
            unreadable_disk,
        } => DocSession::from_recovery(path, disk, unreadable_disk, record)
            .map_err(AttachError::Task),
        Seed {
            recovery: None,
            disk: Some((text, stat)),
            ..
        } => {
            let session = DocSession::new(path, normalize_lf(text), &stat);
            // A session whose record could never be written would hold
            // acknowledged text no restart can recover.
            if !session.record_fits() {
                return Err(AttachError::RecordTooLarge);
            }
            Ok(session)
        }
        Seed {
            recovery: None,
            disk: None,
            ..
        } => Err(AttachError::Workspace(ChanError::NotFound(format!(
            "not found: {path}"
        )))),
    }
}

/// Leave `changes` to the document at `path` of `workspace` confirmed and
/// recorded but not written, as a process that ended before its flush leaves
/// them, and return where the record is: a record no session of the caller
/// holds.
#[cfg(test)]
pub(crate) async fn leave_dirty_record_in(
    workspace: &Arc<Workspace>,
    path: &str,
    changes: serde_json::Value,
) -> std::path::PathBuf {
    let before = Arc::new(DocRegistry::new());
    let mut page = before
        .attach(workspace, path, "w-before", None)
        .await
        .unwrap();
    let _frames = page.take_frames();
    page.push(
        0,
        None,
        vec![UpdateJson {
            client_id: "c1".into(),
            changes: serde_json::from_value(changes).unwrap(),
        }],
    )
    .unwrap();
    before.flush_pass(workspace, &SelfWrites::new()).await;
    let record = workspace
        .paths()
        .editor_sessions
        .join(format!("v1/documents/{path}.json"));
    assert!(record.is_file(), "the record was left");
    record
}

/// Remove a record the open-time loader found settled; a failure is logged
/// and the record is swept at a later open.
pub(crate) fn sweep_record(workspace: &Workspace, kind: RecoveryKind, path: &str) {
    if let Err(error) = recovery::remove(workspace, kind, path) {
        tracing::warn!(path, ?kind, %error, "sweeping a settled recovery record failed");
    }
}

impl DocRegistry {
    pub fn new() -> Self {
        Self::with_path_locks(Arc::default())
    }

    /// A registry that builds its sessions under the tenant's `path_locks`,
    /// shared with the drawing registry and the files route.
    pub(crate) fn with_path_locks(path_locks: Arc<PathLocks>) -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            flush_wake: Notify::new(),
            next_attach_id: AtomicU64::new(1),
            freezes: Arc::default(),
            path_locks,
            notices: Mutex::new(Vec::new()),
            #[cfg(test)]
            build_gate: Mutex::new(None),
            #[cfg(test)]
            read_gate: Mutex::new(None),
        }
    }

    /// Hold the next first attach once it holds its path's lock, before its
    /// disk read.
    #[cfg(test)]
    pub(crate) fn test_hold_next_read(&self, gate: RecordGate) {
        *self
            .read_gate
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(gate);
    }

    #[cfg(test)]
    async fn wait_at_read_gate(&self) {
        let gate = self
            .read_gate
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if let Some(gate) = gate {
            let _ = gate.entered.send(());
            let _ = gate.release.await;
        }
    }

    /// Hold the next first attach between its disk read and its insert.
    #[cfg(test)]
    pub(crate) fn test_hold_next_build(&self, gate: RecordGate) {
        *self
            .build_gate
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(gate);
    }

    #[cfg(test)]
    async fn wait_at_build_gate(&self) {
        let gate = self
            .build_gate
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if let Some(gate) = gate {
            let _ = gate.entered.send(());
            let _ = gate.release.await;
        }
    }

    /// The per-path locks this registry builds sessions under.
    pub(crate) fn path_locks(&self) -> &Arc<PathLocks> {
        &self.path_locks
    }

    /// Refuse every push, and every classic write a session would take,
    /// until the returned share of the freeze drops; other holders' shares
    /// are untouched by its end. A push and a classic write read the freeze
    /// under their session's state lock, so once this returns, a capture
    /// that takes that lock has seen every change that will land.
    pub(crate) fn freeze(&self) -> FreezeHold {
        self.freezes.hold()
    }

    /// The registry's freeze, for a classic write to read under its
    /// session's state lock ([`DocSession::apply_http_replace`]).
    pub(crate) fn freezes(&self) -> &Freezes {
        &self.freezes
    }

    /// What the open-time loads recovered as a conflict or a draft, while
    /// it holds: a conflict's notice ends with the conflict it tells of.
    pub(crate) fn recovery_notices(&self) -> Vec<RecoveryNotice> {
        let mut kept = self
            .notices
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        kept.retain(|kept| {
            kept.holds(|path| {
                self.get(path)
                    .and_then(|session| session.conflict_baseline())
            })
        });
        kept.iter().map(|kept| kept.notice.clone()).collect()
    }

    /// [`Self::recovery_notices`], after a look on the disk of `workspace`
    /// at what each tells of: a notice whose draft or set-aside record is
    /// gone ends. Blocking.
    pub(crate) fn recovery_notices_on_disk(&self, workspace: &Workspace) -> Vec<RecoveryNotice> {
        crate::collab_sessions::notices_still_there(
            &self.notices,
            self.recovery_notices(),
            workspace,
        )
    }

    #[cfg(test)]
    pub(crate) fn test_note_recovery(&self, notice: RecoveryNotice) {
        self.notices
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(KeptNotice::of(notice));
    }

    /// Forget the notices: their records and drafts were wiped.
    pub(crate) fn clear_recovery_notices(&self) {
        self.notices
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clear();
    }

    fn lock_sessions(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<DocSession>>> {
        // A poisoned registry still contains memory-safe session entries;
        // recover so cleanup and later requests continue from that state.
        self.sessions
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// The live session for a path, if any (the GET/PUT diverts and
    /// the reconciler key on this).
    pub fn get(&self, path: &str) -> Option<Arc<DocSession>> {
        self.lock_sessions()
            .get(path)
            .filter(|s| !s.closed.load(Ordering::Relaxed))
            .cloned()
    }

    fn sessions_snapshot(&self) -> Vec<Arc<DocSession>> {
        self.lock_sessions().values().cloned().collect()
    }

    /// Attach to the session for `path`, creating it from disk on the
    /// first attachment. The returned handle's frame stream already
    /// carries the catch-up: a full `snapshot`, or, for a usable
    /// `resume`, the incremental `updates` plus current
    /// cursors and flush state. Enqueued under the same lock that
    /// registers the attachment, so no update can slip in between.
    pub async fn attach(
        self: &Arc<Self>,
        workspace: &Arc<Workspace>,
        path: &str,
        window_id: &str,
        resume: Option<Resume<'_>>,
    ) -> Result<DocAttachHandle, AttachError> {
        // The registry and the path locks key on one spelling of a path, the
        // one every route and the loader use.
        let path =
            &chan_workspace::fs_ops::rel_path_text(&chan_workspace::fs_ops::validate_rel(path)?);
        loop {
            // Fast path: live session. A removed one is attached to only
            // under the path's lock, once the disk has been looked at.
            {
                let sessions = self.lock_sessions();
                if let Some(session) = sessions.get(path).filter(|session| !session.is_removed()) {
                    if let Some(handle) = self.register_attach(session.clone(), window_id, resume) {
                        return Ok(handle);
                    }
                    // Closed but not yet removed: fall through and
                    // seed a replacement.
                }
            }

            // First attach: the path's lock from before the disk read
            // through the insert, so a classic write on the disk path
            // either lands before this read or meets this session at its
            // last check. The read itself runs outside every other lock (it
            // enforces the editable-text gate, valid UTF-8, and the size
            // cap).
            let _path = self.path_locks.lock(path).await;
            let removed = self
                .lock_sessions()
                .get(path)
                .filter(|session| session.is_removed())
                .cloned();
            if let Some(session) = removed {
                // A file back at a removed session's path (Save here, another
                // program) that the watcher has not told the session of yet:
                // it folds in now, as the reconciler folds it, so the page
                // gets the file and never the text the session let go, nor
                // `removed`. The classic write that put it there holds this
                // lock through its rename, so it is on disk by now.
                if file_is_back(workspace, path).await {
                    reconcile_session(&session, workspace).await;
                }
            }
            {
                let sessions = self.lock_sessions();
                if let Some(session) = sessions.get(path) {
                    if let Some(handle) = self.register_attach(session.clone(), window_id, resume) {
                        return Ok(handle);
                    }
                }
            }
            #[cfg(test)]
            self.wait_at_read_gate().await;
            let ws = Arc::clone(workspace);
            let read_path = path.to_string();
            // The session is built where the disk was read, on the pool: a
            // record's merge with the disk and the record's size check are
            // bounded, not cheap, and a worker of the runtime serves sockets.
            let (built, set_aside) = tokio::task::spawn_blocking(move || {
                let (recovery, set_aside) =
                    recovery::load(&ws, RecoveryKind::Document, &read_path)?;
                let seed = seed_read(&ws, &read_path, recovery)?;
                Ok::<_, ChanError>((build_attached(&read_path, seed), set_aside))
            })
            .await
            .map_err(|e| AttachError::Task(e.to_string()))??;
            if let Some(aside) = set_aside {
                self.keep_notices(vec![KeptNotice::of(aside.notice())]);
            }
            let session = built?;
            #[cfg(test)]
            self.wait_at_build_gate().await;

            let mut sessions = self.lock_sessions();
            match sessions.get(path) {
                Some(existing) if !existing.closed.load(Ordering::Relaxed) => {
                    let session = existing.clone();
                    if let Some(handle) = self.register_attach(session, window_id, resume) {
                        return Ok(handle);
                    }
                    // Raced a close between the lookups; start over.
                }
                _ => {
                    let session = Arc::new(session);
                    sessions.insert(path.to_string(), session.clone());
                    let handle = self
                        .register_attach(session, window_id, resume)
                        .expect("fresh session cannot be closed under the map lock");
                    return Ok(handle);
                }
            }
        }
    }

    /// The load every open makes ([`Self::load_recoveries_with`] and
    /// [`GoneFiles::Draft`]).
    #[cfg(test)]
    pub(crate) async fn load_recoveries(&self, workspace: &Arc<Workspace>) {
        self.load_recoveries_with(workspace, GoneFiles::Draft).await;
    }

    /// Load every document record a previous process left, before the
    /// workspace serves a request: at startup and at every reinstall of the
    /// workspace cell, keeping the text of a record whose file is gone as a
    /// draft ([`GoneFiles::Draft`]), and at an Everything reset, leaving such
    /// a record where it is ([`GoneFiles::Leave`]).
    ///
    /// A path that already has a session is skipped: that session owns the
    /// record. Each other record is handled under its path's lock. A clean or
    /// removed record, and an older release's skipped marker, is removed. A
    /// dirty or conflicted one becomes a detached session (`detached_at`
    /// stamped, so the reaper and the flusher treat it as any other), built
    /// as `from_recovery` settles it, and the flusher's next tick writes or
    /// removes its record for that state; one that settles clean is not
    /// kept. A dirty or conflicted record whose file is confirmed gone
    /// becomes a draft and is removed, so the text is kept where the person
    /// sees it and a new file at the path starts clean (a path that runs
    /// through a file where a directory was is a file that is gone too), or
    /// with [`GoneFiles::Leave`] stays where it is; a directory or a special
    /// file at the path is not a gone file, and the record loads in conflict
    /// with it. A record the reader cannot use, by what it holds, is set
    /// aside ([`recovery::set_aside`]). One the read fails on for an I/O
    /// error, one whose file cannot be looked at (a mount that does not
    /// answer, a directory the process may not search), and one in a
    /// directory of the store that cannot be listed, is left for a later
    /// open. Recoveries that became a conflict or a draft, and every
    /// record set aside, are added to [`Self::recovery_notices`].
    ///
    /// Each path's lock is awaited without a thread, and only then is that
    /// record's filesystem work (its read, its file's, a draft, a removal) a
    /// job of the blocking pool: an attach that holds the path while its own
    /// read waits for a thread of the pool gets one, and the load goes on
    /// once the attach let the path go, finding its session.
    pub(crate) async fn load_recoveries_with(&self, workspace: &Arc<Workspace>, gone: GoneFiles) {
        let listed = Arc::clone(workspace);
        let paths = match tokio::task::spawn_blocking(move || {
            recovery::list(&listed, RecoveryKind::Document)
        })
        .await
        {
            Ok(Ok(paths)) => paths,
            Ok(Err(error)) => {
                tracing::warn!(%error, "listing document recovery records failed");
                Vec::new()
            }
            Err(error) => {
                tracing::warn!(%error, "listing document recovery records failed");
                Vec::new()
            }
        };
        let mut notices = Vec::new();
        for path in paths {
            if self.get(&path).is_some() {
                continue;
            }
            let _path = self.path_locks.lock(&path).await;
            if self.get(&path).is_some() {
                continue;
            }
            let (loading, at) = (Arc::clone(workspace), path.clone());
            let loaded =
                match tokio::task::spawn_blocking(move || load_recovery(&loading, &at, gone)).await
                {
                    Ok(loaded) => loaded,
                    Err(error) => {
                        tracing::warn!(path, %error, "loading a document recovery record failed");
                        continue;
                    }
                };
            if let Some(session) = loaded.session {
                self.lock_sessions().insert(path, Arc::new(session));
            }
            notices.extend(loaded.notice);
        }
        let looked_at = Arc::clone(workspace);
        if let Ok(unusable) = tokio::task::spawn_blocking(move || {
            recovery::unusable(&looked_at, RecoveryKind::Document)
        })
        .await
        {
            notices.extend(unusable.iter().map(|aside| KeptNotice::of(aside.notice())));
        }
        self.keep_notices(notices);
    }

    fn keep_notices(&self, notices: Vec<KeptNotice>) {
        keep_notices(
            &mut self
                .notices
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
            notices,
        );
    }

    /// Register an attachment on `session` and enqueue its catch-up.
    /// None when the session is closed (caller retries against the
    /// map). Callers hold the registry map lock, which is what makes
    /// the closed check race-free against the reaper and `close_all`.
    ///
    /// A resume is answered incrementally only inside the log and only when
    /// it names this object: a version named with another object's id, or
    /// with none, gets the snapshot. A version read from another object can
    /// sit inside this one's log and name text this object never held, as a
    /// page of the previous release, which names no object, holds one from
    /// before a restart; that page takes a snapshot as it takes any. An
    /// incremental answer opens with an `updates` frame even when it has
    /// nothing to catch up on, so the client reads the object's id before
    /// it sends anything.
    fn register_attach(
        self: &Arc<Self>,
        session: Arc<DocSession>,
        window_id: &str,
        resume: Option<Resume<'_>>,
    ) -> Option<DocAttachHandle> {
        let attach_id = self.next_attach_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::unbounded_channel();
        let mut st = session.lock_state();
        if session.closed.load(Ordering::Relaxed) {
            return None;
        }
        let incremental = resume.filter(|resume| {
            resume.epoch == Some(session.epoch.as_str())
                && resume.version >= st.log_base
                && resume.version <= st.version
        });
        match incremental {
            Some(Resume { version: v, .. }) => {
                let frame = updates_frame(
                    &session.epoch,
                    v,
                    st.log.iter().skip((v - st.log_base) as usize),
                );
                let _ = tx.send(frame);
                for (id, c) in &st.cursors {
                    let _ = tx.send(serialize(&ServerFrame::Cursor {
                        id: *id,
                        w: c.window_id.clone(),
                        anchor: c.anchor,
                        head: c.head,
                        version: c.version,
                    }));
                }
                // Conflict transitions bump no version and fan only to
                // the attachments of that moment, so the incremental
                // path must restate the current conflict state or a
                // reconnect across a transition re-arms the silent
                // black hole (missed entry) or wedges the banner on
                // (missed exit).
                let _ = tx.send(match &st.session_state {
                    SessionState::Conflicted(conflict) => held_conflict_frame(conflict),
                    _ => ended_conflict_frame(None),
                });
                let _ = tx.send(flush_frame(&st));
            }
            None => {
                let _ = tx.send(snapshot_frame(&session, &st));
                st.snapshot_fence = Some(Instant::now());
            }
        }
        // A failed write and a removal are states, not events: a page that
        // attaches or resumes after the frame that announced one hears it
        // again here, after its catch-up.
        if let Some(error) = &st.last_flush_error {
            let _ = tx.send(flush_error_frame(error));
        }
        if matches!(st.session_state, SessionState::Removed) {
            let _ = tx.send(serialize(&ServerFrame::Removed));
        }
        st.attaches.insert(
            attach_id,
            AttachSink {
                outbox: tx,
                window_id: window_id.to_string(),
            },
        );
        drop(st);
        session.attach_count.fetch_add(1, Ordering::Relaxed);
        session.detached_at.store(0, Ordering::Relaxed);
        Some(DocAttachHandle {
            registry: Arc::clone(self),
            session,
            attach_id,
            frames: Some(rx),
        })
    }

    /// One flusher sweep: flush every session that is due (debounce
    /// elapsed or flush requested).
    pub async fn flush_pass(&self, workspace: &Arc<Workspace>, self_writes: &SelfWrites) {
        for session in self.sessions_snapshot() {
            let (due, recovery_pending) = {
                let st = session.lock_state();
                (
                    st.flush_now
                        || st
                            .session_state
                            .dirty_since()
                            .is_some_and(|since| since.elapsed() >= DOC_FLUSH_DEBOUNCE),
                    st.recovery_pending,
                )
            };
            if due {
                flush_session(&session, workspace, self_writes).await;
            } else if recovery_pending {
                session.persist_pending_recovery(workspace).await;
            }
        }
    }

    /// Drop sessions that have been fully detached past the grace
    /// window and hold nothing unflushed. Marks them closed under the
    /// map lock so a concurrent attach either finds them gone or sees
    /// the closed flag and reseeds.
    ///
    /// A session whose `io_lock` or record lock is held (a flush, a
    /// reconcile or a record write in flight) is left for a later pass:
    /// `closed` is set with both locks held, so no record write of the
    /// session lands after its close. So is one whose record does not yet
    /// say its state (`recovery_pending`: a change of state whose own record
    /// step has not run, its caller dropped before it included, or a
    /// removal that failed): a closed session writes no record, and the one
    /// it would leave would bring back text the person chose against.
    pub fn reap_pass(&self) {
        let now = now_unix_millis();
        let mut sessions = self.lock_sessions();
        sessions.retain(|_, session| {
            let st = session.lock_state();
            let detached_at = session.detached_at.load(Ordering::Relaxed);
            let reap = st.attaches.is_empty()
                && !st.session_state.is_dirty()
                && !st.recovery_pending
                && detached_at > 0
                && now.saturating_sub(detached_at) >= DOC_DETACH_GRACE.as_millis() as i64;
            if !reap {
                return true;
            }
            let (Ok(_io), Ok(_record)) =
                (session.io_lock.try_lock(), session.record_lock.try_lock())
            else {
                return true;
            };
            session.closed.store(true, Ordering::SeqCst);
            false
        });
    }

    /// Registry-initiated close of a tenant that lives on (a storage reset,
    /// an import): write every session's record, then flush what can be
    /// flushed, tell every attachment `closed`, and drop the sessions. Pass
    /// the pre-swap workspace on reset so dirty sessions land on disk first.
    ///
    /// The registry is frozen for the whole close, so no push and no
    /// classic write lands between the close's look at a session's text and
    /// its end, whoever else holds or lets go of the freeze meanwhile.
    ///
    /// The records come first, every session's before any file is written,
    /// so a write to the workspace that stalls or fails keeps no session's
    /// text from its record. A session whose text did not reach the file
    /// tells its attachments so before `closed`, with the flush's error or,
    /// when there was no workspace to flush to, with a sentence of its own,
    /// and its record stays for the next open. A session whose text reached
    /// neither its file nor its record (both writes failed, or no workspace
    /// to write a record to) is kept open in the registry, with its
    /// attachments, and told so: a close never lets go of text it could not
    /// keep. The answer names both.
    pub async fn close_all(
        &self,
        reason: &'static str,
        workspace: Option<&Arc<Workspace>>,
        self_writes: &SelfWrites,
    ) -> ClosedSessions {
        self.close_sessions(reason, workspace, self_writes, CloseEnd::Keep)
            .await
    }

    /// The close of a tenant that is shutting down, for good or to be torn
    /// down (a process exit, a turn-off, a removal): as [`close_all`], but a
    /// session whose text reached neither its file nor its record cannot be
    /// kept, since nothing of the tenant outlives this. Every attachment of
    /// such a session is told that its text is lost on the server, so the
    /// page knows it holds the only copy; the answer names it as lost. A
    /// turn-off and a removal refuse before this while any text is in
    /// neither, unless the removal discards it.
    ///
    /// `stop` says what the shutdown is to the pages. At a close for good
    /// ([`StopKind::Close`]) every attachment then hears `closed`, which ends
    /// its page's live editing. At the process's exit ([`StopKind::Exit`]) it
    /// does not: the outbox ends after the last frame, and the page dials
    /// again once the server is back.
    ///
    /// Its caller writes the record of every session of both kinds first,
    /// with both registries frozen ([`RecordsFirst`] at a drain, the route's
    /// own step at a refill beside a stop), so this writes no record before
    /// it writes a file.
    ///
    /// [`RecordsFirst`]: crate::collab_sessions::RecordsFirst
    ///
    /// [`close_all`]: Self::close_all
    pub async fn close_all_at_shutdown(
        &self,
        workspace: Option<&Arc<Workspace>>,
        self_writes: &SelfWrites,
        stop: StopKind,
    ) -> ClosedSessions {
        let end = match stop {
            StopKind::Close => CloseEnd::ForGood,
            StopKind::Exit => CloseEnd::Exit,
        };
        self.close_sessions("shutdown", workspace, self_writes, end)
            .await
    }

    /// The body of both closes; `end` says whether a session whose text
    /// reached neither its file nor its record is kept open or let go with
    /// its loss told, whether the close writes every record first or its
    /// caller did, as a shutdown's does, and whether the pages hear `closed`.
    async fn close_sessions(
        &self,
        reason: &'static str,
        workspace: Option<&Arc<Workspace>>,
        self_writes: &SelfWrites,
        end: CloseEnd,
    ) -> ClosedSessions {
        let keep = end == CloseEnd::Keep;
        let _frozen = self.freeze();
        let sessions = self.sessions_snapshot();
        // A shutdown's caller wrote every session's record of both kinds
        // before it.
        if keep {
            if let Some(ws) = workspace {
                record_each(&sessions, ws).await;
            }
        }
        let mut closed = ClosedSessions::default();
        for session in sessions {
            let failures_before = session.lock_state().flush_failures;
            let (recorded, _io) =
                flush_and_record(&session, workspace, self_writes, session.lock_io().await).await;
            // `closed` is set under the record lock, after the close's last
            // record write: a record write of the session that was waiting
            // for the lock finds it closed and writes nothing.
            let _record = session.record_lock.lock().await;
            let mut st = session.lock_state();
            let unwritten = st.session_state.is_dirty();
            let unrecorded = unwritten && (!recorded || st.recovery_pending);
            if unrecorded && !keep {
                st.fan(&flush_error_frame(if end == CloseEnd::Exit {
                    LOST_AT_EXIT_ERROR
                } else {
                    LOST_UNWRITTEN_ERROR
                }));
                closed.lost.push(session.path.clone());
            } else if unwritten && st.flush_failures == failures_before {
                // A flush that failed has said why; one that stopped short of
                // the disk without a failure, or never ran, says it here.
                let error = if unrecorded {
                    KEPT_UNWRITTEN_ERROR
                } else {
                    CLOSED_UNWRITTEN_ERROR
                };
                st.fan(&flush_error_frame(error));
            }
            if unrecorded && keep {
                closed.kept.push(session.path.clone());
                continue;
            }
            if unwritten && !unrecorded {
                closed.unwritten.push(session.path.clone());
            }
            session.closed.store(true, Ordering::SeqCst);
            if end != CloseEnd::Exit {
                st.fan(&serialize(&ServerFrame::Closed { reason }));
            }
            st.attaches.clear();
            st.cursors.clear();
            drop(st);
            let mut map = self.lock_sessions();
            if map
                .get(&session.path)
                .is_some_and(|live| Arc::ptr_eq(live, &session))
            {
                map.remove(&session.path);
            }
        }
        closed.unwritten.sort();
        closed.kept.sort();
        closed.lost.sort();
        closed
    }

    /// Write or remove every session's record for its state now, before any
    /// file is written: the first step of a removal's or a turn-off's hold,
    /// taken for documents and drawings both before either kind is flushed,
    /// so a write to the workspace that stalls keeps no session of either
    /// kind from its record.
    pub(crate) async fn record_all(&self, workspace: &Arc<Workspace>) {
        record_each(&self.sessions_snapshot(), workspace).await;
    }

    /// Flush every session and write or remove its record for the state the
    /// flush leaves, closing none, and return the paths whose text reached
    /// neither its file nor its record. What a removal or a turn-off asks
    /// before it closes anything, once [`record_all`](Self::record_all) has
    /// run for both kinds, with every push and classic write refused and the
    /// workspace's cell held, so the answer stands until the close: text the
    /// close would let go refuses it while every session is still open. With
    /// no workspace, a session holding unwritten text reached its record only
    /// if the last record write held its state.
    pub(crate) async fn flush_and_record_all(
        &self,
        workspace: Option<&Arc<Workspace>>,
        self_writes: &SelfWrites,
    ) -> Vec<String> {
        let mut unrecorded = Vec::new();
        for session in self.sessions_snapshot() {
            let (recorded, _io) =
                flush_and_record(&session, workspace, self_writes, session.lock_io().await).await;
            let st = session.lock_state();
            if st.session_state.is_dirty() && (!recorded || st.recovery_pending) {
                unrecorded.push(session.path.clone());
            }
        }
        unrecorded.sort();
        unrecorded
    }

    /// Flush every session now, closing none: what a reset that wipes the
    /// records asks first. Returns the paths whose text is still not on
    /// disk (a failed write, or a conflict), which such a reset refuses on.
    pub async fn flush_all(
        &self,
        workspace: &Arc<Workspace>,
        self_writes: &SelfWrites,
    ) -> Vec<String> {
        let mut unwritten = Vec::new();
        for session in self.sessions_snapshot() {
            session.lock_state().flush_now = true;
            flush_session(&session, workspace, self_writes).await;
            if session.holds_unwritten_text() {
                unwritten.push(session.path.clone());
            }
        }
        unwritten.sort();
        unwritten
    }

    /// The paths of the live sessions at `at` or under it as a folder: those
    /// a move of `at` takes.
    pub(crate) fn paths_at_or_under(&self, at: &str) -> Vec<String> {
        self.lock_sessions()
            .iter()
            .filter(|(path, session)| {
                !session.closed.load(Ordering::Relaxed)
                    && crate::collab_sessions::at_or_under(path, at)
            })
            .map(|(path, _)| path.clone())
            .collect()
    }

    /// Flush the live session at `path` now, closing none, as
    /// [`flush_all`](Self::flush_all) flushes each, and say whether its text
    /// is still not on disk: a write that failed, or text taken after it. A
    /// session in a conflict holds text its file lacks and writes nothing, so
    /// it is not asked to write, which would tell its pages of a failed write
    /// nobody asked them for.
    pub(crate) async fn flush_path(
        &self,
        path: &str,
        workspace: &Arc<Workspace>,
        self_writes: &SelfWrites,
    ) -> bool {
        let Some(session) = self.get(path) else {
            return false;
        };
        if session.conflict_baseline().is_some() {
            return true;
        }
        session.lock_state().flush_now = true;
        flush_session(&session, workspace, self_writes).await;
        session.holds_unwritten_text()
    }

    /// Write the live session at `path` for a move of its file, under the
    /// session's io lock, until it holds no text its file lacks, and mark it
    /// removed in the same look at its state. A push takes no lock the move
    /// holds, so one read after the mark is refused `moving` and stays
    /// unsent in its page, which dials again and meets the session once the
    /// move settles it, and one read before it is in the file the move
    /// takes. The answer's [`Leaving`] keeps the io lock, so no reconcile
    /// reads the disk into the session until the move settles it. A session
    /// in a conflict is not asked to write, as [`Self::flush_path`] says.
    pub(crate) async fn write_for_move(
        &self,
        path: &str,
        workspace: &Arc<Workspace>,
        self_writes: &SelfWrites,
    ) -> MoveWrite {
        let Some(session) = self.get(path) else {
            return MoveWrite::Nothing;
        };
        if session.conflict_baseline().is_some() {
            return MoveWrite::Unwritten;
        }
        let mut io = session.lock_io().await;
        let mut rounds = 0;
        let written = loop {
            rounds += 1;
            session.lock_state().flush_now = true;
            let durable;
            (durable, io) = flush_session_locked(&session, workspace, self_writes, io).await;
            let mut st = session.lock_state();
            if session.closed.load(Ordering::SeqCst)
                || matches!(st.session_state, SessionState::Removed)
            {
                break MoveWrite::Nothing;
            }
            if durable && !st.session_state.is_dirty() {
                let left = st.set_session_state(SessionState::Removed);
                st.move_mark = Some(left);
                break MoveWrite::Leaving(Leaving {
                    session: Arc::clone(&session),
                    _io: io,
                });
            }
            // A write that failed, or met a conflict, keeps text from the
            // file; an edit taken after the write's capture is written in
            // another round, as a close writes it.
            if !durable || rounds == CLOSE_WRITE_ROUNDS {
                break MoveWrite::Unwritten;
            }
        };
        if let Err(error) = session.persist_record(workspace).await {
            tracing::warn!(error = %error, path = %session.path, "persist document recovery failed");
        }
        written
    }

    /// Route one raw watcher event into the affected session, if any.
    /// Every path-bearing event reconciles stat-first, `Removed`
    /// included: the flusher's atomic temp+rename surfaces a watcher
    /// `Removed` for the flushed path on every write, so absence must
    /// be confirmed against the disk (reconcile_session's exists probe)
    /// before a session routes into the removed flow. A rename
    /// reconciles both keys: the vacated source stats absent and lands
    /// in removed, the destination merges as a modify.
    pub async fn reconcile_event(&self, workspace: &Arc<Workspace>, event: WatchEvent) {
        match event.kind {
            WatchKind::Created | WatchKind::Modified | WatchKind::Removed => {
                if let Some(session) = event.path.as_deref().and_then(|p| self.get(p)) {
                    reconcile_session(&session, workspace).await;
                }
            }
            WatchKind::Renamed => {
                if let Some(session) = event.path.as_deref().and_then(|p| self.get(p)) {
                    reconcile_session(&session, workspace).await;
                }
                if let Some(session) = event.to.as_deref().and_then(|p| self.get(p)) {
                    reconcile_session(&session, workspace).await;
                }
            }
            WatchKind::ProviderError => self.reconcile_all(workspace).await,
        }
    }

    /// Stat-and-reconcile every live session; the answer to a lagged
    /// or unreliable watch stream.
    pub async fn reconcile_all(&self, workspace: &Arc<Workspace>) {
        for session in self.sessions_snapshot() {
            reconcile_session(&session, workspace).await;
        }
    }

    /// Re-observe sessions holding an uncorroborated disk observation
    /// (a pending fold or a pending removal). Runs on the flusher tick
    /// so a stable observation settles within roughly CORROBORATE_AFTER
    /// plus one tick, without the reconciler ever sleeping.
    pub async fn reconcile_pending(&self, workspace: &Arc<Workspace>) {
        for session in self.sessions_snapshot() {
            let pending = {
                let st = session.lock_state();
                st.session_state.has_observation()
            };
            if pending {
                reconcile_session(&session, workspace).await;
            }
        }
    }
}

/// What a move's write of the live session at a path left
/// ([`DocRegistry::write_for_move`]).
pub(crate) enum MoveWrite {
    /// No live session is there, or it is closed or already removed: the
    /// move takes nothing of it.
    Nothing,
    /// The session still holds text its file lacks: the move must not go
    /// ahead.
    Unwritten,
    /// The session's text is in its file, and the session is marked removed
    /// until the move settles it.
    Leaving(Leaving),
}

/// A session a move of its file wrote and marked removed, with its io lock,
/// until the move settles it once its rename is done or has failed. Marked,
/// it takes no push (refused `moving`) and no classic write and serves no
/// read, and its pages are told nothing until the move settles it.
///
/// Dropped unsettled (a move's job that never ran, or panicked), it takes
/// its mark back: the session is as it was, and the watcher's report of its
/// path settles it as any change on disk.
pub(crate) struct Leaving {
    session: Arc<DocSession>,
    _io: IoGuard,
}

impl Leaving {
    /// The path of the session's file.
    pub(crate) fn path(&self) -> &str {
        &self.session.path
    }

    /// The move is done with the file. `gone` says no file is at the
    /// session's path any more: the session stays removed, with no conflict
    /// and no record, and tells its pages so. Otherwise the file is still
    /// there (the rename failed), and the session is as it was before the
    /// mark, its pages told nothing.
    pub(crate) fn settle(self, gone: bool) {
        let mut st = self.session.lock_state();
        if let Some(left) = st.move_mark.take() {
            st.set_session_state(left);
            if gone {
                DocSession::removed_locked(&mut st);
            }
        }
    }
}

impl Drop for Leaving {
    fn drop(&mut self) {
        let mut st = self.session.lock_state();
        if let Some(left) = st.move_mark.take() {
            st.set_session_state(left);
        }
    }
}

/// What the load of one record keeps: the session it became, if any, and
/// what the person is told of it.
#[derive(Default)]
struct LoadedRecovery {
    session: Option<DocSession>,
    notice: Option<KeptNotice>,
}

impl LoadedRecovery {
    fn told(notice: KeptNotice) -> Self {
        Self {
            session: None,
            notice: Some(notice),
        }
    }
}

/// [`DocRegistry::load_recoveries_with`] for one path, under its lock, on the
/// blocking pool: the record's and its file's reads, a draft for a gone file,
/// a settled record's removal. The session it builds is the caller's to
/// insert, under the same lock.
fn load_recovery(workspace: &Arc<Workspace>, path: &str, gone: GoneFiles) -> LoadedRecovery {
    let record = match recovery::read(workspace, RecoveryKind::Document, path) {
        Ok(recovery::Stored::Record(record)) => record,
        Ok(recovery::Stored::Skipped) => {
            sweep_record(workspace, RecoveryKind::Document, path);
            return LoadedRecovery::default();
        }
        Ok(recovery::Stored::Missing) => return LoadedRecovery::default(),
        Ok(recovery::Stored::Unusable(error)) => {
            let reason = error.to_string();
            if let Err(error) =
                recovery::set_aside(workspace, RecoveryKind::Document, path, &reason)
            {
                tracing::warn!(
                    path,
                    %error,
                    "setting aside an unusable document recovery record failed; left"
                );
            }
            return LoadedRecovery::default();
        }
        Ok(recovery::Stored::Unreadable(error)) => {
            tracing::warn!(
                path,
                %error,
                "a document recovery record cannot be read; left for a later open"
            );
            return LoadedRecovery::default();
        }
        Err(error) => {
            tracing::warn!(path, %error, "reading a document recovery record failed");
            return LoadedRecovery::default();
        }
    };
    if matches!(
        record.lifecycle,
        RecoveryState::Clean | RecoveryState::Removed
    ) {
        sweep_record(workspace, RecoveryKind::Document, path);
        return LoadedRecovery::default();
    }
    // Only a file the workspace confirms missing, or whose path runs
    // through a file where a directory was, frees its path into a draft.
    // One that cannot be looked at keeps its record for a later open; a
    // directory or a special file at the path loads in conflict with it,
    // as an attach would build it.
    match recovery::classify_recorded_file(workspace, path) {
        Err(error) => {
            tracing::warn!(
                path,
                %error,
                "the file of a document recovery record cannot be checked; record kept"
            );
            return LoadedRecovery::default();
        }
        Ok(WorkspacePath::Missing) if gone == GoneFiles::Leave => {
            tracing::info!(
                path,
                "the file of a document recovery record is gone; record left for an open \
                 that keeps it as a draft"
            );
            return LoadedRecovery::default();
        }
        Ok(WorkspacePath::Missing) => match recovery::keep_as_draft(workspace, &record) {
            Ok(draft) => return LoadedRecovery::told(KeptNotice::of(draft)),
            // No draft to hold the text: the session holds it, in
            // conflict with the missing file, as an attach would build it.
            Err(error) => tracing::warn!(
                path,
                %error,
                "keeping a recovered document as a draft failed; loading it in conflict"
            ),
        },
        Ok(_) => {}
    }
    let seed = match seed_read(workspace, path, Some(record)) {
        Ok(seed) => seed,
        Err(error) => {
            tracing::warn!(path, %error, "reading a recovered document failed; record kept");
            return LoadedRecovery::default();
        }
    };
    let record = seed.recovery.expect("the record was read");
    let session = match DocSession::from_recovery(path, seed.disk, seed.unreadable_disk, record) {
        Ok(session) => session,
        Err(error) => {
            tracing::warn!(path, %error, "a document recovery record does not load; kept");
            return LoadedRecovery::default();
        }
    };
    let settled = match &session.lock_state().session_state {
        SessionState::Clean => None,
        SessionState::Conflicted(conflict) => Some(Some(conflict.baseline_version)),
        _ => Some(None),
    };
    let Some(conflict_baseline) = settled else {
        sweep_record(workspace, RecoveryKind::Document, path);
        return LoadedRecovery::default();
    };
    session
        .detached_at
        .store(now_unix_millis(), Ordering::Relaxed);
    LoadedRecovery {
        session: Some(session),
        notice: conflict_baseline.map(|baseline| KeptNotice {
            notice: RecoveryNotice::Conflict {
                path: path.to_string(),
            },
            conflict_baseline: Some(baseline),
        }),
    }
}

/// Flush one session to disk: capture under the lock, CAS-write
/// outside it, commit the token. A CAS conflict means the disk changed
/// under us: reconcile and retry once if authority and disk converge.
/// Other failures keep the session dirty; the content stays safe in
/// memory and in every client, every attachment hears the error from the
/// first failure on, and an attach hears the last one again while failures
/// persist. A conflicted session's flush writes nothing and says so.
///
/// Returns whether the state captured by this call settled durably:
/// true when the write committed, when there was nothing unflushed, or
/// when the CAS-conflict reconcile left authority and disk equal
/// (including the removed-file path, whose authoritative disk state is
/// deliberately "no file"). False means the write failed and the
/// session stays dirty, or an unresolved conflict prevents a flush;
/// the PUT divert turns those into an honest non-200 response.
/// The signal is race-free where a `dirty()` read would not be: a
/// concurrent push re-dirtying the session cannot retract a commit
/// that already happened.
pub(crate) async fn flush_session(
    session: &Arc<DocSession>,
    workspace: &Arc<Workspace>,
    self_writes: &SelfWrites,
) -> bool {
    let io = session.lock_io().await;
    let (durable, _io) = flush_session_locked(session, workspace, self_writes, io).await;
    if let Err(error) = session.persist_record(workspace).await {
        tracing::warn!(error = %error, path = %session.path, "persist document recovery failed");
    }
    durable
}

/// Write or remove each session's record for its state now, before any file
/// is written, so a write to the workspace that stalls keeps no text from
/// its record. A failure is logged and leaves the record pending.
async fn record_each(sessions: &[Arc<DocSession>], workspace: &Arc<Workspace>) {
    for session in sessions {
        if let Err(error) = session.persist_record(workspace).await {
            tracing::warn!(error = %error, path = %session.path, "persist document recovery failed");
        }
    }
}

/// How many times a close's write of one session runs while its writes
/// hold and the session still took newer text after them.
const CLOSE_WRITE_ROUNDS: usize = 3;

/// With the session's io lock held by the caller, whose guard it takes and
/// answers back: flush the session to `workspace` now, then write or remove
/// its record for the state that leaves, and answer whether that record
/// write held. With no workspace nothing is written, and the record holds the
/// state only as far as the last write left it, which `recovery_pending`
/// tells.
///
/// A record write that held while the session still holds newer text than
/// it captured (`recovery_pending`, a change after the capture) runs again,
/// flush and record, up to [`CLOSE_WRITE_ROUNDS`] times: a close calls a
/// session's text unkept only when a write failed or the text never stopped
/// changing, not because one change landed between its writes.
async fn flush_and_record(
    session: &Arc<DocSession>,
    workspace: Option<&Arc<Workspace>>,
    self_writes: &SelfWrites,
    mut io: IoGuard,
) -> (bool, IoGuard) {
    let Some(workspace) = workspace else {
        return (true, io);
    };
    for _ in 0..CLOSE_WRITE_ROUNDS {
        session.lock_state().flush_now = true;
        io = flush_session_locked(session, workspace, self_writes, io)
            .await
            .1;
        if let Err(error) = session.persist_record(workspace).await {
            tracing::warn!(error = %error, path = %session.path, "persist document recovery failed");
            return (false, io);
        }
        let st = session.lock_state();
        if !(st.session_state.is_dirty() && st.recovery_pending) {
            break;
        }
    }
    (true, io)
}

/// With the session's io lock held by the caller, whose guard it takes and
/// answers back: flush the session to `workspace` now, and say whether the
/// state it captured settled durably (as [`flush_session`] does).
///
/// The write of the file and what the session takes in from it are one job
/// of the blocking pool, which owns the guard for that job: a caller dropped
/// while the write runs (a cancelled request, a socket task or a flusher
/// aborted at a grace's end) can neither let a reconcile read the file
/// between the write and that bookkeeping, nor leave the session holding the
/// token, baseline and echo of the file the write replaced, which would make
/// its next flush meet its own write as an outside edit and merge against a
/// baseline the file has moved past. Only a job that never ran, or panicked,
/// gives its guard back by losing it, and the guard is then taken again.
async fn flush_session_locked(
    session: &Arc<DocSession>,
    workspace: &Arc<Workspace>,
    self_writes: &SelfWrites,
    mut io: IoGuard,
) -> (bool, IoGuard) {
    for attempt in 0..2u32 {
        let Some(job) = session.begin_flush() else {
            let conflicted = session
                .lock_state()
                .session_state
                .conflict_disk_mtime_ns()
                .is_some();
            if conflicted {
                // A conflict writes nothing, and a flush asked of it is a
                // write that did not happen: say so like any other.
                session.note_flush_failure(CONFLICT_FLUSH_ERROR.to_string());
            }
            return (!conflicted, io);
        };
        #[cfg(test)]
        session.wait_at_write_gate().await;
        // The canonical strict write preflight performs filesystem
        // syscalls, so keep the whole probe off the async runtime.
        // Reserve only after it succeeds; every later failure cancels.
        let ws = Arc::clone(workspace);
        let preflight_path = session.path.clone();
        match tokio::task::spawn_blocking(move || ws.ensure_writable(&preflight_path)).await {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => {
                session.note_flush_failure(e.to_string());
                return (false, io);
            }
            Err(join) => {
                session.note_flush_failure(join.to_string());
                return (false, io);
            }
        }
        let self_write = self_writes.reserve_after_preflight(&session.path);
        let ws = Arc::clone(workspace);
        let path = session.path.clone();
        let expected_mtime_ns = job.expected_mtime_ns;
        let writer = Arc::clone(session);
        #[cfg(test)]
        let file_write_gate = session
            .file_write_gate
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        // `io` moves into the job, which answers it back once the session
        // has taken in what the write left.
        let written = tokio::task::spawn_blocking(move || {
            #[cfg(test)]
            if writer.fail_after_preflight.swap(false, Ordering::Relaxed) {
                let target = ws.root().join(&path);
                let _ = std::fs::remove_file(&target);
                let _ = std::fs::create_dir(&target);
            }
            let written = match ws.write_text_if_unchanged(
                &path,
                job.expected_mtime_ns,
                job.expected_disk.as_deref(),
                &job.text,
            ) {
                Ok(()) => {
                    let stat = ws.stat(&path);
                    #[cfg(test)]
                    if let Some(gate) = &file_write_gate {
                        gate.hold();
                    }
                    match stat {
                        Ok(stat) => {
                            writer.finish_flush(job.epoch, &stat, &job.text);
                            FlushWrite::Written
                        }
                        Err(e) => {
                            writer.note_flush_failure(e.to_string());
                            FlushWrite::Failed { committed: true }
                        }
                    }
                }
                Err(ChanError::WriteConflict { current_mtime_ns }) if attempt == 0 => {
                    FlushWrite::Conflict { current_mtime_ns }
                }
                Err(e) => {
                    writer.note_flush_failure(e.to_string());
                    FlushWrite::Failed { committed: false }
                }
            };
            #[cfg(test)]
            if let Some(gate) = &file_write_gate {
                gate.landed();
            }
            (written, io)
        })
        .await;
        match written {
            Ok((FlushWrite::Written, io)) => return (true, io),
            Ok((FlushWrite::Failed { committed }, io)) => {
                if !committed {
                    self_writes.cancel(self_write);
                }
                return (false, io);
            }
            Ok((FlushWrite::Conflict { current_mtime_ns }, back)) => {
                io = back;
                self_writes.cancel(self_write);
                // Disk changed since our token: reconcile it, then
                // retry only if the state machine remains flushable.
                // A fold-in deferred for corroboration is not a failure:
                // the pending path owns convergence, so bail without
                // fanning an error.
                //
                // A conflict raised on a token that still MATCHES is the
                // `expected_disk` guard firing: something rewrote the bytes
                // without moving the timestamp (`rsync --times`, a restore
                // from backup, a coarse-granularity filesystem). The
                // reconcile's flush-echo guard reads that same matching
                // token as our own echo and returns without reading the
                // disk at all, so attempt 1 would replay the identical
                // rejected job. Force the read for exactly that case, so
                // the corroboration and merge path the conflict asked for
                // actually runs. A `force_read` flag rather than a parked
                // observation because only the read can say what to park.
                // (`scene_sessions` has no such hole: its echo guard
                // already reads and compares the bytes.)
                let force_read = current_mtime_ns == expected_mtime_ns;
                io = reconcile_session_locked(session, workspace, force_read, io).await;
                if session.lock_state().session_state.has_observation() {
                    return (false, io);
                }
            }
            Err(join) => {
                // The job panicked, or a stopping runtime cancelled it
                // before it ran: its guard went with it.
                self_writes.cancel(self_write);
                session.note_flush_failure(join.to_string());
                return (false, session.lock_io().await);
            }
        }
    }
    // Unreachable: attempt 1 exits through an arm above (a second
    // consecutive WriteConflict takes the failure arm).
    (false, io)
}

/// Whether a regular file is at `path` now, for an attach that found a
/// removed session there. A look that fails finds none.
pub(crate) async fn file_is_back(workspace: &Arc<Workspace>, path: &str) -> bool {
    let (workspace, path) = (Arc::clone(workspace), path.to_string());
    tokio::task::spawn_blocking(move || {
        matches!(
            workspace.classify_workspace_path(&path),
            Ok(chan_workspace::WorkspacePath::Regular(_))
        )
    })
    .await
    .unwrap_or(false)
}

/// Bring one session in line with the disk: an unchanged token or a
/// read matching the session's own recent disk content is our flush
/// echo (adopt the token, keep the authority); equal content adopts
/// the token silently; clean divergent content becomes a `$disk`
/// update, while dirty divergence enters the three-way merge gate only
/// once corroborated (a lying read must never destroy live state); a
/// vanished file routes into the removed path after absence
/// corroborates. Unreadable content (non-UTF-8, oversized) enters a
/// retained conflict instead of risking authority loss, except in a
/// removed session, which let its text go with its file and stays
/// removed over a file it cannot read, and in a conflicted one, which
/// takes it in as its disk side once it holds.
pub(crate) async fn reconcile_session(session: &Arc<DocSession>, workspace: &Arc<Workspace>) {
    let io = session.lock_io().await;
    let _io = reconcile_session_locked(session, workspace, false, io).await;
    if let Err(error) = session.persist_record(workspace).await {
        tracing::warn!(error = %error, path = %session.path, "persist document recovery failed");
    }
}

/// `force_read` skips the matching-token flush-echo guard below. Only the
/// CAS-conflict arm sets it, and only when the refusal came back carrying the
/// token the job wrote against: the bytes moved under a timestamp that did
/// not, so the token proves nothing and the read has to happen.
async fn reconcile_session_locked(
    session: &Arc<DocSession>,
    workspace: &Arc<Workspace>,
    force_read: bool,
    io: IoGuard,
) -> IoGuard {
    if session.closed.load(Ordering::Relaxed) {
        return io;
    }
    let ws = Arc::clone(workspace);
    let stat_path = session.path.clone();
    let stat = match tokio::task::spawn_blocking(move || ws.stat(&stat_path)).await {
        Ok(Ok(stat)) => stat,
        Ok(Err(_)) => {
            let ws = Arc::clone(workspace);
            let probe_path = session.path.clone();
            // `try_exists`, not `exists`: `exists` collapses every errno into
            // false, so a stalled network mount answering ENOTCONN would read
            // as "the user deleted this file" and mark the session removed.
            // An unreachable root is unknown, and unknown holds.
            let exists =
                tokio::task::spawn_blocking(move || ws.try_exists(&probe_path).unwrap_or(true))
                    .await
                    .unwrap_or(true);
            let mut st = session.lock_state();
            if exists {
                if st.session_state.removal_observation().is_some() {
                    st.session_state.clear_observation();
                }
                st.session_state.clear_conflict_observation();
                return io;
            }
            // Absence must corroborate: a non-atomic replace (FUSE
            // rename as delete + create) vanishes the path for real
            // milliseconds-to-seconds, and firing `removed` at the
            // clients mid-typing tears down their session state.
            if matches!(st.session_state, SessionState::Conflicted(_)) {
                // A conflicted session corroborates absence through its
                // own pending slot (observe_removal is a deliberate
                // no-op there); once held, mark_removed's dirty path
                // refreshes the retained side to the removal marker so
                // resolve stops offering a ghost disk side.
                let marker = content_hash(REMOVED_DISK_MARKER);
                let held = matches!(
                    st.session_state.conflict_observation(),
                    Some((h, m, seen))
                        if h == marker && m.is_none() && seen.elapsed() >= CORROBORATE_AFTER
                );
                let same = matches!(
                    st.session_state.conflict_observation(),
                    Some((h, m, _)) if h == marker && m.is_none()
                );
                if held {
                    drop(st);
                    session.mark_removed();
                } else if !same {
                    st.session_state.observe_conflict_content(marker, None);
                }
                return io;
            }
            match st.session_state.removal_observation() {
                Some(first) if first.elapsed() >= CORROBORATE_AFTER => {
                    drop(st);
                    session.mark_removed();
                }
                Some(_) => {}
                None => st.session_state.observe_removal(),
            }
            return io;
        }
        Err(_) => return io,
    };
    {
        let mut st = session.lock_state();
        if st.session_state.removal_observation().is_some() {
            st.session_state.clear_observation();
        }
        // A matching token normally settles the event as our own flush
        // echo. Not while an observation is pending, though: a refused
        // empty read adopts the token below to keep CAS writes viable,
        // and settling here would end the corroboration that folds an
        // honest truncation in once the guards lapse. A conflicted
        // session always reads: its token predates the conflict, and
        // the retained disk side below must track the live disk. Nor
        // when the caller already has proof the token is lying
        // (`force_read`).
        if !force_read
            && !matches!(st.session_state, SessionState::Conflicted(_))
            && stat.mtime_ns.is_some()
            && stat.mtime_ns == st.flushed_mtime_ns
            && st.session_state.content_observation().is_none()
        {
            return io;
        }
    }
    let ws = Arc::clone(workspace);
    let read_path = session.path.clone();
    let (disk_text, disk_stat) =
        match tokio::task::spawn_blocking(move || ws.read_text_with_stat(&read_path)).await {
            Ok(Ok(read)) => read,
            Ok(Err(e)) => {
                let mut st = session.lock_state();
                if matches!(st.session_state, SessionState::Conflicted(_)) {
                    // A file it cannot read as text is a disk side too, or
                    // no resolution could ever be asked of it. Its marker
                    // names its size, time and failure, so it is taken in
                    // as any change is, once it holds steady.
                    let hash = unreadable_disk_hash(&stat, &e);
                    reconcile_conflicted_locked(&mut st, None, &stat, hash);
                    return io;
                }
                if matches!(st.session_state, SessionState::Removed) {
                    // The session let its text go with its file. A file
                    // back at the path that it cannot read is not that
                    // text's, and a conflict over it would bring the text
                    // back: it stays removed and holds no record, and a
                    // read goes to the disk, which reports the file as any
                    // file it cannot read.
                    return io;
                }
                tracing::warn!(
                    error = %e,
                    path = %session.path,
                    "doc session reconcile read failed; entering conflict"
                );
                DocSession::enter_conflict_locked(
                    &mut st,
                    unreadable_disk_hash(&stat, &e),
                    stat.mtime_ns,
                );
                return io;
            }
            Err(_) => return io,
        };
    let disk_verbatim = !disk_text.contains('\r');
    let disk_text = normalize_lf(disk_text);
    let hash = content_hash(&disk_text);
    // Every path that folds the disk text in leaves this block, and the
    // state lock with it, before the fold, saying whether the read has held;
    // the others return.
    let corroborated = 'fold: {
        let mut st = session.lock_state();
        if matches!(st.session_state, SessionState::Conflicted(_)) {
            reconcile_conflicted_locked(
                &mut st,
                Some((disk_text, disk_verbatim)),
                &disk_stat,
                hash,
            );
            return io;
        }
        // A file back at a removed session's path is the person's (Save here,
        // a checkout), even when it holds the bytes of the session's last
        // flush: never an echo, so it folds the session back to clean below.
        if !matches!(st.session_state, SessionState::Removed) && st.disk_echo.contains(hash) {
            // Our own bytes under a re-stamped mtime (async-committing
            // fs) or a stale read serving a recent flush back: adopt
            // the token so the next CAS write succeeds and keep the
            // authority text. Divergent bytes stay scheduled: if they
            // are still on disk after the ring entry expires, they are
            // durable external state and must fold normally.
            st.flushed_mtime_ns = disk_stat.mtime_ns;
            st.flushed_size = disk_stat.mtime_ns.map(|_| disk_stat.size);
            if disk_text == st.text {
                st.session_state.clear_observation();
            } else if !matches!(
                st.session_state.content_observation(),
                Some((pending_hash, pending_mtime, _))
                    if pending_hash == hash && pending_mtime == disk_stat.mtime_ns
            ) {
                st.session_state.observe_content(hash, disk_stat.mtime_ns);
            }
            return io;
        }
        if disk_text == st.text {
            // Equal content: merge_disk's silent-adopt branch.
            break 'fold false;
        }
        // A removed session holds no text of its own, so the guards below
        // have nothing to protect in it: the file back at its path, an empty
        // one included, folds in as it is, and a read serves that file
        // rather than the text the session held before the removal.
        if matches!(st.session_state, SessionState::Removed) {
            break 'fold false;
        }
        let dirty = st.session_state.is_dirty();
        if disk_text.is_empty() && (dirty || st.disk_echo.any_recent_write()) {
            // An empty read right after our own writes is the classic
            // in-flight-upload placeholder; folding it in blanks every
            // client and the next flush persists the blank. Refuse the
            // merge while the session is dirty or the ring is fresh,
            // but ADOPT the token: the next CAS flush then restores
            // the authority content over the suspect empty file (the
            // live session wins). The observation stays pending so the
            // flusher tick re-checks; an honest truncation folds in
            // through the corroboration below once the ring TTL lapses
            // on an idle session.
            st.flushed_mtime_ns = disk_stat.mtime_ns;
            st.flushed_size = disk_stat.mtime_ns.map(|_| disk_stat.size);
            if !matches!(
                st.session_state.content_observation(),
                Some((pending_hash, pending_mtime, _))
                    if pending_hash == hash && pending_mtime == disk_stat.mtime_ns
            ) {
                tracing::warn!(
                    path = %session.path,
                    "doc session reconcile refused an uncorroborated empty read"
                );
                st.session_state.observe_content(hash, disk_stat.mtime_ns);
            }
            return io;
        }
        if dirty || disk_text.is_empty() {
            // Divergent content into a dirty session (or a stable
            // empty read past the guards above): fold in only after
            // the observation holds unchanged for CORROBORATE_AFTER.
            let observation = st.session_state.content_observation();
            let corroborated = matches!(
                observation,
                Some((pending_hash, pending_mtime, seen))
                    if pending_hash == hash
                        && pending_mtime == disk_stat.mtime_ns
                        && seen.elapsed() >= CORROBORATE_AFTER
            );
            let same_observation = matches!(
                observation,
                Some((pending_hash, pending_mtime, _))
                    if pending_hash == hash && pending_mtime == disk_stat.mtime_ns
            );
            if corroborated {
                break 'fold true;
            }
            if !same_observation {
                st.session_state.observe_content(hash, disk_stat.mtime_ns);
            }
            return io;
        }
        // Clean session, non-empty divergent content: an ordinary external
        // edit; fold it in immediately.
        false
    };
    session
        .merge_disk(disk_text, &disk_stat, disk_verbatim, corroborated, io)
        .await
}

/// A conflicted session's reconcile: authority, baseline, and flushing
/// stay frozen until the user resolves, but the RETAINED disk side must
/// track the live disk or the resolve UI offers a ghost. Divergence
/// from the retained capture corroborates exactly like the dirty-path
/// fold-in; once corroborated, a disk that converged on the authority
/// collapses the conflict to clean, a disk restored to the baseline
/// collapses it to dirty (the flusher resumes), and anything else
/// refreshes the retained side in place. The retained bytes at another
/// time take that time at once. Every change of the retained side is
/// fanned as a `conflict` frame naming its time.
///
/// `disk` is the file's text, its line ends folded, and whether that is
/// byte for byte the file; `None` for a file it could not read as text,
/// whose side `hash` names by the marker of its size, time and failure.
/// Such a file is taken in as the retained side once it holds, as any other
/// change is, and it holds neither side's text, so it never ends the
/// conflict: an overwrite writes the session's text over it.
fn reconcile_conflicted_locked(
    st: &mut DocState,
    disk: Option<(String, bool)>,
    disk_stat: &FileStat,
    hash: u64,
) {
    let retained = match &st.session_state {
        SessionState::Conflicted(conflict) => conflict.disk_version,
        _ => return,
    };
    if hash == retained {
        // Disk still holds the retained side. Adopt the fresh token
        // anyway: a same-bytes rewrite (touch, no-op formatter save)
        // bumps only the mtime, and "Keep mine" CAS-writes against the
        // retained token, so a stale one turns the overwrite into a
        // guaranteed first-click 409. The pages hear the new time: an
        // overwrite names the time its page was told, and one naming the
        // old time is refused for as long as the conflict stands.
        let SessionState::Conflicted(conflict) = &mut st.session_state else {
            return;
        };
        conflict.pending = None;
        if conflict.disk_mtime_ns != disk_stat.mtime_ns {
            conflict.disk_mtime_ns = disk_stat.mtime_ns;
            let frame = held_conflict_frame(conflict);
            st.fan(&frame);
        }
        return;
    }
    let observation = st.session_state.conflict_observation();
    let same_observation = matches!(
        observation,
        Some((pending_hash, pending_mtime, _))
            if pending_hash == hash && pending_mtime == disk_stat.mtime_ns
    );
    let corroborated = matches!(
        observation,
        Some((pending_hash, pending_mtime, seen))
            if pending_hash == hash
                && pending_mtime == disk_stat.mtime_ns
                && seen.elapsed() >= CORROBORATE_AFTER
    );
    if !corroborated {
        if !same_observation {
            st.session_state
                .observe_conflict_content(hash, disk_stat.mtime_ns);
        }
        return;
    }
    let Some((disk_text, disk_verbatim)) = disk else {
        DocSession::enter_conflict_locked(st, hash, disk_stat.mtime_ns);
        return;
    };
    if disk_text == st.text {
        // The external writer converged on the live authority: the
        // divergence is gone and the conflict evaporates.
        st.disk_echo.note_adopted(hash);
        st.flushed_mtime_ns = disk_stat.mtime_ns;
        st.flushed_size = disk_stat.mtime_ns.map(|_| disk_stat.size);
        st.baseline = DurableBaseline {
            content: disk_text,
            content_hash: hash,
            mtime_ns: disk_stat.mtime_ns,
            authority_version: st.version,
            verbatim: disk_verbatim,
        };
        st.write_budget = semantic_write_budget(Some(disk_stat.size));
        st.set_session_state(SessionState::Clean);
        st.clear_flush_failures();
        let frame = ended_conflict_frame(disk_stat.mtime_ns);
        st.fan(&frame);
        let frame = flush_frame(st);
        st.fan(&frame);
        return;
    }
    if disk_text == st.baseline.content {
        // The external edit was undone: an ordinary dirty session
        // again; the flusher resumes writing the authority under the
        // observed token.
        st.disk_echo.note_adopted(hash);
        st.flushed_mtime_ns = disk_stat.mtime_ns;
        st.flushed_size = disk_stat.mtime_ns.map(|_| disk_stat.size);
        st.set_session_state(SessionState::Dirty {
            since: Instant::now(),
        });
        st.flush_now = true;
        st.clear_flush_failures();
        let frame = ended_conflict_frame(disk_stat.mtime_ns);
        st.fan(&frame);
        return;
    }
    // Still divergent, but the disk moved on: refresh the retained
    // side so a resolve adopts what is really there. Fans the conflict
    // frame itself (the disk hash changed, so this is never a silent
    // re-entry).
    DocSession::enter_conflict_locked(st, hash, disk_stat.mtime_ns);
}

/// What a session task found in the workspace cell without waiting for it.
pub(crate) enum CellRead {
    /// A writer holds the cell or waits for it: a storage reset or a metadata
    /// import swaps the workspace under the write guard, for as long as its
    /// drain, its operation and its reopen take.
    Held,
    /// The cell holds no workspace.
    Empty,
    Workspace(Arc<Workspace>),
}

/// Look into the workspace cell without waiting for it. The session tasks
/// run on the async runtime's workers, and a worker that waits for the cell
/// is lost to every request for as long as a reset or an import holds it.
pub(crate) fn read_cell(cell: &WorkspaceCellLock) -> CellRead {
    match cell.try_read() {
        Ok(cell) => cell.as_ref().map_or(CellRead::Empty, |cell| {
            CellRead::Workspace(cell.workspace.clone())
        }),
        Err(_) => CellRead::Held,
    }
}

/// How often a session task looks again into a cell it found held.
pub(crate) const CELL_RETRY: Duration = Duration::from_millis(25);

/// How long a flusher told to stop has looked into a held cell when it says
/// so in the log. It is no bound: the flusher keeps looking.
#[cfg(not(test))]
pub(crate) const STOP_CELL_WARN_AFTER: Duration = Duration::from_secs(3);
#[cfg(test)]
pub(crate) const STOP_CELL_WARN_AFTER: Duration = Duration::from_secs(1);

/// [`read_cell`] for a flusher told to stop: the workspace of a cell that no
/// writer holds, or `None` when that cell is empty. While the cell is held
/// it looks again every [`CELL_RETRY`], for as long as the hold lasts. It
/// sleeps between looks and never waits on the cell itself, so it keeps no
/// worker and ends when its task is aborted. `still_held` runs once, at the
/// first look that finds the cell held `warn_after` into the wait.
pub(crate) async fn read_cell_once_let_go(
    cell: &WorkspaceCellLock,
    warn_after: Duration,
    mut still_held: impl FnMut(),
) -> Option<Arc<Workspace>> {
    let warn_at = tokio::time::Instant::now() + warn_after;
    let mut warned = false;
    loop {
        match read_cell(cell) {
            CellRead::Workspace(workspace) => return Some(workspace),
            CellRead::Empty => return None,
            CellRead::Held => {
                if !warned && tokio::time::Instant::now() >= warn_at {
                    warned = true;
                    still_held();
                }
                tokio::time::sleep(CELL_RETRY).await;
            }
        }
    }
}

/// The background flusher: debounced dirty-session writes, detach
/// flushes, the detach-grace reaper, and the flush-all on shutdown.
/// Spawned once in build_app next to the other long-lived tasks.
///
/// A tick that finds the workspace cell held does its flushes at a later
/// tick. Told to stop beside a held cell, it looks again every `CELL_RETRY`
/// until the cell can be read, then flushes and closes its sessions as it
/// does beside a free one, and says in the log that it is still looking
/// once `STOP_CELL_WARN_AFTER` has passed. The reset or the import that
/// holds the cell flushes and closes the sessions itself only once its
/// first wait has ended with no other owner of the workspace. One whose
/// first wait ends busy flushes and closes them too when it reads the stop
/// signal as it lets the cell go; when the stop lands after that read, the
/// cell is let go with every session as it was and the flusher is the only
/// one left to flush them. Nothing here bounds the looking: the tenant's
/// task owner aborts a flusher that has not ended by the end of its
/// shutdown grace, which is why a route that sees the stop does not leave
/// its sessions to the flusher.
pub fn spawn_flusher(
    registry: Arc<DocRegistry>,
    workspace_cell: Arc<WorkspaceCellLock>,
    self_writes: Arc<SelfWrites>,
    mut shutdown_rx: watch::Receiver<bool>,
    records_first: Option<Arc<crate::collab_sessions::RecordsFirst>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = registry.flush_wake.notified() => {}
                _ = tokio::time::sleep(FLUSH_TICK) => {}
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        let ws = read_cell_once_let_go(
                            &workspace_cell,
                            STOP_CELL_WARN_AFTER,
                            || {
                                tracing::warn!(
                                    sessions = registry.sessions_snapshot().len(),
                                    held_for = ?STOP_CELL_WARN_AFTER,
                                    "workspace cell still held at shutdown; the document \
                                     flusher keeps looking and flushes its sessions once the \
                                     cell is let go"
                                );
                            },
                        )
                        .await;
                        // The records of both kinds come before either
                        // kind's files; a flusher with no partner records
                        // its own registry's.
                        match &records_first {
                            Some(first) => first.take(ws.as_ref()).await,
                            None => {
                                if let Some(ws) = &ws {
                                    registry.record_all(ws).await;
                                }
                            }
                        }
                        // A flusher with no partner closes as at an exit.
                        let stop = records_first
                            .as_ref()
                            .map_or(StopKind::Exit, |first| first.stop_kind());
                        let closed = registry
                            .close_all_at_shutdown(ws.as_ref(), &self_writes, stop)
                            .await;
                        if !closed.lost.is_empty() {
                            tracing::warn!(
                                lost = ?closed.lost,
                                "at shutdown, document text reached neither its file nor a \
                                 recovery copy; its pages were told it is lost on the server"
                            );
                        }
                        return;
                    }
                }
            }
            if let CellRead::Workspace(ws) = read_cell(&workspace_cell) {
                registry.flush_pass(&ws, &self_writes).await;
                registry.reconcile_pending(&ws).await;
            }
            registry.reap_pass();
        }
    })
}

/// The reconciler: subscribes the RAW watcher feed (pre-suppression;
/// sessions do their own precise mtime-token echo filtering instead of
/// the coarse SelfWrites window) and folds external writes into live
/// sessions. A lagged receiver or provider error reconciles everything.
///
/// So does an event that met a held workspace cell: the reconciler looks
/// again every `CELL_RETRY` and reconciles every session once the cell
/// can be read, so no event's effect is lost to the hold.
pub fn spawn_reconciler(
    registry: Arc<DocRegistry>,
    workspace_cell: Arc<WorkspaceCellLock>,
    mut events: broadcast::Receiver<WatchEvent>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        // An event arrived whose effect is not applied yet: the receiver
        // lagged, or the cell was held when the event was taken.
        let mut owes_all = false;
        loop {
            let event = tokio::select! {
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        return;
                    }
                    continue;
                }
                received = events.recv() => match received {
                    Ok(event) => Some(event),
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        owes_all = true;
                        None
                    }
                    Err(broadcast::error::RecvError::Closed) => return,
                },
                () = tokio::time::sleep(CELL_RETRY), if owes_all => None,
            };
            match read_cell(&workspace_cell) {
                CellRead::Held => owes_all = true,
                // The route that left the cell empty closed every session.
                CellRead::Empty => owes_all = false,
                CellRead::Workspace(ws) => {
                    if owes_all {
                        owes_all = false;
                        registry.reconcile_all(&ws).await;
                    } else if let Some(event) = event {
                        registry.reconcile_event(&ws, event).await;
                    }
                }
            }
        }
    })
}

#[cfg(test)]
pub(crate) async fn characterization_http_trace(
) -> crate::collab_sessions::characterization::HttpTrace {
    use crate::collab_sessions::characterization::{HttpOutcomeTrace, HttpTrace, HttpViewTrace};

    fn outcome(outcome: HttpReplaceOutcome, expected_token: Option<i64>) -> HttpOutcomeTrace {
        match outcome {
            HttpReplaceOutcome::Applied { .. }
            | HttpReplaceOutcome::FileAtPath { .. }
            | HttpReplaceOutcome::Frozen
            | HttpReplaceOutcome::Closed
            | HttpReplaceOutcome::Removed => {
                panic!("characterization expected a refusal of the write's own")
            }
            HttpReplaceOutcome::PreconditionRequired {
                current_version,
                disk_mtime_ns,
            } => HttpOutcomeTrace::PreconditionRequired {
                current_version,
                token_matches: disk_mtime_ns == expected_token,
            },
            HttpReplaceOutcome::Stale {
                current_version,
                disk_mtime_ns,
            } => HttpOutcomeTrace::Stale {
                current_version,
                token_matches: disk_mtime_ns == expected_token,
            },
            HttpReplaceOutcome::Conflicted { disk_mtime_ns, .. } => HttpOutcomeTrace::Conflicted {
                token_matches: disk_mtime_ns == expected_token,
            },
        }
    }

    fn view(session: &DocSession, expected_conflict_token: Option<Option<i64>>) -> HttpViewTrace {
        let read = session.http_read_view();
        let write = session.http_write_view();
        HttpViewTrace {
            authority_version: read.authority_version,
            read_write_version_match: read.authority_version == write.authority_version,
            read_write_token_match: read.disk_mtime_ns == write.disk_mtime_ns,
            disk_conflicted: read.disk_conflicted,
            conflict_layer_present: write.conflict_mtime_ns.is_some(),
            conflict_token_matches: write.conflict_mtime_ns == expected_conflict_token,
        }
    }

    let config = tempfile::tempdir().expect("config tempdir");
    let root = tempfile::tempdir().expect("workspace tempdir");
    let library =
        chan_workspace::Library::open_at(config.path().join("config.toml")).expect("library");
    library
        .register_workspace(root.path())
        .expect("register workspace");
    let workspace = library.open_workspace(root.path()).expect("workspace");
    workspace.write_text("a.md", "base").expect("seed");
    let stat = workspace.stat("a.md").expect("seed stat");
    let session = Arc::new(DocSession::new("a.md", "base".into(), &stat));
    let initial_token = session.http_write_view().disk_mtime_ns;

    let precondition_required = outcome(
        session
            .apply_http_replace(
                "$http",
                "local",
                WritePreconditions::default(),
                &Freezes::default(),
            )
            .await
            .expect("precondition outcome"),
        initial_token,
    );
    let stale = outcome(
        session
            .apply_http_replace(
                "$http",
                "local",
                WritePreconditions {
                    expected_mtime_ns: initial_token,
                    authority_version: Some(99),
                    ..WritePreconditions::default()
                },
                &Freezes::default(),
            )
            .await
            .expect("stale outcome"),
        initial_token,
    );

    workspace.write_text("a.md", "disk").expect("disk side");
    let disk_stat = workspace.stat("a.md").expect("disk stat");
    session.test_force_conflict("disk".into(), &disk_stat);
    let conflicted = outcome(
        session
            .apply_http_replace(
                "$http",
                "local",
                WritePreconditions::default(),
                &Freezes::default(),
            )
            .await
            .expect("conflict outcome"),
        disk_stat.mtime_ns,
    );
    let conflicted_view = view(&session, Some(disk_stat.mtime_ns));

    assert_eq!(
        session
            .reload_from_disk(&workspace, &Freezes::default(), &ChosenOver::UNNAMED)
            .await,
        Resolution::Resolved
    );
    let reloaded_view = view(&session, None);

    session
        .apply_replace("$http", "disk local")
        .expect("local replacement");
    workspace
        .write_text("a.md", "disk external")
        .expect("second disk side");
    let second_disk_stat = workspace.stat("a.md").expect("second disk stat");
    session.test_force_conflict("disk external".into(), &second_disk_stat);
    assert_eq!(
        session
            .overwrite_conflict(
                &workspace,
                &SelfWrites::new(),
                &Freezes::default(),
                &ChosenOver::UNNAMED
            )
            .await,
        Resolution::Resolved
    );
    let overwritten_view = view(&session, None);

    HttpTrace {
        precondition_required,
        stale,
        conflicted,
        conflicted_view,
        reloaded_view,
        overwritten_view,
    }
}

/// How long a test of a close waits for any one step of the schedule it
/// drives; one that does not come fails the test rather than hangs it.
#[cfg(test)]
pub(crate) const GATE_BOUND: Duration = Duration::from_secs(20);

/// Run the task `start` spawns while each record write or removal of
/// `session` is held at a gate, calling `at_gate` with the write's number,
/// from 1, at each one, and answer what the task returned once it ends.
#[cfg(test)]
pub(crate) async fn at_each_record_write<T: Send + 'static>(
    session: &Arc<DocSession>,
    start: impl FnOnce() -> tokio::task::JoinHandle<T>,
    at_gate: impl FnMut(usize),
) -> T {
    at_each_gate(|gate| session.test_hold_next_record(gate), start, at_gate).await
}

/// [`at_each_record_write`] for any session whose next record write
/// `install` holds at a gate. The first gate is in place before the task
/// starts, and each next one before the write held at the current one goes
/// on, so no write of the session passes ungated.
#[cfg(test)]
pub(crate) async fn at_each_gate<T: Send + 'static>(
    install: impl Fn(RecordGate),
    start: impl FnOnce() -> tokio::task::JoinHandle<T>,
    mut at_gate: impl FnMut(usize),
) -> T {
    let next_gate = || {
        let (entered, at_record) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        install(RecordGate {
            entered,
            release: released,
        });
        (at_record, release)
    };
    let (mut at_record, mut release) = next_gate();
    let mut task = start();
    let mut writes = 0;
    loop {
        tokio::select! {
            biased;
            done = &mut task => return done.expect("the task under test panicked"),
            entered = &mut at_record => {
                entered.expect("a record gate was dropped unentered");
                writes += 1;
                at_gate(writes);
                let (next_record, next_release) = next_gate();
                at_record = next_record;
                let _ = std::mem::replace(&mut release, next_release).send(());
            }
            () = tokio::time::sleep(GATE_BOUND) => {
                panic!("neither a record write nor the end of the task within {GATE_BOUND:?}")
            }
        }
    }
}

/// How long a test of the order of a close's steps holds a drawing's record
/// write while it watches for a write of a document's file, which the close
/// must not make before that record is written.
#[cfg(test)]
pub(crate) const DRAWING_RECORD_HELD: Duration = Duration::from_millis(1500);

/// Run the task `start` spawns, one that writes the records of documents and
/// drawings and then their files, and answer whether it wrote `document`'s
/// file before `drawing`'s record, beside what the task returned. Only steps
/// taken while `frozen` reads true count, which a flusher's tick is not: the
/// gates are put back for the task's own steps. The drawing's first counted
/// record write is held for [`DRAWING_RECORD_HELD`], and a write of the
/// document's file that comes meanwhile, or before it, is out of order.
/// Every gate is in place before the task starts. Panics when the task
/// writes no file of the document while frozen.
#[cfg(test)]
pub(crate) async fn wrote_a_document_before_a_drawings_record<T: Send + 'static>(
    document: &Arc<DocSession>,
    drawing: &Arc<crate::scene_sessions::SceneSession>,
    frozen: impl Fn() -> bool,
    start: impl FnOnce() -> tokio::task::JoinHandle<T>,
) -> (bool, T) {
    type Gate = (
        tokio::sync::oneshot::Receiver<()>,
        Option<tokio::sync::oneshot::Sender<()>>,
    );
    fn gate(install: impl FnOnce(RecordGate)) -> Gate {
        let (entered, at_step) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        install(RecordGate {
            entered,
            release: released,
        });
        (at_step, Some(release))
    }
    let write_gate = || gate(|g| document.test_hold_next_write(g));
    let record_gate = || gate(|g| drawing.test_hold_next_record(g));
    let (mut at_write, mut write_release) = write_gate();
    let (mut at_record, mut record_release) = record_gate();
    let mut task = start();
    let mut written = false;
    let mut recorded = false;
    let mut out_of_order = false;
    loop {
        tokio::select! {
            biased;
            done = &mut task => {
                let done = done.expect("the task under test panicked");
                assert!(written, "fixture: the task wrote no file of the document while frozen");
                return (out_of_order, done);
            }
            entered = &mut at_write, if !written => {
                entered.expect("a write gate was dropped unentered");
                if frozen() {
                    written = true;
                    out_of_order |= !recorded;
                } else {
                    let (next, release) = write_gate();
                    at_write = next;
                    let _ = std::mem::replace(&mut write_release, release).map(|r| r.send(()));
                    continue;
                }
                let _ = write_release.take().map(|r| r.send(()));
            }
            entered = &mut at_record, if !recorded => {
                entered.expect("a record gate was dropped unentered");
                if !frozen() {
                    let (next, release) = record_gate();
                    at_record = next;
                    let _ = std::mem::replace(&mut record_release, release).map(|r| r.send(()));
                    continue;
                }
                // The drawing's record write is held: no write of the
                // document's file may come meanwhile.
                let held_until = tokio::time::Instant::now() + DRAWING_RECORD_HELD;
                while !written {
                    tokio::select! {
                        entered = &mut at_write => {
                            entered.expect("a write gate was dropped unentered");
                            if frozen() {
                                written = true;
                                out_of_order = true;
                                let _ = write_release.take().map(|r| r.send(()));
                            } else {
                                let (next, release) = write_gate();
                                at_write = next;
                                let _ = std::mem::replace(&mut write_release, release)
                                    .map(|r| r.send(()));
                            }
                        }
                        () = tokio::time::sleep_until(held_until) => break,
                    }
                }
                recorded = true;
                let _ = record_release.take().map(|r| r.send(()));
            }
            () = tokio::time::sleep(GATE_BOUND) => {
                panic!("neither a gated step nor the end of the task within {GATE_BOUND:?}")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use changes::Section;
    use serde_json::{json, Value};
    use tempfile::TempDir;

    struct Fixture {
        _cfg: TempDir,
        root: TempDir,
        workspace: Arc<Workspace>,
        registry: Arc<DocRegistry>,
        self_writes: SelfWrites,
    }

    fn fixture(files: &[(&str, &str)]) -> Fixture {
        let cfg = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        for (path, content) in files {
            workspace.write_text(path, content).unwrap();
        }
        Fixture {
            _cfg: cfg,
            root,
            workspace,
            registry: Arc::new(DocRegistry::new()),
            self_writes: SelfWrites::new(),
        }
    }

    impl Fixture {
        /// Stage an external edit: write the bytes, then move the file's
        /// mtime, so the divergence is the test's own input rather than a
        /// property of the filesystem clock.
        ///
        /// `Workspace::write_text` does not reliably move `mtime_ns` --
        /// two atomic writes to one path can land on the same nanosecond
        /// -- so a test that writes bytes alone is asserting against a
        /// divergence the session may never see. This is the construction
        /// `scene_sessions` settled on in v0.87.0 for the same hazard
        /// (`scene_sessions/mod.rs`, `external_write` / `advance_mtime`),
        /// copied rather than reinvented.
        fn external_write(&self, path: &str, content: &str) {
            self.workspace.write_text(path, content).unwrap();
            self.advance_mtime(path);
        }

        /// Stage an external edit that lands inside the window the
        /// session's token names: the bytes move, the timestamp does not.
        ///
        /// That is what an mtime-preserving writer does (`rsync --times`,
        /// a restore from backup, a tool that resets timestamps), and what
        /// a filesystem whose timestamp granularity is coarser than the
        /// gap between two writes does by itself. The session's CAS then
        /// refuses on `expected_disk` while its token still matches, which
        /// is the collision `expected_disk` exists to catch. Mirrored from
        /// `scene_sessions/mod.rs`'s `external_write_keeping_mtime`.
        fn external_write_keeping_mtime(&self, path: &str, content: &str, mtime_ns: i64) {
            self.workspace.write_text(path, content).unwrap();
            let file = std::fs::OpenOptions::new()
                .write(true)
                .open(self.root.path().join(path))
                .unwrap();
            let stamp = UNIX_EPOCH + Duration::from_nanos(mtime_ns as u64);
            file.set_times(std::fs::FileTimes::new().set_modified(stamp))
                .unwrap();
        }

        /// Move `path`'s mtime strictly forward. Relative to the current
        /// value, so it outruns whatever the write stamped without
        /// depending on the clock having advanced at all -- which is why
        /// this replaces a sleep rather than shortening one.
        fn advance_mtime(&self, path: &str) {
            let file = std::fs::OpenOptions::new()
                .write(true)
                .open(self.root.path().join(path))
                .unwrap();
            let advanced = file.metadata().unwrap().modified().unwrap() + Duration::from_secs(1);
            file.set_times(std::fs::FileTimes::new().set_modified(advanced))
                .unwrap();
        }
    }

    /// Attach as a client that names no session object: a first attach, or
    /// with `version` a resume, which, naming no object, gets a snapshot.
    async fn attach(
        fx: &Fixture,
        path: &str,
        window: &str,
        version: Option<u64>,
    ) -> (DocAttachHandle, mpsc::UnboundedReceiver<String>) {
        attach_naming(fx, path, window, version, None).await
    }

    /// Attach as a client that resumes from `version` and names the session
    /// object `epoch` beside it.
    async fn attach_naming(
        fx: &Fixture,
        path: &str,
        window: &str,
        version: Option<u64>,
        epoch: Option<&str>,
    ) -> (DocAttachHandle, mpsc::UnboundedReceiver<String>) {
        let mut handle = fx
            .registry
            .attach(
                &fx.workspace,
                path,
                window,
                version.map(|version| Resume { version, epoch }),
            )
            .await
            .expect("attach");
        let frames = handle.take_frames();
        (handle, frames)
    }

    /// Resume `path` from `version` as a client of this release does, naming
    /// the session object that holds the path.
    async fn resume(
        fx: &Fixture,
        path: &str,
        window: &str,
        version: u64,
    ) -> (DocAttachHandle, mpsc::UnboundedReceiver<String>) {
        let epoch = fx
            .registry
            .get(path)
            .map(|session| session.epoch().to_string());
        attach_naming(fx, path, window, Some(version), epoch.as_deref()).await
    }

    /// A session an attach builds from its recovery record is built on the
    /// blocking pool, the record's merge with the disk included: on a runtime
    /// whose only worker is the test's own thread, the build runs on another.
    #[tokio::test]
    async fn an_attach_builds_a_session_from_its_record_on_the_blocking_pool() {
        let path = "built-on-the-pool.md";
        let fx = fixture(&[(path, "one\ntwo\n")]);
        leave_dirty_record_in(&fx.workspace, path, serde_json::json!([[0, "zero\n"], 8])).await;
        // The file moved on as well, so the build merges the two.
        fx.workspace.write_text(path, "one\ntwo\nthree\n").unwrap();
        let built = crate::collab_sessions::worked_on::watch(path);
        let (handle, _frames) = attach(&fx, path, "w1", None).await;
        assert_eq!(
            handle.session().authority_view().0,
            "zero\none\ntwo\nthree\n",
            "fixture: the record's text merged with the file's"
        );
        let thread = built
            .try_recv()
            .expect("the attach built the session from its record");
        assert_ne!(
            thread,
            std::thread::current().id(),
            "the attach built the session from its record on the runtime's worker"
        );
    }

    #[tokio::test]
    async fn corrupt_recovery_sidecar_falls_back_to_fresh_disk_open() {
        let fx = fixture(&[("a.md", "fresh disk")]);
        let sidecar = sidecar_record(&fx, "a.md");
        std::fs::create_dir_all(sidecar.parent().unwrap()).unwrap();
        std::fs::write(sidecar, b"{not json").unwrap();

        let (handle, _frames) = attach(&fx, "a.md", "w1", None).await;
        assert_eq!(handle.session().authority_view().0, "fresh disk");
    }

    /// Where a document's recovery record lives: under the workspace's
    /// sidecar directory in the chan home, outside the workspace's tree.
    fn sidecar_record(fx: &Fixture, path: &str) -> std::path::PathBuf {
        fx.workspace
            .paths()
            .root
            .join("editor-sessions/v1/documents")
            .join(format!("{path}.json"))
    }

    #[tokio::test]
    async fn unsaved_authority_is_recorded_in_the_workspaces_sidecar() {
        let fx = fixture(&[("a.md", "base")]);
        let (handle, _frames) = attach(&fx, "a.md", "w1", None).await;
        handle
            .push(0, None, vec![update("c1", json!([4, [0, "x"]]))])
            .unwrap();
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;

        let record = sidecar_record(&fx, "a.md");
        assert!(
            record.is_file(),
            "the recovery record is not in the workspace's sidecar directory"
        );
        let record: Value = serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
        assert_eq!(record["authority"], "basex");
    }

    #[tokio::test]
    async fn recording_unsaved_authority_writes_no_chan_entry_into_the_workspace() {
        let fx = fixture(&[("a.md", "base")]);
        let (handle, _frames) = attach(&fx, "a.md", "w1", None).await;
        handle
            .push(0, None, vec![update("c1", json!([4, [0, "x"]]))])
            .unwrap();
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;

        assert!(
            !fx.root.path().join(".chan").exists(),
            "recording unsaved authority wrote a .chan entry into the workspace"
        );
    }

    /// A record an earlier version left in the workspace's own tree is not
    /// read: a session opened beside it starts from the file on disk.
    #[tokio::test]
    async fn a_record_left_in_the_workspace_tree_offers_no_recovery() {
        let fx = fixture(&[("a.md", "base")]);
        let (handle, _frames) = attach(&fx, "a.md", "w1", None).await;
        handle
            .push(0, None, vec![update("c1", json!([4, [0, "x"]]))])
            .unwrap();
        let left = handle
            .session()
            .record_capture()
            .expect("a dirty session has a record");
        let old_place = fx
            .root
            .path()
            .join(".chan/editor-sessions/v1/documents/a.md.json");
        std::fs::create_dir_all(old_place.parent().unwrap()).unwrap();
        std::fs::write(&old_place, serde_json::to_vec(&left).unwrap()).unwrap();

        let restarted = Arc::new(DocRegistry::new());
        let reopened = restarted
            .attach(&fx.workspace, "a.md", "w2", None)
            .await
            .expect("attach beside the left record");
        assert_eq!(
            reopened.session().authority_view().0,
            "base",
            "a recovery record left in the workspace tree was offered"
        );
        assert!(old_place.is_file(), "the old record was deleted");
        assert!(
            !sidecar_record(&fx, "a.md").exists(),
            "the old record was migrated into the sidecar"
        );
    }

    /// Drain everything currently enqueued. All enqueues under test
    /// happen synchronously before this runs, so nothing is racy.
    fn drain(rx: &mut mpsc::UnboundedReceiver<String>) -> Vec<Value> {
        let mut out = Vec::new();
        while let Ok(s) = rx.try_recv() {
            out.push(serde_json::from_str(&s).unwrap());
        }
        out
    }

    fn update(client: &str, changes: Value) -> UpdateJson {
        UpdateJson {
            client_id: client.into(),
            changes: serde_json::from_value(changes).expect("valid change set"),
        }
    }

    fn backdate_dirty(session: &Arc<DocSession>) {
        let mut st = session.lock_state();
        st.session_state = SessionState::Dirty {
            since: Instant::now()
                .checked_sub(DOC_FLUSH_DEBOUNCE + Duration::from_millis(50))
                .unwrap(),
        };
    }

    /// Age the pending disk observation past CORROBORATE_AFTER so the
    /// next reconcile treats it as corroborated.
    fn backdate_pending_fold(session: &Arc<DocSession>) {
        let mut st = session.lock_state();
        let pending = st
            .session_state
            .content_observation_mut()
            .expect("a pending fold to age");
        *pending = Instant::now()
            .checked_sub(CORROBORATE_AFTER + Duration::from_millis(50))
            .unwrap();
    }

    /// Age the pending conflicted-side observation past
    /// CORROBORATE_AFTER so the next reconcile refreshes the retained
    /// disk side.
    fn backdate_conflict_observation(session: &Arc<DocSession>) {
        let mut st = session.lock_state();
        let pending = st
            .session_state
            .conflict_observation_mut()
            .expect("a pending conflict observation to age");
        *pending = Instant::now()
            .checked_sub(CORROBORATE_AFTER + Duration::from_millis(50))
            .unwrap();
    }

    /// Age the pending absence past CORROBORATE_AFTER so the next
    /// reconcile confirms the removal.
    fn backdate_pending_removal(session: &Arc<DocSession>) {
        session.test_backdate_pending_removal();
    }

    #[tokio::test]
    async fn attach_snapshots_and_seeds_from_disk() {
        let fx = fixture(&[("a.md", "hello")]);
        let (_h, mut rx) = attach(&fx, "a.md", "win-1", None).await;
        let frames = drain(&mut rx);
        assert_eq!(frames.len(), 1);
        let snap = &frames[0];
        assert_eq!(snap["type"], "snapshot");
        assert_eq!(snap["path"], "a.md");
        assert_eq!(snap["version"], 0);
        assert_eq!(snap["doc"], "hello");
        assert_eq!(snap["dirty"], false);
        assert!(snap["mtime_ns"].is_string());
        assert_eq!(snap["cursors"], json!([]));
    }

    #[tokio::test]
    async fn merged_outcome_preserves_durable_baseline_through_observation() {
        let fx = fixture(&[("a.md", "left\nright\n")]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        ha.session()
            .apply_replace("c1", "left local\nright\n")
            .unwrap();
        drain(&mut rx);

        let disk = "left\nright disk\n".to_string();
        std::fs::write(fx.root.path().join("a.md"), &disk).unwrap();
        let stat = fx.workspace.stat("a.md").unwrap();
        let merged = "left local\nright disk\n".to_string();
        ha.session()
            .apply_merge_outcome(disk.clone(), &stat, MergeOutcome::Merged(merged.clone()));

        assert_eq!(ha.session().authority_view().0, merged);
        let mut st = ha.session().lock_state();
        assert!(matches!(st.session_state, SessionState::Dirty { .. }));
        assert_eq!(st.baseline.content, disk);
        assert_eq!(st.baseline.content_hash, content_hash(&disk));
        assert_eq!(st.baseline.mtime_ns, stat.mtime_ns);
        assert_eq!(st.baseline.authority_version, st.version);

        let baseline = (
            st.baseline.content.clone(),
            st.baseline.content_hash,
            st.baseline.mtime_ns,
            st.baseline.authority_version,
        );
        st.session_state
            .observe_content(content_hash("next disk"), Some(99));
        assert!(matches!(
            st.session_state,
            SessionState::Observing {
                dirty_since: Some(_),
                ..
            }
        ));
        assert_eq!(
            baseline,
            (
                st.baseline.content.clone(),
                st.baseline.content_hash,
                st.baseline.mtime_ns,
                st.baseline.authority_version,
            ),
            "an observation cannot mutate the durable baseline"
        );
    }

    #[tokio::test]
    async fn conflict_retains_three_versions_and_pauses_flush() {
        let fx = fixture(&[("a.md", "base")]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        ha.session().apply_replace("c1", "local").unwrap();
        drain(&mut rx);

        let disk = "external".to_string();
        std::fs::write(fx.root.path().join("a.md"), &disk).unwrap();
        let stat = fx.workspace.stat("a.md").unwrap();
        ha.session()
            .apply_merge_outcome(disk.clone(), &stat, MergeOutcome::Conflict);

        let first_id = {
            let st = ha.session().lock_state();
            let SessionState::Conflicted(conflict) = &st.session_state else {
                panic!("overlap must enter Conflicted");
            };
            assert_eq!(conflict.baseline_version, content_hash("base"));
            assert_eq!(conflict.disk_version, content_hash(&disk));
            assert_eq!(conflict.authority_version, st.version);
            assert_eq!(conflict.disk_mtime_ns, stat.mtime_ns);
            assert_eq!(conflict.disk_version, content_hash(&disk));
            assert_eq!(st.baseline.content, "base");
            assert_eq!(st.baseline.mtime_ns, st.flushed_mtime_ns);
            assert_eq!(st.baseline.authority_version, 0);
            conflict.id.clone()
        };

        ha.session()
            .apply_merge_outcome(disk.clone(), &stat, MergeOutcome::Conflict);
        ha.session().apply_replace("c2", "local continued").unwrap();
        {
            let st = ha.session().lock_state();
            let SessionState::Conflicted(conflict) = &st.session_state else {
                panic!("collaboration must remain conflicted");
            };
            assert_eq!(conflict.id, first_id, "conflict id must stay stable");
            assert_eq!(conflict.authority_version, st.version);
        }
        assert!(
            ha.session().begin_flush().is_none(),
            "automatic flush pauses in Conflicted"
        );
        assert!(
            !flush_session(ha.session(), &fx.workspace, &fx.self_writes).await,
            "a forced flush must not report a conflict as durable"
        );
    }

    #[tokio::test]
    async fn disk_equal_to_dirty_authority_advances_baseline_and_cleans() {
        let fx = fixture(&[("a.md", "base")]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        ha.session().apply_replace("c1", "local").unwrap();
        drain(&mut rx);

        std::fs::write(fx.root.path().join("a.md"), "local").unwrap();
        ha.session().lock_state().flushed_mtime_ns = None;
        reconcile_session(ha.session(), &fx.workspace).await;

        let st = ha.session().lock_state();
        assert!(matches!(st.session_state, SessionState::Clean));
        assert_eq!(st.baseline.content, "local");
        assert_eq!(st.baseline.content_hash, content_hash("local"));
        assert_eq!(st.baseline.mtime_ns, st.flushed_mtime_ns);
        assert_eq!(st.baseline.authority_version, st.version);
    }

    /// A session that holds no file time judges a write that names only its
    /// version and object by that version, held against what the write's
    /// route found at the path: nothing looked for is the missing
    /// precondition, a regular file is refused naming its time, and only no
    /// file lets the write apply. A refused write takes nothing.
    #[tokio::test]
    async fn a_version_only_write_applies_only_where_its_route_found_no_file() {
        let fx = fixture(&[("a.md", "base")]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        ha.session().lock_state().flushed_mtime_ns = None;
        let epoch = ha.session().epoch().to_string();
        let named = |at_path| WritePreconditions {
            authority_version: Some(0),
            authority_epoch: Some(epoch.clone()),
            at_path,
            ..WritePreconditions::default()
        };
        let shape = |outcome| match outcome {
            HttpReplaceOutcome::Applied { version } => ("applied", version, None),
            HttpReplaceOutcome::PreconditionRequired {
                current_version,
                disk_mtime_ns,
            } => ("required", current_version, disk_mtime_ns),
            HttpReplaceOutcome::FileAtPath {
                current_version,
                disk_mtime_ns,
            } => ("file at path", current_version, disk_mtime_ns),
            _ => ("another answer", 0, None),
        };
        let mut answers = Vec::new();
        for at_path in [PathLook::NotLooked, PathLook::File { mtime_ns: Some(7) }] {
            let outcome = ha
                .session()
                .apply_http_replace("$http", "mine", named(at_path), &Freezes::default())
                .await
                .unwrap();
            answers.push(shape(outcome));
        }
        assert_eq!(
            answers,
            [("required", 0, None), ("file at path", 0, Some(7))],
            "(answer, version, file time) for nothing looked for, then a file"
        );
        assert_eq!(
            (
                ha.session().authority_view().0,
                ha.session().lock_state().version,
                drain(&mut rx).len(),
            ),
            ("base".to_string(), 0, 0),
            "a refused write takes nothing"
        );

        let outcome = ha
            .session()
            .apply_http_replace(
                "$http",
                "mine",
                named(PathLook::NoFile),
                &Freezes::default(),
            )
            .await
            .unwrap();
        assert_eq!(shape(outcome), ("applied", 1, None));
        assert_eq!(ha.session().authority_view().0, "mine");
    }

    /// A whole-text replacement reaches the clients as one replaced span per
    /// changed line hunk, each over the hunk's whole lines. The line between
    /// two changed lines is retained, so a client's unconfirmed edit there
    /// maps exactly instead of being consumed by one span over everything
    /// between the first and the last difference. Both authors that replace
    /// whole text log it this way.
    #[tokio::test]
    async fn whole_text_replacements_log_one_span_per_line_hunk() {
        let fx = fixture(&[("a.md", "one\ntwo\nthree\n")]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);

        let outcome = ha
            .session()
            .apply_http_replace(
                "$http",
                "ONE\ntwo\nthreE\n",
                current_preconditions(ha.session()),
                &Freezes::default(),
            )
            .await
            .unwrap();
        assert!(matches!(outcome, HttpReplaceOutcome::Applied { .. }));
        let frames = drain(&mut rx);
        assert_eq!(frames.len(), 1, "one update frame: {frames:?}");
        assert_eq!(frames[0]["type"], "updates");
        assert_eq!(frames[0]["version"], 0);
        assert_eq!(frames[0]["updates"][0]["clientID"], "$http");
        assert_eq!(
            frames[0]["updates"][0]["changes"],
            json!([[4, "ONE", ""], 4, [6, "threE", ""]])
        );
        assert_eq!(ha.session().lock_state().version, 1);

        assert!(flush_session(ha.session(), &fx.workspace, &fx.self_writes).await);
        drain(&mut rx);
        fx.external_write("a.md", "ONE\ntwo!\nthreE\nfour\n");
        reconcile_session(ha.session(), &fx.workspace).await;
        assert_eq!(ha.session().authority_view().0, "ONE\ntwo!\nthreE\nfour\n");
        let frames = drain(&mut rx);
        assert_eq!(frames.len(), 1, "one update frame: {frames:?}");
        assert_eq!(frames[0]["version"], 1);
        assert_eq!(frames[0]["updates"][0]["clientID"], "$disk");
        assert_eq!(
            frames[0]["updates"][0]["changes"],
            json!([4, [4, "two!", ""], 6, [0, "four", ""]])
        );
        assert_eq!(ha.session().lock_state().version, 2);
    }

    /// A write that names its base hash is judged by the text alone when it
    /// is checked again after its off-lock diff, so it is taken where the
    /// version moved meanwhile with the text back at its base (a peer's edit
    /// and its undo), as at its first look. The update it logs turns the text
    /// it replaces into the write's exactly.
    #[tokio::test]
    async fn a_base_hash_write_whose_version_moved_while_it_diffed_is_taken_exactly() {
        let base = "one\ntwo\nthree\n";
        let fx = fixture(&[("a.md", base)]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        let session = Arc::clone(ha.session());
        let preconditions = WritePreconditions {
            base_sha256: Some(chan_workspace::loaded_text_sha256(base)),
            ..current_preconditions(&session)
        };
        let mut moved = false;
        on_off_lock_diff(&session, move |session| {
            if !std::mem::replace(&mut moved, true) {
                session.apply_replace("peer", "one\nTWO\nthree\n").unwrap();
                session.apply_replace("peer", base).unwrap();
            }
        });
        let new = "one\ntwo\nthree\nfour\n";
        let outcome = session
            .apply_http_replace("$http", new, preconditions, &Freezes::default())
            .await
            .unwrap();
        let st = session.lock_state();
        let logged = st.log.back().expect("the write's update");
        let replayed = changes::apply(base, changes::utf16_len(base), &logged.changes)
            .map(|applied| applied.text)
            .ok();
        assert_eq!(
            (
                matches!(outcome, HttpReplaceOutcome::Applied { .. }),
                st.version,
                logged.client_id.as_str(),
                replayed,
                st.text.as_str(),
            ),
            (true, 3, "$http", Some(new.to_string()), new),
            "(taken, the version after a peer's edit, its undo and the write, the author of the \
             last update, that update applied to the text it replaced, the text)"
        );
    }

    /// The preconditions of an HTTP write that read the session's current
    /// version and disk token.
    fn current_preconditions(session: &DocSession) -> WritePreconditions {
        let view = session.http_write_view();
        WritePreconditions {
            expected_mtime: None,
            expected_mtime_ns: view.disk_mtime_ns,
            authority_version: Some(view.authority_version),
            authority_epoch: view.epoch,
            ..WritePreconditions::default()
        }
    }

    /// Run `probe` each time a whole-text replacement has diffed off the
    /// state lock, before it takes the lock again to commit.
    fn on_off_lock_diff(session: &DocSession, probe: impl FnMut(&DocSession) + Send + 'static) {
        *session
            .off_lock_probe
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(Box::new(probe));
    }

    /// A probe that counts its runs and fails when the state lock is held.
    fn counting_probe(
        then: impl Fn(&DocSession, usize) + Send + 'static,
    ) -> (Arc<AtomicUsize>, impl FnMut(&DocSession) + Send + 'static) {
        let runs = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&runs);
        let probe = move |session: &DocSession| {
            assert!(
                session.state.try_lock().is_ok(),
                "the state lock is held while a replacement diffs"
            );
            then(session, counted.fetch_add(1, Ordering::SeqCst));
        };
        (runs, probe)
    }

    /// Removes its client id's diff hook when dropped, the test's panics
    /// included.
    struct DiffHookSet(&'static str);

    impl Drop for DiffHookSet {
        fn drop(&mut self) {
            DIFF_HOOKS
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .retain(|(id, _)| id != self.0);
        }
    }

    /// Run `hook` inside `synthetic_changes` each time it diffs for
    /// `client_id`, until the returned value drops.
    fn on_diff(client_id: &'static str, hook: impl FnMut() + Send + 'static) -> DiffHookSet {
        DIFF_HOOKS
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push((client_id.to_owned(), Box::new(hook)));
        DiffHookSet(client_id)
    }

    /// The write's diff runs while the state lock is free and on a thread of
    /// its own: inside the diff itself the lock can be taken, every time it
    /// diffs, and the diff is not on the runtime's one thread, which runs
    /// the write.
    #[tokio::test]
    async fn an_http_replacement_diffs_off_the_state_lock() {
        const WRITER: &str = "$http-diffs-off-the-lock";
        let fx = fixture(&[("a.md", "one\ntwo\nthree\n")]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        let session = Arc::downgrade(ha.session());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let saw = Arc::clone(&seen);
        let _hook = on_diff(WRITER, move || {
            let free = session
                .upgrade()
                .is_some_and(|session| session.state.try_lock().is_ok());
            saw.lock()
                .unwrap()
                .push((free, std::thread::current().id()));
        });

        let outcome = tokio::time::timeout(
            Duration::from_secs(30),
            ha.session().apply_http_replace(
                WRITER,
                "one\nTWO\nthree\n",
                current_preconditions(ha.session()),
                &Freezes::default(),
            ),
        )
        .await
        .expect("the write settles")
        .unwrap();
        let seen = seen.lock().unwrap().clone();
        assert!(!seen.is_empty(), "the write never diffed");
        assert!(
            seen.iter().all(|&(free, _)| free),
            "the state lock is held while the write diffs: {seen:?}"
        );
        let runtime = std::thread::current().id();
        assert!(
            seen.iter().all(|&(_, thread)| thread != runtime),
            "the write diffs on the runtime's thread: {seen:?}"
        );
        assert!(matches!(outcome, HttpReplaceOutcome::Applied { .. }));
        let frames = drain(&mut rx);
        assert_eq!(frames.len(), 1, "{frames:?}");
        assert_eq!(frames[0]["updates"][0]["clientID"], WRITER);
        assert_eq!(
            frames[0]["updates"][0]["changes"],
            json!([4, [4, "TWO", ""], 6])
        );
    }

    /// An update that lands while the write diffs moves the version the
    /// write named: the write is answered stale and logs nothing.
    #[tokio::test]
    async fn an_http_replacement_whose_session_moves_while_it_diffs_is_stale() {
        let fx = fixture(&[("a.md", "one\ntwo\nthree\n")]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        let (runs, probe) = counting_probe(|session, _| {
            session
                .apply_replace("peer", "one\ntwo\nthree\nfour\n")
                .unwrap();
        });
        on_off_lock_diff(ha.session(), probe);

        let outcome = ha
            .session()
            .apply_http_replace(
                "$http",
                "one\nTWO\nthree\n",
                current_preconditions(ha.session()),
                &Freezes::default(),
            )
            .await
            .unwrap();
        assert!(
            matches!(
                outcome,
                HttpReplaceOutcome::Stale {
                    current_version: 1,
                    ..
                }
            ),
            "the write is not answered stale"
        );
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert_eq!(ha.session().authority_view().0, "one\ntwo\nthree\nfour\n");
        let frames = drain(&mut rx);
        assert_eq!(frames.len(), 1, "only the peer's update: {frames:?}");
        assert_eq!(frames[0]["updates"][0]["clientID"], "peer");
    }

    /// A peer's edit that lands while a clean session's disk change diffs
    /// makes the session dirty, and a read merges into dirty text only once
    /// it has held: the fold merges nothing and records the read, and the
    /// reconcile after it has held merges it, so the peer's edit survives
    /// and the update applies to the text the session then holds.
    #[tokio::test]
    async fn a_clean_fold_whose_session_turns_dirty_while_it_diffs_waits_for_its_read_to_hold() {
        let fx = fixture(&[("a.md", "a\nb\nc\n")]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        let (runs, probe) = counting_probe(|session, run| {
            if run == 0 {
                session.apply_replace("peer", "A\nb\nc\n").unwrap();
            }
        });
        on_off_lock_diff(ha.session(), probe);

        fx.external_write("a.md", "a\nb\nC\n");
        reconcile_session(ha.session(), &fx.workspace).await;
        assert_eq!(
            ha.session().authority_view().0,
            "A\nb\nc\n",
            "a read that has not held merged into dirty text"
        );
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        {
            let st = ha.session().lock_state();
            assert!(st.session_state.is_dirty());
            assert!(
                matches!(
                    st.session_state.content_observation(),
                    Some((hash, _, _)) if hash == content_hash("a\nb\nC\n")
                ),
                "the read is not recorded to be corroborated"
            );
        }
        let frames = drain(&mut rx);
        assert_eq!(frames.len(), 1, "only the peer's update: {frames:?}");
        assert_eq!(frames[0]["updates"][0]["clientID"], "peer");

        backdate_pending_fold(ha.session());
        reconcile_session(ha.session(), &fx.workspace).await;
        assert_eq!(ha.session().authority_view().0, "A\nb\nC\n");
        assert_eq!(runs.load(Ordering::SeqCst), 2);
        let frames = drain(&mut rx);
        assert_eq!(frames.len(), 1, "{frames:?}");
        assert_eq!(frames[0]["version"], 1);
        assert_eq!(frames[0]["updates"][0]["clientID"], "$disk");
        assert_eq!(frames[0]["updates"][0]["changes"], json!([4, [2, "C", ""]]));
    }

    /// A fold of a read that has held, into a dirty session, that loses the
    /// race on every attempt off the lock is computed under it, within the
    /// budget the lock allows, and still merges.
    #[tokio::test]
    async fn a_disk_fold_that_keeps_losing_the_race_folds_under_the_lock() {
        let fx = fixture(&[("a.md", "a\nb\nc\n")]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        ha.session().apply_replace("c1", "a\nB\nc\n").unwrap();
        fx.external_write("a.md", "a\nb\nC\n");
        reconcile_session(ha.session(), &fx.workspace).await;
        backdate_pending_fold(ha.session());
        drain(&mut rx);
        let (runs, probe) = counting_probe(|session, run| {
            let top = "p\n".repeat(run + 1);
            session
                .apply_replace("peer", &format!("{top}a\nB\nc\n"))
                .unwrap();
        });
        on_off_lock_diff(ha.session(), probe);

        tokio::time::timeout(
            Duration::from_secs(30),
            reconcile_session(ha.session(), &fx.workspace),
        )
        .await
        .expect("the fold settles");
        assert_eq!(runs.load(Ordering::SeqCst), OFF_LOCK_ATTEMPTS);
        let top = "p\n".repeat(OFF_LOCK_ATTEMPTS);
        assert_eq!(ha.session().authority_view().0, format!("{top}a\nB\nC\n"));
        let frames = drain(&mut rx);
        let last = frames.last().expect("frames");
        assert_eq!(last["updates"][0]["clientID"], "$disk");
        assert_eq!(
            last["updates"][0]["changes"],
            json!([2 * OFF_LOCK_ATTEMPTS + 4, [2, "C", ""]])
        );
    }

    /// A dirty fold that loses the race on every attempt off the lock still
    /// merges edits that do not overlap: the merge under the lock runs within
    /// the budget off it, paid once. Its 40,000 lines a text are past the
    /// budget a diff under the lock gets.
    #[tokio::test]
    async fn a_dirty_fold_that_keeps_losing_the_race_still_merges() {
        let ancestor: String = (0..40_000).map(|i| format!("line {i}\n")).collect();
        let fx = fixture(&[("a.md", ancestor.as_str())]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        let local = ancestor.replacen("line 1\n", "line one\n", 1);
        ha.session().apply_replace("c1", &local).unwrap();
        drain(&mut rx);
        let raced = local.clone();
        let (runs, probe) = counting_probe(move |session, run| {
            let top = "p\n".repeat(run + 1);
            session
                .apply_replace("peer", &format!("{top}{raced}"))
                .unwrap();
        });
        on_off_lock_diff(ha.session(), probe);

        let disk = ancestor.replacen("line 39998\n", "line 39998 disk\n", 1);
        fx.external_write("a.md", &disk);
        let stat = fx.workspace.stat("a.md").unwrap();
        tokio::time::timeout(
            Duration::from_secs(60),
            ha.session().merge_disk_now(disk, &stat, true, true),
        )
        .await
        .expect("the fold settles");
        assert_eq!(runs.load(Ordering::SeqCst), OFF_LOCK_ATTEMPTS);
        let top = "p\n".repeat(OFF_LOCK_ATTEMPTS);
        let merged = format!(
            "{top}{}",
            local.replacen("line 39998\n", "line 39998 disk\n", 1)
        );
        {
            let st = ha.session().lock_state();
            assert!(
                !matches!(st.session_state, SessionState::Conflicted(_)),
                "edits that do not overlap became a conflict"
            );
            assert!(st.text == merged, "the authority is not the merge");
        }
        let frames = drain(&mut rx);
        let last = frames.last().expect("frames");
        assert_eq!(last["updates"][0]["clientID"], "$disk");
        let before = merged.find("line 39998 disk\n").unwrap();
        assert_eq!(
            last["updates"][0]["changes"],
            json!([before, [11, "line 39998 disk", ""], 11])
        );
    }

    /// A dirty fold merged under the lock after losing every race off it
    /// diffs its update within the budget under the lock: the disk changed
    /// every other line of 3,000, which merges within the budget off the
    /// lock but is past the one under it, so the update is one span over the
    /// changed lines.
    #[tokio::test]
    async fn a_dirty_fold_that_keeps_losing_the_race_diffs_its_update_under_the_lock() {
        let ancestor: String = (0..3000).map(|i| format!("line {i}\n")).collect();
        let fx = fixture(&[("a.md", ancestor.as_str())]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        let local = ancestor.replacen("line 1\n", "line one\n", 1);
        ha.session().apply_replace("c1", &local).unwrap();
        drain(&mut rx);
        let raced = local.clone();
        let (runs, probe) = counting_probe(move |session, run| {
            let top = "p\n".repeat(run + 1);
            session
                .apply_replace("peer", &format!("{top}{raced}"))
                .unwrap();
        });
        on_off_lock_diff(ha.session(), probe);

        let disk_line = |i: usize, line: &str| {
            if i >= 4 && i.is_multiple_of(2) {
                format!("LINE {i}\n")
            } else {
                line.to_owned()
            }
        };
        let disk: String = (0..3000)
            .map(|i| disk_line(i, &format!("line {i}\n")))
            .collect();
        fx.external_write("a.md", &disk);
        let stat = fx.workspace.stat("a.md").unwrap();
        tokio::time::timeout(
            Duration::from_secs(60),
            ha.session().merge_disk_now(disk, &stat, true, true),
        )
        .await
        .expect("the fold settles");
        assert_eq!(runs.load(Ordering::SeqCst), OFF_LOCK_ATTEMPTS);
        let top = "p\n".repeat(OFF_LOCK_ATTEMPTS);
        let authority = format!("{top}{local}");
        let merged: String = top.clone()
            + &local
                .split_inclusive('\n')
                .enumerate()
                .map(|(i, line)| disk_line(i, line))
                .collect::<String>();
        {
            let st = ha.session().lock_state();
            assert!(
                !matches!(st.session_state, SessionState::Conflicted(_)),
                "edits that do not overlap became a conflict"
            );
            assert!(st.text == merged, "the authority is not the merge");
        }
        let frames = drain(&mut rx);
        let last = frames.last().expect("frames");
        assert_eq!(last["updates"][0]["clientID"], "$disk");
        let head = merged.find("LINE 4\n").unwrap();
        let tail = "line 2999\n".len();
        assert_eq!(
            last["updates"][0]["changes"],
            serde_json::to_value(one_span_of_lines(&authority, &merged, head, tail)).unwrap()
        );
    }

    /// A reload whose authority moves while it diffs diffs again, so the
    /// update it logs turns the text the session then holds into the disk's.
    #[tokio::test]
    async fn a_reload_diffs_again_when_the_authority_moves_while_it_diffs() {
        let fx = fixture(&[("a.md", "a\nb\nc\n")]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        let (runs, probe) = counting_probe(|session, run| {
            if run == 0 {
                session.apply_replace("peer", "a\nb\nc\nd\n").unwrap();
            }
        });
        on_off_lock_diff(ha.session(), probe);

        fx.external_write("a.md", "a\nB\nc\n");
        assert_eq!(
            ha.session()
                .reload_from_disk(&fx.workspace, &Freezes::default(), &ChosenOver::UNNAMED)
                .await,
            Resolution::Resolved
        );
        assert_eq!(ha.session().authority_view().0, "a\nB\nc\n");
        assert_eq!(runs.load(Ordering::SeqCst), 2);
        let frames = drain(&mut rx);
        assert_eq!(frames[0]["updates"][0]["clientID"], "peer");
        assert_eq!(frames[1]["version"], 1);
        assert_eq!(frames[1]["updates"][0]["clientID"], "$disk");
        assert_eq!(
            frames[1]["updates"][0]["changes"],
            json!([2, [2, "B", ""], 2, [2]])
        );
    }

    #[tokio::test]
    async fn an_http_replacement_of_a_2_mib_document_logs_its_line_hunks() {
        // Just under 2 MiB: 49,900 lines of 42 bytes, every sixteenth of the
        // first 48,000 changed.
        let line = |i: usize, changed: bool| {
            let word = ["alpha", "beta ", "gamma", "delta"][i % 4];
            let head = if changed { "LINE" } else { "line" };
            format!("{head} {i:05} {word} {:>24}\n", i * 7919 % 100_003)
        };
        let old: String = (0..49_900).map(|i| line(i, false)).collect();
        let new: String = (0..49_900)
            .map(|i| line(i, i < 48_000 && i % 16 == 3))
            .collect();
        let fx = fixture(&[("a.md", old.as_str())]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);

        let outcome = ha
            .session()
            .apply_http_replace(
                "$http",
                &new,
                current_preconditions(ha.session()),
                &Freezes::default(),
            )
            .await
            .unwrap();
        assert!(matches!(outcome, HttpReplaceOutcome::Applied { .. }));
        assert_eq!(ha.session().authority_view().0, new);
        let frames = drain(&mut rx);
        let sections = frames[0]["updates"][0]["changes"]
            .as_array()
            .expect("a change set");
        let edits = sections.iter().filter(|section| section.is_array()).count();
        assert_eq!(edits, 3000);
    }

    /// `count` changed lines of 356 characters, each followed by a blank
    /// line. As line hunks each costs 380 bytes of the log, as one span 364.
    fn log_sized_pair(count: usize) -> (String, String) {
        let line = |i: usize, fill: &str| format!("{i:04}{}\n\n", fill.repeat(352));
        let old: String = (0..count).map(|i| line(i, "a")).collect();
        let new: String = (0..count).map(|i| line(i, "b")).collect();
        (old, new)
    }

    /// The log keeps a replacement's update when its line hunks alone would
    /// cost more than the log holds, so a client one version behind still
    /// catches up from the log.
    #[tokio::test]
    async fn a_replacement_whose_hunks_would_overflow_the_log_keeps_its_update() {
        let (old, new) = log_sized_pair(720);
        let fx = fixture(&[("a.md", old.as_str())]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);

        let outcome = ha
            .session()
            .apply_http_replace(
                "$http",
                &new,
                current_preconditions(ha.session()),
                &Freezes::default(),
            )
            .await
            .unwrap();
        assert!(matches!(outcome, HttpReplaceOutcome::Applied { .. }));
        let st = ha.session().lock_state();
        assert_eq!(
            (st.log_base, st.log.len()),
            (0, 1),
            "the update evicted itself from the log"
        );
        assert_eq!(st.log[0].changes, one_span_of_lines(&old, &new, 0, 1));
    }

    /// `old -> new` as one replaced span over everything between their first
    /// `head` bytes and last `tail` bytes, which the caller built as whole
    /// lines alike in both texts.
    fn one_span_of_lines(old: &str, new: &str, head: usize, tail: usize) -> ChangeSetJson {
        let mut sections = Vec::new();
        if head > 0 {
            sections.push(Section::Retain(changes::utf16_len(&old[..head])));
        }
        let lines = &new[head..new.len() - tail];
        sections.push(Section::Edit {
            del: changes::utf16_len(&old[head..old.len() - tail]),
            lines: if lines.is_empty() {
                Vec::new()
            } else {
                lines.split('\n').map(str::to_owned).collect()
            },
        });
        if tail > 0 {
            sections.push(Section::Retain(changes::utf16_len(
                &old[old.len() - tail..],
            )));
        }
        ChangeSetJson { sections }
    }

    #[test]
    fn synthetic_changes_are_one_span_where_the_hunks_would_overflow_the_log() {
        let author = "$http";
        let (old, new) = log_sized_pair(689);
        let hunks = changes::line_hunk_diff(&old, &new, DiffBudget::OffLock).unwrap();
        assert!(changeset_cost(&hunks) + author.len() <= DOC_LOG_MAX_BYTES);
        assert_eq!(
            synthetic_changes(&old, &new, author, DiffBudget::OffLock),
            hunks
        );

        // Only the closing blank line is alike at either end.
        let (old, new) = log_sized_pair(690);
        let hunks = changes::line_hunk_diff(&old, &new, DiffBudget::OffLock).unwrap();
        let span = one_span_of_lines(&old, &new, 0, 1);
        assert!(changeset_cost(&hunks) + author.len() > DOC_LOG_MAX_BYTES);
        assert!(changeset_cost(&span) + author.len() <= DOC_LOG_MAX_BYTES);
        assert_eq!(
            synthetic_changes(&old, &new, author, DiffBudget::OffLock),
            span
        );
    }

    /// Past the diff's budget the update is one span over the changed lines,
    /// whole: a line the writer edited in place and 9,000 lines it added
    /// after it, which put the edit distance past what the pass measures.
    #[test]
    fn synthetic_changes_are_one_span_of_whole_lines_past_the_budget() {
        let added: String = (0..9000).map(|i| format!("n{i}\n")).collect();
        let old = "keep\nthe quick fox\nend\n";
        let new = format!("keep\nthe quick brown fox\n{added}end\n");
        assert_eq!(
            changes::line_hunk_diff(old, &new, DiffBudget::OffLock),
            None
        );
        assert_eq!(
            synthetic_changes(old, &new, DISK_CLIENT, DiffBudget::OffLock),
            one_span_of_lines(old, &new, 5, 4)
        );
    }

    /// `count` one-character lines deleted, each before a kept line of
    /// `kept` characters.
    fn deletions_between(count: usize, kept: usize) -> (String, String) {
        let keep = format!("{}\n", "k".repeat(kept));
        let old: String = (0..count).map(|_| format!("d\n{keep}")).collect();
        (old, keep.repeat(count))
    }

    #[test]
    fn synthetic_changes_are_one_span_past_twice_its_cost() {
        // As hunks each deletion costs 16 bytes with the retain after it;
        // the one span over the changed lines, all but the last kept line,
        // inserts each of those kept lines instead, at 4 bytes more than its
        // length. With 4-character lines the hunks cost just under twice the
        // span, with 3-character lines just over.
        let (old, new) = deletions_between(100, 4);
        let hunks = changes::line_hunk_diff(&old, &new, DiffBudget::OffLock).unwrap();
        let span = one_span_of_lines(&old, &new, 0, 5);
        assert_eq!((changeset_cost(&hunks), changeset_cost(&span)), (1600, 812));
        assert_eq!(
            synthetic_changes(&old, &new, DISK_CLIENT, DiffBudget::OffLock),
            hunks
        );

        let (old, new) = deletions_between(100, 3);
        let hunks = changes::line_hunk_diff(&old, &new, DiffBudget::OffLock).unwrap();
        let span = one_span_of_lines(&old, &new, 0, 4);
        assert_eq!((changeset_cost(&hunks), changeset_cost(&span)), (1600, 713));
        assert_eq!(
            synthetic_changes(&old, &new, DISK_CLIENT, DiffBudget::OffLock),
            span
        );
    }

    /// 140,000 short lines, an edit to the first on one side and a line
    /// added at the end on the other: they merge, but the texts hold more
    /// lines than a diff's budget.
    fn merge_past_the_budget() -> (String, String, String) {
        let ancestor: String = (0..140_000).map(|i| format!("{i}\n")).collect();
        let authority = ancestor.replacen("0\n", "zero\n", 1);
        let disk = format!("{ancestor}140000\n");
        (ancestor, authority, disk)
    }

    #[test]
    fn merge_text_snapshots_reports_a_conflict_past_the_diff_budget() {
        let (ancestor, authority, disk) = merge_past_the_budget();
        assert_eq!(
            merge_text_snapshots(&ancestor, &authority, &disk, DiffBudget::OffLock),
            None
        );
        assert_eq!(
            merge_text_snapshots("0\n1\n", "zero\n1\n", "0\n1\n2\n", DiffBudget::OffLock),
            Some("zero\n1\n2\n".into())
        );

        // One line of 6,000 distinct characters, a third of the first half
        // rewritten on one side and a third of the second half on the other:
        // the line pass conflicts and the scalar pass merges off the lock,
        // but its diffs are past the budget under it.
        let ancestor_char = |i: usize| char::from_u32(0x4e00 + i as u32).unwrap();
        let line = |a: bool, d: bool| -> String {
            (0..6000)
                .map(|i| match (i % 3 == 0, i < 3000) {
                    (true, true) if a => 'a',
                    (true, false) if d => 'd',
                    _ => ancestor_char(i),
                })
                .chain(['\n'])
                .collect()
        };
        let (ancestor, authority, disk) =
            (line(false, false), line(true, false), line(false, true));
        assert_eq!(
            merge_text_snapshots(&ancestor, &authority, &disk, DiffBudget::OffLock),
            Some(line(true, true))
        );
        assert_eq!(
            merge_text_snapshots(&ancestor, &authority, &disk, DiffBudget::UnderLock),
            None
        );
    }

    /// The scalar pass is held to the budget's item count: one line of
    /// 85,000 scalars, its first rewritten on one side and its last on the
    /// other, merges off the lock, but each of its scalar diffs reads 170,000
    /// scalars, past what a diff under the lock may.
    #[test]
    fn merge_text_snapshots_holds_the_scalar_pass_to_the_budget() {
        let scalars: Vec<char> = (0..85_000)
            .map(|i| char::from_u32(0x4e00 + i % 20_000).unwrap())
            .collect();
        let text = |first: Option<char>, last: Option<char>| -> String {
            let mut text = scalars.clone();
            if let Some(first) = first {
                text[0] = first;
            }
            if let Some(last) = last {
                text[84_999] = last;
            }
            text.into_iter().collect()
        };
        let (ancestor, authority, disk) = (
            text(None, None),
            text(Some('A'), None),
            text(None, Some('D')),
        );
        assert_eq!(
            merge_text_snapshots(&ancestor, &authority, &disk, DiffBudget::OffLock),
            Some(text(Some('A'), Some('D')))
        );
        assert_eq!(
            merge_text_snapshots(&ancestor, &authority, &disk, DiffBudget::UnderLock),
            None
        );
    }

    /// A dirty merge past the budget is the conflict: both texts are kept
    /// and the user is asked.
    #[tokio::test]
    async fn a_dirty_merge_past_the_diff_budget_enters_the_conflict() {
        let (ancestor, local, disk) = merge_past_the_budget();
        let fx = fixture(&[("a.md", ancestor.as_str())]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        ha.session().apply_replace("c1", &local).unwrap();
        drain(&mut rx);

        fx.external_write("a.md", &disk);
        let stat = fx.workspace.stat("a.md").unwrap();
        ha.session()
            .merge_disk_now(disk.clone(), &stat, true, true)
            .await;
        let st = ha.session().lock_state();
        let SessionState::Conflicted(conflict) = &st.session_state else {
            panic!("a merge past the budget must ask, not merge");
        };
        assert!(st.text == local, "the authority is not kept");
        assert!(
            conflict.disk_version == content_hash(&disk),
            "the disk text is not kept"
        );
    }

    #[tokio::test]
    async fn nonoverlapping_external_edit_merges_flushes_and_broadcasts_once() {
        let fx = fixture(&[("a.md", "alpha\nbeta\ngamma\n")]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        ha.session()
            .apply_replace("c1", "alpha local\nbeta\ngamma\n")
            .unwrap();
        drain(&mut rx);

        std::fs::write(fx.root.path().join("a.md"), "alpha\nbeta\ngamma disk\n").unwrap();
        ha.session().lock_state().flushed_mtime_ns = None;
        reconcile_session(ha.session(), &fx.workspace).await;
        backdate_pending_fold(ha.session());
        fx.registry.reconcile_pending(&fx.workspace).await;

        let merged = "alpha local\nbeta\ngamma disk\n";
        assert_eq!(ha.session().authority_view().0, merged);
        let updates = drain(&mut rx);
        assert_eq!(updates.len(), 1, "merged authority broadcasts once");
        assert_eq!(updates[0]["type"], "updates");
        assert_eq!(updates[0]["updates"][0]["clientID"], "$disk");
        // The merged line is replaced whole and the lines above it kept.
        assert_eq!(
            updates[0]["updates"][0]["changes"],
            json!([17, [6, "gamma disk", ""]])
        );

        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert_eq!(fx.workspace.read_text("a.md").unwrap(), merged);
        let flushed = drain(&mut rx);
        assert_eq!(flushed.len(), 1, "merged authority flushes once");
        assert_eq!(flushed[0]["type"], "flush");
        assert_eq!(flushed[0]["dirty"], false);
    }

    #[tokio::test]
    async fn same_line_nonoverlapping_external_edit_merges_without_conflict() {
        let baseline = "MAT-C-V1-123\n";
        let local = "MAT-C-TYPED-123 MAT-C-V1-123\n";
        let disk = "MAT-C-V2-123\n";
        let fx = fixture(&[("a.md", baseline)]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        ha.session().apply_replace("c1", local).unwrap();
        drain(&mut rx);

        fx.external_write("a.md", disk);
        let stat = fx.workspace.stat("a.md").unwrap();
        ha.session()
            .merge_disk_now(disk.to_string(), &stat, true, true)
            .await;

        assert_eq!(
            ha.session().authority_view().0,
            "MAT-C-TYPED-123 MAT-C-V2-123\n"
        );
        let updates = drain(&mut rx);
        assert_eq!(updates.len(), 1, "the merged disk edit broadcasts once");
        assert_eq!(updates[0]["type"], "updates");
        assert_eq!(updates[0]["updates"][0]["clientID"], "$disk");
        assert!(matches!(
            ha.session().lock_state().session_state,
            SessionState::Dirty { .. }
        ));
    }

    #[test]
    fn scalar_merge_preserves_unicode_and_rejects_true_overlap() {
        assert_eq!(
            merge_text_snapshots(
                "🙂 café\n",
                "note 🙂 café\n",
                "🙂 cafe\u{301}\n",
                DiffBudget::OffLock
            ),
            Some("note 🙂 cafe\u{301}\n".into())
        );
        assert_eq!(
            merge_text_snapshots(
                "same value\n",
                "same local\n",
                "same disk\n",
                DiffBudget::OffLock
            ),
            None
        );
    }

    #[test]
    fn scalar_merge_bounds_only_the_changed_span() {
        let shared = "x".repeat(300_000);
        let ancestor = format!("{shared}abc\n");
        let authority = format!("{shared}aXbc\n");
        let disk = format!("{shared}abYc\n");
        assert_eq!(
            merge_text_snapshots(&ancestor, &authority, &disk, DiffBudget::OffLock),
            Some(format!("{shared}aXbYc\n"))
        );

        let ancestor = "a".repeat(90_000);
        let authority = "b".repeat(90_000);
        let disk = "c".repeat(90_000);
        assert_eq!(
            merge_text_snapshots(&ancestor, &authority, &disk, DiffBudget::OffLock),
            None,
            "a huge divergent scalar span must stay a bounded conflict"
        );
    }

    #[tokio::test]
    async fn overlapping_external_edit_conflicts_and_reload_adopts_disk() {
        let baseline = "alpha\nbeta\n";
        let local = "alpha local\nbeta\n";
        let disk = "alpha disk\nbeta\n";
        let fx = fixture(&[("a.md", baseline)]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        ha.session().apply_replace("c1", local).unwrap();
        drain(&mut rx);

        fx.external_write("a.md", disk);
        let stat = fx.workspace.stat("a.md").unwrap();
        ha.session()
            .merge_disk_now(disk.to_string(), &stat, true, true)
            .await;
        {
            let st = ha.session().lock_state();
            let SessionState::Conflicted(conflict) = &st.session_state else {
                panic!("overlapping edits must conflict");
            };
            assert_eq!(st.baseline.content, baseline);
            assert_eq!(st.text, local);
            assert_eq!(conflict.baseline_version, content_hash(baseline));
            assert_eq!(conflict.disk_version, content_hash(disk));
            assert_eq!(conflict.authority_version, st.version);
            assert_eq!(conflict.disk_version, content_hash(disk));
        }
        // No silent winner, but a loud announcement: every attachment
        // hears the conflict the moment it latches.
        let frames = drain(&mut rx);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["type"], "conflict");
        assert_eq!(frames[0]["active"], true);

        assert_eq!(
            ha.session()
                .reload_from_disk(&fx.workspace, &Freezes::default(), &ChosenOver::UNNAMED)
                .await,
            Resolution::Resolved
        );
        assert_eq!(ha.session().authority_view().0, disk);
        assert!(matches!(
            ha.session().lock_state().session_state,
            SessionState::Clean
        ));
        let frames = drain(&mut rx);
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0]["type"], "updates");
        assert_eq!(frames[0]["updates"][0]["clientID"], "$disk");
        assert_eq!(frames[1]["type"], "conflict");
        assert_eq!(frames[1]["active"], false);
        assert_eq!(frames[2]["type"], "flush");
        assert_eq!(frames[2]["dirty"], false);
        assert_eq!(frames[2]["size"], disk.len() as u64);
    }

    /// Enter a retained conflict deterministically: local edit, then a
    /// divergent same-line disk write folded through merge_disk.
    async fn force_overlap_conflict(fx: &Fixture, ha: &DocAttachHandle, local: &str, disk: &str) {
        ha.session().apply_replace("c1", local).unwrap();
        fx.external_write("a.md", disk);
        let stat = fx.workspace.stat("a.md").unwrap();
        ha.session()
            .merge_disk_now(disk.to_string(), &stat, true, true)
            .await;
        assert!(matches!(
            ha.session().lock_state().session_state,
            SessionState::Conflicted(_)
        ));
    }

    #[tokio::test]
    async fn conflicted_reconcile_keeps_the_retained_disk_side_fresh() {
        let baseline = "alpha\nbeta\n";
        let local = "alpha local\nbeta\n";
        let disk_one = "alpha disk\nbeta\n";
        let disk_two = "alpha disk two\nbeta\n";
        let fx = fixture(&[("a.md", baseline)]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        force_overlap_conflict(&fx, &ha, local, disk_one).await;
        drain(&mut rx);

        // The disk moves again while conflicted. The retained side corroborates
        // and refreshes; authority and baseline stay frozen.
        fx.external_write("a.md", disk_two);
        reconcile_session(ha.session(), &fx.workspace).await;
        {
            let st = ha.session().lock_state();
            let SessionState::Conflicted(conflict) = &st.session_state else {
                panic!("still conflicted while parked");
            };
            assert_eq!(
                conflict.disk_version,
                content_hash(disk_one),
                "an uncorroborated observation must not swap the retained side"
            );
        }
        backdate_conflict_observation(ha.session());
        fx.registry.reconcile_pending(&fx.workspace).await;
        {
            let st = ha.session().lock_state();
            let SessionState::Conflicted(conflict) = &st.session_state else {
                panic!("still divergent, still conflicted");
            };
            assert_eq!(conflict.disk_version, content_hash(disk_two));
            assert_eq!(st.text, local);
            assert_eq!(st.baseline.content, baseline);
        }
        let frames = drain(&mut rx);
        assert_eq!(frames.len(), 1, "the refreshed retained side re-announces");
        assert_eq!(frames[0]["type"], "conflict");
        assert_eq!(frames[0]["active"], true);
    }

    #[tokio::test]
    async fn conflicted_session_collapses_when_disk_converges_on_authority() {
        let baseline = "alpha\nbeta\n";
        let local = "alpha local\nbeta\n";
        let disk = "alpha disk\nbeta\n";
        let fx = fixture(&[("a.md", baseline)]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        force_overlap_conflict(&fx, &ha, local, disk).await;
        drain(&mut rx);

        // The external writer converges on the live authority: the
        // divergence is gone and the conflict must evaporate.
        fx.external_write("a.md", local);
        reconcile_session(ha.session(), &fx.workspace).await;
        backdate_conflict_observation(ha.session());
        fx.registry.reconcile_pending(&fx.workspace).await;
        {
            let st = ha.session().lock_state();
            assert!(matches!(st.session_state, SessionState::Clean));
            assert_eq!(st.text, local);
            assert_eq!(st.baseline.content, local);
        }
        let frames = drain(&mut rx);
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0]["type"], "conflict");
        assert_eq!(frames[0]["active"], false);
        assert_eq!(frames[1]["type"], "flush");
        assert_eq!(frames[1]["dirty"], false);
    }

    #[tokio::test]
    async fn reload_from_disk_adopts_live_disk_over_the_retained_capture() {
        let baseline = "alpha\nbeta\n";
        let local = "alpha local\nbeta\n";
        let disk_one = "alpha disk\nbeta\n";
        let disk_two = "alpha disk two\nbeta\n";
        let fx = fixture(&[("a.md", baseline)]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        force_overlap_conflict(&fx, &ha, local, disk_one).await;
        drain(&mut rx);

        // A further external write the reconciler has NOT seen (no
        // event, no corroboration): resolve must still adopt the live
        // bytes, never the retained capture.
        fx.external_write("a.md", disk_two);
        assert_eq!(
            ha.session()
                .reload_from_disk(&fx.workspace, &Freezes::default(), &ChosenOver::UNNAMED)
                .await,
            Resolution::Resolved
        );
        assert_eq!(ha.session().authority_view().0, disk_two);
        {
            let st = ha.session().lock_state();
            assert!(matches!(st.session_state, SessionState::Clean));
            assert_eq!(st.baseline.content, disk_two);
        }
        let frames = drain(&mut rx);
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0]["type"], "updates");
        assert_eq!(frames[0]["updates"][0]["clientID"], "$disk");
        // The changed line is replaced whole and the line below it kept.
        assert_eq!(
            frames[0]["updates"][0]["changes"],
            json!([[12, "alpha disk two", ""], 5])
        );
        assert_eq!(frames[1]["type"], "conflict");
        assert_eq!(frames[1]["active"], false);
        assert_eq!(frames[2]["type"], "flush");
    }

    #[tokio::test]
    async fn incremental_reattach_restates_the_conflict() {
        let baseline = "alpha\nbeta\n";
        let local = "alpha local\nbeta\n";
        let disk = "alpha disk\nbeta\n";
        let fx = fixture(&[("a.md", baseline)]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        force_overlap_conflict(&fx, &ha, local, disk).await;
        drain(&mut rx);
        let version = ha.session().lock_state().version;

        // A reconnect with a usable version (socket blip across the
        // conflict entry) must still learn about the conflict: the
        // transition bumped no version, so the catch-up would
        // otherwise be silent.
        let (_hb, mut rx2) = resume(&fx, "a.md", "w2", version).await;
        let frames = drain(&mut rx2);
        assert_eq!(
            types(&frames),
            ["updates", "conflict", "flush"],
            "{frames:?}"
        );
        assert_eq!(frames[0]["updates"], json!([]));
        assert_eq!(frames[1]["active"], true);
    }

    #[tokio::test]
    async fn same_bytes_rewrite_refreshes_the_retained_token() {
        let baseline = "alpha\nbeta\n";
        let local = "alpha local\nbeta\n";
        let disk = "alpha disk\nbeta\n";
        let fx = fixture(&[("a.md", baseline)]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        force_overlap_conflict(&fx, &ha, local, disk).await;
        drain(&mut rx);

        // The external tool re-saves identical bytes: only the mtime
        // moves. The retained side must adopt the fresh token or the
        // first "Keep mine" CAS-writes against a dead one and 409s.
        fx.external_write("a.md", disk);
        let restamped = fx.workspace.stat("a.md").unwrap();
        reconcile_session(ha.session(), &fx.workspace).await;
        {
            let st = ha.session().lock_state();
            let SessionState::Conflicted(conflict) = &st.session_state else {
                panic!("same-bytes rewrite must not resolve the conflict");
            };
            assert_eq!(conflict.disk_mtime_ns, restamped.mtime_ns);
        }
        assert_eq!(
            ha.session()
                .overwrite_conflict(
                    &fx.workspace,
                    &fx.self_writes,
                    &Freezes::default(),
                    &ChosenOver::UNNAMED
                )
                .await,
            Resolution::Resolved,
            "keep-mine must land on the first click"
        );
        assert_eq!(fx.workspace.read_text("a.md").unwrap(), local);
    }

    #[tokio::test]
    async fn external_delete_while_conflicted_refreshes_to_the_removal_marker() {
        let baseline = "alpha\nbeta\n";
        let local = "alpha local\nbeta\n";
        let disk = "alpha disk\nbeta\n";
        let fx = fixture(&[("a.md", baseline)]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        force_overlap_conflict(&fx, &ha, local, disk).await;
        drain(&mut rx);

        // The file vanishes while conflicted: after corroboration the
        // retained side must become the removal marker instead of
        // offering a ghost disk side forever.
        std::fs::remove_file(fx.root.path().join("a.md")).unwrap();
        reconcile_session(ha.session(), &fx.workspace).await;
        {
            let st = ha.session().lock_state();
            let SessionState::Conflicted(conflict) = &st.session_state else {
                panic!("uncorroborated absence keeps the conflict");
            };
            assert_eq!(
                conflict.disk_version,
                content_hash(disk),
                "retained side not yet swapped"
            );
        }
        backdate_conflict_observation(ha.session());
        fx.registry.reconcile_pending(&fx.workspace).await;
        {
            let st = ha.session().lock_state();
            let SessionState::Conflicted(conflict) = &st.session_state else {
                panic!("delete versus edit stays a retained conflict");
            };
            assert_eq!(conflict.disk_version, content_hash(REMOVED_DISK_MARKER));
            assert_eq!(st.text, local, "authority untouched");
        }
    }

    #[tokio::test]
    async fn conflicted_snapshot_marks_the_conflict_for_fresh_attaches() {
        let baseline = "alpha\nbeta\n";
        let local = "alpha local\nbeta\n";
        let disk = "alpha disk\nbeta\n";
        let fx = fixture(&[("a.md", baseline)]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        force_overlap_conflict(&fx, &ha, local, disk).await;
        drain(&mut rx);

        // "Close and reopen the tab": the fresh attach still serves the
        // authority text, but the snapshot now says so out loud.
        let (_hb, mut rx2) = attach(&fx, "a.md", "w2", None).await;
        let frames = drain(&mut rx2);
        assert_eq!(frames[0]["type"], "snapshot");
        assert_eq!(frames[0]["doc"], local);
        assert_eq!(frames[0]["conflicted"], true);
        assert_eq!(frames[0]["dirty"], true);
    }

    #[tokio::test]
    async fn overwrite_conflict_flushes_authority_and_rebroadcasts() {
        let baseline = "alpha\nbeta\n";
        let local = "alpha local\nbeta\n";
        let disk = "alpha disk\nbeta\n";
        let fx = fixture(&[("a.md", baseline)]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        ha.session().apply_replace("c1", local).unwrap();
        drain(&mut rx);
        fx.external_write("a.md", disk);
        let stat = fx.workspace.stat("a.md").unwrap();
        ha.session()
            .merge_disk_now(disk.to_string(), &stat, true, true)
            .await;
        drain(&mut rx); // the conflict announcement

        assert_eq!(
            ha.session()
                .overwrite_conflict(
                    &fx.workspace,
                    &fx.self_writes,
                    &Freezes::default(),
                    &ChosenOver::UNNAMED
                )
                .await,
            Resolution::Resolved
        );
        assert_eq!(fx.workspace.read_text("a.md").unwrap(), local);
        let frames = drain(&mut rx);
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0]["type"], "conflict");
        assert_eq!(frames[0]["active"], false);
        assert_eq!(frames[1]["type"], "flush");
        assert_eq!(frames[2]["type"], "snapshot");
        assert_eq!(frames[2]["doc"], local);
    }

    #[tokio::test]
    async fn conflicted_session_rehydrates_after_server_restart_without_flushing_authority() {
        let baseline = "alpha\nbeta\n";
        let authority = "alpha local\nbeta\n";
        let disk = "alpha disk\nbeta\n";
        let fx = fixture(&[("a.md", baseline)]);
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        handle
            .session()
            .apply_replace("c1", authority)
            .expect("local edit");
        drain(&mut frames);

        fx.external_write("a.md", disk);
        handle.session().lock_state().flushed_mtime_ns = None;
        reconcile_session(handle.session(), &fx.workspace).await;
        backdate_pending_fold(handle.session());
        fx.registry.reconcile_pending(&fx.workspace).await;
        assert!(handle.session().http_read_view().disk_conflicted);
        drop(handle);

        let restarted = Arc::new(DocRegistry::new());
        let reopened = restarted
            .attach(&fx.workspace, "a.md", "w2", None)
            .await
            .expect("restart attach");
        let view = reopened.session().http_read_view();
        assert_eq!(view.content, authority, "live authority rehydrates");
        assert!(view.disk_conflicted, "conflict state survives restart");
        {
            let state = reopened.session().lock_state();
            assert_eq!(state.baseline.content, baseline);
            assert_eq!(state.baseline.content_hash, content_hash(baseline));
            let SessionState::Conflicted(conflict) = &state.session_state else {
                panic!("reopened document must remain conflicted");
            };
            assert_eq!(conflict.baseline_version, state.baseline.content_hash);
            assert_eq!(conflict.authority_version, state.version);
        }

        restarted.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert_eq!(
            fx.workspace.read_text("a.md").unwrap(),
            disk,
            "restart must not flush stale authority over retained disk"
        );
    }

    #[tokio::test]
    async fn conflicted_rehydration_collapses_when_disk_already_matches_authority() {
        let baseline = "alpha\nbeta\n";
        let authority = "alpha local\nbeta\n";
        let disk = "alpha disk\nbeta\n";
        let fx = fixture(&[("a.md", baseline)]);
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        handle
            .session()
            .apply_replace("c1", authority)
            .expect("local edit");
        drain(&mut frames);

        fx.external_write("a.md", disk);
        handle.session().lock_state().flushed_mtime_ns = None;
        reconcile_session(handle.session(), &fx.workspace).await;
        backdate_pending_fold(handle.session());
        fx.registry.reconcile_pending(&fx.workspace).await;
        assert!(handle.session().http_read_view().disk_conflicted);
        drop(handle);

        fx.external_write("a.md", authority);
        let restarted = Arc::new(DocRegistry::new());
        let reopened = restarted
            .attach(&fx.workspace, "a.md", "w2", None)
            .await
            .expect("restart attach");
        assert!(
            !reopened.session().http_read_view().disk_conflicted,
            "a resolved conflict must not re-prompt"
        );
        {
            let state = reopened.session().lock_state();
            assert!(matches!(state.session_state, SessionState::Clean));
            assert_eq!(state.text, authority);
            assert_eq!(state.baseline.content, authority);
        }

        restarted.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert_eq!(fx.workspace.read_text("a.md").unwrap(), authority);
    }

    #[tokio::test]
    async fn conflicted_rehydration_collapses_to_dirty_when_disk_matches_baseline() {
        let baseline = "alpha\nbeta\n";
        let authority = "alpha local\nbeta\n";
        let disk = "alpha disk\nbeta\n";
        let fx = fixture(&[("a.md", baseline)]);
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        handle
            .session()
            .apply_replace("c1", authority)
            .expect("local edit");
        drain(&mut frames);

        fx.external_write("a.md", disk);
        handle.session().lock_state().flushed_mtime_ns = None;
        reconcile_session(handle.session(), &fx.workspace).await;
        backdate_pending_fold(handle.session());
        fx.registry.reconcile_pending(&fx.workspace).await;
        assert!(handle.session().http_read_view().disk_conflicted);
        drop(handle);

        fx.external_write("a.md", baseline);
        let restarted = Arc::new(DocRegistry::new());
        let reopened = restarted
            .attach(&fx.workspace, "a.md", "w2", None)
            .await
            .expect("restart attach");
        assert!(
            !reopened.session().http_read_view().disk_conflicted,
            "a baseline-restored conflict must not re-prompt"
        );
        {
            let state = reopened.session().lock_state();
            assert!(matches!(state.session_state, SessionState::Dirty { .. }));
            assert_eq!(state.text, authority);
            assert_eq!(state.baseline.content, baseline);
        }

        backdate_dirty(reopened.session());
        restarted.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert_eq!(fx.workspace.read_text("a.md").unwrap(), authority);
    }

    #[tokio::test]
    async fn delete_while_dirty_enters_conflicted() {
        let fx = fixture(&[("a.md", "base")]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        ha.session().apply_replace("c1", "local").unwrap();
        drain(&mut rx);

        std::fs::remove_file(fx.root.path().join("a.md")).unwrap();
        reconcile_session(ha.session(), &fx.workspace).await;
        backdate_pending_removal(ha.session());
        fx.registry.reconcile_pending(&fx.workspace).await;

        {
            let st = ha.session().lock_state();
            let SessionState::Conflicted(conflict) = &st.session_state else {
                panic!("delete versus edit must enter Conflicted");
            };
            assert_eq!(st.text, "local");
            assert_eq!(st.baseline.content, "base");
            assert_eq!(conflict.baseline_version, content_hash("base"));
            assert_eq!(conflict.authority_version, st.version);
            assert_eq!(conflict.disk_mtime_ns, None);
        }
        let frames = drain(&mut rx);
        assert_eq!(
            frames.len(),
            1,
            "neither side wins, but the conflict is announced"
        );
        assert_eq!(frames[0]["type"], "conflict");
        assert_eq!(frames[0]["active"], true);
        drop(ha);

        let restarted = Arc::new(DocRegistry::new());
        let reopened = restarted
            .attach(&fx.workspace, "a.md", "w2", None)
            .await
            .expect("removed-side conflict rehydrates");
        let view = reopened.session().http_read_view();
        assert_eq!(view.content, "local");
        assert!(view.disk_conflicted);
        {
            let st = reopened.session().lock_state();
            let SessionState::Conflicted(conflict) = &st.session_state else {
                panic!("removed-side conflict must survive restart");
            };
            assert_eq!(conflict.disk_version, content_hash(REMOVED_DISK_MARKER));
        }
        restarted.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert!(!fx.root.path().join("a.md").exists());
    }

    #[tokio::test]
    async fn unreadable_external_replacement_enters_conflicted() {
        let fx = fixture(&[("a.md", "authority")]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        std::fs::write(fx.root.path().join("a.md"), [0xff, 0xfe]).unwrap();
        ha.session().lock_state().flushed_mtime_ns = None;

        reconcile_session(ha.session(), &fx.workspace).await;

        {
            let st = ha.session().lock_state();
            let SessionState::Conflicted(conflict) = &st.session_state else {
                panic!("unreadable replacement must conflict");
            };
            assert_eq!(st.text, "authority");
            assert_eq!(st.baseline.content, "authority");
            assert_ne!(conflict.disk_version, content_hash(""));
        }
        let frames = drain(&mut rx);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["type"], "conflict");
        assert_eq!(frames[0]["active"], true);
        drop(ha);

        let restarted = Arc::new(DocRegistry::new());
        let reopened = restarted
            .attach(&fx.workspace, "a.md", "w2", None)
            .await
            .expect("unreadable-side conflict rehydrates");
        let view = reopened.session().http_read_view();
        assert_eq!(view.content, "authority");
        assert!(view.disk_conflicted);
        restarted.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert_eq!(
            std::fs::read(fx.root.path().join("a.md")).unwrap(),
            [0xff, 0xfe]
        );
    }

    #[tokio::test]
    async fn concurrent_first_attaches_share_one_session() {
        let fx = fixture(&[("a.md", "x")]);
        let (a, b) = tokio::join!(
            fx.registry.attach(&fx.workspace, "a.md", "w1", None),
            fx.registry.attach(&fx.workspace, "a.md", "w2", None),
        );
        let (a, b) = (a.unwrap(), b.unwrap());
        assert!(Arc::ptr_eq(a.session(), b.session()));
        assert_eq!(fx.registry.lock_sessions().len(), 1);
        assert_eq!(a.session().attach_count(), 2);
    }

    #[tokio::test]
    async fn push_commits_fans_to_all_and_acks_sender() {
        let fx = fixture(&[("a.md", "ab")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        let (_hb, mut rxb) = attach(&fx, "a.md", "w2", None).await;
        drain(&mut rxa);
        drain(&mut rxb);

        ha.push(0, None, vec![update("c1", json!([1, [0, "X"], 1]))])
            .unwrap();

        let a_frames = drain(&mut rxa);
        assert_eq!(a_frames.len(), 2, "sender sees echo then ack: {a_frames:?}");
        assert_eq!(a_frames[0]["type"], "updates");
        assert_eq!(a_frames[0]["version"], 0);
        assert_eq!(a_frames[0]["updates"][0]["clientID"], "c1");
        assert_eq!(
            a_frames[0]["updates"][0]["changes"],
            json!([1, [0, "X"], 1])
        );
        assert_eq!(a_frames[1]["type"], "push-ok");
        assert_eq!(a_frames[1]["version"], 1);

        let b_frames = drain(&mut rxb);
        assert_eq!(b_frames.len(), 1);
        assert_eq!(b_frames[0]["type"], "updates");

        let (text, _) = ha.session().authority_view();
        assert_eq!(text, "aXb");
    }

    #[tokio::test]
    async fn push_persists_recovery_on_flusher_tick_not_ack_path() {
        let fx = fixture(&[("a.md", "base")]);
        let sidecar = sidecar_record(&fx, "a.md");
        let (handle, _frames) = attach(&fx, "a.md", "w1", None).await;

        handle
            .push(0, None, vec![update("c1", json!([4, [0, "x"]]))])
            .unwrap();
        assert!(
            !sidecar.exists(),
            "the ack path must not write the recovery sidecar"
        );

        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert!(
            sidecar.exists(),
            "the flusher tick must persist pending recovery"
        );
        let record: Value = serde_json::from_slice(&std::fs::read(&sidecar).unwrap()).unwrap();
        assert_eq!(record["authority"], "basex");
        assert_eq!(record["authority_version"], 1);
    }

    #[tokio::test]
    async fn push_after_recovery_capture_stays_pending_for_next_tick() {
        let fx = fixture(&[("a.md", "base")]);
        let sidecar = sidecar_record(&fx, "a.md");
        let (handle, _frames) = attach(&fx, "a.md", "w1", None).await;
        handle
            .push(0, None, vec![update("c1", json!([4, [0, "x"]]))])
            .unwrap();

        let captured = handle
            .session()
            .record_capture()
            .expect("a dirty session has a record");
        assert!(!handle.session().lock_state().recovery_pending);
        handle
            .push(1, None, vec![update("c1", json!([5, [0, "y"]]))])
            .unwrap();
        assert!(handle.session().lock_state().recovery_pending);

        recovery::store(&fx.workspace, &captured).unwrap();
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        let record: Value = serde_json::from_slice(&std::fs::read(&sidecar).unwrap()).unwrap();
        assert_eq!(record["authority"], "basexy");
        assert_eq!(record["authority_version"], 2);
    }

    #[tokio::test]
    async fn stale_push_answers_push_stale_to_sender_only() {
        let fx = fixture(&[("a.md", "ab")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        let (hb, mut rxb) = attach(&fx, "a.md", "w2", None).await;
        drain(&mut rxa);
        drain(&mut rxb);

        ha.push(0, None, vec![update("c1", json!([[2, "yo"]]))])
            .unwrap();
        drain(&mut rxa);
        drain(&mut rxb);

        // B pushes at the version it last confirmed; the authority has
        // moved on.
        hb.push(0, None, vec![update("c2", json!([2, [0, "!"]]))])
            .unwrap();
        let b_frames = drain(&mut rxb);
        assert_eq!(b_frames.len(), 1);
        assert_eq!(b_frames[0]["type"], "push-stale");
        assert_eq!(b_frames[0]["version"], 1);
        assert_eq!(drain(&mut rxa).len(), 0, "no fan on a stale push");

        // After rebasing (here: recomputing against v1) the push lands.
        hb.push(1, None, vec![update("c2", json!([2, [0, "!"]]))])
            .unwrap();
        assert_eq!(hb.session().authority_view().0, "yo!");
    }

    #[tokio::test]
    async fn push_batch_is_all_or_nothing_and_rejects_bad_input() {
        let fx = fixture(&[("a.md", "abc")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);

        // Second update's span mismatches the doc the first produces.
        let err = ha
            .push(
                0,
                None,
                vec![update("c1", json!([[3, "xy"]])), update("c1", json!([99]))],
            )
            .unwrap_err();
        assert!(matches!(
            err,
            PushError::Apply(ApplyError::LengthMismatch { .. })
        ));
        let st = ha.session().lock_state();
        assert_eq!(st.text, "abc", "failed batch must not touch the authority");
        assert_eq!(st.version, 0);
        drop(st);
        assert_eq!(drain(&mut rxa).len(), 0, "failed batch fans nothing");

        // Reserved synthetic ids are rejected before anything runs.
        let err = ha
            .push(0, None, vec![update("$disk", json!([3]))])
            .unwrap_err();
        assert!(matches!(err, PushError::ReservedClientId(_)));
    }

    #[tokio::test]
    async fn reconnect_version_gets_incremental_catchup_with_flush_state() {
        let fx = fixture(&[("a.md", "")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);
        ha.push(0, None, vec![update("c1", json!([[0, "a"]]))])
            .unwrap();
        ha.push(1, None, vec![update("c1", json!([1, [0, "b"]]))])
            .unwrap();
        ha.push(2, None, vec![update("c1", json!([2, [0, "c"]]))])
            .unwrap();

        // A reconnect that confirmed v1 gets exactly v1..v3 plus the
        // conflict + flush state, not a snapshot.
        let (_hb, mut rxb) = resume(&fx, "a.md", "w2", 1).await;
        let frames = drain(&mut rxb);
        assert_eq!(frames.len(), 3, "{frames:?}");
        assert_eq!(frames[0]["type"], "updates");
        assert_eq!(frames[0]["version"], 1);
        assert_eq!(frames[0]["updates"].as_array().unwrap().len(), 2);
        assert_eq!(frames[1]["type"], "conflict");
        assert_eq!(frames[1]["active"], false);
        assert_eq!(frames[2]["type"], "flush");
        assert_eq!(frames[2]["dirty"], true);

        // An explicit pull answers the same shape.
        drain(&mut rxa);
        ha.pull(2, None);
        let frames = drain(&mut rxa);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["type"], "updates");
        assert_eq!(frames[0]["version"], 2);
        assert_eq!(frames[0]["updates"].as_array().unwrap().len(), 1);

        // A pull at the current version has nothing to say.
        ha.pull(3, None);
        assert_eq!(drain(&mut rxa).len(), 0);
    }

    #[tokio::test]
    async fn log_ring_evicts_and_reconnect_below_base_snapshots() {
        let fx = fixture(&[("a.md", "")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);

        // One oversized update blows the byte cap and evicts itself.
        let big = "x".repeat(DOC_LOG_MAX_BYTES + 1024);
        ha.push(0, None, vec![update("c1", json!([[0, big]]))])
            .unwrap();
        {
            let st = ha.session().lock_state();
            assert_eq!(st.version, 1);
            assert_eq!(st.log_base, 1, "oversized entry evicted immediately");
            assert!(st.log.is_empty());
            assert_eq!(st.log_bytes, 0);
        }

        // A reconnect below the base cannot be served incrementally.
        let (_hb, mut rxb) = attach(&fx, "a.md", "w2", Some(0)).await;
        let frames = drain(&mut rxb);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["type"], "snapshot");
        assert_eq!(frames[0]["version"], 1);

        // The count cap holds too.
        for version in 1..=(DOC_LOG_MAX_UPDATES as u64 + 10) {
            ha.push(version, None, vec![update("c1", json!([version_len(&ha)]))])
                .unwrap();
        }
        let st = ha.session().lock_state();
        assert!(st.log.len() <= DOC_LOG_MAX_UPDATES);
        assert_eq!(st.log_base + st.log.len() as u64, st.version);
    }

    // ---- the session object's id ------------------------------------------

    /// An id no session object has.
    const ANOTHER_EPOCH: &str = "00000000000000000000000000000000";

    fn types(frames: &[Value]) -> Vec<&str> {
        frames.iter().map(|f| f["type"].as_str().unwrap()).collect()
    }

    /// Age `session`'s detach past the grace so the next reap pass drops it.
    fn backdate_detach(session: &Arc<DocSession>) {
        session.detached_at.store(
            now_unix_millis() - DOC_DETACH_GRACE.as_millis() as i64 - 1_000,
            Ordering::Relaxed,
        );
    }

    #[tokio::test]
    async fn epoch_differs_between_two_objects_of_one_path() {
        let fx = fixture(&[("a.md", "base")]);

        // A session, reaped clean, then the next attach's session.
        let (first, mut frames) = attach(&fx, "a.md", "w1", None).await;
        let first_epoch = first.session().epoch().to_string();
        assert_eq!(drain(&mut frames)[0]["epoch"], first_epoch.as_str());
        let first_session = Arc::clone(first.session());
        drop(first);
        backdate_detach(&first_session);
        fx.registry.reap_pass();
        assert_eq!(
            fx.registry.lock_sessions().len(),
            0,
            "the clean session is reaped"
        );
        let (second, mut frames) = attach(&fx, "a.md", "w2", None).await;
        let second_epoch = second.session().epoch().to_string();
        let snapshot = &drain(&mut frames)[0];
        assert_eq!(
            snapshot["version"], 0,
            "the same number as the first object's"
        );
        assert_eq!(snapshot["epoch"], second_epoch.as_str());
        assert_ne!(first_epoch, second_epoch, "two objects, one id");

        // An object rebuilt from a recovery record, as after a restart: the
        // record's version and text, and an id of its own.
        second
            .push(0, None, vec![update("c1", json!([4, [0, "x"]]))])
            .unwrap();
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert!(
            sidecar_record(&fx, "a.md").is_file(),
            "the record is stored"
        );
        drop(second);
        let restarted = Arc::new(DocRegistry::new());
        let mut recovered = restarted
            .attach(&fx.workspace, "a.md", "w3", None)
            .await
            .expect("attach over the record");
        let mut frames = recovered.take_frames();
        let snapshot = &drain(&mut frames)[0];
        assert_eq!(snapshot["version"], 1, "the record's version");
        assert_eq!(snapshot["doc"], "basex", "the record's text");
        let recovered_epoch = recovered.session().epoch().to_string();
        assert_eq!(snapshot["epoch"], recovered_epoch.as_str());
        assert_ne!(
            recovered_epoch, second_epoch,
            "a recovered object is another object"
        );
        assert_ne!(recovered_epoch, first_epoch);
        let mut numbers = Vec::new();
        for epoch in [&first_epoch, &second_epoch, &recovered_epoch] {
            assert_eq!(epoch.len(), 32, "128 bits as hex: {epoch}");
            numbers.push(u128::from_str_radix(epoch, 16).expect("hex"));
            assert_ne!(epoch.as_str(), ANOTHER_EPOCH);
        }
        // Random bits, not a count: three in a row are nowhere near each
        // other, which three steps of any counter would be.
        for pair in numbers.windows(2) {
            assert!(
                pair[0].abs_diff(pair[1]) > 1 << 64,
                "two ids as close as a counter's: {numbers:x?}"
            );
        }
    }

    #[tokio::test]
    async fn epoch_differs_between_two_recoveries_of_one_record() {
        let fx = fixture(&[("a.md", "base")]);
        let (handle, _frames) = attach(&fx, "a.md", "w1", None).await;
        handle
            .push(0, None, vec![update("c1", json!([4, [0, "x"]]))])
            .unwrap();
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert!(
            sidecar_record(&fx, "a.md").is_file(),
            "the record is stored"
        );
        drop(handle);

        // Two restarts over the one record: each builds its object from it.
        let mut epochs = Vec::new();
        for window in ["w2", "w3"] {
            let restarted = Arc::new(DocRegistry::new());
            let mut recovered = restarted
                .attach(&fx.workspace, "a.md", window, None)
                .await
                .expect("attach over the record");
            let mut frames = recovered.take_frames();
            let snapshot = &drain(&mut frames)[0];
            assert_eq!(snapshot["version"], 1, "the record's version");
            assert_eq!(snapshot["doc"], "basex", "the record's text");
            let epoch = recovered.session().epoch().to_string();
            assert_eq!(snapshot["epoch"], epoch.as_str());
            epochs.push(epoch);
        }
        assert_ne!(
            epochs[0], epochs[1],
            "two objects rebuilt from one record share an id"
        );
        let numbers: Vec<u128> = epochs
            .iter()
            .map(|epoch| u128::from_str_radix(epoch, 16).expect("hex"))
            .collect();
        assert!(
            numbers[0].abs_diff(numbers[1]) > 1 << 64,
            "two ids as close as a counter's: {numbers:x?}"
        );
    }

    #[tokio::test]
    async fn epoch_is_written_to_no_recovery_record() {
        let fx = fixture(&[("a.md", "base")]);
        let (handle, _frames) = attach(&fx, "a.md", "w1", None).await;
        handle
            .push(0, None, vec![update("c1", json!([4, [0, "x"]]))])
            .unwrap();
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        let stored = std::fs::read_to_string(sidecar_record(&fx, "a.md")).unwrap();
        assert!(
            !stored.contains(handle.session().epoch()),
            "the record names the session object: {stored}"
        );
        assert!(!stored.contains("epoch"), "{stored}");
    }

    /// One living object keeps its id through everything that changes its
    /// text or its log: a push, an HTTP replacement, a disk merge, a reload
    /// from disk and the eviction of its log.
    #[tokio::test]
    async fn epoch_stays_through_updates_merges_and_log_eviction() {
        let fx = fixture(&[("a.md", "ab")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        let epoch = ha.session().epoch().to_string();
        drain(&mut rxa);
        let mut seen = Vec::new();
        let mut collect = |rx: &mut mpsc::UnboundedReceiver<String>| {
            for frame in drain(rx) {
                if matches!(
                    frame["type"].as_str(),
                    Some("snapshot" | "updates" | "push-ok" | "push-stale")
                ) {
                    seen.push(frame);
                }
            }
        };

        ha.push(0, None, vec![update("c1", json!([2, [0, "c"]]))])
            .unwrap();
        ha.push(0, None, vec![update("c1", json!([2, [0, "c"]]))])
            .unwrap();
        collect(&mut rxa);
        ha.session().apply_replace("$http", "abcd").unwrap();
        collect(&mut rxa);
        assert!(flush_session(ha.session(), &fx.workspace, &fx.self_writes).await);
        fx.external_write("a.md", "abcd disk");
        reconcile_session(ha.session(), &fx.workspace).await;
        collect(&mut rxa);
        assert_eq!(ha.session().authority_view().0, "abcd disk");
        fx.external_write("a.md", "reloaded");
        assert_eq!(
            ha.session()
                .reload_from_disk(&fx.workspace, &Freezes::default(), &ChosenOver::UNNAMED)
                .await,
            Resolution::Resolved
        );
        collect(&mut rxa);
        // An unchanged reload answers with a snapshot.
        assert_eq!(
            ha.session()
                .reload_from_disk(&fx.workspace, &Freezes::default(), &ChosenOver::UNNAMED)
                .await,
            Resolution::Resolved
        );
        collect(&mut rxa);
        // One oversized update evicts the whole log.
        let len = ha.session().lock_state().len16;
        let version = ha.session().lock_state().version;
        let big = "x".repeat(DOC_LOG_MAX_BYTES + 1024);
        ha.push(version, None, vec![update("c1", json!([len, [0, big]]))])
            .unwrap();
        collect(&mut rxa);
        {
            let st = ha.session().lock_state();
            assert_eq!(st.log_base, st.version, "the log is evicted");
        }
        ha.pull(0, None);
        collect(&mut rxa);

        let kinds: Vec<&str> = seen.iter().map(|f| f["type"].as_str().unwrap()).collect();
        for kind in ["updates", "push-ok", "push-stale", "snapshot"] {
            assert!(kinds.contains(&kind), "no {kind} frame was read: {kinds:?}");
        }
        for frame in &seen {
            assert_eq!(frame["epoch"], epoch.as_str(), "{frame}");
        }
        assert_eq!(ha.session().epoch(), epoch);
        assert_eq!(
            ha.session().http_read_view().epoch.as_deref(),
            Some(epoch.as_str())
        );
        assert_eq!(
            ha.session().http_write_view().epoch.as_deref(),
            Some(epoch.as_str())
        );
    }

    #[tokio::test]
    async fn epoch_resume_is_incremental_only_for_the_object_it_names() {
        let fx = fixture(&[("a.md", "")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        let epoch = ha.session().epoch().to_string();
        drain(&mut rxa);
        ha.push(0, None, vec![update("c1", json!([[0, "a"]]))])
            .unwrap();
        ha.push(1, None, vec![update("c1", json!([1, [0, "b"]]))])
            .unwrap();

        // This object, current: an empty opening frame, then the state.
        let (_h, mut rx) = attach_naming(&fx, "a.md", "w2", Some(2), Some(&epoch)).await;
        let frames = drain(&mut rx);
        assert_eq!(
            types(&frames),
            ["updates", "conflict", "flush"],
            "{frames:?}"
        );
        assert_eq!(
            frames[0],
            json!({"type": "updates", "version": 2, "epoch": epoch, "updates": []})
        );

        // This object, behind: the opening frame carries what was missed.
        let (_h, mut rx) = attach_naming(&fx, "a.md", "w3", Some(1), Some(&epoch)).await;
        let frames = drain(&mut rx);
        assert_eq!(
            types(&frames),
            ["updates", "conflict", "flush"],
            "{frames:?}"
        );
        assert_eq!(frames[0]["version"], 1);
        assert_eq!(frames[0]["epoch"], epoch.as_str());
        assert_eq!(frames[0]["updates"].as_array().unwrap().len(), 1);

        // Another object's id at versions inside this object's log.
        for version in [0, 1, 2] {
            let (_h, mut rx) =
                attach_naming(&fx, "a.md", "w4", Some(version), Some(ANOTHER_EPOCH)).await;
            let frames = drain(&mut rx);
            assert_eq!(
                types(&frames),
                ["snapshot"],
                "version {version}: {frames:?}"
            );
            assert_eq!(frames[0]["version"], 2);
            assert_eq!(frames[0]["doc"], "ab");
            assert_eq!(frames[0]["epoch"], epoch.as_str());
        }

        // No id, wherever the version is: a snapshot of this object.
        for (window, version) in [("w5", 2), ("w6", 1), ("w7", 9)] {
            let (_h, mut rx) = attach(&fx, "a.md", window, Some(version)).await;
            let frames = drain(&mut rx);
            assert_eq!(
                types(&frames),
                ["snapshot"],
                "version {version}: {frames:?}"
            );
            assert_eq!(frames[0]["doc"], "ab");
            assert_eq!(frames[0]["epoch"], epoch.as_str());
        }
    }

    #[tokio::test]
    async fn epoch_resume_below_the_log_base_gets_a_snapshot_naming_the_object() {
        let fx = fixture(&[("a.md", "")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        let epoch = ha.session().epoch().to_string();
        drain(&mut rxa);
        let big = "x".repeat(DOC_LOG_MAX_BYTES + 1024);
        ha.push(0, None, vec![update("c1", json!([[0, big]]))])
            .unwrap();
        assert_eq!(ha.session().lock_state().log_base, 1);

        let (_h, mut rx) = attach_naming(&fx, "a.md", "w2", Some(0), Some(&epoch)).await;
        let frames = drain(&mut rx);
        assert_eq!(types(&frames), ["snapshot"]);
        assert_eq!(frames[0]["version"], 1);
        assert_eq!(frames[0]["epoch"], epoch.as_str(), "eviction keeps the id");
    }

    #[tokio::test]
    async fn epoch_pull_is_incremental_only_for_the_object_it_names() {
        let fx = fixture(&[("a.md", "")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        let epoch = ha.session().epoch().to_string();
        ha.push(0, None, vec![update("c1", json!([[0, "a"]]))])
            .unwrap();
        drain(&mut rxa);

        ha.pull(0, None);
        assert_eq!(types(&drain(&mut rxa)), ["updates"]);
        ha.pull(0, Some(&epoch));
        let frames = drain(&mut rxa);
        assert_eq!(types(&frames), ["updates"]);
        assert_eq!(frames[0]["epoch"], epoch.as_str());
        ha.pull(0, Some(ANOTHER_EPOCH));
        assert_eq!(types(&drain(&mut rxa)), ["snapshot"]);
        // At the current version: nothing for this object, a snapshot for
        // a version read from another.
        ha.pull(1, Some(&epoch));
        ha.pull(1, None);
        assert_eq!(drain(&mut rxa).len(), 0);
        ha.pull(1, Some(ANOTHER_EPOCH));
        assert_eq!(types(&drain(&mut rxa)), ["snapshot"]);
    }

    #[tokio::test]
    async fn epoch_push_naming_another_object_changes_nothing() {
        let fx = fixture(&[("a.md", "ab")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        let (_hb, mut rxb) = attach(&fx, "a.md", "w2", None).await;
        let epoch = ha.session().epoch().to_string();
        drain(&mut rxa);
        drain(&mut rxb);

        // The version matches: the id alone refuses it.
        let err = ha
            .push(
                0,
                Some(ANOTHER_EPOCH),
                vec![update("c1", json!([2, [0, "c"]]))],
            )
            .unwrap_err();
        assert!(matches!(err, PushError::WrongEpoch), "{err:?}");
        // At a stale version too: no `push-stale` answers a version that
        // was read from another object.
        let err = ha
            .push(
                7,
                Some(ANOTHER_EPOCH),
                vec![update("c1", json!([2, [0, "c"]]))],
            )
            .unwrap_err();
        assert!(matches!(err, PushError::WrongEpoch), "{err:?}");
        {
            let st = ha.session().lock_state();
            assert_eq!(st.text, "ab", "a refused push must not touch the authority");
            assert_eq!(st.version, 0);
            assert!(st.log.is_empty());
            assert!(!st.session_state.is_dirty());
            assert!(!st.recovery_pending);
        }
        assert_eq!(
            drain(&mut rxa).len(),
            0,
            "a refused push answers nothing here"
        );
        assert_eq!(drain(&mut rxb).len(), 0, "a refused push fans nothing");

        // The object's own id, and none, are applied.
        ha.push(0, Some(&epoch), vec![update("c1", json!([2, [0, "c"]]))])
            .unwrap();
        ha.push(1, None, vec![update("c1", json!([3, [0, "d"]]))])
            .unwrap();
        assert_eq!(ha.session().authority_view().0, "abcd");
    }

    /// Identity retain over the current doc, as a raw section value.
    fn version_len(handle: &DocAttachHandle) -> Value {
        let st = handle.session().lock_state();
        json!(st.len16)
    }

    #[tokio::test]
    async fn cursor_clamps_fans_to_others_and_cleans_up() {
        let fx = fixture(&[("a.md", "hello")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        let (hb, mut rxb) = attach(&fx, "a.md", "w2", None).await;
        drain(&mut rxa);
        drain(&mut rxb);

        ha.cursor(3, 9999);
        assert_eq!(drain(&mut rxa).len(), 0, "own cursor is not echoed");
        let frames = drain(&mut rxb);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["type"], "cursor");
        assert_eq!(frames[0]["id"], ha.attach_id());
        assert_eq!(frames[0]["w"], "w1");
        assert_eq!(frames[0]["anchor"], 3);
        assert_eq!(frames[0]["head"], 5, "head clamps to len16");

        // A later attach sees the cursor in its snapshot.
        let (_hc, mut rxc) = attach(&fx, "a.md", "w3", None).await;
        let frames = drain(&mut rxc);
        assert_eq!(frames[0]["cursors"][0]["id"], ha.attach_id());

        // Detach fans cursor-gone to the survivors.
        let a_id = ha.attach_id();
        drop(ha);
        let frames = drain(&mut rxb);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["type"], "cursor-gone");
        assert_eq!(frames[0]["id"], a_id);
        assert_eq!(hb.session().attach_count(), 2);
    }

    #[tokio::test]
    async fn flush_debounces_writes_and_stamps_token() {
        let fx = fixture(&[("a.md", "ab")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);
        ha.push(0, None, vec![update("c1", json!([2, [0, "c"]]))])
            .unwrap();
        drain(&mut rxa);

        // Inside the debounce window nothing flushes.
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert_eq!(fx.workspace.read_text("a.md").unwrap(), "ab");
        assert_eq!(drain(&mut rxa).len(), 0);

        // Past the debounce the write lands, the token is adopted, and
        // the clients hear about it.
        backdate_dirty(ha.session());
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert_eq!(fx.workspace.read_text("a.md").unwrap(), "abc");
        assert!(fx.self_writes.should_suppress("a.md"));
        let frames = drain(&mut rxa);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["type"], "flush");
        assert_eq!(frames[0]["dirty"], false);
        assert!(frames[0]["mtime_ns"].is_string());
        let st = ha.session().lock_state();
        assert!(!st.session_state.is_dirty());
        assert!(st.flushed_mtime_ns.is_some());
        assert_eq!(frames[0]["size"], 3);
        assert_eq!(frames[0]["size"], fx.workspace.stat("a.md").unwrap().size);
    }

    #[tokio::test]
    async fn clean_reattach_receives_the_flushed_size() {
        let fx = fixture(&[("a.md", "ab")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);
        ha.push(0, None, vec![update("c1", json!([2, [0, "c"]]))])
            .unwrap();
        drain(&mut rxa);
        backdate_dirty(ha.session());
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        let saved = drain(&mut rxa);
        let (_hb, mut rxb) = resume(&fx, "a.md", "w2", 1).await;
        let frames = drain(&mut rxb);
        let flush = frames.iter().find(|f| f["type"] == "flush").unwrap();
        assert_eq!(flush["dirty"], false);
        assert_eq!(flush["mtime_ns"], saved[0]["mtime_ns"]);
        assert_eq!(flush["size"], 3);
        assert_eq!(flush["size"], saved[0]["size"]);
        assert_eq!(flush["size"], fx.workspace.stat("a.md").unwrap().size);
    }

    #[tokio::test]
    async fn snapshot_attach_receives_the_flushed_size() {
        let fx = fixture(&[("a.md", "ab")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);
        ha.push(0, None, vec![update("c1", json!([2, [0, "c"]]))])
            .unwrap();
        drain(&mut rxa);
        backdate_dirty(ha.session());
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        let saved = drain(&mut rxa);
        let text = fx.workspace.read_text("a.md").unwrap();
        assert_eq!(text, "abc");

        let (_hb, mut rxb) = attach(&fx, "a.md", "w2", None).await;
        let frames = drain(&mut rxb);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["type"], "snapshot");
        assert_eq!(frames[0]["dirty"], false);
        assert_eq!(frames[0]["mtime_ns"], saved[0]["mtime_ns"]);
        assert_eq!(frames[0]["size"], text.len() as u64);
        assert_eq!(frames[0]["size"], fx.workspace.stat("a.md").unwrap().size);
    }

    #[tokio::test]
    async fn edit_during_flush_keeps_the_session_dirty() {
        let fx = fixture(&[("a.md", "")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);
        ha.push(0, None, vec![update("c1", json!([[0, "v1"]]))])
            .unwrap();

        // Interleave: capture the flush job, then land another edit
        // before the write "completes".
        let job = ha.session().begin_flush().expect("dirty session");
        ha.push(1, None, vec![update("c1", json!([2, [0, "+"]]))])
            .unwrap();
        fx.workspace
            .write_text_if_unchanged(
                "a.md",
                job.expected_mtime_ns,
                job.expected_disk.as_deref(),
                &job.text,
            )
            .unwrap();
        let stat = fx.workspace.stat("a.md").unwrap();
        ha.session().finish_flush(job.epoch, &stat, &job.text);

        let st = ha.session().lock_state();
        assert!(
            st.session_state.is_dirty(),
            "the mid-flight edit must survive as dirt"
        );
        assert_eq!(st.flushed_mtime_ns, stat.mtime_ns, "token still adopted");
        drop(st);
        let frames = drain(&mut rxa);
        let flush = frames.last().unwrap();
        assert_eq!(flush["type"], "flush");
        assert_eq!(flush["dirty"], true);
    }

    #[tokio::test]
    async fn external_edit_after_intermediate_flush_enters_retained_conflict() {
        let baseline = "MAT-C-V1-123\n";
        let flushed_prefix = "MAT-C-TYPED-12";
        let intermediate = format!("{flushed_prefix}{baseline}");
        let local = "MAT-C-TYPED-123 MAT-C-V1-123\n";
        let disk = "MAT-C-V2-123\n";
        let baseline_len = changes::utf16_len(baseline);
        let prefix_len = changes::utf16_len(flushed_prefix);
        let fx = fixture(&[("a.md", baseline)]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);

        // Capture a flush after only a prefix of the browser's typed
        // input, then land the rest while that write is in flight.
        ha.push(
            0,
            None,
            vec![update("c1", json!([[0, flushed_prefix], baseline_len]))],
        )
        .unwrap();
        let job = ha.session().begin_flush().expect("dirty session");
        assert_eq!(job.text, intermediate);
        ha.push(
            1,
            None,
            vec![update("c1", json!([prefix_len, [0, "3 "], baseline_len]))],
        )
        .unwrap();
        fx.workspace
            .write_text_if_unchanged(
                "a.md",
                job.expected_mtime_ns,
                job.expected_disk.as_deref(),
                &job.text,
            )
            .unwrap();
        let stat = fx.workspace.stat("a.md").unwrap();
        ha.session().finish_flush(job.epoch, &stat, &job.text);

        {
            let st = ha.session().lock_state();
            assert_eq!(st.baseline.content, intermediate);
            assert_eq!(st.baseline.authority_version, job.epoch);
            assert_eq!(st.text, local);
            assert!(st.session_state.is_dirty(), "the newer input stays dirty");
        }
        drain(&mut rxa);

        fx.external_write("a.md", disk);
        reconcile_session(ha.session(), &fx.workspace).await;
        assert!(matches!(
            ha.session().lock_state().session_state,
            SessionState::Observing {
                dirty_since: Some(_),
                ..
            }
        ));
        assert_eq!(drain(&mut rxa).len(), 0, "first observation only parks");

        // Relative to the intermediate durable ancestor, the disk side
        // deletes the typed prefix while the authority extends that
        // prefix. This is a real overlap, unlike the existing V1-based
        // control, so retaining all three sides is the correct result.
        backdate_pending_fold(ha.session());
        fx.registry.reconcile_pending(&fx.workspace).await;
        {
            let st = ha.session().lock_state();
            let SessionState::Conflicted(conflict) = &st.session_state else {
                panic!("the corroborated overlap must enter Conflicted");
            };
            assert_eq!(st.baseline.content, intermediate);
            assert_eq!(st.text, local);
            assert_eq!(conflict.baseline_version, content_hash(&intermediate));
            assert_eq!(conflict.disk_version, content_hash(disk));
            assert_eq!(conflict.authority_version, st.version);
            assert_eq!(conflict.disk_version, content_hash(disk));
        }
        let frames = drain(&mut rxa);
        assert_eq!(frames.len(), 1, "the conflict transition fans once");
        assert_eq!(frames[0]["type"], "conflict");
        assert_eq!(frames[0]["active"], true);
        assert!(
            ha.session().begin_flush().is_none(),
            "the retained conflict pauses automatic flushes"
        );
    }

    #[tokio::test]
    async fn detach_forces_flush_grace_reaps_and_reattach_within_grace_is_incremental() {
        let fx = fixture(&[("a.md", "")]);
        let (ha, _rxa) = attach(&fx, "a.md", "w1", None).await;
        ha.push(0, None, vec![update("c1", json!([[0, "typed"]]))])
            .unwrap();
        let session = Arc::clone(ha.session());
        drop(ha);

        // The last detach requests a prompt flush; the pass honors it
        // without waiting out the debounce.
        assert!(session.lock_state().flush_now);
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert_eq!(fx.workspace.read_text("a.md").unwrap(), "typed");

        // Within grace the session survives, so a versioned reattach
        // takes the incremental path (here: already current, so an empty
        // opening frame and the conflict/flush state restate, no snapshot).
        let epoch = session.epoch().to_string();
        let (hb, mut rxb) = resume(&fx, "a.md", "w2", 1).await;
        let frames = drain(&mut rxb);
        assert_eq!(
            types(&frames),
            ["updates", "conflict", "flush"],
            "{frames:?}"
        );
        assert_eq!(frames[0]["updates"], json!([]));
        assert_eq!(frames[1]["active"], false);
        assert!(Arc::ptr_eq(hb.session(), &session), "same session reused");
        drop(hb);

        // Not yet aged: the reaper leaves it.
        fx.registry.reap_pass();
        assert_eq!(fx.registry.lock_sessions().len(), 1);

        // Aged past grace and clean: reaped, and the next attach
        // starts a fresh session from disk.
        session.detached_at.store(
            now_unix_millis() - DOC_DETACH_GRACE.as_millis() as i64 - 1_000,
            Ordering::Relaxed,
        );
        fx.registry.reap_pass();
        assert_eq!(fx.registry.lock_sessions().len(), 0);
        assert!(session.closed.load(Ordering::Relaxed));
        let (hc, mut rxc) = attach_naming(&fx, "a.md", "w3", Some(1), Some(&epoch)).await;
        let frames = drain(&mut rxc);
        assert_eq!(frames[0]["type"], "snapshot");
        assert_eq!(frames[0]["doc"], "typed");
        assert_eq!(frames[0]["version"], 0, "fresh session, fresh log");
        assert!(!Arc::ptr_eq(hc.session(), &session));
    }

    #[tokio::test]
    async fn reaper_spares_dirty_sessions() {
        let fx = fixture(&[("a.md", "")]);
        let (ha, _rxa) = attach(&fx, "a.md", "w1", None).await;
        ha.push(0, None, vec![update("c1", json!([[0, "unsaved"]]))])
            .unwrap();
        let session = Arc::clone(ha.session());
        drop(ha);
        session.detached_at.store(
            now_unix_millis() - DOC_DETACH_GRACE.as_millis() as i64 - 1_000,
            Ordering::Relaxed,
        );
        fx.registry.reap_pass();
        assert_eq!(
            fx.registry.lock_sessions().len(),
            1,
            "unflushed content must never be reaped away"
        );
    }

    /// The record on disk for `path`: its lifecycle word and its text, or
    /// what the store holds instead.
    fn record_on_disk(fx: &Fixture, path: &str) -> String {
        match recovery::read(&fx.workspace, RecoveryKind::Document, path) {
            Ok(recovery::Stored::Record(record)) => {
                let lifecycle = match record.lifecycle {
                    RecoveryState::Dirty => "dirty",
                    RecoveryState::Conflicted { .. } => "conflicted",
                    RecoveryState::Clean => "clean",
                    RecoveryState::Removed => "removed",
                };
                format!("{lifecycle} {}", record.authority.content)
            }
            Ok(recovery::Stored::Missing) => "missing".into(),
            Ok(_) | Err(_) => "other".into(),
        }
    }

    /// A clean session the reaper closed, beside the session an attach
    /// built at its path since.
    async fn reaped_and_replaced(fx: &Fixture) -> (Arc<DocSession>, DocAttachHandle) {
        let (first, _frames) = attach(fx, "a.md", "w1", None).await;
        let reaped = Arc::clone(first.session());
        drop(first);
        backdate_detach(&reaped);
        fx.registry.reap_pass();
        assert!(reaped.closed.load(Ordering::Relaxed), "fixture: reaped");
        let (second, _frames) = attach(fx, "a.md", "w2", None).await;
        assert!(!Arc::ptr_eq(second.session(), &reaped), "fixture: replaced");
        (reaped, second)
    }

    /// A session the reaper closed writes no record afterwards: a reconcile
    /// that took it before its close and runs after the session that
    /// replaced it at its path stored its own record leaves that record as
    /// it is, rather than removing it for the closed session's clean state.
    #[tokio::test]
    async fn a_reaped_sessions_late_reconcile_leaves_its_replacements_record() {
        let fx = fixture(&[("a.md", "base")]);
        let (reaped, second) = reaped_and_replaced(&fx).await;
        second
            .push(0, None, vec![update("c2", json!([4, [0, " typed"]]))])
            .unwrap();
        second
            .session()
            .persist_record(&fx.workspace)
            .await
            .expect("the replacement's record");
        assert_eq!(record_on_disk(&fx, "a.md"), "dirty base typed", "fixture");
        reconcile_session(&reaped, &fx.workspace).await;
        assert_eq!(
            record_on_disk(&fx, "a.md"),
            "dirty base typed",
            "the replacement's record after a late reconcile of the reaped session"
        );
    }

    /// A classic write that reaches a session the reaper closed, after its
    /// route looked the session up, takes nothing and leaves no record: the
    /// write is judged again by what holds the path now.
    #[tokio::test]
    async fn a_classic_write_to_a_reaped_session_takes_nothing_and_writes_no_record() {
        let fx = fixture(&[("a.md", "base")]);
        let (reaped, second) = reaped_and_replaced(&fx).await;
        drop(second);
        let view = reaped.http_write_view();
        let outcome = reaped
            .apply_http_replace(
                "$http",
                "zombie",
                WritePreconditions {
                    authority_version: Some(view.authority_version),
                    expected_mtime_ns: view.disk_mtime_ns,
                    authority_epoch: view.epoch.clone(),
                    ..WritePreconditions::default()
                },
                fx.registry.freezes(),
            )
            .await;
        let _ = reaped.persist_record(&fx.workspace).await;
        assert_eq!(
            (
                matches!(outcome, Ok(HttpReplaceOutcome::Applied { .. })),
                reaped.http_read_view().content,
                record_on_disk(&fx, "a.md"),
            ),
            (false, "base".to_string(), "missing".to_string()),
            "(applied, the reaped session's text, the record) after a classic write to it"
        );
    }

    /// The reaper does not close a session while one of its record writes is
    /// in flight, which could land after the close: it reaps the session at a
    /// later pass, once the write ended.
    #[tokio::test]
    async fn the_reaper_leaves_a_session_whose_record_write_is_in_flight() {
        let fx = fixture(&[("a.md", "base")]);
        let (handle, _frames) = attach(&fx, "a.md", "w1", None).await;
        let session = Arc::clone(handle.session());
        drop(handle);
        backdate_detach(&session);
        let (entered_tx, entered) = tokio::sync::oneshot::channel();
        let (release, release_rx) = tokio::sync::oneshot::channel();
        session.test_hold_next_record(RecordGate {
            entered: entered_tx,
            release: release_rx,
        });
        let writing = {
            let session = Arc::clone(&session);
            let workspace = Arc::clone(&fx.workspace);
            tokio::spawn(async move { session.persist_record(&workspace).await })
        };
        tokio::time::timeout(Duration::from_secs(10), entered)
            .await
            .expect("the record write was held")
            .expect("gate");
        fx.registry.reap_pass();
        let reaped_while_writing = session.closed.load(Ordering::Relaxed);
        let _ = release.send(());
        let _ = tokio::time::timeout(Duration::from_secs(10), writing).await;
        fx.registry.reap_pass();
        assert_eq!(
            (reaped_while_writing, session.closed.load(Ordering::Relaxed)),
            (false, true),
            "(reaped while its record write was in flight, reaped once it ended)"
        );
    }

    /// A store gate, with the ends a test keeps.
    fn store_gate() -> (
        StoreGate,
        std::sync::mpsc::Receiver<()>,
        std::sync::mpsc::Sender<()>,
        std::sync::mpsc::Receiver<()>,
    ) {
        let (entered_tx, entered) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        let (landed_tx, landed) = std::sync::mpsc::channel();
        (
            StoreGate {
                entered: entered_tx,
                release: release_rx,
                landed: landed_tx,
            },
            entered,
            release,
            landed,
        )
    }

    /// Whether `rx` hears within ten seconds, waited for off the runtime.
    async fn heard_within(rx: std::sync::mpsc::Receiver<()>) -> bool {
        tokio::task::spawn_blocking(move || rx.recv_timeout(Duration::from_secs(10)).is_ok())
            .await
            .unwrap()
    }

    /// A record write whose caller is dropped while its IO runs keeps the
    /// session's record lock until that IO has landed: the reaper leaves the
    /// session meanwhile, so the write, captured from the session's older
    /// state, cannot land after the record of a session that took its path
    /// since. Here the dropped write removes a clean session's record; the
    /// edit typed into the session that holds the path next keeps its own.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_record_write_whose_caller_is_dropped_keeps_its_lock_until_it_lands() {
        let fx = fixture(&[("a.md", "base")]);
        let (handle, _frames) = attach(&fx, "a.md", "w1", None).await;
        let session = Arc::clone(handle.session());
        drop(handle);
        backdate_detach(&session);
        let (gate, entered, release, landed) = store_gate();
        session.test_hold_next_store(gate);
        let writing = {
            let session = Arc::clone(&session);
            let workspace = Arc::clone(&fx.workspace);
            tokio::spawn(async move { session.persist_record(&workspace).await })
        };
        assert!(heard_within(entered).await, "fixture: the removal was held");
        writing.abort();
        let _ = writing.await;
        fx.registry.reap_pass();
        let reaped_while_in_flight = session.closed.load(Ordering::SeqCst);
        // The page types into what holds the path now, and its record is
        // written; a reaped session's removal is still in flight.
        let (next, _next_frames) = attach(&fx, "a.md", "w2", None).await;
        next.push(0, None, vec![update("c2", json!([4, [0, " typed"]]))])
            .unwrap();
        let recording = {
            let session = Arc::clone(next.session());
            let workspace = Arc::clone(&fx.workspace);
            tokio::spawn(async move { session.persist_record(&workspace).await })
        };
        tokio::time::sleep(Duration::from_millis(200)).await;
        let _ = release.send(());
        assert!(heard_within(landed).await, "fixture: the removal landed");
        tokio::time::timeout(Duration::from_secs(10), recording)
            .await
            .expect("the typed edit's record write ended")
            .unwrap()
            .expect("the typed edit's record");
        assert_eq!(
            (reaped_while_in_flight, record_on_disk(&fx, "a.md")),
            (false, "dirty base typed".to_string()),
            "(reaped while a dropped caller's removal was in flight, the record after it landed)"
        );
    }

    /// A reload that leaves a detached conflicted session clean removes its
    /// record before the reaper can close the session: a reap pass between
    /// the reload and the route's own record step strands no record of the
    /// conflict for the next open to bring back.
    #[tokio::test]
    async fn a_reload_reaped_before_its_record_step_leaves_no_record() {
        let fx = fixture(&[("a.md", "alpha\nbeta\n")]);
        let (handle, _frames) = attach(&fx, "a.md", "w1", None).await;
        let session = Arc::clone(handle.session());
        session.apply_replace("c1", "alpha local\nbeta\n").unwrap();
        fx.external_write("a.md", "alpha disk\nbeta\n");
        let stat = fx.workspace.stat("a.md").unwrap();
        session
            .merge_disk_now("alpha disk\nbeta\n".to_string(), &stat, true, true)
            .await;
        session.persist_record(&fx.workspace).await.unwrap();
        assert!(
            record_on_disk(&fx, "a.md").starts_with("conflicted"),
            "fixture: the conflict's record"
        );
        drop(handle);
        backdate_detach(&session);
        let resolution = session
            .reload_from_disk(&fx.workspace, fx.registry.freezes(), &ChosenOver::UNNAMED)
            .await;
        fx.registry.reap_pass();
        session.persist_recovery(&fx.workspace).await;
        assert_eq!(
            (
                resolution == Resolution::Resolved,
                record_on_disk(&fx, "a.md")
            ),
            (true, "missing".to_string()),
            "(resolved, the record) after a reload the reaper closed before its record step"
        );
    }

    /// The reaper does not close a clean session whose record removal is
    /// still due (a removal that failed): the flusher's next tick removes
    /// the record, and only then is the session reaped.
    #[tokio::test]
    async fn the_reaper_leaves_a_clean_session_whose_record_removal_is_due() {
        let fx = fixture(&[("a.md", "base")]);
        let (handle, _frames) = attach(&fx, "a.md", "w1", None).await;
        let session = Arc::clone(handle.session());
        drop(handle);
        backdate_detach(&session);
        session.test_mark_record_pending();
        fx.registry.reap_pass();
        let reaped_while_due = session.closed.load(Ordering::SeqCst);
        session.persist_pending_recovery(&fx.workspace).await;
        fx.registry.reap_pass();
        assert_eq!(
            (reaped_while_due, session.closed.load(Ordering::SeqCst)),
            (false, true),
            "(reaped while its record removal was due, reaped once it ran)"
        );
    }

    /// A change of a session's state that a test cancels at its record step.
    #[derive(Clone, Copy, Debug)]
    enum Change {
        /// A reload that resolves a conflict to the file's text.
        ReloadToClean,
        /// A reload that resolves a conflict whose file is gone.
        ReloadToRemoved,
        /// An overwrite of a conflict whose write lands.
        Overwrite,
        /// A flush of dirty text that lands.
        Flush,
    }

    /// Every change of a session's state records itself: a reload, an
    /// overwrite or a flush whose caller is dropped (a cancelled request)
    /// while its record step waits for the record lock leaves the session's
    /// record due, so the flusher's next tick writes or removes it before the
    /// reaper may close the session. Here that tick was writing the record of
    /// the state the session held before the change; no record of a conflict
    /// the person resolved, or of text a flush wrote, is left for the next
    /// open to bring back.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_change_whose_record_step_is_cancelled_strands_no_record() {
        for change in [
            Change::ReloadToClean,
            Change::ReloadToRemoved,
            Change::Overwrite,
            Change::Flush,
        ] {
            let fx = fixture(&[("a.md", "alpha\nbeta\n")]);
            let (handle, _frames) = attach(&fx, "a.md", "w1", None).await;
            let session = Arc::clone(handle.session());
            session.apply_replace("c1", "alpha local\nbeta\n").unwrap();
            if !matches!(change, Change::Flush) {
                fx.external_write("a.md", "alpha disk\nbeta\n");
                let stat = fx.workspace.stat("a.md").unwrap();
                session
                    .merge_disk_now("alpha disk\nbeta\n".to_string(), &stat, true, true)
                    .await;
            }
            session.persist_record(&fx.workspace).await.unwrap();
            let before = record_on_disk(&fx, "a.md");
            assert!(
                before.starts_with(if matches!(change, Change::Flush) {
                    "dirty"
                } else {
                    "conflicted"
                }),
                "fixture: {change:?}: {before}"
            );
            if matches!(change, Change::ReloadToRemoved) {
                std::fs::remove_file(fx.root.path().join("a.md")).unwrap();
            }
            drop(handle);
            backdate_detach(&session);
            // The flusher's tick writes the record of the state the session
            // holds now, under the record lock ...
            let (gate, entered, release, landed) = store_gate();
            session.test_mark_record_pending();
            session.test_hold_next_store(gate);
            let ticking = {
                let session = Arc::clone(&session);
                let workspace = Arc::clone(&fx.workspace);
                tokio::spawn(async move { session.persist_pending_recovery(&workspace).await })
            };
            assert!(
                heard_within(entered).await,
                "fixture: the tick's write was held"
            );
            // ... while the change runs, and its caller is dropped once the
            // change is in and its record step waits for that lock.
            let changing = async {
                match change {
                    Change::ReloadToClean | Change::ReloadToRemoved => {
                        session
                            .reload_from_disk(
                                &fx.workspace,
                                fx.registry.freezes(),
                                &ChosenOver::UNNAMED,
                            )
                            .await;
                    }
                    Change::Overwrite => {
                        session
                            .overwrite_conflict(
                                &fx.workspace,
                                &fx.self_writes,
                                fx.registry.freezes(),
                                &ChosenOver::UNNAMED,
                            )
                            .await;
                    }
                    Change::Flush => {
                        flush_session(&session, &fx.workspace, &fx.self_writes).await;
                    }
                }
            };
            let changed = tokio::time::timeout(Duration::from_secs(10), async {
                tokio::pin!(changing);
                loop {
                    tokio::select! {
                        () = &mut changing => return false,
                        () = tokio::time::sleep(Duration::from_millis(5)) => {}
                    }
                    if !session.holds_unwritten_text() {
                        return true;
                    }
                }
            })
            .await
            .ok();
            assert_eq!(
                changed,
                Some(true),
                "fixture: {change:?} changed the session and waits at its record step"
            );
            let _ = release.send(());
            assert!(
                heard_within(landed).await,
                "fixture: the tick's write landed"
            );
            let _ = tokio::time::timeout(Duration::from_secs(10), ticking).await;
            // The flusher's next tick, then the reaper.
            session.persist_pending_recovery(&fx.workspace).await;
            fx.registry.reap_pass();
            assert_eq!(
                (
                    record_on_disk(&fx, "a.md"),
                    session.closed.load(Ordering::SeqCst)
                ),
                ("missing".to_string(), true),
                "(the record, the session reaped) after {change:?} was cancelled at its record step"
            );
        }
    }

    /// A reload that resolves records the state it leaves before it lets go
    /// of `io_lock`, and the state it leaves says its record is due: a reap
    /// pass between the reload's change of the session and its record step
    /// leaves the session, and the record step removes the record of the
    /// conflict it resolved.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reap_between_a_reloads_change_and_its_record_step_leaves_the_session() {
        let fx = fixture(&[("a.md", "alpha\nbeta\n")]);
        let (handle, _frames) = attach(&fx, "a.md", "w1", None).await;
        let session = Arc::clone(handle.session());
        session.apply_replace("c1", "alpha local\nbeta\n").unwrap();
        fx.external_write("a.md", "alpha disk\nbeta\n");
        let stat = fx.workspace.stat("a.md").unwrap();
        session
            .merge_disk_now("alpha disk\nbeta\n".to_string(), &stat, true, true)
            .await;
        session.persist_record(&fx.workspace).await.unwrap();
        drop(handle);
        backdate_detach(&session);
        let (entered_tx, entered) = tokio::sync::oneshot::channel();
        let (release, release_rx) = tokio::sync::oneshot::channel();
        session.test_hold_after_resolve(RecordGate {
            entered: entered_tx,
            release: release_rx,
        });
        let reloading = {
            let session = Arc::clone(&session);
            let workspace = Arc::clone(&fx.workspace);
            tokio::spawn(async move {
                session
                    .reload_from_disk(&workspace, &Freezes::default(), &ChosenOver::UNNAMED)
                    .await
            })
        };
        tokio::time::timeout(Duration::from_secs(10), entered)
            .await
            .expect("the reload resolved")
            .expect("gate");
        fx.registry.reap_pass();
        let reaped_between = session.closed.load(Ordering::SeqCst);
        let io_held = session.io_lock.try_lock().is_err();
        let _ = release.send(());
        let resolution = tokio::time::timeout(Duration::from_secs(10), reloading)
            .await
            .expect("the reload ended")
            .unwrap();
        fx.registry.reap_pass();
        assert_eq!(
            (
                reaped_between,
                io_held,
                resolution,
                record_on_disk(&fx, "a.md"),
                session.closed.load(Ordering::SeqCst)
            ),
            (
                false,
                true,
                Resolution::Resolved,
                "missing".to_string(),
                true
            ),
            "(reaped between the reload's change and its record step, io_lock held there, the \
             resolution, the record, reaped after it)"
        );
    }

    /// A resolve that reaches a session a close took, after its route looked
    /// the session up, changes nothing: an overwrite writes neither the file
    /// nor a record.
    #[tokio::test]
    async fn a_closed_sessions_overwrite_writes_nothing() {
        let fx = fixture(&[("a.md", "alpha\nbeta\n")]);
        let (handle, _frames) = attach(&fx, "a.md", "w1", None).await;
        handle
            .session()
            .apply_replace("c1", "alpha local\nbeta\n")
            .unwrap();
        fx.external_write("a.md", "alpha disk\nbeta\n");
        let stat = fx.workspace.stat("a.md").unwrap();
        handle
            .session()
            .merge_disk_now("alpha disk\nbeta\n".to_string(), &stat, true, true)
            .await;
        let session = Arc::clone(handle.session());
        drop(handle);
        fx.registry
            .close_all("reset", Some(&fx.workspace), &fx.self_writes)
            .await;
        assert!(session.closed.load(Ordering::Relaxed), "fixture: closed");
        let record_before = record_on_disk(&fx, "a.md");
        let resolution = session
            .overwrite_conflict(
                &fx.workspace,
                &fx.self_writes,
                &Freezes::default(),
                &ChosenOver::UNNAMED,
            )
            .await;
        assert_eq!(
            (
                resolution == Resolution::Resolved,
                fx.workspace.read_text("a.md").unwrap(),
                record_on_disk(&fx, "a.md"),
            ),
            (false, "alpha disk\nbeta\n".to_string(), record_before),
            "(resolved, the file, the record) after an overwrite of a closed session"
        );
    }

    /// A reload that reaches a session a close took, after its route looked
    /// the session up, changes nothing: the session keeps its text and its
    /// conflict, and its record stays as the close left it.
    #[tokio::test]
    async fn a_closed_sessions_reload_changes_nothing() {
        let fx = fixture(&[("a.md", "alpha\nbeta\n")]);
        let (handle, _frames) = attach(&fx, "a.md", "w1", None).await;
        handle
            .session()
            .apply_replace("c1", "alpha local\nbeta\n")
            .unwrap();
        fx.external_write("a.md", "alpha disk\nbeta\n");
        let stat = fx.workspace.stat("a.md").unwrap();
        handle
            .session()
            .merge_disk_now("alpha disk\nbeta\n".to_string(), &stat, true, true)
            .await;
        let session = Arc::clone(handle.session());
        drop(handle);
        fx.registry
            .close_all("reset", Some(&fx.workspace), &fx.self_writes)
            .await;
        assert!(session.closed.load(Ordering::Relaxed), "fixture: closed");
        let record_before = record_on_disk(&fx, "a.md");
        let resolution = session
            .reload_from_disk(&fx.workspace, &Freezes::default(), &ChosenOver::UNNAMED)
            .await;
        assert_eq!(
            (
                resolution,
                session.http_read_view().content,
                record_on_disk(&fx, "a.md"),
            ),
            (
                Resolution::Closed,
                "alpha local\nbeta\n".to_string(),
                record_before
            ),
            "(the resolution, the closed session's text, the record) after a reload of it"
        );
    }

    /// A session a close took, met while the editors are frozen, answers
    /// that they are frozen, not that it closed: a classic write and both
    /// resolves are refused as frozen, so the route judges nothing again
    /// while a close is under way.
    #[tokio::test]
    async fn a_closed_session_met_while_frozen_answers_frozen() {
        let fx = fixture(&[("a.md", "base")]);
        let (handle, _frames) = attach(&fx, "a.md", "w1", None).await;
        let session = Arc::clone(handle.session());
        drop(handle);
        fx.registry
            .close_all("reset", Some(&fx.workspace), &fx.self_writes)
            .await;
        assert!(session.closed.load(Ordering::Relaxed), "fixture: closed");
        let _frozen = fx.registry.freeze();
        let view = session.http_write_view();
        let write = session
            .apply_http_replace(
                "$http",
                "zombie",
                WritePreconditions {
                    authority_version: Some(view.authority_version),
                    expected_mtime_ns: view.disk_mtime_ns,
                    authority_epoch: view.epoch.clone(),
                    ..WritePreconditions::default()
                },
                fx.registry.freezes(),
            )
            .await;
        let reload = session
            .reload_from_disk(&fx.workspace, fx.registry.freezes(), &ChosenOver::UNNAMED)
            .await;
        let overwrite = session
            .overwrite_conflict(
                &fx.workspace,
                &fx.self_writes,
                fx.registry.freezes(),
                &ChosenOver::UNNAMED,
            )
            .await;
        assert_eq!(
            (
                matches!(write, Ok(HttpReplaceOutcome::Frozen)),
                reload,
                overwrite
            ),
            (true, Resolution::Frozen, Resolution::Frozen),
            "(the write answered frozen, the reload, the overwrite) of a closed session while frozen"
        );
    }

    /// A close sets `closed` under the session's record lock, after its own
    /// last record write: a record write that waited for the lock behind
    /// that one ends before the session is closed, so none of the closed
    /// session's lands after its replacement's.
    #[tokio::test]
    async fn a_close_closes_a_session_only_after_a_record_write_queued_behind_its_own() {
        let fx = fixture(&[("a.md", "base")]);
        let (handle, _frames) = attach(&fx, "a.md", "w1", None).await;
        let session = Arc::clone(handle.session());
        drop(handle);
        let (close_entered_tx, close_entered) = tokio::sync::oneshot::channel();
        let (close_release, close_release_rx) = tokio::sync::oneshot::channel();
        session.test_hold_next_record(RecordGate {
            entered: close_entered_tx,
            release: close_release_rx,
        });
        let close = {
            let registry = Arc::clone(&fx.registry);
            let workspace = Arc::clone(&fx.workspace);
            tokio::spawn(async move {
                registry
                    .close_all_at_shutdown(Some(&workspace), &SelfWrites::new(), StopKind::Exit)
                    .await
            })
        };
        tokio::time::timeout(Duration::from_secs(10), close_entered)
            .await
            .expect("the close's record write was held")
            .expect("gate");
        let queued = {
            let session = Arc::clone(&session);
            let workspace = Arc::clone(&fx.workspace);
            tokio::spawn(async move { session.persist_record(&workspace).await })
        };
        // The queued write waits for the record lock the close holds.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let (queued_entered_tx, queued_entered) = tokio::sync::oneshot::channel();
        let (queued_release, queued_release_rx) = tokio::sync::oneshot::channel();
        session.test_hold_next_record(RecordGate {
            entered: queued_entered_tx,
            release: queued_release_rx,
        });
        let _ = close_release.send(());
        tokio::time::timeout(Duration::from_secs(10), queued_entered)
            .await
            .expect("the queued record write took the lock next")
            .expect("gate");
        // Time for a close that did not wait for the lock to set `closed`.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let closed_while_it_wrote = session.closed.load(Ordering::SeqCst);
        let _ = queued_release.send(());
        let _ = tokio::time::timeout(Duration::from_secs(10), queued).await;
        let _ = tokio::time::timeout(Duration::from_secs(10), close).await;
        assert_eq!(
            (closed_while_it_wrote, session.closed.load(Ordering::SeqCst)),
            (false, true),
            "(closed while the queued record write held the lock, closed after)"
        );
    }

    /// A conflicted session holding `local` over `disk`, the file then
    /// changed again by another writer.
    async fn conflicted_then_changed_again(
        fx: &Fixture,
    ) -> (DocAttachHandle, mpsc::UnboundedReceiver<String>) {
        let (handle, mut frames) = attach(fx, "a.md", "w1", None).await;
        drain(&mut frames);
        handle
            .session()
            .apply_replace("c1", "alpha local\nbeta\n")
            .unwrap();
        fx.external_write("a.md", "alpha disk\nbeta\n");
        let stat = fx.workspace.stat("a.md").unwrap();
        handle
            .session()
            .merge_disk_now("alpha disk\nbeta\n".to_string(), &stat, true, true)
            .await;
        assert!(
            handle.session().conflict_baseline().is_some(),
            "fixture: conflicted"
        );
        drain(&mut frames);
        (handle, frames)
    }

    /// An overwrite whose write meets a file changed again since the
    /// conflict was captured resolves nothing and keeps the session in the
    /// conflict it held, its pages and its record saying so, rather than
    /// leaving it dirty over the newer file. The newer write lands after the
    /// overwrite's look found the file its conflict holds, and before its
    /// write: one that lands before the look is refused by the look.
    #[tokio::test]
    async fn an_overwrite_that_meets_a_newer_disk_write_keeps_the_session_conflicted() {
        let fx = fixture(&[("a.md", "alpha\nbeta\n")]);
        let (handle, mut frames) = conflicted_then_changed_again(&fx).await;
        let (entered_tx, entered) = tokio::sync::oneshot::channel();
        let (release, release_rx) = tokio::sync::oneshot::channel();
        handle.session().test_hold_next_write(RecordGate {
            entered: entered_tx,
            release: release_rx,
        });
        let overwrite = {
            let session = Arc::clone(handle.session());
            let workspace = Arc::clone(&fx.workspace);
            tokio::spawn(async move {
                session
                    .overwrite_conflict(
                        &workspace,
                        &SelfWrites::new(),
                        &Freezes::default(),
                        &ChosenOver::UNNAMED,
                    )
                    .await
            })
        };
        tokio::time::timeout(Duration::from_secs(10), entered)
            .await
            .expect("the overwrite's write was held")
            .expect("gate");
        fx.external_write("a.md", "alpha disk again\nbeta\n");
        let _ = release.send(());
        let resolution = tokio::time::timeout(Duration::from_secs(10), overwrite)
            .await
            .expect("the overwrite ended")
            .unwrap();
        let last_conflict = drain(&mut frames)
            .into_iter()
            .rev()
            .find(|frame| frame["type"] == "conflict")
            .map(|frame| frame["active"] == true);
        assert_eq!(
            (
                resolution,
                handle.session().http_read_view().disk_conflicted,
                last_conflict,
                record_on_disk(&fx, "a.md"),
                fx.workspace.read_text("a.md").unwrap(),
            ),
            (
                Resolution::Failed,
                true,
                Some(true),
                "conflicted alpha local\nbeta\n".to_string(),
                "alpha disk again\nbeta\n".to_string(),
            ),
            "(resolution, conflicted, the pages' last conflict word, the record, the file) after \
             an overwrite that met a newer disk write"
        );
    }

    /// An edit pushed while an overwrite's write is under way, which then
    /// fails, is in the conflict the session holds again: the conflict and
    /// the record name the session's version, so the record loads.
    #[tokio::test]
    async fn an_edit_during_a_failed_overwrite_leaves_a_conflict_its_record_can_load() {
        let fx = fixture(&[("a.md", "alpha\nbeta\n")]);
        let (handle, _frames) = conflicted_then_changed_again(&fx).await;
        let (entered_tx, entered) = tokio::sync::oneshot::channel();
        let (release, release_rx) = tokio::sync::oneshot::channel();
        handle.session().test_hold_next_write(RecordGate {
            entered: entered_tx,
            release: release_rx,
        });
        let overwrite = {
            let session = Arc::clone(handle.session());
            let workspace = Arc::clone(&fx.workspace);
            tokio::spawn(async move {
                session
                    .overwrite_conflict(
                        &workspace,
                        &SelfWrites::new(),
                        &Freezes::default(),
                        &ChosenOver::UNNAMED,
                    )
                    .await
            })
        };
        tokio::time::timeout(Duration::from_secs(10), entered)
            .await
            .expect("the overwrite's write was held")
            .expect("gate");
        let version = handle.session().lock_state().version;
        handle
            .push(
                version,
                None,
                vec![update("c1", json!([17, [0, "pushed\n"]]))],
            )
            .expect("a push while the overwrite writes");
        handle.session().test_fail_after_preflight();
        let _ = release.send(());
        let resolution = tokio::time::timeout(Duration::from_secs(10), overwrite)
            .await
            .expect("the overwrite ended")
            .expect("overwrite task");
        let (version, conflict_version) = {
            let st = handle.session().lock_state();
            let conflict_version = match &st.session_state {
                SessionState::Conflicted(conflict) => Some(conflict.authority_version),
                _ => None,
            };
            (st.version, conflict_version)
        };
        // The failure the seam made left a directory at the path; the file
        // is put back as the other writer left it before the record loads.
        std::fs::remove_dir(fx.root.path().join("a.md")).expect("the seam's directory");
        fx.workspace
            .write_text("a.md", "alpha disk\nbeta\n")
            .unwrap();
        let record = match recovery::read(&fx.workspace, RecoveryKind::Document, "a.md") {
            Ok(recovery::Stored::Record(record)) => Some(record),
            _ => None,
        };
        let loads = record.is_some_and(|record| {
            DocSession::from_recovery(
                "a.md",
                Some((
                    fx.workspace.read_text("a.md").unwrap(),
                    fx.workspace.stat("a.md").unwrap(),
                )),
                None,
                record,
            )
            .is_ok()
        });
        assert_eq!(
            (resolution, conflict_version, loads),
            (Resolution::Failed, Some(version), true),
            "(resolution, the conflict's version, the record loads) after an edit during a \
             failed overwrite"
        );
    }

    #[tokio::test]
    async fn reconcile_ignores_own_flush_echo() {
        let fx = fixture(&[("a.md", "ab")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);
        ha.push(0, None, vec![update("c1", json!([2, [0, "c"]]))])
            .unwrap();
        backdate_dirty(ha.session());
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        drain(&mut rxa);
        let version_before = ha.session().lock_state().version;

        // The watcher event our own flush produced: token matches,
        // nothing happens.
        reconcile_session(ha.session(), &fx.workspace).await;
        assert_eq!(ha.session().lock_state().version, version_before);
        assert_eq!(drain(&mut rxa).len(), 0);
    }

    #[tokio::test]
    async fn reconcile_merges_external_writes_as_disk_updates() {
        let fx = fixture(&[("a.md", "hello world")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        let (_hb, mut rxb) = attach(&fx, "a.md", "w2", None).await;
        drain(&mut rxa);
        drain(&mut rxb);

        // An agent appends to the file behind the server's back.
        std::fs::write(fx.root.path().join("a.md"), "hello world\nagent line\n").unwrap();
        fx.registry
            .reconcile_event(
                &fx.workspace,
                WatchEvent::file(
                    WatchKind::Modified,
                    "a.md",
                    chan_workspace::WorkspaceGeneration::default(),
                ),
            )
            .await;

        let (text, token) = ha.session().authority_view();
        assert_eq!(text, "hello world\nagent line\n");
        assert!(token.is_some(), "disk token adopted");
        let st = ha.session().lock_state();
        assert_eq!(st.version, 1);
        assert!(!st.session_state.is_dirty(), "authority equals disk: clean");
        drop(st);
        for rx in [&mut rxa, &mut rxb] {
            let frames = drain(rx);
            assert_eq!(frames.len(), 1);
            assert_eq!(frames[0]["type"], "updates");
            assert_eq!(frames[0]["updates"][0]["clientID"], "$disk");
        }
    }

    #[tokio::test]
    async fn reconcile_adopts_token_silently_on_equal_content() {
        let fx = fixture(&[("a.md", "same")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);

        // Rewrite the identical bytes: mtime changes, content does not.
        std::fs::write(fx.root.path().join("a.md"), "same").unwrap();
        let disk_token = fx.workspace.stat("a.md").unwrap().mtime_ns;
        reconcile_session(ha.session(), &fx.workspace).await;

        let st = ha.session().lock_state();
        assert_eq!(st.version, 0, "no synthetic update for equal content");
        assert_eq!(st.flushed_mtime_ns, disk_token, "token adopted");
        drop(st);
        assert_eq!(drain(&mut rxa).len(), 0, "silent adoption");
    }

    #[tokio::test]
    async fn removed_file_stops_flushing_and_never_resurrects() {
        let fx = fixture(&[("a.md", "content")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);

        std::fs::remove_file(fx.root.path().join("a.md")).unwrap();
        fx.registry
            .reconcile_event(
                &fx.workspace,
                WatchEvent::file(
                    WatchKind::Removed,
                    "a.md",
                    chan_workspace::WorkspaceGeneration::default(),
                ),
            )
            .await;
        // Absence corroborates across two observations before the
        // removal fans.
        assert_eq!(drain(&mut rxa).len(), 0, "first absence only parks");
        backdate_pending_removal(ha.session());
        fx.registry.reconcile_pending(&fx.workspace).await;

        let frames = drain(&mut rxa);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["type"], "removed");
        {
            let st = ha.session().lock_state();
            assert_eq!(st.flushed_mtime_ns, None);
            assert!(!st.session_state.is_dirty(), "flush clock stopped");
        }
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert!(
            !fx.workspace.exists("a.md"),
            "a deliberate delete is not resurrected"
        );

        // Nor does the next client edit: the session refuses it and stays
        // removed, and no flush writes the file again.
        let err = ha
            .push(0, None, vec![update("c1", json!([[7], [0, "fresh"]]))])
            .unwrap_err();
        assert!(matches!(err, PushError::Removed), "{err:?}");
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert!(
            !fx.workspace.exists("a.md"),
            "an edit does not bring the file back"
        );
        assert!(ha.session().is_removed());
    }

    /// A file that comes back after its session turned removed, holding the
    /// bytes of that session's last flush (Save here of the page's own text,
    /// a checkout of the last commit), is the person's file, not an echo of
    /// the session's own write: the session folds back to clean over it, so
    /// it serves reads and takes writes again and a page that attaches hears
    /// no `removed`, however long after.
    #[tokio::test]
    async fn a_file_recreated_with_its_last_flushs_bytes_brings_a_removed_session_back() {
        let fx = fixture(&[("a.md", "base\n")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);
        ha.push(0, None, vec![update("c1", json!([5, [0, "more\n"]]))])
            .unwrap();
        backdate_dirty(ha.session());
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        let flushed = fx.workspace.read_text("a.md").unwrap();
        assert_eq!(flushed, "base\nmore\n");

        std::fs::remove_file(fx.root.path().join("a.md")).unwrap();
        let event =
            |kind| WatchEvent::file(kind, "a.md", chan_workspace::WorkspaceGeneration::default());
        fx.registry
            .reconcile_event(&fx.workspace, event(WatchKind::Removed))
            .await;
        backdate_pending_removal(ha.session());
        fx.registry.reconcile_pending(&fx.workspace).await;
        assert!(ha.session().is_removed(), "fixture: the removal is held");

        std::fs::write(fx.root.path().join("a.md"), &flushed).unwrap();
        fx.registry
            .reconcile_event(&fx.workspace, event(WatchKind::Created))
            .await;
        // Every later look at the file, the flusher's included.
        fx.registry.reconcile_all(&fx.workspace).await;
        fx.registry.reconcile_pending(&fx.workspace).await;

        let (_hb, mut rxb) = attach(&fx, "a.md", "w2", None).await;
        let heard_removed = drain(&mut rxb)
            .iter()
            .any(|frame| frame["type"] == "removed");
        assert_eq!(
            (
                ha.session().is_removed(),
                heard_removed,
                ha.session().diverts_http_write()
            ),
            (false, false, true),
            "(still removed, a new attach heard removed, diverts a classic write)"
        );
    }

    /// A flush whose caller is gone while its write runs (a request dropped,
    /// a socket task or a flusher aborted at a grace's end) still leaves the
    /// session knowing what it wrote: the token, the baseline and the echo
    /// of that write, and its dirty mark cleared. The next edit then flushes
    /// over that write as over any of its own. Taken in by no one, the write
    /// is a stranger's to the session, and the next edit's flush meets it as
    /// an external edit and merges against a baseline the file has moved
    /// past: here that merge undoes the page's revert of line one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_flush_whose_caller_is_dropped_mid_write_still_takes_in_its_write() {
        let fx = fixture(&[("a.md", "alpha\nbeta\n")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);
        let session = Arc::clone(ha.session());
        session
            .apply_replace("writer", "alpha-http\nbeta\n")
            .unwrap();
        let (held, gate) = HeldWrite::new();
        session.test_hold_in_next_write(gate);
        let flushing = {
            let (session, workspace) = (Arc::clone(&session), Arc::clone(&fx.workspace));
            tokio::spawn(
                async move { flush_session(&session, &workspace, &SelfWrites::new()).await },
            )
        };
        assert!(held.entered(), "fixture: the flush reached its write");
        flushing.abort();
        let _ = flushing.await;
        // The write's job holds the io lock past its caller, until it has
        // taken in what it wrote: no reconcile reads the file in between.
        let held_by_the_job = session.io_lock.try_lock().is_err();
        assert!(held.release_and_end(), "the write's job ended");
        assert!(
            io_free(&session.io_lock).await,
            "the write's job let go of the io lock"
        );
        assert_eq!(
            fx.workspace.read_text("a.md").unwrap(),
            "alpha-http\nbeta\n",
            "fixture: the write landed"
        );
        let taken_in = {
            let st = session.lock_state();
            (
                st.session_state.is_dirty(),
                st.flushed_mtime_ns == fx.workspace.stat("a.md").unwrap().mtime_ns,
                st.baseline.content.clone(),
            )
        };

        session
            .apply_replace("writer", "alpha\nbeta-live\n")
            .unwrap();
        settle(&session, &fx.workspace, &fx.self_writes).await;
        assert_eq!(
            (
                held_by_the_job,
                taken_in,
                session.authority_view().0,
                fx.workspace.read_text("a.md").unwrap()
            ),
            (
                true,
                (false, true, "alpha-http\nbeta\n".to_string()),
                "alpha\nbeta-live\n".to_string(),
                "alpha\nbeta-live\n".to_string()
            ),
            "(the io lock held by the write's job once its caller was gone, (dirty, token is the \
             file's, baseline) after the dropped flush, the text, the file)"
        );
    }

    /// A disk fold's and a reload's diff off the state lock run on the
    /// blocking pool with the session's io lock owned by their job, as a
    /// flush's write is: a caller gone while the job runs (a reconciler or a
    /// request's task aborted) leaves the lock held until the job ends, and
    /// the session as it was, since only the caller commits what the job
    /// planned. The next fold then takes the file's text as any fold does.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_off_lock_diff_whose_caller_is_dropped_keeps_the_io_lock_until_its_job_ends() {
        let mut seen = Vec::new();
        for reload in [false, true] {
            let fx = fixture(&[("a.md", "one\ntwo\nthree\n")]);
            let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
            drain(&mut rxa);
            let session = Arc::clone(ha.session());
            fx.external_write("a.md", "one\nTWO\nthree\n");
            let (held, gate) = HeldWrite::new();
            session.test_hold_in_next_off_lock_job(gate);
            let diffing = {
                let (session, workspace) = (Arc::clone(&session), Arc::clone(&fx.workspace));
                tokio::spawn(async move {
                    if reload {
                        session
                            .reload_from_disk(&workspace, &Freezes::default(), &ChosenOver::UNNAMED)
                            .await;
                    } else {
                        reconcile_session(&session, &workspace).await;
                    }
                })
            };
            assert!(held.entered(), "fixture: the diff's job reached its gate");
            diffing.abort();
            let _ = diffing.await;
            let held_by_the_job = session.io_lock.try_lock().is_err();
            let text_meanwhile = session.authority_view().0;
            assert!(held.release_and_end(), "the diff's job ended");
            let let_go = io_free(&session.io_lock).await;
            reconcile_session(&session, &fx.workspace).await;
            seen.push((
                reload,
                held_by_the_job,
                text_meanwhile,
                let_go,
                session.authority_view().0,
            ));
        }
        let after = |reload| {
            (
                reload,
                true,
                "one\ntwo\nthree\n".to_string(),
                true,
                "one\nTWO\nthree\n".to_string(),
            )
        };
        assert_eq!(
            seen,
            vec![after(false), after(true)],
            "(a reload, the io lock held by the diff's job once its caller was gone, the text \
             then, the lock let go once the job ended, the text after the next fold)"
        );
    }

    #[tokio::test]
    async fn flush_echo_removed_event_is_not_a_removal() {
        let fx = fixture(&[("a.md", "ab")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);
        ha.push(0, None, vec![update("c1", json!([2, [0, "c"]]))])
            .unwrap();
        backdate_dirty(ha.session());
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        drain(&mut rxa);
        let token = ha.session().lock_state().flushed_mtime_ns;

        // The flusher's atomic temp+rename surfaces a watcher Removed
        // for a path that still exists on disk; it must reconcile as a
        // flush echo, not a removal.
        fx.registry
            .reconcile_event(
                &fx.workspace,
                WatchEvent::file(
                    WatchKind::Removed,
                    "a.md",
                    chan_workspace::WorkspaceGeneration::default(),
                ),
            )
            .await;

        assert_eq!(drain(&mut rxa).len(), 0, "no spurious removed frame");
        let st = ha.session().lock_state();
        assert_eq!(st.flushed_mtime_ns, token, "token untouched");
        assert!(!st.session_state.is_dirty(), "session stays clean");
    }

    #[tokio::test]
    async fn rename_away_still_fans_removed_for_the_source() {
        let fx = fixture(&[("a.md", "x")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);

        std::fs::rename(fx.root.path().join("a.md"), fx.root.path().join("b.md")).unwrap();
        fx.registry
            .reconcile_event(
                &fx.workspace,
                WatchEvent::rename(
                    Some("a.md".into()),
                    Some("b.md".into()),
                    false,
                    None,
                    chan_workspace::WorkspaceGeneration::default(),
                ),
            )
            .await;
        // The vacated source parks as a pending absence and fans the
        // removal once it corroborates.
        assert_eq!(drain(&mut rxa).len(), 0, "first absence only parks");
        backdate_pending_removal(ha.session());
        fx.registry.reconcile_pending(&fx.workspace).await;

        let frames = drain(&mut rxa);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["type"], "removed");
        assert!(ha.session().lock_state().flushed_mtime_ns.is_none());
    }

    #[tokio::test]
    async fn lagged_watch_reconciles_every_live_session() {
        let fx = fixture(&[("a.md", "one"), ("b.md", "two")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        let (hb, mut rxb) = attach(&fx, "b.md", "w1", None).await;
        drain(&mut rxa);
        drain(&mut rxb);

        std::fs::write(fx.root.path().join("a.md"), "one CHANGED").unwrap();
        fx.registry.reconcile_all(&fx.workspace).await;

        assert_eq!(ha.session().authority_view().0, "one CHANGED");
        assert_eq!(hb.session().authority_view().0, "two");
        assert_eq!(drain(&mut rxa).len(), 1, "merged session heard the update");
        assert_eq!(drain(&mut rxb).len(), 0, "untouched session stays silent");
    }

    #[tokio::test]
    async fn flush_cas_conflict_on_a_matching_token_reads_the_disk_back() {
        // An mtime-preserving external rewrite: the bytes diverge, the
        // timestamp stays on the session's token. `write_text_if_unchanged`
        // still refuses (that is what `expected_disk` is for), and the
        // reconcile that answers the refusal must read the disk back rather
        // than see a matching token, read nothing, and return -- which would
        // make attempt 1 replay the identical rejected job. `scene_sessions`
        // guards the same case by reading the disk and comparing bytes.
        let fx = fixture(&[("a.md", "seed\n")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);

        // Flush once: only a committed write leaves a verbatim baseline, and
        // only a verbatim baseline is offered as `expected_disk`. The attach
        // seed is newline-normalised, so it never is.
        ha.session()
            .apply_replace("c1", "one\ntwo\nthree\n")
            .expect("seed the flushed baseline");
        backdate_dirty(ha.session());
        assert!(flush_session(ha.session(), &fx.workspace, &fx.self_writes).await);
        drain(&mut rxa);
        let token = ha
            .session()
            .lock_state()
            .flushed_mtime_ns
            .expect("the flush stamps a token");

        fx.external_write_keeping_mtime("a.md", "one\ntwo\nEXTERNAL\n", token);
        ha.session()
            .apply_replace("c1", "ONE\ntwo\nthree\n")
            .expect("local edit");
        drain(&mut rxa);
        backdate_dirty(ha.session());

        let settled = flush_session(ha.session(), &fx.workspace, &fx.self_writes).await;
        assert!(!settled, "the CAS refuses while the disk diverges");
        assert_eq!(
            fx.workspace.read_text("a.md").unwrap(),
            "one\ntwo\nEXTERNAL\n",
            "the refused write must not have landed",
        );
        {
            let st = ha.session().lock_state();
            assert!(
                st.session_state.content_observation().is_some(),
                "the conflict must park an observation, not replay the job",
            );
            assert_eq!(
                st.flush_failures, 0,
                "the retry stops at the deferral; a second attempt would \
                 have fanned a failure",
            );
        }

        // The observation holds: the divergence reconciles through the
        // ordinary three-way merge, which here is clean (the two edits
        // touch different lines).
        backdate_pending_fold(ha.session());
        fx.registry.reconcile_pending(&fx.workspace).await;
        assert_eq!(
            ha.session().authority_view().0,
            "ONE\ntwo\nEXTERNAL\n",
            "the external line and the local line both survive",
        );

        // And the session is flushable again: the merged authority commits.
        backdate_dirty(ha.session());
        assert!(flush_session(ha.session(), &fx.workspace, &fx.self_writes).await);
        assert_eq!(
            fx.workspace.read_text("a.md").unwrap(),
            "ONE\ntwo\nEXTERNAL\n"
        );
    }

    #[tokio::test]
    async fn flush_cas_conflict_enters_conflicted_after_corroboration() {
        let fx = fixture(&[("a.md", "base")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);
        ha.push(0, None, vec![update("c1", json!([4, [0, " typed"]]))])
            .unwrap();
        drain(&mut rxa);

        // Stale the session token: an external write bumps the mtime.
        std::fs::write(fx.root.path().join("a.md"), "external").unwrap();
        backdate_dirty(ha.session());
        let settled = flush_session(ha.session(), &fx.workspace, &fx.self_writes).await;

        // The conflict defers to corroboration: nothing merged yet, no
        // failure fanned, the divergent observation parked.
        assert!(!settled, "deferred fold-in is not a settled flush");
        assert!(
            !fx.self_writes.should_suppress("a.md"),
            "the CAS-conflict arm must cancel its reservation"
        );
        assert_eq!(ha.session().authority_view().0, "base typed");
        assert_eq!(drain(&mut rxa).len(), 0, "no fan while parked");
        {
            let st = ha.session().lock_state();
            assert!(st.session_state.content_observation().is_some());
            assert_eq!(st.flush_failures, 0, "a deferral is not a failure");
        }

        // The observation holds: the three-way merge proves the edits
        // overlap, keeps both sides, and pauses flush.
        backdate_pending_fold(ha.session());
        fx.registry.reconcile_pending(&fx.workspace).await;
        let (text, _) = ha.session().authority_view();
        assert_eq!(text, "base typed");
        assert_eq!(fx.workspace.read_text("a.md").unwrap(), "external");
        let st = ha.session().lock_state();
        let SessionState::Conflicted(conflict) = &st.session_state else {
            panic!("corroborated divergence must enter Conflicted");
        };
        assert_eq!(conflict.disk_version, content_hash("external"));
        drop(st);
        let frames = drain(&mut rxa);
        assert_eq!(frames.len(), 1, "no actor silently wins; the conflict fans");
        assert_eq!(frames[0]["type"], "conflict");
        assert_eq!(frames[0]["active"], true);
    }

    #[tokio::test]
    async fn close_all_flushes_fans_closed_and_empties_the_registry() {
        let fx = fixture(&[("a.md", ""), ("b.md", "clean")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        let (hb, mut rxb) = attach(&fx, "b.md", "w1", None).await;
        drain(&mut rxa);
        drain(&mut rxb);
        ha.push(0, None, vec![update("c1", json!([[0, "dirty"]]))])
            .unwrap();
        drain(&mut rxa);

        fx.registry
            .close_all("reset", Some(&fx.workspace), &fx.self_writes)
            .await;

        assert_eq!(fx.workspace.read_text("a.md").unwrap(), "dirty");
        let a_frames = drain(&mut rxa);
        assert_eq!(a_frames.last().unwrap()["type"], "closed");
        assert_eq!(a_frames.last().unwrap()["reason"], "reset");
        assert_eq!(drain(&mut rxb).last().unwrap()["type"], "closed");
        assert_eq!(fx.registry.lock_sessions().len(), 0);
        assert!(matches!(
            ha.push(1, None, vec![update("c1", json!([5]))]),
            Err(PushError::Closed)
        ));
        assert!(matches!(
            hb.push(0, None, vec![update("c1", json!([5]))]),
            Err(PushError::Closed)
        ));
    }

    #[tokio::test]
    async fn http_replace_fans_and_marks_dirty() {
        let fx = fixture(&[("a.md", "old")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);

        ha.session().apply_replace("$http", "new body").unwrap();
        let frames = drain(&mut rxa);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["type"], "updates");
        assert_eq!(frames[0]["updates"][0]["clientID"], "$http");
        let st = ha.session().lock_state();
        assert_eq!(st.text, "new body");
        assert_eq!(st.version, 1);
        assert!(st.session_state.is_dirty(), "PUT divert flushes explicitly");
        drop(st);

        // Equal content is a no-op.
        ha.session().apply_replace("$http", "new body").unwrap();
        assert_eq!(drain(&mut rxa).len(), 0);
        assert_eq!(ha.session().lock_state().version, 1);

        // The divert-side size gate holds here too.
        let too_big = "x".repeat(TEXT_WRITE_LIMIT as usize + 1);
        assert!(matches!(
            ha.session().apply_replace("$http", &too_big),
            Err(ApplyError::DocTooLarge { .. })
        ));
    }

    #[tokio::test]
    async fn legacy_oversize_session_can_shrink_within_its_semantic_budget() {
        let fx = fixture(&[]);
        let legacy = "x".repeat(3 * 1024 * 1024);
        std::fs::write(fx.root.path().join("legacy.txt"), &legacy).unwrap();
        let (ha, mut rx) = attach(&fx, "legacy.txt", "w1", None).await;
        drain(&mut rx);

        let smaller = "y".repeat(5 * 1024 * 1024 / 2);
        ha.session().apply_replace("$http", &smaller).unwrap();

        assert_eq!(ha.session().authority_view().0.len(), smaller.len());
    }

    #[tokio::test]
    async fn post_preflight_write_failure_cancels_suppression() {
        let fx = fixture(&[("a.md", "x")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);
        ha.push(0, None, vec![update("c1", json!([1, [0, "y"]]))])
            .unwrap();

        // The strict preflight succeeds, then the hook replaces the
        // target with a directory inside the blocking write task.
        ha.session().test_fail_after_preflight();
        let ok = flush_session(ha.session(), &fx.workspace, &fx.self_writes).await;
        assert!(
            !fx.self_writes.should_suppress("a.md"),
            "a post-preflight failure must cancel watcher suppression"
        );
        assert!(!ok, "failed write must report false");
        {
            let st = ha.session().lock_state();
            assert!(st.session_state.is_dirty(), "content stays dirty in memory");
        }
        assert!(fx.root.path().join("a.md").is_dir());

        // Restore the disk side and its CAS token; the retained
        // authority then commits normally.
        std::fs::remove_dir(fx.root.path().join("a.md")).unwrap();
        fx.external_write("a.md", "x");
        ha.session().lock_state().flushed_mtime_ns = fx.workspace.stat("a.md").unwrap().mtime_ns;
        assert!(flush_session(ha.session(), &fx.workspace, &fx.self_writes).await);
        assert_eq!(fx.workspace.read_text("a.md").unwrap(), "xy");
    }

    #[tokio::test]
    async fn crlf_seed_normalizes_to_lf_without_proactive_flush() {
        let fx = fixture(&[("a.md", "a\r\nb\rc")]);
        let disk_token = fx.workspace.stat("a.md").unwrap().mtime_ns;
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;

        let frames = drain(&mut rxa);
        assert_eq!(frames[0]["type"], "snapshot");
        assert_eq!(frames[0]["doc"], "a\nb\nc", "authority text is pure LF");
        assert_eq!(frames[0]["dirty"], false);
        {
            let st = ha.session().lock_state();
            assert!(!st.session_state.is_dirty(), "normalization is not an edit");
            assert_eq!(st.flushed_mtime_ns, disk_token, "CRLF file's token adopted");
            assert_eq!(st.len16, 5);
        }

        // No proactive flush: the disk keeps its CRLF bytes until a
        // real edit lands.
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert_eq!(fx.workspace.read_text("a.md").unwrap(), "a\r\nb\rc");
    }

    #[tokio::test]
    async fn crlf_disk_merge_converges_clients_on_lf() {
        let fx = fixture(&[("a.md", "one\ntwo")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        let (_hb, mut rxb) = attach(&fx, "a.md", "w2", None).await;
        drain(&mut rxa);
        drain(&mut rxb);

        std::fs::write(fx.root.path().join("a.md"), "one\r\ntwo\r\nthree\r\n").unwrap();
        fx.registry
            .reconcile_event(
                &fx.workspace,
                WatchEvent::file(
                    WatchKind::Modified,
                    "a.md",
                    chan_workspace::WorkspaceGeneration::default(),
                ),
            )
            .await;

        assert_eq!(ha.session().authority_view().0, "one\ntwo\nthree\n");
        for rx in [&mut rxa, &mut rxb] {
            let frames = drain(rx);
            assert_eq!(frames.len(), 1);
            assert_eq!(frames[0]["updates"][0]["clientID"], "$disk");
        }

        // Rewriting the same CRLF bytes bumps only the mtime: after
        // normalization the content is equal, so the token is adopted
        // silently and no synthetic update fans.
        std::fs::write(fx.root.path().join("a.md"), "one\r\ntwo\r\nthree\r\n").unwrap();
        let new_token = fx.workspace.stat("a.md").unwrap().mtime_ns;
        let version_before = ha.session().lock_state().version;
        reconcile_session(ha.session(), &fx.workspace).await;
        let st = ha.session().lock_state();
        assert_eq!(st.version, version_before);
        assert_eq!(st.flushed_mtime_ns, new_token);
        drop(st);
        assert_eq!(drain(&mut rxa).len(), 0);
    }

    #[tokio::test]
    async fn a_crlf_fold_in_does_not_wedge_every_later_flush() {
        let fx = fixture(&[("a.md", "one\r\ntwo\r\n")]);
        let (ha, _rxa) = attach(&fx, "a.md", "w1", None).await;

        // An external tool rewrites the file, still CRLF. The reconciler
        // folds it in and re-stamps the durable baseline, which holds the
        // LF-normalized text rather than the file's own bytes.
        fx.external_write("a.md", "one\r\ntwo\r\nthree\r\n");
        reconcile_session(ha.session(), &fx.workspace).await;

        // The user types. A baseline stamped verbatim over that folded
        // text offers itself as the CAS expectation on a matching mtime,
        // `disk_still_holds` compares it against the raw CRLF bytes, and
        // the refused write replays on every flush tick forever: the edit
        // never lands, the clients keep a flush-error banner, and the
        // dirty session is never reaped.
        let (version, len16) = {
            let st = ha.session().lock_state();
            (st.version, st.len16)
        };
        ha.push(version, None, vec![update("c1", json!([len16, [0, "!"]]))])
            .unwrap();
        backdate_dirty(ha.session());
        for _ in 0..3 {
            fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        }

        assert_eq!(
            fx.workspace.read_text("a.md").unwrap(),
            "one\ntwo\nthree\n!",
            "the edit lands, and the first save converts the file to LF"
        );
        assert_eq!(
            ha.session().lock_state().flush_failures,
            0,
            "no tick refused the write"
        );
    }

    #[tokio::test]
    async fn first_edit_after_crlf_seed_flushes_lf_to_disk() {
        let fx = fixture(&[("a.md", "l1\r\nl2")]);
        let (ha, _rxa) = attach(&fx, "a.md", "w1", None).await;

        // Seeded doc is "l1\nl2" (5 units); append "!".
        ha.push(0, None, vec![update("c1", json!([5, [0, "!"]]))])
            .unwrap();
        backdate_dirty(ha.session());
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;

        let on_disk = fx.workspace.read_text("a.md").unwrap();
        assert_eq!(
            on_disk, "l1\nl2!",
            "LF conversion lands with the first save"
        );
        assert!(!on_disk.contains('\r'));
    }

    #[tokio::test]
    async fn attach_rejects_invalid_and_missing_paths() {
        let fx = fixture(&[]);
        for path in ["../escape.md", "no-such.md"] {
            let err = fx
                .registry
                .attach(&fx.workspace, path, "w1", None)
                .await
                .err();
            assert!(err.is_some(), "attach must fail for {path}");
        }
        assert_eq!(fx.registry.lock_sessions().len(), 0);
    }

    // ---- untrusted-filesystem reconcile guards. A filesystem can lie
    // about a just-flushed write (Google-Drive FUSE clients re-stamp
    // mtime when the upload commits and serve stale or empty
    // read-after-write); these tests hold that no such lie blanks a
    // session, reverts confirmed edits, or discards dirty ones.

    #[tokio::test]
    async fn empty_read_after_flush_is_refused_and_disk_restored() {
        // Seed 16 UTF-16 units: "# plan\nline one\n".
        let fx = fixture(&[("a.md", "# plan\nline one\n")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        let (_hb, mut rxb) = attach(&fx, "a.md", "w2", None).await;
        drain(&mut rxa);
        drain(&mut rxb);

        // The user types; the edit is confirmed and flushed. Disk is good.
        ha.push(0, None, vec![update("c1", json!([16, [0, "typed"]]))])
            .unwrap();
        backdate_dirty(ha.session());
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        drain(&mut rxa);
        drain(&mut rxb);
        assert_eq!(
            fx.workspace.read_text("a.md").unwrap(),
            "# plan\nline one\ntyped"
        );

        // The user keeps typing: an unflushed (dirty) edit lands.
        ha.push(1, None, vec![update("c1", json!([21, [0, " more"]]))])
            .unwrap();
        drain(&mut rxa);
        drain(&mut rxb);
        assert!(ha.session().lock_state().session_state.is_dirty());

        // The watcher echo of OUR OWN flush comes back with a re-stamped
        // mtime, and the read-after-write returns the upload placeholder:
        // EMPTY content. Through the Workspace API this is
        // indistinguishable from truncating the file behind the server's
        // back.
        std::fs::write(fx.root.path().join("a.md"), "").unwrap();
        fx.registry
            .reconcile_event(
                &fx.workspace,
                WatchEvent::file(
                    WatchKind::Modified,
                    "a.md",
                    chan_workspace::WorkspaceGeneration::default(),
                ),
            )
            .await;

        // Refused: the authority keeps every confirmed and dirty edit,
        // no client hears a $disk update, and the observation parks as
        // pending with the token adopted.
        let (text, _) = ha.session().authority_view();
        assert_eq!(text, "# plan\nline one\ntyped more");
        {
            let st = ha.session().lock_state();
            assert!(st.session_state.is_dirty(), "dirty edit survives");
            assert!(
                st.session_state.content_observation().is_some(),
                "observation parked"
            );
        }
        for rx in [&mut rxa, &mut rxb] {
            assert_eq!(drain(rx).len(), 0, "no $disk fan for the refusal");
        }

        // The adopted token lets the next flush CAS-write the authority
        // back over the suspect empty file: the live session wins.
        backdate_dirty(ha.session());
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert_eq!(
            fx.workspace.read_text("a.md").unwrap(),
            "# plan\nline one\ntyped more"
        );
        // The restore's echo clears the pending observation.
        fx.registry.reconcile_pending(&fx.workspace).await;
        assert!(ha
            .session()
            .lock_state()
            .session_state
            .content_observation()
            .is_none());
    }

    #[tokio::test]
    async fn stale_prewrite_read_is_recognized_as_own_echo() {
        let fx = fixture(&[("a.md", "v1")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);
        ha.session().lock_state().disk_echo.test_freeze_at_seed();

        // Typed + confirmed + flushed: disk has "v1 typed".
        ha.push(0, None, vec![update("c1", json!([2, [0, " typed"]]))])
            .unwrap();
        backdate_dirty(ha.session());
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        drain(&mut rxa);
        assert_eq!(fx.workspace.read_text("a.md").unwrap(), "v1 typed");

        // The flush's own echo arrives with a re-stamped mtime and the
        // read serves the PRE-write content: bytes this session itself
        // adopted at seed time, still in the echo ring.
        std::fs::write(fx.root.path().join("a.md"), "v1").unwrap();
        let stale_token = fx.workspace.stat("a.md").unwrap().mtime_ns;
        fx.registry
            .reconcile_event(
                &fx.workspace,
                WatchEvent::file(
                    WatchKind::Modified,
                    "a.md",
                    chan_workspace::WorkspaceGeneration::default(),
                ),
            )
            .await;

        // The authority keeps the flushed edit; no client hears a $disk
        // revert; the observed token is adopted so CAS writes stay
        // viable against whatever identity the fs reports.
        let (text, token) = ha.session().authority_view();
        assert_eq!(text, "v1 typed", "flushed edit survives the stale read");
        assert_eq!(token, stale_token, "token adopted from the observation");
        assert_eq!(drain(&mut rxa).len(), 0, "no $disk fan");
        assert!(!ha.session().lock_state().session_state.is_dirty());
    }

    #[tokio::test]
    async fn external_restore_folds_after_echo_ttl() {
        let fx = fixture(&[("a.md", "v1")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);
        // The expiry half of this test travels time with `test_age_disk_echo`
        // rather than waiting, so the TTL only has to outlast the real time
        // spent reaching the "still live" assertion below. Keep it far longer
        // than that costs: at 500ms the two reconciles could outrun their own
        // echo entry on a loaded machine, and the live-entry assertion failed
        // as though the entry had never protected authority.
        ha.session().test_set_disk_echo_ttl(Duration::from_secs(30));
        ha.session()
            .lock_state()
            .disk_echo
            .note_written(content_hash("v1"));

        std::fs::write(fx.root.path().join("a.md"), "v2").unwrap();
        reconcile_session(ha.session(), &fx.workspace).await;
        assert_eq!(ha.session().authority_view().0, "v2");
        drain(&mut rxa);

        std::fs::write(fx.root.path().join("a.md"), "v1").unwrap();
        reconcile_session(ha.session(), &fx.workspace).await;
        assert_eq!(
            ha.session().authority_view().0,
            "v2",
            "a live echo-ring entry still protects authority"
        );
        assert!(
            ha.session()
                .lock_state()
                .session_state
                .content_observation()
                .is_some(),
            "the restore observation remains scheduled"
        );

        ha.session().test_age_disk_echo(Duration::from_secs(31));
        fx.registry.reconcile_pending(&fx.workspace).await;
        assert_eq!(ha.session().authority_view().0, "v1");
        let frames = drain(&mut rxa);
        assert_eq!(frames.len(), 1, "{frames:?}");
        assert_eq!(frames[0]["updates"][0]["clientID"], "$disk");
    }

    #[tokio::test]
    async fn external_restore_of_adopted_content_converges_at_watcher_speed() {
        // `# Hello` -> `# Hello world` -> `# Hello`, the shape every
        // undo, revert and `git checkout` takes, and the one agents hit
        // when they edit through the filesystem instead of the MCP
        // server. The restore matches bytes this session adopted
        // moments earlier; holding those for the write window left the
        // editor stale for the better part of a minute.
        let fx = fixture(&[("a.md", "# Hello")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);
        // Production asymmetry, compressed: a wide window for bytes we
        // wrote, a burst-scale one for bytes we merely read. Re-seed
        // the attach hash so the ring matches a freshly opened tab.
        {
            let mut st = ha.session().lock_state();
            st.disk_echo =
                DiskEchoRing::with_ttls(Duration::from_secs(60), Duration::from_millis(20));
            st.disk_echo.note_adopted(content_hash("# Hello"));
        }

        std::fs::write(fx.root.path().join("a.md"), "# Hello world").unwrap();
        reconcile_session(ha.session(), &fx.workspace).await;
        assert_eq!(ha.session().authority_view().0, "# Hello world");
        drain(&mut rxa);

        ha.session().test_age_disk_echo(Duration::from_millis(40));
        std::fs::write(fx.root.path().join("a.md"), "# Hello").unwrap();
        reconcile_session(ha.session(), &fx.workspace).await;
        assert_eq!(
            ha.session().authority_view().0,
            "# Hello",
            "an adopted-content restore folds without waiting out the write window"
        );
        let frames = drain(&mut rxa);
        assert_eq!(frames.len(), 1, "{frames:?}");
        assert_eq!(frames[0]["updates"][0]["clientID"], "$disk");
    }

    #[tokio::test]
    async fn truncation_on_a_never_flushed_session_needs_only_corroboration() {
        // A session that has never written has no in-flight upload
        // to blame an empty read on, so corroboration is the only
        // guard it needs (the attach seed alone must not make the
        // ring look busy). No TTL override here on purpose: the
        // production windows must already allow this.
        let fx = fixture(&[("a.md", "content")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);

        std::fs::write(fx.root.path().join("a.md"), "").unwrap();
        reconcile_session(ha.session(), &fx.workspace).await;
        assert_eq!(
            ha.session().authority_view().0,
            "content",
            "an uncorroborated empty read still parks"
        );
        assert_eq!(
            drain(&mut rxa).len(),
            0,
            "nothing fanned before corroboration"
        );

        backdate_pending_fold(ha.session());
        fx.registry.reconcile_pending(&fx.workspace).await;
        assert_eq!(ha.session().authority_view().0, "");
        let frames = drain(&mut rxa);
        assert_eq!(frames.len(), 1, "{frames:?}");
        assert_eq!(frames[0]["updates"][0]["clientID"], "$disk");
    }

    #[tokio::test]
    async fn stale_token_echo_never_reverts_midflight_typing() {
        // A reconcile that observes the disk while the flush's token
        // commit is still pending (the io_lock serializes the real
        // tasks; this simulates the pre-commit token state directly)
        // must recognize the flushed bytes as its own via the echo
        // ring, not revert the keystrokes that landed mid-flush.
        let fx = fixture(&[("a.md", "base")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);
        let pre_flush_token = ha.session().lock_state().flushed_mtime_ns;

        ha.push(0, None, vec![update("c1", json!([4, [0, " one"]]))])
            .unwrap();
        backdate_dirty(ha.session());
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        drain(&mut rxa);

        // Typing lands right after the write hit the disk.
        ha.push(1, None, vec![update("c1", json!([8, [0, " two"]]))])
            .unwrap();
        drain(&mut rxa);
        ha.session().lock_state().flushed_mtime_ns = pre_flush_token;

        reconcile_session(ha.session(), &fx.workspace).await;

        // The mid-flight keystrokes survive, stay dirty (they still
        // need their own flush), and no $disk revert is fanned.
        let (text, _) = ha.session().authority_view();
        assert_eq!(text, "base one two");
        {
            let st = ha.session().lock_state();
            assert!(st.session_state.is_dirty(), "unflushed typing stays dirty");
        }
        assert_eq!(drain(&mut rxa).len(), 0, "no $disk fan");
    }

    #[tokio::test]
    async fn external_edit_into_dirty_session_does_not_discard_authority() {
        let fx = fixture(&[("a.md", "base")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);
        ha.push(0, None, vec![update("c1", json!([4, [0, " typed"]]))])
            .unwrap();
        drain(&mut rxa);
        assert!(ha.session().lock_state().session_state.is_dirty());

        // A genuine external edit lands while the session is dirty:
        // not our bytes, so it must corroborate before folding in.
        std::fs::write(fx.root.path().join("a.md"), "external").unwrap();
        ha.session().lock_state().flushed_mtime_ns = None;
        fx.registry
            .reconcile_event(
                &fx.workspace,
                WatchEvent::file(
                    WatchKind::Modified,
                    "a.md",
                    chan_workspace::WorkspaceGeneration::default(),
                ),
            )
            .await;
        assert_eq!(ha.session().authority_view().0, "base typed");
        assert_eq!(drain(&mut rxa).len(), 0, "first observation only parks");

        // The observation holds. The merge proves this overlap and
        // retains the local authority for explicit resolution; disk
        // must never silently win, and the conflict fans loudly.
        backdate_pending_fold(ha.session());
        fx.registry.reconcile_pending(&fx.workspace).await;
        assert_eq!(ha.session().authority_view().0, "base typed");
        let frames = drain(&mut rxa);
        assert_eq!(frames.len(), 1, "no actor silently wins; the conflict fans");
        assert_eq!(frames[0]["type"], "conflict");
        assert_eq!(frames[0]["active"], true);
    }

    #[tokio::test]
    async fn changing_disk_under_corroboration_restarts_the_clock() {
        let fx = fixture(&[("a.md", "base")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);
        ha.push(0, None, vec![update("c1", json!([4, [0, "!"]]))])
            .unwrap();
        drain(&mut rxa);

        // First divergent observation parks; the disk then changes
        // AGAIN before the re-check: the fresh observation replaces the
        // pending one instead of corroborating it.
        std::fs::write(fx.root.path().join("a.md"), "flicker one").unwrap();
        reconcile_session(ha.session(), &fx.workspace).await;
        backdate_pending_fold(ha.session());
        std::fs::write(fx.root.path().join("a.md"), "flicker two").unwrap();
        reconcile_session(ha.session(), &fx.workspace).await;
        assert_eq!(ha.session().authority_view().0, "base!");
        assert_eq!(drain(&mut rxa).len(), 0, "unstable disk never folds");
    }

    #[tokio::test]
    async fn honest_truncation_folds_once_guards_lapse() {
        let fx = fixture(&[("a.md", "content")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);
        // Expire the seed entry so the ring reads as stale history, the
        // state after a minute of idling.
        ha.session().test_set_disk_echo_ttl(Duration::from_nanos(1));

        // A clean session, no recent self-writes: an external truncation
        // is suspicious only until corroborated.
        std::fs::write(fx.root.path().join("a.md"), "").unwrap();
        reconcile_session(ha.session(), &fx.workspace).await;
        assert_eq!(ha.session().authority_view().0, "content");
        assert_eq!(drain(&mut rxa).len(), 0, "first observation parks");

        backdate_pending_fold(ha.session());
        fx.registry.reconcile_pending(&fx.workspace).await;
        assert_eq!(ha.session().authority_view().0, "");
        let frames = drain(&mut rxa);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["updates"][0]["clientID"], "$disk");
    }

    #[tokio::test]
    async fn transient_absence_does_not_fan_removed() {
        let fx = fixture(&[("a.md", "content")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);

        // A non-atomic replace vanishes the path for one observation;
        // it is back before the corroborating re-check.
        std::fs::remove_file(fx.root.path().join("a.md")).unwrap();
        reconcile_session(ha.session(), &fx.workspace).await;
        assert_eq!(drain(&mut rxa).len(), 0, "absence only parks");
        assert!(ha
            .session()
            .lock_state()
            .session_state
            .removal_observation()
            .is_some());

        std::fs::write(fx.root.path().join("a.md"), "content").unwrap();
        reconcile_session(ha.session(), &fx.workspace).await;
        assert!(ha
            .session()
            .lock_state()
            .session_state
            .removal_observation()
            .is_none());
        // The re-appeared file reconciles as equal content (or an echo);
        // either way no removed frame was ever fanned.
        for f in drain(&mut rxa) {
            assert_ne!(f["type"], "removed");
        }
    }

    fn modified(path: &str) -> WatchEvent {
        WatchEvent::file(
            WatchKind::Modified,
            path,
            chan_workspace::WorkspaceGeneration::default(),
        )
    }

    #[test]
    fn the_flusher_leaves_its_worker_free_while_the_cell_is_held() {
        let free = held_cell::worker_stays_free(|cell| {
            let (stop, stopped) = watch::channel(false);
            let _flusher = spawn_flusher(
                Arc::new(DocRegistry::new()),
                cell,
                Arc::new(SelfWrites::new()),
                stopped,
                None,
            );
            stop
        });
        assert!(
            free,
            "the document flusher's tick waited for a held workspace cell on its runtime's only worker"
        );
    }

    #[test]
    fn the_flusher_told_to_stop_leaves_its_worker_free_while_the_cell_is_held() {
        let free = held_cell::worker_stays_free(|cell| {
            let (stop, stopped) = watch::channel(false);
            let _flusher = spawn_flusher(
                Arc::new(DocRegistry::new()),
                cell,
                Arc::new(SelfWrites::new()),
                stopped,
                None,
            );
            stop.send(true).expect("the flusher listens");
            stop
        });
        assert!(
            free,
            "the document flusher told to stop waited for a held workspace cell on its runtime's only worker"
        );
    }

    #[test]
    fn the_reconciler_leaves_its_worker_free_while_the_cell_is_held() {
        let free = held_cell::worker_stays_free(|cell| {
            let (events, _) = broadcast::channel(16);
            let (stop, stopped) = watch::channel(false);
            let _reconciler = spawn_reconciler(
                Arc::new(DocRegistry::new()),
                cell,
                events.subscribe(),
                stopped,
            );
            events
                .send(modified("a.md"))
                .expect("the reconciler listens");
            (events, stop)
        });
        assert!(
            free,
            "the document reconciler waited for a held workspace cell on its runtime's only worker"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_event_met_by_a_held_cell_is_reconciled_once_the_cell_is_let_go() {
        let fx = fixture(&[("a.md", "hello")]);
        let (ha, _frames) = attach(&fx, "a.md", "w1", None).await;
        let (events, _) = broadcast::channel(16);
        let (_stop, stopped) = watch::channel(false);
        let cell = held_cell::cell_of(&fx.workspace);
        let _reconciler = spawn_reconciler(
            fx.registry.clone(),
            cell.clone(),
            events.subscribe(),
            stopped,
        );
        fx.external_write("a.md", "hello\nfrom outside\n");

        let met = held_cell::while_held(&cell, || {
            events
                .send(modified("a.md"))
                .expect("the reconciler listens");
            // No value is queued once the reconciler, the only receiver, has
            // taken it. It takes one event at a time and looks into the cell
            // for each before it takes the next, so once it has taken a
            // second it has met the held cell with the first. The second
            // names a path with no session: only the reconcile owed to the
            // first can fold the outside write in.
            let took_the_first = held_cell::within(held_cell::MUST_HAPPEN, || events.is_empty());
            events
                .send(modified("no-session.md"))
                .expect("the reconciler listens");
            took_the_first && held_cell::within(held_cell::MUST_HAPPEN, || events.is_empty())
        });
        assert!(met, "the reconciler never took its events");

        let reconciled = held_cell::within(held_cell::MUST_HAPPEN, || {
            ha.session().authority_view().0 == "hello\nfrom outside\n"
        });
        assert!(
            reconciled,
            "an event that met a held workspace cell was never reconciled: the session reads {:?}",
            ha.session().authority_view().0
        );
    }

    /// A flusher told to stop while the workspace cell is held, as a reset
    /// or an import holds it through a wait that ends busy, keeps looking
    /// past the point where it says that the cell is still held. Once the
    /// cell is let go with its workspace in it, the flusher flushes what
    /// the session holds, closes it and ends: the stop sent inside the hold
    /// is the only one it is sent.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_flusher_told_to_stop_flushes_after_a_long_hold_that_ends_busy() {
        let fx = fixture(&[("a.md", "hello")]);
        let (ha, _frames) = attach(&fx, "a.md", "w1", None).await;
        ha.session().apply_replace("writer", "unflushed").unwrap();
        let (stop, stopped) = watch::channel(false);
        let cell = held_cell::cell_of(&fx.workspace);
        let flusher = spawn_flusher(
            fx.registry.clone(),
            cell.clone(),
            Arc::new(SelfWrites::new()),
            stopped,
            None,
        );

        held_cell::while_held(&cell, || {
            stop.send(true).expect("the flusher listens");
            std::thread::sleep(held_cell::A_LONG_HOLD);
        });

        assert!(
            held_cell::within(held_cell::MUST_HAPPEN, || flusher.is_finished()),
            "the document flusher told to stop never ended once the cell was let go"
        );
        assert_eq!(
            fx.workspace.read_text("a.md").unwrap(),
            "unflushed",
            "the flusher told to stop left an edit unflushed beside a hold that ended busy"
        );
        assert!(
            fx.registry.get("a.md").is_none(),
            "the flusher told to stop left a session open"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_flusher_told_to_stop_flushes_once_a_held_cell_is_let_go() {
        let fx = fixture(&[("a.md", "hello")]);
        let (ha, _frames) = attach(&fx, "a.md", "w1", None).await;
        ha.session().apply_replace("writer", "unflushed").unwrap();
        let (stop, stopped) = watch::channel(false);
        let cell = held_cell::cell_of(&fx.workspace);
        let flusher = spawn_flusher(
            fx.registry.clone(),
            cell.clone(),
            Arc::new(SelfWrites::new()),
            stopped,
            None,
        );

        held_cell::while_held(&cell, || {
            stop.send(true).expect("the flusher listens");
            // Let go before the flusher says that the cell is still held.
            std::thread::sleep(Duration::from_millis(300));
        });

        assert!(
            held_cell::within(held_cell::MUST_HAPPEN, || flusher.is_finished()),
            "the document flusher told to stop never ended"
        );
        assert_eq!(
            fx.workspace.read_text("a.md").unwrap(),
            "unflushed",
            "the flusher told to stop ended beside a cell that was let go and left an \
             edit unflushed"
        );
    }

    /// Nothing in a flusher told to stop bounds its looking: the abort of
    /// the tenant's task owner is what ends it, and the abort flushes
    /// nothing. The clock is paused, so the hold lasts as long as the
    /// flusher's own looks take to cross it.
    #[tokio::test(start_paused = true)]
    async fn a_stopped_flusher_looks_while_the_cell_is_held_and_ends_at_its_abort() {
        let fx = fixture(&[("a.md", "hello")]);
        let (ha, _frames) = attach(&fx, "a.md", "w1", None).await;
        ha.session().apply_replace("writer", "unflushed").unwrap();
        let (stop, stopped) = watch::channel(false);
        let cell = held_cell::cell_of(&fx.workspace);
        // Held before the flusher starts, so no tick of it flushes the edit.
        let hold = held_cell::hold(&cell);
        let flusher = spawn_flusher(
            fx.registry.clone(),
            cell.clone(),
            Arc::new(SelfWrites::new()),
            stopped,
            None,
        );

        stop.send(true).expect("the flusher listens");
        tokio::time::sleep(held_cell::A_HOLD_PAST_ANY_GRACE).await;
        assert!(
            !flusher.is_finished(),
            "the document flusher told to stop ended by itself beside a cell still held"
        );

        flusher.abort();
        let ended = flusher.await;
        assert!(
            ended.is_err_and(|error| error.is_cancelled()),
            "the document flusher did not end as an aborted task"
        );
        assert!(
            matches!(read_cell(&cell), CellRead::Held),
            "the cell was let go before the flusher ended"
        );
        assert!(
            fx.registry.get("a.md").is_some(),
            "the flusher's session is gone, though nothing has flushed it"
        );
        assert_eq!(
            fx.workspace.read_text("a.md").unwrap(),
            "hello",
            "an aborted flusher flushed its session"
        );
        drop(hold);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_look_of_a_stopped_flusher_says_once_that_the_cell_is_still_held() {
        let fx = fixture(&[]);
        let cell = held_cell::cell_of(&fx.workspace);
        let warn_after = Duration::from_millis(200);
        let said = Arc::new(Mutex::new(Vec::new()));

        let looking = held_cell::while_held(&cell, || {
            let started = Instant::now();
            let looking = tokio::spawn({
                let cell = cell.clone();
                let said = said.clone();
                async move {
                    read_cell_once_let_go(&cell, warn_after, || {
                        said.lock().unwrap().push(started.elapsed());
                    })
                    .await
                }
            });
            assert!(
                held_cell::within(held_cell::MUST_HAPPEN, || !said.lock().unwrap().is_empty()),
                "the look never said that the cell was still held"
            );
            // Four more looks, none of which may say it again.
            std::thread::sleep(CELL_RETRY * 4);
            looking
        });

        let workspace = looking
            .await
            .expect("the look ends once the cell is let go");
        assert!(
            workspace.is_some_and(|workspace| Arc::ptr_eq(&workspace, &fx.workspace)),
            "the look ended without the workspace of the cell that was let go"
        );
        let said = said.lock().unwrap();
        assert_eq!(
            said.len(),
            1,
            "the look said more than once that the cell was still held: {said:?}"
        );
        assert!(
            said[0] >= warn_after,
            "the look said after {:?} that the cell was still held, before {warn_after:?}",
            said[0]
        );
    }

    // ---- after a restart --------------------------------------------------
    //
    // A restart is a fresh registry over the same workspace with nothing of
    // the old one flushed or closed, which is what a process that ends
    // without its shutdown leaves, and that loads the records the workspace
    // holds, as the open of the workspace does before it serves a request.

    /// Attach to `path` through a registry built after a restart, and the
    /// first frame of the answer.
    async fn attach_after_restart(
        fx: &Fixture,
        path: &str,
        resume: Option<Resume<'_>>,
    ) -> (DocAttachHandle, Value) {
        let restarted = Arc::new(DocRegistry::new());
        load_on_blocking(&restarted, &fx.workspace).await;
        let mut handle = restarted
            .attach(&fx.workspace, path, "w-after", resume)
            .await
            .expect("attach after the restart");
        let mut frames = handle.take_frames();
        let answer = drain(&mut frames)
            .into_iter()
            .next()
            .expect("an answer to the attach");
        (handle, answer)
    }

    /// The push path answers `push-ok` at once; the recovery record follows
    /// on the next flusher tick, and the disk write after the debounce. A
    /// process that ends in between leaves a record behind the version the
    /// page was told is confirmed, and the next object is built from it.
    #[tokio::test]
    #[ignore = "known defect: a push is acknowledged before its recovery record is written, \
                so a crash between the two loses the acknowledged edit"]
    async fn known_defect_a_push_acknowledged_before_its_recovery_record_is_lost_by_a_crash() {
        let fx = fixture(&[("a.md", "hello")]);
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        // X is acknowledged and reaches the record on a flusher tick.
        handle
            .push(0, None, vec![update("c1", json!([5, [0, "X"]]))])
            .unwrap();
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        // Y is acknowledged, and the process ends before the next tick.
        handle
            .push(1, None, vec![update("c1", json!([6, [0, "Y"]]))])
            .unwrap();
        let acked: Vec<Value> = drain(&mut frames)
            .into_iter()
            .filter(|frame| frame["type"] == "push-ok")
            .collect();
        assert_eq!(acked.last().map(|f| f["version"].clone()), Some(json!(2)));
        let confirmed = handle.session().epoch().to_string();
        drop(handle);

        let (_after, answer) = attach_after_restart(
            &fx,
            "a.md",
            Some(Resume {
                version: 2,
                epoch: Some(&confirmed),
            }),
        )
        .await;
        assert_eq!(
            answer["doc"].as_str(),
            Some("helloXY"),
            "the page holds helloXY at version 2 as confirmed; the object built \
             after the crash answers {answer}"
        );
    }

    /// A record holds the authority and the baseline, two copies of the
    /// text, and its budget is twelve times the write budget (two copies at
    /// JSON's worst escaping), so a document past half the 2 MiB limit keeps
    /// its record and its edit survives a crash before the disk write.
    #[tokio::test]
    async fn a_document_over_half_the_write_limit_keeps_its_recovery_record() {
        let text = "a".repeat(1_100_000);
        let fx = fixture(&[("big.md", text.as_str())]);
        let (handle, mut frames) = attach(&fx, "big.md", "w1", None).await;
        drain(&mut frames);
        handle
            .push(0, None, vec![update("c1", json!([1_100_000, [0, "Y"]]))])
            .unwrap();
        // The tick writes the record, as it does for a small document.
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        let record: Value =
            serde_json::from_slice(&std::fs::read(sidecar_record(&fx, "big.md")).unwrap()).unwrap();
        drop(handle);

        let (_after, answer) = attach_after_restart(&fx, "big.md", None).await;
        let doc = answer["doc"].as_str().unwrap_or("");
        assert_eq!(
            (
                record.get("skipped").is_some(),
                doc.len(),
                doc.ends_with('Y')
            ),
            (false, 1_100_001, true),
            "the record kept {:?}; after the crash the document is {} bytes at version {}",
            record
                .as_object()
                .map(|o| o.keys().cloned().collect::<Vec<_>>()),
            doc.len(),
            answer["version"]
        );
    }

    /// Every failed disk write is fanned, the first included: an attached
    /// page waiting on its save hears of it at once.
    #[tokio::test]
    async fn the_first_failed_disk_write_tells_every_attached_page() {
        let fx = fixture(&[("a.md", "x")]);
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        handle
            .push(0, None, vec![update("c1", json!([1, [0, "y"]]))])
            .unwrap();
        drain(&mut frames);

        handle.session().test_fail_after_preflight();
        let first = flush_session(handle.session(), &fx.workspace, &fx.self_writes).await;
        let after_first = drain(&mut frames);
        // The target is a directory now, so the next attempt fails too.
        let second = flush_session(handle.session(), &fx.workspace, &fx.self_writes).await;
        let after_second = drain(&mut frames);

        let errors = |frames: &[Value]| {
            frames
                .iter()
                .filter(|frame| frame["type"] == "flush" && frame["error"].is_string())
                .count()
        };
        assert_eq!(
            (first, errors(&after_first), second, errors(&after_second)),
            (false, 1, false, 1),
            "after the first failure: {after_first:?}; after the second: {after_second:?}"
        );
    }

    /// A storage reset or a shutdown flushes each session once, then closes
    /// it. When that write fails the page hears the failure before `closed`,
    /// so it knows the file lacks the text the session confirmed.
    #[tokio::test]
    async fn a_close_whose_only_flush_fails_tells_the_page_before_closed() {
        let fx = fixture(&[("a.md", "x")]);
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        handle
            .push(0, None, vec![update("c1", json!([1, [0, "y"]]))])
            .unwrap();
        drain(&mut frames);

        handle.session().test_fail_after_preflight();
        fx.registry
            .close_all("reset", Some(&fx.workspace), &fx.self_writes)
            .await;
        let seen = drain(&mut frames);
        let kinds: Vec<&str> = seen
            .iter()
            .map(|frame| {
                if frame["error"].is_string() {
                    "flush-error"
                } else {
                    frame["type"].as_str().unwrap_or("?")
                }
            })
            .collect();
        assert_eq!(kinds, vec!["flush-error", "closed"], "{seen:?}");
    }

    /// A live session folds a disk edit that does not overlap its own in a
    /// three-way merge
    /// (`nonoverlapping_external_edit_merges_flushes_and_broadcasts_once`).
    /// The object rebuilt from the recovery record after a restart merges
    /// the same two edits the same way.
    #[tokio::test]
    async fn a_recovered_record_merges_a_disk_edit_a_live_session_merges() {
        let fx = fixture(&[("a.md", "alpha\nbeta\ngamma\n")]);
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        handle
            .push(0, None, vec![update("c1", json!([5, [0, " local"], 12]))])
            .unwrap();
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        drop(handle);
        // While the server is down another program edits another line.
        fx.external_write("a.md", "alpha\nbeta\ngamma disk\n");

        let (_after, answer) = attach_after_restart(&fx, "a.md", None).await;
        assert_eq!(
            (answer["doc"].as_str(), answer["conflicted"].as_bool()),
            (Some("alpha local\nbeta\ngamma disk\n"), Some(false)),
            "{answer}"
        );
    }

    // ---- the record lock, the open-time load, flush reports ---------------

    fn record_state(fx: &Fixture, path: &str) -> Option<String> {
        let raw = std::fs::read(sidecar_record(fx, path)).ok()?;
        let record: Value = serde_json::from_slice(&raw).unwrap();
        Some(
            record["lifecycle"]["state"]
                .as_str()
                .unwrap_or("?")
                .to_string(),
        )
    }

    /// Leave `text` as the dirty record of `path` the way a process that
    /// ended before its flush leaves it: confirmed, recorded, not written.
    async fn leave_dirty_record(fx: &Fixture, path: &str, changes: Value) {
        let (handle, mut frames) = attach(fx, path, "w-before", None).await;
        drain(&mut frames);
        handle.push(0, None, vec![update("c1", changes)]).unwrap();
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert_eq!(record_state(fx, path).as_deref(), Some("dirty"));
        // The process ends: no flusher of this registry runs again.
        drop(handle);
    }

    #[tokio::test]
    async fn a_flush_that_cleans_the_session_removes_its_record() {
        let fx = fixture(&[("a.md", "hello")]);
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        handle
            .push(0, None, vec![update("c1", json!([5, [0, "Y"]]))])
            .unwrap();
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert_eq!(record_state(&fx, "a.md").as_deref(), Some("dirty"));
        assert!(flush_session(handle.session(), &fx.workspace, &fx.self_writes).await);
        assert_eq!(fx.workspace.read_text("a.md").unwrap(), "helloY");
        assert!(
            !sidecar_record(&fx, "a.md").exists(),
            "a clean session keeps no record"
        );
    }

    /// The record lock covers the capture that decides a removal through
    /// its IO. A flush decides "clean, remove" and is held there; a push
    /// makes the session dirty and the flusher tick writes its record. The
    /// removal must not delete that newer record.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_record_removal_never_deletes_the_record_of_a_newer_state() {
        let fx = fixture(&[("a.md", "hello")]);
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        handle
            .push(0, None, vec![update("c1", json!([5, [0, "X"]]))])
            .unwrap();
        let session = Arc::clone(handle.session());
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        session.test_hold_next_record(RecordGate {
            entered: entered_tx,
            release: release_rx,
        });
        let flush = {
            let session = Arc::clone(&session);
            let workspace = Arc::clone(&fx.workspace);
            tokio::spawn(
                async move { flush_session(&session, &workspace, &SelfWrites::new()).await },
            )
        };
        // The flush wrote X and decided to remove the record of its clean
        // state; it waits at the gate.
        entered_rx.await.unwrap();
        handle
            .push(1, None, vec![update("c1", json!([6, [0, "Y"]]))])
            .unwrap();
        let tick = {
            let session = Arc::clone(&session);
            let workspace = Arc::clone(&fx.workspace);
            tokio::spawn(async move { session.persist_pending_recovery(&workspace).await })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        release_tx.send(()).unwrap();
        assert!(flush.await.unwrap());
        tick.await.unwrap();
        let record: Value =
            serde_json::from_slice(&std::fs::read(sidecar_record(&fx, "a.md")).unwrap()).unwrap();
        assert_eq!(record["authority"], "helloXY");
        assert_eq!(record["lifecycle"]["state"], "dirty");
    }

    #[tokio::test]
    async fn the_open_loads_a_dirty_record_as_a_detached_session() {
        let fx = fixture(&[("a.md", "hello")]);
        leave_dirty_record(&fx, "a.md", json!([5, [0, "Y"]])).await;

        let restarted = Arc::new(DocRegistry::new());
        load_on_blocking(&restarted, &fx.workspace).await;
        let session = restarted.get("a.md").expect("a loaded session");
        assert_eq!(session.http_read_view().content, "helloY");
        assert!(session.holds_unwritten_text());
        assert!(session.detached_at.load(Ordering::Relaxed) > 0);
        assert!(restarted.recovery_notices().is_empty());
        // The flusher treats it as any detached session: it writes the text
        // and the record goes.
        backdate_dirty(&session);
        restarted.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert_eq!(fx.workspace.read_text("a.md").unwrap(), "helloY");
        assert!(!sidecar_record(&fx, "a.md").exists());
    }

    #[tokio::test]
    async fn the_open_sweeps_clean_removed_and_skipped_records() {
        let fx = fixture(&[("clean.md", "c"), ("removed.md", "r")]);
        let store = fx.workspace.editor_sessions().unwrap();
        let write = |path: &str, json: Value| {
            store
                .write_atomic_stream(
                    &format!("v1/documents/{path}.json"),
                    chan_workspace::AtomicWriteKind::Bytes,
                    |sink| sink.write_chunk(json.to_string().as_bytes()),
                )
                .unwrap();
        };
        let record = |path: &str, state: Value| {
            json!({
                "format": 1, "kind": "document", "path": path,
                "authority": "c", "authority_version": 0, "write_budget": 1024,
                "flushed_mtime_ns": null,
                "baseline": {"content": "c", "content_hash": content_hash("c"),
                              "mtime_ns": null, "authority_version": 0},
                "lifecycle": state,
            })
        };
        write("clean.md", record("clean.md", json!({"state": "clean"})));
        write(
            "removed.md",
            record("removed.md", json!({"state": "removed"})),
        );
        write(
            "skipped.md",
            json!({"format": 1, "kind": "document", "path": "skipped.md", "skipped": true}),
        );
        write("corrupt.md", json!({"not": "a record"}));

        let registry = Arc::new(DocRegistry::new());
        load_on_blocking(&registry, &fx.workspace).await;
        assert!(registry.sessions_snapshot().is_empty());
        assert_eq!(
            recovery::list(&fx.workspace, RecoveryKind::Document).unwrap(),
            Vec::<String>::new(),
            "settled records are swept; one the reader cannot use is set aside"
        );
        let aside = fx
            .workspace
            .paths()
            .editor_sessions
            .join("unusable/documents/corrupt.md.json");
        assert_eq!(
            std::fs::read(&aside).unwrap(),
            json!({"not": "a record"}).to_string().as_bytes()
        );
        let notices = registry.recovery_notices();
        let [RecoveryNotice::Unusable { path, record, .. }] = notices.as_slice() else {
            panic!("one notice of the record set aside: {notices:?}");
        };
        assert_eq!(
            (path.as_str(), std::path::Path::new(record)),
            ("corrupt.md", aside.as_path())
        );
        // A later open tells of it again, and a look at the disk no more once
        // it is removed.
        let restarted = Arc::new(DocRegistry::new());
        load_on_blocking(&restarted, &fx.workspace).await;
        assert_eq!(restarted.recovery_notices_on_disk(&fx.workspace), notices);
        std::fs::remove_file(&aside).unwrap();
        assert_eq!(
            restarted.recovery_notices_on_disk(&fx.workspace),
            Vec::new()
        );
        assert_eq!(restarted.recovery_notices(), Vec::new());
    }

    /// A session an attach builds from the file beside a record the reader
    /// cannot use never removes or writes over that record: the attach sets
    /// it aside first and tells of it.
    #[tokio::test]
    async fn an_attach_sets_aside_a_record_it_cannot_use() {
        let fx = fixture(&[("a.md", "hello")]);
        fx.workspace
            .editor_sessions()
            .unwrap()
            .write_atomic_stream(
                "v1/documents/a.md.json",
                chan_workspace::AtomicWriteKind::Bytes,
                |sink| sink.write_chunk(b"{not json"),
            )
            .unwrap();
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        handle
            .push(0, None, vec![update("c1", json!([5, [0, "Y"]]))])
            .unwrap();
        backdate_dirty(handle.session());
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert_eq!(fx.workspace.read_text("a.md").unwrap(), "helloY");
        let aside = fx
            .workspace
            .paths()
            .editor_sessions
            .join("unusable/documents/a.md.json");
        assert_eq!(std::fs::read(&aside).unwrap(), b"{not json");
        assert!(matches!(
            fx.registry.recovery_notices().as_slice(),
            [RecoveryNotice::Unusable { path, .. }] if path == "a.md"
        ));
    }

    #[tokio::test]
    async fn the_open_keeps_a_record_whose_file_is_gone_as_a_draft_and_frees_the_path() {
        let fx = fixture(&[("notes/a.md", "hello"), ("notes-a.md", "taken")]);
        leave_dirty_record(&fx, "notes/a.md", json!([5, [0, "Y"]])).await;
        std::fs::remove_file(fx.root.path().join("notes/a.md")).unwrap();
        // A draft already holds the name the path gives.
        fx.workspace
            .create_draft("recovered-notes-a.md", "a.md", "other")
            .unwrap();

        let restarted = Arc::new(DocRegistry::new());
        load_on_blocking(&restarted, &fx.workspace).await;
        let notices = restarted.recovery_notices();
        let [RecoveryNotice::Draft { path, draft, .. }] = notices.as_slice() else {
            panic!("one draft notice: {notices:?}");
        };
        assert_eq!(path, "notes/a.md");
        assert_eq!(draft, "recovered-notes-a.md-2");
        let primary = fx.workspace.drafts_dir().join(draft).join("draft.md");
        assert_eq!(std::fs::read_to_string(primary).unwrap(), "helloY");
        assert!(restarted.get("notes/a.md").is_none());
        assert!(!sidecar_record(&fx, "notes/a.md").exists());

        // A new file at the path starts clean.
        fx.workspace.write_text("notes/a.md", "fresh").unwrap();
        let mut handle = restarted
            .attach(&fx.workspace, "notes/a.md", "w1", None)
            .await
            .unwrap();
        let snapshot = drain(&mut handle.take_frames()).remove(0);
        assert_eq!(
            (snapshot["doc"].as_str(), snapshot["conflicted"].as_bool()),
            (Some("fresh"), Some(false))
        );
    }

    #[tokio::test]
    async fn the_open_tells_of_a_recovery_that_became_a_conflict() {
        let fx = fixture(&[("a.md", "one\n")]);
        leave_dirty_record(&fx, "a.md", json!([3, [0, " local"], 1])).await;
        fx.external_write("a.md", "one disk\n");

        let restarted = Arc::new(DocRegistry::new());
        load_on_blocking(&restarted, &fx.workspace).await;
        assert_eq!(
            restarted.recovery_notices(),
            vec![RecoveryNotice::Conflict {
                path: "a.md".into()
            }]
        );
        let session = restarted.get("a.md").unwrap();
        assert!(session.http_write_view().conflict_mtime_ns.is_some());
        // Loading again adds nothing new.
        load_on_blocking(&restarted, &fx.workspace).await;
        assert_eq!(restarted.recovery_notices().len(), 1);
    }

    #[tokio::test]
    async fn the_open_skips_a_path_that_already_has_a_session() {
        let fx = fixture(&[("a.md", "hello")]);
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        handle
            .push(0, None, vec![update("c1", json!([5, [0, "Y"]]))])
            .unwrap();
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        let live = Arc::clone(handle.session());

        load_on_blocking(&fx.registry, &fx.workspace).await;
        assert!(Arc::ptr_eq(&live, &fx.registry.get("a.md").unwrap()));
    }

    /// The open-time load holds each path's lock, as an attach does, so a
    /// path is never built twice or loaded under a write's last check.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_open_loads_a_record_under_its_paths_lock() {
        let fx = fixture(&[("a.md", "hello")]);
        leave_dirty_record(&fx, "a.md", json!([5, [0, "Y"]])).await;
        let restarted = Arc::new(DocRegistry::new());
        let held = restarted.path_locks().lock("a.md").await;
        let loader = {
            let restarted = Arc::clone(&restarted);
            let workspace = Arc::clone(&fx.workspace);
            tokio::spawn(async move { restarted.load_recoveries(&workspace).await })
        };
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(
            restarted.get("a.md").is_none(),
            "nothing is loaded while the path's lock is held"
        );
        drop(held);
        loader.await.unwrap();
        assert!(restarted.get("a.md").is_some());
    }

    #[tokio::test]
    async fn a_recovered_record_whose_file_was_emptied_conflicts() {
        let fx = fixture(&[("a.md", "hello")]);
        leave_dirty_record(&fx, "a.md", json!([5, [0, "Y"]])).await;
        fx.external_write("a.md", "");
        let (_after, answer) = attach_after_restart(&fx, "a.md", None).await;
        assert_eq!(
            (answer["doc"].as_str(), answer["conflicted"].as_bool()),
            (Some("helloY"), Some(true)),
            "{answer}"
        );
    }

    #[tokio::test]
    async fn a_recovered_record_whose_empty_file_is_its_baseline_stays_dirty() {
        let fx = fixture(&[("a.md", "")]);
        leave_dirty_record(&fx, "a.md", json!([[0, "Y"]])).await;
        let (after, answer) = attach_after_restart(&fx, "a.md", None).await;
        assert_eq!(
            (answer["doc"].as_str(), answer["conflicted"].as_bool()),
            (Some("Y"), Some(false)),
            "{answer}"
        );
        assert!(after.session().holds_unwritten_text());
    }

    /// The merge at load takes the disk it read as its baseline, so the
    /// flush that follows is checked against those bytes and writes the
    /// merged text, never the record's text over the outside edit.
    #[tokio::test]
    async fn a_recovered_merge_is_flushed_over_the_disk_it_merged() {
        let fx = fixture(&[("a.md", "alpha\nbeta\ngamma\n")]);
        leave_dirty_record(&fx, "a.md", json!([5, [0, " local"], 12])).await;
        fx.external_write("a.md", "alpha\nbeta\ngamma disk\n");
        let restarted = Arc::new(DocRegistry::new());
        load_on_blocking(&restarted, &fx.workspace).await;
        let session = restarted.get("a.md").unwrap();
        assert!(flush_session(&session, &fx.workspace, &fx.self_writes).await);
        assert_eq!(
            fx.workspace.read_text("a.md").unwrap(),
            "alpha local\nbeta\ngamma disk\n"
        );
    }

    /// After a merge at load, an outside edit that keeps the file's time is
    /// caught by the flush's check of the bytes the merge read, which is the
    /// session's baseline: the flush does not write over it.
    #[tokio::test]
    async fn a_recovered_merge_does_not_overwrite_an_edit_that_kept_the_file_time() {
        let fx = fixture(&[("a.md", "alpha\nbeta\ngamma\n")]);
        leave_dirty_record(&fx, "a.md", json!([5, [0, " local"], 12])).await;
        fx.external_write("a.md", "alpha\nbeta\ngamma disk\n");
        let restarted = Arc::new(DocRegistry::new());
        load_on_blocking(&restarted, &fx.workspace).await;
        let session = restarted.get("a.md").unwrap();
        let kept = fx.workspace.stat("a.md").unwrap().mtime_ns.unwrap();
        fx.external_write_keeping_mtime("a.md", "alpha\nbeta\ngamma DISK\n", kept);
        let flushed = flush_session(&session, &fx.workspace, &fx.self_writes).await;
        assert_eq!(
            (flushed, fx.workspace.read_text("a.md").unwrap().as_str()),
            (false, "alpha\nbeta\ngamma DISK\n")
        );
    }

    /// A dirty record whose text went back to its baseline (an edit typed
    /// and taken back) over a file emptied while the server was down: the
    /// merge would adopt the empty file, and an empty read that is not the
    /// baseline is never merged, so the text is kept in conflict.
    #[tokio::test]
    async fn a_recovered_record_back_at_its_baseline_keeps_its_text_over_an_emptied_file() {
        let fx = fixture(&[("a.md", "hello")]);
        let (handle, mut frames) = attach(&fx, "a.md", "w-before", None).await;
        drain(&mut frames);
        handle
            .push(0, None, vec![update("c1", json!([5, [0, "Y"]]))])
            .unwrap();
        handle
            .push(1, None, vec![update("c1", json!([5, [1]]))])
            .unwrap();
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert_eq!(record_state(&fx, "a.md").as_deref(), Some("dirty"));
        drop(handle);
        fx.external_write("a.md", "");
        let (_after, answer) = attach_after_restart(&fx, "a.md", None).await;
        assert_eq!(
            (answer["doc"].as_str(), answer["conflicted"].as_bool()),
            (Some("hello"), Some(true)),
            "{answer}"
        );
    }

    #[tokio::test]
    async fn an_attach_hears_the_last_flush_error_while_failures_persist() {
        let fx = fixture(&[("a.md", "x")]);
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        handle
            .push(0, None, vec![update("c1", json!([1, [0, "y"]]))])
            .unwrap();
        drain(&mut frames);
        handle.session().test_fail_after_preflight();
        assert!(!flush_session(handle.session(), &fx.workspace, &fx.self_writes).await);

        let (_second, mut second_frames) = attach(&fx, "a.md", "w2", None).await;
        let fresh = drain(&mut second_frames);
        assert_eq!(types(&fresh), vec!["snapshot", "flush"], "{fresh:?}");
        assert!(fresh[1]["error"].is_string());
        let (_third, mut third_frames) = attach(&fx, "a.md", "w3", Some(1)).await;
        let resumed = drain(&mut third_frames);
        assert!(
            resumed
                .last()
                .is_some_and(|frame| frame["type"] == "flush" && frame["error"].is_string()),
            "{resumed:?}"
        );
    }

    #[tokio::test]
    async fn a_conflicted_sessions_flush_reports_that_it_wrote_nothing() {
        let fx = fixture(&[("a.md", "base")]);
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        fx.external_write("a.md", "disk");
        let stat = fx.workspace.stat("a.md").unwrap();
        handle.session().test_force_conflict("disk".into(), &stat);
        drain(&mut frames);
        handle.session().lock_state().flush_now = true;
        assert!(!flush_session(handle.session(), &fx.workspace, &fx.self_writes).await);
        let seen = drain(&mut frames);
        assert!(
            seen.iter()
                .any(|frame| frame["type"] == "flush" && frame["error"].is_string()),
            "{seen:?}"
        );
    }

    /// A shutdown that finds the workspace cell gone flushes nothing and
    /// writes no record: a session whose last edit reached neither its file
    /// nor its record says so and is kept, not closed, so its text is not
    /// let go; a clean session closes.
    #[tokio::test]
    async fn a_close_with_no_workspace_keeps_text_that_reached_no_record() {
        let fx = fixture(&[("a.md", "x"), ("b.md", "clean")]);
        let (dirty, mut dirty_frames) = attach(&fx, "a.md", "w1", None).await;
        let (_clean, mut clean_frames) = attach(&fx, "b.md", "w1", None).await;
        drain(&mut dirty_frames);
        drain(&mut clean_frames);
        dirty
            .push(0, None, vec![update("c1", json!([1, [0, "y"]]))])
            .unwrap();
        drain(&mut dirty_frames);
        let _closed = fx
            .registry
            .close_all("shutdown", None, &fx.self_writes)
            .await;
        let seen = drain(&mut dirty_frames);
        assert_eq!(types(&seen), vec!["flush"], "{seen:?}");
        assert!(seen[0]["error"].is_string());
        assert_eq!(
            fx.registry
                .get("a.md")
                .map(|session| session.http_read_view().content),
            Some("xy".to_string()),
            "the close let go of text no record holds"
        );
        assert_eq!(types(&drain(&mut clean_frames)), vec!["closed"]);
    }

    #[tokio::test]
    async fn flush_all_names_the_paths_whose_text_is_not_written() {
        let fx = fixture(&[("a.md", "x"), ("b.md", "base")]);
        let (dirty, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        dirty
            .push(0, None, vec![update("c1", json!([1, [0, "y"]]))])
            .unwrap();
        let (conflicted, _conflict_frames) = attach(&fx, "b.md", "w1", None).await;
        fx.external_write("b.md", "disk");
        let stat = fx.workspace.stat("b.md").unwrap();
        conflicted
            .session()
            .test_force_conflict("disk".into(), &stat);
        assert_eq!(
            fx.registry.flush_all(&fx.workspace, &fx.self_writes).await,
            vec!["b.md".to_string()],
            "the dirty one is written; the conflict is not"
        );
        assert_eq!(fx.workspace.read_text("a.md").unwrap(), "xy");
        assert_eq!(fx.registry.sessions_snapshot().len(), 2, "nothing closed");
    }

    #[tokio::test]
    async fn an_attach_to_a_removed_session_hears_removed_after_its_catch_up() {
        let fx = fixture(&[("a.md", "hello")]);
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        let epoch = handle.session().epoch().to_string();
        drain(&mut frames);
        // A session turns removed once its file is gone.
        std::fs::remove_file(fx.root.path().join("a.md")).unwrap();
        handle.session().mark_removed();
        drain(&mut frames);

        let (_fresh, mut fresh_frames) = attach(&fx, "a.md", "w2", None).await;
        assert_eq!(
            types(&drain(&mut fresh_frames)),
            vec!["snapshot", "removed"]
        );
        let (_resumed, mut resumed_frames) =
            attach_naming(&fx, "a.md", "w3", Some(0), Some(&epoch)).await;
        let resumed = drain(&mut resumed_frames);
        assert_eq!(
            resumed.last().map(|frame| frame["type"].clone()),
            Some(json!("removed")),
            "{resumed:?}"
        );
    }

    /// A session that turns removed holds no text the file lacks, so no
    /// write of it can be failing: an attach hears `removed`, never a flush
    /// error left from before. The clean state beside a kept error is set
    /// here directly.
    #[tokio::test]
    async fn a_removed_session_keeps_no_flush_error() {
        let fx = fixture(&[("a.md", "hello")]);
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        {
            let mut st = handle.session().lock_state();
            st.flush_failures = 1;
            st.last_flush_error = Some("disk full".into());
        }
        std::fs::remove_file(fx.root.path().join("a.md")).unwrap();
        handle.session().mark_removed();
        let (_late, mut late_frames) = attach(&fx, "a.md", "w2", None).await;
        assert_eq!(types(&drain(&mut late_frames)), vec!["snapshot", "removed"]);
    }

    /// A first attach refuses a document whose recovery record could not be
    /// written: two copies of five MiB of control characters, which JSON
    /// writes six bytes each, pass the reader's 50 MiB limit.
    #[tokio::test]
    async fn an_attach_refuses_a_document_whose_record_cannot_fit() {
        let text = "\u{1}".repeat(5 * 1024 * 1024);
        let fx = fixture(&[]);
        // A legacy file past the editor's write limit, written around it.
        std::fs::write(fx.root.path().join("big.md"), &text).unwrap();
        let refused = fx
            .registry
            .attach(&fx.workspace, "big.md", "w1", None)
            .await;
        assert!(matches!(refused, Err(AttachError::RecordTooLarge)));
        assert!(fx.registry.get("big.md").is_none());
    }

    // ---- what the open-time load keeps ------------------------------------

    /// Run the open-time load as the open runs it.
    async fn load_on_blocking(registry: &Arc<DocRegistry>, workspace: &Arc<Workspace>) {
        registry.load_recoveries(workspace).await;
    }

    fn draft_names(fx: &Fixture) -> Vec<String> {
        fx.workspace
            .list_drafts()
            .unwrap()
            .into_iter()
            .map(|draft| draft.name)
            .collect()
    }

    /// Text a forget's own close cannot write is kept: the close records it,
    /// and the removal, which looks at the record store after the close,
    /// refuses over that record and wipes nothing.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_forget_whose_close_cannot_write_the_text_keeps_it() {
        use std::os::unix::fs::PermissionsExt;
        let fx = fixture(&[("a.md", "hello")]);
        let lib = chan_workspace::Library::open_at(fx._cfg.path().join("config.toml")).unwrap();
        let root = fx.root.path().to_path_buf();
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        handle
            .push(0, None, vec![update("c1", json!([5, [0, "Y"]]))])
            .unwrap();
        let record = sidecar_record(&fx, "a.md");
        assert!(!record.exists(), "fixture: no flusher pass wrote a record");
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o555)).unwrap();
        let privileged = std::fs::write(root.join("probe"), b"").is_ok();
        let unwritten = fx
            .registry
            .close_all("shutdown", Some(&fx.workspace), &fx.self_writes)
            .await;
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        if privileged {
            eprintln!("SKIPPED: this process writes into a 0o555 directory");
            return;
        }
        assert_eq!(unwritten.unwritten, vec!["a.md".to_string()]);
        assert!(unwritten.kept.is_empty());
        assert!(
            record.is_file(),
            "the close recorded the text it could not write"
        );
        drop(handle);
        let Fixture {
            workspace,
            registry,
            ..
        } = fx;
        drop(registry);
        drop(workspace);
        let refused = lib.unregister_workspace(
            &root,
            chan_workspace::UnsavedText::Refuse,
            &crate::settle_recovery_records,
        );
        assert!(
            matches!(
                &refused,
                Err(ChanError::UnsavedRecoveryText { records, .. })
                    if records == &["v1/documents/a.md.json".to_string()]
            ),
            "the forget after the close answered {refused:?}"
        );
        assert!(record.is_file(), "the refused forget wiped the record");
        assert_eq!(lib.list_workspaces().len(), 1);
    }

    /// A close writes every session's record before it writes any file, so a
    /// write to the workspace that stalls cannot keep the text from its
    /// record: the record write, held here at its gate, comes while the
    /// file still holds what it held.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_close_records_the_text_before_it_writes_the_file() {
        let fx = Arc::new(fixture(&[("a.md", "hello")]));
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        handle
            .push(0, None, vec![update("c1", json!([5, [0, "Y"]]))])
            .unwrap();
        let (entered, at_record) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        handle.session().test_hold_next_record(RecordGate {
            entered,
            release: released,
        });
        let closing = {
            let fx = Arc::clone(&fx);
            tokio::spawn(async move {
                let _closed = fx
                    .registry
                    .close_all("shutdown", Some(&fx.workspace), &fx.self_writes)
                    .await;
            })
        };
        at_record.await.unwrap();
        let on_disk = std::fs::read_to_string(fx.root.path().join("a.md")).unwrap();
        release.send(()).unwrap();
        closing.await.unwrap();
        assert_eq!(
            on_disk, "hello",
            "the close wrote the file before it recorded the text"
        );
        assert_eq!(
            std::fs::read_to_string(fx.root.path().join("a.md")).unwrap(),
            "helloY"
        );
    }

    /// An edit pushed while a close writes or removes the session's record
    /// (held here at its gate) is not let go by the close: the close writes
    /// it to the file, records it, or keeps the session open.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_edit_pushed_during_a_close_is_written_recorded_or_kept() {
        let fx = Arc::new(fixture(&[("a.md", "hello")]));
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        handle
            .push(0, None, vec![update("c1", json!([5, [0, "X"]]))])
            .unwrap();
        handle.session().persist_recovery(&fx.workspace).await;
        let (entered, at_record) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        handle.session().test_hold_next_record(RecordGate {
            entered,
            release: released,
        });
        let closing = {
            let fx = Arc::clone(&fx);
            tokio::spawn(async move {
                let _closed = fx
                    .registry
                    .close_all("shutdown", Some(&fx.workspace), &fx.self_writes)
                    .await;
            })
        };
        at_record.await.unwrap();
        let pushed = handle.push(1, None, vec![update("c1", json!([6, [0, "Y"]]))]);
        release.send(()).unwrap();
        closing.await.unwrap();
        let on_disk = std::fs::read_to_string(fx.root.path().join("a.md")).unwrap();
        let recorded = std::fs::read(sidecar_record(&fx, "a.md"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .and_then(|record| record["authority"].as_str().map(str::to_string));
        let kept = fx
            .registry
            .get("a.md")
            .map(|session| session.http_read_view().content);
        assert!(
            pushed.is_err()
                || on_disk == "helloXY"
                || recorded.as_deref() == Some("helloXY")
                || kept.as_deref() == Some("helloXY"),
            "the edit was taken ({pushed:?}) and let go: the file holds {on_disk:?}, \
             the record {recorded:?}, the registry {kept:?}"
        );
    }

    /// A close keeps open a session whose text reached neither its file nor
    /// its record (a read-only folder and a read-only record directory): the
    /// session stays in its registry with its text and its attachment, hears
    /// that the text is not written and no `closed`, and takes the next edit.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_close_keeps_a_session_whose_text_reached_neither_its_file_nor_its_record() {
        use std::os::unix::fs::PermissionsExt;
        let fx = fixture(&[("a.md", "hello")]);
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        handle
            .push(0, None, vec![update("c1", json!([5, [0, "Y"]]))])
            .unwrap();
        let records = sidecar_record(&fx, "a.md").parent().unwrap().to_path_buf();
        std::fs::create_dir_all(&records).unwrap();
        let root = fx.root.path().to_path_buf();
        let mode = |dir: &std::path::Path, mode| {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).unwrap()
        };
        mode(&root, 0o555);
        mode(&records, 0o555);
        let privileged = std::fs::write(root.join("probe"), b"").is_ok()
            || std::fs::write(records.join("probe"), b"").is_ok();
        let _closed = fx
            .registry
            .close_all("shutdown", Some(&fx.workspace), &fx.self_writes)
            .await;
        let kept = fx
            .registry
            .get("a.md")
            .map(|session| session.http_read_view().content);
        let seen: Vec<String> = drain(&mut frames)
            .iter()
            .map(|frame| frame["type"].as_str().unwrap_or("?").to_string())
            .collect();
        let pushed = handle.push(1, None, vec![update("c1", json!([6, [0, "Z"]]))]);
        mode(&root, 0o755);
        mode(&records, 0o755);
        if privileged {
            eprintln!("SKIPPED: this process writes into a 0o555 directory");
            return;
        }
        assert_eq!(
            kept.as_deref(),
            Some("helloY"),
            "the close let go of text it could neither write nor record"
        );
        assert!(!seen.iter().any(|kind| kind == "closed"), "{seen:?}");
        assert!(
            pushed.is_ok(),
            "the kept session refused an edit: {pushed:?}"
        );
    }

    /// A record write that fails leaves the record pending: the flusher's
    /// next tick tries it again, and a close with no workspace to write a
    /// record to keeps the session, whose text no record holds.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_record_write_that_fails_leaves_the_record_pending() {
        use std::os::unix::fs::PermissionsExt;
        let fx = fixture(&[("a.md", "hello")]);
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        handle
            .push(0, None, vec![update("c1", json!([5, [0, "Y"]]))])
            .unwrap();
        let records = sidecar_record(&fx, "a.md").parent().unwrap().to_path_buf();
        std::fs::create_dir_all(&records).unwrap();
        std::fs::set_permissions(&records, std::fs::Permissions::from_mode(0o555)).unwrap();
        let privileged = std::fs::write(records.join("probe"), b"").is_ok();
        handle.session().persist_recovery(&fx.workspace).await;
        let pending = handle.session().lock_state().recovery_pending;
        std::fs::set_permissions(&records, std::fs::Permissions::from_mode(0o755)).unwrap();
        if privileged {
            eprintln!("SKIPPED: this process writes into a 0o555 directory");
            return;
        }
        assert!(pending, "a failed record write left the record settled");
        let _closed = fx
            .registry
            .close_all("shutdown", None, &fx.self_writes)
            .await;
        assert!(
            fx.registry.get("a.md").is_some(),
            "the close let go of text no record holds"
        );
    }

    /// A classic write's text is held by no record until the write that
    /// follows records it: a close with no workspace to write a record to
    /// keeps the session.
    #[tokio::test]
    async fn a_replaced_text_is_kept_by_a_close_until_a_record_holds_it() {
        let fx = fixture(&[("a.md", "hello")]);
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        handle.session().apply_replace("$http", "replaced").unwrap();
        let _closed = fx
            .registry
            .close_all("shutdown", None, &fx.self_writes)
            .await;
        assert_eq!(
            fx.registry
                .get("a.md")
                .map(|session| session.http_read_view().content),
            Some("replaced".to_string()),
            "the close let go of text no record holds"
        );
    }

    /// The same for the text a classic write gave the session through the
    /// files route, which commits its own update after its off-lock diff: no
    /// record holds it until the write that follows records it, and a close
    /// with no workspace to write a record to keeps the session.
    #[tokio::test]
    async fn a_classic_writes_text_is_kept_by_a_close_until_a_record_holds_it() {
        let fx = fixture(&[("a.md", "hello")]);
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        let session = handle.session();
        let outcome = session
            .apply_http_replace(
                "$http",
                "replaced",
                current_preconditions(session),
                &Freezes::default(),
            )
            .await
            .unwrap();
        assert!(
            matches!(outcome, HttpReplaceOutcome::Applied { .. }),
            "fixture: the write was taken"
        );
        let _closed = fx
            .registry
            .close_all("shutdown", None, &fx.self_writes)
            .await;
        assert_eq!(
            fx.registry
                .get("a.md")
                .map(|session| session.http_read_view().content),
            Some("replaced".to_string()),
            "the close let go of text no record holds"
        );
    }

    /// The close a test drives: one that keeps a session whose text it
    /// could not keep otherwise.
    async fn close_keeping(fx: &Fixture) -> ClosedSessions {
        fx.registry
            .close_all("reset", Some(&fx.workspace), &fx.self_writes)
            .await
    }

    /// A close takes no edit while it runs: every push from its first record
    /// write to its last is refused as during a reset, so nothing enters a
    /// session between the close's look at its text and the session's end,
    /// and the close lets the session go over the text it wrote.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_close_takes_no_edit_while_it_runs() {
        let fx = Arc::new(fixture(&[("a.md", "hello")]));
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        handle
            .push(0, None, vec![update("c1", json!([5, [0, "X"]]))])
            .unwrap();
        handle.session().persist_recovery(&fx.workspace).await;
        let session = Arc::clone(handle.session());
        let closing = || {
            let fx = Arc::clone(&fx);
            tokio::spawn(async move { close_keeping(&fx).await })
        };
        let mut pushes = Vec::new();
        let closed = at_each_record_write(&session, closing, |_| {
            let view = session.http_read_view();
            let end = view.content.encode_utf16().count();
            pushes.push(handle.push(
                view.authority_version,
                None,
                vec![update("c1", json!([end, [0, "Y"]]))],
            ));
        })
        .await;
        assert!(pushes.len() >= 2, "fixture: the close wrote {pushes:?}");
        assert!(
            pushes
                .iter()
                .all(|pushed| matches!(pushed, Err(PushError::Resetting))),
            "a push during the close was taken: {pushes:?}"
        );
        assert_eq!(
            (closed.kept.len(), closed.unwritten.len()),
            (0, 0),
            "the close of written text kept {:?} and left unwritten {:?}",
            closed.kept,
            closed.unwritten
        );
        assert_eq!(
            std::fs::read_to_string(fx.root.path().join("a.md")).unwrap(),
            "helloX"
        );
    }

    /// A close keeps a session whose text changes after each of its writes,
    /// here at every record write by a replace no freeze stops: it writes
    /// again a bounded number of times, and a session that still holds text
    /// in neither its file nor its record stays open with that text.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_close_keeps_a_session_whose_text_changes_after_each_write() {
        let fx = Arc::new(fixture(&[("a.md", "hello")]));
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        let session = Arc::clone(handle.session());
        let closing = || {
            let fx = Arc::clone(&fx);
            tokio::spawn(async move { close_keeping(&fx).await })
        };
        let mut last = String::new();
        let closed = at_each_record_write(&session, closing, |write| {
            last = format!("hello {write}");
            session.apply_replace("$test", &last).unwrap();
        })
        .await;
        assert_eq!(closed.kept, vec!["a.md".to_string()]);
        assert_eq!(
            fx.registry
                .get("a.md")
                .map(|session| session.http_read_view().content),
            Some(last),
            "the close let go of text that changed after its last write"
        );
    }

    /// A close whose flush and record write both held while its session took
    /// newer text in between, here once by a replace no freeze stops, writes
    /// that text too before it calls the session kept: kept means a write
    /// failed, and this close lets the session go over the newer text.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_close_writes_again_text_that_changed_after_its_record() {
        let fx = Arc::new(fixture(&[("a.md", "hello")]));
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        handle
            .push(0, None, vec![update("c1", json!([5, [0, "X"]]))])
            .unwrap();
        let session = Arc::clone(handle.session());
        let closing = || {
            let fx = Arc::clone(&fx);
            tokio::spawn(async move { close_keeping(&fx).await })
        };
        let closed = at_each_record_write(&session, closing, |write| {
            if write == 2 {
                session.apply_replace("$test", "hello changed").unwrap();
            }
        })
        .await;
        assert_eq!(
            (closed.kept.len(), closed.unwritten.len()),
            (0, 0),
            "the close kept {:?} and left unwritten {:?} with every write holding",
            closed.kept,
            closed.unwritten
        );
        assert_eq!(
            std::fs::read_to_string(fx.root.path().join("a.md")).unwrap(),
            "hello changed"
        );
        assert!(fx.registry.get("a.md").is_none());
    }

    /// A forget refuses over the draft an open made of a gone file's record:
    /// the draft holds text that is in no file, and a forget wipes the
    /// drafts. With the text discarded the forget goes ahead.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_forget_refuses_over_the_draft_an_open_made_of_a_gone_files_record() {
        let fx = fixture(&[("a.md", "hello")]);
        leave_dirty_record(&fx, "a.md", json!([5, [0, "Y"]])).await;
        std::fs::remove_file(fx.root.path().join("a.md")).unwrap();
        let restarted = Arc::new(DocRegistry::new());
        load_on_blocking(&restarted, &fx.workspace).await;
        assert_eq!(draft_names(&fx), vec!["recovered-a.md".to_string()]);
        assert!(
            !sidecar_record(&fx, "a.md").exists(),
            "the open kept the record"
        );
        let lib = chan_workspace::Library::open_at(fx._cfg.path().join("config.toml")).unwrap();
        let root = fx.root.path().to_path_buf();
        let draft = fx.workspace.drafts_dir().join("recovered-a.md");
        drop(restarted);
        let Fixture {
            workspace,
            registry,
            ..
        } = fx;
        drop(registry);
        drop(workspace);
        let refused = lib.unregister_workspace(
            &root,
            chan_workspace::UnsavedText::Refuse,
            &crate::settle_recovery_records,
        );
        assert!(
            refused.is_err() && draft.is_dir(),
            "the forget over the draft answered {refused:?}"
        );
        assert!(
            refused.unwrap_err().to_string().contains("recovered-a.md"),
            "the refusal does not name the draft"
        );
        assert_eq!(lib.list_workspaces().len(), 1);
        lib.unregister_workspace(
            &root,
            chan_workspace::UnsavedText::Discard,
            &crate::settle_recovery_records,
        )
        .unwrap();
        assert!(lib.list_workspaces().is_empty());
    }

    /// A record that fails one read for an I/O error (here, a mode that
    /// refuses the read) is not a record this reader cannot use: the open
    /// leaves it where it is, sets nothing aside and tells of nothing, and a
    /// later open that can read it loads it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_record_that_fails_one_read_is_loaded_once_readable() {
        use std::os::unix::fs::PermissionsExt;
        let fx = fixture(&[("a.md", "hello")]);
        leave_dirty_record(&fx, "a.md", json!([5, [0, "Y"]])).await;
        let record = sidecar_record(&fx, "a.md");
        let aside = fx
            .workspace
            .paths()
            .editor_sessions
            .join("unusable/documents/a.md.json");
        std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o000)).unwrap();
        let privileged = std::fs::read(&record).is_ok();
        let restarted = Arc::new(DocRegistry::new());
        load_on_blocking(&restarted, &fx.workspace).await;
        let left = (
            record.is_file(),
            aside.exists(),
            restarted.get("a.md").is_some(),
            restarted.recovery_notices(),
        );
        if record.is_file() {
            std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        if privileged {
            eprintln!("SKIPPED: this process reads a 0o000 file");
            return;
        }
        assert_eq!(
            left,
            (true, false, false, Vec::new()),
            "the open over a record it could not read"
        );
        let again = Arc::new(DocRegistry::new());
        load_on_blocking(&again, &fx.workspace).await;
        assert_eq!(
            again.get("a.md").map(|s| s.http_read_view().content),
            Some("helloY".to_string())
        );
    }

    /// An attach that cannot read a path's record for an I/O error builds no
    /// session, which could remove or write over that record: it refuses,
    /// and the record stays where it is, set aside nowhere.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_attach_refuses_over_a_record_it_cannot_read() {
        use std::os::unix::fs::PermissionsExt;
        let fx = fixture(&[("a.md", "hello")]);
        leave_dirty_record(&fx, "a.md", json!([5, [0, "Y"]])).await;
        let record = sidecar_record(&fx, "a.md");
        let aside = fx
            .workspace
            .paths()
            .editor_sessions
            .join("unusable/documents/a.md.json");
        std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o000)).unwrap();
        let privileged = std::fs::read(&record).is_ok();
        let restarted = Arc::new(DocRegistry::new());
        let attached = restarted.attach(&fx.workspace, "a.md", "w2", None).await;
        let left = (attached.is_err(), record.is_file(), aside.exists());
        if record.is_file() {
            std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        if privileged {
            eprintln!("SKIPPED: this process reads a 0o000 file");
            return;
        }
        assert_eq!(
            left,
            (true, true, false),
            "the attach over a record it could not read"
        );
    }

    /// An attach while the record store cannot be opened builds no session:
    /// one built then could write or remove, once the store opens, a record
    /// the attach never read. The record stays where it is.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_attach_refuses_while_the_record_store_cannot_be_opened() {
        use std::os::unix::fs::PermissionsExt;
        let cfg = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        std::fs::write(root.path().join("a.md"), "hello").unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let store = lib
            .workspace_paths_for(root.path())
            .unwrap()
            .editor_sessions;
        let record = store.join("v1/documents/a.md.json");
        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        std::fs::write(&record, b"recovery record").unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        // The workspace's sidecar directory, which the store is opened under,
        // cannot be searched: the store's first open fails.
        let sidecar = store.parent().unwrap().to_path_buf();
        std::fs::set_permissions(&sidecar, std::fs::Permissions::from_mode(0o000)).unwrap();
        let privileged = std::fs::read_dir(&sidecar).is_ok();
        let registry = Arc::new(DocRegistry::new());
        let attached = registry.attach(&workspace, "a.md", "w1", None).await;
        std::fs::set_permissions(&sidecar, std::fs::Permissions::from_mode(0o755)).unwrap();
        if privileged {
            eprintln!("SKIPPED: this process reads a 0o000 directory");
            return;
        }
        assert!(
            attached.is_err(),
            "the attach beside a store it could not open built a session"
        );
        assert_eq!(std::fs::read(&record).unwrap(), b"recovery record");
    }

    /// A file the load cannot look at, behind a directory it may not search,
    /// is not a file that is gone: the record stays, no draft is made, and a
    /// later open that can see the file loads it.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_open_keeps_a_record_whose_file_it_cannot_look_at() {
        use std::os::unix::fs::PermissionsExt;
        let fx = fixture(&[("sub/a.md", "hello")]);
        leave_dirty_record(&fx, "sub/a.md", json!([5, [0, "Y"]])).await;
        let sub = fx.root.path().join("sub");
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o000)).unwrap();
        let privileged = std::fs::read_dir(&sub).is_ok();
        let restarted = Arc::new(DocRegistry::new());
        load_on_blocking(&restarted, &fx.workspace).await;
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o755)).unwrap();
        if privileged {
            eprintln!("SKIPPED: this process reads a 0o000 directory");
            return;
        }
        assert_eq!(
            (
                record_state(&fx, "sub/a.md").as_deref(),
                draft_names(&fx),
                restarted.recovery_notices(),
            ),
            (Some("dirty"), Vec::<String>::new(), Vec::new()),
            "the record of a file the open could not look at"
        );
        let again = Arc::new(DocRegistry::new());
        load_on_blocking(&again, &fx.workspace).await;
        assert_eq!(
            again.get("sub/a.md").map(|s| s.http_read_view().content),
            Some("helloY".to_string())
        );
    }

    /// A directory at a record's path is not a file that is gone either: the
    /// record's text is not moved to a draft, and the path keeps it.
    #[tokio::test]
    async fn the_open_keeps_a_record_whose_path_is_a_directory_now() {
        let fx = fixture(&[("a.md", "hello")]);
        leave_dirty_record(&fx, "a.md", json!([5, [0, "Y"]])).await;
        std::fs::remove_file(fx.root.path().join("a.md")).unwrap();
        std::fs::create_dir(fx.root.path().join("a.md")).unwrap();
        let restarted = Arc::new(DocRegistry::new());
        load_on_blocking(&restarted, &fx.workspace).await;
        assert_eq!(draft_names(&fx), Vec::<String>::new());
        assert!(
            sidecar_record(&fx, "a.md").exists(),
            "the record of a path that is a directory now"
        );
        assert_eq!(
            restarted.get("a.md").map(|s| s.http_read_view().content),
            Some("helloY".to_string())
        );
    }

    /// A directory of the record store that cannot be read costs its own
    /// records alone: the open loads every other one.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_open_loads_the_records_beside_a_directory_it_cannot_read() {
        use std::os::unix::fs::PermissionsExt;
        let fx = fixture(&[("a.md", "hello"), ("sub/b.md", "hello")]);
        leave_dirty_record(&fx, "a.md", json!([5, [0, "Y"]])).await;
        // The same unwritten text for sub/b.md, its record in a directory of
        // its own.
        let Ok(recovery::Stored::Record(a)) =
            recovery::read(&fx.workspace, RecoveryKind::Document, "a.md")
        else {
            panic!("the dirty record of a.md");
        };
        let b = RecoveryRecord::new(
            RecoveryKind::Document,
            "sub/b.md".into(),
            a.authority.clone(),
            a.baseline.clone(),
            RecoveryState::Dirty,
        );
        recovery::store(&fx.workspace, &b).unwrap();
        let locked = sidecar_record(&fx, "sub/b.md")
            .parent()
            .unwrap()
            .to_path_buf();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let privileged = std::fs::read_dir(&locked).is_ok();
        let restarted = Arc::new(DocRegistry::new());
        load_on_blocking(&restarted, &fx.workspace).await;
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        if privileged {
            eprintln!("SKIPPED: this process reads a 0o000 directory");
            return;
        }
        assert_eq!(
            restarted.get("a.md").map(|s| s.http_read_view().content),
            Some("helloY".to_string()),
            "the record the open could list is loaded"
        );
    }

    /// A session built from a record at an attach writes or removes that
    /// record as any loaded session does: one that settles clean, because
    /// the file holds the recovered text, leaves no record behind.
    #[tokio::test]
    async fn a_session_an_attach_builds_from_a_record_updates_the_record() {
        let fx = fixture(&[("a.md", "hello")]);
        leave_dirty_record(&fx, "a.md", json!([5, [0, "Y"]])).await;
        // The file got the text before the process ended; the record did not
        // hear of it.
        fx.external_write("a.md", "helloY");
        let restarted = Arc::new(DocRegistry::new());
        let mut handle = restarted
            .attach(&fx.workspace, "a.md", "w1", None)
            .await
            .unwrap();
        drain(&mut handle.take_frames());
        assert!(!handle.session().holds_unwritten_text());
        restarted.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert_eq!(record_state(&fx, "a.md"), None, "a clean session's record");
    }

    /// A recovered draft is a draft as the drafts module knows one: adding an
    /// image beside its text keeps it listed, with its text as the primary.
    #[tokio::test]
    async fn a_recovered_draft_keeps_its_text_as_primary_beside_an_attachment() {
        let fx = fixture(&[("notes/a.md", "hello")]);
        leave_dirty_record(&fx, "notes/a.md", json!([5, [0, "Y"]])).await;
        std::fs::remove_file(fx.root.path().join("notes/a.md")).unwrap();
        let restarted = Arc::new(DocRegistry::new());
        load_on_blocking(&restarted, &fx.workspace).await;
        let notices = restarted.recovery_notices();
        let [RecoveryNotice::Draft { draft, .. }] = notices.as_slice() else {
            panic!("one draft notice: {notices:?}");
        };
        std::fs::write(
            fx.workspace.drafts_dir().join(draft).join("image.png"),
            b"png",
        )
        .unwrap();
        let inspected = fx
            .workspace
            .inspect_draft(draft)
            .expect("a recovered draft with an attachment");
        let primary = fx
            .workspace
            .drafts_dir()
            .join(draft)
            .join(&inspected.primary_path);
        assert_eq!(std::fs::read_to_string(primary).unwrap(), "helloY");
        assert!(draft_names(&fx).contains(draft));
    }

    /// An open that made the draft and ended before it removed the record
    /// leaves both; the next open finds its own draft holding the text and
    /// does not make a second one.
    #[tokio::test]
    async fn an_open_that_ended_after_its_draft_finds_that_draft_again() {
        let fx = fixture(&[("notes/a.md", "hello")]);
        leave_dirty_record(&fx, "notes/a.md", json!([5, [0, "Y"]])).await;
        std::fs::remove_file(fx.root.path().join("notes/a.md")).unwrap();
        let record = match recovery::read(&fx.workspace, RecoveryKind::Document, "notes/a.md") {
            Ok(recovery::Stored::Record(record)) => record,
            _ => panic!("the dirty record"),
        };
        // The first open's draft, as `keep_as_draft` made it, with the record
        // still in place.
        let first = recovery::keep_as_draft(&fx.workspace, &record).unwrap();
        recovery::store(&fx.workspace, &record).unwrap();
        let RecoveryNotice::Draft { draft: made, .. } = first else {
            panic!("a draft notice");
        };

        let restarted = Arc::new(DocRegistry::new());
        load_on_blocking(&restarted, &fx.workspace).await;
        let notices = restarted.recovery_notices();
        let [RecoveryNotice::Draft { draft, .. }] = notices.as_slice() else {
            panic!("one draft notice: {notices:?}");
        };
        assert_eq!(
            (draft, draft_names(&fx)),
            (&made, vec![made.clone()]),
            "one draft for one recovered text"
        );
        assert_eq!(record_state(&fx, "notes/a.md"), None);
    }

    /// The warning that a recovery became a conflict lasts while the conflict
    /// does: once the person resolves it, it is not a warning any more.
    #[tokio::test]
    async fn a_recovered_conflict_notice_ends_with_its_conflict() {
        let fx = fixture(&[("a.md", "one\n")]);
        leave_dirty_record(&fx, "a.md", json!([3, [0, " local"], 1])).await;
        fx.external_write("a.md", "one disk\n");
        let restarted = Arc::new(DocRegistry::new());
        load_on_blocking(&restarted, &fx.workspace).await;
        assert_eq!(restarted.recovery_notices().len(), 1);
        let session = restarted.get("a.md").unwrap();
        assert_eq!(
            session
                .reload_from_disk(&fx.workspace, &Freezes::default(), &ChosenOver::UNNAMED)
                .await,
            Resolution::Resolved
        );
        assert_eq!(
            restarted.recovery_notices(),
            Vec::new(),
            "a resolved recovery is no longer a warning"
        );
    }

    /// A record whose path now runs through a file where a directory was
    /// names a file that cannot be: its file is gone as surely as a missing
    /// one, so its text becomes a draft and the record is removed, never left
    /// for opens that cannot load it.
    #[tokio::test]
    async fn the_open_keeps_a_record_under_a_parent_that_became_a_file_as_a_draft() {
        let fx = fixture(&[("sub/a.md", "hello")]);
        leave_dirty_record(&fx, "sub/a.md", json!([5, [0, "Y"]])).await;
        std::fs::remove_dir_all(fx.root.path().join("sub")).unwrap();
        std::fs::write(fx.root.path().join("sub"), "a file now").unwrap();
        let restarted = Arc::new(DocRegistry::new());
        load_on_blocking(&restarted, &fx.workspace).await;
        let notices = restarted.recovery_notices();
        let [RecoveryNotice::Draft { draft, .. }] = notices.as_slice() else {
            panic!("one draft notice: {notices:?}");
        };
        let primary = fx.workspace.drafts_dir().join(draft).join("draft.md");
        assert_eq!(std::fs::read_to_string(primary).unwrap(), "helloY");
        assert_eq!(record_state(&fx, "sub/a.md"), None, "the record is removed");
    }

    /// The fence refuses a changed write that arrived at the very instant of
    /// a snapshot-serving attach, as one that arrived before it: a clock too
    /// coarse to tell the two apart costs a retry, never a doubled edit. A
    /// write that arrived after it is taken.
    #[tokio::test]
    async fn a_write_that_arrived_at_the_instant_of_an_attach_is_fenced() {
        let fx = fixture(&[("a.md", "hello")]);
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        let session = handle.session();
        let (fence, version, token) = {
            let st = session.lock_state();
            (
                st.snapshot_fence.expect("a snapshot-serving attach"),
                st.version,
                st.flushed_mtime_ns,
            )
        };
        let arriving = |arrived: Instant| WritePreconditions {
            expected_mtime_ns: token,
            authority_version: Some(version),
            authority_epoch: Some(session.epoch.clone()),
            arrived: Some(arrived),
            ..WritePreconditions::default()
        };
        let at_the_instant = session
            .apply_http_replace("c1", "helloY", arriving(fence), &Freezes::default())
            .await
            .unwrap();
        let after = session
            .apply_http_replace(
                "c1",
                "helloY",
                arriving(fence + Duration::from_nanos(1)),
                &Freezes::default(),
            )
            .await
            .unwrap();
        assert!(
            matches!(at_the_instant, HttpReplaceOutcome::Stale { .. }),
            "a write that arrived at the attach's instant is fenced"
        );
        assert!(
            matches!(after, HttpReplaceOutcome::Applied { .. }),
            "a write that arrived after it is taken"
        );
    }

    /// A record the open merges with an outside edit is rewritten for the
    /// merged state at the flusher's next tick, as the record of any session
    /// built from a record is: a crash after that tick recovers the merge,
    /// not the record's older text.
    #[tokio::test]
    async fn the_open_updates_the_record_of_a_merge_it_made() {
        let fx = fixture(&[("a.md", "alpha\nbeta\ngamma\n")]);
        leave_dirty_record(&fx, "a.md", json!([5, [0, " local"], 12])).await;
        fx.external_write("a.md", "alpha\nbeta\ngamma disk\n");
        let restarted = Arc::new(DocRegistry::new());
        load_on_blocking(&restarted, &fx.workspace).await;
        let session = restarted.get("a.md").expect("a loaded session");
        assert_eq!(
            session.http_read_view().content,
            "alpha local\nbeta\ngamma disk\n",
            "the open merged"
        );
        session.persist_pending_recovery(&fx.workspace).await;
        let record: Value =
            serde_json::from_slice(&std::fs::read(sidecar_record(&fx, "a.md")).unwrap()).unwrap();
        assert_eq!(record["authority"], "alpha local\nbeta\ngamma disk\n");
    }
}
