//! HTTP route handlers, organized by area.
//!
//! Per-area submodules host the handlers, request / response shapes,
//! and any helpers specific to that area. Cross-area types (e.g.
//! `PreferencesView`) live in the module that owns them and are
//! re-exported here. Route tables are assembled in four places:
//! `router_with_extensions` and `terminal_router` in `lib.rs`,
//! `library::installed_launcher_router`, and `devserver::build_devserver_app`.

#[cfg(test)]
mod announce_hold;
#[cfg(test)]
mod announce_tests;
mod attachments;
#[cfg(all(test, unix))]
mod backslash_name_tests;
mod build_info;
mod contacts;
// pub(crate) so the server-side doc-session authority (registry, flusher,
// reconciler) fans the exact ServerFrame shapes the `/api/doc/ws` route
// serves; the frame enums in `doc` are the wire contract's single source.
pub(crate) mod doc;
mod drafts;
mod excluded_dirs;
mod extensions;
mod files;
mod fs_graph;
mod graph;
mod health;
#[cfg(feature = "embeddings")]
mod index;
mod inspector;
mod library;
mod managed_window;
mod mentions;
mod metadata;
pub(crate) mod metrics;
mod open;
mod preferences;
mod preflight;
#[cfg(test)]
mod refusal_tests;
mod report;
mod reports_toggle;
// pub(crate) so the server-side scene-session authority (registry,
// flusher, reconciler) fans the exact ServerFrame shapes the
// `/api/scene/ws` route serves; the frame enums in `scene` are the wire
// contract's single source.
pub(crate) mod scene;
mod screensaver;
mod search;
mod session_handover;
mod sessions;
// pub(crate) so the terminal router (`crate::lib`) mounts the standalone
// Files handlers and the transfer lane dispatches its shared-path GET and
// upload branches into them.
pub(crate) mod standalone_drafts;
pub(crate) mod standalone_fs;
mod storage;
mod survey;
// pub(crate) so the `cs terminal team` control-socket handler
// (`crate::control_socket`, a sibling of `routes`) can reuse the team
// config write/read + bootstrap generation instead of duplicating it.
pub(crate) mod team_config;
mod terminal;
// pub(crate) so the terminal router (`crate::lib`) mounts the standalone
// transfer handlers.
pub(crate) mod transfer;
mod tunnel;
#[cfg(test)]
mod upload_incomplete_tests;
mod window;
// Tenant-scoped `GET /api/windows` saved/live session view, separate from the
// control socket's library rows.
pub(crate) mod windows;
mod workspace;
mod ws;
#[cfg(test)]
mod ws_close_tests;

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use tokio::task::JoinError;

/// Flush the automatic reply queued by a received WebSocket Close. Sending
/// another Close is rejected after the peer's Close; dropping the socket
/// without flushing loses the echo. A peer that stops reading cannot keep
/// the route's resources alive indefinitely.
async fn flush_client_close<S>(socket: &mut S)
where
    S: futures::Sink<axum::extract::ws::Message> + Unpin,
{
    use futures::SinkExt;
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), socket.flush()).await;
}

/// A blocking task that did not return: its closure panicked, or the runtime
/// cancelled it before it ran. It answers as a JSON 500 carrying the
/// route's label.
pub(crate) struct BlockingTaskFailed {
    label: &'static str,
    error: JoinError,
}

impl IntoResponse for BlockingTaskFailed {
    fn into_response(self) -> Response {
        crate::error::err(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("{} task panicked: {}", self.label, self.error),
        )
    }
}

/// Runs a closure on the blocking pool and returns its value, or the
/// [`BlockingTaskFailed`] carrying `label` when the task did not return.
pub(crate) async fn run_blocking<T: Send + 'static>(
    label: &'static str,
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, BlockingTaskFailed> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|error| BlockingTaskFailed { label, error })
}

/// Runs `work` to its end as a task of its own and returns its value, or the
/// [`BlockingTaskFailed`] carrying `label` when the task did not return: it
/// panicked, or a stopping runtime cancelled it. A request dropped meanwhile
/// (a closed connection, the page's own deadline, a tunnel substream that
/// ended) drops only its wait for the answer, so an operation that takes the
/// workspace out of the tenant's cell always ends with one in it.
pub(crate) async fn run_to_end<T: Send + 'static>(
    label: &'static str,
    work: impl std::future::Future<Output = T> + Send + 'static,
) -> Result<T, BlockingTaskFailed> {
    tokio::spawn(work)
        .await
        .map_err(|error| BlockingTaskFailed { label, error })
}

/// Runs a response-producing closure on the blocking pool and maps a panicked
/// task to a JSON 500 carrying `label`.
pub(crate) async fn blocking_response(
    label: &'static str,
    f: impl FnOnce() -> Response + Send + 'static,
) -> Response {
    run_blocking(label, f)
        .await
        .unwrap_or_else(IntoResponse::into_response)
}

/// What a value is dropped by when its drop asks the filesystem or joins a
/// thread that may: the blocking pool, wherever the owner lets it go.
pub(crate) struct DropOnPool<T: Send + 'static>(Option<T>);

impl<T: Send + 'static> DropOnPool<T> {
    pub(crate) fn new(value: T) -> Self {
        Self(Some(value))
    }

    /// The value, now the caller's to drop.
    pub(crate) fn into_inner(mut self) -> T {
        self.0.take().expect("a value is taken out once")
    }
}

impl<T: Send + 'static> std::ops::Deref for DropOnPool<T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.0.as_ref().expect("a value is taken out once")
    }
}

impl<T: Send + 'static> Drop for DropOnPool<T> {
    fn drop(&mut self) {
        let Some(value) = self.0.take() else {
            return;
        };
        // Outside a runtime there is no pool to hand the value to, and this
        // thread drops it.
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        // The value sits in a slot that the pool's task and this thread both
        // own; the task takes it out and drops it on its pool thread. A
        // runtime that is shutting down refuses a new task inside the spawn,
        // dropping the task there while it holds the pool's own lock, which
        // every blocking spawn of that runtime takes: this thread's share
        // keeps that drop from being the slot's last, and the value is
        // dropped below, once the spawn has returned. A pool thread that
        // drains its queue at the shutdown drops a queued task under no
        // lock. The pool panics when the OS gives it no thread and it has
        // none, with the task queued already; a drop does not unwind, so
        // that is logged and nothing else.
        let slot = std::sync::Arc::new(std::sync::Mutex::new(Some(value)));
        let handed = std::sync::Arc::clone(&slot);
        let spawned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            runtime.spawn_blocking(move || {
                let value = handed
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .take();
                drop(value);
            });
        }));
        if spawned.is_err() {
            tracing::warn!("no blocking thread could start to drop a value let go to the pool");
        }
        drop(slot);
    }
}

pub use attachments::api_post_attachment;
pub use build_info::api_build_info;
pub use contacts::{api_get_contacts, api_post_contacts_import};
pub use doc::api_doc_ws;
pub use drafts::{
    api_create_diagram, api_create_draft, api_discard_draft, api_draft_terminal_paths,
    api_inspect_draft, api_list_drafts, api_promote_draft,
};
pub use excluded_dirs::{api_excluded_dirs_get, api_excluded_dirs_put};
pub(crate) use extensions::loggable_uri;
pub use extensions::{
    api_extensions, extension_response_policy, proxy_extension, proxy_extension_root,
};
pub use files::{
    api_create_file, api_delete_file, api_fs_transfer, api_list_files, api_move, api_read_file,
    api_resolve_session_conflict, api_upload_file, api_write_file,
};
pub use fs_graph::{api_fs_graph, build_fs_graph, FsGraphResponse, FsGraphScope};
pub use graph::{
    api_backlinks, api_graph, api_headings, api_language_graph, api_link_targets, api_links,
    api_resolve_link,
};
#[cfg(test)]
pub(crate) use health::TEST_DECLARED_BUILD_ID;
pub use health::{api_health, build_id, set_build_id};
#[cfg(feature = "embeddings")]
pub use index::{
    api_semantic_disable, api_semantic_download, api_semantic_enable, api_semantic_model_patch,
    api_semantic_models, api_semantic_state,
};
pub use inspector::api_inspector;
pub use library::launcher_listener_proof_mac;
#[cfg(test)]
pub(crate) use library::launcher_router;
pub use library::LauncherBearer;
pub(crate) use library::{
    installed_launcher_router, installed_phone_launcher_router, MountAdmission, WindowFeedRefusal,
};
pub use mentions::api_get_mentions;
#[cfg(all(test, unix))]
pub(crate) use metadata::install_test_session_close_gate;
#[cfg(all(test, unix))]
pub(crate) use metadata::on_test_cell_fill;
pub use metadata::{
    answers_unsaved_text, removal_refusal_sentence, unsaved_text_words, unwritten_text_sentence,
};
pub use metadata::{api_metadata_export, api_metadata_import};
pub(crate) use metadata::{
    held_records_refusal, held_records_sentence, hold_editors, load_editor_recoveries,
    unwritten_text_refusal, HoldClaim,
};
pub use open::api_open;
pub(crate) use preferences::broadcast_config_changed;
pub use preferences::{api_get_config, api_patch_config};
pub use preflight::{api_preflight, api_preflight_decision};
pub use report::{api_report_dir, api_report_file, api_report_prefix};
pub use reports_toggle::{api_reports_disable, api_reports_enable, api_reports_state};
pub use scene::api_scene_ws;
pub use screensaver::{
    api_screensaver_clear_pin, api_screensaver_patch, api_screensaver_set_pin,
    api_screensaver_state, api_screensaver_verify,
};
pub use search::{
    api_index_rebuild, api_index_status, api_indexing_state, api_search_content, api_search_files,
    api_search_workspace,
};
pub use session_handover::api_session_handover_reply;
pub use sessions::{
    api_delete_session, api_get_session, api_list_sessions, api_put_session, api_resume_client,
};
pub use storage::api_storage_reset;
pub use survey::api_survey_reply;
pub use team_config::{api_team_config_read, api_team_config_write};
pub use terminal::{
    api_create_terminal, api_delete_terminal, api_restart_terminal, api_set_terminal_broadcast,
    api_terminal_next_name, api_terminal_shells, api_terminal_tmux_request, api_terminal_ws,
    api_terminals_roster, spawn_roster_broadcaster,
};
pub(crate) use terminal::{normalize_terminal_command, validate_terminal_env};
pub use window::api_window_reply;
pub use windows::api_list_windows;
pub use workspace::{api_cloud_workspaces, api_get_workspace, api_workspace_bootstrap};
pub use ws::ws_upgrade;
#[cfg(all(test, unix))]
pub(crate) use ws::{identification_start_request, open_survey_id};

/// Resolves once a document or drawing socket told of its tenant's stop
/// has waited long enough for its session's close: at `deadline`, its
/// grace's end, or as soon as the tenant's tasks have ended, finished or
/// aborted, with that close never to come.
pub(super) async fn editor_close_unanswered(
    deadline: Option<tokio::time::Instant>,
    tasks_ended: &mut tokio::sync::watch::Receiver<bool>,
) {
    let deadline = deadline.unwrap_or_else(tokio::time::Instant::now);
    tokio::select! {
        () = tokio::time::sleep_until(deadline) => {}
        _ = tasks_ended.wait_for(|ended| *ended) => {}
    }
}

/// The transport close of a document or drawing socket whose session's
/// frames have all gone out. At the process's exit (`stopping`, and the stop
/// not a close) the close sent no `closed`, and the page is told the server
/// is going (1001), so it dials again once the server is back; otherwise
/// `closed` was the last frame, or the attach was evicted (1000).
pub(super) fn editor_close_frame(
    state: &crate::state::AppState,
    stopping: bool,
    closed: &'static str,
) -> axum::extract::ws::CloseFrame {
    if stopping && state.tenant_stop.kind() == chan_library::StopKind::Exit {
        axum::extract::ws::CloseFrame {
            code: 1001,
            reason: "server shutdown".into(),
        }
    } else {
        axum::extract::ws::CloseFrame {
            code: 1000,
            reason: closed.into(),
        }
    }
}

/// How long a document or drawing socket keeps forwarding its session's
/// frames once its tenant is told to shut down: the tenant tasks' grace,
/// within which the flushers' closes send their last frames (a stated loss,
/// then `closed` at a close for good), and a second more for those frames
/// to go out. The end of the tenant's tasks ends the wait sooner.
const EDITOR_SOCKET_SHUTDOWN_GRACE: std::time::Duration =
    std::time::Duration::from_secs(chan_library::tenant::TENANT_TASK_SHUTDOWN_GRACE.as_secs() + 1);

/// [`EDITOR_SOCKET_SHUTDOWN_GRACE`], or the grace a test set for the
/// tenant's root.
pub(crate) fn editor_socket_shutdown_grace(state: &crate::state::AppState) -> std::time::Duration {
    #[cfg(test)]
    {
        let root = std::fs::canonicalize(&state.workspace_root)
            .unwrap_or_else(|_| state.workspace_root.clone());
        let graces = TEST_EDITOR_SOCKET_GRACES
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(grace) = graces.get(&root) {
            return *grace;
        }
    }
    #[cfg(not(test))]
    let _ = state;
    EDITOR_SOCKET_SHUTDOWN_GRACE
}

/// Test seam: the shutdown grace of the document and drawing sockets of the
/// tenant over a root, for a test that lets it end before the session's
/// close comes.
#[cfg(test)]
static TEST_EDITOR_SOCKET_GRACES: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, std::time::Duration>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// Where a document socket's end, between its session's last frame and its
/// transport close, waits at a test's hold.
pub(super) async fn at_editor_socket_end(state: &crate::state::AppState) {
    #[cfg(test)]
    {
        let root = std::fs::canonicalize(&state.workspace_root)
            .unwrap_or_else(|_| state.workspace_root.clone());
        let gate = TEST_EDITOR_SOCKET_END_HOLDS
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&root);
        if let Some(gate) = gate {
            let _ = gate.entered.send(());
            let _ = tokio::time::timeout(std::time::Duration::from_secs(10), gate.release).await;
        }
    }
    #[cfg(not(test))]
    let _ = state;
}

/// Test seam: holds at the end of the next document socket of the tenant
/// over a root.
#[cfg(test)]
static TEST_EDITOR_SOCKET_END_HOLDS: std::sync::LazyLock<
    std::sync::Mutex<
        std::collections::HashMap<std::path::PathBuf, crate::doc_sessions::RecordGate>,
    >,
> = std::sync::LazyLock::new(Default::default);

/// Hold the next document socket of the tenant over `root` at its end, for a
/// test that looks at what waits for it.
#[cfg(test)]
pub(crate) fn test_hold_editor_socket_end(
    root: &std::path::Path,
    gate: crate::doc_sessions::RecordGate,
) {
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    TEST_EDITOR_SOCKET_END_HOLDS
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(root, gate);
}

/// Give the document and drawing sockets of the tenant over `root` a
/// shutdown grace of `grace`.
#[cfg(test)]
pub(crate) fn test_set_editor_socket_grace(root: &std::path::Path, grace: std::time::Duration) {
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    TEST_EDITOR_SOCKET_GRACES
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(root, grace);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::sync::Arc;
    use std::time::Duration;

    use crate::extract::{Json, Query};
    use axum::extract::State;
    use axum::http::header;
    use tempfile::TempDir;

    use crate::state::AppState;

    #[tokio::test]
    async fn blocking_response_maps_a_panicked_task_to_a_labelled_500() {
        let response = blocking_response("probe", || panic!("boom")).await;
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        assert!(
            content_type == "application/json",
            "unexpected content type: {content_type:?}"
        );
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let body = body["error"].as_str().unwrap();
        assert!(
            body.starts_with("probe task panicked: "),
            "unexpected body: {body:?}"
        );
    }

    /// Poll `future` with every blocking task it spawns cancelled before it
    /// runs.
    ///
    /// The runtime entered around each poll has shut its blocking pool down,
    /// and tokio shuts a task spawned into such a pool down instead of queueing
    /// it, so the route's `spawn_blocking` resolves to a cancelled `JoinError`.
    /// `run_blocking` answers a cancelled task and a panicked one the same way,
    /// so this reaches the route's join-error arm with no seam in the route.
    /// Only the route's own polls see the shut-down runtime; the test's runtime
    /// keeps driving every other task.
    pub(super) async fn with_blocking_tasks_cancelled<F: Future>(future: F) -> F::Output {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let shut_down = runtime.handle().clone();
        runtime.shutdown_background();
        let mut future = std::pin::pin!(future);
        let route = std::future::poll_fn(move |cx| {
            let _entered = shut_down.enter();
            future.as_mut().poll(cx)
        });
        tokio::time::timeout(Duration::from_secs(5), route)
            .await
            .expect("the route did not answer with its blocking task cancelled")
    }

    /// The status, content type and body text of `response`.
    async fn response_parts(response: Response) -> (StatusCode, String, String) {
        let status = response.status();
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            content_type,
            String::from_utf8(body.to_vec()).unwrap(),
        )
    }

    /// True when `text` is how a cancelled task's `JoinError` displays.
    fn is_cancelled_task(text: &str) -> bool {
        text.strip_prefix("task ")
            .and_then(|rest| rest.strip_suffix(" was cancelled"))
            .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
    }

    /// Assert `response` is the JSON 500 a failed blocking task gets,
    /// naming `label` and the cancelled task.
    async fn assert_blocking_task_failed(response: Response, label: &str) {
        let (status, content_type, body) = response_parts(response).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        assert_eq!(content_type, "application/json", "{body}");
        let body: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body.as_object().unwrap().len(), 1);
        let body = body["error"].as_str().unwrap();
        assert!(
            body.strip_prefix(&format!("{label} task panicked: "))
                .is_some_and(is_cancelled_task),
            "{body}"
        );
    }

    /// State for a served workspace: a workspace cell with its indexer.
    pub(super) fn served_state() -> (TempDir, TempDir, Arc<AppState>) {
        let cfg = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        let state = crate::state::test_support::workspace_app_state(
            lib,
            root.path().to_path_buf(),
            workspace,
        );
        (cfg, root, Arc::new(state))
    }

    // Each pin drives one route to its join-error arm and checks the whole
    // answer: a 500, JSON, the route's label, then the task's
    // `JoinError`. The routes include `run_blocking` arms, one whose label is
    // a parameter, and a `blocking_response` caller.

    #[tokio::test]
    async fn preflight_join_error_body() {
        let (_cfg, _root, state) = served_state();
        let response = with_blocking_tasks_cancelled(api_preflight(State(state))).await;
        assert_blocking_task_failed(response, "preflight").await;
    }

    #[tokio::test]
    async fn list_files_join_error_body() {
        let (_cfg, _root, state) = served_state();
        let response = with_blocking_tasks_cancelled(api_list_files(
            State(state),
            Query(files::ListFilesQuery { dir: None }),
        ))
        .await;
        assert_blocking_task_failed(response, "list files").await;
    }

    #[tokio::test]
    async fn reports_state_join_error_body() {
        let (_cfg, _root, state) = served_state();
        let response = with_blocking_tasks_cancelled(api_reports_state(State(state))).await;
        assert_blocking_task_failed(response, "reports state").await;
    }

    #[tokio::test]
    async fn excluded_dirs_put_join_error_body() {
        let (_cfg, _root, state) = served_state();
        let response = with_blocking_tasks_cancelled(api_excluded_dirs_put(
            State(state),
            Json(serde_json::from_value(serde_json::json!({ "workspace": ["vendor"] })).unwrap()),
        ))
        .await;
        assert_blocking_task_failed(response, "excluded directories").await;
    }

    #[tokio::test]
    async fn storage_reset_join_error_body() {
        let (_cfg, _root, state) = served_state();
        let response = with_blocking_tasks_cancelled(api_storage_reset(
            State(state),
            Json(serde_json::from_value(serde_json::json!({ "mode": "workspace" })).unwrap()),
        ))
        .await;
        assert_blocking_task_failed(response, "reset").await;
    }

    #[tokio::test]
    async fn workspace_info_join_error_body() {
        let (_cfg, _root, state) = served_state();
        let response = with_blocking_tasks_cancelled(api_get_workspace(State(state))).await;
        assert_blocking_task_failed(response, "workspace info").await;
    }

    #[tokio::test]
    async fn list_windows_join_error_body() {
        let (_cfg, _root, state) = served_state();
        let response = with_blocking_tasks_cancelled(api_list_windows(State(state))).await;
        assert_blocking_task_failed(response, "list windows").await;
    }

    /// A value whose drop says which thread it runs on, then waits to be let
    /// go, as a staged body's removal waits on its workspace's filesystem.
    struct HeldDrop {
        entered: std::sync::mpsc::Sender<std::thread::ThreadId>,
        release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl Drop for HeldDrop {
        fn drop(&mut self) {
            let _ = self.entered.send(std::thread::current().id());
            let _ = self
                .release
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(30));
        }
    }

    /// A runtime whose blocking pool has begun its shutdown refuses a task
    /// inside the spawn, and drops the task's closure there while it holds
    /// the pool's own lock, which every blocking spawn of that runtime takes.
    /// A value let go to the pool is not dropped inside that refusal: the
    /// thread that let it go drops it once the spawn has returned, and
    /// another blocking spawn returns while that drop is still held.
    #[test]
    fn a_value_a_stopping_runtime_refuses_to_drop_leaves_its_blocking_pool_free() {
        const HELD: Duration = Duration::from_secs(30);
        const SPAWN_BOUND: Duration = Duration::from_secs(5);
        let (entered, entry) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        let value = DropOnPool::new(HeldDrop {
            entered,
            release: std::sync::Mutex::new(released),
        });
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .build()
            .unwrap();
        let handle = runtime.handle().clone();
        runtime.shutdown_background();
        let dropping = {
            let handle = handle.clone();
            std::thread::spawn(move || {
                let _context = handle.enter();
                drop(value);
            })
        };
        assert_eq!(
            entry
                .recv_timeout(HELD)
                .expect("fixture: the value's drop never began"),
            dropping.thread().id(),
            "a stopping runtime's refused drop was not made by the thread that let the value go"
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
            "a blocking spawn waited {SPAWN_BOUND:?} behind the drop of a value its stopping \
             runtime had refused"
        );
    }

    /// The blocking pool panics when the OS gives it no thread and it has
    /// none. A value let go to that pool is dropped without unwinding the
    /// thread that let it go, which may already be unwinding.
    #[test]
    fn dropping_a_value_on_a_pool_that_has_no_thread_does_not_unwind() {
        // A stack no OS grants, so the pool's first thread cannot start.
        const NO_SUCH_STACK: usize = usize::MAX / 4 + 1;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .thread_stack_size(NO_SUCH_STACK)
            .build()
            .unwrap();
        let _context = runtime.enter();
        assert!(
            std::panic::catch_unwind(|| drop(tokio::task::spawn_blocking(|| ()))).is_err(),
            "fixture: the pool started a thread"
        );
        let value = DropOnPool::new(String::from("staged"));
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || drop(value))).is_ok(),
            "the drop of a value let go to the pool unwound when the pool could not start a thread"
        );
    }
}
