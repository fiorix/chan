//! The desktop window watcher -- chan-desktop as a pure view of the library.
//!
//! Each connected library has a [`watch_loop`] that reconciles its [`WindowRecord`] snapshot with the native surface. Feed and local view changes trigger [`reconcile`]: missing windows open, removed windows close, and buried windows, pending deletions and pending hides remain suppressed. Native labels combine the library and window ids, so repeated snapshots reuse the same windows.
//!
//! The stop action either closes the library's native windows for disconnect or preserves them while a control-exit row awaits a decision.
//!
//! Wiring: the local library feeds in-process via
//! `host.assemble_window_records()` + the registry's change `Notify`; a devserver
//! feeds over `GET /api/library/windows` + its watch socket. Both drive the same
//! [`reconcile`]. This module is the surface-agnostic core; the Tauri-side
//! [`NativeSurface`] impl and the per-library watcher tasks bind to it.
//!
//! The reconcile core + loop are consumed by the per-library watcher wiring (the
//! `WindowFeed` impls, the Tauri `NativeSurface` impl, the `watch_loop` spawn) and
//! the close handlers (bury/unbury through the view state).

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use chan_server::WindowRecord;
use tokio::sync::Notify;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchLoopStop {
    /// Reconcile this watcher's known native windows away before stopping.
    CloseWindows,
    /// Keep ordinary windows for reconnect, closing live tmux windows.
    KeepWindows,
}

/// The composite native-window key. `window_id` is unique only within its minting
/// library (libraries mint independently; there is no global authority), so the
/// globally-unique native key is `{library_id}::{window_id}`. This string IS the
/// Tauri window label; the `?w=` value is the **bare** `window_id` (decoupled -- the
/// per-library SPA/session/presence key). `library_id` ∈ {`local`, `lib-<hex>`} and
/// `window_id` = `w-<hex>`, so `::` never appears inside either part.
pub fn native_label(record: &WindowRecord) -> String {
    format!("{}::{}", record.library_id, record.window_id)
}

/// Maximum number of DELETE attempts for one closed devserver window. The
/// first attempt runs at close time; later attempts run when the window feed
/// reconnects.
pub(crate) const MAX_PENDING_DELETE_ATTEMPTS: u8 = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingDeleteAttempt {
    pub label: String,
    pub window_id: String,
    pub window_name: String,
    pub attempt: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PendingDeleteFinish {
    AwaitingRetry,
    AwaitingFeed,
    Exhausted {
        window_id: String,
        window_name: String,
        attempts: u8,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingDeletePhase {
    Ready,
    InFlight,
    Landed,
    Exhausted,
}

#[derive(Debug, Clone)]
struct PendingDelete {
    devserver_id: String,
    label: String,
    window_id: String,
    window_name: String,
    attempts: u8,
    phase: PendingDeletePhase,
}

impl PendingDelete {
    fn new(devserver_id: &str, record: &WindowRecord, phase: PendingDeletePhase) -> Self {
        let window_name = crate::serve::library_window_title(record);
        Self {
            devserver_id: devserver_id.to_string(),
            label: native_label(record),
            window_id: record.window_id.clone(),
            window_name: if window_name.trim().is_empty() {
                record.window_id.clone()
            } else {
                window_name
            },
            attempts: 0,
            phase,
        }
    }
}

/// Process-local close intents whose remote registry DELETE has not yet been
/// confirmed by an authoritative feed snapshot. Pending labels stay suppressed
/// from the native surface in every phase, including after the retry budget is
/// exhausted. This keeps "closed" truthful even when the server cannot accept
/// the DELETE during the desktop process lifetime.
#[derive(Default)]
pub(crate) struct PendingDeleteState {
    entries: Mutex<HashMap<String, PendingDelete>>,
}

impl PendingDeleteState {
    /// Queue the DELETE of devserver `devserver_id`'s window `record`. The
    /// notice of a delete that never lands names the window as the
    /// devserver's own `cs window list` does ([`crate::serve::library_window_title`]),
    /// composed from the record's fields rather than read from its title,
    /// which a devserver of another release sends in another form.
    pub fn queue(&self, devserver_id: &str, record: &WindowRecord) {
        self.entries
            .lock()
            .unwrap()
            .entry(native_label(record))
            .or_insert_with(|| PendingDelete::new(devserver_id, record, PendingDeletePhase::Ready));
    }

    /// Suppress an already accepted remote close until its feed omits the row.
    /// Publish Landed directly so a reconnect cannot retry a successful close.
    pub fn record_landed(&self, devserver_id: &str, record: &WindowRecord) {
        self.entries
            .lock()
            .unwrap()
            .entry(native_label(record))
            .and_modify(|entry| entry.phase = PendingDeletePhase::Landed)
            .or_insert_with(|| {
                PendingDelete::new(devserver_id, record, PendingDeletePhase::Landed)
            });
    }

    pub fn begin(&self, label: &str) -> Option<PendingDeleteAttempt> {
        let mut entries = self.entries.lock().unwrap();
        begin_pending_delete(entries.get_mut(label)?)
    }

    pub fn begin_for_devserver(&self, devserver_id: &str) -> Vec<PendingDeleteAttempt> {
        let mut entries = self.entries.lock().unwrap();
        let mut attempts: Vec<_> = entries
            .values_mut()
            .filter(|entry| entry.devserver_id == devserver_id)
            .filter_map(begin_pending_delete)
            .collect();
        attempts.sort_by(|a, b| a.label.cmp(&b.label));
        attempts
    }

    pub fn finish(&self, label: &str, landed: bool) -> Option<PendingDeleteFinish> {
        let mut entries = self.entries.lock().unwrap();
        let entry = entries.get_mut(label)?;
        if entry.phase != PendingDeletePhase::InFlight {
            return None;
        }
        if landed {
            entry.phase = PendingDeletePhase::Landed;
            return Some(PendingDeleteFinish::AwaitingFeed);
        }
        if entry.attempts >= MAX_PENDING_DELETE_ATTEMPTS {
            entry.phase = PendingDeletePhase::Exhausted;
            return Some(PendingDeleteFinish::Exhausted {
                window_id: entry.window_id.clone(),
                window_name: entry.window_name.clone(),
                attempts: entry.attempts,
            });
        }
        entry.phase = PendingDeletePhase::Ready;
        Some(PendingDeleteFinish::AwaitingRetry)
    }

    /// Remove close intents whose record is absent from a full feed snapshot.
    /// DELETE success alone is not enough: retaining suppression until this
    /// observation prevents a stale pre-delete snapshot from reopening the
    /// native window between the response and the feed update.
    pub fn settle_snapshot(&self, devserver_id: &str, records: &[WindowRecord]) {
        let present: HashSet<String> = records.iter().map(native_label).collect();
        self.entries.lock().unwrap().retain(|_, entry| {
            entry.devserver_id != devserver_id || present.contains(&entry.label)
        });
    }

    #[cfg(test)]
    pub fn contains(&self, label: &str) -> bool {
        self.entries.lock().unwrap().contains_key(label)
    }

    fn labels_snapshot(&self) -> HashSet<String> {
        self.entries.lock().unwrap().keys().cloned().collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingHide {
    pub label: String,
    pub window_id: String,
}

#[derive(Debug, Clone)]
struct PendingHideEntry {
    devserver_id: String,
    label: String,
    window_id: String,
    answered: bool,
    retry_gen: u64,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct PersistedPendingHide {
    devserver_id: String,
    label: String,
    window_id: String,
}

#[derive(Default)]
struct PendingHideInner {
    entries: HashMap<String, PendingHideEntry>,
    next_retry_gen: u64,
}

/// Devserver hide intents shared by every devserver watcher view. A devserver
/// feed frame settles an intent only when its record is hidden or absent.
/// Unanswered hides persist across a desktop restart when backed by a store
/// path; a successful hide response clears the persisted entry and stops
/// retries without ending in-process suppression until feed settlement.
#[derive(Default)]
pub(crate) struct PendingHideState {
    inner: Mutex<PendingHideInner>,
    persist_path: Option<PathBuf>,
    persist_lock: Mutex<()>,
}

impl PendingHideState {
    /// Open a persisted pending-hide store, loading any unanswered hides left
    /// by a prior desktop process. Missing or unreadable files start empty.
    pub fn open(path: PathBuf) -> Self {
        let mut entries = HashMap::new();
        match std::fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<Vec<PersistedPendingHide>>(&bytes) {
                Ok(loaded) => {
                    for item in loaded {
                        if item.devserver_id.is_empty()
                            || item.label.is_empty()
                            || item.window_id.is_empty()
                        {
                            continue;
                        }
                        entries.insert(
                            item.label.clone(),
                            PendingHideEntry {
                                devserver_id: item.devserver_id,
                                label: item.label,
                                window_id: item.window_id,
                                answered: false,
                                retry_gen: 0,
                            },
                        );
                    }
                }
                Err(error) => {
                    tracing::warn!(path = %path.display(), %error, "ignoring unreadable pending window hides");
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "reading pending window hides failed");
            }
        }
        Self {
            inner: Mutex::new(PendingHideInner {
                entries,
                next_retry_gen: 0,
            }),
            persist_path: Some(path),
            persist_lock: Mutex::new(()),
        }
    }

    pub fn queue(&self, devserver_id: &str, label: &str, window_id: &str) {
        let changed = {
            let mut inner = self.inner.lock().unwrap();
            match inner.entries.get_mut(label) {
                Some(entry)
                    if !entry.answered
                        && entry.devserver_id == devserver_id
                        && entry.window_id == window_id =>
                {
                    false
                }
                Some(entry) => {
                    entry.devserver_id = devserver_id.to_string();
                    entry.window_id = window_id.to_string();
                    entry.answered = false;
                    entry.retry_gen = 0;
                    true
                }
                None => {
                    inner.entries.insert(
                        label.to_string(),
                        PendingHideEntry {
                            devserver_id: devserver_id.to_string(),
                            label: label.to_string(),
                            window_id: window_id.to_string(),
                            answered: false,
                            retry_gen: 0,
                        },
                    );
                    true
                }
            }
        };
        if changed {
            self.persist_unanswered();
        }
    }

    pub fn mark_answered(&self, label: &str) {
        let changed = {
            let mut inner = self.inner.lock().unwrap();
            match inner.entries.get_mut(label) {
                Some(entry) if !entry.answered => {
                    entry.answered = true;
                    true
                }
                _ => false,
            }
        };
        if changed {
            self.persist_unanswered();
        }
    }

    /// Mark an unanswered hide answered only when `retry_gen` still matches
    /// the active retry slot, so a late response from an earlier hide cannot
    /// clobber a newer hide after a reopen.
    pub fn mark_answered_for_retry(&self, label: &str, retry_gen: u64) -> bool {
        let changed = {
            let mut inner = self.inner.lock().unwrap();
            match inner.entries.get_mut(label) {
                Some(entry) if !entry.answered && entry.retry_gen == retry_gen => {
                    entry.answered = true;
                    true
                }
                _ => false,
            }
        };
        if changed {
            self.persist_unanswered();
        }
        changed
    }

    pub fn cancel(&self, label: &str) -> bool {
        let removed = self.inner.lock().unwrap().entries.remove(label);
        if let Some(entry) = removed {
            if !entry.answered {
                self.persist_unanswered();
            }
            true
        } else {
            false
        }
    }

    /// Drop every pending hide owned by `devserver_id` (used when a devserver
    /// row is permanently removed from config, not on disconnect).
    pub fn clear_devserver(&self, devserver_id: &str) {
        self.clear_devservers_matching(|id| id == devserver_id);
    }

    /// Drop every pending hide whose owning `devserver_id` matches `predicate`
    /// (used when a gateway row is permanently removed from config).
    pub fn clear_devservers_matching(&self, predicate: impl Fn(&str) -> bool) {
        let removed_unanswered = {
            let mut inner = self.inner.lock().unwrap();
            let mut dropped = false;
            inner.entries.retain(|_, entry| {
                let keep = !predicate(&entry.devserver_id);
                if !keep && !entry.answered {
                    dropped = true;
                }
                keep
            });
            dropped
        };
        if removed_unanswered {
            self.persist_unanswered();
        }
    }

    pub fn contains(&self, label: &str) -> bool {
        self.inner.lock().unwrap().entries.contains_key(label)
    }

    pub fn settle_snapshot(&self, devserver_id: &str, records: &[WindowRecord]) {
        let visible: HashSet<_> = records
            .iter()
            .filter(|record| !record.hidden)
            .map(native_label)
            .collect();
        let removed_unanswered = {
            let mut inner = self.inner.lock().unwrap();
            let mut dropped = false;
            inner.entries.retain(|_, entry| {
                let keep = entry.devserver_id != devserver_id || visible.contains(&entry.label);
                if !keep && !entry.answered {
                    dropped = true;
                }
                keep
            });
            dropped
        };
        if removed_unanswered {
            self.persist_unanswered();
        }
    }

    /// Claim the active retry slot for an unanswered pending hide, returning
    /// its owning `devserver_id` and monotonic retry generation. A newer claim
    /// supersedes any older retry task for the same label.
    pub fn begin_retry(&self, label: &str) -> Option<(String, u64)> {
        let mut inner = self.inner.lock().unwrap();
        let next_gen = inner.next_retry_gen.wrapping_add(1).max(1);
        let entry = inner.entries.get_mut(label)?;
        if entry.answered {
            return None;
        }
        entry.retry_gen = next_gen;
        let devserver_id = entry.devserver_id.clone();
        inner.next_retry_gen = next_gen;
        Some((devserver_id, next_gen))
    }

    /// Whether `retry_gen` is still the active retry for an unanswered hide.
    pub fn is_active_retry(&self, label: &str, retry_gen: u64) -> bool {
        self.inner
            .lock()
            .unwrap()
            .entries
            .get(label)
            .is_some_and(|entry| !entry.answered && entry.retry_gen == retry_gen)
    }

    pub fn retry_for_devserver(&self, devserver_id: &str) -> Vec<PendingHide> {
        let mut pending: Vec<_> = self
            .inner
            .lock()
            .unwrap()
            .entries
            .values()
            .filter(|entry| entry.devserver_id == devserver_id && !entry.answered)
            .map(|entry| PendingHide {
                label: entry.label.clone(),
                window_id: entry.window_id.clone(),
            })
            .collect();
        pending.sort_by(|a, b| a.label.cmp(&b.label));
        pending
    }

    fn labels_snapshot(&self) -> HashSet<String> {
        self.inner.lock().unwrap().entries.keys().cloned().collect()
    }

    fn labels_snapshot_for_devserver(&self, devserver_id: &str) -> HashSet<String> {
        self.inner
            .lock()
            .unwrap()
            .entries
            .values()
            .filter(|entry| entry.devserver_id == devserver_id)
            .map(|entry| entry.label.clone())
            .collect()
    }

    fn persist_unanswered(&self) {
        let Some(path) = &self.persist_path else {
            return;
        };
        // Lock order is strictly persist_lock -> inner so concurrent updates
        // cannot overwrite a newer state with an older snapshot.
        let _guard = self.persist_lock.lock().unwrap();
        let mut persisted: Vec<PersistedPendingHide> = {
            let inner = self.inner.lock().unwrap();
            inner
                .entries
                .values()
                .filter(|entry| !entry.answered)
                .map(|entry| PersistedPendingHide {
                    devserver_id: entry.devserver_id.clone(),
                    label: entry.label.clone(),
                    window_id: entry.window_id.clone(),
                })
                .collect()
        };
        if persisted.is_empty() {
            match std::fs::remove_file(path) {
                Ok(()) =>
                {
                    #[cfg(unix)]
                    if let Some(parent) = path.parent() {
                        if let Ok(dir) = std::fs::File::open(parent) {
                            let _ = dir.sync_all();
                        }
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    tracing::warn!(path = %path.display(), %error, "removing empty pending window hides file failed");
                }
            }
            return;
        }
        persisted.sort_by(|a, b| a.label.cmp(&b.label));
        match serde_json::to_vec_pretty(&persisted) {
            Ok(bytes) => match chan_workspace::fs_ops::atomic_write(path, &bytes) {
                Ok(()) => {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let _ =
                            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
                    }
                }
                Err(error) => {
                    tracing::warn!(path = %path.display(), %error, "persisting pending window hides failed");
                }
            },
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "serializing pending window hides failed");
            }
        }
    }
}

fn begin_pending_delete(entry: &mut PendingDelete) -> Option<PendingDeleteAttempt> {
    if entry.phase != PendingDeletePhase::Ready || entry.attempts >= MAX_PENDING_DELETE_ATTEMPTS {
        return None;
    }
    entry.attempts += 1;
    entry.phase = PendingDeletePhase::InFlight;
    Some(PendingDeleteAttempt {
        label: entry.label.clone(),
        window_id: entry.window_id.clone(),
        window_name: entry.window_name.clone(),
        attempt: entry.attempts,
    })
}

/// The native window surface a reconcile drives. Abstracted behind a trait so the
/// reconcile is unit-testable without a live Tauri app (the production impl wraps
/// the `AppHandle` + the renamed `remote_*` window builder).
pub trait NativeSurface {
    /// Native window labels (`{library_id}::{window_id}`) currently open for
    /// `library_id` -- visible OR buried; the reconcile owns the bury filter.
    fn open_labels(&self, library_id: &str) -> HashSet<String>;
    /// Open (or rebuild-in-place at the same label) a native window for `record`:
    /// native label = [`native_label`]; the loaded tenant URL carries `?w=<window_id>`.
    fn open(&self, record: &WindowRecord);
    /// Synchronize a native window that already exists for `record`. The default
    /// is a no-op; surfaces that encode launch-only data in the webview URL can
    /// retarget when the authoritative record's launch data changes. `reload`
    /// requests immediate admission even for an unchanged target.
    fn refresh(&self, _record: &WindowRecord, _reload: bool) {}
    /// Close the native window labelled `label`.
    fn close(&self, label: &str);
    /// Drop attempts outside the desired native surface.
    fn retain_attempts(&self, _desired: &HashSet<String>, _actual: &HashSet<String>) {}
    /// Earliest retry reserved by this surface, independent of feed wakes.
    fn retry_deadline(&self) -> Option<tokio::time::Instant> {
        None
    }
    /// Prevent late completions from creating work after the loop stops.
    /// `stop` is how the loop stopped, which decides the fate of a build
    /// that lands afterwards.
    fn retire(&self, _stop: WatchLoopStop) {}
}

/// Whether the reconcile surfaces `record` as a native window: persisted,
/// **native-origin** (a browser-minted window is never opened as a native twin),
/// not **server-hidden**, not **locally buried**, and backed by a **live
/// tenant** (a non-empty `token`).
/// `record.hidden` is the server-persisted visibility, the source of
/// truth a connect MIRRORS, so a window hidden last session stays hidden on the
/// next connect/relaunch. Bury is the desktop-local view state layered on
/// top for immediate in-session feedback before the persist round-trips through
/// the feed; the browser has no native windows, so it lives only in this
/// process's `buried` set. The token gate IS the workspace on/off lifecycle: an
/// off workspace's window carries an empty token (no tenant to attach to), so the
/// reconcile CLOSES it while the library KEEPS the record -- turning the workspace
/// back on re-tokens it and the reconcile reopens it at the same window_id (the
/// SPA restores its tabs). Discard is the library op (the record leaves the
/// snapshot entirely).
pub(crate) fn should_show(record: &WindowRecord, buried: &HashSet<String>) -> bool {
    record.persisted
        && record.origin.is_native()
        && !record.hidden
        && !buried.contains(&native_label(record))
        && !record.token.is_empty()
}

/// Whether a shown record of `snapshot` has no native window among `open`
/// yet: a window the reconcile is about to open. The desktop's exit on the
/// last native window asks this, since a tmux connection opens its windows
/// while the window its tab came from closes, and shows its control window
/// again when the connection ends: a process with no window and one on its
/// way stays for it.
pub(crate) fn awaiting_native_window(
    snapshot: &[WindowRecord],
    open: &HashSet<String>,
    buried: &HashSet<String>,
) -> bool {
    snapshot
        .iter()
        .any(|record| should_show(record, buried) && !open.contains(&native_label(record)))
}

/// One idempotent reconcile pass for `library_id`: open every shown record that
/// lacks a native window; close every native window no longer shown (the library
/// discarded it, or it was buried locally). Re-applying the same snapshot is a
/// no-op -- which is *why* reconnect (resubscribe → same snapshot) can never spawn a
/// duplicate. A dropped watch frame self-heals on the next full snapshot.
pub fn reconcile(
    library_id: &str,
    snapshot: &[WindowRecord],
    buried: &HashSet<String>,
    surface: &impl NativeSurface,
) {
    reconcile_with_reloads(library_id, snapshot, buried, &HashSet::new(), true, surface);
}

fn reconcile_with_reloads(
    library_id: &str,
    snapshot: &[WindowRecord],
    buried: &HashSet<String>,
    reloads: &HashSet<String>,
    open_missing: bool,
    surface: &impl NativeSurface,
) {
    debug_assert!(
        snapshot.iter().all(|r| r.library_id == library_id),
        "reconcile got a record from a different library than {library_id}",
    );
    let desired: HashSet<String> = snapshot
        .iter()
        .filter(|r| should_show(r, buried))
        .map(native_label)
        .collect();
    let actual = surface.open_labels(library_id);
    surface.retain_attempts(&desired, &actual);

    // Open every desired window that has no native surface yet (reattach reuses the
    // existing label -- the builder rebuilds in place, never a second window).
    // Existing windows still get a refresh hook: a devserver restart can keep the
    // same stable label while rotating the per-window tenant token embedded in the
    // launch URL.
    for record in snapshot.iter().filter(|r| should_show(r, buried)) {
        let label = native_label(record);
        if actual.contains(&label) {
            surface.refresh(record, reloads.contains(&label));
        } else if open_missing && !reloads.contains(&label) {
            // A Reload only addresses the existing native window. A later
            // authoritative reconcile may still open this desired record.
            surface.open(record);
        }
    }
    // Close every native window that is no longer desired (discarded or buried).
    for label in actual.difference(&desired) {
        surface.close(label);
    }
}

/// A library's window-set feed: the current snapshot plus the change signal the
/// loop waits on. The local library implements this in-process
/// (`host.assemble_window_records()` + `host.library_change_notify()`).
///
/// **Why a `Notify`, not an `async fn changed()`:** tokio's `Notified` captures
/// the `notify_waiters()` generation at CREATION (not at first poll), so a
/// `Notified` created BEFORE the snapshot catches a change fired during the
/// snapshot -- the next poll sees the advanced generation. The hazard an opaque
/// `async fn changed()` would introduce is creating its `Notified` only when
/// first polled (i.e. AFTER the snapshot), where a same-instant change could be
/// missed. Handing the loop the raw `Notify` lets it guarantee
/// create-before-snapshot, which is the actual correctness property.
pub trait WindowFeed {
    /// The library's current full window set.
    fn snapshot(&self) -> Vec<WindowRecord>;
    /// The change signal, fired (via `notify_waiters`) on every window-set
    /// change. The loop creates this future before snapshotting.
    fn change_notify(&self) -> Arc<Notify>;
}

/// Desktop-local view state the watcher reconciles around. **Bury is
/// desktop-local**: the browser has no native windows, so a buried window lives
/// only in this set, never in the authoritative window set. Pending hides
/// survive this view's replacement through their shared state. Mutating bury
/// fires `changed` so the loop re-reconciles without waiting on a feed change.
pub struct WatcherViewState {
    buried: Mutex<HashSet<String>>,
    pending_deletes: Arc<PendingDeleteState>,
    pending_hides: Arc<PendingHideState>,
    devserver_id: OnceLock<String>,
    changed: Notify,
    requests: Mutex<ViewRequests>,
}

#[derive(Default)]
struct ViewRequests {
    labels: HashSet<String>,
    stopped: bool,
    reconcile: bool,
}

impl Default for WatcherViewState {
    fn default() -> Self {
        Self::with_pending_deletes(Arc::new(PendingDeleteState::default()))
    }
}

impl WatcherViewState {
    pub(crate) fn wake(&self) {
        self.requests.lock().unwrap().reconcile = true;
        self.changed.notify_one();
    }

    fn take_reconcile_request(&self) -> bool {
        std::mem::take(&mut self.requests.lock().unwrap().reconcile)
    }

    pub(crate) fn with_pending_deletes(pending_deletes: Arc<PendingDeleteState>) -> Self {
        Self::with_pending(pending_deletes, Arc::new(PendingHideState::default()))
    }

    pub(crate) fn with_pending(
        pending_deletes: Arc<PendingDeleteState>,
        pending_hides: Arc<PendingHideState>,
    ) -> Self {
        Self {
            buried: Mutex::new(HashSet::new()),
            pending_deletes,
            pending_hides,
            devserver_id: OnceLock::new(),
            changed: Notify::new(),
            requests: Mutex::new(ViewRequests::default()),
        }
    }

    /// Scope pending-hide suppression on this view to one `devserver_id`, so a
    /// stale hide recorded under another devserver id cannot suppress a
    /// re-added host with the same library id.
    pub(crate) fn set_devserver_id(&self, devserver_id: String) {
        let _ = self.devserver_id.set(devserver_id);
    }

    /// Queue a user-requested retarget for this watcher's next pass. The loop
    /// checks its fresh snapshot and native presence before dispatching it.
    pub(crate) fn request_reload(&self, label: &str) -> bool {
        let mut requests = self.requests.lock().unwrap();
        if requests.stopped {
            return false;
        }
        requests.labels.insert(label.to_string());
        self.changed.notify_one();
        true
    }

    pub(crate) fn take_reload_requests(&self) -> HashSet<String> {
        std::mem::take(&mut self.requests.lock().unwrap().labels)
    }

    /// Refuse every later Reload and drop the queued ones.
    pub(crate) fn stop(&self) {
        let mut requests = self.requests.lock().unwrap();
        requests.stopped = true;
        requests.labels.clear();
    }

    /// Bury a native window (the standalone-terminal close button): the next
    /// reconcile closes it, and it surfaces in the Window menu for reopen.
    pub fn bury(&self, native_label: &str) {
        self.buried.lock().unwrap().insert(native_label.to_string());
        self.wake();
    }

    /// Un-bury (reopen from the menu): the next reconcile re-opens it.
    pub fn unbury(&self, native_label: &str) {
        self.buried.lock().unwrap().remove(native_label);
        self.wake();
    }

    fn buried_snapshot(&self) -> HashSet<String> {
        self.buried.lock().unwrap().clone()
    }

    fn suppressed_snapshot(&self) -> HashSet<String> {
        let mut suppressed = self.buried_snapshot();
        suppressed.extend(self.pending_deletes.labels_snapshot());
        match self.devserver_id.get() {
            Some(devserver_id) => {
                suppressed.extend(
                    self.pending_hides
                        .labels_snapshot_for_devserver(devserver_id),
                );
            }
            None => {
                suppressed.extend(self.pending_hides.labels_snapshot());
            }
        }
        suppressed
    }

    #[cfg(test)]
    pub(crate) fn is_suppressed(&self, label: &str) -> bool {
        self.suppressed_snapshot().contains(label)
    }

    /// Whether `native_label` is currently buried. Lets the desktop's window
    /// teardown distinguish a watcher bury (keep the window in the reopen menu)
    /// from a real discard/teardown (drop it).
    pub fn is_buried(&self, native_label: &str) -> bool {
        self.buried.lock().unwrap().contains(native_label)
    }
}

// Reject requests even when the task is aborted or unwinds during a pass.
struct WatcherLifetime(Arc<WatcherViewState>);

impl Drop for WatcherLifetime {
    fn drop(&mut self) {
        self.0.stop();
    }
}

/// Drive a library's native surface to its window set: reconcile on every feed
/// change AND every local view change (bury/unbury), until `cancel` resolves
/// with an explicit stop action. The reconcile is idempotent (snapshot-not-delta),
/// so reconnect = resubscribe + reconcile can never spawn a duplicate. A real
/// disconnect reconciles to empty (detach, not reap); a keep-windows stop can
/// retain ordinary native windows while the control-exit row awaits a
/// reconnect or abandon decision. Tmux windows close with their connection.
///
/// Correctness: both change `Notified`s are created BEFORE the snapshot. tokio
/// captures the `notify_waiters()` generation at creation, so a change firing in
/// the snapshot↔await window advances the generation and the first poll catches
/// it -- not missed. (Each is also `enable()`d to register the waiter eagerly;
/// belt-and-suspenders -- the generation capture is what's load-bearing here.)
pub async fn watch_loop<F, S, C>(
    initial_library_id: Option<&str>,
    feed: F,
    surface: S,
    view: Arc<WatcherViewState>,
    cancel: C,
) where
    F: WindowFeed,
    S: NativeSurface,
    C: Future<Output = WatchLoopStop>,
{
    // The library id is LAZY. A devserver whose feed is EMPTY (the user deleted
    // every window before disconnecting -- a valid state) has no record to read it
    // from. Learn/refresh it from the feed records; the local library passes it
    // eagerly (its id is constant). While it is unknown there are NO windows, so
    // reconcile is a no-op -- skip it. Once learned it is REMEMBERED, so a feed
    // that later empties still closes the library's windows.
    let _lifetime = WatcherLifetime(Arc::clone(&view));
    let mut library_id = initial_library_id.map(str::to_string);
    let feed_notify = feed.change_notify();
    tokio::pin!(cancel);
    let mut open_missing = true;
    loop {
        // Create both change futures BEFORE the snapshot so each captures the
        // current notify_waiters generation; a change during the snapshot then
        // advances it and the next poll catches it. (enable() arms the waiter
        // eagerly too -- harmless belt-and-suspenders.)
        let feed_changed = feed_notify.notified();
        tokio::pin!(feed_changed);
        feed_changed.as_mut().enable();
        let view_changed = view.changed.notified();
        tokio::pin!(view_changed);
        view_changed.as_mut().enable();

        let reloads = view.take_reload_requests();
        // A buffered Reload notification can outlive consumption of its
        // labels. Only an authoritative or ordinary view wake may open windows.
        let view_reconcile = view.take_reconcile_request();
        let snapshot = feed.snapshot();
        if let Some(record) = snapshot.first() {
            library_id = Some(record.library_id.clone());
        }
        if let Some(library_id) = &library_id {
            reconcile_with_reloads(
                library_id,
                &snapshot,
                &view.suppressed_snapshot(),
                &reloads,
                open_missing || view_reconcile,
                &surface,
            );
        }

        // Ask after the whole pass so record order cannot round a later
        // window's deadline up to another window's retry interval.
        let deadline = surface.retry_deadline();
        let retry = async move {
            match deadline {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                None => std::future::pending::<()>().await,
            }
        };

        tokio::select! {
            biased;
            stop = &mut cancel => {
                view.stop();
                if stop == WatchLoopStop::KeepWindows {
                    for record in snapshot.iter().filter(|record| record.tmux.is_some()) {
                        surface.close(&native_label(record));
                    }
                }
                surface.retire(stop);
                if stop == WatchLoopStop::CloseWindows {
                    // Disconnect: reconcile to empty so the library's native
                    // windows close (detach, NOT reap -- the library keeps its set
                    // server-side, so a reconnect restores them). A no-op if
                    // nothing was opened.
                    if let Some(library_id) = &library_id {
                        reconcile(library_id, &[], &view.suppressed_snapshot(), &surface);
                    }
                }
                break;
            }
            _ = feed_changed => { open_missing = true; }
            _ = view_changed => { open_missing = false; }
            _ = retry => { open_missing = true; }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chan_server::{WindowKind, WindowOrigin};
    use std::cell::RefCell;

    /// A test surface: a settable "currently open" set + a recording of the
    /// `open`/`close` calls a reconcile makes.
    struct FakeSurface {
        open_now: RefCell<HashSet<String>>,
        opened: RefCell<Vec<String>>,
        refreshed: RefCell<Vec<String>>,
        closed: RefCell<Vec<String>>,
    }
    impl FakeSurface {
        fn with(open_now: &[&str]) -> Self {
            Self {
                open_now: RefCell::new(open_now.iter().map(|s| s.to_string()).collect()),
                opened: RefCell::new(Vec::new()),
                refreshed: RefCell::new(Vec::new()),
                closed: RefCell::new(Vec::new()),
            }
        }
    }
    impl NativeSurface for FakeSurface {
        fn open_labels(&self, _library_id: &str) -> HashSet<String> {
            self.open_now.borrow().clone()
        }
        fn open(&self, record: &WindowRecord) {
            self.opened.borrow_mut().push(native_label(record));
        }
        fn refresh(&self, record: &WindowRecord, _reload: bool) {
            self.refreshed.borrow_mut().push(native_label(record));
        }
        fn close(&self, label: &str) {
            self.closed.borrow_mut().push(label.to_string());
        }
    }

    fn rec(library_id: &str, window_id: &str, kind: WindowKind) -> WindowRecord {
        WindowRecord {
            window_id: window_id.into(),
            library_id: library_id.into(),
            kind,
            title: "Terminal Window 1".into(),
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
            origin: WindowOrigin::Native,
            start_terminal: false,
            native_terminal: None,
        }
    }

    fn none() -> HashSet<String> {
        HashSet::new()
    }

    #[test]
    fn a_shown_record_without_a_native_window_is_on_its_way() {
        let shown = rec("lib", "w-1", WindowKind::Terminal);
        let mut hidden = rec("lib", "w-2", WindowKind::Terminal);
        hidden.hidden = true;
        let mut open = HashSet::new();
        // Nothing open: the shown record is on its way, the hidden one is not.
        assert!(awaiting_native_window(
            std::slice::from_ref(&shown),
            &open,
            &none()
        ));
        assert!(!awaiting_native_window(&[hidden.clone()], &open, &none()));
        // Open already: nothing is on its way.
        open.insert(native_label(&shown));
        assert!(!awaiting_native_window(
            &[shown.clone(), hidden],
            &open,
            &none()
        ));
        // Buried locally: not shown, so not on its way either.
        let buried: HashSet<String> = [native_label(&shown)].into_iter().collect();
        assert!(!awaiting_native_window(&[shown], &HashSet::new(), &buried));
    }

    #[test]
    fn opens_a_new_window() {
        let s = FakeSurface::with(&[]);
        let snap = vec![rec("local", "w-1", WindowKind::Terminal)];
        reconcile("local", &snap, &none(), &s);
        assert_eq!(*s.opened.borrow(), vec!["local::w-1"]);
        assert!(s.closed.borrow().is_empty());
    }

    #[test]
    fn browser_minted_window_is_never_opened_natively() {
        // A browser-origin record must not open a native twin even though it is
        // persisted, visible, and tokened (D4: the desktop skips non-native rows).
        let s = FakeSurface::with(&[]);
        let mut r = rec("local", "w-browser", WindowKind::Workspace);
        r.origin = WindowOrigin::Browser;
        reconcile("local", &[r], &none(), &s);
        assert!(s.opened.borrow().is_empty(), "browser window not opened");
        assert!(s.closed.borrow().is_empty());
    }

    #[test]
    fn server_hidden_record_is_not_opened_and_is_closed() {
        // A record with the server-persisted `hidden` flag is NOT
        // surfaced -- `should_show` is false, so the reconcile neither opens it on
        // connect nor keeps a native window for it (the mirror: hidden last
        // session stays hidden). The local `buried` set is empty here, so `hidden`
        // alone gates it.
        let mut r = rec("local", "w-1", WindowKind::Terminal);
        r.hidden = true;
        let s = FakeSurface::with(&[]);
        reconcile("local", std::slice::from_ref(&r), &none(), &s);
        assert!(s.opened.borrow().is_empty(), "hidden record must not open");
        let s2 = FakeSurface::with(&["local::w-1"]);
        reconcile("local", std::slice::from_ref(&r), &none(), &s2);
        assert_eq!(*s2.closed.borrow(), vec!["local::w-1"]);
    }

    #[test]
    fn reattach_is_idempotent_no_duplicate() {
        // A native window already exists for the id, and the same snapshot
        // re-applies (reconnect = resubscribe + reconcile).
        let s = FakeSurface::with(&["local::w-1"]);
        let snap = vec![rec("local", "w-1", WindowKind::Terminal)];
        reconcile("local", &snap, &none(), &s);
        assert!(s.opened.borrow().is_empty(), "must NOT open a duplicate");
        assert!(s.closed.borrow().is_empty(), "must NOT close the live one");
    }

    #[test]
    fn refreshes_an_existing_desired_window() {
        // Same label still exists, but launch-only metadata can have changed
        // underneath it (notably a devserver's per-window token after restart).
        // Reconcile gives the surface a chance to rebuild in place without
        // treating it as a duplicate open.
        let s = FakeSurface::with(&["local::w-1"]);
        let snap = vec![rec("local", "w-1", WindowKind::Terminal)];
        reconcile("local", &snap, &none(), &s);
        assert_eq!(*s.refreshed.borrow(), vec!["local::w-1"]);
        assert!(s.opened.borrow().is_empty());
        assert!(s.closed.borrow().is_empty());
    }

    #[test]
    fn closes_a_discarded_window() {
        // Library no longer lists the window (discarded server-side) -> close it.
        let s = FakeSurface::with(&["local::w-1"]);
        reconcile("local", &[], &none(), &s);
        assert_eq!(*s.closed.borrow(), vec!["local::w-1"]);
        assert!(s.opened.borrow().is_empty());
    }

    #[test]
    fn off_workspace_window_is_closed_and_not_opened() {
        // A workspace turned OFF: its window record persists but carries an empty
        // token (no live tenant). The reconcile must NOT open it, and must CLOSE
        // it if already open -- the library keeps the record so a re-on reopens it
        // at the same window_id.
        let mut off = rec("local", "w-1", WindowKind::Workspace);
        off.token = String::new();
        // Not yet open -> stays closed.
        let s = FakeSurface::with(&[]);
        reconcile("local", std::slice::from_ref(&off), &none(), &s);
        assert!(
            s.opened.borrow().is_empty(),
            "off-tenant window must not open"
        );
        // Already open -> reconcile closes it (record kept; tenant gone).
        let s2 = FakeSurface::with(&["local::w-1"]);
        reconcile("local", std::slice::from_ref(&off), &none(), &s2);
        assert_eq!(*s2.closed.borrow(), vec!["local::w-1"]);
    }

    /// Models the real Tauri surface's ASYNC build: `open` does not immediately
    /// surface the window in `open_labels` (the build is dispatched to the main
    /// thread), but the label is tracked in-flight and folded into `open_labels`
    /// so a reconcile in the dispatch→build gap treats it as open. Mirrors
    /// `TauriNativeSurface`'s in-flight set.
    #[derive(Default)]
    struct AsyncGapSurface {
        built: RefCell<HashSet<String>>,
        in_flight: RefCell<HashSet<String>>,
        opens: RefCell<Vec<String>>,
    }
    impl NativeSurface for AsyncGapSurface {
        fn open_labels(&self, _library_id: &str) -> HashSet<String> {
            let built = self.built.borrow().clone();
            self.in_flight.borrow_mut().retain(|l| !built.contains(l));
            let mut labels = built;
            labels.extend(self.in_flight.borrow().iter().cloned());
            labels
        }
        fn open(&self, record: &WindowRecord) {
            let label = native_label(record);
            self.in_flight.borrow_mut().insert(label.clone());
            self.opens.borrow_mut().push(label);
            // Deliberately NOT added to `built` -- the build is async.
        }
        fn close(&self, label: &str) {
            self.built.borrow_mut().remove(label);
            self.in_flight.borrow_mut().remove(label);
        }
    }

    #[test]
    fn reconcile_does_not_double_open_across_the_async_build_gap() {
        // Two reconcile passes fire before the dispatched build lands in the
        // surface (the multi-notify boot burst). The in-flight tracking must make
        // the 2nd pass a no-op -- otherwise both build the SAME label ("webview
        // label already exists" + a stuck/duplicate window).
        let s = AsyncGapSurface::default();
        let snap = vec![rec("local", "w-1", WindowKind::Terminal)];
        reconcile("local", &snap, &none(), &s);
        reconcile("local", &snap, &none(), &s);
        assert_eq!(
            s.opens.borrow().len(),
            1,
            "must open the label exactly once across the async build gap",
        );
        // Once the build lands, the same snapshot stays a no-op.
        s.built.borrow_mut().insert("local::w-1".to_string());
        reconcile("local", &snap, &none(), &s);
        assert_eq!(
            s.opens.borrow().len(),
            1,
            "no re-open after the build lands"
        );
    }

    #[test]
    fn buried_window_is_not_opened_and_is_closed() {
        let mut buried = HashSet::new();
        buried.insert("local::w-1".to_string());
        // Buried + not yet open -> stays closed.
        let s = FakeSurface::with(&[]);
        let snap = vec![rec("local", "w-1", WindowKind::Terminal)];
        reconcile("local", &snap, &buried, &s);
        assert!(s.opened.borrow().is_empty(), "buried window must not open");
        // Buried + currently open -> reconcile closes it (bury hides the surface).
        let s2 = FakeSurface::with(&["local::w-1"]);
        reconcile("local", &snap, &buried, &s2);
        assert_eq!(*s2.closed.borrow(), vec!["local::w-1"]);
    }

    #[test]
    fn a_pending_hide_is_not_opened_by_a_new_view() {
        let record = rec("lib-test", "w-1", WindowKind::Terminal);
        let hides = Arc::new(PendingHideState::default());
        let _first = WatcherViewState::with_pending(
            Arc::new(PendingDeleteState::default()),
            Arc::clone(&hides),
        );
        hides.queue("devserver-1", "lib-test::w-1", "w-1");
        let second = WatcherViewState::with_pending(
            Arc::new(PendingDeleteState::default()),
            Arc::clone(&hides),
        );
        let closed = FakeSurface::with(&[]);
        reconcile(
            "lib-test",
            std::slice::from_ref(&record),
            &second.suppressed_snapshot(),
            &closed,
        );
        assert!(
            closed.opened.borrow().is_empty(),
            "a new watcher opened a pending hidden window"
        );
        let open = FakeSurface::with(&["lib-test::w-1"]);
        reconcile(
            "lib-test",
            std::slice::from_ref(&record),
            &second.suppressed_snapshot(),
            &open,
        );
        assert_eq!(
            *open.closed.borrow(),
            vec!["lib-test::w-1"],
            "a new watcher kept a pending hidden window open"
        );
    }

    #[test]
    fn a_pending_hide_settles_only_on_its_devservers_hidden_or_absent_record() {
        let mut record = rec("lib-test", "w-1", WindowKind::Terminal);
        let pending = PendingHideState::default();
        let label = "lib-test::w-1";
        pending.queue("devserver-1", label, "w-1");
        pending.settle_snapshot("devserver-1", std::slice::from_ref(&record));
        assert!(pending.contains(label), "a visible record settled the hide");
        pending.settle_snapshot("devserver-2", &[]);
        assert!(
            pending.contains(label),
            "another devserver settled the hide"
        );
        record.hidden = true;
        pending.settle_snapshot("devserver-1", std::slice::from_ref(&record));
        assert!(
            !pending.contains(label),
            "a hidden record did not settle the hide"
        );
        pending.queue("devserver-1", label, "w-1");
        pending.settle_snapshot("devserver-1", &[]);
        assert!(
            !pending.contains(label),
            "an absent record did not settle the hide"
        );
        pending.queue("devserver-1", label, "w-1");
        assert!(pending.cancel(label), "a reopen did not cancel the hide");
        assert!(!pending.cancel(label), "a second cancel found the hide");
    }

    #[test]
    fn pending_hides_persist_unanswered_entries_across_restart_and_clear_on_answer_cancel_or_settle(
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pending-window-hides.json");
        let l1 = "lib-test::w-1";
        let l2 = "lib-test::w-2";

        let first = PendingHideState::open(path.clone());
        assert!(!path.exists(), "opening an empty store created a file");
        first.queue("devserver-1", l1, "w-1");
        first.queue("devserver-1", l2, "w-2");
        assert!(path.exists(), "queueing hides did not persist them");

        // Simulated restart loads both unanswered hides and suppresses them.
        let second = Arc::new(PendingHideState::open(path.clone()));
        assert_eq!(
            second.retry_for_devserver("devserver-1"),
            vec![
                PendingHide {
                    label: l1.into(),
                    window_id: "w-1".into(),
                },
                PendingHide {
                    label: l2.into(),
                    window_id: "w-2".into(),
                },
            ]
        );
        let view = WatcherViewState::with_pending(
            Arc::new(PendingDeleteState::default()),
            Arc::clone(&second),
        );
        assert!(view.is_suppressed(l1));
        assert!(view.is_suppressed(l2));

        // Retry generation supersedes older retry tasks cleanly.
        let (ds, gen1) = second.begin_retry(l1).expect("first retry slot");
        assert_eq!(ds, "devserver-1");
        assert!(second.is_active_retry(l1, gen1));
        let (_, gen2) = second.begin_retry(l1).expect("second retry slot");
        assert!(!second.is_active_retry(l1, gen1));
        assert!(second.is_active_retry(l1, gen2));

        // Answering l1 stops its retry and drops it from disk while keeping
        // in-process suppression until feed settlement.
        second.mark_answered(l1);
        assert!(second.contains(l1));
        assert!(!second.is_active_retry(l1, gen2));
        assert!(second.begin_retry(l1).is_none());

        let third = PendingHideState::open(path.clone());
        assert!(
            !third.contains(l1),
            "an answered hide reloaded after restart"
        );
        assert!(third.contains(l2), "an unanswered hide was lost on restart");

        // Cancelling the final unanswered entry removes the file from disk.
        assert!(third.cancel(l2));
        assert!(
            !path.exists(),
            "cancelling the final hide left a stale file on disk"
        );

        // Settling via a hidden record also removes the file from disk.
        third.queue("devserver-1", l1, "w-1");
        assert!(path.exists());
        let mut hidden_rec = rec("lib-test", "w-1", WindowKind::Terminal);
        hidden_rec.hidden = true;
        third.settle_snapshot("devserver-1", std::slice::from_ref(&hidden_rec));
        assert!(!third.contains(l1));
        assert!(
            !path.exists(),
            "settling the final hide left a stale file on disk"
        );

        // Unreadable JSON on disk degrades cleanly to empty rather than panicking.
        std::fs::write(&path, b"{not valid json").unwrap();
        let corrupt = PendingHideState::open(path.clone());
        assert!(!corrupt.contains(l1));

        // Empty persisted fields are ignored on load.
        std::fs::write(
            &path,
            br#"[{"devserver_id":"","label":"lib-test::w-1","window_id":"w-1"},{"devserver_id":"ds-1","label":"","window_id":"w-1"},{"devserver_id":"ds-1","label":"lib-test::w-2","window_id":""},{"devserver_id":"ds-1","label":"lib-test::w-3","window_id":"w-3"}]"#,
        )
        .unwrap();
        let filtered = PendingHideState::open(path.clone());
        assert!(!filtered.contains(l1));
        assert!(!filtered.contains(l2));
        assert!(filtered.contains("lib-test::w-3"));

        filtered.queue("ds-1", l1, "w-1");

        // Persisted file is narrowed to 0600 on Unix.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // mark_answered_for_retry ignores stale generations and accepts current.
        let (_, g1) = filtered.begin_retry(l1).unwrap();
        let (_, g2) = filtered.begin_retry(l1).unwrap();
        assert!(!filtered.mark_answered_for_retry(l1, g1));
        assert!(filtered.is_active_retry(l1, g2));
        assert!(filtered.mark_answered_for_retry(l1, g2));
        assert!(!filtered.is_active_retry(l1, g2));

        // Re-queueing updates devserver_id and resets retry_gen, and scoped views
        // isolate pending hides per devserver id.
        filtered.queue("ds-2", l1, "w-1");
        assert!(filtered
            .retry_for_devserver("ds-1")
            .iter()
            .all(|h| h.label != l1));
        assert_eq!(filtered.retry_for_devserver("ds-2").len(), 1);
        assert!(!filtered.is_active_retry(l1, g2));
        let shared = Arc::new(filtered);
        let view_ds1 = WatcherViewState::with_pending(
            Arc::new(PendingDeleteState::default()),
            Arc::clone(&shared),
        );
        view_ds1.set_devserver_id("ds-1".into());
        let view_ds2 = WatcherViewState::with_pending(
            Arc::new(PendingDeleteState::default()),
            Arc::clone(&shared),
        );
        view_ds2.set_devserver_id("ds-2".into());
        assert!(!view_ds1.is_suppressed(l1));
        assert!(view_ds2.is_suppressed(l1));

        // clear_devserver drops only that devserver's hides and updates disk.
        shared.clear_devserver("ds-2");
        assert!(!shared.contains(l1));
        assert!(shared.contains("lib-test::w-3"));
        shared.clear_devserver("ds-1");
        assert!(!path.exists());
    }

    #[test]
    fn pending_delete_is_not_reopened_by_reconcile() {
        let record = rec("lib-test", "w-1", WindowKind::Terminal);
        let pending = Arc::new(PendingDeleteState::default());
        pending.queue("devserver-1", &record);
        let view = WatcherViewState::with_pending_deletes(Arc::clone(&pending));

        let closed = FakeSurface::with(&[]);
        reconcile(
            "lib-test",
            std::slice::from_ref(&record),
            &view.suppressed_snapshot(),
            &closed,
        );
        assert!(closed.opened.borrow().is_empty());

        let still_open = FakeSurface::with(&["lib-test::w-1"]);
        reconcile(
            "lib-test",
            std::slice::from_ref(&record),
            &view.suppressed_snapshot(),
            &still_open,
        );
        assert_eq!(*still_open.closed.borrow(), vec!["lib-test::w-1"]);
    }

    async fn check_synchronous_remote_close(terminal_exit: bool, status: axum::http::StatusCode) {
        use axum::http::{Method, StatusCode, Uri};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (sent, mut requests) = tokio::sync::mpsc::unbounded_channel();
        let router = axum::Router::new().fallback(axum::routing::any(
            move |method: Method, uri: Uri, body: axum::body::Bytes| {
                let sent = sent.clone();
                async move {
                    sent.send((method, uri, body)).unwrap();
                    status
                }
            },
        ));
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let state = crate::AppState::with_store(Arc::new(Mutex::new(
            crate::config::ConfigStore::at_path(dir.path().join("config.json")),
        )));
        let devserver_id = "devserver-1";
        state.devservers.set(
            devserver_id.into(),
            crate::devserver::DevserverConn {
                host: "127.0.0.1".into(),
                port,
                token: "test-token".into(),
                name: "test".into(),
                gateway: None,
            },
        );
        let pending = &state.pending_window_deletes;
        let view = Arc::new(WatcherViewState::with_pending_deletes(Arc::clone(pending)));
        state
            .devserver_watcher_views
            .lock()
            .unwrap()
            .insert(devserver_id.into(), Arc::clone(&view));
        let kind = if terminal_exit {
            WindowKind::Terminal
        } else {
            WindowKind::Workspace
        };
        let record = rec("lib-remote", "w-closed", kind);
        let label = native_label(&record);
        let snapshot = std::slice::from_ref(&record);
        let claim = chan_server::NativeTerminalClaim {
            native_window: "native-surface".into(),
            active: None,
            pending: Some(chan_server::NativeTerminalExit {
                session: "exited-shell".into(),
                generation: 7,
            }),
            kept: false,
        };
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            crate::native_close::close_remote_window(
                &state,
                devserver_id,
                &record,
                terminal_exit.then_some(&claim),
            ),
        )
        .await
        .expect("remote close response");
        server.abort();
        let (method, uri, body) = requests.try_recv().expect("owning request was sent");
        assert!(requests.try_recv().is_err(), "one owning request only");
        if terminal_exit {
            assert_eq!(method, Method::POST);
            assert_eq!(uri.path(), "/api/library/windows/w-closed/terminal-exit");
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
                serde_json::json!({"library_id": record.library_id, "claim": claim, "keep": false})
            );
        } else {
            assert_eq!(method, Method::DELETE);
            assert_eq!(uri.path(), "/api/library/windows/w-closed");
        }
        if !status.is_success() {
            if status == StatusCode::CONFLICT && terminal_exit {
                assert!(!result.unwrap(), "an old exit answer must be stale");
            } else {
                assert!(
                    result.is_err(),
                    "failed closes must remain retryable by the user"
                );
            }
            assert!(!pending.contains(&label));
            assert!(!view.is_buried(&label));
            let surface = FakeSurface::with(&[]);
            reconcile(
                &record.library_id,
                snapshot,
                &view.suppressed_snapshot(),
                &surface,
            );
            assert_eq!(*surface.opened.borrow(), vec![label]);
            return;
        }
        assert!(result.unwrap());
        pending.settle_snapshot(devserver_id, snapshot);
        // A watcher replacement loses its old burial but shares the pending close.
        let replacement = WatcherViewState::with_pending_deletes(Arc::clone(pending));
        let surface = FakeSurface::with(&[]);
        reconcile(
            &record.library_id,
            snapshot,
            &replacement.suppressed_snapshot(),
            &surface,
        );
        assert!(
            surface.opened.borrow().is_empty(),
            "a replacement watcher must not reopen the closed row"
        );
        assert!(
            pending.contains(&label),
            "stale full frames cannot settle a close"
        );
        assert!(
            pending.begin(&label).is_none(),
            "accepted closes must not DELETE again"
        );
        assert!(
            pending.begin_for_devserver(devserver_id).is_empty(),
            "reconnect must not retry an accepted close"
        );

        // Feed wiring settles absence before publishing the new snapshot. A
        // reconcile holding the previous snapshot must still see view burial.
        pending.settle_snapshot(devserver_id, &[]);
        assert!(
            !pending.contains(&label),
            "authoritative absence settles the close"
        );
        reconcile(
            &record.library_id,
            snapshot,
            &view.suppressed_snapshot(),
            &surface,
        );
        assert!(
            surface.opened.borrow().is_empty(),
            "the old watcher snapshot must stay suppressed after settlement"
        );
        let still_open = FakeSurface::with(&[&label]);
        reconcile(
            &record.library_id,
            snapshot,
            &view.suppressed_snapshot(),
            &still_open,
        );
        assert_eq!(*still_open.closed.borrow(), vec![label]);
        assert!(pending.begin_for_devserver(devserver_id).is_empty());
    }

    #[tokio::test]
    async fn synchronous_remote_terminal_exit_close_stays_closed_until_feed_settlement() {
        check_synchronous_remote_close(true, axum::http::StatusCode::NO_CONTENT).await;
    }

    #[tokio::test]
    async fn synchronous_remote_last_workspace_close_stays_closed_until_feed_settlement() {
        check_synchronous_remote_close(false, axum::http::StatusCode::NO_CONTENT).await;
    }

    #[tokio::test]
    async fn synchronous_remote_refused_closes_do_not_suppress_the_window() {
        check_synchronous_remote_close(true, axum::http::StatusCode::CONFLICT).await;
        check_synchronous_remote_close(true, axum::http::StatusCode::INTERNAL_SERVER_ERROR).await;
        check_synchronous_remote_close(false, axum::http::StatusCode::INTERNAL_SERVER_ERROR).await;
    }

    #[test]
    fn a_landed_close_cannot_be_retried_by_an_older_pending_attempt() {
        for in_flight in [false, true] {
            let pending = PendingDeleteState::default();
            let record = rec("lib-remote", "w-closed", WindowKind::Workspace);
            let label = native_label(&record);
            pending.queue("devserver-1", &record);
            if in_flight {
                assert!(pending.begin(&label).is_some());
            }
            pending.record_landed("devserver-1", &record);
            assert!(pending.finish(&label, false).is_none());
            assert!(pending.begin_for_devserver("devserver-1").is_empty());
        }
    }

    #[test]
    fn pending_delete_retries_then_settles_from_the_feed() {
        let record = rec("lib-test", "w-1", WindowKind::Terminal);
        let pending = PendingDeleteState::default();
        pending.queue("devserver-1", &record);

        let first = pending.begin("lib-test::w-1").unwrap();
        assert_eq!(first.attempt, 1);
        assert_eq!(
            pending.finish(&first.label, false),
            Some(PendingDeleteFinish::AwaitingRetry),
        );

        let retries = pending.begin_for_devserver("devserver-1");
        assert_eq!(retries.len(), 1);
        assert_eq!(retries[0].attempt, 2);
        assert_eq!(
            pending.finish(&retries[0].label, true),
            Some(PendingDeleteFinish::AwaitingFeed),
        );

        pending.settle_snapshot("devserver-1", std::slice::from_ref(&record));
        assert!(pending.contains("lib-test::w-1"));
        pending.settle_snapshot("devserver-1", &[]);
        assert!(!pending.contains("lib-test::w-1"));
    }

    #[test]
    fn pending_delete_exhausts_without_becoming_visible() {
        let mut record = rec("lib-test", "w-1", WindowKind::Terminal);
        // The notice names the window from its fields, with its caption, as
        // the devserver's `cs window list` does, whatever form the title
        // the devserver sent is in.
        record.title = "\u{2302} Terminal Window 1".into();
        record.label = "deploy shell".into();
        let pending = PendingDeleteState::default();
        pending.queue("devserver-1", &record);

        for attempt_number in 1..MAX_PENDING_DELETE_ATTEMPTS {
            let attempt = pending.begin("lib-test::w-1").unwrap();
            assert_eq!(attempt.attempt, attempt_number);
            assert_eq!(
                pending.finish(&attempt.label, false),
                Some(PendingDeleteFinish::AwaitingRetry),
            );
        }
        let final_attempt = pending.begin("lib-test::w-1").unwrap();
        assert_eq!(final_attempt.attempt, MAX_PENDING_DELETE_ATTEMPTS);
        assert_eq!(
            pending.finish(&final_attempt.label, false),
            Some(PendingDeleteFinish::Exhausted {
                window_id: "w-1".to_string(),
                window_name: "Terminal Window 1 [deploy shell]".to_string(),
                attempts: MAX_PENDING_DELETE_ATTEMPTS,
            }),
        );
        assert!(pending.begin("lib-test::w-1").is_none());
        assert!(pending.contains("lib-test::w-1"));
    }

    #[test]
    fn opens_missing_keeps_existing_closes_extra() {
        // w-1 already open (keep), w-2 new (open), w-9 open but gone from snap (close).
        let s = FakeSurface::with(&["local::w-1", "local::w-9"]);
        let snap = vec![
            rec("local", "w-1", WindowKind::Terminal),
            rec("local", "w-2", WindowKind::Workspace),
        ];
        reconcile("local", &snap, &none(), &s);
        assert_eq!(*s.opened.borrow(), vec!["local::w-2"]);
        assert_eq!(*s.closed.borrow(), vec!["local::w-9"]);
    }

    #[test]
    fn library_id_scopes_the_native_key() {
        // The same window_id in two libraries are distinct native windows.
        let a = rec("local", "w-1", WindowKind::Terminal);
        let b = rec("lib-abc", "w-1", WindowKind::Terminal);
        assert_ne!(native_label(&a), native_label(&b));
        assert_eq!(native_label(&b), "lib-abc::w-1");
    }

    /// Guards the create-before-snapshot property against a REAL `notify_waiters()`
    /// (not the fake feed). The feed fires its change signal SYNCHRONOUSLY during
    /// the first `snapshot()` -- inside the snapshot↔await window -- then returns the
    /// window on the next snapshot. Because the change future is created before the
    /// snapshot, it captures the pre-fire generation; the fire advances it and the
    /// next poll catches it, so the loop re-reconciles and opens `w-1`. A loop that
    /// created its change future only AFTER the snapshot (e.g. an opaque
    /// `async fn changed()`) would capture the post-fire generation, block forever,
    /// and never open `w-1` -- so this assertion fails if that regression slips in.
    #[tokio::test]
    async fn watch_loop_catches_a_change_fired_in_the_snapshot_gap() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Default)]
        struct ShareSurface {
            opened: std::sync::Mutex<Vec<String>>,
        }
        impl NativeSurface for Arc<ShareSurface> {
            fn open_labels(&self, _library_id: &str) -> HashSet<String> {
                self.opened.lock().unwrap().iter().cloned().collect()
            }
            fn open(&self, record: &WindowRecord) {
                self.opened.lock().unwrap().push(native_label(record));
            }
            fn close(&self, label: &str) {
                self.opened.lock().unwrap().retain(|l| l != label);
            }
        }

        struct GapFeed {
            notify: Arc<Notify>,
            calls: AtomicUsize,
        }
        impl WindowFeed for GapFeed {
            fn snapshot(&self) -> Vec<WindowRecord> {
                if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    // Fire a change DURING the snapshot -- the snapshot↔await gap.
                    self.notify.notify_waiters();
                    Vec::new()
                } else {
                    vec![rec("local", "w-1", WindowKind::Terminal)]
                }
            }
            fn change_notify(&self) -> Arc<Notify> {
                self.notify.clone()
            }
        }

        let notify = Arc::new(Notify::new());
        let feed = GapFeed {
            notify: notify.clone(),
            calls: AtomicUsize::new(0),
        };
        let surface = Arc::new(ShareSurface::default());
        let view = Arc::new(WatcherViewState::default());
        let cancel = Arc::new(Notify::new());

        let surface_in = Arc::clone(&surface);
        let cancel_in = Arc::clone(&cancel);
        let task = tokio::spawn(async move {
            watch_loop(Some("local"), feed, surface_in, view, async move {
                cancel_in.notified().await;
                WatchLoopStop::CloseWindows
            })
            .await;
        });

        // Give the loop time to run the gap iteration + the re-reconcile, then
        // capture the open set WHILE it is parked in select. Cancel now makes the
        // loop reconcile its windows away (the disconnect semantics -- the watcher
        // is the sole driver of both open and close), so the gap-catch's open must
        // be observed BEFORE tearing the loop down, not after.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let opened_during_run = surface.opened.lock().unwrap().clone();
        cancel.notify_waiters();
        let _ = task.await;

        assert_eq!(
            opened_during_run,
            vec!["local::w-1".to_string()],
            "create-before-snapshot must catch the gap-fired notify_waiters and reconcile",
        );
    }

    /// Disconnect semantics: flipping the loop's cancel makes it reconcile to an
    /// EMPTY set, closing every window it opened (detach, NOT reap -- the library
    /// keeps the records server-side, so a reconnect reopens them). The watcher
    /// being the sole driver of CLOSE is what lets `disconnect_devserver` just fire
    /// the cancel instead of reaching for the windows imperatively.
    #[tokio::test]
    async fn watch_loop_closes_its_windows_on_cancel() {
        #[derive(Default)]
        struct RecordSurface {
            open_now: std::sync::Mutex<HashSet<String>>,
            closed: std::sync::Mutex<Vec<String>>,
        }
        impl NativeSurface for Arc<RecordSurface> {
            fn open_labels(&self, _library_id: &str) -> HashSet<String> {
                self.open_now.lock().unwrap().clone()
            }
            fn open(&self, record: &WindowRecord) {
                self.open_now.lock().unwrap().insert(native_label(record));
            }
            fn close(&self, label: &str) {
                self.open_now.lock().unwrap().remove(label);
                self.closed.lock().unwrap().push(label.to_string());
            }
        }

        struct StaticFeed {
            notify: Arc<Notify>,
        }
        impl WindowFeed for StaticFeed {
            fn snapshot(&self) -> Vec<WindowRecord> {
                vec![rec("local", "w-1", WindowKind::Terminal)]
            }
            fn change_notify(&self) -> Arc<Notify> {
                self.notify.clone()
            }
        }

        let notify = Arc::new(Notify::new());
        let feed = StaticFeed {
            notify: notify.clone(),
        };
        let surface = Arc::new(RecordSurface::default());
        let view = Arc::new(WatcherViewState::default());
        let cancel = Arc::new(Notify::new());

        let surface_in = Arc::clone(&surface);
        let cancel_in = Arc::clone(&cancel);
        let task = tokio::spawn(async move {
            watch_loop(Some("local"), feed, surface_in, view, async move {
                cancel_in.notified().await;
                WatchLoopStop::CloseWindows
            })
            .await;
        });

        // The loop opens w-1 and parks in select.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(
            surface
                .open_now
                .lock()
                .unwrap()
                .iter()
                .cloned()
                .collect::<Vec<_>>(),
            vec!["local::w-1".to_string()],
            "the loop opens the library's window before cancel",
        );

        cancel.notify_waiters();
        let _ = task.await;

        assert!(
            surface.open_now.lock().unwrap().is_empty(),
            "cancel reconciles the loop's windows away",
        );
        assert_eq!(
            *surface.closed.lock().unwrap(),
            vec!["local::w-1".to_string()],
            "cancel closes exactly the window the loop opened",
        );
    }

    /// The control-exit path retires its watcher without reconciling to empty so
    /// its native windows remain available while the launcher asks what to do.
    #[tokio::test]
    async fn watch_loop_keeps_its_windows_on_keep_windows_stop() {
        #[derive(Default)]
        struct RecordSurface {
            open_now: std::sync::Mutex<HashSet<String>>,
            closed: std::sync::Mutex<Vec<String>>,
        }
        impl NativeSurface for Arc<RecordSurface> {
            fn open_labels(&self, _library_id: &str) -> HashSet<String> {
                self.open_now.lock().unwrap().clone()
            }
            fn open(&self, record: &WindowRecord) {
                self.open_now.lock().unwrap().insert(native_label(record));
            }
            fn close(&self, label: &str) {
                self.open_now.lock().unwrap().remove(label);
                self.closed.lock().unwrap().push(label.to_string());
            }
        }

        struct StaticFeed {
            notify: Arc<Notify>,
        }
        impl WindowFeed for StaticFeed {
            fn snapshot(&self) -> Vec<WindowRecord> {
                vec![rec("local", "w-1", WindowKind::Terminal)]
            }
            fn change_notify(&self) -> Arc<Notify> {
                self.notify.clone()
            }
        }

        let notify = Arc::new(Notify::new());
        let feed = StaticFeed {
            notify: notify.clone(),
        };
        let surface = Arc::new(RecordSurface::default());
        let view = Arc::new(WatcherViewState::default());
        let cancel = Arc::new(Notify::new());

        let surface_in = Arc::clone(&surface);
        let cancel_in = Arc::clone(&cancel);
        let task = tokio::spawn(async move {
            watch_loop(Some("local"), feed, surface_in, view, async move {
                cancel_in.notified().await;
                WatchLoopStop::KeepWindows
            })
            .await;
        });

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(
            surface
                .open_now
                .lock()
                .unwrap()
                .iter()
                .cloned()
                .collect::<Vec<_>>(),
            vec!["local::w-1".to_string()],
            "the loop opens the library's window before the keep-windows stop",
        );

        cancel.notify_waiters();
        let _ = task.await;

        assert_eq!(
            surface
                .open_now
                .lock()
                .unwrap()
                .iter()
                .cloned()
                .collect::<Vec<_>>(),
            vec!["local::w-1".to_string()],
            "the keep-windows stop leaves existing windows in place",
        );
        assert!(
            surface.closed.lock().unwrap().is_empty(),
            "the keep-windows stop must not close windows",
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_buffered_reload_does_not_open_a_missing_window() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct Feed(WindowRecord, Arc<Notify>);
        impl WindowFeed for Feed {
            fn snapshot(&self) -> Vec<WindowRecord> {
                vec![self.0.clone()]
            }
            fn change_notify(&self) -> Arc<Notify> {
                Arc::clone(&self.1)
            }
        }
        struct MissingSurface(Arc<AtomicUsize>);
        impl NativeSurface for MissingSurface {
            fn open_labels(&self, _: &str) -> HashSet<String> {
                HashSet::new()
            }
            fn open(&self, _: &WindowRecord) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
            fn close(&self, _: &str) {}
        }
        let record = rec("lib-buffered-reload", "w-1", WindowKind::Terminal);
        let label = native_label(&record);
        let view = Arc::new(WatcherViewState::default());
        assert!(view.request_reload(&label));
        let opens = Arc::new(AtomicUsize::new(0));
        let library_id = record.library_id.clone();
        let watcher = watch_loop(
            Some(&library_id),
            Feed(record, Arc::new(Notify::new())),
            MissingSurface(Arc::clone(&opens)),
            Arc::clone(&view),
            std::future::pending(),
        );
        tokio::pin!(watcher);
        assert!(futures::poll!(watcher.as_mut()).is_pending());
        assert_eq!(
            opens.load(Ordering::SeqCst),
            0,
            "a buffered Reload wake must not build its absent window on a second pass"
        );
        for _ in 0..3 {
            assert!(view.request_reload(&label));
        }
        assert!(futures::poll!(watcher.as_mut()).is_pending());
        assert_eq!(
            opens.load(Ordering::SeqCst),
            0,
            "coalesced Reload wakes must not build an absent window"
        );
        view.unbury(&label);
        assert!(futures::poll!(watcher.as_mut()).is_pending());
        assert_eq!(
            opens.load(Ordering::SeqCst),
            1,
            "an explicit restore still opens the desired window"
        );
    }

    /// A Reload queued on the local library's view reaches the surface as a
    /// refresh with the reload flag for the open window it names, leaves the
    /// flag clear for the other open windows, and opens nothing for a window
    /// that is not open.
    #[tokio::test(start_paused = true)]
    async fn a_queued_reload_of_a_local_window_refreshes_it_and_opens_nothing() {
        struct Feed(Vec<WindowRecord>, Arc<Notify>);
        impl WindowFeed for Feed {
            fn snapshot(&self) -> Vec<WindowRecord> {
                self.0.clone()
            }
            fn change_notify(&self) -> Arc<Notify> {
                Arc::clone(&self.1)
            }
        }
        #[derive(Default)]
        struct Calls {
            refreshed: Vec<(String, bool)>,
            opened: Vec<String>,
        }
        struct Surface(HashSet<String>, Arc<Mutex<Calls>>);
        impl NativeSurface for Surface {
            fn open_labels(&self, _: &str) -> HashSet<String> {
                self.0.clone()
            }
            fn open(&self, record: &WindowRecord) {
                self.1.lock().unwrap().opened.push(native_label(record));
            }
            fn refresh(&self, record: &WindowRecord, reload: bool) {
                self.1
                    .lock()
                    .unwrap()
                    .refreshed
                    .push((native_label(record), reload));
            }
            fn close(&self, _: &str) {}
        }
        let reloaded = rec("local", "w-1", WindowKind::Workspace);
        let other = rec("local", "w-2", WindowKind::Terminal);
        let missing = rec("local", "w-3", WindowKind::Terminal);
        let open = HashSet::from([native_label(&reloaded), native_label(&other)]);
        let view = Arc::new(WatcherViewState::default());
        assert!(view.request_reload(&native_label(&reloaded)));
        assert!(view.request_reload(&native_label(&missing)));
        let calls = Arc::new(Mutex::new(Calls::default()));
        let watcher = watch_loop(
            Some("local"),
            Feed(vec![reloaded, other, missing], Arc::new(Notify::new())),
            Surface(open, Arc::clone(&calls)),
            Arc::clone(&view),
            std::future::pending(),
        );
        tokio::pin!(watcher);
        assert!(futures::poll!(watcher.as_mut()).is_pending());
        let calls = calls.lock().unwrap();
        // The Reload's buffered wake runs one more pass, with no Reload left.
        let reloaded = calls
            .refreshed
            .iter()
            .filter(|(_, reload)| *reload)
            .map(|(label, _)| label.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            reloaded,
            ["local::w-1"],
            "the Reload reaches the window it names, once"
        );
        assert!(
            calls
                .refreshed
                .iter()
                .any(|(label, reload)| label == "local::w-2" && !reload),
            "the other open window is refreshed without the flag"
        );
        assert!(
            calls.opened.is_empty(),
            "a Reload never opens a window that is not open"
        );
    }

    #[test]
    fn view_state_bury_unbury_tracks_local_set() {
        let view = WatcherViewState::default();
        assert!(view.buried_snapshot().is_empty());
        view.bury("local::w-1");
        view.bury("local::w-2");
        assert_eq!(view.buried_snapshot().len(), 2);
        assert!(view.buried_snapshot().contains("local::w-1"));
        view.unbury("local::w-1");
        assert_eq!(
            view.buried_snapshot().into_iter().collect::<Vec<_>>(),
            vec!["local::w-2".to_string()]
        );
        assert!(view.is_buried("local::w-2"));
        assert!(!view.is_buried("local::w-1"));
    }
}
