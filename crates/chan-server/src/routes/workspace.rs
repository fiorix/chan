//! `/api/workspace` - workspace metadata + the cloud-workspaces detection helper.

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Serialize;

use super::preferences::{preferences_view, PreferencesView};
use crate::collab_sessions::RecoveryNotice;
use crate::error::{err, err_state};
use crate::routes::files::{FileIdentity, FileRoot};
use crate::routes::{blocking_response, run_blocking};
use crate::state::AppState;

#[derive(Serialize)]
struct WorkspaceInfo {
    /// Workspace root rendered with the platform's path spelling and lossy UTF-8 conversion. The response includes the registered path without redaction.
    root: String,
    /// Path-derived label for compact UI surfaces. It is not stored
    /// in the registry and cannot be edited through `/api/workspace`.
    label: Option<String>,
    /// Stable metadata storage key under `~/.chan/workspaces/`.
    metadata_key: Option<String>,
    /// Per-device preferences view. The frontend uses this to seed
    /// the editor (fonts, theme, line spacing) without a follow-up
    /// /api/config round-trip. Same shape as
    /// `GlobalConfig.preferences`; assembled by joining EditorPrefs
    /// and ServerConfig.
    preferences: PreferencesView,
    /// Non-fatal workspace boot warnings. Empty on healthy workspaces.
    warnings: Vec<WorkspaceWarning>,
}

#[derive(Serialize)]
pub(crate) struct WorkspaceWarning {
    pub(crate) kind: &'static str,
    pub(crate) path: String,
    pub(crate) message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) source: Option<FileIdentity>,
    /// Keep the scan's bare name for row matching even when the store path
    /// has a different spelling through a symlinked parent.
    #[serde(skip)]
    pub(crate) draft_name: Option<String>,
}

pub async fn api_get_workspace(State(state): State<Arc<AppState>>) -> Response {
    workspace_info_response(state, "workspace info").await
}

async fn workspace_info_response(state: Arc<AppState>, label: &'static str) -> Response {
    let workspace = match state.try_workspace() {
        Ok(workspace) => workspace,
        Err(error) => return err_state(&error),
    };
    let result = run_blocking(label, move || workspace_info(&state, &workspace)).await;
    match result {
        Ok(Ok(info)) => Json(info).into_response(),
        Ok(Err(message)) => err(StatusCode::INTERNAL_SERVER_ERROR, message),
        Err(failed) => failed.into_response(),
    }
}

/// `GET /api/workspace/bootstrap` - the structural spine the SPA renders
/// before any index / report job runs. Stat-only filtered walk of the
/// workspace root: immediate files + directories, each directory carrying
/// its recursive subtree file count and byte total, plus the
/// whole-workspace aggregate. Deeper levels load lazily via the existing
/// `/api/fs?dir=` path on File Browser expand / Graph depth.
///
/// Runs on the blocking pool: the walk is synchronous filesystem I/O
/// and must not block the async runtime (a large workspace is a non-
/// trivial stat sweep).
pub async fn api_workspace_bootstrap(State(state): State<Arc<AppState>>) -> Response {
    let workspace = match state.try_workspace() {
        Ok(workspace) => workspace,
        Err(error) => return err_state(&error),
    };
    match run_blocking("bootstrap", move || workspace.bootstrap()).await {
        Ok(Ok(tree)) => Json(tree).into_response(),
        Ok(Err(e)) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        Err(failed) => failed.into_response(),
    }
}

#[derive(Serialize)]
struct CloudDriveJson {
    provider: String,
    provider_root: String,
    suggested_root: String,
}

pub async fn api_cloud_workspaces() -> Response {
    // `detected_cloud_drives` reports the Dropbox, iCloud Drive and Google
    // Drive folders it finds on this machine. Over the tunnel the gateway
    // admits only this devserver's owner and its grantees, and a grant is
    // one shell-equivalent authority over the whole devserver
    // (`gateway/migrations/0014_drop_devserver_grant_roles.sql`). This tenant
    // serves a grantee terminals too, so the paths show a grantee nothing a
    // shell here could not list.
    blocking_response("cloud workspaces", move || {
        let out: Vec<CloudDriveJson> = chan_workspace::paths::detected_cloud_drives()
            .into_iter()
            .map(|c| CloudDriveJson {
                provider: c.provider,
                provider_root: c.provider_root.to_string_lossy().into_owned(),
                suggested_root: c.suggested_root.to_string_lossy().into_owned(),
            })
            .collect();
        Json(out).into_response()
    })
    .await
}

/// Build a `WorkspaceInfo` from current registry state.
fn workspace_info(
    state: &AppState,
    workspace: &chan_workspace::Workspace,
) -> Result<WorkspaceInfo, String> {
    let workspaces = state.library.list_workspaces();
    let workspace_root = workspace.root();
    let entry = workspaces
        .iter()
        .find(|d| d.root_path.as_path() == workspace_root);
    let root = workspace_root.to_string_lossy().into_owned();
    Ok(WorkspaceInfo {
        root,
        label: entry
            .and_then(|e| e.root_path.file_name())
            .and_then(|name| name.to_str())
            .map(str::to_string),
        metadata_key: entry.map(|e| e.metadata_key.clone()),
        preferences: preferences_view(state).map_err(|e| e.to_string())?,
        warnings: workspace_warnings(workspace)
            .into_iter()
            .chain(recovery_warnings(state, workspace))
            .collect(),
    })
}

/// What the open-time loads of editor recovery records turned into that the
/// person must be told, as warnings: unsaved text from before a restart that
/// conflicts with its file (kind `recovered_conflict`, the path the editor
/// opens), that was kept as a draft because its file is gone (kind
/// `recovered_draft`, naming the draft as its source), or that is in a
/// record this reader cannot use, set aside in the chan home (kind
/// `unusable_recovery`, its message naming that file and why). A client
/// that knows none of these kinds shows them as any other warning. A
/// warning lasts while what it tells of is there: a draft the person deleted
/// warns no more. Blocking: it looks at the disk of `workspace`.
pub(crate) fn recovery_warnings(
    state: &AppState,
    workspace: &chan_workspace::Workspace,
) -> Vec<WorkspaceWarning> {
    state
        .doc_sessions
        .recovery_notices_on_disk(workspace)
        .into_iter()
        .chain(state.scene_sessions.recovery_notices_on_disk(workspace))
        .map(|notice| match notice {
            RecoveryNotice::Conflict { path } => WorkspaceWarning {
                kind: "recovered_conflict",
                message: "unsaved text recovered after a restart conflicts with the file on \
                          disk; open it to choose which text to keep"
                    .into(),
                source: Some(FileIdentity {
                    root: FileRoot::Workspace,
                    path: path.clone(),
                    draft_id: None,
                }),
                path,
                draft_name: None,
            },
            RecoveryNotice::Draft {
                path,
                draft,
                draft_id,
            } => WorkspaceWarning {
                kind: "recovered_draft",
                message: format!(
                    "unsaved text of {path} recovered after a restart was kept as this draft, \
                     because the file is gone"
                ),
                source: Some(FileIdentity {
                    root: FileRoot::Draft,
                    path: draft.clone(),
                    draft_id: Some(draft_id),
                }),
                path,
                draft_name: Some(draft),
            },
            RecoveryNotice::Unusable {
                path,
                record,
                reason,
            } => WorkspaceWarning {
                kind: "unusable_recovery",
                message: format!(
                    "a recovery copy of unsaved text of {path} cannot be used ({reason}); it \
                     was set aside at {record}, and an Everything reset or a forget of this \
                     workspace refuses until that file is removed"
                ),
                source: None,
                path,
                draft_name: None,
            },
        })
        .collect()
}

pub(crate) fn workspace_warnings(workspace: &chan_workspace::Workspace) -> Vec<WorkspaceWarning> {
    let drafts_dir = workspace.drafts_dir();
    // A refused store can retain a symlink-spelled parent while a ready
    // store canonicalizes it. Canonicalize only the parent: `Drafts` itself
    // may be the symlink that preflight is warning about.
    let warning_dir = drafts_dir
        .parent()
        .and_then(|parent| parent.canonicalize().ok())
        .map(|parent| parent.join("Drafts"))
        .unwrap_or_else(|| drafts_dir.to_path_buf());
    match workspace.draft_preflight() {
        Ok(issues) => issues
            .into_iter()
            .map(|issue| {
                let source = issue.source.map(|source| FileIdentity {
                    root: FileRoot::Draft,
                    path: issue.name.clone(),
                    draft_id: source.draft_id,
                });
                WorkspaceWarning {
                    kind: if issue.name.is_empty() {
                        "draft_preflight_failed"
                    } else {
                        "broken_draft"
                    },
                    path: if issue.name.is_empty() {
                        warning_dir.to_string_lossy().into_owned()
                    } else {
                        warning_dir.join(&issue.name).to_string_lossy().into_owned()
                    },
                    message: issue.message,
                    source,
                    draft_name: (!issue.name.is_empty()).then_some(issue.name),
                }
            })
            .collect(),
        Err(e) => vec![WorkspaceWarning {
            kind: "draft_preflight_failed",
            path: warning_dir.to_string_lossy().into_owned(),
            message: e.to_string(),
            source: None,
            draft_name: None,
        }],
    }
}

#[cfg(test)]
mod tests {
    use super::{recovery_warnings, workspace_warnings, FileRoot};
    use crate::collab_sessions::RecoveryNotice;

    /// The warnings a page reads from `GET /api/workspace` include what the
    /// open-time loads of both registries recovered as a conflict or a
    /// draft, while each draft is there.
    #[tokio::test]
    async fn recoveries_that_became_a_conflict_or_a_draft_are_warnings() {
        use tower::ServiceExt;
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        for name in ["recovered-gone-b.md", "recovered-gone-c"] {
            workspace.create_draft(name, "draft.md", "kept").unwrap();
        }
        let id_b = workspace.draft_id("recovered-gone-b.md").unwrap();
        let id_c = workspace.draft_id("recovered-gone-c").unwrap();
        let state = std::sync::Arc::new(crate::state::test_support::workspace_app_state(
            lib,
            root.path().to_path_buf(),
            workspace,
        ));
        state
            .doc_sessions
            .test_note_recovery(RecoveryNotice::Conflict {
                path: "a.md".into(),
            });
        state
            .doc_sessions
            .test_note_recovery(RecoveryNotice::Draft {
                path: "gone/b.md".into(),
                draft: "recovered-gone-b.md".into(),
                draft_id: id_b,
            });
        state
            .scene_sessions
            .test_note_recovery(RecoveryNotice::Draft {
                path: "gone/c.excalidraw".into(),
                draft: "recovered-gone-c".into(),
                draft_id: id_c,
            });
        let response = crate::router(state.clone())
            .oneshot(
                axum::http::Request::get("/api/workspace")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let info: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let shapes: Vec<_> = info["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|warning| {
                (
                    warning["kind"].as_str().unwrap().to_string(),
                    warning["path"].as_str().unwrap().to_string(),
                    warning["source"]["root"].clone(),
                    warning["source"]["path"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        let root_of = |root: FileRoot| serde_json::to_value(root).unwrap();
        assert_eq!(
            shapes,
            vec![
                (
                    "recovered_conflict".to_string(),
                    "a.md".to_string(),
                    root_of(FileRoot::Workspace),
                    "a.md".to_string()
                ),
                (
                    "recovered_draft".to_string(),
                    "gone/b.md".to_string(),
                    root_of(FileRoot::Draft),
                    "recovered-gone-b.md".to_string()
                ),
                (
                    "recovered_draft".to_string(),
                    "gone/c.excalidraw".to_string(),
                    root_of(FileRoot::Draft),
                    "recovered-gone-c".to_string()
                ),
            ],
            "{info}"
        );
        let warnings = recovery_warnings(&state, &state.try_workspace().unwrap());
        assert!(warnings[1].message.contains("gone/b.md"));
    }

    #[test]
    fn workspace_warnings_report_broken_drafts() {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        let draft = workspace.create_draft_dir("untitled-1").unwrap();
        // A subdirectory with no root-level file: nothing for the tab to
        // open, so the draft is broken.
        std::fs::create_dir_all(draft.abs.join("media")).unwrap();
        std::fs::write(draft.abs.join("media/pasted.png"), [1, 2, 3]).unwrap();

        let warnings = workspace_warnings(&workspace);

        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].kind, "broken_draft");
        assert_eq!(
            warnings[0].path,
            workspace.drafts_dir().join("untitled-1").to_string_lossy()
        );
        assert_eq!(warnings[0].message, "draft has no primary file");
        let source = warnings[0].source.as_ref().unwrap();
        assert_eq!(source.root, FileRoot::Draft);
        assert_eq!(source.path, "untitled-1");
        assert_eq!(
            source.draft_id,
            Some(workspace.draft_id("untitled-1").unwrap())
        );
    }

    #[cfg(unix)]
    #[test]
    fn workspace_warnings_do_not_offer_discard_for_stray_entries() {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let outside = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        workspace.create_draft_dir("untitled").unwrap();
        std::fs::write(workspace.drafts_dir().join("stray"), "not a draft").unwrap();
        std::os::unix::fs::symlink(outside.path(), workspace.drafts_dir().join("alias")).unwrap();

        let warnings = workspace_warnings(&workspace);
        for name in ["alias", "stray"] {
            let warning = warnings
                .iter()
                .find(|warning| warning.path.ends_with(name))
                .unwrap();
            assert_eq!(warning.kind, "broken_draft");
            assert!(warning.source.is_none());
        }
    }

    #[cfg(unix)]
    #[test]
    fn workspace_warnings_report_refused_store_separately() {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let first = lib.open_workspace(root.path()).unwrap();
        let sidecar = first.drafts_dir().to_path_buf();
        drop(first);
        std::fs::create_dir_all(sidecar.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(root.path(), &sidecar).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();

        let warnings = workspace_warnings(&workspace);
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].kind, "draft_preflight_failed");
        let canonical_sidecar = sidecar
            .parent()
            .unwrap()
            .canonicalize()
            .unwrap()
            .join("Drafts");
        assert_eq!(warnings[0].path, canonical_sidecar.to_string_lossy());
        assert!(warnings[0].message.contains("draft store unavailable"));
        assert!(warnings[0].source.is_none());
    }

    /// A recovery warning lasts while what it tells of is there: a recovered
    /// draft's warning ends once the draft is gone, and a set-aside copy that
    /// cannot be looked at, as under a folder that cannot be searched, keeps
    /// its warning, since it is not known gone.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_recovered_drafts_warning_ends_with_its_draft() {
        use std::os::unix::fs::PermissionsExt;
        use tower::ServiceExt;
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        workspace
            .create_draft("recovered-a.md", "a.md", "kept text")
            .unwrap();
        let draft_id = workspace.draft_id("recovered-a.md").unwrap();
        let drafts = workspace.drafts_dir().to_path_buf();
        let state = std::sync::Arc::new(crate::state::test_support::workspace_app_state(
            lib,
            root.path().to_path_buf(),
            workspace,
        ));
        state
            .doc_sessions
            .test_note_recovery(RecoveryNotice::Draft {
                path: "a.md".into(),
                draft: "recovered-a.md".into(),
                draft_id,
            });
        let sealed = cfg.path().join("sealed");
        std::fs::create_dir(&sealed).unwrap();
        std::fs::write(sealed.join("b.md.json"), "{}").unwrap();
        state
            .doc_sessions
            .test_note_recovery(RecoveryNotice::Unusable {
                path: "b.md".into(),
                record: sealed.join("b.md.json").to_string_lossy().into_owned(),
                reason: "not a record".into(),
            });
        let warned = || {
            let state = state.clone();
            async move {
                let response = crate::router(state)
                    .oneshot(
                        axum::http::Request::get("/api/workspace")
                            .body(axum::body::Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                let info: serde_json::Value = serde_json::from_slice(&body).unwrap();
                info["warnings"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|warning| {
                        (
                            warning["kind"].as_str().unwrap().to_string(),
                            warning["path"].as_str().unwrap().to_string(),
                        )
                    })
                    .collect::<Vec<_>>()
            }
        };
        std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o000)).unwrap();
        let with_the_draft = warned().await;
        std::fs::remove_dir_all(drafts.join("recovered-a.md")).unwrap();
        let without_it = warned().await;
        std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o755)).unwrap();
        let both = vec![
            ("recovered_draft".to_string(), "a.md".to_string()),
            ("unusable_recovery".to_string(), "b.md".to_string()),
        ];
        assert_eq!(
            (with_the_draft, without_it),
            (both.clone(), both[1..].to_vec()),
            "(the warnings with the draft there, once it is gone)"
        );
    }
}
