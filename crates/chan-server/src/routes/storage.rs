//! POST /api/storage/reset.
//!
//! Drops the workspace's writer lock by replacing the active WorkspaceCell,
//! runs chan-workspace's `Library::reset_workspace` (which acquires the
//! per-workspace flock to verify exclusive access), then reopens the
//! workspace and re-attaches the watcher in a fresh cell. The frontend
//! reloads the window after a successful reset, so any in-flight
//! handler clones of the old `Arc<Workspace>` drain naturally.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::http::header::RETRY_AFTER;
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use chan_workspace::{ResetMode, ResetReport, Workspace};
use serde::{Deserialize, Serialize};

use crate::collab_sessions::RecoveryNotice;
use crate::doc_sessions::recovery::Unsettled;
use crate::error::{err, err_from, err_state};
use crate::extract::Json;
use crate::state::{AppState, WorkspaceCell};

use super::metadata::{
    close_workspace_sessions, drained, held_past_release, install_workspace_cell, let_go_of,
    let_the_cell_go, lock_still_held, on_the_pool, owe_a_reopen, reopen_released,
    unsaved_text_refusal, workspace_search_aggression, EditorFreeze, Keep, KeptDraft, Release,
    Reopen, WorkspaceCellInstallError, UNSETTLED_WHY,
};

/// Body of `POST /api/storage/reset`. Two modes mirror the chan-
/// core enum; the JSON tag is lowercased for the frontend's
/// `ResetMode` type.
#[derive(Deserialize)]
pub struct ResetBody {
    mode: ResetModeView,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum ResetModeView {
    /// Map -> chan-workspace ResetMode::State (keep the registry entry).
    Workspace,
    /// Map -> chan-workspace ResetMode::Everything.
    Everything,
}

impl From<ResetModeView> for ResetMode {
    fn from(m: ResetModeView) -> Self {
        match m {
            ResetModeView::Workspace => ResetMode::State,
            ResetModeView::Everything => ResetMode::Everything,
        }
    }
}

#[derive(Serialize)]
struct ResetResponse {
    removed_entries: usize,
}

/// The bound of each of the reset path's four waits, which it makes one
/// after another under the cell's write guard: for outstanding
/// `Arc<Workspace>` clones (in-flight handlers and MCP tool bodies, the
/// dropped indexer's detached tokio tasks) to drop, for the workspace's last
/// owner once the route has dropped its own reference, for the writer lock
/// that owner's drop releases, and for a reopen refused over the writer
/// lock, which that drop or another process holds.
/// Editor-side I/O is fast (markdown reads / writes), so the first wait
/// ends in milliseconds and the other three find nothing to wait for; each
/// lasts its whole bound only while its own rare state does, twenty seconds
/// in the worst case.
#[cfg(not(test))]
const RESET_DRAIN_DEADLINE: Duration = Duration::from_secs(5);
// Under test, 2 s: every test that waits a bound out waits this one, and a
// test whose route must end a wait by an event rather than run it out sets
// that wait past any host's cost (`metadata::TestWaitBounds`).
#[cfg(test)]
const RESET_DRAIN_DEADLINE: Duration = Duration::from_millis(2000);

pub async fn api_storage_reset(
    State(state): State<Arc<AppState>>,
    Json(body): Json<ResetBody>,
) -> Response {
    // settings_disabled is enforced by `tunnel_guard::settings_guard`
    // at the router layer; no per-handler gate.
    let mode: ResetMode = body.mode.into();
    if let Err(e) = state.try_workspace() {
        return err_state(&e);
    }
    // The reset runs on the runtime, its filesystem work (the wipe, the
    // reopen, the editors' writes) on the blocking pool: every wait it makes,
    // for the cell, a path's lock, the editors and the workspace's release,
    // takes no thread of the pool. It runs as a task of its own, so a request
    // dropped while the workspace is out of its cell leaves the swap to put
    // one back.
    let swap = super::run_to_end("reset", async move { perform_reset(&state, mode).await });
    match swap.await {
        Ok(Ok(report)) => Json(ResetResponse {
            removed_entries: report.removed_entries,
        })
        .into_response(),
        Ok(Err(e)) => err_from_reset(&e),
        Err(failed) => failed.into_response(),
    }
}

#[derive(Debug)]
enum ResetError {
    Busy,
    /// An Everything reset would wipe the recovery records of these paths,
    /// whose text did not reach their files, or which it cannot read or use;
    /// beside them, the drafts the refusal's reopen keeps the text of a gone
    /// file in.
    Unwritten(Unsettled, Vec<KeptDraft>),
    /// The guard at the wipe refused over records that reached the store
    /// after the scan, or that the scan could not see; beside it, the drafts
    /// the refusal's reopen keeps the text of a gone file in.
    Held(Box<chan_workspace::ChanError>, Vec<KeptDraft>),
    Core(chan_workspace::ChanError),
    Poisoned(&'static str),
}

impl From<WorkspaceCellInstallError> for ResetError {
    fn from(error: WorkspaceCellInstallError) -> Self {
        match error {
            WorkspaceCellInstallError::Poisoned(what) => Self::Poisoned(what),
        }
    }
}

fn err_from_reset(e: &ResetError) -> Response {
    match e {
        ResetError::Busy => {
            let mut response = err(
                StatusCode::CONFLICT,
                "workspace busy: in-flight requests still hold the workspace; \
                 retry in a moment"
                    .into(),
            );
            response
                .headers_mut()
                .insert(RETRY_AFTER, HeaderValue::from_static("1"));
            response
        }
        ResetError::Unwritten(unwritten, drafts) => unsaved_text_refusal(
            unwritten,
            drafts,
            UNSETTLED_WHY,
            "an Everything reset would wipe it, so nothing was reset",
        ),
        ResetError::Held(error, drafts) => {
            super::metadata::held_records_refusal(error, drafts, None)
        }
        ResetError::Core(c) => err_from(c),
        ResetError::Poisoned(what) => err(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("{what} poisoned"),
        ),
    }
}

/// Replace `state.workspace_cell` end-to-end. Holds the write lock the
/// entire time so handlers receive a nonblocking busy result throughout
/// the old-workspace to new-workspace transition, and do not observe the
/// `None` middle state of a swap that ends with a workspace in the cell.
///
/// One ending leaves the cell empty for a while: a reopen that fails past its
/// one retry, or that is still refused over the writer lock when its bound
/// runs out, returns its error with nothing to put back, and the tenant asks
/// for its workspace again on a timer until a reopen fills the cell
/// ([`owe_a_reopen`]). Handlers meanwhile answer that the workspace is being
/// reopened, 503 with `Retry-After`. A workspace no longer registered (an
/// Everything reset drops its row) is not asked for again, and handlers read
/// it as missing.
///
/// Drain protocol: we keep one strong `Arc<Workspace>` aside (`workspace_strong`)
/// after taking the cell out, then poll `Arc::strong_count` until only
/// our copy remains. Holding the write lock means no NEW handler can
/// reborrow the workspace from the cell, so a `strong_count > 1` deadline
/// expiry is a genuine "an MCP tool body / detached task is still pinning
/// the workspace".
///
/// The count does not see a weak reference, which an indexer task or a
/// chan-workspace check can upgrade after the count reads one. So once our
/// copy is dropped we wait for the workspace to be let go by whichever owner
/// lets it go last ([`held_past_release`]): within a bound of its own for
/// that owner, and within another, from the moment no owner is left, for the
/// drop that owner started to release the writer lock. Only then do we ask
/// chan-workspace for the reset.
///
/// On Busy we restore the workspace we started with as the cell (with
/// fresh watcher + indexer). This avoids reopening through chan-workspace,
/// which would race the lingering Arc on the per-workspace flock and fail
/// with `WorkspaceLocked`. A Busy after our copy is dropped has already
/// closed the workspace's sessions; a Busy before it has not, unless the
/// tenant has been told to stop by then: its task owner may abort the
/// flushers before they can read the cell again, so the route flushes and
/// closes the document and drawing sessions before it lets the cell go
/// ([`install_workspace_cell`]).
///
/// A workspace that no owner holds cannot be put back. When its lock is
/// still held at the end of that wait, chan-workspace refuses the reset, the
/// reopen waits for the lock within a bound of its own
/// ([`reopen_released`]), and the answer is Busy over the reopened
/// workspace. A lock that the wait saw free and that chan-workspace then
/// refuses the reset over is another process's, and the answer is that
/// refusal. The reopen waits its bound for that lock too, since only a
/// reopen that succeeds fills the cell: the refusal is answered over the
/// workspace reopened once the other process has let go, and a reset that
/// was done before that process took the lock answers success over it.
async fn perform_reset(
    state: &Arc<AppState>,
    mode: ResetMode,
) -> Result<chan_workspace::ResetReport, ResetError> {
    perform_reset_with(state, mode, Arc::new(LiveResetWorkspaceOps)).await
}

/// The two calls a reset makes to chan-workspace once it has let its
/// workspace go, so a test can stand in for either. Each runs on the
/// blocking pool.
trait ResetWorkspaceOps: Send + Sync + 'static {
    fn reset_workspace(
        &self,
        state: &AppState,
        mode: ResetMode,
    ) -> chan_workspace::Result<ResetReport>;

    fn open_workspace(&self, state: &AppState) -> chan_workspace::Result<Arc<Workspace>>;
}

struct LiveResetWorkspaceOps;

impl ResetWorkspaceOps for LiveResetWorkspaceOps {
    fn reset_workspace(
        &self,
        state: &AppState,
        mode: ResetMode,
    ) -> chan_workspace::Result<ResetReport> {
        state.library.reset_workspace(&state.workspace_root, mode)
    }

    fn open_workspace(&self, state: &AppState) -> chan_workspace::Result<Arc<Workspace>> {
        state.library.open_workspace(&state.workspace_root)
    }
}

async fn perform_reset_with(
    state: &Arc<AppState>,
    mode: ResetMode,
    ops: Arc<impl ResetWorkspaceOps>,
) -> Result<ResetReport, ResetError> {
    // Snapshot configuration before entering the destructive window. A
    // poisoned config lock is a server fault, but it must not also remove the
    // workspace cell.
    let search_aggression = workspace_search_aggression(state)?;
    let mut cell_guard = Arc::clone(&state.workspace_cell).write_owned().await;
    let Some(cell) = cell_guard.take() else {
        return Err(ResetError::Busy);
    };
    // Stop the watcher and the indexer first so neither keeps a Workspace
    // ref alive past our drop. The kept strong Arc is what the drain counts
    // against: whatever strong refs remain belong to in-flight handlers, MCP
    // tool bodies, or the detached tokio tasks the dropped Indexer struct
    // left behind.
    let workspace_strong = let_the_cell_go(cell).await;
    let drain_bound = RESET_DRAIN_DEADLINE;
    #[cfg(all(test, unix))]
    let drain_bound = super::metadata::test_wait_bound(
        &workspace_strong.paths().lock,
        super::metadata::RouteWait::Drain,
        drain_bound,
    );
    if !drained(&workspace_strong, drain_bound).await {
        // Outstanding clones never dropped. Restore the original
        // workspace Arc as the cell with a fresh watcher + indexer; the
        // caller retries the reset. Reusing `workspace_strong` instead
        // of reopening sidesteps chan-workspace's per-workspace flock (which
        // a lingering Arc still holds).
        install_workspace_cell(state, &mut cell_guard, workspace_strong, search_aggression).await;
        return Err(ResetError::Busy);
    }
    // From here to the end no push changes a document or a drawing: what the
    // closing flush below finds written stays written through the close.
    let _frozen = EditorFreeze::new(state);
    // Admission succeeded. Flush dirty authorities against the old workspace
    // and close sessions before releasing its writer lock. An Everything
    // reset wipes the recovery records and the drafts, so it first loads the
    // records the opens left, making no draft of one whose file is gone,
    // then flushes with every session open; text that is still not on disk
    // (a failed write, an unresolved conflict, a record no session holds or
    // that cannot be read or used, a record whose file is gone) refuses the
    // reset with nothing closed: the sessions keep their text and their
    // records, the terminals stay open, and the cell is restored, whose
    // reopen keeps a gone file's text as a draft and tells of it.
    let wipes_records = matches!(mode, ResetMode::Everything);
    let keep = if wipes_records {
        Keep::UnwrittenAndRecords
    } else {
        Keep::Nothing
    };
    let unwritten = close_workspace_sessions(state, &workspace_strong, "reset", keep).await;
    if wipes_records && !unwritten.is_empty() {
        install_workspace_cell(state, &mut cell_guard, workspace_strong, search_aggression).await;
        // The reopen kept the text of a refused path whose file is gone as a
        // draft: the refusal says where it is now.
        let drafts = kept_drafts(state, cell_guard.as_ref(), &unwritten.paths).await;
        return Err(ResetError::Unwritten(unwritten, drafts));
    }
    // Drop our reference, then wait for the workspace's last owner to let it
    // go, so chan-workspace's flock is released before `reset_workspace`
    // verifies exclusive access.
    let released = Arc::downgrade(&workspace_strong);
    let lock_dir = workspace_strong.paths().lock.clone();
    let_go_of(workspace_strong).await;
    let releasing = match held_past_release(&released, &lock_dir, RESET_DRAIN_DEADLINE).await {
        Release::Held(workspace) => {
            install_workspace_cell(state, &mut cell_guard, workspace, search_aggression).await;
            return Err(ResetError::Busy);
        }
        Release::LetGo => false,
        Release::LockNotFreed => true,
    };
    // Compute the wipe and restoration independently. Even a partial wipe
    // must run through open_workspace so its lazily-created skeleton is
    // repaired before the operation error is returned. A failed reopen is
    // itself one of the states this route has to recover from.
    let reset_result = {
        let (state, ops) = (Arc::clone(state), Arc::clone(&ops));
        on_the_pool("reset the workspace", move || {
            ops.reset_workspace(&state, mode)
        })
        .await
    };
    if wipes_records && reset_result.is_ok() {
        // The records and drafts the notices name are gone, whatever the
        // reopen finds: an Everything reset drops the workspace's row, so its
        // reopen fails.
        state.doc_sessions.clear_recovery_notices();
        state.scene_sessions.clear_recovery_notices();
    }
    let reopened = match reopen_released(RESET_DRAIN_DEADLINE, &lock_dir, || {
        let (state, ops) = (Arc::clone(state), Arc::clone(&ops));
        on_the_pool("reopen the workspace", move || ops.open_workspace(&state))
    })
    .await
    {
        Ok(reopened) => reopened,
        Err(error) => {
            let open: Reopen = Arc::new(move |state: &AppState| ops.open_workspace(state));
            owe_a_reopen(
                state,
                &error,
                RESET_DRAIN_DEADLINE,
                lock_dir,
                open,
                search_aggression,
            );
            return Err(ResetError::Core(error));
        }
    };
    install_workspace_cell(
        state,
        &mut cell_guard,
        reopened.workspace,
        search_aggression,
    )
    .await;

    match (reset_result, reopened.recovered_from) {
        // The lock this route gave up waiting for was still on its way out
        // when chan-workspace refused the reset over it, and is free again by
        // the reopen: nothing was reset, and a retry finds it free. A lock
        // refusal after the wait saw the lock free is another process's, and
        // answers as that. A lock the reopen waited for is in neither
        // answer: a reset that was done answers success over the workspace
        // it reopened.
        (Err(error), _) if releasing && lock_still_held(&error) => Err(ResetError::Busy),
        (Err(error), _) => Err(refused_at_wipe(state, cell_guard.as_ref(), error).await),
        (Ok(_), Some(error)) => Err(ResetError::Core(error)),
        (Ok(report), None) => Ok(report),
    }
}

/// The error of a reset chan-workspace refused. A refusal of the guard at
/// the wipe names, as the scan's refusal does, the drafts the reopen that
/// followed it keeps the text of a refused record whose file is gone in.
async fn refused_at_wipe(
    state: &Arc<AppState>,
    cell: Option<&WorkspaceCell>,
    error: chan_workspace::ChanError,
) -> ResetError {
    let paths = match &error {
        chan_workspace::ChanError::UnsavedRecoveryText {
            records,
            unreadable,
            ..
        } => crate::doc_sessions::recovery::held_paths(records, unreadable),
        _ => return ResetError::Core(error),
    };
    let drafts = kept_drafts(state, cell, &paths).await;
    ResetError::Held(Box::new(error), drafts)
}

/// The drafts the registries' notices say hold the text of `paths`, whose
/// files are gone, documents and drawings: those still at their names in the
/// workspace `cell` holds, looked at on the pool, or every one the notices
/// name where no cell is there to look in or the look failed.
async fn kept_drafts(
    state: &Arc<AppState>,
    cell: Option<&WorkspaceCell>,
    paths: &[String],
) -> Vec<KeptDraft> {
    let looked = match cell {
        Some(cell) => {
            let (state, workspace) = (Arc::clone(state), Arc::clone(&cell.workspace));
            super::run_blocking("look at recovered drafts", move || {
                let mut notices = state.doc_sessions.recovery_notices_on_disk(&workspace);
                notices.extend(state.scene_sessions.recovery_notices_on_disk(&workspace));
                notices
            })
            .await
            .ok()
        }
        None => None,
    };
    let notices = looked.unwrap_or_else(|| {
        let mut notices = state.doc_sessions.recovery_notices();
        notices.extend(state.scene_sessions.recovery_notices());
        notices
    });
    notices
        .into_iter()
        .filter_map(|notice| match notice {
            RecoveryNotice::Draft { path, draft, .. } if paths.contains(&path) => {
                Some(KeptDraft { path, draft })
            }
            _ => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    #[cfg(unix)]
    use std::time::Instant;

    use tempfile::TempDir;

    #[cfg(unix)]
    use crate::routes::metadata::another_processes_lock;
    use crate::routes::metadata::inject_test_watch_registration_failure;
    #[cfg(unix)]
    use crate::routes::metadata::install_test_session_close_gate;
    use crate::routes::metadata::on_test_cell_fill;
    #[cfg(unix)]
    use crate::routes::metadata::LetsGo;
    use crate::state::test_support::workspace_app_state;

    struct ResetTestState {
        _config: TempDir,
        _root: TempDir,
        state: Arc<AppState>,
    }

    struct FaultingResetWorkspaceOps {
        fail_reset: bool,
        open_failures_remaining: AtomicUsize,
        open_calls: AtomicUsize,
        /// Every open answers that the workspace is not registered.
        unregistered: bool,
    }

    impl FaultingResetWorkspaceOps {
        fn failing_reset() -> Arc<Self> {
            Arc::new(Self {
                fail_reset: true,
                open_failures_remaining: AtomicUsize::new(0),
                open_calls: AtomicUsize::new(0),
                unregistered: false,
            })
        }

        fn failing_open_once() -> Arc<Self> {
            Self::failing_open(1)
        }

        /// The first `failures` opens fail, the rest open the workspace.
        fn failing_open(failures: usize) -> Arc<Self> {
            Arc::new(Self {
                fail_reset: false,
                open_failures_remaining: AtomicUsize::new(failures),
                open_calls: AtomicUsize::new(0),
                unregistered: false,
            })
        }

        fn unregistered() -> Arc<Self> {
            Arc::new(Self {
                fail_reset: false,
                open_failures_remaining: AtomicUsize::new(0),
                open_calls: AtomicUsize::new(0),
                unregistered: true,
            })
        }
    }

    impl ResetWorkspaceOps for FaultingResetWorkspaceOps {
        fn reset_workspace(
            &self,
            state: &AppState,
            mode: ResetMode,
        ) -> chan_workspace::Result<ResetReport> {
            if self.fail_reset {
                return Err(chan_workspace::ChanError::Io(
                    "injected reset failure".into(),
                ));
            }
            state.library.reset_workspace(&state.workspace_root, mode)
        }

        fn open_workspace(&self, state: &AppState) -> chan_workspace::Result<Arc<Workspace>> {
            self.open_calls.fetch_add(1, Ordering::SeqCst);
            if self.unregistered {
                return Err(chan_workspace::ChanError::WorkspaceNotRegistered(
                    state.workspace_root.clone(),
                ));
            }
            let failures = self.open_failures_remaining.load(Ordering::SeqCst);
            if failures > 0 {
                self.open_failures_remaining
                    .store(failures - 1, Ordering::SeqCst);
                return Err(chan_workspace::ChanError::Io(
                    "injected open failure".into(),
                ));
            }
            state.library.open_workspace(&state.workspace_root)
        }
    }

    fn reset_test_state() -> ResetTestState {
        reset_test_state_stopped_by(None)
    }

    /// [`reset_test_state`] over the tenant stop signal `stopped`, when the
    /// test sends that signal itself.
    fn reset_test_state_stopped_by(
        stopped: Option<tokio::sync::watch::Receiver<bool>>,
    ) -> ResetTestState {
        let config = TempDir::new().expect("config tempdir");
        let root = TempDir::new().expect("workspace tempdir");
        let library =
            chan_workspace::Library::open_at(config.path().join("config.toml")).expect("library");
        library
            .register_workspace(root.path())
            .expect("register workspace");
        let workspace = library.open_workspace(root.path()).expect("workspace");
        let base = workspace_app_state(library, root.path().to_path_buf(), workspace);
        let shutdown_rx = stopped.unwrap_or_else(|| base.shutdown_rx.clone());
        let state = Arc::new(AppState {
            instance_id: "reset-test".to_string(),
            shutdown_rx,
            ..base
        });

        ResetTestState {
            _config: config,
            _root: root,
            state,
        }
    }

    #[test]
    fn err_from_reset_maps_poisoned_locks_to_500() {
        let response = err_from_reset(&ResetError::Poisoned("workspace cell lock"));
        let status = response.into_response().into_parts().0.status;

        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn busy_reset_preserves_live_sessions_and_success_flushes_then_closes() {
        check_busy_sessions_then_success(false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn busy_import_preserves_live_sessions_and_success_flushes_then_closes() {
        check_busy_sessions_then_success(true).await;
    }

    async fn session_operation(state: Arc<AppState>, archive: Option<&[u8]>) -> Response {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;
        if let Some(archive) = archive {
            let mut body = b"--import\r\nContent-Disposition: form-data; name=\"rescan\"\r\n\r\nfalse\r\n--import\r\nContent-Disposition: form-data; name=\"file\"; filename=\"metadata.tar.zst\"\r\n\r\n".to_vec();
            body.extend_from_slice(archive);
            body.extend_from_slice(b"\r\n--import--\r\n");
            axum::Router::new()
                .route(
                    "/import",
                    axum::routing::post(super::super::metadata::api_metadata_import),
                )
                .with_state(state)
                .oneshot(
                    Request::post("/import")
                        .header("content-type", "multipart/form-data; boundary=import")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap()
        } else {
            api_storage_reset(
                State(state),
                Json(ResetBody {
                    mode: ResetModeView::Workspace,
                }),
            )
            .await
        }
    }

    /// A runtime whose blocking pool has `threads` threads.
    fn runtime_with_pool(threads: usize) -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(threads)
            .enable_all()
            .build()
            .expect("runtime")
    }

    /// A reset and an import with a live document and drawing holding
    /// unwritten text end on a blocking pool of one thread: no thread of the
    /// pool waits for the record and file writes their close asks of the
    /// pool.
    #[test]
    fn a_reset_and_an_import_with_live_editors_end_on_a_pool_of_one() {
        for import in [false, true] {
            let runtime = runtime_with_pool(1);
            let test = runtime.block_on(async { reset_test_state() });
            let state = test.state.clone();
            let answered = runtime.block_on(async {
                let workspace = state.try_workspace().unwrap();
                workspace.write_text("live.md", "original").unwrap();
                workspace
                    .write_text(
                        "board.excalidraw",
                        r#"{"type":"excalidraw","version":2,"source":"t","elements":[],"appState":{},"files":{}}"#,
                    )
                    .unwrap();
                let archive = import.then(|| {
                    let dir = tempfile::tempdir().unwrap();
                    let path = dir.path().join("metadata.tar.zst");
                    state
                        .library
                        .export_metadata_archive(
                            &state.workspace_root,
                            &path,
                            chan_workspace::MetadataExportOptions {
                                chan_version: "test".into(),
                            },
                        )
                        .unwrap();
                    std::fs::read(path).unwrap()
                });
                let mut doc = state
                    .doc_sessions
                    .attach(&workspace, "live.md", "w1", None)
                    .await
                    .unwrap();
                let _doc_frames = doc.take_frames();
                doc.session().apply_replace("writer", "dirty content").unwrap();
                let mut canvas = state
                    .scene_sessions
                    .attach(&workspace, "board.excalidraw", "w1")
                    .await
                    .unwrap();
                let _canvas_frames = canvas.take_frames();
                canvas
                    .push(
                        vec![serde_json::json!({
                            "id": "x", "type": "rectangle", "version": 1, "versionNonce": 1,
                            "index": "a1", "isDeleted": false,
                        })],
                        None,
                        None,
                    )
                    .unwrap();
                drop(workspace);
                let answer = tokio::time::timeout(
                    Duration::from_secs(20),
                    session_operation(state.clone(), archive.as_deref()),
                )
                .await
                .map(|response| response.status());
                drop((doc, canvas));
                answer
            });
            runtime.shutdown_background();
            let answered = answered.unwrap_or_else(|_| {
                panic!(
                    "the {} with live editors did not end on a blocking pool of one",
                    if import { "import" } else { "reset" }
                )
            });
            assert!(
                matches!(answered, StatusCode::OK | StatusCode::CONFLICT),
                "the {} answered {answered}",
                if import { "import" } else { "reset" }
            );
        }
    }

    /// A reset or an import whose request is dropped while it swaps the
    /// workspace (the page's own deadline, a closed tab, a tunnel substream
    /// that ended) runs to its end: the cell is filled again, the text a
    /// live session held reached its file, and the next save is answered.
    /// A swap cut short at the drop would leave the tenant with no
    /// workspace, every request answered with a permanent 500, until the
    /// process restarts.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reset_or_an_import_whose_request_is_dropped_mid_swap_runs_to_its_end() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;
        for import in [false, true] {
            let test = reset_test_state();
            let state = test.state.clone();
            let workspace = state.try_workspace().unwrap();
            workspace.write_text("live.md", "original").unwrap();
            let archive = import.then(|| {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("metadata.tar.zst");
                state
                    .library
                    .export_metadata_archive(
                        &state.workspace_root,
                        &path,
                        chan_workspace::MetadataExportOptions {
                            chan_version: "test".into(),
                        },
                    )
                    .unwrap();
                std::fs::read(path).unwrap()
            });
            let mut doc = state
                .doc_sessions
                .attach(&workspace, "live.md", "w1", None)
                .await
                .unwrap();
            let frames = doc.take_frames();
            doc.session()
                .apply_replace("writer", "dirty content")
                .unwrap();
            // An outside reference keeps the swap at its first wait, with the
            // workspace out of its cell, when the request is dropped.
            let route = {
                let state = state.clone();
                tokio::spawn(async move { session_operation(state, archive.as_deref()).await })
            };
            tokio::time::sleep(Duration::from_millis(300)).await;
            route.abort();
            let _ = route.await;
            drop(workspace);
            drop((doc, frames));
            let filled = tokio::time::timeout(Duration::from_secs(20), async {
                loop {
                    match state.try_workspace() {
                        Ok(workspace) => break workspace,
                        Err(_) => tokio::time::sleep(Duration::from_millis(25)).await,
                    }
                }
            })
            .await;
            let Ok(filled) = filled else {
                panic!(
                    "the {} whose request was dropped left the tenant with no workspace: {:?}",
                    if import { "import" } else { "reset" },
                    state.try_workspace().map(drop)
                );
            };
            let kept = filled.read_text("live.md").unwrap();
            drop(filled);
            let saved = crate::router(state.clone())
                .oneshot(
                    Request::builder()
                        .method("PUT")
                        .uri("/api/fs/live.md")
                        .header("content-type", "text/plain; charset=utf-8")
                        .body(Body::from("saved"))
                        .unwrap(),
                )
                .await
                .unwrap()
                .status();
            assert_eq!(
                (kept.as_str(), saved),
                ("dirty content", StatusCode::OK),
                "(the live text in its file, the next save's answer) after the {} whose \
                 request was dropped",
                if import { "import" } else { "reset" }
            );
        }
    }

    /// A reset that finds the workspace still held fills the cell again and
    /// loads the records no session holds without a thread of the blocking
    /// pool waiting for a path's lock: on a pool of one thread, beside an
    /// attach of a path whose record is not loaded, which holds the path's
    /// lock until its read, held until the reload waits for that path, gets
    /// the one thread, the reset answers busy and the attach builds its
    /// session from the record, which the reload, finding the path taken
    /// once it has its lock, leaves as the path's session. Documents and
    /// drawings.
    #[cfg(unix)]
    #[test]
    fn a_busy_reset_beside_an_attach_of_an_unloaded_record_ends_on_a_pool_of_one() {
        for drawing in [false, true] {
            let runtime = runtime_with_pool(1);
            let test = runtime.block_on(async { reset_test_state() });
            let state = test.state.clone();
            let outcome = runtime.block_on(async {
                let workspace = state.try_workspace().unwrap();
                let path = if drawing {
                    workspace
                        .write_text(
                            "b.excalidraw",
                            r#"{"type":"excalidraw","version":2,"source":"t","elements":[],"appState":{},"files":{}}"#,
                        )
                        .unwrap();
                    let before = Arc::new(crate::scene_sessions::SceneRegistry::new());
                    let mut canvas = before.attach(&workspace, "b.excalidraw", "w0").await.unwrap();
                    let _frames = canvas.take_frames();
                    canvas
                        .push(
                            vec![serde_json::json!({
                                "id": "saved-in-record", "type": "rectangle", "version": 1,
                                "versionNonce": 1, "index": "a1", "isDeleted": false,
                            })],
                            None,
                            None,
                        )
                        .unwrap();
                    before
                        .flush_pass(&workspace, &crate::self_writes::SelfWrites::new())
                        .await;
                    "b.excalidraw"
                } else {
                    workspace.write_text("a.md", "base").unwrap();
                    crate::doc_sessions::leave_dirty_record_in(
                        &workspace,
                        "a.md",
                        serde_json::json!([4, [0, " saved-in-record"]]),
                    )
                    .await;
                    "a.md"
                };
                assert!(
                    state.doc_sessions.get(path).is_none() && state.scene_sessions.get(path).is_none(),
                    "fixture: no session holds the record"
                );
                // A short first wait, so the reload comes well before the
                // attach is let go to read.
                super::super::metadata::set_test_wait_bounds(
                    &workspace.paths().lock,
                    super::super::metadata::TestWaitBounds {
                        drain: Some(Duration::from_millis(200)),
                        ..Default::default()
                    },
                );
                let (entered_tx, entered) = tokio::sync::oneshot::channel();
                let (release_read, release_rx) = tokio::sync::oneshot::channel();
                let gate = crate::doc_sessions::RecordGate {
                    entered: entered_tx,
                    release: release_rx,
                };
                if drawing {
                    state.scene_sessions.test_hold_next_read(gate);
                } else {
                    state.doc_sessions.test_hold_next_read(gate);
                }
                // The reset takes the pool's thread first and waits for the
                // workspace's clones to drain: this one outlives its wait.
                let held = Arc::clone(&workspace);
                let reset_task = {
                    let state = state.clone();
                    tokio::spawn(async move { reset(&state, ResetModeView::Workspace).await.0 })
                };
                tokio::time::sleep(Duration::from_millis(100)).await;
                // The attach answers its session's text and the session it
                // built, by address.
                let attach_task = {
                    let state = state.clone();
                    tokio::spawn(async move {
                        if drawing {
                            state
                                .scene_sessions
                                .attach(&workspace, path, "w1")
                                .await
                                .map(|handle| {
                                    (
                                        handle.session().http_read_view().content,
                                        Arc::as_ptr(handle.session()) as usize,
                                    )
                                })
                                .map_err(|error| error.to_string())
                        } else {
                            state
                                .doc_sessions
                                .attach(&workspace, path, "w1", None)
                                .await
                                .map(|handle| {
                                    (
                                        handle.session().http_read_view().content,
                                        Arc::as_ptr(handle.session()) as usize,
                                    )
                                })
                                .map_err(|error| error.to_string())
                        }
                    })
                };
                tokio::time::timeout(Duration::from_secs(10), entered)
                    .await
                    .expect("fixture: the attach holds the path before its read")
                    .unwrap();
                // The reset's first wait has run out and its reload of the
                // records waits for the path the attach holds.
                tokio::time::sleep(Duration::from_millis(1500)).await;
                let _ = release_read.send(());
                let outcome = tokio::time::timeout(Duration::from_secs(20), async {
                    (reset_task.await.unwrap(), attach_task.await.unwrap())
                })
                .await;
                drop(held);
                // The session the registry holds for the path once both ended.
                let holds = if drawing {
                    state
                        .scene_sessions
                        .get(path)
                        .map(|session| Arc::as_ptr(&session) as usize)
                } else {
                    state
                        .doc_sessions
                        .get(path)
                        .map(|session| Arc::as_ptr(&session) as usize)
                };
                outcome.map(|(reset, attached)| (reset, attached, holds))
            });
            runtime.shutdown_background();
            let (reset_status, attached, holds) = outcome.unwrap_or_else(|_| {
                panic!(
                    "a busy reset beside an attach of an unloaded {} record did not end on a \
                     blocking pool of one",
                    if drawing { "drawing" } else { "document" }
                )
            });
            assert_eq!(
                reset_status,
                StatusCode::CONFLICT,
                "fixture: the reset was busy"
            );
            assert!(
                attached
                    .as_ref()
                    .is_ok_and(|(text, _)| text.contains("saved-in-record")),
                "the attach answered {attached:?}"
            );
            assert_eq!(
                holds,
                attached.as_ref().ok().map(|(_, session)| *session),
                "the registry holds the session the attach built, not one the reload built \
                 over it"
            );
        }
    }

    async fn check_busy_sessions_then_success(import: bool) {
        use crate::terminal_sessions::{CreateOptions, SessionEvent};
        let test = reset_test_state();
        let state = test.state.clone();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("live.md", "original").unwrap();
        let archive_dir = tempfile::tempdir().unwrap();
        let archive = if import {
            let path = archive_dir.path().join("metadata.tar.zst");
            state
                .library
                .export_metadata_archive(
                    &state.workspace_root,
                    &path,
                    chan_workspace::MetadataExportOptions {
                        chan_version: "test".into(),
                    },
                )
                .unwrap();
            Some(std::fs::read(path).unwrap())
        } else {
            None
        };
        let mut doc = state
            .doc_sessions
            .attach(&workspace, "live.md", "window", None)
            .await
            .unwrap();
        let mut frames = doc.take_frames();
        doc.session()
            .apply_replace("writer", "dirty content")
            .unwrap();
        let mut terminal = state
            .terminal_sessions
            .create(CreateOptions {
                size: portable_pty::PtySize {
                    rows: 24,
                    cols: 80,
                    pixel_width: 0,
                    pixel_height: 0,
                },
                tab_name: Some("live".into()),
                tab_group: None,
                window_id: None,
                mcp_env: false,
                cwd: None,
                command: None,
                env: Default::default(),
                profile: None,
            })
            .unwrap();
        assert!(!state.terminal_sessions.live_child_pids().is_empty());
        let busy = tokio::time::timeout(
            Duration::from_secs(15),
            session_operation(state.clone(), archive.as_deref()),
        )
        .await
        .unwrap();
        let doc_open = state.doc_sessions.get("live.md").is_some();
        let terminal_open = state
            .terminal_sessions
            .roster()
            .iter()
            .any(|entry| entry.id == terminal.id());
        let mut doc_closed = false;
        while let Ok(frame) = frames.try_recv() {
            let frame: serde_json::Value = serde_json::from_str(&frame).unwrap();
            doc_closed |= frame["type"] == "closed";
        }
        let mut terminal_closed = false;
        while let Ok(event) = terminal.rx.try_recv() {
            terminal_closed |= matches!(event, SessionEvent::Closed(_) | SessionEvent::Exit(_));
        }
        eprintln!("import={import}, status={}, doc_open={doc_open}, terminal_open={terminal_open}, doc_closed={doc_closed}, terminal_closed={terminal_closed}", busy.status());
        assert_eq!(busy.status(), StatusCode::CONFLICT);
        assert!(doc_open && terminal_open && !doc_closed && !terminal_closed);
        assert!(Arc::ptr_eq(&workspace, &state.try_workspace().unwrap()));
        let old_workspace = Arc::downgrade(&workspace);
        drop(workspace);
        let mut success = session_operation(state.clone(), archive.as_deref()).await;
        for _ in 0..10 {
            if success.status() == StatusCode::OK {
                break;
            }
            assert_eq!(success.status(), StatusCode::CONFLICT);
            tokio::time::sleep(Duration::from_millis(50)).await;
            success = session_operation(state.clone(), archive.as_deref()).await;
        }
        assert_eq!(success.status(), StatusCode::OK);
        assert!(state.doc_sessions.get("live.md").is_none());
        assert!(state.terminal_sessions.roster().is_empty());
        assert!(old_workspace.upgrade().is_none());
        assert_eq!(
            state.try_workspace().unwrap().read_text("live.md").unwrap(),
            "dirty content"
        );
        assert!(matches!(
            doc.push(1, None, Vec::new()),
            Err(crate::doc_sessions::PushError::Closed)
        ));
        assert!(std::iter::from_fn(|| frames.try_recv().ok()).any(|frame| {
            let frame: serde_json::Value = serde_json::from_str(&frame).unwrap();
            frame["type"] == "closed" && frame["reason"] == if import { "import" } else { "reset" }
        }));
        assert!(
            std::iter::from_fn(|| terminal.rx.try_recv().ok()).any(|event| {
                matches!(
                    event,
                    SessionEvent::Closed(crate::terminal_sessions::CloseReason::Workspace)
                )
            })
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reset_whose_first_wait_ends_busy_at_a_stop_flushes_a_document() {
        check_a_busy_first_wait_at_a_stop_flushes(false, false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reset_whose_first_wait_ends_busy_at_a_stop_flushes_a_drawing() {
        check_a_busy_first_wait_at_a_stop_flushes(false, true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_import_whose_first_wait_ends_busy_at_a_stop_flushes_a_document() {
        check_a_busy_first_wait_at_a_stop_flushes(true, false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_import_whose_first_wait_ends_busy_at_a_stop_flushes_a_drawing() {
        check_a_busy_first_wait_at_a_stop_flushes(true, true).await;
    }

    // The route reads the stop signal after it has filled the cell: a stop
    // that lands inside the fill is still read, and the route flushes. Read
    // before the fill, that stop would be missed, and with no flusher left
    // to see the cell again the edit would stay unflushed. No clock decides
    // it: the seam sends the stop from inside the fill.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reset_whose_first_wait_ends_busy_reads_a_stop_sent_inside_its_fill() {
        check_a_busy_first_wait_flushes_at_a_stop(StopSent::InsideTheFill, false, false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_import_whose_first_wait_ends_busy_reads_a_stop_sent_inside_its_fill() {
        check_a_busy_first_wait_flushes_at_a_stop(StopSent::InsideTheFill, true, false).await;
    }

    /// When the stop is sent to a route whose first wait ends busy.
    #[derive(Clone, Copy)]
    enum StopSent {
        /// Before the route starts.
        BeforeTheRoute,
        /// From inside the route's fill of the cell, which comes before
        /// its read of the signal.
        InsideTheFill,
    }

    async fn check_a_busy_first_wait_at_a_stop_flushes(import: bool, drawing: bool) {
        check_a_busy_first_wait_flushes_at_a_stop(StopSent::BeforeTheRoute, import, drawing).await;
    }

    /// A tenant told to stop aborts a flusher that has not ended by the end
    /// of its shutdown grace, and a route whose first wait begins as the
    /// stop lands holds the cell for as long as that grace lasts. No flusher
    /// runs here, as after that abort, and no clock decides the outcome:
    /// what is on disk is what the route flushed before it let the cell go.
    async fn check_a_busy_first_wait_flushes_at_a_stop(
        stop_sent: StopSent,
        import: bool,
        drawing: bool,
    ) {
        use crate::terminal_sessions::{CreateOptions, SessionEvent};
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let test = reset_test_state_stopped_by(Some(stopped));
        let state = test.state.clone();
        // This reference is the owner that keeps the route's first wait busy.
        let workspace = state.try_workspace().unwrap();
        let archive_dir = tempfile::tempdir().unwrap();
        let archive = import.then(|| {
            let path = archive_dir.path().join("metadata.tar.zst");
            state
                .library
                .export_metadata_archive(
                    &state.workspace_root,
                    &path,
                    chan_workspace::MetadataExportOptions {
                        chan_version: "test".into(),
                    },
                )
                .unwrap();
            std::fs::read(path).unwrap()
        });
        let path = if drawing {
            "live.excalidraw"
        } else {
            "live.md"
        };
        // The edit, in a session that nothing has flushed. The attachment
        // stays for the whole operation, as a tab's does.
        let (_attachment, mut frames): (Box<dyn std::any::Any>, _) = if drawing {
            workspace
                .write_text(
                    path,
                    r#"{"type":"excalidraw","version":2,"source":"t","elements":[],"appState":{},"files":{}}"#,
                )
                .unwrap();
            let mut handle = state
                .scene_sessions
                .attach(&workspace, path, "window")
                .await
                .unwrap();
            let frames = handle.take_frames();
            handle
                .push(
                    vec![serde_json::json!({
                        "id": "unflushed", "version": 1, "versionNonce": 10, "index": "a1"
                    })],
                    None,
                    None,
                )
                .unwrap();
            (Box::new(handle), frames)
        } else {
            workspace.write_text(path, "original").unwrap();
            let mut handle = state
                .doc_sessions
                .attach(&workspace, path, "window", None)
                .await
                .unwrap();
            let frames = handle.take_frames();
            handle
                .session()
                .apply_replace("writer", "unflushed")
                .unwrap();
            (Box::new(handle), frames)
        };
        let mut terminal = state
            .terminal_sessions
            .create(CreateOptions {
                size: portable_pty::PtySize {
                    rows: 24,
                    cols: 80,
                    pixel_width: 0,
                    pixel_height: 0,
                },
                tab_name: Some("live".into()),
                tab_group: None,
                window_id: None,
                mcp_env: false,
                cwd: None,
                command: None,
                env: Default::default(),
                profile: None,
            })
            .unwrap();

        match stop_sent {
            StopSent::BeforeTheRoute => stop.send(true).expect("the tenant's state listens"),
            StopSent::InsideTheFill => on_test_cell_fill(&state.workspace_root, move || {
                stop.send(true).expect("the tenant's state listens");
            }),
        }
        let busy = tokio::time::timeout(
            Duration::from_secs(15),
            session_operation(state.clone(), archive.as_deref()),
        )
        .await
        .unwrap();

        assert_eq!(busy.status(), StatusCode::CONFLICT);
        let on_disk = workspace.read_text(path).unwrap();
        assert!(
            on_disk.contains("unflushed"),
            "a route whose first wait ended busy at a stop let the cell go with an \
             edit unflushed: {path} reads {on_disk:?}"
        );
        let session_open = if drawing {
            state.scene_sessions.get(path).is_some()
        } else {
            state.doc_sessions.get(path).is_some()
        };
        assert!(
            !session_open,
            "the route flushed a session at a stop and left it open"
        );
        // The stop is the process's exit: the close lets the attachment go,
        // its outbox ending after the session's last frame, and tells it no
        // `closed`, so its page dials again once the server is back.
        let mut told_closed = false;
        let let_go = loop {
            match frames.try_recv() {
                Ok(frame) => {
                    let frame: serde_json::Value = serde_json::from_str(&frame).unwrap();
                    told_closed |= frame["type"] == "closed";
                }
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => break true,
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break false,
            }
        };
        assert!(
            let_go && !told_closed,
            "the session's attachment at a stop: let go {let_go}, told `closed` {told_closed}"
        );
        assert!(
            state
                .terminal_sessions
                .roster()
                .iter()
                .any(|entry| entry.id == terminal.id()),
            "a busy route closed a terminal at a stop"
        );
        assert!(
            !std::iter::from_fn(|| terminal.rx.try_recv().ok())
                .any(|event| matches!(event, SessionEvent::Closed(_) | SessionEvent::Exit(_))),
            "a busy route told a terminal that it closed at a stop"
        );
        assert!(
            Arc::ptr_eq(&workspace, &state.try_workspace().unwrap()),
            "a busy route did not put back the workspace it started with"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn perform_reset_answers_busy_when_the_cell_is_already_taken() {
        let test = reset_test_state();
        test.state
            .workspace_cell
            .try_write()
            .expect("workspace cell lock")
            .take()
            .expect("workspace cell");

        let error = perform_reset(&test.state, ResetMode::State)
            .await
            .expect_err("reset must be busy");

        assert!(matches!(error, ResetError::Busy));
        let response = err_from_reset(&error);
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(response.headers().get(RETRY_AFTER).unwrap(), "1");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn poisoned_server_config_does_not_remove_the_workspace_cell() {
        let test = reset_test_state();
        let state = test.state.clone();
        let original = state.try_workspace().expect("workspace");
        let poison_state = state.clone();
        let _ = std::thread::spawn(move || {
            let _guard = poison_state.server_config.lock().expect("server config");
            panic!("poison server config");
        })
        .join();

        let result = perform_reset(&state, ResetMode::State).await;

        assert!(matches!(
            result,
            Err(ResetError::Poisoned("server config lock"))
        ));
        let restored = state.try_workspace().expect("workspace remains installed");
        assert!(Arc::ptr_eq(&original, &restored));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn poisoned_server_config_does_not_remove_a_busy_workspace_cell() {
        let test = reset_test_state();
        let state = test.state.clone();
        let external = state.try_workspace().expect("external workspace holder");
        let poison_state = state.clone();
        let _ = std::thread::spawn(move || {
            let _guard = poison_state.server_config.lock().expect("server config");
            panic!("poison server config");
        })
        .join();

        let result = perform_reset(&state, ResetMode::State).await;

        assert!(matches!(
            result,
            Err(ResetError::Poisoned("server config lock"))
        ));
        let restored = state.try_workspace().expect("workspace remains installed");
        assert!(Arc::ptr_eq(&external, &restored));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reset_failure_reopens_and_reinstalls_the_workspace() {
        let test = reset_test_state();

        let result = perform_reset_with(
            &test.state,
            ResetMode::State,
            FaultingResetWorkspaceOps::failing_reset(),
        )
        .await;

        assert!(matches!(
            result,
            Err(ResetError::Core(chan_workspace::ChanError::Io(message)))
                if message == "injected reset failure"
        ));
        test.state
            .try_workspace()
            .expect("failed reset must reinstall the workspace");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn transient_open_failure_retries_and_reinstalls_the_workspace() {
        let test = reset_test_state();
        let ops = FaultingResetWorkspaceOps::failing_open_once();

        let result = perform_reset_with(&test.state, ResetMode::State, Arc::clone(&ops)).await;

        assert!(matches!(
            result,
            Err(ResetError::Core(chan_workspace::ChanError::Io(message)))
                if message == "injected open failure"
        ));
        assert_eq!(ops.open_failures_remaining.load(Ordering::SeqCst), 0);
        assert_eq!(ops.open_calls.load(Ordering::SeqCst), 2);
        test.state
            .try_workspace()
            .expect("reopen recovery must reinstall the workspace");
    }

    /// A reopen that fails past its retry, with the old workspace let go,
    /// leaves the cell empty for a while, not until the process restarts:
    /// requests answer a retryable 503 meanwhile, and the tenant asks for
    /// its workspace again on a timer until a reopen fills the cell, here at
    /// the second ask after the reset's own two.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reopen_that_fails_past_its_retry_is_asked_again_until_it_fills_the_cell() {
        let test = reset_test_state();
        let ops = FaultingResetWorkspaceOps::failing_open(3);

        let result = perform_reset_with(&test.state, ResetMode::State, Arc::clone(&ops)).await;

        assert!(
            matches!(
                &result,
                Err(ResetError::Core(chan_workspace::ChanError::Io(message)))
                    if message == "injected open failure"
            ),
            "{:?}",
            result.as_ref().err()
        );
        let meanwhile = err_state(
            &test
                .state
                .try_workspace()
                .expect_err("both of the reset's reopens failed"),
        );
        let answered = (
            meanwhile.status(),
            meanwhile.headers().get(RETRY_AFTER).is_some(),
        );
        let filled = tokio::time::timeout(Duration::from_secs(20), async {
            while test.state.try_workspace().is_err() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .is_ok();
        assert_eq!(
            (answered, filled, ops.open_calls.load(Ordering::SeqCst)),
            ((StatusCode::SERVICE_UNAVAILABLE, true), true, 4),
            "((the answer meanwhile, Retry-After), the cell filled, opens asked)"
        );
    }

    /// A reopen refused because the workspace is no longer registered (an
    /// Everything reset dropped its row, or another process forgot it) is
    /// not asked again: no later reopen can fill the cell, and a request
    /// answers the missing workspace as the server fault it is.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reopen_of_a_workspace_no_longer_registered_is_not_asked_again() {
        let test = reset_test_state();
        let ops = FaultingResetWorkspaceOps::unregistered();

        let result = perform_reset_with(&test.state, ResetMode::State, Arc::clone(&ops)).await;
        // Past several of a retry's waits.
        tokio::time::sleep(Duration::from_secs(2)).await;

        assert!(
            matches!(
                &result,
                Err(ResetError::Core(
                    chan_workspace::ChanError::WorkspaceNotRegistered(_)
                ))
            ),
            "{:?}",
            result.as_ref().err()
        );
        let response = err_state(
            &test
                .state
                .try_workspace()
                .expect_err("no workspace fills the cell"),
        );
        assert_eq!(
            (
                response.status(),
                response.headers().get(RETRY_AFTER).is_none(),
                ops.open_calls.load(Ordering::SeqCst)
            ),
            (StatusCode::INTERNAL_SERVER_ERROR, true, 2),
            "(the answer, no Retry-After, opens asked)"
        );
    }

    /// A swap that ends after its tenant was told to stop fills the cell
    /// with editors no flusher will close: the tenant's task owner aborts the
    /// flushers at the end of their grace, which a swap can outlast. So the
    /// fill reads the stop once the cell is filled and closes the editors as
    /// a stopped flusher would: the session it loaded from a record is
    /// written to its file and closed. With no stop the fill leaves that
    /// session to the flushers. A reset and an import, each done.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_swap_that_ends_after_its_tenants_stop_closes_the_editors_it_fills() {
        for import in [false, true] {
            for stopped in [false, true] {
                let (stop, stop_rx) = tokio::sync::watch::channel(false);
                let test = reset_test_state_stopped_by(Some(stop_rx));
                let state = test.state.clone();
                let archive_dir = tempfile::tempdir().unwrap();
                let archive = {
                    let workspace = state.try_workspace().unwrap();
                    workspace.write_text("a.md", "base").unwrap();
                    crate::doc_sessions::leave_dirty_record_in(
                        &workspace,
                        "a.md",
                        serde_json::json!([4, [0, " recovered"]]),
                    )
                    .await;
                    import.then(|| {
                        let path = archive_dir.path().join("metadata.tar.zst");
                        state
                            .library
                            .export_metadata_archive(
                                &state.workspace_root,
                                &path,
                                chan_workspace::MetadataExportOptions {
                                    chan_version: "test".into(),
                                },
                            )
                            .unwrap();
                        std::fs::read(path).unwrap()
                    })
                };
                if stopped {
                    stop.send(true).unwrap();
                }
                let status = session_operation(state.clone(), archive.as_deref())
                    .await
                    .status();
                let loaded = state.doc_sessions.get("a.md").is_some();
                let on_disk = state.try_workspace().unwrap().read_text("a.md").unwrap();
                assert_eq!(
                    (status, loaded, on_disk.as_str()),
                    (
                        StatusCode::OK,
                        !stopped,
                        if stopped { "base recovered" } else { "base" }
                    ),
                    "(the answer, the record's session loaded, the file) after {} {} a stop",
                    if import { "an import" } else { "a reset" },
                    if stopped {
                        "that ended after"
                    } else {
                        "with no"
                    }
                );
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn handler_reports_a_missing_cell_as_a_permanent_fault() {
        let test = reset_test_state();
        test.state
            .workspace_cell
            .try_write()
            .expect("workspace cell lock")
            .take()
            .expect("workspace cell");

        let response = api_storage_reset(
            State(test.state),
            Json(ResetBody {
                mode: ResetModeView::Workspace,
            }),
        )
        .await;

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(response.headers().get(RETRY_AFTER).is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn watcher_failure_keeps_a_successful_reset_serving() {
        let test = reset_test_state();
        inject_test_watch_registration_failure(&test.state.workspace_root);

        let result = perform_reset(&test.state, ResetMode::State).await;

        assert!(result.is_ok());
        test.state
            .try_workspace()
            .expect("watcher failure must keep the workspace serving");
        let cell = test
            .state
            .workspace_cell
            .try_read()
            .expect("workspace cell lock");
        assert!(cell
            .as_ref()
            .expect("workspace cell")
            .watch_handle
            .is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn watcher_failure_keeps_a_busy_reset_serving() {
        let test = reset_test_state();
        let external = test
            .state
            .try_workspace()
            .expect("external workspace holder");
        inject_test_watch_registration_failure(&test.state.workspace_root);

        let result = perform_reset(&test.state, ResetMode::State).await;

        assert!(matches!(result, Err(ResetError::Busy)));
        let restored = test
            .state
            .try_workspace()
            .expect("watcher failure must restore the busy workspace");
        assert!(Arc::ptr_eq(&external, &restored));
        drop(restored);
        let cell = test
            .state
            .workspace_cell
            .try_read()
            .expect("workspace cell lock");
        assert!(cell
            .as_ref()
            .expect("workspace cell")
            .watch_handle
            .is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn handler_reset_completes_without_an_external_workspace_holder() {
        let test = reset_test_state();

        let response = api_storage_reset(
            State(test.state),
            Json(ResetBody {
                mode: ResetModeView::Workspace,
            }),
        )
        .await;

        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn handler_reset_restores_busy_cell_and_succeeds_after_holder_drops() {
        let test = reset_test_state();
        let state = test.state.clone();
        let external = state.try_workspace().expect("external workspace holder");
        let old_workspace = Arc::downgrade(&external);

        let busy = api_storage_reset(
            State(state.clone()),
            Json(ResetBody {
                mode: ResetModeView::Workspace,
            }),
        )
        .await;

        assert_eq!(busy.status(), StatusCode::CONFLICT);
        assert_eq!(busy.headers().get(RETRY_AFTER).unwrap(), "1");
        let restored = state.try_workspace().expect("restored workspace");
        assert!(Arc::ptr_eq(&external, &restored));
        drop(restored);
        drop(external);

        // Restoring the busy cell planted a fresh indexer, and its detached
        // tokio tasks hold workspace clones until they wind down. A retry
        // that lands inside that window drains out and answers Busy again,
        // which is the documented contract the `Retry-After` above states.
        // Retry like a client instead of assuming one attempt is enough.
        let mut success = api_storage_reset(
            State(state.clone()),
            Json(ResetBody {
                mode: ResetModeView::Workspace,
            }),
        )
        .await;
        for _ in 0..10 {
            if success.status() == StatusCode::OK {
                break;
            }
            assert_eq!(success.status(), StatusCode::CONFLICT);
            tokio::time::sleep(Duration::from_millis(50)).await;
            success = api_storage_reset(
                State(state.clone()),
                Json(ResetBody {
                    mode: ResetModeView::Workspace,
                }),
            )
            .await;
        }

        assert_eq!(success.status(), StatusCode::OK);
        assert!(
            old_workspace.upgrade().is_none(),
            "the successful retry must replace the old workspace generation"
        );
        state.try_workspace().expect("new workspace generation");
    }

    /// How long a reference upgraded beside a route's drop is kept once the
    /// route has dropped its own and waits for the workspace's last owner.
    /// That wait is lengthened past any host's cost for the fixtures that
    /// let go, so this is well inside it however loaded the host is.
    #[cfg(unix)]
    const LATE_REFERENCE_HOLD: Duration = Duration::from_millis(150);

    /// The bound of each route wait that a late-owner fixture expects to
    /// end by an event rather than run out: far past what a loaded host
    /// takes, so the wait that does run out is only the one the fixture
    /// keeps at the route's own bound.
    #[cfg(unix)]
    const PAST_ANY_LOAD: Duration = Duration::from_secs(30);

    /// How long a pin waits for its route at the session close, and for
    /// anything else the route does by itself. A route that answers before
    /// it gets there never opens the gate, so the wait ends on the route's
    /// answer or here and never on the gate alone. It outlasts every route
    /// wait, lengthened or not, so a route that runs one out still answers
    /// inside it; a green run never reaches it.
    #[cfg(unix)]
    const SESSION_CLOSE_WAIT: Duration = Duration::from_secs(60);

    /// What a route answered beside a late reference, and what its cell holds
    /// once it has answered: whether that is the workspace the route started
    /// with, or why it holds none.
    #[cfg(unix)]
    #[derive(Debug)]
    struct BesideALateReference {
        status: StatusCode,
        /// The answer body's `error`, when it has one.
        error: Option<String>,
        retry_after: Option<String>,
        same_workspace: Result<bool, crate::state::StateAccessError>,
    }

    #[cfg(unix)]
    impl BesideALateReference {
        /// Whether the route answered busy, which a 409 alone does not tell
        /// from chan-workspace's refusal over another process's lock. Busy
        /// names itself in the body on both routes; the reset's also asks
        /// for a retry in a second, and the import's carries no header.
        fn answered_busy(&self, import: bool) -> bool {
            self.status == StatusCode::CONFLICT
                && self
                    .error
                    .as_deref()
                    .is_some_and(|error| error.starts_with("workspace busy:"))
                && (import || self.retry_after.as_deref() == Some("1"))
        }
    }

    /// What the owner of a late reference does with it.
    #[cfg(unix)]
    #[derive(Clone, Copy)]
    enum LateOwner {
        /// Lets go `LATE_REFERENCE_HOLD` after the route has dropped its own.
        LetsGoSoon,
        /// Lets go only once the route has answered.
        OutlastsTheRoute,
        /// Its drop holds the writer lock until the route observes it held.
        DropHeldUntilLockWait,
        /// Its drop holds the writer lock until the route's reopen is
        /// refused over it, after the route's own operation was.
        DropHeldUntilReopenRefused,
    }

    /// A workspace drops its driver after its index and before its writer
    /// lock, so this driver's drop holds the lock with no strong reference
    /// left, until the route releases it or the wait runs out.
    #[cfg(unix)]
    struct SlowDrop {
        release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
        timed_out: Arc<std::sync::atomic::AtomicBool>,
    }

    #[cfg(unix)]
    impl chan_workspace::RecoveryDriver for SlowDrop {
        fn wake(&self, _: chan_workspace::WorkspaceGeneration) {}
    }

    #[cfg(unix)]
    impl Drop for SlowDrop {
        fn drop(&mut self) {
            if self
                .release
                .get_mut()
                .unwrap()
                .recv_timeout(SESSION_CLOSE_WAIT)
                .is_err()
            {
                self.timed_out
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
    }

    /// Answers a reset or an import beside a reference that another owner
    /// upgrades once the route has counted its own down to one and before it
    /// drops it. Another thread lets that reference go as `owner` says.
    #[cfg(unix)]
    async fn answer_beside_a_late_reference(
        import: bool,
        owner: LateOwner,
    ) -> BesideALateReference {
        let test = reset_test_state();
        let state = test.state.clone();
        let archive_dir = tempfile::tempdir().unwrap();
        let archive = import.then(|| {
            let path = archive_dir.path().join("metadata.tar.zst");
            state
                .library
                .export_metadata_archive(
                    &state.workspace_root,
                    &path,
                    chan_workspace::MetadataExportOptions {
                        chan_version: "test".into(),
                    },
                )
                .unwrap();
            std::fs::read(path).unwrap()
        });
        let started_with = Arc::downgrade(&state.try_workspace().unwrap());
        let route_bound = if import {
            crate::routes::metadata::IMPORT_DRAIN_DEADLINE
        } else {
            RESET_DRAIN_DEADLINE
        };
        let lengthened = crate::routes::metadata::TestWaitBounds {
            drain: Some(PAST_ANY_LOAD),
            owners: Some(PAST_ANY_LOAD),
            lock: Some(PAST_ANY_LOAD),
            reopen: Some(PAST_ANY_LOAD),
        };
        // Only the wait the owner outlasts runs at the bound the route
        // passes for it.
        let bounds = match owner {
            LateOwner::LetsGoSoon | LateOwner::DropHeldUntilLockWait => lengthened,
            LateOwner::OutlastsTheRoute => crate::routes::metadata::TestWaitBounds {
                owners: None,
                ..lengthened
            },
            LateOwner::DropHeldUntilReopenRefused => crate::routes::metadata::TestWaitBounds {
                lock: None,
                ..lengthened
            },
        };
        let lock_dir = started_with.upgrade().unwrap().paths().lock.clone();
        crate::routes::metadata::set_test_wait_bounds(&lock_dir, bounds);
        // The session close runs between the route's count and its drop.
        let (counted, at_the_close) = tokio::sync::oneshot::channel();
        let (go_on, gone_on) = std::sync::mpsc::channel();
        install_test_session_close_gate(&state.workspace_root, counted, gone_on);
        let mut route = tokio::spawn({
            let state = state.clone();
            async move { session_operation(state, archive.as_deref()).await }
        });
        tokio::select! {
            reached = at_the_close => reached.expect("the gate fires or stays installed"),
            answer = &mut route => panic!(
                "the route answered {} before its session close",
                answer.unwrap().status()
            ),
            () = tokio::time::sleep(SESSION_CLOSE_WAIT) => panic!(
                "the route neither reached its session close nor answered \
                 within {SESSION_CLOSE_WAIT:?}"
            ),
        }
        let late = started_with
            .upgrade()
            .expect("the route holds its reference at the session close");
        let mut lock_observed = None;
        let mut drop_gate_timed_out = None;
        match owner {
            LateOwner::DropHeldUntilLockWait | LateOwner::DropHeldUntilReopenRefused => {
                let (release, wait_for_release) = std::sync::mpsc::channel();
                let (observed, wait_for_observation) = tokio::sync::oneshot::channel();
                let timed_out = Arc::new(std::sync::atomic::AtomicBool::new(false));
                late.set_recovery_driver(Arc::new(SlowDrop {
                    release: std::sync::Mutex::new(wait_for_release),
                    timed_out: timed_out.clone(),
                }));
                let hook = move || {
                    observed.send(()).expect("held-lock observation receiver");
                    release.send(()).expect("slow-drop release receiver");
                };
                let released_at = if matches!(owner, LateOwner::DropHeldUntilLockWait) {
                    crate::routes::metadata::on_test_lock_wait(&late.paths().lock, hook);
                    "its wait for the held lock"
                } else {
                    crate::routes::metadata::on_test_reopen_refused(&late.paths().lock, hook);
                    "its reopen refused over the held lock"
                };
                lock_observed = Some((wait_for_observation, released_at));
                drop_gate_timed_out = Some((timed_out, released_at));
            }
            LateOwner::LetsGoSoon | LateOwner::OutlastsTheRoute => {}
        }
        let (answered, route_answered) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn({
            let started_with = started_with.clone();
            move || {
                // Let go only as the workspace's last owner, so its drop
                // runs here and not inside the route's own. A route that
                // answered without letting its own go has nothing left to
                // wait for: let go then, and its answer says what it did.
                let as_the_last_owner = || {
                    let dropped_by = Instant::now() + SESSION_CLOSE_WAIT;
                    while started_with.strong_count() > 1 {
                        if matches!(
                            route_answered.try_recv(),
                            Err(std::sync::mpsc::TryRecvError::Disconnected)
                        ) {
                            return;
                        }
                        assert!(
                            Instant::now() < dropped_by,
                            "the route kept its own reference past its session close"
                        );
                        std::thread::sleep(Duration::from_millis(1));
                    }
                };
                match owner {
                    LateOwner::LetsGoSoon => {
                        as_the_last_owner();
                        std::thread::sleep(LATE_REFERENCE_HOLD);
                    }
                    LateOwner::OutlastsTheRoute => {
                        // Returns when the sender is dropped, after the
                        // answer. A route that waits on this owner without a
                        // bound never answers: the panic lets go of it, so
                        // the route ends and the test reports this.
                        if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
                            route_answered.recv_timeout(SESSION_CLOSE_WAIT)
                        {
                            panic!(
                                "the route did not answer within {SESSION_CLOSE_WAIT:?} \
                                 while a late owner kept its workspace"
                            );
                        }
                    }
                    LateOwner::DropHeldUntilLockWait | LateOwner::DropHeldUntilReopenRefused => {
                        as_the_last_owner();
                    }
                }
                drop(late);
            }
        });
        go_on.send(()).unwrap();
        if let Some((lock_observed, released_at)) = lock_observed {
            tokio::select! {
                biased;
                reached = lock_observed => reached.expect("the held-lock hook stayed installed"),
                answer = &mut route => panic!(
                    "the route answered {} before {released_at} released its drop",
                    answer.unwrap().status()
                ),
                () = tokio::time::sleep(SESSION_CLOSE_WAIT) => panic!(
                    "the route neither reached {released_at} nor answered within \
                     {SESSION_CLOSE_WAIT:?}"
                ),
            }
        }
        let response = tokio::time::timeout(SESSION_CLOSE_WAIT, &mut route)
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "the route did not answer within {SESSION_CLOSE_WAIT:?} of its session close"
                )
            })
            .unwrap();
        let status = response.status();
        let retry_after = response
            .headers()
            .get(RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("the answer's body");
        let error = serde_json::from_slice::<serde_json::Value>(&body)
            .ok()
            .and_then(|body| body.get("error")?.as_str().map(str::to_owned));
        let same_workspace = state
            .try_workspace()
            .map(|workspace| std::sync::Weak::ptr_eq(&started_with, &Arc::downgrade(&workspace)));
        drop(answered);
        if let Err(panic) = holder.join() {
            std::panic::resume_unwind(panic);
        }
        // The route's own bound stays under test for the waits this fixture
        // lengthens: each wait it made was passed that bound.
        let operation = if import { "import" } else { "reset" };
        let passed = crate::routes::metadata::test_waits_passed(&lock_dir);
        let waits: Vec<_> = passed.iter().map(|(wait, _)| *wait).collect();
        let expected = {
            use crate::routes::metadata::RouteWait::{Drain, Lock, Owners, Reopen};
            match owner {
                LateOwner::OutlastsTheRoute => vec![Drain, Owners, Lock],
                _ => vec![Drain, Owners, Lock, Reopen],
            }
        };
        assert_eq!(
            waits, expected,
            "the {operation} answered {status} after these waits for its workspace"
        );
        for (wait, bound) in passed {
            assert_eq!(
                bound, route_bound,
                "the {operation} passed its {wait:?} wait {bound:?}, not its own bound"
            );
        }
        if let Some((timed_out, released_at)) = drop_gate_timed_out {
            assert!(
                !timed_out.load(std::sync::atomic::Ordering::SeqCst),
                "the slow drop was not released by {released_at} within {SESSION_CLOSE_WAIT:?}"
            );
        }
        BesideALateReference {
            status,
            error,
            retry_after,
            same_workspace,
        }
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reset_beside_a_reference_let_go_after_its_drop_completes() {
        let answer = answer_beside_a_late_reference(false, LateOwner::LetsGoSoon).await;
        assert!(
            answer.status == StatusCode::OK && matches!(answer.same_workspace, Ok(false)),
            "a reset beside a reference let go soon after its drop must complete \
             over a new workspace: {answer:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_import_beside_a_reference_let_go_after_its_drop_completes() {
        let answer = answer_beside_a_late_reference(true, LateOwner::LetsGoSoon).await;
        assert!(
            answer.status == StatusCode::OK && matches!(answer.same_workspace, Ok(false)),
            "an import beside a reference let go soon after its drop must complete \
             over a new workspace: {answer:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reset_beside_a_reference_kept_past_its_bound_answers_busy_over_its_workspace() {
        let answer = answer_beside_a_late_reference(false, LateOwner::OutlastsTheRoute).await;
        assert!(
            answer.answered_busy(false) && matches!(answer.same_workspace, Ok(true)),
            "a reset beside a reference kept past its bound must answer busy \
             over the workspace it started with: {answer:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_import_beside_a_reference_kept_past_its_bound_answers_busy_over_its_workspace() {
        let answer = answer_beside_a_late_reference(true, LateOwner::OutlastsTheRoute).await;
        assert!(
            answer.answered_busy(true) && matches!(answer.same_workspace, Ok(true)),
            "an import beside a reference kept past its bound must answer busy \
             over the workspace it started with: {answer:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reset_beside_a_last_owner_drop_waits_for_the_lock_and_completes() {
        let answer = answer_beside_a_late_reference(false, LateOwner::DropHeldUntilLockWait).await;
        assert!(
            answer.status == StatusCode::OK && matches!(answer.same_workspace, Ok(false)),
            "a reset beside a last-owner drop must wait for the lock and \
             complete over a new workspace: {answer:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_import_beside_a_last_owner_drop_waits_for_the_lock_and_completes() {
        let answer = answer_beside_a_late_reference(true, LateOwner::DropHeldUntilLockWait).await;
        assert!(
            answer.status == StatusCode::OK && matches!(answer.same_workspace, Ok(false)),
            "an import beside a last-owner drop must wait for the lock and \
             complete over a new workspace: {answer:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reset_beside_a_drop_that_outlasts_its_wait_for_the_lock_answers_busy_with_a_cell() {
        let answer =
            answer_beside_a_late_reference(false, LateOwner::DropHeldUntilReopenRefused).await;
        assert!(
            answer.answered_busy(false) && matches!(answer.same_workspace, Ok(false)),
            "a reset whose workspace is still dropping when its wait for the lock ends \
             must answer busy over a reopened workspace: {answer:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_import_beside_a_drop_that_outlasts_its_wait_for_the_lock_answers_busy_with_a_cell()
    {
        let answer =
            answer_beside_a_late_reference(true, LateOwner::DropHeldUntilReopenRefused).await;
        assert!(
            answer.answered_busy(true) && matches!(answer.same_workspace, Ok(false)),
            "an import whose workspace is still dropping when its wait for the lock ends \
             must answer busy over a reopened workspace: {answer:?}"
        );
    }

    /// Stands in for another process that takes the workspace's writer lock
    /// once the reset has let its workspace go and seen the lock free: as
    /// the reset asks chan-workspace for its wipe, which is then refused, or
    /// once the wipe is done.
    #[cfg(unix)]
    struct BesideAnotherProcess {
        lock: std::sync::Mutex<Option<chan_workspace::lock::WorkspaceLock>>,
        refuses_the_reset: bool,
        lets_go: LetsGo,
        open_calls: AtomicUsize,
        first_open: std::sync::Mutex<Option<Instant>>,
        reset_ended: std::sync::Mutex<Option<Instant>>,
    }

    #[cfg(unix)]
    impl BesideAnotherProcess {
        fn that_refuses_the_reset(lets_go: LetsGo) -> Arc<Self> {
            Self::new(true, lets_go)
        }

        fn that_locks_once_the_reset_is_done(lets_go: LetsGo) -> Arc<Self> {
            Self::new(false, lets_go)
        }

        fn new(refuses_the_reset: bool, lets_go: LetsGo) -> Arc<Self> {
            Arc::new(Self {
                lock: std::sync::Mutex::new(None),
                refuses_the_reset,
                lets_go,
                open_calls: AtomicUsize::new(0),
                first_open: std::sync::Mutex::new(None),
                reset_ended: std::sync::Mutex::new(None),
            })
        }

        fn take_the_lock(&self, state: &AppState) {
            *self.lock.lock().unwrap() = Some(another_processes_lock(
                &state.library,
                &state.workspace_root,
            ));
        }
    }

    #[cfg(unix)]
    impl ResetWorkspaceOps for BesideAnotherProcess {
        fn reset_workspace(
            &self,
            state: &AppState,
            mode: ResetMode,
        ) -> chan_workspace::Result<ResetReport> {
            let reset = if self.refuses_the_reset {
                self.take_the_lock(state);
                state.library.reset_workspace(&state.workspace_root, mode)
            } else {
                state
                    .library
                    .reset_workspace(&state.workspace_root, mode)
                    .inspect(|_| self.take_the_lock(state))
            };
            *self.reset_ended.lock().unwrap() = Some(Instant::now());
            reset
        }

        fn open_workspace(&self, state: &AppState) -> chan_workspace::Result<Arc<Workspace>> {
            let open_calls = self.open_calls.fetch_add(1, Ordering::SeqCst) + 1;
            let first_open = *self
                .first_open
                .lock()
                .unwrap()
                .get_or_insert_with(Instant::now);
            let lets_go = self
                .lets_go
                .at(open_calls, first_open.elapsed(), RESET_DRAIN_DEADLINE);
            if lets_go {
                self.lock.lock().unwrap().take();
            }
            state.library.open_workspace(&state.workspace_root)
        }
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reset_refused_over_another_processes_lock_answers_that_lock() {
        let test = reset_test_state();
        let ops = BesideAnotherProcess::that_refuses_the_reset(LetsGo::AtOpen(1));

        let result = perform_reset_with(&test.state, ResetMode::State, Arc::clone(&ops)).await;

        assert!(
            matches!(
                result,
                Err(ResetError::Core(chan_workspace::ChanError::WorkspaceLocked))
            ),
            "a reset refused over another process's lock must answer that lock: {:?}",
            result.as_ref().err()
        );
        test.state
            .try_workspace()
            .expect("the reopen after the other process let go fills the cell");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reset_refused_over_a_lock_let_go_inside_its_reopens_bound_fills_its_cell() {
        let test = reset_test_state();
        let ops = BesideAnotherProcess::that_refuses_the_reset(LetsGo::AtOpen(3));

        let result = perform_reset_with(&test.state, ResetMode::State, Arc::clone(&ops)).await;

        assert!(
            matches!(
                result,
                Err(ResetError::Core(chan_workspace::ChanError::WorkspaceLocked))
            ),
            "a reset refused over another process's lock must answer that lock: {:?}",
            result.as_ref().err()
        );
        assert!(
            test.state.try_workspace().is_ok(),
            "a reset left its cell empty beside a lock that was let go inside its reopen's bound: {:?}",
            test.state.try_workspace().err()
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reset_done_beside_a_lock_let_go_at_its_second_reopen_answers_success() {
        let test = reset_test_state();
        let ops = BesideAnotherProcess::that_locks_once_the_reset_is_done(LetsGo::AtOpen(2));

        let result = perform_reset_with(&test.state, ResetMode::State, Arc::clone(&ops)).await;

        assert!(
            result.is_ok(),
            "a reset that was done must answer success over the workspace it reopened: {:?}",
            result.as_ref().err()
        );
        test.state
            .try_workspace()
            .expect("the reopen after the other process let go fills the cell");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reset_done_beside_a_lock_let_go_inside_its_reopens_bound_answers_success() {
        let test = reset_test_state();
        let ops = BesideAnotherProcess::that_locks_once_the_reset_is_done(LetsGo::AtOpen(3));

        let result = perform_reset_with(&test.state, ResetMode::State, Arc::clone(&ops)).await;

        assert!(
            result.is_ok(),
            "a reset that was done must answer success over the workspace it reopened: {:?}",
            result.as_ref().err()
        );
        test.state
            .try_workspace()
            .expect("the reopen after the other process let go fills the cell");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reset_beside_a_lock_held_past_its_reopens_bound_answers_that_lock_and_reopens_later()
    {
        let test = reset_test_state();
        let ops = BesideAnotherProcess::that_refuses_the_reset(LetsGo::PastTheBound);

        let result = perform_reset_with(&test.state, ResetMode::State, Arc::clone(&ops)).await;

        // Timed from the end of the reset, which the route's reopen follows:
        // the reopen starts its bound after that end, and before its first
        // ask for the workspace, a job the blocking pool may pick up late.
        // The waits the route makes before its reset are no part of the
        // reopen's bound.
        let took = ops
            .reset_ended
            .lock()
            .unwrap()
            .expect("the reset ran")
            .elapsed();
        assert!(
            matches!(
                result,
                Err(ResetError::Core(chan_workspace::ChanError::WorkspaceLocked))
            ),
            "a reset beside a lock held past its reopen's bound must answer that lock: {:?}",
            result.as_ref().err()
        );
        assert!(
            took >= RESET_DRAIN_DEADLINE,
            "the reset gave up on another process's lock after {took:?}, inside its \
             reopen's bound of {RESET_DRAIN_DEADLINE:?}"
        );
        // Until the other process lets go, a request is told to come back;
        // once it has, the tenant's own ask fills the cell.
        let meanwhile = err_state(
            &test
                .state
                .try_workspace()
                .expect_err("no workspace while the other process holds the lock"),
        );
        let filled = tokio::time::timeout(RESET_DRAIN_DEADLINE * 10, async {
            while test.state.try_workspace().is_err() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .is_ok();
        assert_eq!(
            (
                meanwhile.status(),
                meanwhile.headers().get(RETRY_AFTER).is_some(),
                filled
            ),
            (StatusCode::SERVICE_UNAVAILABLE, true, true),
            "(the answer meanwhile, Retry-After, the cell filled once the lock was let go)"
        );
    }

    fn terminal(state: &AppState) -> crate::terminal_sessions::AttachHandle {
        state
            .terminal_sessions
            .create(crate::terminal_sessions::CreateOptions {
                size: portable_pty::PtySize {
                    rows: 24,
                    cols: 80,
                    pixel_width: 0,
                    pixel_height: 0,
                },
                tab_name: Some("live".into()),
                tab_group: None,
                window_id: None,
                mcp_env: false,
                cwd: None,
                command: None,
                env: Default::default(),
                profile: None,
            })
            .unwrap()
    }

    async fn reset(state: &Arc<AppState>, mode: ResetModeView) -> (StatusCode, serde_json::Value) {
        let response = api_storage_reset(State(state.clone()), Json(ResetBody { mode })).await;
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    /// An Everything reset wipes the recovery records. With a document in
    /// conflict, whose text no flush can write, it refuses with the path
    /// named and closes nothing: the session, the terminal and the cell are
    /// as they were.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_everything_reset_refuses_over_unwritten_text_and_closes_nothing() {
        let test = reset_test_state();
        let state = test.state.clone();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("live.md", "base").unwrap();
        let mut doc = state
            .doc_sessions
            .attach(&workspace, "live.md", "window", None)
            .await
            .unwrap();
        let mut frames = doc.take_frames();
        workspace.write_text("live.md", "disk").unwrap();
        let stat = workspace.stat("live.md").unwrap();
        doc.session().test_force_conflict("disk".into(), &stat);
        let terminal = terminal(&state);
        drop(workspace);

        let (status, body) = reset(&state, ResetModeView::Everything).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["code"], "unsaved_documents");
        assert_eq!(body["paths"], serde_json::json!(["live.md"]));
        assert!(state.doc_sessions.get("live.md").is_some());
        assert!(state
            .terminal_sessions
            .roster()
            .iter()
            .any(|entry| entry.id == terminal.id()));
        assert!(state.try_workspace().is_ok(), "the cell is restored");
        assert!(!std::iter::from_fn(|| frames.try_recv().ok()).any(|frame| {
            serde_json::from_str::<serde_json::Value>(&frame).unwrap()["type"] == "closed"
        }));
    }

    /// A page's push during an Everything reset, here as it reaches its
    /// close, is refused, for a document and a drawing alike: nothing enters
    /// the sessions the closing flush finds written, so the close loses
    /// nothing, and the page keeps its edit to send again after the reset.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_push_during_an_everything_reset_is_refused() {
        let test = reset_test_state();
        let state = test.state.clone();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("live.md", "one").unwrap();
        let board = r#"{"type":"excalidraw","version":2,"source":"t","elements":[],"appState":{},"files":{}}"#;
        workspace.write_text("live.excalidraw", board).unwrap();
        let mut doc = state
            .doc_sessions
            .attach(&workspace, "live.md", "window", None)
            .await
            .unwrap();
        let _doc_frames = doc.take_frames();
        let mut canvas = state
            .scene_sessions
            .attach(&workspace, "live.excalidraw", "window")
            .await
            .unwrap();
        let _canvas_frames = canvas.take_frames();
        drop(workspace);
        let (entered, at_close) = tokio::sync::oneshot::channel();
        let (release, released) = std::sync::mpsc::channel();
        install_test_session_close_gate(&state.workspace_root, entered, released);
        let resetting = {
            let state = state.clone();
            tokio::spawn(async move { reset(&state, ResetModeView::Everything).await })
        };
        at_close.await.unwrap();
        let pushed = doc.push(
            0,
            None,
            vec![crate::doc_sessions::changes::UpdateJson {
                client_id: "c1".into(),
                changes: serde_json::from_value(serde_json::json!([3, [0, "Y"]])).unwrap(),
            }],
        );
        let drawn = canvas.push(
            vec![serde_json::json!({
                "id": "x", "type": "rectangle", "version": 1, "versionNonce": 1,
                "index": "a1", "isDeleted": false,
            })],
            None,
            None,
        );
        let held = (
            doc.session().http_read_view().content,
            canvas.session().http_read_view().authority_version,
        );
        release.send(()).unwrap();
        let (status, body) = resetting.await.unwrap();
        assert_eq!(
            (pushed.is_err(), drawn.is_err(), held),
            (true, true, ("one".to_string(), 0)),
            "the pushes answered {pushed:?} and {drawn:?}"
        );
        // Nothing unwritten: the reset is not refused for text.
        assert_ne!(body["code"], "unsaved_documents", "{status}: {body}");
    }

    /// Text a session holds unwritten when the reset closes (set on the
    /// session here, past the freeze no page's push gets through), with a
    /// closing flush that cannot write it, refuses the reset with nothing
    /// changed: the same session in its registry, open, with its text; the
    /// terminals open; its record on disk.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_everything_reset_whose_closing_flush_fails_changes_nothing() {
        use std::os::unix::fs::PermissionsExt;
        let test = reset_test_state();
        let state = test.state.clone();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("live.md", "one").unwrap();
        let doc = {
            let mut doc = state
                .doc_sessions
                .attach(&workspace, "live.md", "window", None)
                .await
                .unwrap();
            let _ = doc.take_frames();
            doc
        };
        let terminal = terminal(&state);
        let file = workspace.root().join("live.md");
        let record = workspace
            .paths()
            .editor_sessions
            .join("v1/documents/live.md.json");
        drop(workspace);
        let (entered, at_close) = tokio::sync::oneshot::channel();
        let (release, released) = std::sync::mpsc::channel();
        install_test_session_close_gate(&state.workspace_root, entered, released);
        let resetting = {
            let state = state.clone();
            tokio::spawn(async move { reset(&state, ResetModeView::Everything).await })
        };
        at_close.await.unwrap();
        doc.session().apply_replace("c1", "oneY").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o444)).unwrap();
        release.send(()).unwrap();
        let (status, body) = resetting.await.unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["paths"], serde_json::json!(["live.md"]));
        let kept = state
            .doc_sessions
            .get("live.md")
            .expect("the session is still in its registry");
        assert_eq!(
            (
                Arc::ptr_eq(&kept, doc.session()),
                kept.http_read_view().content.as_str(),
                state
                    .terminal_sessions
                    .roster()
                    .iter()
                    .any(|entry| entry.id == terminal.id()),
                record.is_file(),
            ),
            (true, "oneY", true, true),
            "(same session, its text, terminal open, record on disk)"
        );
    }

    /// A workspace-mode reset closes every session too, so a push during it
    /// is refused as during an Everything reset: nothing enters a session
    /// between its closing flush and its close.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_push_during_a_workspace_reset_is_refused() {
        let test = reset_test_state();
        let state = test.state.clone();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("live.md", "one").unwrap();
        let board = r#"{"type":"excalidraw","version":2,"source":"t","elements":[],"appState":{},"files":{}}"#;
        workspace.write_text("live.excalidraw", board).unwrap();
        let mut doc = state
            .doc_sessions
            .attach(&workspace, "live.md", "window", None)
            .await
            .unwrap();
        let _doc_frames = doc.take_frames();
        let mut canvas = state
            .scene_sessions
            .attach(&workspace, "live.excalidraw", "window")
            .await
            .unwrap();
        let _canvas_frames = canvas.take_frames();
        drop(workspace);
        let (entered, at_close) = tokio::sync::oneshot::channel();
        let (release, released) = std::sync::mpsc::channel();
        install_test_session_close_gate(&state.workspace_root, entered, released);
        let resetting = {
            let state = state.clone();
            tokio::spawn(async move { reset(&state, ResetModeView::Workspace).await })
        };
        at_close.await.unwrap();
        let pushed = doc.push(
            0,
            None,
            vec![crate::doc_sessions::changes::UpdateJson {
                client_id: "c1".into(),
                changes: serde_json::from_value(serde_json::json!([3, [0, "Y"]])).unwrap(),
            }],
        );
        let drawn = canvas.push(
            vec![serde_json::json!({
                "id": "x", "type": "rectangle", "version": 1, "versionNonce": 1,
                "index": "a1", "isDeleted": false,
            })],
            None,
            None,
        );
        let held = (
            doc.session().http_read_view().content,
            canvas.session().http_read_view().authority_version,
        );
        release.send(()).unwrap();
        let (status, body) = resetting.await.unwrap();
        assert_eq!(
            (pushed.is_err(), drawn.is_err(), held),
            (true, true, ("one".to_string(), 0)),
            "the pushes answered {pushed:?} and {drawn:?}"
        );
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    /// A workspace-mode reset closes every session, and keeps open one whose
    /// text reached neither its file nor its record (a read-only folder and a
    /// read-only record directory): that session stays in its registry with
    /// its text, hears no `closed`, and takes the next edit.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_workspace_reset_keeps_a_session_whose_text_reached_neither_its_file_nor_its_record()
    {
        use std::os::unix::fs::PermissionsExt;
        let test = reset_test_state();
        let state = test.state.clone();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("live.md", "one").unwrap();
        let mut doc = state
            .doc_sessions
            .attach(&workspace, "live.md", "window", None)
            .await
            .unwrap();
        let mut frames = doc.take_frames();
        let update = |at: u64, text: &str| crate::doc_sessions::changes::UpdateJson {
            client_id: "c1".into(),
            changes: serde_json::from_value(serde_json::json!([at, [0, text]])).unwrap(),
        };
        doc.push(0, None, vec![update(3, "Y")]).unwrap();
        let records = workspace.paths().editor_sessions.join("v1/documents");
        std::fs::create_dir_all(&records).unwrap();
        drop(workspace);
        let root = state.workspace_root.clone();
        let mode = |dir: &std::path::Path, mode| {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).unwrap()
        };
        mode(&root, 0o555);
        mode(&records, 0o555);
        let privileged = std::fs::write(root.join("probe"), b"").is_ok()
            || std::fs::write(records.join("probe"), b"").is_ok();
        let (status, body) = reset(&state, ResetModeView::Workspace).await;
        let kept = state
            .doc_sessions
            .get("live.md")
            .map(|session| session.http_read_view().content);
        let closed = std::iter::from_fn(|| frames.try_recv().ok()).any(|frame| {
            serde_json::from_str::<serde_json::Value>(&frame).unwrap()["type"] == "closed"
        });
        let pushed = doc.push(1, None, vec![update(4, "Z")]);
        mode(&root, 0o755);
        mode(&records, 0o755);
        if privileged {
            eprintln!("SKIPPED: this process writes into a 0o555 directory");
            return;
        }
        assert_eq!(
            (kept.as_deref(), closed, pushed.is_ok()),
            (Some("oneY"), false, true),
            "(the kept text, closed, the next edit taken) after {status}: {body}"
        );
    }

    /// A reset whose guard at the wipe refuses over a record that reached
    /// the store after its scan, for a file that is gone, names the draft its
    /// reopen keeps that text in, as its scan's refusal does: the 409 says
    /// where the text is now.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reset_refused_at_its_wipe_names_the_draft_its_reopen_made() {
        struct BesideALateRecord;
        impl ResetWorkspaceOps for BesideALateRecord {
            fn reset_workspace(
                &self,
                state: &AppState,
                mode: ResetMode,
            ) -> chan_workspace::Result<ResetReport> {
                use crate::doc_sessions::recovery::{
                    RecoveryAuthority, RecoveryBaseline, RecoveryKind, RecoveryRecord,
                    RecoveryState,
                };
                let store = state
                    .library
                    .workspace_paths_for(&state.workspace_root)
                    .unwrap()
                    .editor_sessions;
                let record = RecoveryRecord::new(
                    RecoveryKind::Document,
                    "gone.md".into(),
                    RecoveryAuthority {
                        content: "late text".into(),
                        version: 1,
                        write_budget: 1024,
                        flushed_mtime_ns: None,
                    },
                    RecoveryBaseline {
                        content: String::new(),
                        content_hash: crate::disk_echo::content_hash(""),
                        mtime_ns: None,
                        authority_version: 0,
                    },
                    RecoveryState::Dirty,
                );
                let at = store.join("v1/documents/gone.md.json");
                std::fs::create_dir_all(at.parent().unwrap()).unwrap();
                std::fs::write(&at, serde_json::to_vec(&record).unwrap()).unwrap();
                state.library.reset_workspace(&state.workspace_root, mode)
            }

            fn open_workspace(&self, state: &AppState) -> chan_workspace::Result<Arc<Workspace>> {
                state.library.open_workspace(&state.workspace_root)
            }
        }
        let test = reset_test_state();
        let state = test.state.clone();
        let refused =
            perform_reset_with(&state, ResetMode::Everything, Arc::new(BesideALateRecord)).await;
        let error = refused.expect_err("the guard at the wipe refuses over the late record");
        let response = err_from_reset(&error);
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body["drafts"],
            serde_json::json!([{ "path": "gone.md", "draft": "recovered-gone.md" }]),
            "{body}"
        );
        assert!(
            body["error"]
                .as_str()
                .is_some_and(|sentence| sentence.contains("recovered-gone.md")),
            "{body}"
        );
    }

    /// Leave `changes` to `path` confirmed and recorded but not written, as a
    /// process that ended before its flush leaves them: a record no session
    /// of `state` holds.
    async fn leave_dirty_record(state: &AppState, path: &str, changes: serde_json::Value) {
        let workspace = state.try_workspace().unwrap();
        let before = Arc::new(crate::doc_sessions::DocRegistry::new());
        let mut page = before
            .attach(&workspace, path, "w-before", None)
            .await
            .unwrap();
        let _frames = page.take_frames();
        page.push(
            0,
            None,
            vec![crate::doc_sessions::changes::UpdateJson {
                client_id: "c1".into(),
                changes: serde_json::from_value(changes).unwrap(),
            }],
        )
        .unwrap();
        before
            .flush_pass(&workspace, &crate::self_writes::SelfWrites::new())
            .await;
        assert!(record_of(state, path).is_file(), "the record was left");
    }

    fn record_of(state: &AppState, path: &str) -> std::path::PathBuf {
        state
            .try_workspace()
            .unwrap()
            .paths()
            .editor_sessions
            .join(format!("v1/documents/{path}.json"))
    }

    /// A record no session holds, whose file the reset can look at (one a
    /// previous process left after this one opened the workspace), is loaded
    /// by an Everything reset before it wipes the records, and its text is
    /// written: the reset then goes ahead, and the text is on disk.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_everything_reset_writes_a_record_it_can_load_before_it_wipes() {
        let test = reset_test_state();
        let state = test.state.clone();
        state
            .try_workspace()
            .unwrap()
            .write_text("a.md", "hello")
            .unwrap();
        leave_dirty_record(&state, "a.md", serde_json::json!([5, [0, "Y"]])).await;
        let file = state.workspace_root.join("a.md");

        let (status, body) = reset(&state, ResetModeView::Everything).await;
        assert_ne!(body["code"], "unsaved_documents", "{status}: {body}");
        assert_eq!(std::fs::read_to_string(file).unwrap(), "helloY");
    }

    /// A record whose file the reset cannot look at (behind a directory it
    /// may not search), which no open could load, is text no session holds:
    /// an Everything reset refuses while it is there, naming its path, and
    /// wipes nothing. The reset's own scan refuses, before it closes
    /// anything: a session open on another file is still open. Once the file
    /// can be looked at, the reset loads the record, writes its text and
    /// goes ahead.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_everything_reset_refuses_over_a_record_it_cannot_load() {
        use std::os::unix::fs::PermissionsExt;
        let test = reset_test_state();
        let state = test.state.clone();
        state
            .try_workspace()
            .unwrap()
            .write_text("sub/a.md", "hello")
            .unwrap();
        leave_dirty_record(&state, "sub/a.md", serde_json::json!([5, [0, "Y"]])).await;
        let record = record_of(&state, "sub/a.md");
        let open = {
            let workspace = state.try_workspace().unwrap();
            workspace.write_text("b.md", "other").unwrap();
            let mut tab = state
                .doc_sessions
                .attach(&workspace, "b.md", "window", None)
                .await
                .unwrap();
            let _frames = tab.take_frames();
            Arc::clone(tab.session())
        };
        let sub = state.workspace_root.join("sub");
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o000)).unwrap();
        let privileged = std::fs::read_dir(&sub).is_ok();
        let (status, body) = reset(&state, ResetModeView::Everything).await;
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o755)).unwrap();
        if privileged {
            eprintln!("SKIPPED: this process reads a 0o000 directory");
            return;
        }
        assert_eq!(
            (
                status,
                body["code"].clone(),
                body["paths"].clone(),
                record.is_file()
            ),
            (
                StatusCode::CONFLICT,
                serde_json::json!("unsaved_documents"),
                serde_json::json!(["sub/a.md"]),
                true
            ),
            "{body}"
        );
        assert!(
            state
                .doc_sessions
                .get("b.md")
                .is_some_and(|session| Arc::ptr_eq(&session, &open)),
            "the refusal closed the session open on another file: {body}"
        );
        assert!(state.try_workspace().is_ok(), "the cell is restored");

        let (status, body) = reset(&state, ResetModeView::Everything).await;
        assert_ne!(body["code"], "unsaved_documents", "{status}: {body}");
        assert_eq!(std::fs::read_to_string(sub.join("a.md")).unwrap(), "helloY");
    }

    /// A record the reset cannot read for an I/O error (a mode that refuses
    /// the read) may hold text no file does: an Everything reset refuses,
    /// naming its path, where the record is and that its permissions need
    /// fixing, sets nothing aside and wipes nothing, and its own scan
    /// refuses before it closes anything: a session open on another file and
    /// a terminal are still open. Once the record can be read, the reset
    /// loads it, writes its text and goes ahead.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_everything_reset_refuses_over_a_record_it_cannot_read() {
        use std::os::unix::fs::PermissionsExt;
        let test = reset_test_state();
        let state = test.state.clone();
        state
            .try_workspace()
            .unwrap()
            .write_text("a.md", "hello")
            .unwrap();
        leave_dirty_record(&state, "a.md", serde_json::json!([5, [0, "Y"]])).await;
        let record = record_of(&state, "a.md");
        let open = {
            let workspace = state.try_workspace().unwrap();
            workspace.write_text("b.md", "other").unwrap();
            let mut tab = state
                .doc_sessions
                .attach(&workspace, "b.md", "window", None)
                .await
                .unwrap();
            let _frames = tab.take_frames();
            Arc::clone(tab.session())
        };
        let terminal = terminal(&state);
        std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o000)).unwrap();
        let privileged = std::fs::read(&record).is_ok();
        let (status, body) = reset(&state, ResetModeView::Everything).await;
        let kept = record.is_file();
        if kept {
            std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        if privileged {
            eprintln!("SKIPPED: this process reads a 0o000 file");
            return;
        }
        assert_eq!(
            (
                status,
                body["code"].clone(),
                body["paths"].clone(),
                body["unusable"].clone(),
                kept
            ),
            (
                StatusCode::CONFLICT,
                serde_json::json!("unsaved_documents"),
                serde_json::json!(["a.md"]),
                serde_json::Value::Null,
                true
            ),
            "{body}"
        );
        let sentence = body["error"].as_str().unwrap_or_default();
        assert!(
            sentence.contains(record.to_str().unwrap()) && sentence.contains("permissions"),
            "the refusal does not say where the record is or what clears it: {sentence}"
        );
        assert!(
            state
                .doc_sessions
                .get("b.md")
                .is_some_and(|session| Arc::ptr_eq(&session, &open)),
            "the refusal closed the session open on another file: {body}"
        );
        assert!(
            state
                .terminal_sessions
                .roster()
                .iter()
                .any(|entry| entry.id == terminal.id()),
            "the refusal closed the terminal: {body}"
        );

        let (status, body) = reset(&state, ResetModeView::Everything).await;
        assert_ne!(body["code"], "unsaved_documents", "{status}: {body}");
        assert_eq!(
            std::fs::read_to_string(state.workspace_root.join("a.md")).unwrap(),
            "helloY"
        );
    }

    /// A directory of the record store the reset cannot list may hold text
    /// no session does: an Everything reset refuses while it cannot read it,
    /// naming the directory of the workspace its records are for.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_everything_reset_refuses_while_a_directory_of_records_cannot_be_read() {
        use std::os::unix::fs::PermissionsExt;
        let test = reset_test_state();
        let state = test.state.clone();
        state
            .try_workspace()
            .unwrap()
            .write_text("sub/a.md", "hello")
            .unwrap();
        leave_dirty_record(&state, "sub/a.md", serde_json::json!([5, [0, "Y"]])).await;
        let records = record_of(&state, "sub/a.md")
            .parent()
            .unwrap()
            .to_path_buf();
        std::fs::set_permissions(&records, std::fs::Permissions::from_mode(0o000)).unwrap();
        let privileged = std::fs::read_dir(&records).is_ok();
        let (status, body) = reset(&state, ResetModeView::Everything).await;
        std::fs::set_permissions(&records, std::fs::Permissions::from_mode(0o755)).unwrap();
        if privileged {
            eprintln!("SKIPPED: this process reads a 0o000 directory");
            return;
        }
        assert_eq!(
            (status, body["code"].clone(), body["paths"].clone()),
            (
                StatusCode::CONFLICT,
                serde_json::json!("unsaved_documents"),
                serde_json::json!(["sub/"])
            ),
            "{body}"
        );
        assert!(
            body["error"]
                .as_str()
                .unwrap_or_default()
                .contains("fix the permissions"),
            "the refusal says how to clear it: {body}"
        );
        assert!(record_of(&state, "sub/a.md").is_file());
    }

    /// What a reader cannot use, written where `path`'s record goes.
    const UNUSABLE_RECORD: &[u8] = br#"{"not": "a record"}"#;

    fn leave_unusable_record(state: &AppState, path: &str) {
        state
            .try_workspace()
            .unwrap()
            .editor_sessions()
            .unwrap()
            .write_atomic_stream(
                &format!("v1/documents/{path}.json"),
                chan_workspace::AtomicWriteKind::Bytes,
                |sink| sink.write_chunk(UNUSABLE_RECORD),
            )
            .unwrap();
    }

    /// A record the reader cannot use may still be text no session holds:
    /// an Everything reset refuses over it, naming its path, where the store
    /// keeps it and why it cannot be used, and saying how to clear it. Once
    /// that file is removed, the reset goes ahead.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_everything_reset_refuses_over_a_record_it_cannot_use() {
        let test = reset_test_state();
        let state = test.state.clone();
        leave_unusable_record(&state, "x.md");
        let (status, body) = reset(&state, ResetModeView::Everything).await;
        assert_eq!(
            (status, body["code"].clone(), body["paths"].clone()),
            (
                StatusCode::CONFLICT,
                serde_json::json!("unsaved_documents"),
                serde_json::json!(["x.md"])
            ),
            "{body}"
        );
        let named = body["unusable"].as_array().cloned().unwrap_or_default();
        let [unusable] = named.as_slice() else {
            panic!("one unusable record named: {body}");
        };
        let place = std::path::PathBuf::from(unusable["record"].as_str().unwrap());
        assert_eq!(unusable["path"], "x.md", "{body}");
        assert!(
            unusable["reason"].as_str().unwrap().contains("parse"),
            "{body}"
        );
        assert_eq!(std::fs::read(&place).unwrap(), UNUSABLE_RECORD, "{body}");
        let sentence = body["error"].as_str().unwrap();
        assert!(
            sentence.contains(place.to_str().unwrap()) && sentence.contains("remove"),
            "{sentence}"
        );
        let workspace = state.try_workspace().unwrap();
        let warnings: Vec<_> = super::super::workspace::recovery_warnings(&state, &workspace)
            .into_iter()
            .map(|warning| (warning.kind, warning.path))
            .collect();
        assert_eq!(
            warnings,
            vec![("unusable_recovery", "x.md".to_string())],
            "a workspace warning names it"
        );

        std::fs::remove_file(&place).unwrap();
        let (status, body) = reset(&state, ResetModeView::Everything).await;
        assert_ne!(body["code"], "unsaved_documents", "{status}: {body}");
    }

    /// A tab open on the file of a record the reader cannot use does not let
    /// a reset wipe that record: its session never removes or overwrites a
    /// record it could not use, so the reset refuses over it as it does with
    /// no tab open, and the record is kept.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_open_tab_does_not_let_a_reset_wipe_a_record_it_cannot_use() {
        let test = reset_test_state();
        let state = test.state.clone();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("x.md", "hello").unwrap();
        leave_unusable_record(&state, "x.md");
        let mut tab = state
            .doc_sessions
            .attach(&workspace, "x.md", "window", None)
            .await
            .unwrap();
        let _frames = tab.take_frames();
        drop(workspace);

        let (status, body) = reset(&state, ResetModeView::Everything).await;
        assert_eq!(
            (status, body["code"].clone(), body["paths"].clone()),
            (
                StatusCode::CONFLICT,
                serde_json::json!("unsaved_documents"),
                serde_json::json!(["x.md"])
            ),
            "{body}"
        );
        let kept = body["unusable"][0]["record"]
            .as_str()
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| record_of(&state, "x.md"));
        assert_eq!(
            std::fs::read(&kept).ok().as_deref(),
            Some(UNUSABLE_RECORD),
            "{body}"
        );
    }

    /// Leave an element of the drawing at `path` confirmed and recorded but
    /// not written, as a process that ended before its flush leaves it.
    async fn leave_dirty_scene_record(state: &AppState, path: &str) {
        let workspace = state.try_workspace().unwrap();
        let before = Arc::new(crate::scene_sessions::SceneRegistry::new());
        let mut canvas = before.attach(&workspace, path, "w-before").await.unwrap();
        let _frames = canvas.take_frames();
        canvas
            .push(
                vec![serde_json::json!({
                    "id": "recovered", "type": "rectangle", "version": 1, "versionNonce": 1,
                    "index": "a1", "isDeleted": false,
                })],
                None,
                None,
            )
            .unwrap();
        before
            .flush_pass(&workspace, &crate::self_writes::SelfWrites::new())
            .await;
        assert!(
            workspace
                .paths()
                .editor_sessions
                .join(format!("v1/scenes/{path}.json"))
                .is_file(),
            "the record was left"
        );
    }

    /// An Everything reset's own load makes no draft it would then wipe: a
    /// dirty record whose file is gone (deleted, or a directory on its path
    /// a file now), of a document or a drawing, refuses the reset, naming its
    /// path. The refusal's reopen keeps the text as a draft and says so, as
    /// every open does, and a later reset wipes that draft knowingly.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_everything_reset_refuses_over_a_record_whose_file_is_gone() {
        let board = r#"{"type":"excalidraw","version":2,"source":"t","elements":[],"appState":{},"files":{}}"#;
        for (path, drawing, parent_is_a_file) in [
            ("d/a.md", false, false),
            ("d/a.md", false, true),
            ("d/b.excalidraw", true, false),
            ("d/b.excalidraw", true, true),
        ] {
            let case = format!("{path}, parent a file: {parent_is_a_file}");
            let test = reset_test_state();
            let state = test.state.clone();
            let root = state.workspace_root.clone();
            if drawing {
                state
                    .try_workspace()
                    .unwrap()
                    .write_text(path, board)
                    .unwrap();
                leave_dirty_scene_record(&state, path).await;
            } else {
                state
                    .try_workspace()
                    .unwrap()
                    .write_text(path, "hello")
                    .unwrap();
                leave_dirty_record(&state, path, serde_json::json!([5, [0, "Y"]])).await;
            }
            if parent_is_a_file {
                std::fs::remove_dir_all(root.join("d")).unwrap();
                std::fs::write(root.join("d"), "a file now").unwrap();
            } else {
                std::fs::remove_file(root.join(path)).unwrap();
            }

            let (status, body) = reset(&state, ResetModeView::Everything).await;
            assert_eq!(
                (status, body["code"].clone(), body["paths"].clone()),
                (
                    StatusCode::CONFLICT,
                    serde_json::json!("unsaved_documents"),
                    serde_json::json!([path])
                ),
                "{case}: {body}"
            );
            let notices = if drawing {
                state.scene_sessions.recovery_notices()
            } else {
                state.doc_sessions.recovery_notices()
            };
            let [crate::collab_sessions::RecoveryNotice::Draft { draft, .. }] = notices.as_slice()
            else {
                panic!("{case}: one draft notice after the refusal: {notices:?}");
            };
            // The refusal says where the text is now: the draft its reopen
            // made.
            assert_eq!(
                body["drafts"],
                serde_json::json!([{"path": path, "draft": draft}]),
                "{case}: {body}"
            );
            assert!(
                body["error"]
                    .as_str()
                    .unwrap_or_default()
                    .contains(draft.as_str()),
                "{case}: {body}"
            );
            let primary = if drawing {
                format!("{draft}.excalidraw")
            } else {
                "draft.md".to_string()
            };
            let kept = std::fs::read_to_string(
                state
                    .try_workspace()
                    .unwrap()
                    .drafts_dir()
                    .join(draft)
                    .join(primary),
            )
            .unwrap();
            assert!(
                kept.contains(if drawing { "recovered" } else { "helloY" }),
                "{case}: {kept}"
            );

            // The draft holds text that exists nowhere else: a later reset
            // refuses over it, naming it, until it is saved or discarded.
            let (status, body) = reset(&state, ResetModeView::Everything).await;
            assert_eq!(
                (status, body["code"].clone(), body["drafts"].clone()),
                (
                    StatusCode::CONFLICT,
                    serde_json::json!("unsaved_documents"),
                    serde_json::json!([{"draft": draft}])
                ),
                "{case}: {body}"
            );
            state.try_workspace().unwrap().discard_draft(draft).unwrap();
            let (status, body) = reset(&state, ResetModeView::Everything).await;
            assert_ne!(
                body["code"], "unsaved_documents",
                "{case}: {status}: {body}"
            );
        }
    }

    /// A listing of the record store that skipped an entry it could not read
    /// (an entry error, injected here) may have missed a record: an
    /// Everything reset refuses, naming the directory of the workspace its
    /// records are for, and wipes nothing. Once the listing reads every
    /// entry, the reset loads the record, writes its text and goes ahead.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_everything_reset_refuses_while_a_listing_of_records_skips_an_entry() {
        let test = reset_test_state();
        let state = test.state.clone();
        state
            .try_workspace()
            .unwrap()
            .write_text("sub/a.md", "hello")
            .unwrap();
        leave_dirty_record(&state, "sub/a.md", serde_json::json!([5, [0, "Y"]])).await;
        let record = record_of(&state, "sub/a.md");
        let fault = chan_workspace::list_entry_faults::fail_entries_of(record.parent().unwrap());
        let (status, body) = reset(&state, ResetModeView::Everything).await;
        assert_eq!(
            (
                status,
                body["code"].clone(),
                body["paths"].clone(),
                record.is_file()
            ),
            (
                StatusCode::CONFLICT,
                serde_json::json!("unsaved_documents"),
                serde_json::json!(["sub/"]),
                true
            ),
            "{body}"
        );

        drop(fault);
        let (status, body) = reset(&state, ResetModeView::Everything).await;
        assert_ne!(body["code"], "unsaved_documents", "{status}: {body}");
        assert_eq!(
            std::fs::read_to_string(state.workspace_root.join("sub/a.md")).unwrap(),
            "helloY"
        );
    }

    /// An Everything reset that wiped the records and drafts forgets the
    /// notices that name them, although its workspace, no longer registered
    /// after such a reset, is not reopened.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_everything_reset_forgets_the_recovery_notices() {
        use crate::collab_sessions::RecoveryNotice;
        let test = reset_test_state();
        let state = test.state.clone();
        state
            .doc_sessions
            .test_note_recovery(RecoveryNotice::Conflict {
                path: "a.md".into(),
            });
        state
            .scene_sessions
            .test_note_recovery(RecoveryNotice::Conflict {
                path: "b.excalidraw".into(),
            });
        let (status, body) = reset(&state, ResetModeView::Everything).await;
        assert_ne!(body["code"], "unsaved_documents", "{status}: {body}");
        assert_eq!(
            (
                state.doc_sessions.recovery_notices(),
                state.scene_sessions.recovery_notices()
            ),
            (Vec::new(), Vec::new()),
            "the reset answered {status}: {body}"
        );
    }

    /// An open document socket does not hold the workspace past its attach,
    /// so a reset drains and runs while a live tab is open.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_live_document_socket_does_not_hold_a_reset_at_its_drain() {
        use futures::StreamExt;
        let test = reset_test_state();
        let state = test.state.clone();
        state
            .try_workspace()
            .unwrap()
            .write_text("live.md", "one")
            .unwrap();
        let app = axum::Router::new()
            .route("/api/doc/ws", axum::routing::get(crate::routes::api_doc_ws))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let (mut client, _) = tokio_tungstenite::connect_async(format!(
            "ws://{address}/api/doc/ws?path=live.md&w=win-1"
        ))
        .await
        .unwrap();
        let mut frames = Vec::new();
        while frames.len() < 2 {
            let message = tokio::time::timeout(Duration::from_secs(10), client.next())
                .await
                .expect("the attach is answered")
                .unwrap()
                .unwrap();
            if let tokio_tungstenite::tungstenite::Message::Text(text) = message {
                frames.push(text.to_string());
            }
        }
        assert!(frames[1].contains("\"snapshot\""), "{frames:?}");

        let (status, body) = reset(&state, ResetModeView::Workspace).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        server.abort();
    }

    /// An open drawing socket does not hold the workspace past its attach
    /// either.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_live_drawing_socket_does_not_hold_a_reset_at_its_drain() {
        use futures::StreamExt;
        let test = reset_test_state();
        let state = test.state.clone();
        state
            .try_workspace()
            .unwrap()
            .write_text(
                "live.excalidraw",
                r#"{"type":"excalidraw","version":2,"source":"t","elements":[],"appState":{},"files":{}}"#,
            )
            .unwrap();
        let app = axum::Router::new()
            .route(
                "/api/scene/ws",
                axum::routing::get(crate::routes::api_scene_ws),
            )
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let (mut client, _) = tokio_tungstenite::connect_async(format!(
            "ws://{address}/api/scene/ws?path=live.excalidraw&w=win-1"
        ))
        .await
        .unwrap();
        let mut frames = Vec::new();
        while frames.len() < 2 {
            let message = tokio::time::timeout(Duration::from_secs(10), client.next())
                .await
                .expect("the attach is answered")
                .unwrap()
                .unwrap();
            if let tokio_tungstenite::tungstenite::Message::Text(text) = message {
                frames.push(text.to_string());
            }
        }
        assert!(frames[1].contains("\"snapshot\""), "{frames:?}");

        let (status, body) = reset(&state, ResetModeView::Workspace).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        server.abort();
    }

    /// A removal's hold on the editors, taken as a removal takes it, which
    /// keeps them frozen until it drops.
    async fn removal_hold(state: &Arc<AppState>) -> Box<dyn std::any::Any + Send> {
        Box::new(
            crate::routes::hold_editors(Arc::clone(state))
                .await
                .expect("a hold on the editors")
                .0,
        )
    }

    /// The editors' freeze is held by each holder, not set by the last one:
    /// one holder's end lets go of its own hold only, and every push is
    /// refused while any holder holds. Two removals' holds; a removal's hold
    /// that ends while a reset's or an import's freeze holds; and that
    /// freeze ending while a removal's hold holds.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn one_holders_end_thaws_none_of_the_others() {
        let test = reset_test_state();
        let state = test.state.clone();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("live.md", "one").unwrap();
        let mut doc = state
            .doc_sessions
            .attach(&workspace, "live.md", "window", None)
            .await
            .unwrap();
        let _frames = doc.take_frames();
        drop(workspace);
        let push = |doc: &crate::doc_sessions::DocAttachHandle| {
            let view = doc.session().http_read_view();
            let end = view.content.encode_utf16().count();
            doc.push(
                view.authority_version,
                None,
                vec![crate::doc_sessions::changes::UpdateJson {
                    client_id: "c1".into(),
                    changes: serde_json::from_value(serde_json::json!([end, [0, "!"]])).unwrap(),
                }],
            )
        };
        let refused = |pushed: Result<(), crate::doc_sessions::PushError>, when: &str| {
            assert!(
                matches!(pushed, Err(crate::doc_sessions::PushError::Resetting)),
                "a push {when} answered {pushed:?}"
            )
        };

        let first = removal_hold(&state).await;
        let second = removal_hold(&state).await;
        drop(first);
        refused(push(&doc), "after one of two removals' holds ended");
        drop(second);
        assert!(push(&doc).is_ok(), "a push with no holder left was refused");

        let hold = removal_hold(&state).await;
        let reset = EditorFreeze::new(&state);
        drop(hold);
        refused(push(&doc), "after a removal's hold ended inside a reset");
        drop(reset);
        assert!(push(&doc).is_ok(), "a push with no holder left was refused");

        let reset = EditorFreeze::new(&state);
        let hold = removal_hold(&state).await;
        drop(reset);
        refused(push(&doc), "after a reset ended inside a removal's hold");
        drop(hold);
        assert!(push(&doc).is_ok(), "a push with no holder left was refused");
    }

    /// An Everything reset wipes the drafts, which hold text that exists
    /// nowhere else, so it refuses as a forget does while a draft holds text:
    /// before it closes anything, naming the draft, the session, the terminal
    /// and the draft as they were.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_everything_reset_refuses_over_a_draft_that_holds_text_and_closes_nothing() {
        let test = reset_test_state();
        let state = test.state.clone();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("live.md", "one").unwrap();
        let mut doc = state
            .doc_sessions
            .attach(&workspace, "live.md", "window", None)
            .await
            .unwrap();
        let mut frames = doc.take_frames();
        workspace
            .create_draft("untitled-1", "draft.md", "typed and kept nowhere else")
            .unwrap();
        let drafts = workspace.paths().drafts.clone();
        let terminal = terminal(&state);
        drop(workspace);

        let (status, body) = reset(&state, ResetModeView::Everything).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["code"], "unsaved_documents", "{body}");
        assert!(
            body["drafts"]
                .as_array()
                .is_some_and(|drafts| drafts.iter().any(|held| held["draft"] == "untitled-1")),
            "the refusal did not name the draft: {body}"
        );
        assert!(
            body["error"]
                .as_str()
                .is_some_and(|said| said.contains("untitled-1")),
            "{body}"
        );
        assert!(drafts.join("untitled-1/draft.md").is_file());
        assert!(state.doc_sessions.get("live.md").is_some());
        assert!(state
            .terminal_sessions
            .roster()
            .iter()
            .any(|entry| entry.id == terminal.id()));
        assert!(state.try_workspace().is_ok(), "the cell is restored");
        assert!(!std::iter::from_fn(|| frames.try_recv().ok()).any(|frame| {
            serde_json::from_str::<serde_json::Value>(&frame).unwrap()["type"] == "closed"
        }));
    }

    /// A draft that holds no text, a directory with nothing but its lifetime
    /// marker and empty files, refuses no reset: an Everything reset goes
    /// ahead over it and wipes it. (The reset drops the workspace's row, so
    /// this fixture's reopen then answers that it is not registered.)
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_everything_reset_goes_ahead_over_a_draft_that_holds_no_text() {
        let test = reset_test_state();
        let state = test.state.clone();
        let workspace = state.try_workspace().unwrap();
        workspace
            .create_draft("untitled-1", "draft.md", "")
            .unwrap();
        workspace.create_draft_dir("untitled-2").unwrap();
        let drafts = workspace.paths().drafts.clone();
        drop(workspace);
        let (status, body) = reset(&state, ResetModeView::Everything).await;
        assert_ne!(body["code"], "unsaved_documents", "{status}: {body}");
        assert!(
            !drafts.exists(),
            "the reset kept the drafts: {status}: {body}"
        );
    }

    /// A reset's close records every drawing before it writes any
    /// document's file, as a removal's hold does: looked at the reset's
    /// first write of the document's file, with its record write of the
    /// drawing held a while first.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_reset_records_every_drawing_before_it_writes_a_document() {
        let test = reset_test_state();
        let state = test.state.clone();
        let (doc, canvas) = dirty_note_and_board(&state).await;
        let frozen =
            || state.doc_sessions.freezes().held() || state.scene_sessions.freezes().held();
        let (out_of_order, (status, body)) =
            crate::doc_sessions::wrote_a_document_before_a_drawings_record(
                doc.session(),
                canvas.session(),
                frozen,
                || {
                    let state = state.clone();
                    tokio::spawn(async move { reset(&state, ResetModeView::Workspace).await })
                },
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            !out_of_order,
            "the reset wrote the document's file before the drawing's record"
        );
    }

    /// A note and a board in sessions of `state`'s tenant, each holding a
    /// change no write has kept, with their attachments.
    async fn dirty_note_and_board(
        state: &Arc<AppState>,
    ) -> (
        crate::doc_sessions::DocAttachHandle,
        crate::scene_sessions::SceneAttachHandle,
    ) {
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("live.md", "one").unwrap();
        let board = r#"{"type":"excalidraw","version":2,"source":"t","elements":[],"appState":{},"files":{}}"#;
        workspace.write_text("live.excalidraw", board).unwrap();
        let mut doc = state
            .doc_sessions
            .attach(&workspace, "live.md", "window", None)
            .await
            .unwrap();
        let _ = doc.take_frames();
        let mut canvas = state
            .scene_sessions
            .attach(&workspace, "live.excalidraw", "window")
            .await
            .unwrap();
        let _ = canvas.take_frames();
        doc.push(
            0,
            None,
            vec![crate::doc_sessions::changes::UpdateJson {
                client_id: "c1".into(),
                changes: serde_json::from_value(serde_json::json!([3, [0, "Y"]])).unwrap(),
            }],
        )
        .unwrap();
        canvas
            .push(
                vec![serde_json::json!({
                    "id": "x", "type": "rectangle", "version": 1, "versionNonce": 1,
                    "index": "a1", "isDeleted": false,
                })],
                None,
                None,
            )
            .unwrap();
        (doc, canvas)
    }

    /// A route that fills the cell again beside a stop, as a reset or an
    /// import whose first wait ended busy does, closes the sessions itself
    /// as the stopped flushers would, and records every drawing before it
    /// writes any document's file there too.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_refill_at_a_stop_records_every_drawing_before_it_writes_a_document() {
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let test = reset_test_state_stopped_by(Some(stopped));
        let state = test.state.clone();
        let (doc, canvas) = dirty_note_and_board(&state).await;
        stop.send(true).expect("the tenant's state listens");
        let frozen =
            || state.doc_sessions.freezes().held() || state.scene_sessions.freezes().held();
        let (out_of_order, ()) = crate::doc_sessions::wrote_a_document_before_a_drawings_record(
            doc.session(),
            canvas.session(),
            frozen,
            || {
                let state = state.clone();
                tokio::spawn(async move {
                    let mut cell = Arc::clone(&state.workspace_cell).write_owned().await;
                    let workspace = cell.take().expect("a filled cell").workspace;
                    let aggression = workspace_search_aggression(&state).unwrap();
                    install_workspace_cell(&state, &mut cell, workspace, aggression).await;
                })
            },
        )
        .await;
        assert!(
            !out_of_order,
            "the refill at a stop wrote the document's file before the drawing's record"
        );
        assert_eq!(
            std::fs::read_to_string(state.workspace_root.join("live.md")).unwrap(),
            "oneY"
        );
    }
}
