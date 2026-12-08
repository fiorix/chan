//! Per-file CRUD: list, read (text or binary), write (with optional
//! CAS), create (file or dir), delete, move.

use std::{convert::Infallible, sync::Arc};

use axum::body::{Body, Bytes};
use axum::extract::{multipart::Field, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use chan_workspace::{AtomicWriteKind, BoundedFileReader, DraftPin, FileStat};

use crate::collab_sessions::{
    ChosenOver, HttpReadView, HttpReplaceOutcome, HttpWriteView, Resolution,
};
use crate::doc_sessions::{flush_session, DocSession};
use crate::error::{err, err_code, err_from, err_state};
use crate::extract::{Json, Multipart, Path as AxumPath, Query};
use crate::routes::run_blocking;
use crate::scene_sessions::scene::SceneError;
use crate::scene_sessions::{flush_session as flush_scene_session, SceneSession};
use crate::self_writes::{
    check_write_preconditions_based, LiveAuthority, PathLook, WritePreconditionError,
    WritePreconditions,
};
use crate::state::AppState;
use crate::static_assets::content_type_for;

enum ReadFileResult {
    Text {
        content: String,
        mtime: Option<i64>,
        mtime_ns: Option<i64>,
        writable: bool,
        path_class: Option<chan_workspace::PathClass>,
    },
    Binary,
    TooLarge {
        size: u64,
        limit: u64,
    },
}

/// File capability named by a workspace window. Omission on existing file
/// routes selects the user-root workspace capability.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum FileRoot {
    Workspace,
    Draft,
    Filesystem,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct FileIdentity {
    pub(crate) root: FileRoot,
    pub(crate) path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) draft_id: Option<String>,
}

impl FileIdentity {
    pub(crate) fn draft(path: String, draft_id: String) -> Self {
        Self {
            root: FileRoot::Draft,
            path,
            draft_id: Some(draft_id),
        }
    }

    pub(crate) fn workspace(path: String) -> Self {
        Self {
            root: FileRoot::Workspace,
            path,
            draft_id: None,
        }
    }
}

pub(crate) fn draft_event(
    event: &'static str,
    source: FileIdentity,
    destination: Option<FileIdentity>,
    source_w: Option<&str>,
) -> String {
    let mut payload = serde_json::json!({"type": "draft", "event": event, "source": source});
    if let Some(destination) = destination {
        payload["destination"] = serde_json::json!(destination);
    }
    if let Some(source_w) = source_w {
        payload["source_w"] = serde_json::json!(source_w);
    }
    payload.to_string()
}

/// Tree entry shape on the wire. Adds a `kind` discriminator on top
/// of chan-workspace's `TreeEntry` so the file browser, search overlay,
/// and graph inspector can render the right glyph + chip without a
/// per-file resolve round-trip. Six kinds (`document`, `contact`,
/// `text`, `media`, `binary`, `pending`) for regular files; absent on
/// directory entries (the frontend keys off `is_dir` for those).
///
/// Mapping (see `project_kind` below):
///   - `FileClass::EditableText` + contact frontmatter -> `contact`
///   - `FileClass::EditableText` + Markdown (`.md`)     -> `document`
///   - `FileClass::EditableText` non-Markdown (`.txt`)  -> `text`
///   - `FileClass::Text`                               -> `text`
///   - `FileClass::Image` / `FileClass::Pdf`           -> `media`
///   - `FileClass::Other` -> `pending`; a content sniff in
///     `list_files_sync` then resolves it to `text` (valid UTF-8, no
///     NUL) or `binary` for per-directory listings.
///
/// PDFs are media: the frontend's fullscreen viewer (state/pdfViewer.ts)
/// handles them via `<embed type="application/pdf">`. chan-workspace keeps
/// `FileClass::Pdf` as a distinct variant so a future iteration that
/// renders PDFs differently from images (per-page extract, OCR, ...)
/// can re-distinguish without revisiting the wire shape.
#[derive(Serialize)]
pub(crate) struct TreeEntryView {
    pub(crate) path: String,
    pub(crate) is_dir: bool,
    pub(crate) mtime: Option<i64>,
    pub(crate) size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) path_class: Option<chan_workspace::PathClass>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) kind: Option<&'static str>,
}

/// Map a regular-file path (and its contact flag) to the wire kind
/// string. Returns `None` for directories so the existing serializer
/// drops the field on dir entries.
pub(crate) fn project_kind(path: &str, is_dir: bool, is_contact: bool) -> Option<&'static str> {
    if is_dir {
        return None;
    }
    if is_contact {
        return Some("contact");
    }
    Some(match chan_workspace::fs_ops::classify(path) {
        // Only Markdown (.md) is a graph "document" (graphed + wikilinked).
        // .txt stays editable + BM25-searchable but is not a document node,
        // so it rides the "text" wire kind alongside source/config text.
        // Keyed off `is_markdown_file` to stay in lockstep with the graph
        // ingest gate (`Workspace::rebuild_graph` / `index_file_inner`).
        chan_workspace::FileClass::EditableText
            if chan_workspace::fs_ops::is_markdown_file(path) =>
        {
            "document"
        }
        chan_workspace::FileClass::EditableText | chan_workspace::FileClass::Text => "text",
        chan_workspace::FileClass::Image | chan_workspace::FileClass::Pdf => "media",
        // Unknown extension/basename: the path alone can't tell text
        // from binary. Emit "pending" rather than prejudging "binary";
        // per-directory listings resolve it with a content sniff (see
        // `list_files_sync`), so the file browser still shows a final
        // "text"/"binary" kind. Only the recursive whole-tree listing
        // (image picker) leaves it "pending", and that caller reads
        // media kinds only.
        chan_workspace::FileClass::Other => "pending",
    })
}

#[derive(Deserialize)]
pub struct ListFilesQuery {
    /// Optional directory to list non-recursively. Missing preserves
    /// the legacy recursive listing for callers that still need a
    /// whole-workspace snapshot.
    #[serde(default)]
    pub(crate) dir: Option<String>,
}

pub async fn api_list_files(
    State(state): State<Arc<AppState>>,
    Query(query): Query<ListFilesQuery>,
) -> Response {
    let workspace = match state.try_workspace() {
        Ok(workspace) => workspace,
        Err(e) => return err_state(&e),
    };
    let result = run_blocking("list files", move || list_files_sync(&workspace, query)).await;

    match result {
        Ok(Ok(out)) => Json(out).into_response(),
        Ok(Err(e)) => err_from(&e),
        Err(failed) => failed.into_response(),
    }
}

fn list_files_sync(
    workspace: &chan_workspace::Workspace,
    query: ListFilesQuery,
) -> chan_workspace::Result<Vec<TreeEntryView>> {
    // An open capability handle can outlive an unlinked root and read back as
    // an empty directory. Distinguish that terminal condition from a genuine
    // empty workspace so the File Browser renders an unavailable-root error.
    workspace.ensure_root_available()?;
    let tree = if let Some(dir) = query.dir.as_deref() {
        list_dir_entries(workspace, dir)?
    } else {
        // The browser still reflects live disk, but it should not
        // recursively enumerate build/dependency trees that the workspace's
        // own indexing policy already treats as noise (`target/`,
        // `node_modules/`, ...). Repo roots can otherwise spend startup
        // walking hundreds of thousands of uninteresting files before the
        // user sees anything.
        //
        // An old `.Drafts/` in the user root lists like any other folder.
        // Sidecar drafts have a separate file root and stay out of this walk.
        chan_workspace::fs_ops::list_tree_filtered(workspace.root(), workspace.walk_filter())?
    };
    // Pull the contact-kind set in one shot; a single SQL scan beats N
    // per-path node_kind lookups on big workspaces.
    let contact_paths: std::collections::HashSet<String> = match workspace.contacts() {
        Ok(rows) => rows.into_iter().map(|c| c.rel_path).collect(),
        Err(_) => std::collections::HashSet::new(),
    };
    let mut out: Vec<TreeEntryView> = tree
        .into_iter()
        .map(|e| TreeEntryView {
            kind: project_kind(&e.path, e.is_dir, contact_paths.contains(&e.path)),
            path_class: path_class_for_wire(workspace, &e.path),
            path: e.path,
            is_dir: e.is_dir,
            mtime: e.mtime,
            size: e.size,
        })
        .collect();
    // Resolve the path-only "pending" kind with a bounded content
    // sniff, but only for per-directory listings (the file browser).
    // It lists one directory at a time, so this stays a handful of
    // 8 KiB reads per expand. The recursive whole-tree listing (no
    // `dir`, used by the image picker) is left untouched so we never
    // sniff the entire tree; its consumer reads media kinds only.
    if query.dir.is_some() {
        for entry in out.iter_mut() {
            if entry.kind == Some("pending") {
                entry.kind = Some(if workspace.sniff_is_text(&entry.path) {
                    "text"
                } else {
                    "binary"
                });
            }
        }
    }
    Ok(out)
}

fn list_dir_entries(
    workspace: &chan_workspace::Workspace,
    dir: &str,
) -> chan_workspace::Result<Vec<chan_workspace::TreeEntry>> {
    let rel = normalize_dir_query(dir)?;
    let children = workspace.list(&rel)?;
    let mut out = Vec::with_capacity(children.len());
    for child in children {
        if child.is_dir && workspace.walk_filter().is_excluded(&child.name) {
            continue;
        }
        let path = join_rel(&rel, &child.name);
        let stat = match workspace.stat(&path) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(%path, ?e, "list_dir_entries: stat failed; skipping");
                continue;
            }
        };
        out.push(chan_workspace::TreeEntry {
            path,
            is_dir: stat.is_dir,
            mtime: stat.mtime,
            size: if stat.is_dir { 0 } else { stat.size },
        });
    }
    Ok(out)
}

pub(crate) fn normalize_dir_query(dir: &str) -> chan_workspace::Result<String> {
    let trimmed = dir.trim_matches('/');
    if trimmed.is_empty() || trimmed == "." {
        return Ok(String::new());
    }
    chan_workspace::fs_ops::validate_rel(trimmed)?;
    Ok(trimmed.to_string())
}

pub(crate) fn join_rel(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_string()
    } else {
        format!("{parent}/{name}")
    }
}

#[derive(Serialize)]
pub(crate) struct FileResponse {
    pub(crate) path: String,
    pub(crate) content: String,
    pub(crate) mtime: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) mtime_ns: Option<String>,
    pub(crate) authority_version: Option<u64>,
    /// The id of the document session object `authority_version` counts
    /// in. Absent where the path has no document session: a version of a
    /// drawing session names no object.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) authority_epoch: Option<String>,
    pub(crate) disk_conflicted: bool,
    /// While `disk_conflicted`, the disk side of the session's conflict: the
    /// file's time as a decimal string, or null where that side is a gone
    /// file. Absent otherwise. An overwrite names it back as
    /// `disk_mtime_ns`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) conflict_disk_mtime_ns: Option<Option<String>>,
    /// While `disk_conflicted`, the name of that disk side: an opaque string
    /// that moves whenever the side's bytes or its time do, so it tells
    /// apart two sides at one time. Absent otherwise. An overwrite names it
    /// back as `disk_side`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) conflict_disk_side: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) path_class: Option<chan_workspace::PathClass>,
    /// Filesystem-level writability. False when the path lacks the
    /// user-write bit (e.g. `chmod -w`); the editor uses this to
    /// lock the per-tab read mode regardless of user choice. Sourced
    /// from `metadata().permissions().readonly()` on the resolved
    /// workspace-internal path so symlink escapes are still refused
    /// upstream by chan-workspace.
    pub(crate) writable: bool,
    /// One server-owned threshold shared by buffered editor reads and the
    /// incremental indexer. The chunked read still reports it so clients can
    /// explain why an oversized file remains streamable but is not indexed.
    pub(crate) max_editable_bytes: u64,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub(crate) enum FileStreamEvent<'a> {
    Meta {
        path: &'a str,
        size: u64,
        mtime: Option<i64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        mtime_ns: Option<String>,
        authority_version: Option<u64>,
        /// As [`FileResponse::authority_epoch`].
        #[serde(skip_serializing_if = "Option::is_none")]
        authority_epoch: Option<&'a str>,
        disk_conflicted: bool,
        /// As [`FileResponse::conflict_disk_mtime_ns`].
        #[serde(skip_serializing_if = "Option::is_none")]
        conflict_disk_mtime_ns: Option<Option<String>>,
        /// As [`FileResponse::conflict_disk_side`].
        #[serde(skip_serializing_if = "Option::is_none")]
        conflict_disk_side: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        path_class: Option<chan_workspace::PathClass>,
        writable: bool,
        max_editable_bytes: u64,
    },
    Chunk {
        content: &'a str,
        bytes: usize,
    },
    Done,
    Error {
        error: String,
    },
}

pub(crate) enum FileStreamMessage {
    Data(Bytes),
    Error(chan_workspace::ChanError),
}

fn path_class_for_wire(
    workspace: &chan_workspace::Workspace,
    rel: &str,
) -> Option<chan_workspace::PathClass> {
    match chan_workspace::fs_ops::classify_path(workspace.root(), rel) {
        Ok(class) => Some(class),
        Err(e) => {
            tracing::warn!(%rel, ?e, "path classification failed");
            None
        }
    }
}

/// Project the canonical strict write preflight onto read metadata.
/// Every caller already runs on a blocking worker.
fn workspace_path_writable(workspace: &chan_workspace::Workspace, rel: &str) -> bool {
    workspace.ensure_writable(rel).is_ok()
}

fn read_file_sync(
    workspace: &chan_workspace::Workspace,
    path: &str,
) -> chan_workspace::Result<ReadFileResult> {
    // Image / PDF paths are consumed by `<img>` / `<embed>` tags
    // pointing at this route, so they come back as raw bytes with an
    // image content-type REGARDLESS of what their content looks like.
    // Without this gate an SVG (XML text) passes the editable-text
    // content sniff below and ships as the editor's JSON envelope --
    // making every `<img src=.../api/fs/x.svg>` render broken
    // while binary formats (png/jpg) work fine. FileClass::Image's
    // own contract is read-only via `read` / `write_bytes`.
    match chan_workspace::fs_ops::classify(path) {
        chan_workspace::fs_ops::FileClass::Image | chan_workspace::fs_ops::FileClass::Pdf => {
            return Ok(ReadFileResult::Binary);
        }
        chan_workspace::fs_ops::FileClass::Other if !workspace.sniff_is_text(path) => {
            return Ok(ReadFileResult::Binary);
        }
        _ => {}
    }
    let stat = workspace.stat(path)?;
    if stat.size > chan_workspace::TEXT_WRITE_LIMIT {
        return Ok(ReadFileResult::TooLarge {
            size: stat.size,
            limit: chan_workspace::TEXT_WRITE_LIMIT,
        });
    }
    // `read_text_with_stat` applies the content-aware editable gate, so
    // an extensionless / odd-suffix text file (`.zshrc`, `*.service`)
    // reads as text here. A genuinely binary file fails the gate with
    // `NotEditableText`; that is the only error we swallow into a binary
    // read. Any other error (invalid UTF-8 deeper than the sniff window,
    // I/O failure) propagates so the editor sees the real cause.
    match workspace.read_text_with_stat(path) {
        Ok((content, stat)) => Ok(ReadFileResult::Text {
            content,
            mtime: stat.mtime,
            mtime_ns: stat.mtime_ns,
            writable: workspace_path_writable(workspace, path),
            path_class: path_class_for_wire(workspace, path),
        }),
        Err(chan_workspace::ChanError::NotEditableText(_)) => Ok(ReadFileResult::Binary),
        Err(e) => Err(e),
    }
}

fn draft_read_file_sync(pin: &DraftPin, path: &str) -> chan_workspace::Result<ReadFileResult> {
    let files = pin.workspace().draft_files()?;
    match chan_workspace::fs_ops::classify(path) {
        chan_workspace::fs_ops::FileClass::Image | chan_workspace::fs_ops::FileClass::Pdf => {
            return Ok(ReadFileResult::Binary);
        }
        chan_workspace::fs_ops::FileClass::Other if !files.sniff_is_text(path, pin.id()) => {
            return Ok(ReadFileResult::Binary);
        }
        _ => {}
    }
    let stat = files.stat(path, pin.id())?;
    if stat.size > chan_workspace::TEXT_WRITE_LIMIT {
        return Ok(ReadFileResult::TooLarge {
            size: stat.size,
            limit: chan_workspace::TEXT_WRITE_LIMIT,
        });
    }
    match files.read_text_with_stat(path, pin.id()) {
        Ok((content, stat)) => Ok(ReadFileResult::Text {
            content,
            mtime: stat.mtime,
            mtime_ns: stat.mtime_ns,
            writable: files.ensure_writable(path, pin.id()).is_ok(),
            path_class: None,
        }),
        Err(chan_workspace::ChanError::NotEditableText(_)) => Ok(ReadFileResult::Binary),
        Err(error) => Err(error),
    }
}

pub(crate) fn ndjson_bytes(event: &FileStreamEvent<'_>) -> Result<Bytes, serde_json::Error> {
    let mut line = serde_json::to_vec(event)?;
    line.push(b'\n');
    Ok(Bytes::from(line))
}

pub(crate) fn ndjson_error_bytes(error: String) -> Bytes {
    match ndjson_bytes(&FileStreamEvent::Error { error }) {
        Ok(bytes) => bytes,
        Err(e) => Bytes::from(format!(
            "{{\"type\":\"error\",\"error\":\"failed to encode stream error: {e}\"}}\n"
        )),
    }
}

fn stream_read_file_sync<F>(
    workspace: &chan_workspace::Workspace,
    path: &str,
    mut emit: F,
) -> chan_workspace::Result<()>
where
    F: FnMut(Bytes) -> bool,
{
    let mut encode_error = None;
    let result = workspace.read_text_with_stat_chunked(
        path,
        chan_workspace::TEXT_READ_CHUNK_SIZE,
        |event| {
            let event = match event {
                chan_workspace::TextReadEvent::Meta(stat) => FileStreamEvent::Meta {
                    path,
                    size: stat.size,
                    mtime: stat.mtime,
                    mtime_ns: stat.mtime_ns.map(|ns| ns.to_string()),
                    authority_version: None,
                    authority_epoch: None,
                    disk_conflicted: false,
                    conflict_disk_mtime_ns: None,
                    conflict_disk_side: None,
                    path_class: path_class_for_wire(workspace, path),
                    writable: workspace_path_writable(workspace, path),
                    max_editable_bytes: chan_workspace::TEXT_WRITE_LIMIT,
                },
                chan_workspace::TextReadEvent::Chunk(content) => FileStreamEvent::Chunk {
                    content,
                    bytes: content.len(),
                },
                chan_workspace::TextReadEvent::Done => FileStreamEvent::Done,
            };
            match ndjson_bytes(&event) {
                Ok(bytes) => emit(bytes),
                Err(e) => {
                    encode_error = Some(chan_workspace::ChanError::Io(format!(
                        "failed to encode file stream event: {e}"
                    )));
                    false
                }
            }
        },
    );
    result?;
    if let Some(e) = encode_error {
        Err(e)
    } else {
        Ok(())
    }
}

fn draft_stream_read_file_sync<F>(
    pin: &DraftPin,
    path: &str,
    mut emit: F,
) -> chan_workspace::Result<()>
where
    F: FnMut(Bytes) -> bool,
{
    let files = pin.workspace().draft_files()?;
    let mut encode_error = None;
    files.read_text_with_stat_chunked(
        path,
        pin.id(),
        chan_workspace::TEXT_READ_CHUNK_SIZE,
        |event| {
            let event = match event {
                chan_workspace::TextReadEvent::Meta(stat) => FileStreamEvent::Meta {
                    path,
                    size: stat.size,
                    mtime: stat.mtime,
                    mtime_ns: stat.mtime_ns.map(|ns| ns.to_string()),
                    authority_version: None,
                    authority_epoch: None,
                    disk_conflicted: false,
                    conflict_disk_mtime_ns: None,
                    conflict_disk_side: None,
                    path_class: None,
                    writable: files.ensure_writable(path, pin.id()).is_ok(),
                    max_editable_bytes: chan_workspace::TEXT_WRITE_LIMIT,
                },
                chan_workspace::TextReadEvent::Chunk(content) => FileStreamEvent::Chunk {
                    content,
                    bytes: content.len(),
                },
                chan_workspace::TextReadEvent::Done => FileStreamEvent::Done,
            };
            match ndjson_bytes(&event) {
                Ok(bytes) => emit(bytes),
                Err(error) => {
                    encode_error = Some(chan_workspace::ChanError::Io(format!(
                        "failed to encode draft stream event: {error}"
                    )));
                    false
                }
            }
        },
    )?;
    encode_error.map_or(Ok(()), Err)
}

pub(crate) enum BinaryPlan {
    Full(BoundedFileReader),
    Partial(BoundedFileReader),
    Unsatisfiable(FileStat),
}

/// What a workspace download resolves to: a bounded file plan, or a directory
/// tree or inert symlink ready to archive.
enum DownloadPayload {
    File(BinaryPlan),
    Archive,
}

fn download_path_sync(
    workspace: &chan_workspace::Workspace,
    path: &str,
    range_header: Option<&str>,
) -> chan_workspace::Result<DownloadPayload> {
    let stat = workspace.stat(path)?;
    if stat.is_dir
        || matches!(
            workspace.classify_workspace_path(path)?,
            chan_workspace::WorkspacePath::Special(chan_workspace::PathKind::Symlink)
        )
    {
        // Pre-flight the tree before streaming so an unreadable entry or an
        // encoded archive over the ceiling fails before a body starts.
        #[cfg(test)]
        file_browser_listing_tests::remove_before_download_preflight(workspace, path);
        let encoded_bytes = verify_readable_workspace_tree(workspace, path)?;
        let limit = workspace.transfer_max_bytes();
        if encoded_bytes > limit {
            return Err(chan_workspace::ChanError::WriteTooLarge {
                kind: "archive",
                size: encoded_bytes,
                limit,
            });
        }
        Ok(DownloadPayload::Archive)
    } else {
        binary_plan_sync(workspace, path, range_header).map(DownloadPayload::File)
    }
}

/// Header-shaped facts from an admitted download plan, carried out of the job
/// so the route can build headers while the reader stays inside the job that
/// streams it. Mirrors `BinaryPlan`'s variants rather than flattening them:
/// the whole-file case and a `Range` that happens to span the whole file
/// produce identical bytes and an identical `Content-Length`, and differ only
/// in status and `Content-Range`, so the Full-versus-Partial decision
/// `RangeOutcome` already made is carried here rather than re-derived from
/// `start` and `len`, which cannot distinguish them.
enum PlannedWorkspaceDownload {
    Full {
        len: u64,
        stat: FileStat,
    },
    Partial {
        start: u64,
        len: u64,
        stat: FileStat,
    },
    Unsatisfiable {
        stat: FileStat,
    },
    Archive {
        name: String,
    },
}

/// Admit one workspace download to the transfer lane and stream it.
///
/// Planning opens the file or pre-flights a whole tree, which is real work and
/// belongs on the transfer lane rather than the pool serving editor saves and
/// terminal spawns. Plan and stream ride ONE admission: the job reports its
/// plan over a oneshot so headers can be built, then keeps going into the body.
/// Submitting them separately would make a single request cost two admissions
/// against a bound that counts requests.
///
/// An admission refusal is returned before the job exists, so a declined
/// download has not opened a file or walked a tree. A plan refusal runs inside
/// the admitted job but precedes the first response byte. Past that point every
/// early return drops the job, which cancels it and releases its slot.
async fn stream_planned_workspace_download_tracked(
    bulk: &crate::bulk_transfer::BulkTransferTenant,
    events: Option<tokio::sync::broadcast::Sender<String>>,
    mut tracking: Option<crate::routes::transfer::TransferTracking>,
    workspace: Arc<chan_workspace::Workspace>,
    path: String,
    range_header: Option<String>,
) -> Response {
    let registration = tracking
        .as_mut()
        .and_then(crate::routes::transfer::TransferTracking::take_registration);
    let (tx, rx) = mpsc::channel::<std::io::Result<Bytes>>(8);
    let (plan_tx, plan_rx) =
        tokio::sync::oneshot::channel::<chan_workspace::Result<PlannedWorkspaceDownload>>();
    let archive_name = download_filename(&path);
    // The job takes the request path; headers are built from this copy.
    let header_path = path.clone();
    let job = match bulk.submit(move |cancel| {
        let payload = match download_path_sync(&workspace, &path, range_header.as_deref()) {
            Ok(payload) => payload,
            Err(e) => {
                let _ = plan_tx.send(Err(e));
                return;
            }
        };
        match payload {
            DownloadPayload::File(plan) => {
                // The reader carries the framing, so the declared length and
                // the streamed bytes come from the same `slice()`.
                let (planned, reader) = match plan {
                    BinaryPlan::Full(reader) => {
                        let (_, len) = reader.slice();
                        let stat = reader.stat().clone();
                        (PlannedWorkspaceDownload::Full { len, stat }, Some(reader))
                    }
                    BinaryPlan::Partial(reader) => {
                        let (start, len) = reader.slice();
                        let stat = reader.stat().clone();
                        (
                            PlannedWorkspaceDownload::Partial { start, len, stat },
                            Some(reader),
                        )
                    }
                    BinaryPlan::Unsatisfiable(stat) => {
                        (PlannedWorkspaceDownload::Unsatisfiable { stat }, None)
                    }
                };
                if plan_tx.send(Ok(planned)).is_err() {
                    return;
                }
                let Some(reader) = reader else { return };
                send_reader_into(&tx, cancel, reader);
            }
            DownloadPayload::Archive => {
                #[cfg(test)]
                file_browser_listing_tests::grow_after_download_preflight(&workspace, &path);
                let limit = workspace.transfer_max_bytes();
                let build_ws = workspace;
                let build_path = path;
                let build_name = archive_name;
                if plan_tx
                    .send(Ok(PlannedWorkspaceDownload::Archive {
                        name: build_name.clone(),
                    }))
                    .is_err()
                {
                    return;
                }
                // Builds into this job's channel rather than through
                // `stream_tar_response_tracked`, which would submit again.
                crate::routes::transfer::build_tar_into(&tx, cancel, limit, move |builder| {
                    append_workspace_to_archive(builder, &build_ws, &build_path, &build_name)
                        .map_err(|e| std::io::Error::other(e.to_string()))
                });
            }
        }
    }) {
        Ok(job) => job,
        Err(full) => return full.into_response(),
    };
    let (alive_tx, alive_rx) = tokio::sync::oneshot::channel::<Infallible>();
    if let (Some(events), Some(tracking)) = (events, tracking) {
        crate::routes::ws::spawn_transfer_queue_reporter(
            events,
            tracking.window_id,
            tracking.transfer_id,
            job.tracker(),
            alive_rx,
        );
    }
    let planned = match plan_rx.await {
        Ok(Ok(planned)) => planned,
        // The plan ran on an admitted job, so a failure here is reported after
        // the transfer genuinely occupied a slot. Returning drops the job.
        Ok(Err(error @ chan_workspace::ChanError::WriteTooLarge { .. })) => {
            return err_from(&error)
        }
        Ok(Err(error)) => return err(StatusCode::BAD_REQUEST, error.to_string()),
        Err(_) => {
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "download plan did not report".into(),
            )
        }
    };
    let body = crate::routes::transfer::download_body(rx, job, alive_tx, registration);
    planned_workspace_download_response(&path_for_headers(&planned, &header_path), planned, body)
}

/// Drain a bounded reader into the job's channel on the calling thread, which
/// is the lane worker. Handing the reader to a pool task instead would cost a
/// slot AND a task for one request.
///
/// Cancellation and stalled sends stop the worker. Read errors travel in the
/// byte channel; the response also checks the job outcome so cancellation
/// cannot become a clean end when a full channel refuses an error item.
fn send_reader_into(
    tx: &mpsc::Sender<std::io::Result<Bytes>>,
    cancel: &crate::bulk_transfer::BulkCancel,
    mut reader: BoundedFileReader,
) {
    for next in reader.by_ref() {
        if cancel.is_cancelled() {
            let _ = tx.try_send(Err(std::io::Error::other(
                "transfer cancelled before the declared length was streamed",
            )));
            return;
        }
        let message = next
            .map(Bytes::from)
            .map_err(|error| std::io::Error::other(error.to_string()));
        let terminal = message.is_err();
        if cancel.send(tx, message).is_err() || terminal {
            return;
        }
    }
}

/// The response path's view of the download name. A file keeps the request
/// path so content sniffing and disposition match what was asked for; an
/// archive is named for the directory it wraps.
fn path_for_headers(planned: &PlannedWorkspaceDownload, path: &str) -> String {
    match planned {
        PlannedWorkspaceDownload::Archive { name } => name.clone(),
        _ => path.to_string(),
    }
}

/// Build the download response from the carried plan facts. Header framing
/// comes from the same `slice()` the job is streaming, never from a second
/// stat, so `Content-Length` cannot disagree with the bytes.
fn planned_workspace_download_response(
    name: &str,
    planned: PlannedWorkspaceDownload,
    body: Body,
) -> Response {
    let mut response = match planned {
        PlannedWorkspaceDownload::Full { len, stat } => {
            let mut response = Response::new(body);
            response.headers_mut().insert(
                header::CONTENT_LENGTH,
                len.to_string()
                    .parse()
                    .expect("file size is a valid header"),
            );
            response.headers_mut().insert(
                header::ETAG,
                strong_file_etag(&stat)
                    .parse()
                    .expect("etag is header-safe"),
            );
            response
        }
        PlannedWorkspaceDownload::Partial { start, len, stat } => {
            let total = stat.size;
            let mut response = Response::new(body);
            *response.status_mut() = StatusCode::PARTIAL_CONTENT;
            response.headers_mut().insert(
                header::CONTENT_RANGE,
                format!("bytes {start}-{}/{total}", start + len - 1)
                    .parse()
                    .expect("content range is header-safe"),
            );
            response.headers_mut().insert(
                header::CONTENT_LENGTH,
                len.to_string()
                    .parse()
                    .expect("file size is a valid header"),
            );
            response.headers_mut().insert(
                header::ETAG,
                strong_file_etag(&stat)
                    .parse()
                    .expect("etag is header-safe"),
            );
            response
        }
        PlannedWorkspaceDownload::Unsatisfiable { stat } => {
            let mut response = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
            response.headers_mut().insert(
                header::CONTENT_RANGE,
                format!("bytes */{}", stat.size)
                    .parse()
                    .expect("content range is header-safe"),
            );
            response.headers_mut().insert(
                header::ETAG,
                strong_file_etag(&stat)
                    .parse()
                    .expect("etag is header-safe"),
            );
            response
        }
        PlannedWorkspaceDownload::Archive { name } => {
            let mut response = Response::new(body);
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                "application/x-tar".parse().expect("static header value"),
            );
            response.headers_mut().insert(
                header::CONTENT_DISPOSITION,
                content_disposition_archive(&name)
                    .parse()
                    .expect("archive filename is header-safe"),
            );
            // The archive is an attachment, so it takes nosniff. It always
            // declares a tar, whatever its root is named, so it takes no
            // sandbox CSP.
            response.headers_mut().insert(
                "x-content-type-options",
                "nosniff".parse().expect("static header value"),
            );
            return response;
        }
    };
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        content_type_for(name)
            .parse()
            .expect("known content type is header-safe"),
    );
    response
        .headers_mut()
        .insert(header::ACCEPT_RANGES, "bytes".parse().unwrap());
    response.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        content_disposition_attachment(name)
            .parse()
            .expect("download filename is header-safe"),
    );
    response.headers_mut().insert(
        "x-content-type-options",
        "nosniff".parse().expect("static header value"),
    );
    if is_active_content_path(name) {
        response.headers_mut().insert(
            header::CONTENT_SECURITY_POLICY,
            "sandbox".parse().expect("static header value"),
        );
    }
    response
}

/// Unadmitted whole-plan download, retained for the plan-shape tests. The
/// served download path admits to the transfer lane instead, so this has no
/// production caller.
#[cfg(test)]
fn stream_binary_download(path: &str, plan: BinaryPlan) -> Response {
    stream_binary_plan(
        crate::bulk_transfer::test_support::uncancelled(),
        path,
        plan,
        true,
        None,
    )
}

#[cfg(test)]
fn stream_binary_download_with_completion(
    path: &str,
    reader: BoundedFileReader,
) -> (Response, tokio::sync::oneshot::Receiver<()>) {
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    (
        stream_binary_plan(
            crate::bulk_transfer::test_support::uncancelled(),
            path,
            BinaryPlan::Full(reader),
            true,
            Some(done_tx),
        ),
        done_rx,
    )
}

pub(crate) fn stream_binary_plan(
    signal: crate::bulk_transfer::BulkCancel,
    path: &str,
    plan: BinaryPlan,
    attachment: bool,
    completion: Option<tokio::sync::oneshot::Sender<()>>,
) -> Response {
    stream_binary_plan_with_pin(signal, path, plan, attachment, completion, None)
}

fn stream_binary_plan_with_pin(
    signal: crate::bulk_transfer::BulkCancel,
    path: &str,
    plan: BinaryPlan,
    attachment: bool,
    completion: Option<tokio::sync::oneshot::Sender<()>>,
    mut pin: Option<DraftPin>,
) -> Response {
    let mut response = match plan {
        BinaryPlan::Full(reader) => {
            let len = reader.slice().1;
            let etag = strong_file_etag(reader.stat());
            let mut response =
                Response::new(bounded_reader_body(signal, reader, completion, pin.take()));
            response.headers_mut().insert(
                header::CONTENT_LENGTH,
                len.to_string()
                    .parse()
                    .expect("file size is a valid header"),
            );
            response
                .headers_mut()
                .insert(header::ETAG, etag.parse().expect("etag is header-safe"));
            response
        }
        BinaryPlan::Partial(reader) => {
            let total = reader.stat().size;
            let etag = strong_file_etag(reader.stat());
            let (start, len) = reader.slice();
            let mut response =
                Response::new(bounded_reader_body(signal, reader, completion, pin.take()));
            *response.status_mut() = StatusCode::PARTIAL_CONTENT;
            response.headers_mut().insert(
                header::CONTENT_RANGE,
                format!("bytes {start}-{}/{total}", start + len - 1)
                    .parse()
                    .expect("content range is header-safe"),
            );
            response.headers_mut().insert(
                header::CONTENT_LENGTH,
                len.to_string()
                    .parse()
                    .expect("file size is a valid header"),
            );
            response
                .headers_mut()
                .insert(header::ETAG, etag.parse().expect("etag is header-safe"));
            response
        }
        BinaryPlan::Unsatisfiable(stat) => {
            let etag = strong_file_etag(&stat);
            let mut response = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
            response.headers_mut().insert(
                header::CONTENT_RANGE,
                format!("bytes */{}", stat.size)
                    .parse()
                    .expect("content range is header-safe"),
            );
            response
                .headers_mut()
                .insert(header::ETAG, etag.parse().expect("etag is header-safe"));
            response
        }
    };
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        content_type_for(path)
            .parse()
            .expect("known content type is header-safe"),
    );
    response
        .headers_mut()
        .insert(header::ACCEPT_RANGES, "bytes".parse().unwrap());
    if attachment || is_active_content_path(path) {
        response.headers_mut().insert(
            header::CONTENT_DISPOSITION,
            content_disposition_attachment(path)
                .parse()
                .expect("download filename is header-safe"),
        );
    }
    if is_active_content_path(path) {
        response.headers_mut().insert(
            header::CONTENT_SECURITY_POLICY,
            "sandbox".parse().expect("static header value"),
        );
    }
    if attachment || is_active_content_path(path) {
        response.headers_mut().insert(
            "x-content-type-options",
            "nosniff".parse().expect("static header value"),
        );
    }
    response
}

fn strong_file_etag(stat: &FileStat) -> String {
    let modified = stat
        .mtime_ns
        .or_else(|| stat.mtime.map(|secs| secs.saturating_mul(1_000_000_000)));
    format!("\"{:x}-{}\"", stat.size, modified.unwrap_or_default())
}

/// Bridge a synchronous bounded reader onto a response body. The blocking
/// task reads chunks on its own pool thread under the stall bound; dropping
/// the response closes the channel so the next send stops the bridge and
/// releases the reader's file handle.
fn bounded_reader_body(
    signal: crate::bulk_transfer::BulkCancel,
    mut reader: BoundedFileReader,
    completion: Option<tokio::sync::oneshot::Sender<()>>,
    pin: Option<DraftPin>,
) -> Body {
    crate::stream_bridge::StreamBridge::spawn(signal, move |chunks| {
        let _pin = pin;
        for next in reader.by_ref() {
            let message = next
                .map(Bytes::from)
                .map_err(|error| std::io::Error::other(error.to_string()));
            let terminal = message.is_err();
            if !chunks.send(message) || terminal {
                break;
            }
        }
        // Close the reader's file handle before signaling test completion.
        drop(reader);
        if let Some(completion) = completion {
            let _ = completion.send(());
        }
    })
    .into_raw_body()
}

/// Pre-flight for a directory download: confirm every file in the tree is
/// readable and return the encoded archive size before any response body
/// starts. Walks via `Workspace::list` with the same archive paths and filter as
/// `append_workspace_to_archive`, and includes headers, long-name and long-link
/// extensions, content padding, and termination blocks.
///
/// Regular files are opened through the same bounded reader as the archive
/// walk. Symlinks remain inert and contribute their header and stored target.
fn verify_readable_workspace_tree(
    workspace: &chan_workspace::Workspace,
    rel: &str,
) -> chan_workspace::Result<u64> {
    let archive_name = download_filename(rel);
    verify_readable_workspace_entry(workspace, rel, &archive_name)
        .map(|size| size.saturating_add(crate::routes::transfer::TAR_END_OF_ARCHIVE_BYTES))
}

fn verify_readable_workspace_entry(
    workspace: &chan_workspace::Workspace,
    rel: &str,
    archive_rel: &str,
) -> chan_workspace::Result<u64> {
    match workspace
        .classify_workspace_path(rel)
        .map_err(|e| name_preflight_path(rel, e))?
    {
        chan_workspace::WorkspacePath::Special(chan_workspace::PathKind::Symlink) => {
            let target = workspace
                .read_link_contents(rel)
                .map_err(|e| name_preflight_path(rel, e))?;
            Ok(crate::routes::transfer::tar_entry_encoded_size(
                std::path::Path::new(archive_rel),
                Some(&target),
                0,
            ))
        }
        chan_workspace::WorkspacePath::Directory(_) => {
            let mut encoded_bytes = crate::routes::transfer::tar_entry_encoded_size(
                std::path::Path::new(archive_rel),
                None,
                0,
            );
            for child in workspace
                .list(rel)
                .map_err(|e| name_preflight_path(rel, e))?
            {
                let child_rel = join_rel(rel.trim_matches('/'), &child.name);
                let child_archive = join_rel(archive_rel, &child.name);
                encoded_bytes = encoded_bytes.saturating_add(verify_readable_workspace_entry(
                    workspace,
                    &child_rel,
                    &child_archive,
                )?);
            }
            Ok(encoded_bytes)
        }
        _ => {
            let size = workspace
                .read_bytes_bounded(rel)
                .map_err(|e| name_preflight_path(rel, e))?
                .stat()
                .size;
            Ok(crate::routes::transfer::tar_entry_encoded_size(
                std::path::Path::new(archive_rel),
                None,
                size,
            ))
        }
    }
}

/// Name the offending path in a preflight failure. The typed refusals carry
/// their own path; a bare `Io` error is an errno with nothing in it, and a
/// download that fails has to say which entry stopped it.
fn name_preflight_path(rel: &str, error: chan_workspace::ChanError) -> chan_workspace::ChanError {
    match error {
        chan_workspace::ChanError::NotFound(message) => {
            chan_workspace::ChanError::NotFound(format!("cannot read {rel}: {message}"))
        }
        chan_workspace::ChanError::Io(message) => {
            chan_workspace::ChanError::Io(format!("cannot read {rel}: {message}"))
        }
        other => other,
    }
}

pub(crate) fn download_filename(path: &str) -> String {
    let raw = path
        .rsplit('/')
        .find(|segment| !segment.is_empty())
        .unwrap_or("download");
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch == '"' || ch == '\\' || ch == ':' || ch.is_control() {
            out.push('_');
        } else {
            out.push(ch);
        }
    }
    if out.trim().is_empty() {
        "download".to_string()
    } else {
        out
    }
}

pub(crate) fn content_disposition_attachment(path: &str) -> String {
    format!("attachment; filename=\"{}\"", download_filename(path))
}

fn download_archive_filename(path: &str) -> String {
    let name = download_filename(path);
    if name.to_ascii_lowercase().ends_with(".tar") {
        name
    } else {
        format!("{name}.tar")
    }
}

pub(crate) fn content_disposition_archive(path: &str) -> String {
    format!(
        "attachment; filename=\"{}\"",
        download_archive_filename(path)
    )
}

/// Append a workspace file, directory tree, or inert symlink to a tar builder. Generic over the writer
/// so the same walk feeds both the on-the-fly download stream (a channel-backed
/// writer) and tests (a `Vec`). Walks via `Workspace::list` to honor the
/// workspace's `.chan`/`.git` filter.
pub(crate) fn append_workspace_to_archive<W: std::io::Write>(
    builder: &mut tar::Builder<W>,
    workspace: &chan_workspace::Workspace,
    source_rel: &str,
    archive_rel: &str,
) -> chan_workspace::Result<()> {
    match workspace.classify_workspace_path(source_rel)? {
        chan_workspace::WorkspacePath::Special(chan_workspace::PathKind::Symlink) => {
            let target = workspace.read_link_contents(source_rel)?;
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_size(0);
            header.set_mode(0o777);
            builder.append_link(&mut header, archive_rel, target)?;
        }
        chan_workspace::WorkspacePath::Directory(_) => {
            append_archive_dir(builder, archive_rel)?;
            for child in workspace.list(source_rel)? {
                let child_source = join_rel(source_rel.trim_matches('/'), &child.name);
                let child_archive = join_rel(archive_rel, &child.name);
                append_workspace_to_archive(builder, workspace, &child_source, &child_archive)?;
            }
        }
        _ => append_archive_file(
            builder,
            archive_rel,
            workspace.read_bytes_bounded(source_rel)?,
        )?,
    }
    Ok(())
}

fn append_archive_dir<W: std::io::Write>(
    builder: &mut tar::Builder<W>,
    archive_rel: &str,
) -> chan_workspace::Result<()> {
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Directory);
    header.set_size(0);
    header.set_mode(0o755);
    header.set_cksum();
    builder.append_data(&mut header, archive_rel, std::io::empty())?;
    Ok(())
}

fn append_archive_file<W: std::io::Write>(
    builder: &mut tar::Builder<W>,
    archive_rel: &str,
    reader: BoundedFileReader,
) -> chan_workspace::Result<()> {
    let size = reader.stat().size;
    let mut header = tar::Header::new_gnu();
    header.set_size(size);
    header.set_mode(0o644);
    header.set_cksum();
    builder.append_data(&mut header, archive_rel, BoundedReaderIo::new(reader))?;
    Ok(())
}

struct BoundedReaderIo {
    reader: BoundedFileReader,
    chunk: Vec<u8>,
    offset: usize,
}

impl BoundedReaderIo {
    fn new(reader: BoundedFileReader) -> Self {
        Self {
            reader,
            chunk: Vec::new(),
            offset: 0,
        }
    }
}

impl std::io::Read for BoundedReaderIo {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if self.offset < self.chunk.len() {
                let count = buf.len().min(self.chunk.len() - self.offset);
                buf[..count].copy_from_slice(&self.chunk[self.offset..self.offset + count]);
                self.offset += count;
                return Ok(count);
            }
            match self.reader.next() {
                Some(Ok(chunk)) => {
                    self.chunk = chunk;
                    self.offset = 0;
                }
                Some(Err(error)) => return Err(std::io::Error::other(error.to_string())),
                None => return Ok(0),
            }
        }
    }
}

/// Outcome of resolving a request's `Range` header against a file's size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RangeOutcome {
    /// No header, a non-`bytes` unit, a syntactically invalid value, or
    /// a multi-range request: serve the complete file as a plain 200.
    /// RFC 9110 requires ignoring invalid `Range` headers and allows
    /// answering any `Range` with the full representation.
    Full,
    /// One satisfiable byte range, resolved to a concrete window.
    Slice { start: u64, len: u64 },
    /// A syntactically valid range no byte of the file satisfies: 416.
    Unsatisfiable,
}

/// Resolve a `Range` header value against `size`. Single-range
/// `bytes=` forms only (`A-B`, `A-`, `-N`); anything else degrades to
/// `Full`, never to an error, because a range-blind response is always
/// a correct one.
pub(crate) fn resolve_range(header: Option<&str>, size: u64) -> RangeOutcome {
    let Some(value) = header else {
        return RangeOutcome::Full;
    };
    let Some(spec) = value.trim().strip_prefix("bytes=") else {
        return RangeOutcome::Full;
    };
    let spec = spec.trim();
    if spec.contains(',') {
        return RangeOutcome::Full;
    }
    let Some((start_text, end_text)) = spec.split_once('-') else {
        return RangeOutcome::Full;
    };
    if start_text.is_empty() {
        // Suffix form `-N`: the final N bytes. `-0` is well-formed but
        // matches nothing, as does any suffix of an empty file.
        let Ok(suffix) = end_text.parse::<u64>() else {
            return RangeOutcome::Full;
        };
        if suffix == 0 || size == 0 {
            return RangeOutcome::Unsatisfiable;
        }
        let start = size.saturating_sub(suffix);
        return RangeOutcome::Slice {
            start,
            len: size - start,
        };
    }
    let Ok(start) = start_text.parse::<u64>() else {
        return RangeOutcome::Full;
    };
    if start >= size {
        return RangeOutcome::Unsatisfiable;
    }
    if end_text.is_empty() {
        // Open form `A-`: from A to EOF.
        return RangeOutcome::Slice {
            start,
            len: size - start,
        };
    }
    let Ok(end) = end_text.parse::<u64>() else {
        return RangeOutcome::Full;
    };
    if end < start {
        return RangeOutcome::Full;
    }
    RangeOutcome::Slice {
        start,
        len: end.min(size - 1) - start + 1,
    }
}

/// Resolve one file into a bounded whole/slice reader. A second stat from the
/// opened handle remains authoritative for response framing when the file
/// changes between range planning and open.
fn binary_plan_sync(
    workspace: &chan_workspace::Workspace,
    path: &str,
    range_header: Option<&str>,
) -> chan_workspace::Result<BinaryPlan> {
    let stat = workspace.stat(path)?;
    // A directory reaches the whole-file open so it fails with the canonical
    // not-a-regular-file error instead of resolving a range against a
    // directory size.
    let outcome = if stat.is_dir {
        RangeOutcome::Full
    } else {
        resolve_range(range_header, stat.size)
    };
    match outcome {
        RangeOutcome::Full => workspace.read_bytes_bounded(path).map(BinaryPlan::Full),
        RangeOutcome::Slice { start, len } => workspace
            .read_bytes_bounded_slice(path, start, len)
            .map(|reader| {
                // The handle's own window is authoritative; a file truncated
                // between stat and open can empty it, and an empty 206 is a lie.
                if reader.slice().1 == 0 {
                    BinaryPlan::Unsatisfiable(reader.stat().clone())
                } else {
                    BinaryPlan::Partial(reader)
                }
            }),
        RangeOutcome::Unsatisfiable => Ok(BinaryPlan::Unsatisfiable(stat)),
    }
}

fn draft_binary_plan_sync(
    pin: &DraftPin,
    path: &str,
    range_header: Option<&str>,
) -> chan_workspace::Result<BinaryPlan> {
    let files = pin.workspace().draft_files()?;
    let stat = files.stat(path, pin.id())?;
    let outcome = if stat.is_dir {
        RangeOutcome::Full
    } else {
        resolve_range(range_header, stat.size)
    };
    match outcome {
        RangeOutcome::Full => files
            .read_bytes_bounded(path, pin.id())
            .map(BinaryPlan::Full),
        RangeOutcome::Slice { start, len } => files
            .read_bytes_bounded_slice(path, pin.id(), start, len)
            .map(|reader| {
                if reader.slice().1 == 0 {
                    BinaryPlan::Unsatisfiable(reader.stat().clone())
                } else {
                    BinaryPlan::Partial(reader)
                }
            }),
        RangeOutcome::Unsatisfiable => Ok(BinaryPlan::Unsatisfiable(stat)),
    }
}

async fn draft_binary_stream_response(
    signal: crate::bulk_transfer::BulkCancel,
    pin: DraftPin,
    path: String,
    range_header: Option<String>,
    attachment: bool,
) -> Response {
    let plan_path = path.clone();
    let result = run_blocking("draft binary read", move || {
        let plan = draft_binary_plan_sync(&pin, &plan_path, range_header.as_deref())?;
        Ok::<_, chan_workspace::ChanError>((plan, pin))
    })
    .await;
    match result {
        Ok(Ok((plan, pin))) => {
            stream_binary_plan_with_pin(signal, &path, plan, attachment, None, Some(pin))
        }
        Ok(Err(error)) => err_from(&error),
        Err(failed) => failed.into_response(),
    }
}

/// Serve any binary file with uniform bounded range semantics. The response
/// advertises a strong validator derived from the opened representation's size
/// and nanosecond mtime. Fixed-length readers ignore later growth and turn
/// shrinkage into a body error, so a successful transfer always matches its
/// declared framing.
async fn binary_stream_response(
    signal: crate::bulk_transfer::BulkCancel,
    workspace: Arc<chan_workspace::Workspace>,
    path: String,
    range_header: Option<String>,
    attachment: bool,
) -> Response {
    let plan_path = path.clone();
    let plan = run_blocking("binary read", move || {
        binary_plan_sync(&workspace, &plan_path, range_header.as_deref())
    })
    .await;
    let plan = match plan {
        Ok(Ok(plan)) => plan,
        Ok(Err(e)) => return err_from(&e),
        Err(failed) => return failed.into_response(),
    };
    stream_binary_plan(signal, &path, plan, attachment, None)
}

#[cfg(test)]
async fn media_stream_response(
    workspace: Arc<chan_workspace::Workspace>,
    path: String,
    range_header: Option<String>,
) -> Response {
    binary_stream_response(
        crate::bulk_transfer::test_support::uncancelled(),
        workspace,
        path,
        range_header,
        false,
    )
    .await
}

#[derive(Default, Deserialize)]
pub struct ReadFileQuery {
    #[serde(default)]
    download: Option<String>,
    #[serde(default)]
    stream: Option<String>,
    #[serde(default)]
    root: Option<FileRoot>,
    #[serde(default)]
    draft_id: Option<String>,
}

pub(crate) fn query_flag(value: &Option<String>) -> bool {
    matches!(
        value.as_deref(),
        Some("1" | "true" | "TRUE" | "yes" | "YES" | "on" | "ON")
    )
}

/// The one spelling of a workspace path that the document and drawing
/// registries and the path locks key on: the path as the workspace resolves
/// it, with no leading slash and no empty or `.` segment. A route turns the
/// path it was given into this once, before it consults any of them, so
/// `./a.md`, `/a.md` and `notes//a.md` meet the session the file has.
pub(crate) fn session_path(raw: &str) -> chan_workspace::Result<String> {
    Ok(chan_workspace::fs_ops::rel_path_text(
        &chan_workspace::fs_ops::validate_rel(raw)?,
    ))
}

pub async fn api_read_file(
    State(state): State<Arc<AppState>>,
    AxumPath(path): AxumPath<String>,
    Query(query): Query<ReadFileQuery>,
    headers: HeaderMap,
) -> Response {
    if path.contains('\0') {
        return err_from(&chan_workspace::ChanError::PathEscape);
    }
    if query.root == Some(FileRoot::Filesystem) {
        if !query_flag(&query.download) {
            return err(
                StatusCode::BAD_REQUEST,
                "filesystem root is available only for transfers".into(),
            );
        }
        return crate::routes::transfer::filesystem_download_response(&state, &path, &headers)
            .await;
    }
    if query.root == Some(FileRoot::Draft) {
        return read_draft_file(&state, path, query, headers).await;
    }
    if query.draft_id.is_some() {
        return err(
            StatusCode::BAD_REQUEST,
            "draft_id requires root=draft".into(),
        );
    }
    let path = match session_path(&path) {
        Ok(path) => path,
        Err(error) => return err_from(&error),
    };
    // Editable-text files (.md / .txt) come back as FileResponse
    // JSON since the frontend's editor wants the content as a
    // string. Anything else (images, attachments) comes back as
    // raw bytes with a sniffed Content-Type so `<img src=...>`
    // pointing at /api/fs/<path> resolves correctly.
    let workspace = match state.try_workspace() {
        Ok(workspace) => workspace,
        Err(e) => return err_state(&e),
    };
    // A live doc session is the authority for this path: every read
    // mode serves the session text under the session CAS token, so a
    // client about to attach sees exactly the bytes its snapshot will
    // carry, and an old client's read-modify-PUT loop stays
    // token-consistent with the PUT divert below.
    //
    // A session in the removed state holds no text the file lacks and
    // serves nothing: the read goes to the disk, which answers a gone file
    // with 404 and a file recreated before the watcher reconciles with its
    // own text.
    if let Some(session) = state.doc_sessions.get(&path).filter(|s| !s.is_removed()) {
        return read_via_session(&workspace, session.http_read_view(), &path, &query).await;
    }
    // Same divert for a live scene session: every read mode serves the
    // scene's file form (exactly what a flush would write) under the
    // session token.
    if let Some(session) = state.scene_sessions.get(&path).filter(|s| !s.is_removed()) {
        return read_via_session(&workspace, session.http_read_view(), &path, &query).await;
    }
    let range_header = headers
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    if query_flag(&query.download) {
        let tracking =
            match crate::routes::transfer::TransferTracking::noncancellable(&headers, &state) {
                Ok(tracking) => tracking,
                Err(response) => return *response,
            };
        // Plan and stream ride one admission on the transfer lane. Planning
        // opens a file or walks a tree, so it belongs on the lane rather than
        // the ambient pool that serves editor saves and terminal spawns. The
        // tree is still pre-flighted readable inside the
        // plan, and the tar streams on the fly, so a cancel stages nothing.
        return stream_planned_workspace_download_tracked(
            &state.bulk_transfer,
            Some(state.events_tx.clone()),
            tracking,
            workspace,
            path,
            range_header,
        )
        .await;
    }

    if query_flag(&query.stream) {
        return stream_read_file_response(state.bulk_transfer.stall_signal(), workspace, path)
            .await;
    }
    disk_read_response(&state, workspace, path, range_header).await
}

/// A read of `path` from the disk in the default mode, as `GET` answers it
/// where no session serves the path: an editable text file's text and its
/// tokens as JSON, another file's bytes, and the error the read meets, 404
/// for a file that is gone.
async fn disk_read_response(
    state: &Arc<AppState>,
    workspace: Arc<chan_workspace::Workspace>,
    path: String,
    range_header: Option<String>,
) -> Response {
    let read_workspace = workspace.clone();
    let path_for_read = path.clone();
    let result = run_blocking("read file", move || {
        read_file_sync(&read_workspace, &path_for_read)
    })
    .await;

    match result {
        Ok(Ok(ReadFileResult::Text {
            content,
            mtime,
            mtime_ns,
            writable,
            path_class,
        })) => Json(FileResponse {
            path_class,
            path,
            content,
            mtime,
            mtime_ns: mtime_ns.map(|ns| ns.to_string()),
            authority_version: None,
            authority_epoch: None,
            disk_conflicted: false,
            conflict_disk_mtime_ns: None,
            conflict_disk_side: None,
            writable,
            max_editable_bytes: chan_workspace::TEXT_WRITE_LIMIT,
        })
        .into_response(),
        Ok(Ok(ReadFileResult::Binary)) => {
            binary_stream_response(
                state.bulk_transfer.stall_signal(),
                workspace,
                path,
                range_header,
                false,
            )
            .await
        }
        Ok(Ok(ReadFileResult::TooLarge { size, limit })) => err(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!(
                "file is {size} bytes; buffered editor reads are limited to {limit} bytes; use ?stream=1"
            ),
        ),
        Ok(Err(e)) => err_from(&e),
        Err(failed) => failed.into_response(),
    }
}

async fn pin_draft_file(
    state: &Arc<AppState>,
    path: &str,
    id: Option<&str>,
) -> Result<DraftPin, Response> {
    let Some(id) = id.filter(|id| !id.is_empty()) else {
        return Err(err(StatusCode::BAD_REQUEST, "draft_id is required".into()));
    };
    let Some(name) = path.split('/').next().filter(|name| !name.is_empty()) else {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "draft path is required".into(),
        ));
    };
    let workspace = state.try_workspace().map_err(|error| err_state(&error))?;
    let name = name.to_string();
    let id = id.to_string();
    let result = run_blocking("pin draft file", move || workspace.pin_draft(&name, &id)).await;
    match result {
        Ok(Ok(pin)) => Ok(pin),
        Ok(Err(error)) => Err(err_from(&error)),
        Err(failed) => Err(failed.into_response()),
    }
}

async fn read_draft_file(
    state: &Arc<AppState>,
    path: String,
    query: ReadFileQuery,
    headers: HeaderMap,
) -> Response {
    let pin = match pin_draft_file(state, &path, query.draft_id.as_deref()).await {
        Ok(pin) => pin,
        Err(response) => return response,
    };
    let range_header = headers
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    if query_flag(&query.download) {
        return draft_binary_stream_response(
            state.bulk_transfer.stall_signal(),
            pin,
            path,
            range_header,
            true,
        )
        .await;
    }
    if query_flag(&query.stream) {
        return stream_read_draft_response(state.bulk_transfer.stall_signal(), pin, path).await;
    }
    let read_path = path.clone();
    let result = run_blocking("read draft file", move || {
        let result = draft_read_file_sync(&pin, &read_path)?;
        Ok::<_, chan_workspace::ChanError>((result, pin))
    })
    .await;
    match result {
        Ok(Ok((ReadFileResult::Text { content, mtime, mtime_ns, writable, path_class }, _pin))) => {
            Json(FileResponse {
                path_class,
                path,
                content,
                mtime,
                mtime_ns: mtime_ns.map(|ns| ns.to_string()),
                authority_version: None,
                authority_epoch: None,
                disk_conflicted: false,
                conflict_disk_mtime_ns: None,
                conflict_disk_side: None,
                writable,
                max_editable_bytes: chan_workspace::TEXT_WRITE_LIMIT,
            })
            .into_response()
        }
        Ok(Ok((ReadFileResult::Binary, pin))) => {
            draft_binary_stream_response(
                state.bulk_transfer.stall_signal(),
                pin,
                path,
                range_header,
                false,
            )
            .await
        }
        Ok(Ok((ReadFileResult::TooLarge { size, limit }, _pin))) => err(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("file is {size} bytes; buffered editor reads are limited to {limit} bytes; use ?stream=1"),
        ),
        Ok(Err(error)) => err_from(&error),
        Err(failed) => failed.into_response(),
    }
}

async fn stream_read_draft_response(
    signal: crate::bulk_transfer::BulkCancel,
    pin: DraftPin,
    path: String,
) -> Response {
    let mut bridge = crate::stream_bridge::StreamBridge::spawn(signal, move |frames| {
        let result = draft_stream_read_file_sync(&pin, &path, |bytes| {
            frames.send(FileStreamMessage::Data(bytes))
        });
        if let Err(error) = result {
            frames.send(FileStreamMessage::Error(error));
        }
    });
    let first = match bridge.first().await {
        Some(FileStreamMessage::Data(bytes)) => bytes,
        Some(FileStreamMessage::Error(error)) => return err_from(&error),
        None => {
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "draft stream ended before metadata".into(),
            )
        }
    };
    let body = bridge.into_body(first, |message| match message {
        FileStreamMessage::Data(bytes) => bytes,
        FileStreamMessage::Error(error) => ndjson_error_bytes(error.to_string()),
    });
    ([(header::CONTENT_TYPE, "application/x-ndjson")], body).into_response()
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum ConflictResolutionAction {
    Reload,
    Overwrite,
}

#[derive(Deserialize)]
pub struct ConflictResolutionBody {
    path: String,
    action: ConflictResolutionAction,
    /// The file root the body names. The route resolves conflicts of
    /// workspace files alone.
    #[serde(default)]
    root: Option<FileRoot>,
    #[serde(default)]
    draft_id: Option<String>,
    /// The session version the person was shown when they chose: the
    /// resolution takes its side only while the session holds it.
    #[serde(default)]
    authority_version: Option<u64>,
    /// The id of the document session object `authority_version` counts in;
    /// a resolve that names another object takes nothing. A drawing session
    /// names no object and compares none.
    #[serde(default)]
    authority_epoch: Option<String>,
    /// The disk side of the conflict the person was shown, for an overwrite:
    /// the file's time as the conflict named it, a decimal string, or null
    /// for a file that was gone. An overwrite whose file is not at that time
    /// takes nothing; a body that leaves the field out names no time. Either
    /// way an overwrite takes nothing where the file is not its conflict's
    /// disk side, by time and content, which another program's write,
    /// removal or creation of it since makes it, one that put the file's time
    /// back included. A reload does not read it.
    #[serde(default, deserialize_with = "absent_null_or_value")]
    disk_mtime_ns: Option<Option<String>>,
    /// The name of the disk side the person was shown, for an overwrite, as
    /// an answer that told the page of the conflict named it: an overwrite
    /// over a conflict that holds a side of another name takes nothing,
    /// whatever time the body names, so one chosen before the conflict took
    /// in another side, at the same time included, writes nothing over it.
    /// Compared as given; absent or null names no side. A reload does not
    /// read it.
    #[serde(default)]
    disk_side: Option<String>,
}

/// A body field that is absent (`None`, by `serde(default)`), null
/// (`Some(None)`) or a value.
fn absent_null_or_value<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

/// Resolve retained disk divergence explicitly. Ordinary PUT remains
/// non-destructive while a session is conflicted; this route is the
/// only HTTP surface that may choose either retained side.
///
/// A resolution decides only over what the page showed: one that names a
/// version, or a document's object, the session no longer holds is refused
/// with 409 `stale_resolution` and takes nothing, so a reload never discards,
/// and an overwrite never writes, text that reached the session after the
/// choice. An overwrite is refused alike, writing nothing, where the file is
/// not the disk side its conflict holds, by time and content (another
/// program wrote, removed or created it since, one that put the file's time
/// back included), not at the time the body names, or not the side whose
/// name the body names (a side the conflict took in after the page was
/// shown another). A field the body leaves out is not compared.
pub async fn api_resolve_session_conflict(
    State(state): State<Arc<AppState>>,
    Json(body): Json<ConflictResolutionBody>,
) -> Response {
    let disk_mtime_ns = match &body.disk_mtime_ns {
        None => None,
        Some(None) => Some(None),
        Some(Some(named)) => match named.trim().parse::<i64>() {
            Ok(ns) => Some(Some(ns)),
            Err(_) => {
                return err(
                    StatusCode::BAD_REQUEST,
                    "disk_mtime_ns must be a decimal nanosecond timestamp or null".into(),
                )
            }
        },
    };
    let chosen = ChosenOver {
        version: body.authority_version,
        epoch: body.authority_epoch.clone(),
        disk_mtime_ns,
        disk_side: body.disk_side.clone(),
    };
    // Ahead of both registries: they are keyed by a bare path, and a
    // draft's path can spell a user file's.
    if crate::routes::doc::names_another_root(body.root, body.draft_id.as_deref()) {
        return err(
            StatusCode::BAD_REQUEST,
            "session conflicts are resolved for workspace files only".into(),
        );
    }
    let workspace = match state.try_workspace() {
        Ok(workspace) => workspace,
        Err(e) => return err_state(&e),
    };
    // A path the workspace refuses has no session either: the 404 below.
    let path = session_path(&body.path).unwrap_or_else(|_| body.path.clone());

    // While a close, a reset or an import holds the editors, a resolve
    // changes no session, as a push or a classic write does not: 503 with
    // `Retry-After`, and the page asks again once the workspace is open.
    if let Some(session) = state.doc_sessions.get(&path) {
        // The resolve runs as a task of its own: a request dropped meanwhile
        // drops only its wait, so an overwrite whose write fails still puts
        // its conflict back, and a reload still records the state it leaves.
        let resolving = crate::routes::run_to_end("resolution", {
            let (state, workspace, session) = (
                Arc::clone(&state),
                Arc::clone(&workspace),
                Arc::clone(&session),
            );
            let (action, chosen) = (body.action, chosen.clone());
            async move {
                let editors = state.doc_sessions.freezes();
                match action {
                    // Reload deliberately works in EVERY session state, not
                    // just conflicts: it is the editor's "force reload from
                    // disk", and it must adopt the live disk rather than a
                    // retained capture that may lag further external writes.
                    // The reload records the state it leaves itself, before
                    // the reaper may close the session.
                    ConflictResolutionAction::Reload => {
                        session.reload_from_disk(&workspace, editors, &chosen).await
                    }
                    ConflictResolutionAction::Overwrite => {
                        session
                            .overwrite_conflict(&workspace, &state.self_writes, editors, &chosen)
                            .await
                    }
                }
            }
        });
        let resolved = match resolving.await {
            Ok(resolved) => resolved,
            Err(failed) => return failed.into_response(),
        };
        match resolved {
            Resolution::Resolved => {}
            Resolution::Frozen => return editors_frozen_response("resolution"),
            Resolution::Closed => return session_closed_response("resolution"),
            Resolution::Stale => return stale_resolution_response("document"),
            Resolution::Failed => {
                return err(
                    StatusCode::CONFLICT,
                    "document session conflict could not be resolved".into(),
                )
            }
        }
        // A reload that found the file gone let the session's text go and
        // left the session removed, which serves no read: the answer is the
        // disk's, as a read of the path gets, so a gone file is 404 and the
        // let-go text is never answered as the file's.
        if session.is_removed() {
            return disk_read_response(&state, workspace, path, None).await;
        }
        return read_via_session(
            &workspace,
            session.http_read_view(),
            &path,
            &ReadFileQuery::default(),
        )
        .await;
    }

    if let Some(session) = state.scene_sessions.get(&path) {
        let resolving = crate::routes::run_to_end("resolution", {
            let (state, workspace, session) = (
                Arc::clone(&state),
                Arc::clone(&workspace),
                Arc::clone(&session),
            );
            let (action, chosen) = (body.action, chosen);
            async move {
                let editors = state.scene_sessions.freezes();
                match action {
                    ConflictResolutionAction::Reload => {
                        session.reload_conflict(&workspace, editors, &chosen).await
                    }
                    ConflictResolutionAction::Overwrite => {
                        session
                            .overwrite_conflict(&workspace, &state.self_writes, editors, &chosen)
                            .await
                    }
                }
            }
        });
        let resolved = match resolving.await {
            Ok(resolved) => resolved,
            Err(failed) => return failed.into_response(),
        };
        match resolved {
            Resolution::Resolved => {}
            Resolution::Frozen => return editors_frozen_response("resolution"),
            Resolution::Closed => return session_closed_response("resolution"),
            Resolution::Stale => return stale_resolution_response("drawing"),
            Resolution::Failed => {
                return err(
                    StatusCode::CONFLICT,
                    "scene session conflict could not be resolved".into(),
                )
            }
        }
        // As for a document: a removed session serves no read.
        if session.is_removed() {
            return disk_read_response(&state, workspace, path, None).await;
        }
        return read_via_session(
            &workspace,
            session.http_read_view(),
            &path,
            &ReadFileQuery::default(),
        )
        .await;
    }

    // NOT_FOUND, not CONFLICT: the client's fallback decision hinges on
    // this. With no live session a plain re-fetch reads the disk
    // honestly; after a failed resolve on a LIVE session the diverted
    // GET would re-serve the authority, so the client must not fall
    // back there.
    err(
        StatusCode::NOT_FOUND,
        "path has no live document or scene session".into(),
    )
}

pub(crate) fn is_active_content_path(path: &str) -> bool {
    matches!(
        path.rsplit('.')
            .next()
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("svg" | "svgz" | "html" | "htm" | "xhtml" | "xml" | "pdf")
    )
}

/// Serve an attached path from its live session (doc or scene):
/// authority content under the session CAS token, in whichever of the
/// three read modes the query picked. The wire shapes are those of the
/// disk path with the authority's version filled in and, for a document
/// session, the id of the session object that counts it.
async fn read_via_session(
    workspace: &Arc<chan_workspace::Workspace>,
    view: HttpReadView,
    path: &str,
    query: &ReadFileQuery,
) -> Response {
    let HttpReadView {
        content,
        disk_mtime_ns: token,
        authority_version,
        epoch,
        disk_conflicted,
        conflict_mtime_ns,
        conflict_disk_side,
    } = view;
    let mtime = token.map(|ns| ns / 1_000_000_000);
    let mtime_ns = token.map(|ns| ns.to_string());
    let conflict_disk_mtime_ns =
        conflict_mtime_ns.map(|disk_side| disk_side.map(|ns| ns.to_string()));
    if query_flag(&query.download) {
        let mut response = (
            [
                (header::CONTENT_TYPE, content_type_for(path).to_string()),
                (
                    header::CONTENT_DISPOSITION,
                    content_disposition_attachment(path),
                ),
            ],
            content,
        )
            .into_response();
        // A session can hold any text the editable-text gate admits, HTML
        // included. Sniffing is never wanted on a download, so the nosniff
        // header is unconditional; the sandbox CSP is kept conditional on the
        // active-content predicate, matching the disk download of the same path.
        response.headers_mut().insert(
            "x-content-type-options",
            "nosniff".parse().expect("static header value"),
        );
        if is_active_content_path(path) {
            response.headers_mut().insert(
                header::CONTENT_SECURITY_POLICY,
                "sandbox".parse().expect("static header value"),
            );
        }
        return response;
    }
    // Classification and the write-bit probe touch the filesystem;
    // keep them off the async worker like every other read path.
    let ws = workspace.clone();
    let rel = path.to_string();
    let meta = run_blocking("read file metadata", move || {
        (
            path_class_for_wire(&ws, &rel),
            workspace_path_writable(&ws, &rel),
        )
    })
    .await;
    let (path_class, writable) = match meta {
        Ok(meta) => meta,
        Err(failed) => return failed.into_response(),
    };
    if query_flag(&query.stream) {
        // Meta + ONE chunk + Done: the authority text is already in
        // memory, so chunking buys nothing, but the frame sequence
        // matches the disk stream exactly.
        let frames = [
            ndjson_bytes(&FileStreamEvent::Meta {
                path,
                size: content.len() as u64,
                mtime,
                mtime_ns: mtime_ns.clone(),
                authority_version: Some(authority_version),
                authority_epoch: epoch.as_deref(),
                disk_conflicted,
                conflict_disk_mtime_ns: conflict_disk_mtime_ns.clone(),
                conflict_disk_side: conflict_disk_side.clone(),
                path_class,
                writable,
                max_editable_bytes: chan_workspace::TEXT_WRITE_LIMIT,
            }),
            ndjson_bytes(&FileStreamEvent::Chunk {
                content: &content,
                bytes: content.len(),
            }),
            ndjson_bytes(&FileStreamEvent::Done),
        ];
        let mut body = Vec::new();
        for frame in frames {
            match frame {
                Ok(bytes) => body.extend_from_slice(&bytes),
                Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
            }
        }
        return ([(header::CONTENT_TYPE, "application/x-ndjson")], body).into_response();
    }
    Json(FileResponse {
        path_class,
        path: path.to_string(),
        content,
        mtime,
        mtime_ns,
        authority_version: Some(authority_version),
        authority_epoch: epoch,
        disk_conflicted,
        conflict_disk_mtime_ns,
        conflict_disk_side,
        writable,
        max_editable_bytes: chan_workspace::TEXT_WRITE_LIMIT,
    })
    .into_response()
}

async fn stream_read_file_response(
    signal: crate::bulk_transfer::BulkCancel,
    workspace: Arc<chan_workspace::Workspace>,
    path: String,
) -> Response {
    let mut bridge = crate::stream_bridge::StreamBridge::spawn(signal, move |frames| {
        let result = stream_read_file_sync(&workspace, &path, |bytes| {
            frames.send(FileStreamMessage::Data(bytes))
        });
        if let Err(e) = result {
            frames.send(FileStreamMessage::Error(e));
        }
    });

    let first = match bridge.first().await {
        Some(FileStreamMessage::Data(bytes)) => bytes,
        Some(FileStreamMessage::Error(e)) => return err_from(&e),
        None => {
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "file stream ended before metadata".into(),
            )
        }
    };
    let body = bridge.into_body(first, |message| match message {
        FileStreamMessage::Data(bytes) => bytes,
        FileStreamMessage::Error(e) => ndjson_error_bytes(e.to_string()),
    });
    ([(header::CONTENT_TYPE, "application/x-ndjson")], body).into_response()
}

#[derive(Default, Deserialize)]
pub struct WriteFileQuery {
    #[serde(default)]
    root: Option<FileRoot>,
    #[serde(default)]
    draft_id: Option<String>,
    #[serde(default)]
    w: Option<String>,
    /// Legacy second-resolution disk CAS token.
    #[serde(default)]
    expected_mtime: Option<i64>,
    /// Preferred nanosecond disk CAS token. It remains a decimal
    /// string on the wire so browser clients never round it.
    #[serde(default)]
    expected_mtime_ns: Option<String>,
    /// Version of the live document or scene authority observed by
    /// the caller. Required with a disk token for changed content
    /// whenever an attached authority exists, except under a document
    /// session that holds no file time, where a write that names the
    /// session's object needs only its version, unless a file is at the
    /// path, which refuses it.
    #[serde(default)]
    authority_version: Option<u64>,
    /// The id of the document session object `authority_version` was read
    /// from. A write that names another object than the one holding the
    /// path is refused as the write conflict unless its text is equal;
    /// a write that names none is judged by its version and token alone.
    #[serde(default)]
    authority_epoch: Option<String>,
    /// SHA-256 of the text the write is based on, its line ends normalized
    /// to LF, as 64 hexadecimal digits: the text the tab last saw saved.
    /// Equal to the current text's (the normalized file on the disk path,
    /// the authority on a document session's), it satisfies the precondition
    /// whatever object, version or token the write names; otherwise the write
    /// is the write conflict. Under a document session that holds no file
    /// time, a write that names no disk token is refused over a file at the
    /// path whatever its base hash says. Drawings do not send it.
    #[serde(default)]
    base_sha256: Option<String>,
    /// Create only (`1` or `true`): a file at the path refuses the write as
    /// the write conflict, unless it already holds the write's text.
    #[serde(default)]
    if_absent: Option<String>,
}

#[cfg(test)]
#[derive(Deserialize)]
pub struct WriteBody {
    content: String,
    expected_mtime: Option<i64>,
    expected_mtime_ns: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct WriteResponse {
    /// Mtime after the write. Frontend stores this as the next
    /// CAS token for subsequent saves so the client and disk stay
    /// in lock-step without an extra stat round-trip.
    pub(crate) mtime: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) mtime_ns: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) authority_version: Option<u64>,
    /// As [`FileResponse::authority_epoch`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) authority_epoch: Option<String>,
    pub(crate) disk_conflicted: bool,
}

#[derive(Serialize)]
struct WriteConflictBody {
    /// Mtime currently on disk, returned so the client knows what
    /// token to use on a follow-up "overwrite" attempt without a
    /// separate stat call. None when the file disappeared between
    /// the client's last fetch and now (rare; treat as "create
    /// fresh" on the retry).
    current_mtime: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    current_mtime_ns: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    current_authority_version: Option<u64>,
    /// The id of the document session object that refused the write, for
    /// the retry to name beside `current_authority_version`.
    #[serde(skip_serializing_if = "Option::is_none")]
    current_authority_epoch: Option<String>,
    disk_conflicted: bool,
    /// Where the write met the conflict a session holds with the disk, that
    /// conflict's disk side: the file's time as a decimal string, or null
    /// where that side is a gone file. Absent otherwise. As a read's field
    /// of the same name; `current_mtime_ns` falls back to the session's
    /// token where that side is a gone file, so a page names this one back
    /// to an overwrite.
    #[serde(skip_serializing_if = "Option::is_none")]
    conflict_disk_mtime_ns: Option<Option<String>>,
    /// Beside `conflict_disk_mtime_ns`, the name of that disk side, as a
    /// read's field of the same name.
    #[serde(skip_serializing_if = "Option::is_none")]
    conflict_disk_side: Option<String>,
}

/// The write conflict's answer. `authority` is the live authority that
/// refused the write, absent on the disk path.
pub(crate) fn write_precondition_response(
    status: StatusCode,
    current_mtime_ns: Option<i64>,
    authority: Option<LiveAuthority<'_>>,
    disk_conflicted: bool,
) -> Response {
    write_refusal(status, current_mtime_ns, authority, disk_conflicted, None)
}

/// [`write_precondition_response`], naming the disk side of the conflict a
/// session holds where the write met one: its time
/// (`conflict_disk_mtime_ns`) and its name (`conflict_disk_side`).
fn write_refusal(
    status: StatusCode,
    current_mtime_ns: Option<i64>,
    authority: Option<LiveAuthority<'_>>,
    disk_conflicted: bool,
    conflict_side: Option<(Option<i64>, Option<String>)>,
) -> Response {
    let message = if status == StatusCode::PRECONDITION_REQUIRED {
        "a changed write must echo the authority version it last read"
    } else {
        "file changed on disk since it was read"
    };
    err_code(
        status,
        message.into(),
        "write_conflict",
        WriteConflictBody {
            current_mtime: current_mtime_ns.map(|ns| ns / 1_000_000_000),
            current_mtime_ns: current_mtime_ns.map(|ns| ns.to_string()),
            current_authority_version: authority.map(|authority| authority.version),
            current_authority_epoch: authority
                .and_then(|authority| authority.epoch)
                .map(str::to_string),
            disk_conflicted,
            conflict_disk_mtime_ns: conflict_side
                .as_ref()
                .map(|(time, _)| time.map(|ns| ns.to_string())),
            conflict_disk_side: conflict_side.and_then(|(_, name)| name),
        },
    )
}

fn session_write_conflict_response(
    current_mtime_ns: Option<i64>,
    authority: LiveAuthority<'_>,
    disk_conflicted: bool,
) -> Response {
    write_precondition_response(
        StatusCode::CONFLICT,
        current_mtime_ns,
        Some(authority),
        disk_conflicted,
    )
}

/// The answer to a classic write a session refused because it holds a
/// conflict with the disk whose disk side is `side` (the file's time, `None`
/// for a gone file) of the name `side_name`: 409 `write_conflict`,
/// `disk_conflicted` true, naming `current_mtime_ns` as before and the side
/// as `conflict_disk_mtime_ns` and `conflict_disk_side`.
fn session_disk_conflict_response(
    current_mtime_ns: Option<i64>,
    side: Option<i64>,
    side_name: Option<String>,
    authority: LiveAuthority<'_>,
) -> Response {
    write_refusal(
        StatusCode::CONFLICT,
        current_mtime_ns,
        Some(authority),
        true,
        Some((side, side_name)),
    )
}

pub(crate) enum RequestBodyMessage {
    Chunk(Bytes),
    Complete,
    Failed(String),
}

async fn feed_request_body(body: Body, tx: mpsc::Sender<RequestBodyMessage>) {
    let mut stream = body.into_data_stream();
    while let Some(next) = stream.next().await {
        let message = match next {
            Ok(bytes) => RequestBodyMessage::Chunk(bytes),
            Err(error) => RequestBodyMessage::Failed(error.to_string()),
        };
        let terminal = matches!(message, RequestBodyMessage::Failed(_));
        if tx.send(message).await.is_err() || terminal {
            return;
        }
    }
    let _ = tx.send(RequestBodyMessage::Complete).await;
}

async fn feed_body_until_consumed<T>(
    body: Body,
    tx: mpsc::Sender<RequestBodyMessage>,
    mut consumer: tokio::task::JoinHandle<T>,
) -> Result<T, tokio::task::JoinError> {
    let feed = feed_request_body(body, tx);
    tokio::pin!(feed);
    // A consumer can refuse while the body stays silent. A completed feed
    // still waits for the consumer to finish or discard its atomic write.
    tokio::select! {
        result = &mut consumer => result,
        () = &mut feed => consumer.await,
    }
}

pub(crate) fn stalled_body(
    destination: &str,
    received: u64,
    bound: std::time::Duration,
) -> chan_workspace::ChanError {
    chan_workspace::ChanError::BodyStalled {
        destination: destination.to_owned(),
        detail: format!("stalled after {received} bytes with no progress for {bound:?}"),
    }
}

/// Uploads and raw writes share the tenant's no-progress policy.
pub(crate) fn consume_transfer_body(
    rx: &mut mpsc::Receiver<RequestBodyMessage>,
    cancel: &crate::bulk_transfer::BulkCancel,
    destination: &str,
    write_chunk: impl FnMut(&[u8]) -> chan_workspace::Result<()>,
) -> chan_workspace::Result<()> {
    let mut received = 0u64;
    consume_body_with(
        || {
            let message = cancel.recv(rx).map_err(|error| {
                if cancel.is_stalled() {
                    stalled_body(destination, received, cancel.stall_timeout())
                } else {
                    chan_workspace::ChanError::from(error)
                }
            })?;
            if let Some(RequestBodyMessage::Chunk(bytes)) = &message {
                received = received.saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
            }
            Ok(message)
        },
        write_chunk,
    )
}

fn incomplete_body(error: String) -> chan_workspace::ChanError {
    chan_workspace::ChanError::IncompleteBody(format!("read failed: {error}"))
}

fn consume_body_with(
    mut receive: impl FnMut() -> chan_workspace::Result<Option<RequestBodyMessage>>,
    mut write_chunk: impl FnMut(&[u8]) -> chan_workspace::Result<()>,
) -> chan_workspace::Result<()> {
    loop {
        match receive()? {
            Some(RequestBodyMessage::Chunk(bytes)) => write_chunk(&bytes)?,
            Some(RequestBodyMessage::Complete) => return Ok(()),
            Some(RequestBodyMessage::Failed(error)) => {
                return Err(incomplete_body(error));
            }
            // The sender is gone without a terminal message only when the
            // request ended without its body.
            None => {
                return Err(chan_workspace::ChanError::IncompleteBody(
                    "ended before completion".into(),
                ));
            }
        }
    }
}

struct TextAccumulator {
    text: String,
    utf8_tail: Vec<u8>,
    written: u64,
    limit: u64,
}

impl TextAccumulator {
    fn new(limit: u64) -> Self {
        Self {
            text: String::new(),
            utf8_tail: Vec::with_capacity(4),
            written: 0,
            limit,
        }
    }

    fn write_chunk(&mut self, chunk: &[u8]) -> chan_workspace::Result<()> {
        let attempted = self
            .written
            .saturating_add(u64::try_from(chunk.len()).unwrap_or(u64::MAX));
        if attempted > self.limit {
            return Err(chan_workspace::ChanError::WriteTooLarge {
                kind: "text",
                size: attempted,
                limit: self.limit,
            });
        }
        let mut offset = 0usize;
        if !self.utf8_tail.is_empty() {
            let needed = utf8_width(self.utf8_tail[0])
                .ok_or_else(invalid_request_utf8)?
                .saturating_sub(self.utf8_tail.len());
            if chunk.len() < needed {
                self.utf8_tail.extend_from_slice(chunk);
                self.written = attempted;
                return Ok(());
            }
            self.utf8_tail.extend_from_slice(&chunk[..needed]);
            let text = std::str::from_utf8(&self.utf8_tail).map_err(|_| invalid_request_utf8())?;
            self.text.push_str(text);
            self.utf8_tail.clear();
            offset = needed;
        }
        match std::str::from_utf8(&chunk[offset..]) {
            Ok(text) => self.text.push_str(text),
            Err(error) if error.error_len().is_none() => {
                let valid = &chunk[offset..offset + error.valid_up_to()];
                self.text
                    .push_str(std::str::from_utf8(valid).expect("valid_up_to is valid UTF-8"));
                self.utf8_tail
                    .extend_from_slice(&chunk[offset + error.valid_up_to()..]);
            }
            Err(_) => return Err(invalid_request_utf8()),
        }
        self.written = attempted;
        Ok(())
    }

    fn finish(self) -> chan_workspace::Result<String> {
        if self.utf8_tail.is_empty() {
            Ok(self.text)
        } else {
            Err(invalid_request_utf8())
        }
    }
}

fn utf8_width(first: u8) -> Option<usize> {
    match first {
        0x00..=0x7f => Some(1),
        0xc2..=0xdf => Some(2),
        0xe0..=0xef => Some(3),
        0xf0..=0xf4 => Some(4),
        _ => None,
    }
}

fn invalid_request_utf8() -> chan_workspace::ChanError {
    chan_workspace::ChanError::Io("raw text write body is not valid UTF-8".into())
}

pub(crate) async fn read_multipart_text_field(
    field: Field<'_>,
    stall: &crate::bulk_transfer::BulkCancel,
    label: &str,
    control: Option<&crate::routes::transfer::UploadControl>,
) -> chan_workspace::Result<String> {
    const METADATA_LIMIT: u64 = 64 * 1024;
    let mut accumulator = TextAccumulator::new(METADATA_LIMIT);
    consume_multipart_field(field, stall, label, control, |bytes| {
        accumulator.write_chunk(bytes)
    })
    .await?;
    accumulator.finish()
}

async fn cancelled_or_pending(control: Option<&crate::routes::transfer::UploadControl>) {
    match control {
        Some(control) => control.cancelled().await,
        None => std::future::pending().await,
    }
}

async fn await_multipart<T>(
    read: impl std::future::Future<Output = T>,
    deadline: std::pin::Pin<&mut tokio::time::Sleep>,
    stall: &crate::bulk_transfer::BulkCancel,
    label: &str,
    received: u64,
    control: Option<&crate::routes::transfer::UploadControl>,
) -> chan_workspace::Result<T> {
    // A requested cancel wins even when data and the timer are both ready;
    // otherwise available data is progress, including at the deadline.
    tokio::select! {
        biased;
        () = cancelled_or_pending(control) => Err(crate::routes::transfer::client_cancelled_body()),
        result = read => Ok(result),
        () = deadline => Err(stalled_body(label, received, stall.stall_timeout())),
    }
}

async fn consume_multipart_field(
    mut field: Field<'_>,
    stall: &crate::bulk_transfer::BulkCancel,
    label: &str,
    control: Option<&crate::routes::transfer::UploadControl>,
    mut consume: impl FnMut(&[u8]) -> chan_workspace::Result<()>,
) -> chan_workspace::Result<u64> {
    let bound = stall.stall_timeout();
    let deadline = tokio::time::sleep(bound);
    tokio::pin!(deadline);
    let mut received = 0u64;
    while let Some(bytes) = await_multipart(
        field.chunk(),
        deadline.as_mut(),
        stall,
        label,
        received,
        control,
    )
    .await?
    .map_err(|error| chan_workspace::ChanError::Io(error.to_string()))?
    {
        consume(&bytes)?;
        if !bytes.is_empty() {
            received = received.saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
            deadline.as_mut().reset(tokio::time::Instant::now() + bound);
        }
    }
    Ok(received)
}

fn multipart_read_error(error: &chan_workspace::ChanError) -> Response {
    match error {
        chan_workspace::ChanError::BodyStalled { .. }
        | chan_workspace::ChanError::IncompleteBody(_) => err_from(error),
        _ => err(StatusCode::BAD_REQUEST, format!("multipart read: {error}")),
    }
}

pub(crate) async fn accumulate_text_body(
    body: Body,
    limit: u64,
    destination: String,
    cancel: crate::bulk_transfer::BulkCancel,
) -> chan_workspace::Result<String> {
    let (tx, mut rx) = mpsc::channel(8);
    let consumer = tokio::task::spawn_blocking(move || {
        let mut accumulator = TextAccumulator::new(limit);
        consume_transfer_body(&mut rx, &cancel, &destination, |chunk| {
            accumulator.write_chunk(chunk)
        })?;
        accumulator.finish()
    });
    feed_body_until_consumed(body, tx, consumer)
        .await
        .map_err(|error| chan_workspace::ChanError::Io(error.to_string()))?
}

/// How a write on the disk path ended without an error.
enum DiskWrite {
    /// The body replaced or created the file.
    Written(FileStat),
    /// The file already held the body: nothing was written, so a retry
    /// of a write that landed succeeds and no watcher event fires.
    Unchanged(FileStat),
    /// A document or drawing session took the path while the body was
    /// arriving: the write is refused, and the session answers for it.
    SessionTook,
    /// A close of the tenant's editors was under way at the commit
    /// ([`editors_closing`]): nothing was written, and the write is safe to
    /// send again once the workspace is open.
    Frozen,
}

/// Hashes a write's body as it streams, for the equal-body check.
struct BodyDigest {
    hasher: sha2::Sha256,
    len: u64,
}

impl BodyDigest {
    fn new() -> Self {
        use sha2::Digest;
        Self {
            hasher: sha2::Sha256::new(),
            len: 0,
        }
    }

    fn update(&mut self, chunk: &[u8]) {
        use sha2::Digest;
        self.hasher.update(chunk);
        self.len = self.len.saturating_add(chunk.len() as u64);
    }

    /// The stat of the file `file` reads, which was `size` bytes at the last
    /// look, when it holds exactly the body. Read only when the sizes agree.
    fn equals<'a>(
        self,
        size: u64,
        file: impl FnOnce() -> Option<&'a FileDigest>,
    ) -> Option<FileStat> {
        use sha2::Digest;
        let len = self.len;
        if size != len {
            return None;
        }
        let body: [u8; 32] = self.hasher.finalize().into();
        file()
            .filter(|file| file.stat.size == len && file.verbatim == body)
            .map(|file| file.stat.clone())
    }
}

/// How much of a file a judged read takes at a time.
const JUDGED_READ_CHUNK: usize = chan_workspace::BINARY_STREAM_CHUNK_SIZE;

/// The file a disk-path write is judged against, as one read of it found
/// it: the stat of the handle it read through, and the SHA-256 of its bytes,
/// verbatim and with line ends normalized. The read hashes the file a chunk
/// at a time and never holds it whole, so a file of any size is judged: a
/// legacy text file past the text write limit stays rewritable at its own
/// size, and its saves are judged as any other's.
struct FileDigest {
    stat: FileStat,
    verbatim: [u8; 32],
    normalized: [u8; 32],
}

/// A [`FileDigest`] taken from the events of a chunked text read.
struct FileDigesting {
    stat: Option<FileStat>,
    verbatim: sha2::Sha256,
    normalized: crate::self_writes::NormalizedSha256,
    done: bool,
}

impl FileDigesting {
    fn new() -> Self {
        use sha2::Digest;
        Self {
            stat: None,
            verbatim: sha2::Sha256::new(),
            normalized: crate::self_writes::NormalizedSha256::new(),
            done: false,
        }
    }

    /// Take one event of the read, which always goes on.
    fn take(&mut self, event: chan_workspace::TextReadEvent<'_>) -> bool {
        use sha2::Digest;
        match event {
            chan_workspace::TextReadEvent::Meta(stat) => self.stat = Some(stat.clone()),
            chan_workspace::TextReadEvent::Chunk(text) => {
                #[cfg(test)]
                judged_reads::note(text.len());
                self.verbatim.update(text.as_bytes());
                self.normalized.update(text.as_bytes());
            }
            chan_workspace::TextReadEvent::Done => self.done = true,
        }
        true
    }

    /// The digest of a read that reached the file's end.
    fn finish(self) -> Option<FileDigest> {
        use sha2::Digest;
        let stat = self.stat.filter(|_| self.done)?;
        Some(FileDigest {
            stat,
            verbatim: self.verbatim.finalize().into(),
            normalized: self.normalized.finalize(),
        })
    }
}

/// The digest of the file `read` streams through the chunked text read it
/// is handed, or `None` when the read fails: the file is gone, or is not
/// editable text, or not UTF-8.
fn digest_file(
    read: impl FnOnce(
        &mut dyn FnMut(chan_workspace::TextReadEvent<'_>) -> bool,
    ) -> chan_workspace::Result<()>,
) -> Option<FileDigest> {
    let mut digesting = FileDigesting::new();
    read(&mut |event| digesting.take(event)).ok()?;
    digesting.finish()
}

/// Whether the file holds `chunk` where `range`, a read of the file's bytes
/// under it, was opened: compared a block at a time, so no more of the file
/// than the chunk is read. A file that is gone or shorter does not.
fn file_holds(range: chan_workspace::Result<BoundedFileReader>, chunk: &[u8]) -> bool {
    let Ok(range) = range else {
        return false;
    };
    if range.slice().1 != chunk.len() as u64 {
        return false;
    }
    let mut at = 0;
    for block in range {
        let Ok(block) = block else {
            return false;
        };
        #[cfg(test)]
        judged_reads::note(block.len());
        let end = at + block.len();
        if chunk.get(at..end) != Some(block.as_slice()) {
            return false;
        }
        at = end;
    }
    at == chunk.len()
}

/// What the disk path's judgment of a whole body decided.
enum Judged {
    /// Write the body over the file.
    Write,
    /// The file holds the body already: nothing is written, and the answer
    /// names the file as the read that compared the two found it.
    Unchanged(FileStat),
}

/// Judge a write once its whole body is in hand, in the disk path's order:
/// an equal body succeeds as it is, then create-only, then the base hash,
/// then the token. `digest` reads the file, once at most.
fn judge_disk_write(
    stat: Option<&FileStat>,
    body: BodyDigest,
    digest: impl Fn() -> Option<FileDigest>,
    preconditions: &WritePreconditions,
) -> chan_workspace::Result<Judged> {
    let file = std::cell::OnceCell::new();
    let look = || file.get_or_init(&digest).as_ref();
    if let Some(stat) = stat {
        if let Some(read) = body.equals(stat.size, look) {
            return Ok(Judged::Unchanged(read));
        }
    }
    judge_changed_write(stat, look, preconditions).map(|()| Judged::Write)
}

/// The disk path's judgment of a body that is not the file's own text:
/// create-only, then the base hash, then the token. `file` is the file's
/// digest, read only for a base hash. A write that names a session's version
/// or object and nothing of the file is create-only here
/// ([`WritePreconditions::creates_only_without_a_session`]).
fn judge_changed_write<'a>(
    stat: Option<&FileStat>,
    file: impl Fn() -> Option<&'a FileDigest>,
    preconditions: &WritePreconditions,
) -> chan_workspace::Result<()> {
    let current_mtime_ns = stat.and_then(|stat| stat.mtime_ns);
    if stat.is_some() && preconditions.creates_only_without_a_session() {
        return Err(chan_workspace::ChanError::WriteConflict { current_mtime_ns });
    }
    // A gone or unreadable file holds no text a base can name.
    let base_matches = preconditions
        .base_sha256
        .map(|base| stat.is_some() && file().is_some_and(|file| file.normalized == base));
    // No live authority takes this write, so the id it may name is
    // compared with nothing: the base hash or the disk token decides.
    match check_write_preconditions_based(
        current_mtime_ns,
        None,
        false,
        base_matches,
        preconditions,
    ) {
        Ok(()) => Ok(()),
        Err(WritePreconditionError::Conflict) => {
            Err(chan_workspace::ChanError::WriteConflict { current_mtime_ns })
        }
        Err(WritePreconditionError::Required) => Err(chan_workspace::ChanError::Io(
            "disk write unexpectedly required an authority precondition".into(),
        )),
    }
}

/// A write the file's state at its start already refuses unless its body is
/// the file's own text. The body is compared with the file as it streams,
/// each chunk with the file's bytes under it read as the chunk arrives, so
/// the file is never held, and the refusal is answered the moment the two
/// differ, without waiting for the rest of a body that can no longer
/// succeed. The file is judged again first, so a file that became the body
/// meanwhile, or that lets a changed body through now, does not refuse it,
/// and a refusal names the file as it is. A body that matches to its end is
/// judged whole, with everything else, once it is in; one whose earlier
/// chunks met an earlier file is judged whole there too.
struct EarlyRefusal {
    /// How much of the body has met the file so far.
    seen: u64,
    current_mtime_ns: Option<i64>,
}

impl EarlyRefusal {
    /// The refusal a write would meet if its body differs from the file, or
    /// `None` when the file's state lets a changed body through. `digest`
    /// reads the file, only for a base hash.
    fn at_start(
        stat: Option<&FileStat>,
        digest: impl Fn() -> Option<FileDigest>,
        preconditions: &WritePreconditions,
    ) -> chan_workspace::Result<Option<Self>> {
        let file = std::cell::OnceCell::new();
        let look = || file.get_or_init(&digest).as_ref();
        match judge_changed_write(stat, look, preconditions) {
            Ok(()) => Ok(None),
            Err(chan_workspace::ChanError::WriteConflict { current_mtime_ns }) => Ok(Some(Self {
                seen: 0,
                current_mtime_ns,
            })),
            Err(error) => Err(error),
        }
    }

    /// The early judgment past the body's next `chunk`; `holds` says
    /// whether the file holds a chunk at a byte offset. While the file holds
    /// the body it goes on. Once the two differ, `now` judges the file as it
    /// is: a file that lets a changed body through ends the early judgment,
    /// one that holds the chunk by now takes over (the first attempt of a
    /// retried save landed meanwhile), and any other refuses the write,
    /// naming the file it judged.
    fn advance(
        mut self,
        chunk: &[u8],
        holds: impl Fn(u64, &[u8]) -> bool,
        now: impl FnOnce() -> chan_workspace::Result<Option<Self>>,
    ) -> chan_workspace::Result<Option<Self>> {
        let at = self.seen;
        let past = at + chunk.len() as u64;
        if holds(at, chunk) {
            self.seen = past;
            return Ok(Some(self));
        }
        let Some(mut now) = now()? else {
            return Ok(None);
        };
        if holds(at, chunk) {
            now.seen = past;
            Ok(Some(now))
        } else {
            Err(now.refusal())
        }
    }

    fn refusal(&self) -> chan_workspace::ChanError {
        chan_workspace::ChanError::WriteConflict {
            current_mtime_ns: self.current_mtime_ns,
        }
    }
}

/// The key a test hook of a disk-path write is registered under: the
/// workspace root, canonical as the write sees it, and the path in it.
#[cfg(test)]
fn hold_key(root: &std::path::Path, rel: &str) -> (std::path::PathBuf, String) {
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    (root, rel.to_string())
}

/// Tells a test when a disk-path write has judged the file it found at its
/// start, so the test can change the file after that judgment and before the
/// body arrives.
#[cfg(test)]
pub(super) mod early_judgment_hold {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex};

    type Key = (PathBuf, String);

    static WATCHERS: LazyLock<Mutex<HashMap<Key, tokio::sync::oneshot::Sender<()>>>> =
        LazyLock::new(Default::default);

    /// Be told once the next disk-path write of `rel` under `root` has
    /// judged the file at its start.
    pub(crate) fn watch(root: &Path, rel: &str) -> tokio::sync::oneshot::Receiver<()> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        WATCHERS
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(super::hold_key(root, rel), tx);
        rx
    }

    pub(super) fn judged(root: &Path, rel: &str) {
        let watcher = WATCHERS
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&super::hold_key(root, rel));
        if let Some(watcher) = watcher {
            let _ = watcher.send(());
        }
    }
}

/// Tells a test what a disk-path write's readers of its file
/// ([`FileDigesting::take`] and [`file_holds`]) were handed on the thread
/// that judged the write: the largest piece of the file, and the bytes of
/// all the pieces. It sees the pieces, not what a reader keeps of them.
#[cfg(test)]
pub(super) mod judged_reads {
    use std::cell::Cell;
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::mpsc::{Receiver, Sender};
    use std::sync::{LazyLock, Mutex};

    type Key = (PathBuf, String);

    /// What a judgment read of its file.
    #[derive(Clone, Copy, Debug, Default)]
    pub(crate) struct Reads {
        pub(crate) largest: usize,
        pub(crate) bytes: u64,
    }

    thread_local! {
        /// The reads of the judgment this thread runs, while a test
        /// watches it.
        static READS: Cell<Option<Reads>> = const { Cell::new(None) };
    }

    static WATCHERS: LazyLock<Mutex<HashMap<Key, Sender<Reads>>>> = LazyLock::new(Default::default);

    /// Be told what the next disk-path write of `rel` under `root` reads.
    pub(crate) fn watch(root: &Path, rel: &str) -> Receiver<Reads> {
        let (tx, rx) = std::sync::mpsc::channel();
        WATCHERS
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(super::hold_key(root, rel), tx);
        rx
    }

    /// Count the reads of the write of `rel` under `root` on this thread,
    /// when a test watches it, until the guard drops.
    pub(super) fn measure(root: &Path, rel: &str) -> Option<Measured> {
        let tx = WATCHERS
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&super::hold_key(root, rel))?;
        READS.with(|reads| reads.set(Some(Reads::default())));
        Some(Measured { tx: Some(tx) })
    }

    pub(super) struct Measured {
        tx: Option<Sender<Reads>>,
    }

    /// A measurement taken off one thread, to go on on another: a write
    /// judges its file on the thread that stages it and the one that commits
    /// it.
    pub(super) struct Carried {
        tx: Sender<Reads>,
        reads: Reads,
    }

    impl Measured {
        /// Stop counting on this thread, keeping what was counted.
        pub(super) fn carry(mut self) -> Carried {
            let reads = READS.with(Cell::take).unwrap_or_default();
            Carried {
                tx: self.tx.take().expect("a measurement carried once"),
                reads,
            }
        }
    }

    impl Carried {
        /// Go on counting on this thread, from what was counted.
        pub(super) fn resume(self) -> Measured {
            READS.with(|reads| reads.set(Some(self.reads)));
            Measured { tx: Some(self.tx) }
        }
    }

    impl Drop for Measured {
        fn drop(&mut self) {
            let reads = READS.with(Cell::take).unwrap_or_default();
            if let Some(tx) = self.tx.take() {
                let _ = tx.send(reads);
            }
        }
    }

    pub(super) fn note(len: usize) {
        READS.with(|reads| {
            if let Some(mut seen) = reads.get() {
                seen.largest = seen.largest.max(len);
                seen.bytes += len as u64;
                reads.set(Some(seen));
            }
        });
    }
}

/// Runs a test's step inside a disk-path write whose body is whole, between
/// its last look at the file's stat and the read that judges the body, so
/// the test can change the file in between.
#[cfg(test)]
pub(super) mod after_preflight_hold {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex};

    type Key = (PathBuf, String);
    type Step = Box<dyn FnOnce() + Send>;

    static STEPS: LazyLock<Mutex<HashMap<Key, Step>>> = LazyLock::new(Default::default);

    /// Run `step` in the next disk-path write of `rel` under `root`.
    pub(crate) fn set(root: &Path, rel: &str, step: Step) {
        STEPS
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(super::hold_key(root, rel), step);
    }

    pub(super) fn run(root: &Path, rel: &str) {
        let step = STEPS
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&super::hold_key(root, rel));
        if let Some(step) = step {
            step();
        }
    }
}

/// Runs a test's step in a classic write whose session a close took, after
/// the session answered that and before the write is judged again, so the
/// test can begin a freeze in between.
#[cfg(test)]
pub(super) mod judged_again_hold {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex};

    type Key = (PathBuf, String);
    type Step = Box<dyn FnOnce() + Send>;

    static STEPS: LazyLock<Mutex<HashMap<Key, Step>>> = LazyLock::new(Default::default);

    /// Run `step` before the next classic write of `rel` under `root` is
    /// judged again.
    pub(crate) fn set(root: &Path, rel: &str, step: Step) {
        STEPS
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(super::hold_key(root, rel), step);
    }

    pub(super) fn run(root: &Path, rel: &str) {
        let step = STEPS
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&super::hold_key(root, rel));
        if let Some(step) = step {
            step();
        }
    }
}

/// Runs a test's step inside a move's blocking job, after the move wrote the
/// sessions it takes and before its rename, so the test can act while the
/// move holds those paths.
#[cfg(test)]
pub(super) mod move_rename_hold {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex};

    type Key = (PathBuf, String);
    type Step = Box<dyn FnOnce() + Send>;

    static STEPS: LazyLock<Mutex<HashMap<Key, Step>>> = LazyLock::new(Default::default);

    /// Run `step` in the next move of `rel` under `root`, a transfer's
    /// included.
    pub(crate) fn set(root: &Path, rel: &str, step: Step) {
        STEPS
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(super::hold_key(root, rel), step);
    }

    /// Hold the next move of `rel` under `root` at the seam: the answer says
    /// when the move is there and lets it go.
    pub(crate) fn hold(root: &Path, rel: &str) -> crate::doc_sessions::HeldWrite {
        let (held, gate) = crate::doc_sessions::HeldWrite::new();
        set(
            root,
            rel,
            Box::new(move || {
                gate.hold();
                gate.landed();
            }),
        );
        held
    }

    pub(super) fn run(root: &Path, rel: &str) {
        let step = STEPS
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&super::hold_key(root, rel));
        if let Some(step) = step {
            step();
        }
    }
}

/// Runs a test's step where a disk-path write's staged body is dropped
/// without its commit having taken it, on the thread that drops it.
#[cfg(test)]
pub(super) mod staged_drop_hold {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex};

    type Key = (PathBuf, String);
    type Step = Box<dyn FnOnce() + Send>;

    static STEPS: LazyLock<Mutex<HashMap<Key, Step>>> = LazyLock::new(Default::default);

    /// Run `step` where the next staged body of a disk-path write of `rel`
    /// under `root` is dropped before its commit takes it.
    pub(crate) fn set(root: &Path, rel: &str, step: Step) {
        STEPS
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(super::hold_key(root, rel), step);
    }

    /// What a staged body carries: it runs the step as it drops, unless the
    /// commit took the body and disarmed it.
    pub(super) struct Probe(Option<Step>);

    impl Probe {
        pub(super) fn take(root: &Path, rel: &str) -> Self {
            Self(
                STEPS
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .remove(&super::hold_key(root, rel)),
            )
        }

        pub(super) fn disarm(mut self) {
            self.0 = None;
        }
    }

    impl Drop for Probe {
        fn drop(&mut self) {
            if let Some(step) = self.0.take() {
                step();
            }
        }
    }
}

/// The disk path of a workspace write, in two steps on the blocking pool
/// with the path's lock between them. First the body streams into a
/// temporary beside the file, and a write the file already refuses is
/// answered as soon as its body differs from the file ([`EarlyRefusal`]).
/// Then, once the body is whole, the path's lock is awaited on the runtime,
/// and the write's commit, which owns the lock, judges the write and renames
/// it over the file. An attach holds the same lock from before its disk read
/// through its insert, so a document or drawing session built while the
/// body was arriving either saw this write's file or refuses it here. Since
/// the lock is taken before the commit takes a thread of the pool, no
/// thread of the pool waits for a path whose attach waits for a thread, and
/// a body still arriving holds no lock: neither an attach nor another write
/// of the path waits for it. A session in the removed state takes no write
/// and does not refuse one. The file is judged by streamed reads
/// ([`FileDigest`], [`file_holds`]), whatever its size. The commit writes
/// nothing once a close of the tenant's editors is under way
/// ([`DiskWrite::Frozen`]).
async fn write_streamed_text(
    state: &Arc<AppState>,
    workspace: Arc<chan_workspace::Workspace>,
    path: String,
    preconditions: WritePreconditions,
    body: Body,
) -> chan_workspace::Result<DiskWrite> {
    let (tx, mut rx) = mpsc::channel(8);
    let cancel = state.bulk_transfer.stall_signal();
    let stage = {
        let state = Arc::clone(state);
        let workspace = Arc::clone(&workspace);
        let path = path.clone();
        let preconditions = preconditions.clone();
        tokio::task::spawn_blocking(move || {
            #[cfg(test)]
            let measured = judged_reads::measure(workspace.root(), &path);
            let mut took = false;
            let mut body_digest = BodyDigest::new();
            let digest = || {
                digest_file(|take| {
                    workspace.read_text_with_stat_chunked(&path, JUDGED_READ_CHUNK, take)
                })
            };
            let holds = |at: u64, chunk: &[u8]| {
                file_holds(
                    workspace.read_bytes_bounded_slice(&path, at, chunk.len() as u64),
                    chunk,
                )
            };
            // A look that makes no folder: a write this judgment refuses
            // leaves none behind, and one whose folder went while its body
            // arrived is not given it back.
            let judge_now = || {
                let target = workspace.writable_target(&path)?;
                EarlyRefusal::at_start(target.stat.as_ref(), digest, &preconditions)
            };
            let mut early = judge_now()?;
            #[cfg(test)]
            early_judgment_hold::judged(workspace.root(), &path);
            let staged = workspace.stage_atomic_stream(&path, AtomicWriteKind::Text, |sink| {
                consume_transfer_body(&mut rx, &cancel, &path, |chunk| {
                    if let Some(judgment) = early.take() {
                        match judgment.advance(chunk, holds, judge_now) {
                            Ok(next) => early = next,
                            Err(refusal) => {
                                // Refused whatever the rest holds; a session
                                // that took the path meanwhile answers first.
                                took = session_took(&state, &path);
                                return Err(refusal);
                            }
                        }
                    }
                    body_digest.update(chunk);
                    sink.write_chunk(chunk)
                })
            });
            #[cfg(test)]
            let measured = measured.map(judged_reads::Measured::carry);
            #[cfg(not(test))]
            let measured = ();
            match staged {
                Ok(staged) => Ok(Staged::Body(super::DropOnPool::new(Box::new(StagedBody {
                    staged,
                    body_digest,
                    measured,
                    #[cfg(test)]
                    dropped: staged_drop_hold::Probe::take(workspace.root(), &path),
                })))),
                Err(_) if took => Ok(Staged::SessionTook),
                Err(error) => Err(error),
            }
        })
    };
    let staged = feed_body_until_consumed(body, tx, stage)
        .await
        .map_err(|error| chan_workspace::ChanError::Io(error.to_string()))??;
    let Staged::Body(staged) = staged else {
        return Ok(DiskWrite::SessionTook);
    };
    // A request dropped while it waits for the path (a closed connection, a
    // tunnel substream gone) drops the staged body here, and its temporary's
    // removal asks the workspace's filesystem: the pool takes that.
    let path_lock = state.doc_sessions.path_locks().lock(&path).await;
    let state = Arc::clone(state);
    tokio::task::spawn_blocking(move || {
        let StagedBody {
            staged,
            body_digest,
            measured,
            #[cfg(test)]
            dropped,
        } = *staged.into_inner();
        #[cfg(test)]
        dropped.disarm();
        #[cfg(test)]
        let _measured = measured.map(judged_reads::Carried::resume);
        #[cfg(not(test))]
        let () = measured;
        // Held through the rename, or the discarded temporary.
        let _path_lock = path_lock;
        if session_took(&state, &path) {
            return Ok(DiskWrite::SessionTook);
        }
        let digest = || {
            digest_file(|take| {
                workspace.read_text_with_stat_chunked(&path, JUDGED_READ_CHUNK, take)
            })
        };
        // The folder the body was staged in must still be the folder the path
        // names, looked at before the preflight below, which makes the
        // path's folders: a write whose folder moved away answers the
        // conflict and leaves no folder behind at its path.
        if !workspace.staged_folder_is_named(&staged)? {
            let current_mtime_ns = match workspace.classify_workspace_path(&path) {
                Ok(chan_workspace::WorkspacePath::Regular(stat)) => stat.mtime_ns,
                _ => None,
            };
            return Err(chan_workspace::ChanError::WriteConflict { current_mtime_ns });
        }
        let writable = workspace.ensure_writable(&path)?;
        #[cfg(test)]
        after_preflight_hold::run(workspace.root(), &path);
        if let Judged::Unchanged(stat) =
            judge_disk_write(writable.stat.as_ref(), body_digest, digest, &preconditions)?
        {
            return Ok(DiskWrite::Unchanged(stat));
        }
        // Looked at last, under the path's lock and as close to the rename as
        // the commit gets: a close that began before this look is refused
        // here, and one that begins after it finds the file renamed once its
        // own look comes, the path's sessions unchanged.
        if editors_closing(&state) {
            return Ok(DiskWrite::Frozen);
        }
        let reservation = state.self_writes.reserve_after_preflight(&path);
        // A write judged create-only found no file at its look, and takes the
        // name only where nothing has it by its rename: a file another
        // program put there meanwhile is the write conflict, not replaced.
        let committed = if preconditions.creates_only_without_a_session() {
            workspace.commit_staged_create_only(staged)
        } else {
            workspace.commit_staged(staged)
        };
        match committed {
            Ok(stat) => Ok(DiskWrite::Written(stat)),
            Err(error) => {
                state.self_writes.cancel(reservation);
                Err(error)
            }
        }
    })
    .await
    .map_err(|error| chan_workspace::ChanError::Io(error.to_string()))?
}

/// What the first step of a disk-path write ([`write_streamed_text`]) left
/// for its commit.
enum Staged {
    /// The body, whole in its temporary, and its digest, dropped on the
    /// blocking pool if its commit never takes it.
    Body(super::DropOnPool<Box<StagedBody>>),
    /// Refused early while a document or drawing session took the path:
    /// the session's conflict answers.
    SessionTook,
}

/// A disk-path write's body, staged for its commit.
struct StagedBody {
    staged: chan_workspace::StagedWrite,
    body_digest: BodyDigest,
    measured: CarriedReads,
    #[cfg(test)]
    dropped: staged_drop_hold::Probe,
}

/// What a test's measurement of a write's judged reads carries from the
/// write's stage to its commit; nothing outside tests.
#[cfg(test)]
type CarriedReads = Option<judged_reads::Carried>;
#[cfg(not(test))]
type CarriedReads = ();

/// Whether a document or drawing session holds `path` and takes its
/// classic writes (one in the removed state does not).
fn session_took(state: &AppState, path: &str) -> bool {
    state
        .doc_sessions
        .get(path)
        .is_some_and(|session| session.diverts_http_write())
        || state
            .scene_sessions
            .get(path)
            .is_some_and(|session| session.diverts_http_write())
}

pub async fn api_write_file(
    State(state): State<Arc<AppState>>,
    AxumPath(path): AxumPath<String>,
    Query(query): Query<WriteFileQuery>,
    body: Body,
) -> Response {
    // The arrival, before the body: a session's attach fence compares it
    // with the instant the session last answered an attach with a snapshot.
    let arrived = std::time::Instant::now();
    if path.contains('\0') {
        return err_from(&chan_workspace::ChanError::PathEscape);
    }
    let expected_mtime_ns = match parse_optional_mtime_ns(query.expected_mtime_ns.as_deref()) {
        Ok(mtime_ns) => mtime_ns,
        Err(message) => return err(StatusCode::BAD_REQUEST, message),
    };
    let base_sha256 = match crate::routes::standalone_fs::parse_optional_sha256(
        "base_sha256",
        query.base_sha256.as_deref(),
    ) {
        Ok(hash) => hash,
        Err(message) => return err(StatusCode::BAD_REQUEST, message),
    };
    let preconditions = WritePreconditions {
        expected_mtime: query.expected_mtime,
        expected_mtime_ns,
        authority_version: query.authority_version,
        authority_epoch: query.authority_epoch,
        base_sha256,
        if_absent: query_flag(&query.if_absent),
        arrived: Some(arrived),
        at_path: PathLook::NotLooked,
    };
    if query.root == Some(FileRoot::Draft) {
        return write_draft_file(
            &state,
            path,
            query.draft_id.as_deref(),
            query.w.as_deref(),
            preconditions,
            body,
        )
        .await;
    }
    if query.draft_id.is_some() || query.root == Some(FileRoot::Filesystem) {
        return err(
            StatusCode::BAD_REQUEST,
            "invalid root or draft_id for workspace write".into(),
        );
    }
    // One spelling from here on: the registries and the path's lock below
    // key on it.
    let path = match session_path(&path) {
        Ok(path) => path,
        Err(error) => return err_from(&error),
    };
    let workspace = match state.try_workspace() {
        Ok(workspace) => workspace,
        Err(e) => return err_state(&e),
    };
    // A live doc session is the authority for this path: divert the
    // write into the session. CAS runs against the SESSION token (the
    // same token the GET divert serves and flush frames carry), the
    // body lands as a synthetic `$http` update fanned live to every
    // attachment, and the reply awaits a forced flush so a 200 keeps
    // meaning "bytes on disk". flush_session notes the self-write
    // itself, so the early note below stays disk-path-only.
    //
    // Exception: a session in the removed state (file deleted)
    // deliberately flushes nothing, so an equal-content PUT
    // would 200 with the file still absent. A PUT there is an explicit
    // re-create intent: take the classic disk path below (which
    // recreates) and let the reconciler fold the new file back into
    // the session. Conflicted sessions always stay on the divert,
    // including a delete conflict whose disk token is None. The write
    // that takes the disk path is judged there as any write the disk path
    // takes: the session's id and version are compared only by the session
    // that takes a write.
    //
    // A session a close took after this lookup (the reaper's, or a
    // registry's), or that turned removed while the body arrived, takes
    // nothing, and the write is judged again by what holds the path now,
    // with the text its body was read into, through the workspace the
    // tenant's cell holds now: a removed session's path goes to the disk
    // path, under the path's lock. Never while the editors are
    // frozen or the process is stopping: a close is then under way, and a
    // write judged again on the disk path would land over the text it wrote
    // (503, retried once the workspace is open again). A closed session
    // leaves the registries, so a write comes back here once for each close
    // that races it, and a few times at most.
    let mut workspace = workspace;
    let mut body = Some(body);
    let mut text: Option<String> = None;
    let mut dispatches = 0;
    loop {
        dispatches += 1;
        if dispatches > SESSION_WRITE_DISPATCHES {
            return session_closed_response("write");
        }
        if let Some(session) = state.doc_sessions.get(&path) {
            if session.diverts_http_write() {
                let view = session.http_write_view();
                if let Some(side) = view.conflict_mtime_ns {
                    return session_disk_conflict_response(
                        side,
                        side,
                        view.conflict_disk_side.clone(),
                        view.authority(),
                    );
                }
                let content = match session_write_text(
                    &state,
                    &mut body,
                    &mut text,
                    view.write_budget,
                    &path,
                )
                .await
                {
                    Ok(content) => content,
                    Err(response) => return response,
                };
                // The session's change and the flush that answers it run as
                // a task of their own: a request dropped meanwhile drops only
                // its wait, never the flush's bookkeeping or its record.
                let applied = crate::routes::run_to_end("write", {
                    let (state, workspace, session) = (
                        Arc::clone(&state),
                        Arc::clone(&workspace),
                        Arc::clone(&session),
                    );
                    let preconditions = preconditions.clone();
                    async move {
                        let answer = write_via_session(
                            &state,
                            &workspace,
                            &session,
                            preconditions,
                            &content,
                        )
                        .await;
                        (answer, content)
                    }
                })
                .await;
                let (answer, content) = match applied {
                    Ok(applied) => applied,
                    Err(failed) => return failed.into_response(),
                };
                match answer {
                    Some(response) => return response,
                    None => {
                        #[cfg(test)]
                        judged_again_hold::run(workspace.root(), &path);
                        workspace = match judged_again(&state) {
                            Ok(workspace) => workspace,
                            Err(response) => return *response,
                        };
                        text = Some(content);
                        continue;
                    }
                }
            }
        }
        // Same divert for a live scene session: CAS against the session
        // token, the body becomes the scene authority through the replace
        // semantics, and the reply awaits a forced flush. The removed-state
        // fall-through matches the doc divert above.
        if let Some(session) = state.scene_sessions.get(&path) {
            if session.diverts_http_write() {
                let view = session.http_write_view();
                if let Some(side) = view.conflict_mtime_ns {
                    return session_disk_conflict_response(
                        side,
                        side,
                        view.conflict_disk_side.clone(),
                        view.authority(),
                    );
                }
                let content = match session_write_text(
                    &state,
                    &mut body,
                    &mut text,
                    view.write_budget,
                    &path,
                )
                .await
                {
                    Ok(content) => content,
                    Err(response) => return response,
                };
                // The session's change and the flush that answers it run as
                // a task of their own: a request dropped meanwhile drops only
                // its wait, never the flush's bookkeeping or its record.
                let applied = crate::routes::run_to_end("write", {
                    let (state, workspace, session) = (
                        Arc::clone(&state),
                        Arc::clone(&workspace),
                        Arc::clone(&session),
                    );
                    let preconditions = preconditions.clone();
                    async move {
                        write_via_scene_session(
                            &state,
                            &workspace,
                            &session,
                            preconditions,
                            content,
                        )
                        .await
                    }
                })
                .await;
                let (answer, content) = match applied {
                    Ok(applied) => applied,
                    Err(failed) => return failed.into_response(),
                };
                match answer {
                    Some(response) => return response,
                    None => {
                        #[cfg(test)]
                        judged_again_hold::run(workspace.root(), &path);
                        workspace = match judged_again(&state) {
                            Ok(workspace) => workspace,
                            Err(response) => return *response,
                        };
                        text = Some(content);
                        continue;
                    }
                }
            }
        }
        break;
    }
    let body = match text {
        Some(content) => Body::from(content),
        None => body.expect("a write's body is read only by a session's divert"),
    };
    let result = write_streamed_text(&state, workspace, path.clone(), preconditions, body).await;
    let stat = match result {
        Ok(DiskWrite::Written(stat) | DiskWrite::Unchanged(stat)) => stat,
        Ok(DiskWrite::Frozen) => return editors_frozen_response("write"),
        Ok(DiskWrite::SessionTook) => {
            // The session that now holds the path names itself, so the
            // retry can name its version.
            let view = state
                .doc_sessions
                .get(&path)
                .map(|session| session.http_write_view())
                .or_else(|| {
                    state
                        .scene_sessions
                        .get(&path)
                        .map(|session| session.http_write_view())
                });
            return match view {
                Some(view) => match view.conflict_mtime_ns {
                    Some(side) => session_disk_conflict_response(
                        side.or(view.disk_mtime_ns),
                        side,
                        view.conflict_disk_side.clone(),
                        view.authority(),
                    ),
                    None => {
                        session_write_conflict_response(view.disk_mtime_ns, view.authority(), false)
                    }
                },
                None => write_precondition_response(StatusCode::CONFLICT, None, None, false),
            };
        }
        Err(chan_workspace::ChanError::WriteConflict { current_mtime_ns }) => {
            return write_precondition_response(
                StatusCode::CONFLICT,
                current_mtime_ns,
                None,
                false,
            );
        }
        Err(error) => return err_from(&error),
    };
    Json(WriteResponse {
        mtime: stat.mtime,
        mtime_ns: stat.mtime_ns.map(|ns| ns.to_string()),
        authority_version: None,
        authority_epoch: None,
        disk_conflicted: false,
    })
    .into_response()
}

/// How many times a classic write is dispatched to the session that holds
/// its path, when each one it meets is closed by the time it applies.
const SESSION_WRITE_DISPATCHES: usize = 4;

/// The workspace a classic write whose session a close took, or turned
/// removed, is judged again through: the one the tenant's cell holds now.
/// Refused (503 with `Retry-After`) while a close is under way
/// ([`editors_closing`]): the write, judged again on the disk path, could
/// land over the text that close wrote.
fn judged_again(state: &AppState) -> Result<Arc<chan_workspace::Workspace>, Box<Response>> {
    if editors_closing(state) {
        return Err(Box::new(editors_frozen_response("write")));
    }
    state
        .try_workspace()
        .map_err(|error| Box::new(err_state(&error)))
}

/// Whether a close of the tenant's editors is under way: either registry's
/// editors are frozen (a removal's or a turn-off's hold, a reset, an
/// import) or the tenant is stopping. No classic write lands then.
fn editors_closing(state: &AppState) -> bool {
    *state.shutdown_rx.borrow()
        || state.doc_sessions.freezes().held()
        || state.scene_sessions.freezes().held()
}

/// The text of a classic write's body for a session's divert: read whole
/// under the session's write `budget` the first time, or the text an earlier
/// dispatch to a session that closed meanwhile read.
async fn session_write_text(
    state: &Arc<AppState>,
    body: &mut Option<Body>,
    text: &mut Option<String>,
    budget: u64,
    path: &str,
) -> Result<String, Response> {
    if let Some(text) = text.take() {
        return Ok(text);
    }
    let body = body
        .take()
        .expect("a write's body is read once, then kept as its text");
    accumulate_text_body(
        body,
        budget,
        path.to_string(),
        state.bulk_transfer.stall_signal(),
    )
    .await
    .map_err(|error| err_from(&error))
}

/// The answer to a classic write or a resolve whose session a close took
/// each time it was dispatched to it: 503 with `Retry-After`, nothing
/// applied, so the page sends it again to what holds the path then.
fn session_closed_response(what: &str) -> Response {
    let mut response = err(
        StatusCode::SERVICE_UNAVAILABLE,
        format!("the editor session closed before the {what} was applied; retry"),
    );
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, header::HeaderValue::from_static("1"));
    response
}

/// The refusal of a resolution whose session no longer holds the version, or
/// the document object, the person chose over (`Resolution::Stale`): 409
/// `stale_resolution`, nothing taken. The page reads the path and asks again
/// over what it holds now rather than send the same request.
fn stale_resolution_response(kind: &str) -> Response {
    err_code(
        StatusCode::CONFLICT,
        format!("the {kind} changed since this choice was asked; nothing was resolved"),
        "stale_resolution",
        serde_json::json!({}),
    )
}

async fn write_draft_file(
    state: &Arc<AppState>,
    path: String,
    draft_id: Option<&str>,
    source_w: Option<&str>,
    preconditions: WritePreconditions,
    body: Body,
) -> Response {
    let pin = match pin_draft_file(state, &path, draft_id).await {
        Ok(pin) => pin,
        Err(response) => return response,
    };
    let source = FileIdentity::draft(path.clone(), pin.id().to_string());
    let (tx, mut rx) = mpsc::channel(8);
    let write_path = path.clone();
    let events_tx = state.events_tx.clone();
    let source_w = window_from_query(source_w).map(str::to_string);
    let cancel = state.bulk_transfer.stall_signal();
    let consumer = tokio::task::spawn_blocking(move || {
        #[cfg(test)]
        let _measured = judged_reads::measure(pin.workspace().root(), &write_path);
        let files = pin.workspace().draft_files()?;
        let mut unchanged = None;
        let mut body_digest = BodyDigest::new();
        let digest = || {
            digest_file(|take| {
                files.read_text_with_stat_chunked(&write_path, pin.id(), JUDGED_READ_CHUNK, take)
            })
        };
        let holds = |at: u64, chunk: &[u8]| {
            file_holds(
                files.read_bytes_bounded_slice(&write_path, pin.id(), at, chunk.len() as u64),
                chunk,
            )
        };
        let judge_now = || {
            let target = files.writable_target(&write_path, pin.id())?;
            EarlyRefusal::at_start(target.stat.as_ref(), digest, &preconditions)
        };
        let mut early = judge_now()?;
        let feed = |sink: &mut dyn chan_workspace::AtomicWriteSink| {
            consume_transfer_body(&mut rx, &cancel, &write_path, |chunk| {
                if let Some(judgment) = early.take() {
                    early = judgment.advance(chunk, holds, judge_now)?;
                }
                body_digest.update(chunk);
                sink.write_chunk(chunk)
            })?;
            let writable = files.ensure_writable(&write_path, pin.id())?;
            #[cfg(test)]
            after_preflight_hold::run(pin.workspace().root(), &write_path);
            let body = std::mem::replace(&mut body_digest, BodyDigest::new());
            if let Judged::Unchanged(stat) =
                judge_disk_write(writable.stat.as_ref(), body, digest, &preconditions)?
            {
                unchanged = Some(stat);
                return Err(chan_workspace::ChanError::Io(
                    "the file holds the body".into(),
                ));
            }
            Ok(())
        };
        // A write judged create-only found no file at its look, and takes the
        // name only where nothing has it by its rename.
        let written = if preconditions.creates_only_without_a_session() {
            files.write_atomic_stream_create_only(
                &write_path,
                pin.id(),
                AtomicWriteKind::Text,
                feed,
            )
        } else {
            files.write_atomic_stream(&write_path, pin.id(), AtomicWriteKind::Text, feed)
        };
        if let Some(stat) = unchanged {
            // Nothing was written, so nothing is announced.
            return Ok(stat);
        }
        let stat = written?;
        #[cfg(test)]
        super::announce_hold::after_store(source_w.as_deref());
        let _ = events_tx.send(draft_event("modified", source, None, source_w.as_deref()));
        Ok::<_, chan_workspace::ChanError>(stat)
    });
    let stat = match feed_body_until_consumed(body, tx, consumer).await {
        Ok(Ok(stat)) => stat,
        Ok(Err(chan_workspace::ChanError::WriteConflict { current_mtime_ns })) => {
            return write_precondition_response(
                StatusCode::CONFLICT,
                current_mtime_ns,
                None,
                false,
            );
        }
        Ok(Err(error)) => return err_from(&error),
        Err(error) => return err(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    };
    Json(WriteResponse {
        mtime: stat.mtime,
        mtime_ns: stat.mtime_ns.map(|ns| ns.to_string()),
        authority_version: None,
        authority_epoch: None,
        disk_conflicted: false,
    })
    .into_response()
}

/// The refusal a session's replace gate answered with, if it refused.
/// `epoch` is the id of the session object that judged the write, which a
/// document session has and a drawing session does not; it rides every
/// refusal beside the version, so the retry can name the object that holds
/// the path now.
fn session_replace_response(
    outcome: HttpReplaceOutcome,
    epoch: Option<&str>,
    view: impl FnOnce() -> HttpWriteView,
) -> Option<Response> {
    match outcome {
        HttpReplaceOutcome::Applied { .. } => None,
        HttpReplaceOutcome::PreconditionRequired {
            current_version,
            disk_mtime_ns,
        } => Some(write_precondition_response(
            StatusCode::PRECONDITION_REQUIRED,
            disk_mtime_ns,
            Some(LiveAuthority {
                version: current_version,
                epoch,
            }),
            false,
        )),
        HttpReplaceOutcome::Stale {
            current_version,
            disk_mtime_ns,
        } => Some(session_write_conflict_response(
            disk_mtime_ns,
            LiveAuthority {
                version: current_version,
                epoch,
            },
            false,
        )),
        HttpReplaceOutcome::Conflicted {
            disk_mtime_ns,
            disk_side,
        } => Some(session_disk_conflict_response(
            disk_mtime_ns,
            disk_mtime_ns,
            Some(disk_side),
            view().authority(),
        )),
        HttpReplaceOutcome::FileAtPath {
            current_version,
            disk_mtime_ns,
        } => Some(session_write_conflict_response(
            disk_mtime_ns,
            LiveAuthority {
                version: current_version,
                epoch,
            },
            true,
        )),
        HttpReplaceOutcome::Frozen => Some(editors_frozen_response("write")),
        HttpReplaceOutcome::Closed | HttpReplaceOutcome::Removed => {
            Some(session_closed_response("write"))
        }
    }
}

/// The answer to a classic write a session refused while its registry's
/// editors are frozen ([`HttpReplaceOutcome::Frozen`]): 503 with
/// `Retry-After`, nothing applied. The page keeps its text unsaved and sends
/// it again; once the workspace is open again the write is judged as any
/// other, and after a removal or a turn-off the workspace is gone.
fn editors_frozen_response(what: &str) -> Response {
    let mut response = err(
        StatusCode::SERVICE_UNAVAILABLE,
        format!(
            "the workspace is closing or being reset, so the {what} was not applied; retry once \
             it is open"
        ),
    );
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, header::HeaderValue::from_static("1"));
    response
}

/// The body of a classic write a session took whose forced flush failed
/// ([`session_write_flush_response`]).
#[derive(Serialize)]
struct WriteUnflushedBody {
    /// The version the session holds the write's text at.
    authority_version: u64,
    /// The id of the document session object that holds it; a drawing
    /// session names none.
    #[serde(skip_serializing_if = "Option::is_none")]
    authority_epoch: Option<String>,
}

/// The answer to a classic write a session took, at version `applied`, once
/// its forced flush ended `flushed` or not.
///
/// A conflict that arrives between replace and flush is still a 409. Other
/// failed forced flushes answer 503 with the code `write_unflushed`: a 200
/// must keep meaning "bytes on disk", but the session holds the write's text
/// and every page sees it, so the answer names the version the session holds
/// it at, and for a document the object, as a 200 does. The page bases its
/// next save on that text and version, with the text still unsaved, and the
/// save is not refused as a conflict with the page's own write; a retry of
/// the same text is equal and taken as before.
fn session_write_flush_response(
    flushed: bool,
    applied: u64,
    view: impl FnOnce() -> HttpWriteView,
    noun: &'static str,
) -> Response {
    let view = view();
    if !flushed {
        if let Some(side) = view.conflict_mtime_ns {
            return session_disk_conflict_response(
                side,
                side,
                view.conflict_disk_side.clone(),
                view.authority(),
            );
        }
        return err_code(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("{noun} session accepted the write but the disk flush failed; retry"),
            "write_unflushed",
            WriteUnflushedBody {
                authority_version: applied,
                authority_epoch: view.epoch,
            },
        );
    }
    Json(WriteResponse {
        mtime: view.disk_mtime_ns.map(|ns| ns / 1_000_000_000),
        mtime_ns: view.disk_mtime_ns.map(|ns| ns.to_string()),
        authority_version: Some(view.authority_version),
        authority_epoch: view.epoch,
        disk_conflicted: false,
    })
    .into_response()
}

/// Write an attached path through its doc session: CAS against the
/// session token, apply as a `$http` update, force and await a flush,
/// answer with the post-flush token. Status shapes (200 WriteResponse,
/// 409 WriteConflictBody) match the disk path exactly; a failed forced
/// flush answers 503 with the content retained in the session. As on the
/// disk path, a stale token whose body is byte-identical to the authority
/// text answers 200 (token-adopt) instead of 409, because equal bytes
/// cannot lose an update; the forced flush still runs, so a 200 means the
/// file holds the text. An unresolved session conflict takes precedence and always answers 409
/// with the conflicting disk token. A write that names another session
/// object's id is the same 409 whatever its version and token, since
/// both were read from an object that no longer holds the path. `None` when
/// a close took the session, or it turned removed, before the write
/// applied: nothing was applied, and the caller judges the write again by
/// what holds the path now.
///
/// A write that names no file token (its version alone, a base hash, the
/// session's own text) says nothing of the file at the path, and a session
/// that holds no file time has not read whatever file another program put
/// there before the watcher told the session. Under the path's lock, which
/// a classic write on the disk path holds from its last look through its
/// rename, the route looks at the path for every such write, and a session
/// that holds no file time judges the write against what it found: over a
/// regular file the write is the 409 a changed disk answers
/// (`disk_conflicted`, naming that file's time and the session's version
/// and object), the session takes nothing and the file stays. The lock is
/// let go before the flush. A file that appears after the look is met by
/// the flush, which writes only where it expects one: the 503 below, or the
/// conflict.
async fn write_via_session(
    state: &Arc<AppState>,
    workspace: &Arc<chan_workspace::Workspace>,
    session: &Arc<DocSession>,
    mut preconditions: WritePreconditions,
    content: &str,
) -> Option<Response> {
    let path_lock = if !preconditions.names_a_file_token() {
        let held = state.doc_sessions.path_locks().lock(&session.path).await;
        let look = run_blocking("write look", {
            let (workspace, path) = (Arc::clone(workspace), session.path.clone());
            move || workspace.classify_workspace_path(&path)
        })
        .await;
        preconditions.at_path = match look {
            Ok(Ok(chan_workspace::WorkspacePath::Regular(stat))) => PathLook::File {
                mtime_ns: stat.mtime_ns,
            },
            Ok(Ok(_)) => PathLook::NoFile,
            Ok(Err(error)) => return Some(err_from(&error)),
            Err(failed) => return Some(failed.into_response()),
        };
        Some(held)
    } else {
        None
    };
    let outcome = match session
        .apply_http_replace(
            "$http",
            content,
            preconditions,
            state.doc_sessions.freezes(),
        )
        .await
    {
        Ok(HttpReplaceOutcome::Closed | HttpReplaceOutcome::Removed) => return None,
        Ok(outcome) => outcome,
        Err(e) => {
            // DocTooLarge is the only reachable variant here: the
            // session takes the text whole and applies no change set.
            return Some(err(StatusCode::PAYLOAD_TOO_LARGE, e.to_string()));
        }
    };
    drop(path_lock);
    let HttpReplaceOutcome::Applied { version: applied } = outcome else {
        return session_replace_response(outcome, Some(session.epoch()), || {
            session.http_write_view()
        });
    };
    let flushed = flush_session(session, workspace, &state.self_writes).await;
    Some(session_write_flush_response(
        flushed,
        applied,
        || session.http_write_view(),
        "doc",
    ))
}

/// Write an attached path through its scene session: CAS against the
/// session token, adopt the body as the scene authority (bumped
/// versions and tombstones fan live to every canvas), force and await
/// a flush, answer with the post-flush token. Status shapes match the
/// disk path. An unresolved session conflict takes precedence and
/// answers 409 with the conflicting disk token; otherwise a body that
/// is not a usable scene is a 400 and never touches the session. `None`
/// when a close took the session first, or it turned removed, as for a
/// document session. The body's parse and the replace run on the pool,
/// since both grow with the drawing; the body comes back beside the
/// answer, for the caller to judge again on `None`.
async fn write_via_scene_session(
    state: &Arc<AppState>,
    workspace: &Arc<chan_workspace::Workspace>,
    session: &Arc<SceneSession>,
    preconditions: WritePreconditions,
    content: String,
) -> (Option<Response>, String) {
    let replaced = run_blocking("scene write", {
        let (state, session) = (Arc::clone(state), Arc::clone(session));
        move || {
            let outcome =
                session.apply_http_replace(&content, preconditions, state.scene_sessions.freezes());
            (outcome, content)
        }
    })
    .await;
    let (outcome, content) = match replaced {
        Ok(replaced) => replaced,
        Err(failed) => return (Some(failed.into_response()), String::new()),
    };
    let outcome = match outcome {
        Ok(HttpReplaceOutcome::Closed | HttpReplaceOutcome::Removed) => return (None, content),
        Ok(outcome) => outcome,
        Err(e) => {
            let response = match e {
                SceneError::Invalid(_) => err(StatusCode::BAD_REQUEST, e.to_string()),
                SceneError::TooLarge { .. } => err(StatusCode::PAYLOAD_TOO_LARGE, e.to_string()),
            };
            return (Some(response), content);
        }
    };
    let HttpReplaceOutcome::Applied { version: applied } = outcome else {
        let response = session_replace_response(outcome, None, || session.http_write_view());
        return (response, content);
    };
    let flushed = flush_scene_session(session, workspace, &state.self_writes).await;
    let response =
        session_write_flush_response(flushed, applied, || session.http_write_view(), "scene");
    (Some(response), content)
}

pub(crate) fn parse_optional_mtime_ns(value: Option<&str>) -> Result<Option<i64>, String> {
    let Some(value) = value else {
        return Ok(None);
    };
    let value = value.trim();
    if value.is_empty() {
        return Err("expected_mtime_ns must be a decimal nanosecond timestamp".into());
    }
    value
        .parse::<i64>()
        .map(Some)
        .map_err(|_| "expected_mtime_ns must be a decimal nanosecond timestamp".into())
}

#[cfg(test)]
fn write_file_sync(
    workspace: &chan_workspace::Workspace,
    path: &str,
    expected_mtime: Option<i64>,
    expected_mtime_ns: Option<i64>,
    content: &str,
) -> chan_workspace::Result<(Option<i64>, Option<i64>)> {
    let writable = workspace.ensure_writable(path)?;
    let current_mtime_ns = writable.stat.as_ref().and_then(|stat| stat.mtime_ns);
    check_write_preconditions_based(
        current_mtime_ns,
        None,
        false,
        None,
        &WritePreconditions {
            expected_mtime,
            expected_mtime_ns,
            ..WritePreconditions::default()
        },
    )
    .map_err(|_| chan_workspace::ChanError::WriteConflict { current_mtime_ns })?;
    workspace.write_text(path, content)?;
    let stat = workspace.stat(path)?;
    Ok((stat.mtime, stat.mtime_ns))
}

/// Window identity carried by workspace mutations that change tree entries.
#[derive(Default, Deserialize)]
pub(crate) struct MutationWindowQuery {
    w: Option<String>,
    root: Option<FileRoot>,
    draft_id: Option<String>,
}

fn window_from_query(value: Option<&str>) -> Option<&str> {
    value
        .map(str::trim)
        .filter(|w| !w.is_empty() && w.len() <= 256)
}

impl MutationWindowQuery {
    pub(crate) fn window(&self) -> Option<&str> {
        window_from_query(self.w.as_deref())
    }

    pub(crate) fn refuses_workspace_identity(&self) -> bool {
        refuses_workspace_identity(self.root, self.draft_id.as_deref())
    }
}

#[derive(Default, Deserialize)]
struct WorkspaceMutationTag {
    root: Option<FileRoot>,
    draft_id: Option<String>,
}

impl WorkspaceMutationTag {
    fn refuses_workspace_identity(&self) -> bool {
        refuses_workspace_identity(self.root, self.draft_id.as_deref())
    }
}

fn refuses_workspace_identity(root: Option<FileRoot>, draft_id: Option<&str>) -> bool {
    root.is_some_and(|root| root != FileRoot::Workspace) || draft_id.is_some()
}

fn workspace_post_tag_refusal() -> Response {
    err(
        StatusCode::BAD_REQUEST,
        "draft and filesystem identities cannot be used through this workspace mutation".into(),
    )
}

#[derive(Default, Deserialize)]
pub(crate) struct DeleteFileQuery {
    w: Option<String>,
    root: Option<FileRoot>,
    draft_id: Option<String>,
    /// Delete only while the file is empty (`1` or `true`): the close's
    /// discard of a file it found empty ([`delete_if_empty`]).
    if_empty: Option<String>,
}

impl DeleteFileQuery {
    fn window(&self) -> Option<&str> {
        window_from_query(self.w.as_deref())
    }
}

#[derive(Deserialize)]
pub struct CreateBody {
    pub(crate) path: String,
    pub(crate) is_dir: bool,
    /// Optional initial contents for files. Ignored for directories.
    pub(crate) content: Option<String>,
    #[serde(flatten)]
    tag: WorkspaceMutationTag,
}

pub async fn api_create_file(
    State(state): State<Arc<AppState>>,
    Query(window): Query<MutationWindowQuery>,
    Json(body): Json<CreateBody>,
) -> Response {
    if window.refuses_workspace_identity() || body.tag.refuses_workspace_identity() {
        return workspace_post_tag_refusal();
    }
    let workspace = match state.try_workspace() {
        Ok(workspace) => workspace,
        Err(e) => return err_state(&e),
    };
    let path = body.path.clone();
    // Record the self-write before the blocking create so the
    // watcher's echo carries the requesting window without racing the await;
    // see api_write_file for the timing rationale. A create that fails wrote
    // nothing, so its reservation is withdrawn: left in place it would hide
    // a real external change to the same path for the whole window.
    let reservation = state.self_writes.reserve_from(&path, window.window());
    let result = run_blocking("create file", move || create_file_sync(&workspace, body)).await;
    match result {
        Ok(Ok(())) => StatusCode::CREATED.into_response(),
        Ok(Err(e)) => {
            state.self_writes.cancel(reservation);
            err_from(&e)
        }
        Err(failed) => {
            state.self_writes.cancel(reservation);
            failed.into_response()
        }
    }
}

fn create_file_sync(
    workspace: &chan_workspace::Workspace,
    body: CreateBody,
) -> chan_workspace::Result<()> {
    if create_target_exists(workspace, &body.path) {
        return Err(chan_workspace::ChanError::PathAlreadyExists(body.path));
    }
    #[cfg(test)]
    create_race_window::open();
    if body.is_dir {
        workspace.create_dir(&body.path)
    } else {
        workspace.create_file(&body.path, &body.content.unwrap_or_default())
    }
}

fn create_target_exists(workspace: &chan_workspace::Workspace, path: &str) -> bool {
    workspace.stat(path).is_ok()
}

/// Test-only pause between the create route's existence check and the
/// create itself, so a test can put a file at the path inside that window.
/// The closure runs once, on the thread that set it.
#[cfg(test)]
mod create_race_window {
    use std::cell::RefCell;

    type Hook = Box<dyn FnOnce()>;

    thread_local! {
        static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }

    pub(super) fn set(hook: impl FnOnce() + 'static) {
        HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    pub(super) fn open() {
        if let Some(hook) = HOOK.with(|slot| slot.borrow_mut().take()) {
            hook();
        }
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct UploadFileResponse {
    pub(crate) path: String,
    pub(crate) size: u64,
}

pub async fn api_upload_file(
    State(state): State<Arc<AppState>>,
    Query(root): Query<UploadRootQuery>,
    headers: HeaderMap,
    multipart: Multipart,
) -> Response {
    if root.draft_id.is_some() {
        return workspace_post_tag_refusal();
    }
    let export_job = if let Some(id) = headers.get("X-Chan-Export-Job") {
        let Ok(id) = id.to_str() else {
            return err(StatusCode::BAD_REQUEST, "invalid export job id".into());
        };
        let Some(job) = state.window_bus.export_job(id) else {
            return err(
                StatusCode::NOT_FOUND,
                "export job is no longer active".into(),
            );
        };
        Some(job)
    } else {
        None
    };
    if root.root == Some(crate::routes::transfer::TransferRoot::Filesystem) {
        if export_job.is_some() {
            return err(
                StatusCode::BAD_REQUEST,
                "export uploads target the workspace".into(),
            );
        }
        return crate::routes::transfer::filesystem_upload_response(
            state, headers, multipart, true,
        )
        .await;
    }
    let source_w = root.window().map(str::to_string);
    workspace_upload_response(state, headers, multipart, export_job, source_w).await
}

#[derive(Default, Deserialize)]
pub struct UploadRootQuery {
    #[serde(default)]
    root: Option<crate::routes::transfer::TransferRoot>,
    draft_id: Option<String>,
    w: Option<String>,
}

impl UploadRootQuery {
    fn window(&self) -> Option<&str> {
        window_from_query(self.w.as_deref())
    }
}

async fn workspace_upload_response(
    state: Arc<AppState>,
    headers: HeaderMap,
    mut multipart: Multipart,
    export_job: Option<Arc<crate::window_bus::ExportJob>>,
    source_w: Option<String>,
) -> Response {
    let (tracking, _registration) =
        match crate::routes::transfer::TransferTracking::upload(&headers, &state) {
            Ok(registration) => registration,
            Err(response) => return *response,
        };
    let control = tracking
        .as_ref()
        .and_then(|tracking| tracking.upload.clone());
    with_upload_destination_checked(
        &mut multipart,
        UploadDestinationParts::DirOrPath,
        true,
        &state.bulk_transfer.stall_signal(),
        control.as_deref(),
        async |destination, field| {
            let workspace = match state.try_workspace() {
                Ok(workspace) => workspace,
                Err(e) => return err_state(&e),
            };
            stream_workspace_upload(
                &state.bulk_transfer,
                Some(state.events_tx.clone()),
                tracking,
                WorkspaceUploadWriter {
                    workspace,
                    self_writes: Arc::clone(&state.self_writes),
                    export_job,
                    source_w,
                },
                destination,
                field,
            )
            .await
        },
    )
    .await
}

/// Where one upload lands, as the multipart parts named it and before the
/// target is resolved. Grouped so the admitted path stays inside clippy's
/// argument budget without an allow.
pub(crate) struct UploadDestination {
    pub(crate) dir: String,
    pub(crate) replace_path: Option<String>,
    pub(crate) filename: String,
}

impl UploadDestination {
    /// The path the upload asked for, for a log line: the path it replaces,
    /// or its file name under its directory.
    pub(crate) fn label(&self) -> String {
        match &self.replace_path {
            Some(path) => path.clone(),
            None if self.dir.is_empty() => self.filename.clone(),
            None => format!("{}/{}", self.dir.trim_end_matches('/'), self.filename),
        }
    }
}

/// Which multipart parts may name an upload's destination. A `file` part
/// that arrives before one of them is refused with a message naming exactly
/// these parts, so the choice carries its own refusal text.
#[derive(Clone, Copy)]
pub(crate) enum UploadDestinationParts {
    /// `dir` creates under a directory and `path` replaces a file: the
    /// workspace and Files lanes.
    DirOrPath,
    /// `dir` alone: the terminal lane targets a directory and has no replace
    /// flow, so a `path` part is not a destination. Counting it would admit a
    /// body with no `dir`, and an empty `dir` resolves to the filesystem root
    /// on that lane.
    DirOnly,
}

impl UploadDestinationParts {
    fn accepts_path(self) -> bool {
        matches!(self, Self::DirOrPath)
    }

    fn file_first_refusal(self) -> &'static str {
        match self {
            Self::DirOrPath => "`dir` or `path` must precede the streaming `file` part",
            Self::DirOnly => "`dir` must precede the streaming `file` part",
        }
    }
}

/// The multipart prologue every streaming upload route runs: the destination
/// parts are read until the `file` part arrives, and `then` receives that
/// part still live, so the lane consumes it chunk by chunk. The file part is
/// handed to a continuation rather than returned: a field returned from
/// inside the loop would tie every `next_field` borrow to the caller's
/// lifetime, which the borrow checker refuses (E0499) even though the early
/// return never polls the multipart again.
///
/// Nothing is admitted or written before the file part. Metadata errors
/// answer 400; silence answers 408 under the tenant's stall bound. Ignored
/// parts are drained without accumulating, under the same chunk bound as
/// text fields. Each boundary/header transition has one parser deadline.
pub(crate) async fn with_upload_destination<F>(
    multipart: &mut Multipart,
    accepted: UploadDestinationParts,
    stall: &crate::bulk_transfer::BulkCancel,
    control: Option<&crate::routes::transfer::UploadControl>,
    then: F,
) -> Response
where
    F: for<'f> AsyncFnOnce(UploadDestination, Field<'f>) -> Response,
{
    with_upload_destination_checked(multipart, accepted, false, stall, control, then).await
}

pub(crate) async fn with_upload_destination_checked<F>(
    multipart: &mut Multipart,
    accepted: UploadDestinationParts,
    refuse_identity_parts: bool,
    stall: &crate::bulk_transfer::BulkCancel,
    control: Option<&crate::routes::transfer::UploadControl>,
    then: F,
) -> Response
where
    F: for<'f> AsyncFnOnce(UploadDestination, Field<'f>) -> Response,
{
    let mut dir = String::new();
    let mut replace_path: Option<String> = None;
    let mut destination_seen = false;
    let mut received = 0u64;
    loop {
        let deadline = tokio::time::sleep(stall.stall_timeout());
        tokio::pin!(deadline);
        let next = match await_multipart(
            multipart.next_field(),
            deadline.as_mut(),
            stall,
            "multipart part header",
            received,
            control,
        )
        .await
        {
            Ok(next) => next,
            Err(error) => return err_from(&error),
        };
        match next {
            Ok(Some(field)) => {
                let name = field.name().unwrap_or("").to_owned();
                match name.as_str() {
                    "root" | "draft_id" if refuse_identity_parts => {
                        return workspace_post_tag_refusal();
                    }
                    "file" => {
                        if !destination_seen {
                            return err(
                                StatusCode::BAD_REQUEST,
                                accepted.file_first_refusal().into(),
                            );
                        }
                        let filename = field.file_name().unwrap_or("").to_owned();
                        return then(
                            UploadDestination {
                                dir,
                                replace_path,
                                filename,
                            },
                            field,
                        )
                        .await;
                    }
                    "dir" => {
                        match read_multipart_text_field(field, stall, "multipart dir", control)
                            .await
                        {
                            Ok(s) => {
                                received = received
                                    .saturating_add(u64::try_from(s.len()).unwrap_or(u64::MAX));
                                dir = s;
                                destination_seen = true;
                            }
                            Err(e) => {
                                return multipart_read_error(&e);
                            }
                        }
                    }
                    "path" if accepted.accepts_path() => {
                        match read_multipart_text_field(field, stall, "multipart path", control)
                            .await
                        {
                            Ok(s) => {
                                received = received
                                    .saturating_add(u64::try_from(s.len()).unwrap_or(u64::MAX));
                                replace_path = Some(s);
                                destination_seen = true;
                            }
                            Err(e) => {
                                return multipart_read_error(&e);
                            }
                        }
                    }
                    _ => match consume_multipart_field(
                        field,
                        stall,
                        "multipart ignored part",
                        control,
                        |_| Ok(()),
                    )
                    .await
                    {
                        Ok(bytes) => received = received.saturating_add(bytes),
                        Err(chan_workspace::ChanError::Io(error)) => {
                            return err(
                                StatusCode::BAD_REQUEST,
                                format!("multipart parse: {error}"),
                            );
                        }
                        Err(error) => return err_from(&error),
                    },
                }
            }
            Ok(None) => break,
            Err(e) => return err(StatusCode::BAD_REQUEST, format!("multipart parse: {e}")),
        }
    }

    err(
        StatusCode::BAD_REQUEST,
        "missing `file` part in multipart body".into(),
    )
}

/// Admit one upload and write it inside a SINGLE lane job.
///
/// The job is the writer. It is admitted before the first body byte is
/// pulled, so a refusal has read nothing, opened nothing and left no temp
/// file, and the disk work runs on the transfer lane rather than the pool
/// that serves editor saves and terminal spawns. The async half only moves
/// the multipart field into the job's bounded channel; that channel is also
/// the backpressure, so a queued upload stalls its sender instead of
/// buffering the body. Returning early drops the job, which cancels it and
/// releases its slot.
///
/// `write` is the lane's writer, run on the lane with the job's cancellation
/// signal and the channel's receiving end. `map_err` renders its error, so a
/// lane with structured refusals of its own keeps them. `destination` names
/// the upload in the line a stall logs.
pub(crate) async fn stream_upload_tracked<T, W>(
    bulk: &crate::bulk_transfer::BulkTransferTenant,
    events: Option<tokio::sync::broadcast::Sender<String>>,
    tracking: Option<crate::routes::transfer::TransferTracking>,
    mut field: Field<'_>,
    destination: String,
    write: W,
    map_err: fn(&chan_workspace::ChanError) -> Response,
) -> Response
where
    T: Serialize + Send + 'static,
    W: FnOnce(
            &crate::bulk_transfer::BulkCancel,
            mpsc::Receiver<RequestBodyMessage>,
        ) -> chan_workspace::Result<T>
        + Send
        + 'static,
{
    let (tx, rx) = mpsc::channel(8);
    let control = tracking
        .as_ref()
        .and_then(|tracking| tracking.upload.clone());
    let writer = move |cancel: &crate::bulk_transfer::BulkCancel| write(cancel, rx);
    let submitted = match &control {
        Some(control) => control.submit(bulk, writer, map_err),
        None => bulk
            .submit(writer)
            .map_err(|error| Box::new(error.into_response())),
    };
    let mut job = match submitted {
        Ok(job) => job,
        Err(response) => return *response,
    };
    let _metrics = chan_metrics::TRANSFERS.enter();
    let (_alive_tx, alive_rx) = tokio::sync::oneshot::channel::<Infallible>();
    if let (Some(events), Some(tracking)) = (events, tracking) {
        crate::routes::ws::spawn_transfer_queue_reporter(
            events,
            tracking.window_id,
            tracking.transfer_id,
            job.tracker(),
            alive_rx,
        );
    }

    // The bytes handed to the job, for the words that report a stall.
    let forwarded = std::sync::atomic::AtomicU64::new(0);
    let counted = &forwarded;
    let feed = async move {
        loop {
            let next = tokio::select! {
                next = field.chunk() => next,
                () = cancelled_or_pending(control.as_deref()) => return None,
            };
            let message = match next {
                Ok(Some(bytes)) => {
                    chan_metrics::TRANSFERS.received(bytes.len());
                    RequestBodyMessage::Chunk(bytes)
                }
                Ok(None) => RequestBodyMessage::Complete,
                Err(error) => RequestBodyMessage::Failed(error.to_string()),
            };
            let failure = match &message {
                RequestBodyMessage::Failed(error) => Some(error.clone()),
                _ => None,
            };
            let length = match &message {
                RequestBodyMessage::Chunk(bytes) => u64::try_from(bytes.len()).unwrap_or(u64::MAX),
                _ => 0,
            };
            let terminal = !matches!(message, RequestBodyMessage::Chunk(_));
            let sent = tokio::select! {
                sent = tx.send(message) => sent,
                () = cancelled_or_pending(control.as_deref()) => return None,
            };
            if sent.is_err() || terminal {
                return failure;
            }
            counted.fetch_add(length, std::sync::atomic::Ordering::Relaxed);
        }
    };
    tokio::pin!(feed);
    let result = tokio::select! {
        result = job.settled() => result,
        failure = &mut feed => {
            if let Some(error) = failure {
                if job.withdraw_queued() {
                    return map_err(&incomplete_body(error));
                }
            }
            job.settled().await
        },
    };
    match result {
        crate::bulk_transfer::BulkOutcome::Done(Ok(upload)) => Json(upload).into_response(),
        crate::bulk_transfer::BulkOutcome::Done(Err(error)) => map_err(&error),
        crate::bulk_transfer::BulkOutcome::ClientCancelled => {
            map_err(&crate::routes::transfer::client_cancelled_body())
        }
        // A lane shutdown and a panicked job, like a cancel, mean the write
        // did not complete and nothing was persisted, and neither is the
        // client's end, so the caller is told to retry rather than given a
        // result that never existed.
        crate::bulk_transfer::BulkOutcome::Cancelled => err(
            StatusCode::SERVICE_UNAVAILABLE,
            "upload did not complete".into(),
        ),
        // The client stopped sending for the lane's no-progress bound, which
        // ends its own request: each lane renders it as the body's timeout.
        crate::bulk_transfer::BulkOutcome::Stalled => map_err(&stalled_body(
            &destination,
            forwarded.load(std::sync::atomic::Ordering::Relaxed),
            bulk.stall_timeout(),
        )),
    }
}

/// State held by the workspace upload writer through the streamed body.
struct WorkspaceUploadWriter {
    workspace: Arc<chan_workspace::Workspace>,
    self_writes: Arc<crate::self_writes::SelfWrites>,
    export_job: Option<Arc<crate::window_bus::ExportJob>>,
    source_w: Option<String>,
}

/// The workspace lane on the shared upload job; the writer is
/// `workspace_upload_stream_sync`.
async fn stream_workspace_upload(
    bulk: &crate::bulk_transfer::BulkTransferTenant,
    events: Option<tokio::sync::broadcast::Sender<String>>,
    tracking: Option<crate::routes::transfer::TransferTracking>,
    writer: WorkspaceUploadWriter,
    destination: UploadDestination,
    field: Field<'_>,
) -> Response {
    stream_upload_tracked(
        bulk,
        events,
        tracking,
        field,
        destination.label(),
        move |cancel, mut rx| {
            workspace_upload_stream_sync(
                &writer.workspace,
                &writer.self_writes,
                &destination,
                writer.source_w.as_deref(),
                &mut rx,
                cancel,
                writer.export_job.as_deref(),
            )
        },
        err_from,
    )
    .await
}

fn workspace_upload_stream_sync(
    workspace: &chan_workspace::Workspace,
    self_writes: &crate::self_writes::SelfWrites,
    destination: &UploadDestination,
    source_w: Option<&str>,
    rx: &mut mpsc::Receiver<RequestBodyMessage>,
    cancel: &crate::bulk_transfer::BulkCancel,
    export_job: Option<&crate::window_bus::ExportJob>,
) -> chan_workspace::Result<UploadFileResponse> {
    let rel = workspace_upload_target(
        workspace,
        &destination.dir,
        destination.replace_path.as_deref(),
        &destination.filename,
    )?;
    let mut reservation = None;
    let mut permit = None;
    let result = workspace.write_atomic_stream(&rel, AtomicWriteKind::Bytes, |sink| {
        // Checked per chunk rather than once, so an abandoned upload returns
        // its admission slot within one chunk's work. The atomic writer's temp
        // file is discarded on this error, so nothing is left behind and the
        // target is untouched.
        consume_transfer_body(rx, cancel, &rel, |chunk| {
            if cancel.is_cancelled() {
                return Err(chan_workspace::ChanError::Io(
                    "upload cancelled before it completed".into(),
                ));
            }
            sink.write_chunk(chunk)
        })?;
        cancel.begin_finalization()?;
        if let Some(job) = export_job {
            permit = Some(job.begin_commit(&rel)?);
        }
        reservation = Some(if destination.replace_path.is_some() {
            self_writes.reserve_after_preflight(&rel)
        } else {
            self_writes.reserve_from(&rel, source_w)
        });
        Ok(())
    });
    match result {
        Ok(stat) => {
            if let Some(permit) = permit.as_mut() {
                permit.mark_committed();
            }
            Ok(UploadFileResponse {
                path: rel,
                size: stat.size,
            })
        }
        Err(error) => {
            if let Some(permit) = permit.as_mut() {
                permit.mark_failed(error.to_string());
            }
            if let Some(reservation) = reservation {
                self_writes.cancel(reservation);
            }
            Err(error)
        }
    }
}

fn workspace_upload_target(
    workspace: &chan_workspace::Workspace,
    dir: &str,
    replace_path: Option<&str>,
    original_name: &str,
) -> chan_workspace::Result<String> {
    if let Some(path) = replace_path {
        let trimmed = path.trim_matches('/');
        chan_workspace::fs_ops::validate_rel(trimmed)?;
        let stat = workspace.stat(trimmed)?;
        if stat.is_dir {
            return Err(chan_workspace::ChanError::Io(format!(
                "not a file: {trimmed}"
            )));
        }
        return Ok(trimmed.to_string());
    }

    let dir = normalize_dir_query(dir)?;
    if !dir.is_empty() {
        let stat = workspace.stat(&dir)?;
        if !stat.is_dir {
            return Err(chan_workspace::ChanError::Io(format!(
                "not a directory: {dir}"
            )));
        }
    }
    let filename = upload_leaf_filename(original_name)?;
    let rel = join_rel(&dir, &filename);
    if create_target_exists(workspace, &rel) {
        return Err(chan_workspace::ChanError::PathAlreadyExists(rel));
    }
    Ok(rel)
}

pub(crate) fn upload_leaf_filename(original_name: &str) -> chan_workspace::Result<String> {
    let leaf = original_name
        .trim()
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .trim();
    if leaf.is_empty() {
        return Err(chan_workspace::ChanError::PathEmpty);
    }
    if leaf == "." || leaf == ".." || leaf.contains('\0') {
        return Err(chan_workspace::ChanError::PathEscape);
    }
    chan_workspace::fs_ops::validate_rel(leaf)?;
    Ok(leaf.to_string())
}

#[cfg(test)]
#[cfg_attr(not(target_os = "linux"), allow(unused_imports, dead_code))]
mod file_browser_listing_tests {
    use super::{
        append_workspace_to_archive, create_target_exists, download_filename, download_path_sync,
        list_dir_entries, list_files_sync, upload_leaf_filename, verify_readable_workspace_tree,
        workspace_path_writable, workspace_upload_stream_sync, DownloadPayload, ListFilesQuery,
        UploadDestination, UploadFileResponse,
    };

    fn workspace_upload(
        workspace: &chan_workspace::Workspace,
        dir: &str,
        replace_path: Option<&str>,
        filename: &str,
        bytes: &[u8],
    ) -> chan_workspace::Result<UploadFileResponse> {
        let (tx, mut rx) = tokio::sync::mpsc::channel(2);
        tx.try_send(super::RequestBodyMessage::Chunk(
            axum::body::Bytes::copy_from_slice(bytes),
        ))
        .unwrap();
        tx.try_send(super::RequestBodyMessage::Complete).unwrap();
        drop(tx);
        workspace_upload_stream_sync(
            workspace,
            &crate::self_writes::SelfWrites::new(),
            &UploadDestination {
                dir: dir.to_string(),
                replace_path: replace_path.map(str::to_string),
                filename: filename.to_string(),
            },
            None,
            &mut rx,
            &crate::bulk_transfer::test_support::uncancelled(),
            None,
        )
    }

    static REMOVE_BEFORE_PREFLIGHT: std::sync::Mutex<Vec<std::path::PathBuf>> =
        std::sync::Mutex::new(Vec::new());
    static GROW_AFTER_DOWNLOAD_PREFLIGHT: std::sync::Mutex<Vec<(std::path::PathBuf, Vec<u8>)>> =
        std::sync::Mutex::new(Vec::new());

    pub(super) fn remove_before_download_preflight(
        workspace: &chan_workspace::Workspace,
        path: &str,
    ) {
        let path = workspace.root().join(path);
        let mut pending = REMOVE_BEFORE_PREFLIGHT.lock().unwrap();
        if let Some(index) = pending.iter().position(|candidate| candidate == &path) {
            pending.swap_remove(index);
            std::fs::remove_dir(path).unwrap();
        }
    }

    pub(super) fn schedule_growth_after_download_preflight(
        workspace: &chan_workspace::Workspace,
        path: &str,
        bytes: Vec<u8>,
    ) {
        GROW_AFTER_DOWNLOAD_PREFLIGHT
            .lock()
            .unwrap()
            .push((workspace.root().join(path), bytes));
    }

    pub(super) fn grow_after_download_preflight(workspace: &chan_workspace::Workspace, path: &str) {
        let candidate = workspace.root().join(path);
        let bytes = {
            let mut pending = GROW_AFTER_DOWNLOAD_PREFLIGHT.lock().unwrap();
            pending
                .iter()
                .position(|(scheduled, _)| scheduled == &candidate)
                .map(|index| pending.swap_remove(index).1)
        };
        if let Some(bytes) = bytes {
            workspace
                .write_bytes(
                    &super::join_rel(path.trim_matches('/'), "grew-after-preflight.bin"),
                    &bytes,
                )
                .unwrap();
        }
    }

    #[tokio::test]
    async fn missing_kind_download_preflight_route_keeps_400() {
        use axum::body::{to_bytes, Body};
        use axum::http::{header, Request, StatusCode};
        use tower::ServiceExt;

        let (_cfg, root, state) = super::doc_divert_tests::divert_app();
        std::fs::create_dir(root.path().join("vanished")).unwrap();
        REMOVE_BEFORE_PREFLIGHT
            .lock()
            .unwrap()
            .push(state.try_workspace().unwrap().root().join("vanished"));
        let response = crate::router(state)
            .oneshot(
                Request::builder()
                    .uri("/api/fs/vanished?download=1")
                    .header(header::AUTHORIZATION, "Bearer secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), 8192).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(
            !root.path().join("vanished").exists(),
            "preflight seam did not run"
        );
        assert!(json["error"]
            .as_str()
            .unwrap()
            .starts_with("io error: cannot read vanished:"));
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[test]
    fn missing_kind_download_preflight_name_preserves_404() {
        for message in [
            "The system cannot find the file specified. (os error 2)",
            "The system cannot find the path specified. (os error 3)",
        ] {
            let error = super::name_preflight_path(
                "notes/missing.md",
                chan_workspace::ChanError::from(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    message,
                )),
            );
            assert_eq!(
                error.to_string(),
                format!("io error: cannot read notes/missing.md: {message}")
            );
            assert_eq!(
                crate::error::err_from(&error).status(),
                axum::http::StatusCode::NOT_FOUND
            );
            assert!(
                !matches!(error, chan_workspace::ChanError::Io(_)),
                "kind lost: {error:?}"
            );
        }
    }

    #[tokio::test]
    async fn rename_into_subtree_route_is_400_without_mutation() {
        use axum::body::{to_bytes, Body};
        use axum::http::{header, Request, StatusCode};
        use tower::ServiceExt;

        let (_cfg, root, state) = super::doc_divert_tests::divert_app();
        state
            .try_workspace()
            .unwrap()
            .write_text("a/file.md", "# source\n")
            .unwrap();
        let response = crate::router(state)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/move")
                    .header(header::AUTHORIZATION, "Bearer secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"from":"a","to":"a/x/y"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), 8192).await.unwrap();
        let created_parent = root.path().join("a/x").exists();
        assert!(status == StatusCode::BAD_REQUEST && !created_parent,
            "status={status}; destination parent created inside source={created_parent}; body={body:?}");
        assert_eq!(
            std::fs::read_to_string(root.path().join("a/file.md")).unwrap(),
            "# source\n"
        );
    }

    #[test]
    fn list_files_sync_surfaces_drafts_dir_as_normal_in_root_folder() {
        // The drafts dir is a real in-root directory now, so the File
        // Browser lists it like any other folder (no metadata escape
        // hatch, no synthetic hiding) in both the recursive whole-tree
        // listing and the per-directory root listing.
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        std::fs::write(root.path().join("note.md"), "hi").unwrap();
        workspace
            .write_text(".Drafts/untitled-1/draft.md", "# draft\n")
            .unwrap();

        // Recursive whole-tree listing (dir = None) descends into .Drafts.
        let recursive = list_files_sync(&workspace, ListFilesQuery { dir: None }).unwrap();
        assert!(recursive
            .iter()
            .any(|entry| entry.path == ".Drafts/untitled-1/draft.md"));
        assert!(recursive.iter().any(|entry| entry.path == "note.md"));

        // Per-directory root listing (dir = "") shows .Drafts as a child.
        let root_dir = list_files_sync(
            &workspace,
            ListFilesQuery {
                dir: Some(String::new()),
            },
        )
        .unwrap();
        assert!(root_dir
            .iter()
            .any(|entry| entry.path == ".Drafts" && entry.is_dir));
        assert!(root_dir.iter().any(|entry| entry.path == "note.md"));
    }

    /// The recursive whole-tree listing (`GET /api/fs` without `dir`), taken
    /// while a streamed write holds its temporary on disk beside its target,
    /// leaves the temporary out, as the per-directory listing does. Other
    /// dot files stay listed.
    #[tokio::test]
    async fn recursive_listing_omits_an_in_flight_atomic_write_temporary() {
        use axum::body::{to_bytes, Body};
        use axum::http::{Request, StatusCode};
        use tower::ServiceExt;

        let (_cfg, root, state) = crate::routes::tests::served_state();
        let workspace = state.try_workspace().unwrap();
        std::fs::create_dir(root.path().join("sub")).unwrap();
        std::fs::write(root.path().join(".chan-note"), "user").unwrap();
        std::fs::write(root.path().join("sub/.hidden"), "user").unwrap();
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let writer = std::thread::spawn(move || {
            workspace.write_atomic_stream(
                "sub/upload.bin",
                chan_workspace::AtomicWriteKind::Bytes,
                |sink| {
                    sink.write_chunk(b"partial")?;
                    held_tx.send(()).unwrap();
                    // A panicking test drops the sender, which ends the wait.
                    let _ = release_rx.recv();
                    Ok(())
                },
            )
        });
        held_rx.recv().unwrap();
        let on_disk: Vec<String> = std::fs::read_dir(root.path().join("sub"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        assert!(
            on_disk
                .iter()
                .any(|name| chan_workspace::fs_ops::is_atomic_write_temp_name(name)),
            "the write's temporary is on disk: {on_disk:?}"
        );

        let response = crate::router(state)
            .oneshot(Request::get("/api/fs").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        release_tx.send(()).unwrap();
        writer.join().unwrap().unwrap();

        assert_eq!(status, StatusCode::OK, "{body:?}");
        let listed: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let paths: Vec<&str> = listed
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["path"].as_str().unwrap())
            .collect();
        assert!(
            !paths.iter().any(|path| path
                .split('/')
                .any(chan_workspace::fs_ops::is_atomic_write_temp_name)),
            "the recursive listing shows the temporary: {paths:?}"
        );
        for name in [".chan-note", "sub", "sub/.hidden"] {
            assert!(paths.contains(&name), "{name} missing: {paths:?}");
        }
    }

    #[test]
    fn list_files_sync_distinguishes_missing_root_from_empty_workspace() {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        let root_path = workspace.root().to_path_buf();
        std::fs::remove_dir_all(&root_path).expect("remove harness-owned workspace");

        let error = match list_files_sync(
            &workspace,
            ListFilesQuery {
                dir: Some(String::new()),
            },
        ) {
            Err(error) => error,
            Ok(_) => panic!("a missing root must not look like an empty file tree"),
        };
        assert!(
            matches!(
                error,
                chan_workspace::ChanError::WorkspaceRootMissing(ref missing)
                    if missing == &root_path
            ),
            "unexpected listing error: {error}"
        );
        assert!(!root_path.exists(), "listing recreated the workspace root");
    }

    #[test]
    fn list_dir_entries_lists_inside_drafts_dir() {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        workspace
            .write_text(".Drafts/untitled-1/draft.md", "# draft\n")
            .unwrap();

        let entries = list_dir_entries(&workspace, ".Drafts").unwrap();

        assert!(entries
            .iter()
            .any(|entry| entry.path == ".Drafts/untitled-1" && entry.is_dir));
    }

    #[test]
    fn create_target_exists_counts_directories_as_collisions() {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        workspace.create_dir("notes").unwrap();

        assert!(create_target_exists(&workspace, "notes"));
        assert!(!create_target_exists(&workspace, "missing"));
    }

    #[test]
    fn workspace_upload_writes_binary_with_original_leaf_name() {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        workspace.create_dir("assets").unwrap();

        let uploaded =
            workspace_upload(&workspace, "assets", None, "photo 1.PNG", &[1, 2, 3]).unwrap();

        assert_eq!(uploaded.path, "assets/photo 1.PNG");
        assert_eq!(uploaded.size, 3);
        assert_eq!(workspace.read("assets/photo 1.PNG").unwrap(), vec![1, 2, 3]);
    }

    #[test]
    fn workspace_upload_rejects_existing_target() {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        workspace.write_bytes("same.bin", b"old").unwrap();

        let err = workspace_upload(&workspace, "", None, "same.bin", b"new").unwrap_err();

        assert!(matches!(err, chan_workspace::ChanError::PathAlreadyExists(p) if p == "same.bin"));
        assert_eq!(workspace.read("same.bin").unwrap(), b"old");
    }

    #[test]
    fn download_path_sync_archives_a_readable_directory_tree() {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        workspace.create_dir("docs").unwrap();
        workspace.write_bytes("docs/a.txt", b"a").unwrap();
        workspace.write_bytes("docs/b.txt", b"b").unwrap();

        // The readability pre-flight passes for an ordinary tree; the stream
        // then builds the tar via the same append_workspace_to_archive walk.
        let payload = download_path_sync(&workspace, "docs", None).unwrap();
        assert!(matches!(payload, DownloadPayload::Archive));
        let mut bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut bytes);
            append_workspace_to_archive(&mut builder, &workspace, "docs", "docs").unwrap();
            builder.finish().unwrap();
        }
        assert!(!bytes.is_empty());
    }

    #[test]
    fn workspace_archive_preflight_matches_the_real_encoded_size() {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        workspace.create_dir("archive").unwrap();
        workspace.create_dir("archive/empty").unwrap();
        workspace.create_dir("archive/nested").unwrap();
        workspace.create_dir("archive/nested/deeper").unwrap();

        for size in [0, 1, 511, 512, 513] {
            workspace
                .write_bytes(&format!("archive/size-{size}.bin"), &vec![0x5a; size])
                .unwrap();
        }

        let archive_name = download_filename("archive");
        for path_len in [99, 100, 101, 180] {
            let leaf = "p".repeat(path_len - archive_name.len() - 1);
            workspace
                .write_bytes(&format!("archive/{leaf}"), b"x")
                .unwrap();
        }

        let long_dir = "q".repeat(255);
        let long_file = "r".repeat(248);
        let long_archive_path = format!("archive/{long_dir}/{long_file}");
        assert_eq!(long_archive_path.len(), 512);
        workspace
            .create_dir(&format!("archive/{long_dir}"))
            .unwrap();
        workspace.write_bytes(&long_archive_path, b"x").unwrap();

        #[cfg(unix)]
        {
            for target_len in [99, 100, 101, 180] {
                std::os::unix::fs::symlink(
                    "t".repeat(target_len),
                    root.path().join(format!("archive/link-{target_len}")),
                )
                .unwrap();
            }
            let long_link = "l".repeat(101);
            let long_target = "t".repeat(101);
            assert!(format!("archive/{long_link}").len() > 100);
            std::os::unix::fs::symlink(long_target, root.path().join("archive").join(long_link))
                .unwrap();
        }

        let planned = verify_readable_workspace_tree(&workspace, "archive").unwrap();
        let mut bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut bytes);
            append_workspace_to_archive(&mut builder, &workspace, "archive", &archive_name)
                .unwrap();
            builder.finish().unwrap();
        }

        assert_eq!(planned, bytes.len() as u64);
    }

    /// Preflight and archive both treat link targets as inert header data.
    #[cfg(unix)]
    #[test]
    fn download_path_sync_archives_symlinks_without_reading_targets() {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let outside = tempfile::TempDir::new().unwrap();
        let target = outside.path().join("secret.txt");
        std::fs::write(&target, vec![b'x'; 4096]).unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        workspace.create_dir("docs").unwrap();
        workspace.write_bytes("docs/a.txt", b"a").unwrap();
        std::os::unix::fs::symlink(&target, root.path().join("docs/escape.txt")).unwrap();

        let planned = verify_readable_workspace_tree(&workspace, "docs").unwrap();
        assert!(matches!(
            download_path_sync(&workspace, "docs", None).unwrap(),
            DownloadPayload::Archive
        ));
        let mut bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut bytes);
            append_workspace_to_archive(&mut builder, &workspace, "docs", "docs").unwrap();
            builder.finish().unwrap();
        }
        assert_eq!(planned, bytes.len() as u64);
        let mut archive = tar::Archive::new(bytes.as_slice());
        let mut found = false;
        let mut payload = 0;
        for entry in archive.entries().unwrap() {
            let entry = entry.unwrap();
            payload += entry.size();
            if entry.path().unwrap().as_ref() == std::path::Path::new("docs/escape.txt") {
                assert!(entry.header().entry_type().is_symlink());
                assert_eq!(entry.size(), 0);
                assert_eq!(entry.link_name().unwrap().unwrap().as_ref(), target);
                found = true;
            }
        }
        assert!(found);
        assert_eq!(payload, 1);
        assert!(workspace.read_bytes_bounded("docs/escape.txt").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn download_path_sync_preflights_an_unreadable_workspace_file() {
        use std::os::unix::fs::PermissionsExt;
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        workspace.create_dir("docs").unwrap();
        workspace.write_bytes("docs/secret.txt", b"x").unwrap();
        let secret = root.path().join("docs/secret.txt");
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Root bypasses permission bits; only assert when the chmod truly denies.
        if std::fs::File::open(&secret).is_ok() {
            return;
        }
        let message = match download_path_sync(&workspace, "docs", None) {
            Ok(_) => panic!("expected an unreadable-file error"),
            Err(e) => e.to_string(),
        };
        assert!(
            message.contains("secret.txt"),
            "error should name the file: {message}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn canonical_preflight_rejects_an_unwritable_upload_destination() {
        use std::os::unix::fs::PermissionsExt;

        // Puts the directory's mode back when the test ends, pass or fail, so
        // that a user who is not root can remove the temp directory.
        struct ModeRestore(std::path::PathBuf, std::fs::Permissions);
        impl Drop for ModeRestore {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, self.1.clone());
            }
        }

        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        workspace.create_dir("locked").unwrap();
        let locked = root.path().join("locked");
        let _restore = ModeRestore(
            locked.clone(),
            std::fs::metadata(&locked).unwrap().permissions(),
        );
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
        let err = workspace_upload(&workspace, "locked", None, "x.txt", b"data").unwrap_err();
        let message = err.to_string();
        assert!(message.contains("read-only"), "{message}");
        assert!(
            !root.path().join("locked/x.txt").exists(),
            "a rejected upload writes nothing"
        );
    }

    #[cfg(unix)]
    #[test]
    fn writable_metadata_projects_the_canonical_preflight() {
        use std::os::unix::fs::PermissionsExt;

        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        workspace.write_text("note.md", "old").unwrap();
        workspace.create_dir("notes").unwrap();

        assert!(workspace_path_writable(&workspace, "note.md"));
        assert!(!workspace_path_writable(&workspace, "notes"));

        let note = root.path().join("note.md");
        std::fs::set_permissions(&note, std::fs::Permissions::from_mode(0o444)).unwrap();
        assert!(!workspace_path_writable(&workspace, "note.md"));

        std::fs::set_permissions(&note, std::fs::Permissions::from_mode(0o644)).unwrap();
    }

    #[test]
    fn workspace_upload_replace_overwrites_existing_file() {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        workspace.write_text("same.md", "old").unwrap();

        let uploaded =
            workspace_upload(&workspace, "", Some("same.md"), "same.md", b"new").unwrap();

        assert_eq!(uploaded.path, "same.md");
        assert_eq!(uploaded.size, 3);
        assert_eq!(workspace.read_text("same.md").unwrap(), "new");
    }

    #[test]
    fn workspace_upload_replace_rejects_non_utf8_for_text_file() {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        workspace.write_text("same.md", "old").unwrap();

        let err = workspace_upload(&workspace, "", Some("same.md"), "same.md", &[0xff, 0xfe])
            .unwrap_err();

        assert!(
            matches!(err, chan_workspace::ChanError::NonUtf8EditableText(_)),
            "{err:?}"
        );
        assert!(err
            .to_string()
            .contains("non-UTF-8 bytes to editable text file"));
        assert_eq!(workspace.read_text("same.md").unwrap(), "old");
    }

    #[test]
    fn workspace_upload_replace_rejects_directory_target() {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        workspace.create_dir("notes").unwrap();

        let err = workspace_upload(&workspace, "", Some("notes"), "notes", b"new").unwrap_err();

        assert!(err.to_string().contains("not a file: notes"));
    }

    #[test]
    fn upload_leaf_filename_uses_basename_and_rejects_empty_names() {
        assert_eq!(
            upload_leaf_filename(r"C:\tmp\report.pdf").unwrap(),
            "report.pdf"
        );
        assert!(matches!(
            upload_leaf_filename(""),
            Err(chan_workspace::ChanError::PathEmpty)
        ));
        assert!(matches!(
            upload_leaf_filename(".."),
            Err(chan_workspace::ChanError::PathEscape)
        ));
    }
}

#[cfg(test)]
mod write_tests {
    use super::*;

    /// The bound on a wait for a stalled transfer to give up. The client
    /// side stays silent and connected through the wait (its sender or
    /// receiver is held until after it), so a transfer that waits on the
    /// client instead of its stall bound never ends inside it, and a green
    /// run ends at the test's short stall bound. It only decides how soon
    /// such a transfer reports; it is far below the default stall bound, so
    /// a transfer that ignored the test's bound still reads red.
    const STALL_HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(60);

    #[test]
    fn workspace_mutation_queries_share_the_256_byte_window_bound() {
        let at_limit = "w".repeat(256);
        let over_limit = "w".repeat(257);
        let mutation_at_limit = MutationWindowQuery {
            w: Some(at_limit.clone()),
            ..Default::default()
        };
        let upload_at_limit = UploadRootQuery {
            root: None,
            draft_id: None,
            w: Some(at_limit),
        };
        let mutation_over_limit = MutationWindowQuery {
            w: Some(over_limit.clone()),
            ..Default::default()
        };
        let upload_over_limit = UploadRootQuery {
            root: None,
            draft_id: None,
            w: Some(over_limit),
        };

        assert_eq!(
            [
                mutation_at_limit.window().map(str::len),
                upload_at_limit.window().map(str::len),
                mutation_over_limit.window().map(str::len),
                upload_over_limit.window().map(str::len),
            ],
            [Some(256), Some(256), None, None],
            "window query byte bound"
        );
    }

    #[test]
    fn read_file_sync_returns_editable_text_metadata() {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        workspace.write_text("note.md", "hello").unwrap();

        let result = read_file_sync(&workspace, "note.md").unwrap();

        match result {
            ReadFileResult::Text {
                content,
                mtime,
                mtime_ns,
                writable,
                path_class,
            } => {
                assert_eq!(content, "hello");
                assert!(mtime.is_some());
                assert!(mtime_ns.is_some());
                assert!(writable);
                assert_eq!(
                    path_class.map(|class| class.kind),
                    Some(chan_workspace::PathKind::RegularFile)
                );
            }
            ReadFileResult::Binary | ReadFileResult::TooLarge { .. } => {
                panic!("expected editable text result")
            }
        }
    }

    #[test]
    fn read_file_sync_returns_binary_bytes() {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        std::fs::write(root.path().join("image.bin"), [0, 1, 2, 3]).unwrap();

        let result = read_file_sync(&workspace, "image.bin").unwrap();

        assert!(matches!(result, ReadFileResult::Binary));
    }

    #[test]
    fn read_file_sync_serves_svg_as_binary_despite_text_content() {
        // An SVG is XML text and would pass the editable-text content
        // sniff, but Image-class paths must come back as raw bytes so
        // `<img src=/api/fs/x.svg>` renders (the route pairs the
        // Binary arm with content_type_for -> image/svg+xml). The
        // editor never opens Image-class paths as text, so nothing
        // loses the text view. Fragment-bearing embeds
        // (`./x.svg#w=250`) never reach this layer: the widget strips
        // the fragment from the fetch URL client-side.
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        let svg = "<svg xmlns=\"http://www.w3.org/2000/svg\"/>\n";
        std::fs::write(root.path().join("logo.svg"), svg).unwrap();

        assert!(matches!(
            read_file_sync(&workspace, "logo.svg").unwrap(),
            ReadFileResult::Binary
        ));
    }

    #[test]
    fn read_file_sync_sniffs_unknown_extension_text_as_text() {
        // An odd-suffix text file the extension classifier can't
        // type (here `.service`) must still open in the editor. Created
        // via std::fs because write_text only creates known-text paths.
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        std::fs::write(
            root.path().join("deploy.service"),
            "[Unit]\nDescription=demo\n",
        )
        .unwrap();

        match read_file_sync(&workspace, "deploy.service").unwrap() {
            ReadFileResult::Text { content, .. } => {
                assert_eq!(content, "[Unit]\nDescription=demo\n");
            }
            ReadFileResult::Binary | ReadFileResult::TooLarge { .. } => {
                panic!("expected sniffed text result")
            }
        }
    }

    #[test]
    fn buffered_text_read_reports_the_shared_editable_limit() {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        std::fs::File::create(root.path().join("oversized.md"))
            .unwrap()
            .set_len(chan_workspace::TEXT_WRITE_LIMIT + 1)
            .unwrap();

        assert!(matches!(
            read_file_sync(&workspace, "oversized.md").unwrap(),
            ReadFileResult::TooLarge {
                size,
                limit: chan_workspace::TEXT_WRITE_LIMIT,
            } if size == chan_workspace::TEXT_WRITE_LIMIT + 1
        ));
    }

    #[test]
    fn list_files_sync_resolves_pending_kind_per_dir() {
        // Per-directory listings sniff Other-class files so the file
        // browser shows a final text/binary kind, never "pending".
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        std::fs::create_dir(root.path().join("cfg")).unwrap();
        std::fs::write(root.path().join("cfg/zshrc-like"), "export A=1\n").unwrap();
        std::fs::write(root.path().join("cfg/blob"), [0u8, 1, 2, 0]).unwrap();

        let out = list_files_sync(
            &workspace,
            ListFilesQuery {
                dir: Some("cfg".to_string()),
            },
        )
        .unwrap();

        let kind_of = |name: &str| {
            out.iter()
                .find(|e| e.path == format!("cfg/{name}"))
                .and_then(|e| e.kind)
        };
        assert_eq!(kind_of("zshrc-like"), Some("text"));
        assert_eq!(kind_of("blob"), Some("binary"));
    }

    #[test]
    fn stream_read_file_sync_emits_meta_chunks_done_in_order() {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        workspace.write_text("note.md", "hello").unwrap();
        let mut lines = Vec::new();

        stream_read_file_sync(&workspace, "note.md", |bytes| {
            lines.push(String::from_utf8(bytes.to_vec()).unwrap());
            true
        })
        .unwrap();

        let events: Vec<serde_json::Value> = lines
            .iter()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(events[0]["type"], "meta");
        assert_eq!(events[0]["path"], "note.md");
        assert_eq!(events[0]["size"], 5);
        assert_eq!(events[0]["authority_version"], serde_json::Value::Null);
        assert_eq!(events[0]["disk_conflicted"], false);
        assert_eq!(events[1]["type"], "chunk");
        assert_eq!(events[1]["content"], "hello");
        assert_eq!(events[2]["type"], "done");
    }

    #[test]
    fn stream_read_file_sync_preserves_utf8_across_chunk_boundaries() {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        let content = format!(
            "{}é-tail",
            "a".repeat(chan_workspace::TEXT_READ_CHUNK_SIZE - 1)
        );
        workspace.write_text("split.md", &content).unwrap();
        let mut chunks = String::new();

        stream_read_file_sync(&workspace, "split.md", |bytes| {
            let event: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            if event["type"] == "chunk" {
                chunks.push_str(event["content"].as_str().unwrap());
            }
            true
        })
        .unwrap();

        assert_eq!(chunks, content);
    }

    #[test]
    fn stream_read_file_sync_stops_when_emit_returns_false() {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        workspace.write_text("note.md", "hello").unwrap();
        let mut lines = 0usize;

        stream_read_file_sync(&workspace, "note.md", |_| {
            lines += 1;
            false
        })
        .unwrap();

        assert_eq!(lines, 1);
    }

    /// The text stream a page loads a file through never ends in `done`
    /// over fewer bytes than its `meta` announced: a file another program
    /// truncates in place after the meta ends the stream in an error, so
    /// the page does not take the prefix for the file and its saved text.
    #[test]
    fn stream_read_file_sync_of_a_file_truncated_after_its_meta_ends_in_an_error() {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        workspace.write_text("note.md", "important").unwrap();
        let file = root.path().join("note.md");
        let mut types = Vec::new();

        let result = stream_read_file_sync(&workspace, "note.md", |bytes| {
            let event: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            if event["type"] == "meta" {
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(&file)
                    .unwrap()
                    .set_len(3)
                    .unwrap();
            }
            types.push(event["type"].as_str().unwrap().to_string());
            true
        });

        assert_eq!(
            (result.is_err(), types.iter().any(|kind| kind == "done")),
            (true, false),
            "(the stream failed, it said done) over a truncated file: {types:?}"
        );
    }

    #[test]
    fn query_flag_accepts_stream_one() {
        assert!(query_flag(&Some("1".to_string())));
        assert!(query_flag(&Some("true".to_string())));
        assert!(!query_flag(&None));
        assert!(!query_flag(&Some("0".to_string())));
    }

    #[test]
    fn download_path_sync_returns_editable_text_bytes() {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        workspace.write_text("notes/readme.md", "hello\n").unwrap();

        let payload = download_path_sync(&workspace, "notes/readme.md", None).unwrap();

        match payload {
            DownloadPayload::File(BinaryPlan::Full(reader)) => {
                let chunks: chan_workspace::Result<Vec<Vec<u8>>> = reader.collect();
                assert_eq!(chunks.unwrap().concat(), b"hello\n");
            }
            DownloadPayload::File(_) => panic!("expected a full-file download"),
            DownloadPayload::Archive => panic!("expected file download"),
        }
    }

    #[test]
    fn single_file_download_plan_never_owns_a_whole_file_vec() {
        let source = include_str!("files.rs");
        assert!(
            !source.contains("enum DownloadPayload {\n    File(Vec<u8>)"),
            "single-file downloads must carry the workspace's bounded reader, not a whole-file Vec"
        );
    }

    #[test]
    fn plain_binary_read_plan_never_owns_a_whole_file_vec() {
        let source = include_str!("files.rs");
        let binary_vec = concat!("Binary(Vec", "<u8>)");
        let unbounded_fallback = concat!("workspace.read(path).map(", "ReadFileResult::Binary)");
        assert!(
            !source.contains(binary_vec),
            "plain binary reads must carry a bounded plan, not whole-file bytes"
        );
        assert!(
            !source.contains(unbounded_fallback),
            "plain binary fallbacks must not call the unbounded read primitive"
        );
    }

    #[test]
    fn workspace_archive_walk_never_owns_a_whole_member_vec() {
        let source = include_str!("files.rs");
        let unbounded_member = concat!("let bytes = workspace.", "read(&child_source)?");
        assert!(
            !source.contains(unbounded_member),
            "workspace tar members must stream from a bounded reader"
        );
    }

    #[test]
    fn multipart_upload_handlers_never_collect_file_fields() {
        let workspace_route = include_str!("files.rs");
        let terminal_route = include_str!("transfer.rs");
        let collecting_pattern = concat!("let bytes = match field.", "bytes().await");
        let collecting_text_pattern = concat!("field.", "text().await");
        assert!(
            !workspace_route.contains(collecting_pattern),
            "workspace multipart files must be consumed chunk by chunk"
        );
        assert!(
            !terminal_route.contains(collecting_pattern),
            "terminal multipart files must be consumed chunk by chunk"
        );
        assert!(!workspace_route.contains(collecting_text_pattern));
        assert!(!terminal_route.contains(collecting_text_pattern));
    }

    #[test]
    fn route_table_delegates_streaming_limits_to_semantic_sinks() {
        let route_table = include_str!("../lib.rs");
        // Four semantic sinks own the streaming limit, so this enumeration keeps the global count tied to reviewed routes.
        let semantic_sink_mounts = [
            (
                "terminal upload via /api/fs",
                r#".route(
            "/api/fs/upload",
            post(crate::routes::transfer::api_terminal_upload_file)
                .layer(DefaultBodyLimit::disable()),
        )"#,
            ),
            (
                "standalone write via /api/fs",
                r#".route(
            "/api/fs/{*path}",
            put(crate::routes::standalone_fs::api_standalone_write_file)
                .layer(DefaultBodyLimit::disable()),
        )"#,
            ),
            (
                "workspace upload via /api/fs",
                r#".route(
            "/api/fs/upload",
            post(api_upload_file).layer(DefaultBodyLimit::disable()),
        )"#,
            ),
            (
                "workspace write via /api/fs",
                r#".route(
            "/api/fs/{*path}",
            put(api_write_file).layer(DefaultBodyLimit::disable()),
        )"#,
            ),
        ];

        for (name, mount) in &semantic_sink_mounts {
            assert!(
                route_table.contains(*mount),
                "route table omits the {name} semantic sink"
            );
        }
        assert_eq!(
            route_table.matches("DefaultBodyLimit::disable()").count(),
            semantic_sink_mounts.len(),
            "every body-limit disable must belong to an enumerated semantic sink"
        );
    }

    #[test]
    fn the_files_alias_is_not_mounted() {
        // `/api/files` was a compatibility alias for the `/api/fs` content and
        // transfer routes; nothing may mount it again. The refusal tests in
        // lib.rs mention the alias in request URLs, so this pin matches the
        // exact quoted mount literals rather than any occurrence.
        let route_table = include_str!("../lib.rs");
        for mount in [
            r#""/api/files""#,
            r#""/api/files/upload""#,
            r#""/api/files/{*path}""#,
        ] {
            assert!(
                !route_table.contains(mount),
                "the {mount} alias mount must not reappear in the route table"
            );
        }
    }

    /// A multipart body naming a destination and one file part, so a test can
    /// drive the upload route without a router.
    async fn upload_multipart(
        boundary: &str,
        dir: &str,
        filename: &str,
        content: &str,
    ) -> Multipart {
        use axum::extract::FromRequest;

        let body = format!(
            "--{boundary}\r\n\
             Content-Disposition: form-data; name=\"dir\"\r\n\r\n\
             {dir}\r\n\
             --{boundary}\r\n\
             Content-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\n\r\n\
             {content}\r\n\
             --{boundary}--\r\n"
        );
        let request = axum::http::Request::builder()
            .method("POST")
            .uri("/api/fs/upload")
            .body(Body::from(body))
            .map(|mut request| {
                request.headers_mut().insert(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}")
                        .parse()
                        .unwrap(),
                );
                request
            })
            .unwrap();
        Multipart::from_request(request, &()).await.unwrap()
    }

    #[tokio::test]
    async fn a_retired_export_job_cannot_upload_a_pdf_after_its_caller_failed() {
        let (_cfg, root, state) = super::doc_divert_tests::divert_app();
        let mut headers = HeaderMap::new();
        headers.insert("x-chan-export-job", "win-retired".parse().unwrap());
        let response = super::api_upload_file(
            State(Arc::clone(&state)),
            Query(super::UploadRootQuery::default()),
            headers,
            upload_multipart("retired-export", "", "late.pdf", "%PDF-late").await,
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert!(!root.path().join("late.pdf").exists());
    }

    #[tokio::test]
    async fn a_guarded_export_upload_commits_only_while_its_job_is_active() {
        let (_cfg, root, state) = super::doc_divert_tests::divert_app();
        let (id, _reply, _progress) = state.window_bus.register_export("active.pdf".into());
        let mut headers = HeaderMap::new();
        headers.insert("x-chan-export-job", id.parse().unwrap());
        let accepted = super::api_upload_file(
            State(Arc::clone(&state)),
            Query(super::UploadRootQuery::default()),
            headers.clone(),
            upload_multipart("active-export", "", "active.pdf", "%PDF-current").await,
        )
        .await;
        assert_eq!(accepted.status(), StatusCode::OK);
        assert_eq!(
            std::fs::read(root.path().join("active.pdf")).unwrap(),
            b"%PDF-current"
        );
        assert!(state.window_bus.retire_export(&id).await);
        let late = super::api_upload_file(
            State(state),
            Query(super::UploadRootQuery::default()),
            headers,
            upload_multipart("late-export", "", "late.pdf", "%PDF-late").await,
        )
        .await;
        assert_eq!(late.status(), StatusCode::NOT_FOUND);
        assert!(!root.path().join("late.pdf").exists());
    }

    #[tokio::test]
    async fn a_guarded_export_upload_matches_an_output_with_edge_slashes() {
        let (_cfg, root, state) = super::doc_divert_tests::divert_app();
        let (id, _reply, _progress) = state.window_bus.register_export("/slash.pdf".into());
        let mut headers = HeaderMap::new();
        headers.insert("x-chan-export-job", id.parse().unwrap());
        let response = super::api_upload_file(
            State(Arc::clone(&state)),
            Query(super::UploadRootQuery::default()),
            headers,
            upload_multipart("slash-export", "", "slash.pdf", "%PDF-current").await,
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "a leading slash must not change the guarded upload key"
        );
        assert_eq!(
            std::fs::read(root.path().join("slash.pdf")).unwrap(),
            b"%PDF-current"
        );
    }

    #[tokio::test]
    async fn an_inflight_export_upload_cannot_commit_after_retirement() {
        let (_cfg, root, state) = super::doc_divert_tests::divert_app();
        let (id, _reply, _progress) = state.window_bus.register_export("late.pdf".into());
        let job = state.window_bus.export_job(&id).unwrap();
        let workspace = state.try_workspace().unwrap();
        let writes = Arc::clone(&state.self_writes);
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let worker = tokio::task::spawn_blocking(move || {
            workspace_upload_stream_sync(
                &workspace,
                &writes,
                &UploadDestination {
                    dir: String::new(),
                    replace_path: None,
                    filename: "late.pdf".into(),
                },
                None,
                &mut rx,
                &crate::bulk_transfer::test_support::uncancelled(),
                Some(&job),
            )
        });
        tx.send(super::RequestBodyMessage::Chunk(Bytes::from_static(
            b"%PDF-",
        )))
        .await
        .unwrap();
        // Capacity one makes this send wait until the writer has consumed the
        // first chunk, so retirement happens after this upload is underway.
        tx.send(super::RequestBodyMessage::Chunk(Bytes::from_static(
            b"late",
        )))
        .await
        .unwrap();
        assert!(!state.window_bus.retire_export(&id).await);
        tx.send(super::RequestBodyMessage::Complete).await.unwrap();
        assert!(worker.await.unwrap().is_err());
        assert!(!root.path().join("late.pdf").exists());
    }

    /// Both sides of the bound on the workspace upload: a saturated lane
    /// refuses it and nothing is written, and the same upload succeeds once the
    /// lane drains. Checking only the refusal would pass against a route that
    /// was broken for an unrelated reason.
    #[tokio::test]
    async fn a_workspace_upload_refused_at_the_bound_writes_nothing() {
        let (lane, saturator) = crate::bulk_transfer::test_support::isolated_tenant();
        let (_cfg, root, state) =
            super::doc_divert_tests::divert_app_with_tenant(lane.tenant(), None);
        let (releases, held) = crate::bulk_transfer::test_support::saturate_admission(&saturator);

        let refused = super::api_upload_file(
            State(Arc::clone(&state)),
            Query(super::UploadRootQuery::default()),
            HeaderMap::new(),
            upload_multipart("refused-upload", "", "declined.bin", "payload").await,
        )
        .await;
        assert_eq!(
            refused.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "a full lane must refuse the upload rather than write it"
        );
        assert_eq!(
            refused
                .headers()
                .get(header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok()),
            Some("1"),
            "a refusal must tell the caller when to come back"
        );
        assert!(
            !root.path().join("declined.bin").exists(),
            "a refused upload must not create its target"
        );

        // Awaiting the held jobs is proof the slots are free, where dropping
        // the senders and continuing would only be a guess about timing.
        drop(releases);
        for job in held {
            let _ = job.outcome().await;
        }

        let admitted = super::api_upload_file(
            State(Arc::clone(&state)),
            Query(super::UploadRootQuery::default()),
            HeaderMap::new(),
            upload_multipart("admitted-upload", "", "admitted.bin", "payload").await,
        )
        .await;
        assert_eq!(
            admitted.status(),
            StatusCode::OK,
            "the same upload must succeed once the lane has capacity"
        );
        assert_eq!(
            std::fs::read(root.path().join("admitted.bin")).unwrap(),
            b"payload"
        );
    }

    /// `?root=filesystem` re-roots an upload at `/`, outside the workspace
    /// sandbox. A grant is shell-equivalent, so a grantee uploads there as the
    /// owner and a local caller do: the lane hands no caller anything its
    /// terminal does not.
    #[tokio::test]
    async fn a_grantee_can_upload_through_the_filesystem_root() {
        use crate::route_authority::test_support::Caller;
        use tower::ServiceExt;

        let (_cfg, _root, state) = super::doc_divert_tests::divert_app();
        let router = crate::router(state);
        let outside = tempfile::TempDir::new().unwrap();
        let dir = outside.path().to_string_lossy().into_owned();
        let boundary = "filesystem-root-upload";
        for caller in Caller::ALL {
            let filename = format!("{caller:?}.bin");
            let body = format!(
                "--{boundary}\r\n\
                 Content-Disposition: form-data; name=\"dir\"\r\n\r\n\
                 {dir}\r\n\
                 --{boundary}\r\n\
                 Content-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\n\r\n\
                 payload\r\n\
                 --{boundary}--\r\n"
            );
            let request = caller
                .stamp(
                    axum::http::Request::builder()
                        .method("POST")
                        .uri("/api/fs/upload?root=filesystem")
                        .header(
                            header::CONTENT_TYPE,
                            format!("multipart/form-data; boundary={boundary}"),
                        ),
                    None,
                )
                .body(Body::from(body))
                .unwrap();
            let response = router.clone().oneshot(request).await.unwrap();
            assert_eq!(
                response.status(),
                StatusCode::OK,
                "{caller:?} upload refused"
            );
            assert_eq!(
                std::fs::read(outside.path().join(&filename)).unwrap(),
                b"payload",
                "{caller:?} upload wrote nothing"
            );
        }
    }

    #[tokio::test]
    async fn a_transfer_records_the_requesting_window_in_its_notes() {
        use crate::self_writes::SelfWriteOrigin;
        let (_cfg, root, state) = super::doc_divert_tests::divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("copy.md", "copy").unwrap();
        workspace.write_text("move.md", "move").unwrap();
        std::fs::create_dir(root.path().join("dest")).unwrap();
        let window = || {
            Query(MutationWindowQuery {
                w: Some("w-1".into()),
                ..Default::default()
            })
        };
        let copied = api_fs_transfer(
            State(state.clone()),
            window(),
            HeaderMap::new(),
            Json(TransferBody {
                op: TransferOp::Copy,
                sources: vec!["copy.md".into()],
                dest_dir: "dest".into(),
                tag: Default::default(),
            }),
        )
        .await;
        assert_eq!(copied.status(), StatusCode::OK);
        assert_eq!(
            state.self_writes.origin("dest/copy.md"),
            SelfWriteOrigin::Window("w-1".into()),
            "copy created path named no window"
        );
        let moved = api_fs_transfer(
            State(state.clone()),
            window(),
            HeaderMap::new(),
            Json(TransferBody {
                op: TransferOp::Move,
                sources: vec!["move.md".into()],
                dest_dir: "dest".into(),
                tag: Default::default(),
            }),
        )
        .await;
        assert_eq!(moved.status(), StatusCode::OK);
        assert_eq!(
            state.self_writes.origin("move.md"),
            SelfWriteOrigin::Window("w-1".into()),
            "transfer from named no window"
        );
        assert_eq!(
            state.self_writes.origin("dest/move.md"),
            SelfWriteOrigin::Window("w-1".into()),
            "transfer to named no window"
        );
    }

    /// The copy/move asymmetry is deliberate, so it is pinned from both sides
    /// rather than left as a comment. A copy moves bytes and rides the lane; a
    /// move is a rename plus a link-rewrite walk and must stay off it, or an
    /// ordinary file-browser drag would wait behind two large downloads.
    #[tokio::test]
    async fn a_copy_batch_is_admitted_and_a_move_is_deliberately_not() {
        let (lane, saturator) = crate::bulk_transfer::test_support::isolated_tenant();
        let (_cfg, root, state) =
            super::doc_divert_tests::divert_app_with_tenant(lane.tenant(), None);
        let workspace = state.try_workspace().unwrap();
        workspace.write_bytes("copied.bin", b"payload").unwrap();
        workspace.write_bytes("moved.bin", b"payload").unwrap();
        std::fs::create_dir(root.path().join("dest")).unwrap();

        let (releases, held) = crate::bulk_transfer::test_support::saturate_admission(&saturator);

        let copied = super::api_fs_transfer(
            State(Arc::clone(&state)),
            Query(MutationWindowQuery::default()),
            HeaderMap::new(),
            Json(TransferBody {
                op: TransferOp::Copy,
                sources: vec!["copied.bin".into()],
                dest_dir: "dest".into(),
                tag: Default::default(),
            }),
        )
        .await;
        assert_eq!(
            copied.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "a copy moves bytes, so a full lane must refuse it"
        );
        assert!(
            !root.path().join("dest").join("copied.bin").exists(),
            "a refused copy must not have written anything"
        );

        let moved = super::api_fs_transfer(
            State(Arc::clone(&state)),
            Query(MutationWindowQuery::default()),
            HeaderMap::new(),
            Json(TransferBody {
                op: TransferOp::Move,
                sources: vec!["moved.bin".into()],
                dest_dir: "dest".into(),
                tag: Default::default(),
            }),
        )
        .await;
        assert_eq!(
            moved.status(),
            StatusCode::OK,
            "a move holds no admission, so a full lane must not block it"
        );
        assert!(
            root.path().join("dest").join("moved.bin").exists(),
            "the move must have completed while the lane was full"
        );

        drop(releases);
        for job in held {
            let _ = job.outcome().await;
        }
    }

    /// The ceiling at the route, from both sides: the upload that lands
    /// exactly on the configured value succeeds, and the one byte past it is
    /// refused with the target untouched and no temp file left behind.
    ///
    /// Asserting only the refusal would pass against a ceiling lower than the
    /// test believes, which is the failure mode a one-sided boundary test
    /// cannot see.
    #[tokio::test]
    async fn transfer_cap_admits_the_exact_ceiling_and_refuses_one_byte_over() {
        const CAP: u64 = 4096;
        let (lane, _saturator) = crate::bulk_transfer::test_support::isolated_tenant();
        let (_cfg, root, state) =
            super::doc_divert_tests::divert_app_with_tenant(lane.tenant(), Some(CAP));

        let exact = super::api_upload_file(
            State(Arc::clone(&state)),
            Query(super::UploadRootQuery::default()),
            HeaderMap::new(),
            upload_multipart("cap-exact", "", "exact.bin", &"z".repeat(CAP as usize)).await,
        )
        .await;
        assert_eq!(
            exact.status(),
            StatusCode::OK,
            "an upload of exactly the configured ceiling must be accepted"
        );
        assert_eq!(
            std::fs::metadata(root.path().join("exact.bin"))
                .unwrap()
                .len(),
            CAP
        );

        let over = super::api_upload_file(
            State(Arc::clone(&state)),
            Query(super::UploadRootQuery::default()),
            HeaderMap::new(),
            upload_multipart("cap-over", "", "over.bin", &"z".repeat(CAP as usize + 1)).await,
        )
        .await;
        assert_eq!(
            over.status(),
            StatusCode::PAYLOAD_TOO_LARGE,
            "one byte past the configured ceiling must be refused"
        );
        assert!(
            !root.path().join("over.bin").exists(),
            "a refused upload must leave no target"
        );
        assert_eq!(
            std::fs::read_dir(root.path())
                .unwrap()
                .filter_map(|entry| entry.ok())
                .filter(|entry| entry.file_name() != ".chan")
                .count(),
            1,
            "a refused upload must leave no temp file beside the accepted one"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn refused_oversized_copy_leaves_no_stage_or_descriptor() {
        const CAP: u64 = 4096;
        const HANDLE_SETTLE_READS: usize = 32;
        let (lane, _saturator) = crate::bulk_transfer::test_support::isolated_tenant();
        let (_cfg, root, state) =
            super::doc_divert_tests::divert_app_with_tenant(lane.tenant(), Some(CAP));
        std::fs::write(root.path().join("large.bin"), vec![0x42; CAP as usize + 1]).unwrap();
        std::fs::create_dir(root.path().join("dest")).unwrap();
        let canonical_root = root.path().canonicalize().unwrap();
        let source_path = canonical_root.join("large.bin");
        let destination_dir = canonical_root.join("dest");
        // Background workspace work can open the root itself while this runs.
        let descriptors = || {
            let mut targets: Vec<_> = std::fs::read_dir("/proc/self/fd")
                .unwrap()
                .filter_map(Result::ok)
                .filter_map(|fd| std::fs::read_link(fd.path()).ok())
                .filter(|target| target == &source_path || target.starts_with(&destination_dir))
                .collect();
            targets.sort();
            targets
        };
        let before = descriptors();
        let response = super::api_fs_transfer(
            State(state),
            Query(MutationWindowQuery::default()),
            HeaderMap::new(),
            Json(TransferBody {
                op: TransferOp::Copy,
                sources: vec!["large.bin".into()],
                dest_dir: "dest".into(),
                tag: Default::default(),
            }),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::PAYLOAD_TOO_LARGE,
            "the oversized copy was not refused"
        );
        assert_eq!(
            std::fs::read_dir(root.path().join("dest")).unwrap().count(),
            0,
            "the refused copy left its stage"
        );
        let beyond_before = |current: Vec<std::path::PathBuf>| {
            let mut baseline = before.clone();
            current
                .into_iter()
                .filter(|target| {
                    if let Some(index) = baseline.iter().position(|entry| entry == target) {
                        baseline.remove(index);
                        false
                    } else {
                        true
                    }
                })
                .collect::<Vec<_>>()
        };
        // A background directory walk can briefly hold dest, so a new descriptor must survive scheduler yields to count as a leak.
        let mut held = beyond_before(descriptors());
        for _ in 0..HANDLE_SETTLE_READS {
            if held.is_empty() {
                break;
            }
            tokio::task::yield_now().await;
            held = beyond_before(descriptors());
        }
        assert!(
            held.is_empty(),
            "the refused copy kept a descriptor: {held:?}"
        );
    }

    #[tokio::test]
    async fn workspace_upload_rejects_overflow_progressively_without_a_partial_target() {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        // A small configured ceiling, so overflow is reached in a few chunks
        // instead of by writing the default multi-gigabyte cap. That the test
        // can choose it at all is the point of the ceiling being configuration.
        const CAP: u64 = 4 * 1024 * 1024;
        let config_path = cfg.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!("workspaces = []\n[transfer]\nmax_bytes = {CAP}\n"),
        )
        .unwrap();
        let lib = chan_workspace::Library::open_at(config_path).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        let self_writes = Arc::new(crate::self_writes::SelfWrites::new());
        let (tx, mut rx) = mpsc::channel(8);
        let ws = Arc::clone(&workspace);
        let writes = Arc::clone(&self_writes);
        let consumer = tokio::task::spawn_blocking(move || {
            workspace_upload_stream_sync(
                &ws,
                &writes,
                &UploadDestination {
                    dir: String::new(),
                    replace_path: None,
                    filename: "too-large.bin".into(),
                },
                None,
                &mut rx,
                &crate::bulk_transfer::test_support::uncancelled(),
                None,
            )
        });
        let chunk = Bytes::from(vec![0x5a; 1024 * 1024]);
        let attempts = CAP / chunk.len() as u64 + 2;
        for _ in 0..attempts {
            if tx
                .send(RequestBodyMessage::Chunk(chunk.clone()))
                .await
                .is_err()
            {
                break;
            }
        }
        let _ = tx.send(RequestBodyMessage::Complete).await;
        drop(tx);

        let error = consumer.await.unwrap().unwrap_err();

        assert!(matches!(
            error,
            chan_workspace::ChanError::WriteTooLarge { .. }
        ));
        assert!(!root.path().join("too-large.bin").exists());
        assert!(!self_writes.should_suppress("too-large.bin"));
        // Read the directory itself: listings hide the writer's temporaries.
        assert_eq!(
            std::fs::read_dir(root.path()).unwrap().count(),
            0,
            "the rejected atomic upload must remove its temp"
        );
    }

    #[tokio::test]
    async fn disconnected_workspace_upload_keeps_replacement_and_removes_temp() {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        workspace.write_bytes("same.bin", b"old").unwrap();
        let self_writes = Arc::new(crate::self_writes::SelfWrites::new());
        let (tx, mut rx) = mpsc::channel(8);
        let ws = Arc::clone(&workspace);
        let writes = Arc::clone(&self_writes);
        let consumer = tokio::task::spawn_blocking(move || {
            workspace_upload_stream_sync(
                &ws,
                &writes,
                &UploadDestination {
                    dir: String::new(),
                    replace_path: Some("same.bin".into()),
                    filename: "ignored.bin".into(),
                },
                None,
                &mut rx,
                &crate::bulk_transfer::test_support::uncancelled(),
                None,
            )
        });
        tx.send(RequestBodyMessage::Chunk(Bytes::from_static(b"new")))
            .await
            .unwrap();
        drop(tx);

        assert!(consumer.await.unwrap().is_err());
        assert_eq!(workspace.read("same.bin").unwrap(), b"old");
        assert!(!self_writes.should_suppress("same.bin"));
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn binary_download_stream_is_byte_exact_with_attachment_metadata() {
        use axum::body::to_bytes;

        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        let expected: Vec<u8> = (0..(chan_workspace::BINARY_STREAM_CHUNK_SIZE * 2 + 17))
            .map(|index| (index % 251) as u8)
            .collect();
        workspace.write_bytes("large.bin", &expected).unwrap();
        let plan = match download_path_sync(&workspace, "large.bin", None).unwrap() {
            DownloadPayload::File(plan) => plan,
            DownloadPayload::Archive => panic!("expected file download"),
        };

        let response = stream_binary_download("large.bin", plan);

        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "application/octet-stream"
        );
        assert_eq!(
            response.headers()[header::CONTENT_DISPOSITION],
            "attachment; filename=\"large.bin\""
        );
        assert_eq!(
            response.headers()[header::CONTENT_LENGTH],
            expected.len().to_string()
        );
        assert_eq!(response.headers()[header::ACCEPT_RANGES], "bytes");
        assert!(response.headers().contains_key(header::ETAG));
        let actual = to_bytes(response.into_body(), expected.len() + 1)
            .await
            .unwrap();
        assert_eq!(actual.as_ref(), expected);
    }

    #[tokio::test]
    async fn download_ranges_cover_first_last_and_clamped_end() {
        use axum::body::to_bytes;

        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        let source = b"0123456789";
        workspace.write_bytes("resume.bin", source).unwrap();

        for (range, expected_range, expected) in [
            ("bytes=0-0", "bytes 0-0/10", &source[0..1]),
            ("bytes=9-", "bytes 9-9/10", &source[9..10]),
            ("bytes=7-99", "bytes 7-9/10", &source[7..10]),
        ] {
            let plan = match download_path_sync(&workspace, "resume.bin", Some(range)).unwrap() {
                DownloadPayload::File(plan) => plan,
                DownloadPayload::Archive => panic!("expected file download"),
            };
            let response = stream_binary_download("resume.bin", plan);
            assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
            assert_eq!(response.headers()[header::CONTENT_RANGE], expected_range);
            assert_eq!(response.headers()[header::ACCEPT_RANGES], "bytes");
            assert!(response.headers().contains_key(header::ETAG));
            let body = to_bytes(response.into_body(), expected.len() + 1)
                .await
                .unwrap();
            assert_eq!(body.as_ref(), expected);
        }
    }

    #[tokio::test]
    async fn download_strong_validator_changes_with_the_file() {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        workspace.write_bytes("resume.bin", b"before").unwrap();

        let first = match download_path_sync(&workspace, "resume.bin", None).unwrap() {
            DownloadPayload::File(plan) => stream_binary_download("resume.bin", plan),
            DownloadPayload::Archive => panic!("expected file download"),
        };
        let first_etag = first.headers()[header::ETAG].clone();
        assert!(!first_etag.to_str().unwrap().starts_with("W/"));
        drop(first);

        workspace
            .write_bytes("resume.bin", b"after-change")
            .unwrap();
        let second = match download_path_sync(&workspace, "resume.bin", None).unwrap() {
            DownloadPayload::File(plan) => stream_binary_download("resume.bin", plan),
            DownloadPayload::Archive => panic!("expected file download"),
        };
        assert_ne!(second.headers()[header::ETAG], first_etag);
    }

    #[test]
    fn resolve_range_covers_the_single_range_forms() {
        use RangeOutcome::*;

        // Well-formed, satisfiable.
        assert_eq!(
            resolve_range(Some("bytes=0-499"), 1000),
            Slice { start: 0, len: 500 }
        );
        assert_eq!(
            resolve_range(Some("bytes=500-"), 1000),
            Slice {
                start: 500,
                len: 500
            }
        );
        assert_eq!(
            resolve_range(Some("bytes=-200"), 1000),
            Slice {
                start: 800,
                len: 200
            }
        );
        // End clamps to EOF; oversized suffix means the whole file.
        assert_eq!(
            resolve_range(Some("bytes=900-4096"), 1000),
            Slice {
                start: 900,
                len: 100
            }
        );
        assert_eq!(
            resolve_range(Some("bytes=-4096"), 1000),
            Slice {
                start: 0,
                len: 1000
            }
        );
        // Single byte.
        assert_eq!(
            resolve_range(Some("bytes=0-0"), 1000),
            Slice { start: 0, len: 1 }
        );

        // Unsatisfiable: start at or past EOF, zero suffix, empty file.
        assert_eq!(resolve_range(Some("bytes=1000-"), 1000), Unsatisfiable);
        assert_eq!(resolve_range(Some("bytes=2000-2100"), 1000), Unsatisfiable);
        assert_eq!(resolve_range(Some("bytes=-0"), 1000), Unsatisfiable);
        assert_eq!(resolve_range(Some("bytes=0-"), 0), Unsatisfiable);

        // Ignored: absent, other units, malformed, inverted, multi-range.
        assert_eq!(resolve_range(None, 1000), Full);
        assert_eq!(resolve_range(Some("items=0-4"), 1000), Full);
        assert_eq!(resolve_range(Some("bytes=abc-"), 1000), Full);
        assert_eq!(resolve_range(Some("bytes=12"), 1000), Full);
        assert_eq!(resolve_range(Some("bytes=500-100"), 1000), Full);
        assert_eq!(resolve_range(Some("bytes=0-1,5-9"), 1000), Full);
    }

    fn media_workspace(
        source: &[u8],
    ) -> (
        tempfile::TempDir,
        tempfile::TempDir,
        Arc<chan_workspace::Workspace>,
    ) {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        workspace.write_bytes("clip.mp4", source).unwrap();
        (cfg, root, workspace)
    }

    fn media_source() -> Vec<u8> {
        (0..(chan_workspace::BINARY_STREAM_CHUNK_SIZE * 2 + 311))
            .map(|index| (index % 251) as u8)
            .collect()
    }

    #[tokio::test]
    async fn media_get_without_range_streams_the_whole_file_with_accept_ranges() {
        use axum::body::to_bytes;

        let source = media_source();
        let (_cfg, _root, workspace) = media_workspace(&source);

        let response = media_stream_response(workspace, "clip.mp4".into(), None).await;

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "video/mp4");
        assert_eq!(response.headers()[header::ACCEPT_RANGES], "bytes");
        assert_eq!(
            response.headers()[header::CONTENT_LENGTH],
            source.len().to_string()
        );
        assert!(!response.headers().contains_key(header::CONTENT_DISPOSITION));
        let actual = to_bytes(response.into_body(), source.len() + 1)
            .await
            .unwrap();
        assert_eq!(actual.as_ref(), source);
    }

    #[tokio::test]
    async fn media_range_request_streams_the_exact_slice_as_206() {
        use axum::body::to_bytes;

        let source = media_source();
        let (_cfg, _root, workspace) = media_workspace(&source);
        let start = chan_workspace::BINARY_STREAM_CHUNK_SIZE - 7;
        let end = chan_workspace::BINARY_STREAM_CHUNK_SIZE + 12;

        let response = media_stream_response(
            workspace,
            "clip.mp4".into(),
            Some(format!("bytes={start}-{end}")),
        )
        .await;

        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(response.headers()[header::ACCEPT_RANGES], "bytes");
        assert_eq!(
            response.headers()[header::CONTENT_RANGE],
            format!("bytes {start}-{end}/{}", source.len())
        );
        let len = end - start + 1;
        assert_eq!(response.headers()[header::CONTENT_LENGTH], len.to_string());
        let actual = to_bytes(response.into_body(), len + 1).await.unwrap();
        assert_eq!(actual.as_ref(), &source[start..=end]);
    }

    #[tokio::test]
    async fn media_open_and_suffix_ranges_resolve_against_eof() {
        use axum::body::to_bytes;

        let source = media_source();
        let (_cfg, _root, workspace) = media_workspace(&source);
        let start = source.len() - 300;

        let open_ended = media_stream_response(
            workspace.clone(),
            "clip.mp4".into(),
            Some(format!("bytes={start}-")),
        )
        .await;
        assert_eq!(open_ended.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            open_ended.headers()[header::CONTENT_RANGE],
            format!("bytes {start}-{}/{}", source.len() - 1, source.len())
        );
        let tail = to_bytes(open_ended.into_body(), 301).await.unwrap();
        assert_eq!(tail.as_ref(), &source[start..]);

        let suffix =
            media_stream_response(workspace, "clip.mp4".into(), Some("bytes=-300".into())).await;
        assert_eq!(suffix.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            suffix.headers()[header::CONTENT_RANGE],
            format!("bytes {start}-{}/{}", source.len() - 1, source.len())
        );
        let suffix_bytes = to_bytes(suffix.into_body(), 301).await.unwrap();
        assert_eq!(suffix_bytes.as_ref(), &source[start..]);
    }

    #[tokio::test]
    async fn media_unsatisfiable_range_is_416_and_invalid_range_degrades_to_full() {
        use axum::body::to_bytes;

        let source = media_source();
        let (_cfg, _root, workspace) = media_workspace(&source);

        let unsatisfiable = media_stream_response(
            workspace.clone(),
            "clip.mp4".into(),
            Some(format!("bytes={}-", source.len())),
        )
        .await;
        assert_eq!(unsatisfiable.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(
            unsatisfiable.headers()[header::CONTENT_RANGE],
            format!("bytes */{}", source.len())
        );

        let ignored =
            media_stream_response(workspace, "clip.mp4".into(), Some("bytes=0-1,5-9".into())).await;
        assert_eq!(ignored.status(), StatusCode::OK);
        let actual = to_bytes(ignored.into_body(), source.len() + 1)
            .await
            .unwrap();
        assert_eq!(actual.as_ref(), source);
    }

    #[tokio::test]
    async fn media_response_refuses_a_directory_with_a_media_extension() {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        std::fs::create_dir(root.path().join("weird.mp4")).unwrap();

        let response =
            media_stream_response(workspace, "weird.mp4".into(), Some("bytes=0-".into())).await;

        assert!(response.status().is_client_error() || response.status().is_server_error());
        assert_ne!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_ne!(response.status(), StatusCode::PARTIAL_CONTENT);
    }

    #[tokio::test]
    async fn dropping_binary_download_body_releases_the_bounded_reader() {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        let size = chan_workspace::BINARY_STREAM_CHUNK_SIZE * 24;
        workspace
            .write_bytes("disconnect.bin", &vec![0x5a; size])
            .unwrap();
        let reader = match download_path_sync(&workspace, "disconnect.bin", None).unwrap() {
            DownloadPayload::File(BinaryPlan::Full(reader)) => reader,
            DownloadPayload::File(_) => panic!("expected a full-file download"),
            DownloadPayload::Archive => panic!("expected file download"),
        };
        let (response, completed) =
            stream_binary_download_with_completion("disconnect.bin", reader);

        drop(response);

        tokio::time::timeout(std::time::Duration::from_secs(2), completed)
            .await
            .expect("disconnect must stop the bridge and release the bounded reader")
            .expect("download bridge completion sender dropped");
    }

    /// Build a registered workspace over a temp root, returning it with the
    /// guards that must outlive it.
    fn admitted_download_workspace() -> (
        tempfile::TempDir,
        tempfile::TempDir,
        Arc<chan_workspace::Workspace>,
    ) {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        (cfg, root, workspace)
    }

    fn admitted_download_workspace_with_cap(
        cap: u64,
    ) -> (
        tempfile::TempDir,
        tempfile::TempDir,
        Arc<chan_workspace::Workspace>,
    ) {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let config_path = cfg.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!("workspaces = []\n[transfer]\nmax_bytes = {cap}\n"),
        )
        .unwrap();
        let lib = chan_workspace::Library::open_at(config_path).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        (cfg, root, workspace)
    }

    #[tokio::test]
    async fn a_workspace_archive_refuses_a_tree_known_over_the_ceiling() {
        const CAP: u64 = 2048;
        let (_cfg, root, workspace) = admitted_download_workspace_with_cap(CAP);
        workspace.create_dir("archive").unwrap();
        std::fs::write(
            root.path().join("archive/over.bin"),
            vec![0x7e; CAP as usize + 1],
        )
        .unwrap();
        let (_lane, bulk) = crate::bulk_transfer::test_support::isolated_tenant();

        let response = stream_planned_workspace_download_tracked(
            &bulk,
            None,
            None,
            workspace,
            "archive".into(),
            None,
        )
        .await;

        assert_eq!(
            response.status(),
            StatusCode::PAYLOAD_TOO_LARGE,
            "a tree already known past the ceiling must be refused before streaming"
        );
        let message = String::from_utf8(
            axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(
            message.contains("4608") && message.contains("2048"),
            "the refusal must name the encoded archive size and its ceiling: {message}"
        );
    }

    #[tokio::test]
    async fn a_workspace_archive_over_the_ceiling_by_framing_is_refused_before_the_body() {
        const CAP: u64 = 2048;
        let (_cfg, _root, workspace) = admitted_download_workspace_with_cap(CAP);
        workspace.create_dir("archive").unwrap();
        workspace
            .write_bytes("archive/exact.bin", &vec![0x7e; CAP as usize])
            .unwrap();
        let (_lane, bulk) = crate::bulk_transfer::test_support::isolated_tenant();

        let response = stream_planned_workspace_download_tracked(
            &bulk,
            None,
            None,
            workspace,
            "archive".into(),
            None,
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::PAYLOAD_TOO_LARGE,
            "tar framing over the ceiling must be refused before streaming"
        );
        let message = String::from_utf8(
            axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(
            message.contains("4096") && message.contains("2048"),
            "the refusal must name the encoded archive size and its ceiling: {message}"
        );
    }

    #[tokio::test]
    async fn a_workspace_archive_body_uses_the_configured_ceiling_after_preflight() {
        use futures::StreamExt;

        const CAP: u64 = 2048;
        let (_cfg, _root, workspace) = admitted_download_workspace_with_cap(CAP);
        workspace.create_dir("archive").unwrap();
        super::file_browser_listing_tests::schedule_growth_after_download_preflight(
            &workspace,
            "archive",
            vec![0x5a; CAP as usize],
        );
        let (_lane, bulk) = crate::bulk_transfer::test_support::isolated_tenant();

        let response = stream_planned_workspace_download_tracked(
            &bulk,
            None,
            None,
            workspace,
            "archive".into(),
            None,
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);

        let mut stream = response.into_body().into_data_stream();
        let mut delivered = 0usize;
        let mut body_error = None;
        while let Some(chunk) =
            tokio::time::timeout(std::time::Duration::from_secs(5), stream.next())
                .await
                .unwrap()
        {
            match chunk {
                Ok(bytes) => delivered += bytes.len(),
                Err(error) => {
                    body_error = Some(error.to_string());
                    break;
                }
            }
        }

        assert_eq!(delivered, CAP as usize);
        assert!(
            body_error
                .as_deref()
                .is_some_and(|message| message.contains("2048 byte transfer ceiling")),
            "the route must report its configured ceiling: {body_error:?}"
        );
    }

    #[tokio::test]
    async fn whole_file_range_and_no_range_differ_in_status_not_in_bytes() {
        use axum::body::to_bytes;

        // The discriminating case for the Full-versus-Partial decision. A
        // `Range` spanning the whole file yields the SAME bytes and the SAME
        // Content-Length as no `Range` at all; only the status and
        // Content-Range differ. So a test that asserts the payload passes even
        // if the two cases are collapsed, which is why this asserts neither
        // body alone but the headers that actually carry the distinction.
        let (_cfg, root, workspace) = admitted_download_workspace();
        std::fs::write(root.path().join("whole.bin"), b"0123456789").unwrap();
        let bulk = crate::state::test_support::make_test_bulk_transfer_tenant();

        let full = stream_planned_workspace_download_tracked(
            &bulk,
            None,
            None,
            workspace.clone(),
            "whole.bin".into(),
            None,
        )
        .await;
        assert_eq!(full.status(), StatusCode::OK);
        assert!(
            full.headers().get(header::CONTENT_RANGE).is_none(),
            "a download with no Range must not answer with Content-Range"
        );
        assert_eq!(full.headers()[header::CONTENT_LENGTH], "10");

        let partial = stream_planned_workspace_download_tracked(
            &bulk,
            None,
            None,
            workspace,
            "whole.bin".into(),
            Some("bytes=0-".into()),
        )
        .await;
        assert_eq!(
            partial.status(),
            StatusCode::PARTIAL_CONTENT,
            "a Range covering the whole file is still a Range request"
        );
        assert_eq!(partial.headers()[header::CONTENT_RANGE], "bytes 0-9/10");
        assert_eq!(partial.headers()[header::CONTENT_LENGTH], "10");

        // Stated as an assertion rather than a comment: the bodies really are
        // identical, so anything asserting them cannot tell these cases apart.
        let full_bytes = to_bytes(full.into_body(), usize::MAX).await.unwrap();
        let partial_bytes = to_bytes(partial.into_body(), usize::MAX).await.unwrap();
        assert_eq!(full_bytes, partial_bytes);
        assert_eq!(&full_bytes[..], b"0123456789");
    }

    #[tokio::test]
    async fn admitted_download_declares_the_length_it_streams() {
        use axum::body::to_bytes;

        let (_cfg, root, workspace) = admitted_download_workspace();
        std::fs::write(root.path().join("sized.bin"), vec![7u8; 4096]).unwrap();
        let bulk = crate::state::test_support::make_test_bulk_transfer_tenant();

        let response = stream_planned_workspace_download_tracked(
            &bulk,
            None,
            None,
            workspace,
            "sized.bin".into(),
            Some("bytes=100-199".into()),
        )
        .await;
        let declared: usize = response.headers()[header::CONTENT_LENGTH]
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(
            response.headers()[header::CONTENT_RANGE],
            "bytes 100-199/4096"
        );

        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(
            body.len(),
            declared,
            "the declared length must equal the bytes streamed"
        );
        assert_eq!(declared, 100);
    }

    #[tokio::test]
    async fn admitted_shrink_fails_the_body_rather_than_completing_short() {
        use axum::body::to_bytes;

        // The interaction between the declared length and the shrink error.
        // The length is already on the wire when the reader reports its
        // shortfall, so ending the stream cleanly would answer 200 with fewer
        // bytes than promised. The body must fail instead.
        let (_cfg, root, workspace) = admitted_download_workspace();
        let declared = chan_workspace::BINARY_STREAM_CHUNK_SIZE * 256;
        let path = root.path().join("shrinking.bin");
        std::fs::File::create(&path)
            .unwrap()
            .set_len(declared as u64)
            .unwrap();
        let bulk = crate::state::test_support::make_test_bulk_transfer_tenant();

        let response = stream_planned_workspace_download_tracked(
            &bulk,
            None,
            None,
            workspace,
            "shrinking.bin".into(),
            None,
        )
        .await;
        assert_eq!(
            response.headers()[header::CONTENT_LENGTH],
            declared.to_string()
        );

        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_len(0)
            .unwrap();

        assert!(
            to_bytes(response.into_body(), declared + 1).await.is_err(),
            "an admitted transfer must fail rather than complete short of its declared length"
        );
    }

    #[tokio::test]
    async fn admitted_download_refuses_at_the_bound_without_opening_the_file() {
        let (_cfg, root, workspace) = admitted_download_workspace();
        let path = root.path().join("declined.bin");
        std::fs::write(&path, b"payload").unwrap();
        // Unreadable: if the refusal opened it, the plan would fail with a
        // permission error and the status would not be 503.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        }

        let (_lane, bulk) = crate::bulk_transfer::test_support::isolated_tenant();
        let (releases, _held) = crate::bulk_transfer::test_support::saturate_admission(&bulk);

        let response = stream_planned_workspace_download_tracked(
            &bulk,
            None,
            None,
            workspace,
            "declined.bin".into(),
            None,
        )
        .await;

        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            response
                .headers()
                .get(header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok()),
            Some("1")
        );

        drop(releases);
    }

    #[test]
    fn workspace_upload_finalization_rejects_late_cancellation() {
        let (_cfg, root, workspace) = admitted_download_workspace();
        let (tx, mut rx) = mpsc::channel(2);
        tx.try_send(RequestBodyMessage::Chunk(Bytes::from_static(b"whole")))
            .unwrap();
        tx.try_send(RequestBodyMessage::Complete).unwrap();
        let (cancel, close) = crate::bulk_transfer::test_support::cancel_switch();
        workspace_upload_stream_sync(
            &workspace,
            &crate::self_writes::SelfWrites::new(),
            &UploadDestination {
                dir: String::new(),
                replace_path: None,
                filename: "finalized.bin".into(),
            },
            None,
            &mut rx,
            &cancel,
            None,
        )
        .unwrap();
        close.cancel();
        assert!(
            !cancel.is_cancelled(),
            "workspace publication claims finalization before a late close"
        );
        assert_eq!(
            std::fs::read(root.path().join("finalized.bin")).unwrap(),
            b"whole"
        );
    }

    #[test]
    fn stalled_workspace_upload_preserves_target_without_a_sender() {
        let (_cfg, root, workspace) = admitted_download_workspace();
        std::fs::write(root.path().join("stalled.bin"), b"original").unwrap();
        let destination = UploadDestination {
            dir: String::new(),
            replace_path: Some("stalled.bin".into()),
            filename: "stalled.bin".into(),
        };
        let (tx, mut rx) = mpsc::channel(1);
        tx.try_send(RequestBodyMessage::Chunk(Bytes::from_static(b"partial")))
            .unwrap();
        let cancel = crate::bulk_transfer::test_support::with_stall_timeout(
            std::time::Duration::from_millis(25),
        );
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let result = workspace_upload_stream_sync(
                &workspace,
                &crate::self_writes::SelfWrites::new(),
                &destination,
                None,
                &mut rx,
                &cancel,
                None,
            );
            let _ = done_tx.send(result);
        });
        let result = done_rx.recv_timeout(STALL_HANG_GUARD);
        drop(tx);
        let error = result
            .expect("workspace upload kept waiting for a stalled client")
            .unwrap_err();
        thread.join().unwrap();
        assert!(error.to_string().contains("stalled"), "{error}");
        assert_eq!(
            std::fs::read(root.path().join("stalled.bin")).unwrap(),
            b"original"
        );
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn stalled_workspace_upload_returns_without_more_body_bytes() {
        tokio::time::timeout(STALL_HANG_GUARD, async {
            let (_cfg, root, workspace) = admitted_download_workspace();
            let (_lane, bulk) = crate::bulk_transfer::test_support::isolated_tenant();
            let bulk = bulk.with_stall_timeout(std::time::Duration::from_millis(25));
            let mut multipart = crate::bulk_transfer::test_support::stalled_multipart().await;
            let field = multipart.next_field().await.unwrap().unwrap();
            let destination = UploadDestination {
                dir: String::new(),
                replace_path: None,
                filename: "stalled.bin".into(),
            };
            let response = tokio::time::timeout(
                STALL_HANG_GUARD / 2,
                stream_workspace_upload(
                    &bulk,
                    None,
                    None,
                    WorkspaceUploadWriter {
                        workspace,
                        self_writes: Arc::new(crate::self_writes::SelfWrites::new()),
                        export_job: None,
                        source_w: None,
                    },
                    destination,
                    field,
                ),
            )
            .await
            .expect("upload response waited for more client bytes");
            assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
            assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
        })
        .await
        .unwrap();
    }

    #[test]
    fn stalled_workspace_reader_aborts_without_a_reader() {
        let (_cfg, root, workspace) = admitted_download_workspace();
        std::fs::write(root.path().join("stalled.bin"), b"data").unwrap();
        let reader = match download_path_sync(&workspace, "stalled.bin", None).unwrap() {
            DownloadPayload::File(BinaryPlan::Full(reader)) => reader,
            _ => panic!("expected a file"),
        };
        let (tx, rx) = mpsc::channel(1);
        tx.try_send(Ok(Bytes::from_static(b"full"))).unwrap();
        let cancel = crate::bulk_transfer::test_support::with_stall_timeout(
            std::time::Duration::from_millis(25),
        );
        let observed = cancel.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            send_reader_into(&tx, &cancel, reader);
            let _ = done_tx.send(());
        });
        let result = done_rx.recv_timeout(STALL_HANG_GUARD);
        drop(rx);
        result.expect("workspace reader stayed blocked on a full channel");
        thread.join().unwrap();
        assert!(observed.is_cancelled());
    }

    #[tokio::test]
    async fn stalled_workspace_download_releases_its_slot_and_errors() {
        let (_cfg, root, workspace) = admitted_download_workspace();
        std::fs::create_dir(root.path().join("tree")).unwrap();
        std::fs::write(
            root.path().join("tree/large.bin"),
            vec![0x44; chan_workspace::BINARY_STREAM_CHUNK_SIZE * 16],
        )
        .unwrap();
        for path in ["tree/large.bin", "tree"] {
            let (_lane, bulk) = crate::bulk_transfer::test_support::isolated_tenant();
            let bulk = bulk.with_stall_timeout(std::time::Duration::from_millis(250));
            let response = tokio::time::timeout(
                STALL_HANG_GUARD,
                stream_planned_workspace_download_tracked(
                    &bulk,
                    None,
                    None,
                    workspace.clone(),
                    path.into(),
                    None,
                ),
            )
            .await
            .unwrap();
            crate::bulk_transfer::test_support::assert_stalled_download_releases_slot(
                &bulk, response,
            )
            .await;
        }
    }

    /// The workspace text stream has the standalone stream's shape: a
    /// blocking producer, an eight-slot channel, a client that may stop
    /// reading. Sixteen chunks outrun the channel; with the response
    /// unpolled the producer must give up within the stall bound.
    #[test]
    fn unread_workspace_text_stream_frees_its_pool_thread() {
        let (_cfg, root, workspace) = admitted_download_workspace();
        std::fs::write(
            root.path().join("big.md"),
            "x".repeat(chan_workspace::TEXT_READ_CHUNK_SIZE * 16),
        )
        .unwrap();
        let mut frames = 0;
        stream_read_file_sync(&workspace, "big.md", |_| {
            frames += 1;
            true
        })
        .unwrap();
        assert!(
            frames > crate::stream_bridge::BRIDGE_CAPACITY + 1,
            "the producer must outrun the channel, got {frames} frames"
        );
        let (_lane, bulk) = crate::bulk_transfer::test_support::isolated_tenant();
        let bulk = bulk.with_stall_timeout(std::time::Duration::from_millis(25));
        let body = crate::stream_bridge::test_support::assert_unread_stream_frees_its_pool_thread(
            "workspace text stream",
            || stream_read_file_response(bulk.stall_signal(), workspace, "big.md".into()),
        );
        assert!(
            body.is_err(),
            "an abandoned stream must fail its body rather than end short"
        );
    }

    /// The raw byte read behind the workspace and standalone binary GETs
    /// has the same shape again: a blocking reader, an eight-slot channel,
    /// a client that may stop reading. Sixteen chunks outrun the channel.
    #[test]
    fn unread_raw_byte_stream_frees_its_pool_thread() {
        let (_cfg, root, workspace) = admitted_download_workspace();
        std::fs::write(
            root.path().join("big.bin"),
            vec![0x42; chan_workspace::BINARY_STREAM_CHUNK_SIZE * 16],
        )
        .unwrap();
        let chunks = match binary_plan_sync(&workspace, "big.bin", None).unwrap() {
            BinaryPlan::Full(reader) => reader.count(),
            _ => panic!("expected a whole-file plan"),
        };
        assert!(
            chunks > crate::stream_bridge::BRIDGE_CAPACITY + 1,
            "the reader must outrun the channel, got {chunks} chunks"
        );
        let plan = binary_plan_sync(&workspace, "big.bin", None).unwrap();
        let (_lane, bulk) = crate::bulk_transfer::test_support::isolated_tenant();
        let bulk = bulk.with_stall_timeout(std::time::Duration::from_millis(25));
        let body = crate::stream_bridge::test_support::assert_unread_stream_frees_its_pool_thread(
            "raw byte stream",
            || async { stream_binary_plan(bulk.stall_signal(), "big.bin", plan, false, None) },
        );
        assert!(
            body.is_err(),
            "an abandoned stream must fail its body rather than end short"
        );
    }

    #[test]
    fn send_reader_into_forwards_a_read_error_instead_of_ending_the_stream() {
        // The shrink path at the seam: the error must arrive as an item, not
        // as the end of the stream. A bridge that dropped it would leave the
        // response completing cleanly under its declared length.
        let (_cfg, root, workspace) = admitted_download_workspace();
        let declared = chan_workspace::BINARY_STREAM_CHUNK_SIZE * 4;
        let path = root.path().join("seam.bin");
        std::fs::File::create(&path)
            .unwrap()
            .set_len(declared as u64)
            .unwrap();
        let reader = match download_path_sync(&workspace, "seam.bin", None).unwrap() {
            DownloadPayload::File(BinaryPlan::Full(reader)) => reader,
            _ => panic!("expected a whole-file plan"),
        };
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(0)
            .unwrap();

        let (tx, mut rx) = mpsc::channel::<std::io::Result<Bytes>>(8);
        let cancel = crate::bulk_transfer::test_support::uncancelled();
        std::thread::spawn(move || send_reader_into(&tx, &cancel, reader));

        let mut saw_error = false;
        while let Some(message) = rx.blocking_recv() {
            if message.is_err() {
                saw_error = true;
            }
        }
        assert!(
            saw_error,
            "a shrink must reach the body as an error item, not as a clean end"
        );
    }

    /// A job cancelled before it reads sends no DATA, but it does send the
    /// error that ends the body. Sending nothing at all is what a client
    /// receives as a clean end, and on a length-declaring response that is a
    /// short body presented as a complete one.
    #[test]
    fn send_reader_into_sends_no_data_but_does_fail_when_cancelled() {
        let (_cfg, root, workspace) = admitted_download_workspace();
        std::fs::write(root.path().join("cancelled.bin"), vec![1u8; 4096]).unwrap();
        let reader = match download_path_sync(&workspace, "cancelled.bin", None).unwrap() {
            DownloadPayload::File(BinaryPlan::Full(reader)) => reader,
            _ => panic!("expected a whole-file plan"),
        };

        let (tx, mut rx) = mpsc::channel::<std::io::Result<Bytes>>(8);
        let cancel = crate::bulk_transfer::test_support::cancelled();
        std::thread::spawn(move || send_reader_into(&tx, &cancel, reader));

        let first = rx
            .blocking_recv()
            .expect("a cancelled job must not end cleanly");
        assert!(
            first.is_err(),
            "the only item a cancelled job sends is the error that fails the body"
        );
        assert!(
            rx.blocking_recv().is_none(),
            "nothing follows the error, and no data chunk is ever sent"
        );
    }

    /// The cadence, which is the half of the cancellation contract whose
    /// violation actually leaks a slot. A check hoisted above the loop stops a
    /// job cancelled before it started and never stops one cancelled while it
    /// runs, so an abandoned transfer holds its admission until the file
    /// finishes naturally, the effective bound drifts down over a session, and
    /// nothing ever errors. The lane merely looks busy.
    ///
    /// The test above cannot see that, because a pre-set signal is caught by
    /// both shapes. Capacity 1 is what makes this one discriminate: the writer
    /// blocks until the test takes a chunk, so cancelling after the first
    /// receive happens strictly after any pre-loop check would have run and
    /// passed. Only a per-iteration check can still stop it.
    #[tokio::test]
    async fn send_reader_into_stops_when_cancelled_mid_stream() {
        const CHUNKS: usize = 64;
        let (_cfg, root, workspace) = admitted_download_workspace();
        std::fs::write(
            root.path().join("long.bin"),
            vec![7u8; chan_workspace::BINARY_STREAM_CHUNK_SIZE * CHUNKS],
        )
        .unwrap();
        let plan = |workspace: &chan_workspace::Workspace| match download_path_sync(
            workspace, "long.bin", None,
        )
        .unwrap()
        {
            DownloadPayload::File(BinaryPlan::Full(reader)) => reader,
            _ => panic!("expected a whole-file plan"),
        };

        // Its own lane. This does not saturate, but the writer holds an
        // admission slot while blocked on the capacity-1 channel, which on the
        // shared test lane would occupy capacity for every other test running
        // at that moment.
        let (_lane, bulk) = crate::bulk_transfer::test_support::isolated_tenant();

        // The control, and it is what stops the assertion below from passing
        // vacuously: an uncancelled run over the same file must deliver every
        // chunk. Without it, a reader that ended early for any unrelated reason
        // would satisfy the low count and prove nothing about cancellation.
        let control_reader = plan(&workspace);
        let (control_tx, mut control_rx) = mpsc::channel::<std::io::Result<Bytes>>(1);
        let control = bulk
            .submit(move |cancel| send_reader_into(&control_tx, cancel, control_reader))
            .expect("an idle lane admits");
        let mut control_delivered = 0;
        while control_rx.recv().await.is_some() {
            control_delivered += 1;
        }
        let _ = control.outcome().await;
        assert_eq!(
            control_delivered, CHUNKS,
            "an uncancelled reader must deliver the whole file, or the count below means nothing"
        );

        let reader = plan(&workspace);
        let (tx, mut rx) = mpsc::channel::<std::io::Result<Bytes>>(1);
        let job = bulk
            .submit(move |cancel| send_reader_into(&tx, cancel, reader))
            .expect("an idle lane admits");

        assert!(
            rx.recv().await.is_some(),
            "the first chunk is what proves the writer is already inside the loop"
        );

        job.cancel();

        let mut delivered = 1;
        while rx.recv().await.is_some() {
            delivered += 1;
        }
        // Not an exact count: a chunk or two may be in flight between the
        // cancel and the writer's next check, and pinning that exactly would be
        // brittle for no gain. The discrimination is a handful against 64.
        assert!(
            delivered <= 4,
            "cancelled mid-stream, the reader delivered {delivered} of {CHUNKS} chunks; \
             a full-count delivery means the cancellation check was hoisted out of the \
             per-chunk loop, which leaks the admission slot for the rest of the transfer"
        );
    }
    /// Cancel is not synonymous with "the client is gone". `BulkTransferLane`'s
    /// Drop stores `true` into every active job's cancel flag at process
    /// shutdown, so a client mid-download at that moment is connected and
    /// draining. On this arm the response has already declared its
    /// `Content-Length`, so a silent stop answers 200 with fewer bytes than
    /// promised, which is the truncation the declared length exists to prevent.
    ///
    /// Asserting only that the stream ended does NOT discriminate: it ends
    /// under both shapes. The assertion has to be that an error item reaches
    /// the body, including the job outcome when the byte channel is full.
    #[tokio::test]
    async fn cancelled_length_declaring_stream_fails_rather_than_ending_clean() {
        const CHUNKS: usize = 64;
        let (_cfg, root, workspace) = admitted_download_workspace();
        std::fs::write(
            root.path().join("cancelled-live.bin"),
            vec![3u8; chan_workspace::BINARY_STREAM_CHUNK_SIZE * CHUNKS],
        )
        .unwrap();
        let reader = match download_path_sync(&workspace, "cancelled-live.bin", None).unwrap() {
            DownloadPayload::File(BinaryPlan::Full(reader)) => reader,
            _ => panic!("expected a whole-file plan"),
        };

        let (_lane, bulk) = crate::bulk_transfer::test_support::isolated_tenant();
        // Capacity 1: the writer is provably inside its loop once the first
        // chunk has been taken, so the cancel lands mid-stream.
        let (tx, mut rx) = mpsc::channel::<std::io::Result<Bytes>>(1);
        let job = bulk
            .submit(move |cancel| send_reader_into(&tx, cancel, reader))
            .expect("admitted");

        assert!(
            rx.recv().await.is_some_and(|first| first.is_ok()),
            "the first chunk must arrive before the cancel"
        );

        job.cancel();

        let (alive_tx, _alive_rx) = tokio::sync::oneshot::channel();
        let body = crate::routes::transfer::download_body(rx, job, alive_tx, None);
        let mut stream = body.into_data_stream();
        let mut delivered = 1;
        let mut saw_error = false;
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while let Some(message) = stream.next().await {
                delivered += 1;
                saw_error |= message.is_err();
            }
        })
        .await
        .unwrap();
        assert!(
            delivered < CHUNKS,
            "the cancel must stop the stream well before the file ends"
        );
        assert!(
            saw_error,
            "a cancelled transfer must fail its body even when the byte channel was full"
        );
    }

    #[tokio::test]
    async fn shrinking_download_fails_instead_of_completing_short() {
        use axum::body::to_bytes;

        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        let declared = chan_workspace::BINARY_STREAM_CHUNK_SIZE * 256;
        let path = root.path().join("shrinking.bin");
        std::fs::File::create(&path)
            .unwrap()
            .set_len(declared as u64)
            .unwrap();
        let plan = match download_path_sync(&workspace, "shrinking.bin", None).unwrap() {
            DownloadPayload::File(plan) => plan,
            DownloadPayload::Archive => panic!("expected file download"),
        };
        let response = stream_binary_download("shrinking.bin", plan);
        assert_eq!(
            response.headers()[header::CONTENT_LENGTH],
            declared.to_string()
        );

        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_len(0)
            .unwrap();

        assert!(
            to_bytes(response.into_body(), declared + 1).await.is_err(),
            "a source shrink must fail the framed transfer"
        );
    }

    #[cfg(unix)]
    #[test]
    fn bounded_file_download_refuses_special_paths_and_keeps_directories_separate() {
        use std::os::unix::fs::symlink;

        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        workspace.create_dir("dir").unwrap();
        workspace.write_bytes("target.bin", b"x").unwrap();
        symlink("target.bin", root.path().join("link.bin")).unwrap();

        assert!(matches!(
            download_path_sync(&workspace, "dir", None).unwrap(),
            DownloadPayload::Archive
        ));
        assert!(matches!(
            download_path_sync(&workspace, "link.bin", None).unwrap(),
            DownloadPayload::Archive
        ));
        assert!(super::binary_plan_sync(&workspace, "link.bin", None).is_err());
    }

    #[test]
    fn download_path_sync_archives_directory_tree() {
        use std::collections::BTreeMap;
        use std::io::Read;

        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        workspace.create_dir("notes").unwrap();
        workspace.create_dir("notes/deep").unwrap();
        workspace.write_text("notes/readme.md", "hello\n").unwrap();
        workspace
            .write_text("notes/deep/todo.txt", "todo\n")
            .unwrap();

        let payload = download_path_sync(&workspace, "notes", None).unwrap();
        assert!(matches!(payload, DownloadPayload::Archive));

        // The stream builds the archive via append_workspace_to_archive; assert its
        // contents through the same walk.
        let mut bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut bytes);
            append_workspace_to_archive(&mut builder, &workspace, "notes", "notes").unwrap();
            builder.finish().unwrap();
        }
        let mut archive = tar::Archive::new(std::io::Cursor::new(bytes));
        let mut files = BTreeMap::new();
        for entry in archive.entries().unwrap() {
            let mut entry = entry.unwrap();
            if !entry.header().entry_type().is_file() {
                continue;
            }
            let path = entry.path().unwrap().to_string_lossy().into_owned();
            let mut body = String::new();
            entry.read_to_string(&mut body).unwrap();
            files.insert(path, body);
        }

        assert_eq!(
            files.get("notes/readme.md").map(String::as_str),
            Some("hello\n")
        );
        assert_eq!(
            files.get("notes/deep/todo.txt").map(String::as_str),
            Some("todo\n")
        );
    }

    #[test]
    fn download_content_disposition_uses_safe_basename() {
        assert_eq!(
            content_disposition_attachment("notes/readme.md"),
            "attachment; filename=\"readme.md\"",
        );
        assert_eq!(
            content_disposition_attachment("notes/bad\"name.md"),
            "attachment; filename=\"bad_name.md\"",
        );
        assert_eq!(
            content_disposition_archive("notes/bad:name"),
            "attachment; filename=\"bad_name.tar\"",
        );
    }

    /// The runtime `assert_uses_blocking_pool` needs: one blocking thread,
    /// which the helper holds while it drives the handler.
    fn one_blocking_thread_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap()
    }

    #[test]
    fn api_read_file_text_runs_off_runtime_thread() {
        one_blocking_thread_runtime().block_on(async {
            let (_cfg, root, state) = super::doc_divert_tests::divert_app();
            std::fs::write(root.path().join("note.md"), "hello").unwrap();
            let response = crate::state::test_support::assert_uses_blocking_pool(api_read_file(
                State(state),
                AxumPath("note.md".to_string()),
                Query(ReadFileQuery::default()),
                HeaderMap::new(),
            ))
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let file: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(file["content"], "hello");
        });
    }

    /// Park every worker of `tenant`'s lane and return once each is running,
    /// so the next admitted job waits in the queue. Dropping the senders
    /// releases the workers.
    fn hold_lane_workers(
        tenant: &crate::bulk_transfer::BulkTransferTenant,
    ) -> (
        Vec<std::sync::mpsc::Sender<()>>,
        Vec<crate::bulk_transfer::BulkJob<()>>,
    ) {
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let mut releases = Vec::new();
        let mut held = Vec::new();
        for _ in 0..crate::bulk_transfer::ACTIVE_CAPACITY {
            let (release, park) = std::sync::mpsc::channel::<()>();
            let started = started_tx.clone();
            releases.push(release);
            held.push(
                tenant
                    .submit(move |_| {
                        let _ = started.send(());
                        let _ = park.recv();
                    })
                    .expect("within the lane's capacity"),
            );
        }
        for _ in 0..crate::bulk_transfer::ACTIVE_CAPACITY {
            started_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("every lane worker picks up a held job");
        }
        (releases, held)
    }

    /// The download branch plans on the transfer lane, which keeps the plan
    /// off both the runtime thread and the blocking pool that editor saves
    /// and terminal spawns queue on.
    /// Both lane workers and the pool's only thread are held before the
    /// first poll, and the file is created after it. A plan run on the
    /// runtime thread during that poll finds no file, and a plan on the pool
    /// cannot finish while the pool stays held, so either fails the pin. A
    /// plan run on the runtime thread in a later poll, such as after waiting
    /// for a lane admission, sees the file, and the pin passes.
    #[test]
    fn api_read_file_download_plans_on_the_transfer_lane() {
        one_blocking_thread_runtime().block_on(async {
            use futures::FutureExt;
            use std::time::Duration;

            let (lane, bulk) = crate::bulk_transfer::test_support::isolated_tenant();
            let (_cfg, root, state) = super::doc_divert_tests::divert_app_with_tenant(bulk, None);
            let holder = lane.tenant();
            let (lane_releases, _held) = hold_lane_workers(&holder);
            let (pool_started_tx, pool_started_rx) = std::sync::mpsc::channel();
            let (pool_release_tx, pool_release_rx) = std::sync::mpsc::channel::<()>();
            let pool_blocker = tokio::task::spawn_blocking(move || {
                pool_started_tx.send(()).unwrap();
                pool_release_rx
                    .recv()
                    .expect("the test releases the pool itself");
            });
            pool_started_rx
                .recv_timeout(Duration::from_secs(5))
                .unwrap();

            let download = api_read_file(
                State(state),
                AxumPath("late.bin".to_string()),
                Query(ReadFileQuery {
                    download: Some("1".to_string()),
                    ..ReadFileQuery::default()
                }),
                HeaderMap::new(),
            );
            tokio::pin!(download);
            assert!(
                download.as_mut().now_or_never().is_none(),
                "the download answered before the transfer lane ran its plan"
            );
            std::fs::write(root.path().join("late.bin"), b"planned late").unwrap();
            drop(lane_releases);
            let response = tokio::time::timeout(Duration::from_secs(5), download)
                .await
                .expect("the download plan waited on the blocking pool, not the transfer lane");
            assert_eq!(
                response.status(),
                StatusCode::OK,
                "the plan ran before the lane admitted it and saw no file"
            );
            let body = tokio::time::timeout(
                Duration::from_secs(5),
                axum::body::to_bytes(response.into_body(), usize::MAX),
            )
            .await
            .expect("the download body completed")
            .unwrap();
            assert_eq!(&body[..], b"planned late");

            pool_release_tx.send(()).unwrap();
            tokio::time::timeout(Duration::from_secs(5), pool_blocker)
                .await
                .unwrap()
                .unwrap();
        });
    }

    #[test]
    fn api_list_files_runs_off_runtime_thread() {
        one_blocking_thread_runtime().block_on(async {
            let (_cfg, root, state) = super::doc_divert_tests::divert_app();
            std::fs::write(root.path().join("listed.md"), "x").unwrap();
            let response = crate::state::test_support::assert_uses_blocking_pool(api_list_files(
                State(state),
                Query(ListFilesQuery { dir: None }),
            ))
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let entries: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert!(entries
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["path"] == "listed.md"));
        });
    }

    #[tokio::test]
    async fn a_create_a_delete_and_a_move_note_the_window_that_asked() {
        use crate::self_writes::{SelfWriteOrigin, SelfWrites};
        let (_cfg, root, mut state) = super::doc_divert_tests::divert_app();
        // The notes are read after each route returns, and a route that
        // fsyncs several files can take longer than the production window
        // on a busy disk, so a later note of its own would evict the first.
        // A window past any host's cost keeps every note this test reads;
        // the window's own expiry is pinned with synthetic times elsewhere.
        Arc::get_mut(&mut state).expect("fresh state").self_writes =
            Arc::new(SelfWrites::with_window(std::time::Duration::from_secs(600)));
        let window = || {
            Query(MutationWindowQuery {
                w: Some("w-1".into()),
                ..Default::default()
            })
        };
        let origin = |path: &str| state.self_writes.origin(path);

        let created = api_create_file(
            State(state.clone()),
            window(),
            Json(CreateBody {
                path: "created.md".into(),
                is_dir: false,
                content: Some("x".into()),
                tag: Default::default(),
            }),
        )
        .await;
        assert_eq!(created.status(), StatusCode::CREATED);
        assert_eq!(
            origin("created.md"),
            SelfWriteOrigin::Window("w-1".into()),
            "create named no window"
        );

        let plain = api_create_file(
            State(state.clone()),
            Query(MutationWindowQuery::default()),
            Json(CreateBody {
                path: "plain_delete.md".into(),
                is_dir: false,
                content: Some("x".into()),
                tag: Default::default(),
            }),
        )
        .await;
        assert_eq!(plain.status(), StatusCode::CREATED);
        assert_eq!(
            origin("plain_delete.md"),
            SelfWriteOrigin::Windowless,
            "fixture: the delete target already named a window"
        );
        let deleted = api_delete_file(
            State(state.clone()),
            Query(DeleteFileQuery {
                w: Some("w-1".into()),
                ..Default::default()
            }),
            AxumPath("plain_delete.md".into()),
        )
        .await;
        assert_eq!(deleted.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            origin("plain_delete.md"),
            SelfWriteOrigin::Window("w-1".into()),
            "delete named no window"
        );

        let workspace = state.try_workspace().unwrap();
        workspace.write_text("old.md", "# Old\n").unwrap();
        workspace
            .write_text("src.md", "see [target](./old.md) for context\n")
            .unwrap();
        workspace.reindex(None).unwrap();
        let moved = api_move(
            State(state.clone()),
            window(),
            Json(MoveBody {
                from: "old.md".into(),
                to: "new.md".into(),
                tag: Default::default(),
            }),
        )
        .await;
        assert_eq!(moved.status(), StatusCode::OK);
        assert_eq!(
            origin("old.md"),
            SelfWriteOrigin::Window("w-1".into()),
            "move from named no window"
        );
        assert_eq!(
            origin("new.md"),
            SelfWriteOrigin::Window("w-1".into()),
            "move to named no window"
        );
        assert_eq!(
            origin("src.md"),
            SelfWriteOrigin::Windowless,
            "rewritten source named a window"
        );
        assert!(root.path().join("new.md").exists());

        let no_window = api_create_file(
            State(state.clone()),
            Query(MutationWindowQuery {
                w: Some("  ".into()),
                ..Default::default()
            }),
            Json(CreateBody {
                path: "plain.md".into(),
                is_dir: false,
                content: None,
                tag: Default::default(),
            }),
        )
        .await;
        assert_eq!(no_window.status(), StatusCode::CREATED);
        assert_eq!(
            origin("plain.md"),
            SelfWriteOrigin::Windowless,
            "no window became a writer"
        );
        let omitted = api_create_file(
            State(state.clone()),
            Query(MutationWindowQuery::default()),
            Json(CreateBody {
                path: "omitted.md".into(),
                is_dir: false,
                content: None,
                tag: Default::default(),
            }),
        )
        .await;
        assert_eq!(omitted.status(), StatusCode::CREATED);
        assert_eq!(
            origin("omitted.md"),
            SelfWriteOrigin::Windowless,
            "absent window became a writer"
        );
    }

    // A refused create, delete or move wrote nothing, so it must not leave a
    // self-write window that would hide a real external change to the path.
    #[test]
    fn a_failed_create_delete_or_move_leaves_no_self_write_window() {
        one_blocking_thread_runtime().block_on(async {
            let (_cfg, root, state) = super::doc_divert_tests::divert_app();
            std::fs::write(root.path().join("taken.md"), "x").unwrap();

            let response = api_create_file(
                State(state.clone()),
                Query(MutationWindowQuery::default()),
                Json(CreateBody {
                    path: "taken.md".to_string(),
                    is_dir: false,
                    content: Some("y".to_string()),
                    tag: Default::default(),
                }),
            )
            .await;
            assert!(!response.status().is_success());
            assert!(!state.self_writes.should_suppress("taken.md"), "create");

            let response = api_delete_file(
                State(state.clone()),
                Query(DeleteFileQuery::default()),
                AxumPath("missing.md".to_string()),
            )
            .await;
            assert!(!response.status().is_success());
            assert!(!state.self_writes.should_suppress("missing.md"), "delete");

            let response = api_move(
                State(state.clone()),
                Query(MutationWindowQuery::default()),
                Json(MoveBody {
                    from: "absent.md".to_string(),
                    to: "elsewhere.md".to_string(),
                    tag: Default::default(),
                }),
            )
            .await;
            assert!(!response.status().is_success());
            assert!(!state.self_writes.should_suppress("absent.md"), "move from");
            assert!(
                !state.self_writes.should_suppress("elsewhere.md"),
                "move to"
            );
        });
    }

    #[test]
    fn api_create_file_runs_off_runtime_thread() {
        one_blocking_thread_runtime().block_on(async {
            let (_cfg, root, state) = super::doc_divert_tests::divert_app();
            let created = root.path().join("created.md");
            let response = crate::state::test_support::assert_uses_blocking_pool_with_effect(
                api_create_file(
                    State(state),
                    Query(MutationWindowQuery::default()),
                    Json(CreateBody {
                        path: "created.md".to_string(),
                        is_dir: false,
                        content: Some("made".to_string()),
                        tag: Default::default(),
                    }),
                ),
                || created.exists(),
            )
            .await;
            assert_eq!(response.status(), StatusCode::CREATED);
            assert_eq!(
                std::fs::read_to_string(root.path().join("created.md")).unwrap(),
                "made"
            );
        });
    }

    #[test]
    fn api_delete_file_runs_off_runtime_thread() {
        one_blocking_thread_runtime().block_on(async {
            let (_cfg, root, state) = super::doc_divert_tests::divert_app();
            let doomed = root.path().join("doomed.md");
            std::fs::write(&doomed, "x").unwrap();
            let response = crate::state::test_support::assert_uses_blocking_pool_with_effect(
                api_delete_file(
                    State(state),
                    Query(DeleteFileQuery::default()),
                    AxumPath("doomed.md".to_string()),
                ),
                || !doomed.exists(),
            )
            .await;
            assert_eq!(response.status(), StatusCode::NO_CONTENT);
            assert!(!root.path().join("doomed.md").exists());
        });
    }

    #[test]
    fn create_file_sync_rejects_existing_directory_collision() {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        workspace.create_dir("notes").unwrap();

        let err = create_file_sync(
            &workspace,
            CreateBody {
                path: "notes".to_string(),
                is_dir: false,
                content: Some("body".to_string()),
                tag: Default::default(),
            },
        )
        .unwrap_err();

        assert!(matches!(
            err,
            chan_workspace::ChanError::PathAlreadyExists(_)
        ));
    }

    #[test]
    fn create_file_sync_refuses_a_file_created_inside_the_race_window() {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        let theirs = root.path().join("note.md");
        create_race_window::set(move || std::fs::write(theirs, "theirs").unwrap());

        let result = create_file_sync(
            &workspace,
            CreateBody {
                path: "note.md".to_string(),
                is_dir: false,
                content: Some("mine".to_string()),
                tag: Default::default(),
            },
        );

        assert!(
            matches!(result, Err(chan_workspace::ChanError::PathAlreadyExists(ref path)) if path == "note.md"),
            "a file created after the check must be a conflict: {result:?}"
        );
        assert_eq!(
            std::fs::read_to_string(root.path().join("note.md")).unwrap(),
            "theirs",
            "the file created inside the window survives"
        );
    }

    #[test]
    fn write_file_sync_reports_seconds_conflict() {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        workspace.write_text("note.md", "v1").unwrap();

        let err = write_file_sync(&workspace, "note.md", Some(0), None, "v2").unwrap_err();

        assert!(matches!(
            err,
            chan_workspace::ChanError::WriteConflict {
                current_mtime_ns: Some(_)
            }
        ));
        assert_eq!(workspace.read_text("note.md").unwrap(), "v1");
    }

    #[test]
    fn write_file_sync_reports_nanosecond_conflict() {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        workspace.write_text("note.md", "v1").unwrap();

        let err = write_file_sync(&workspace, "note.md", None, Some(0), "v2").unwrap_err();

        assert!(matches!(
            err,
            chan_workspace::ChanError::WriteConflict {
                current_mtime_ns: Some(_)
            }
        ));
        assert_eq!(workspace.read_text("note.md").unwrap(), "v1");
    }

    #[test]
    fn write_file_sync_returns_new_mtime() {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();

        let (mtime, mtime_ns) = write_file_sync(&workspace, "note.md", None, None, "v1").unwrap();

        assert!(mtime.is_some());
        assert!(mtime_ns.is_some());
        assert_eq!(workspace.read_text("note.md").unwrap(), "v1");
    }

    #[test]
    fn write_file_sync_accepts_matching_nanosecond_token() {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        workspace.write_text("note.md", "v1").unwrap();
        let ns = workspace.stat("note.md").unwrap().mtime_ns.unwrap();

        let (_mtime, mtime_ns) =
            write_file_sync(&workspace, "note.md", Some(0), Some(ns), "v2").unwrap();

        assert!(mtime_ns.is_some());
        assert_eq!(workspace.read_text("note.md").unwrap(), "v2");
    }

    #[test]
    fn parse_optional_mtime_ns_rejects_bad_values() {
        assert_eq!(parse_optional_mtime_ns(None).unwrap(), None);
        assert_eq!(parse_optional_mtime_ns(Some("123")).unwrap(), Some(123));
        assert!(parse_optional_mtime_ns(Some("")).is_err());
        assert!(parse_optional_mtime_ns(Some("nope")).is_err());
    }
}

pub async fn api_delete_file(
    State(state): State<Arc<AppState>>,
    Query(query): Query<DeleteFileQuery>,
    AxumPath(path): AxumPath<String>,
) -> Response {
    if query.root.is_some_and(|root| root != FileRoot::Workspace) || query.draft_id.is_some() {
        return err(
            StatusCode::BAD_REQUEST,
            "draft and filesystem identities cannot be deleted through the workspace file route"
                .into(),
        );
    }
    // chan-workspace's Workspace::remove moves a regular file, or a directory
    // with everything under it, to the workspace's trash, where it can be
    // restored, and refuses symlinks and other special files.
    let workspace = match state.try_workspace() {
        Ok(workspace) => workspace,
        Err(e) => return err_state(&e),
    };
    if query_flag(&query.if_empty) {
        return delete_if_empty(&state, workspace, &path, query.window()).await;
    }
    // Register the self-write before the blocking remove so the
    // watcher's Removed event carries the requesting window without racing
    // the await (see api_write_file: a note taken after the await would
    // report a phantom external removal).
    // A remove that fails deleted nothing, so its reservation is withdrawn.
    let reservation = state.self_writes.reserve_from(&path, query.window());
    let path_for_remove = path.clone();
    match run_blocking("delete file", move || workspace.remove(&path_for_remove)).await {
        Ok(Ok(())) => StatusCode::NO_CONTENT.into_response(),
        Ok(Err(e)) => {
            state.self_writes.cancel(reservation);
            err_from(&e)
        }
        Err(failed) => {
            state.self_writes.cancel(reservation);
            failed.into_response()
        }
    }
}

/// The close's discard of a file it found empty: delete `raw` only while it
/// is empty as a read of it finds it, 204 then; otherwise 409 with the code
/// `file_not_empty`, the file kept. A file another writer filled since the
/// tab read it is not empty, and nor is an empty file whose live session
/// holds text, which a read serves; a directory or a special file at the
/// path is kept too. A gone file answers as a delete of it does. A live
/// document session that holds empty text writes it first, after any write
/// of it in flight, so a tab emptied and closed at once is answered by the
/// text its session writes; a write that fails leaves the file to be judged
/// as it is. While a close of the editors is under way (a removal's or a
/// turn-off's hold, a reset, an import, a stop) nothing is written or
/// removed: 503 with `Retry-After`, as the classic writes answer. That is
/// looked at under the path's lock before the session writes, and again
/// just before the removal.
///
/// The path's lock is held from the look through the removal, as a classic
/// write on the disk path holds it from its last look through its rename, so
/// a classic write lands before the look or after the removal. It is taken
/// without a thread, and the blocking job that looks and removes owns it.
/// Another program's write is judged by the file itself
/// ([`chan_workspace::Workspace::remove_if_empty`]): the file is moved aside
/// before it is judged, so one filled after the look goes back to its name,
/// or is kept beside it (`kept_as`) when another file took the name. A
/// program that holds the file open from before the move and writes after
/// the moved file's look sends that text to the trash with the file.
async fn delete_if_empty(
    state: &Arc<AppState>,
    workspace: Arc<chan_workspace::Workspace>,
    raw: &str,
    window: Option<&str>,
) -> Response {
    let path = match session_path(raw) {
        Ok(path) => path,
        Err(error) => return err_from(&error),
    };
    let path_lock = state.doc_sessions.path_locks().lock(&path).await;
    // The session's write below writes the file, and no write lands while
    // a close of the editors is under way.
    if editors_closing(state) {
        return editors_frozen_response("delete");
    }
    // A live document session whose text a page emptied writes that text on
    // its own clock, and a write of it may be in flight: the session writes
    // now, after one in flight, so the look below meets the text the session
    // will write rather than the file before it. A drawing session's text is
    // its serialized scene, never empty, so it always counts as text below.
    if let Some(session) = state
        .doc_sessions
        .get(&path)
        .filter(|session| !session.is_removed() && session.http_read_view().content.is_empty())
    {
        flush_session(&session, &workspace, &state.self_writes).await;
    }
    let holds_text = state
        .doc_sessions
        .get(&path)
        .filter(|session| !session.is_removed())
        .map(|session| !session.http_read_view().content.is_empty())
        .or_else(|| {
            state
                .scene_sessions
                .get(&path)
                .filter(|session| !session.is_removed())
                .map(|session| !session.http_read_view().content.is_empty())
        })
        .unwrap_or(false);
    if holds_text {
        return file_not_empty_response(None);
    }
    // Noted before the file is moved aside, whose leaving the watcher reports
    // as the path's removal, and withdrawn before a file found filled goes
    // back, so its return reads as any other program's create.
    let reservation = state.self_writes.reserve_from(&path, window);
    let removed = run_blocking("delete empty file", {
        let state = Arc::clone(state);
        move || {
            let _path_lock = path_lock;
            // Looked at last, as close to the removal as a classic write's
            // commit looks before its rename: nothing is removed while a
            // close of the editors is under way.
            if editors_closing(&state) {
                return Ok(None);
            }
            workspace
                .remove_if_empty(&path, || state.self_writes.cancel(reservation))
                .map(Some)
        }
    })
    .await;
    match removed {
        Ok(Ok(Some(chan_workspace::EmptyRemoval::Removed))) => {
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(Ok(None)) => {
            state.self_writes.cancel(reservation);
            editors_frozen_response("delete")
        }
        Ok(Ok(Some(chan_workspace::EmptyRemoval::Kept))) => {
            state.self_writes.cancel(reservation);
            file_not_empty_response(None)
        }
        Ok(Ok(Some(chan_workspace::EmptyRemoval::KeptBeside(beside)))) => {
            state.self_writes.cancel(reservation);
            file_not_empty_response(Some(beside))
        }
        Ok(Err(error)) => {
            state.self_writes.cancel(reservation);
            err_from(&error)
        }
        Err(failed) => {
            state.self_writes.cancel(reservation);
            failed.into_response()
        }
    }
}

/// The body of [`file_not_empty_response`].
#[derive(Serialize)]
struct FileNotEmptyBody {
    /// Where the file is kept when another file took its name while the
    /// discard had it aside: the root-relative path beside that name.
    #[serde(skip_serializing_if = "Option::is_none")]
    kept_as: Option<String>,
}

/// The refusal of [`delete_if_empty`]: the file is not empty, and is kept,
/// at its name or at `kept_as`.
fn file_not_empty_response(kept_as: Option<String>) -> Response {
    let error = match &kept_as {
        Some(beside) => format!(
            "the file is not empty, so it was kept, as {beside}: another file took its name"
        ),
        None => "the file is not empty, so it was kept".into(),
    };
    err_code(
        StatusCode::CONFLICT,
        error,
        "file_not_empty",
        FileNotEmptyBody { kept_as },
    )
}

/// What a move holds from the write of the sessions it takes through its
/// rename ([`write_sessions_a_move_takes`]): the path lock of each, and each
/// session it wrote, marked removed, with that session's io lock, until
/// [`settle`](Self::settle). Dropped unsettled, each session takes its mark
/// back. The sessions and their io locks drop before the path locks taken
/// before them.
#[derive(Default)]
pub(crate) struct MoveHold {
    documents: Vec<crate::doc_sessions::Leaving>,
    drawings: Vec<crate::scene_sessions::Leaving>,
    paths: Vec<crate::path_locks::PathGuard>,
}

impl MoveHold {
    /// Once the move's rename is done or has failed, in the blocking job that
    /// ran it: a session whose file is no longer at its path stays removed
    /// and tells its pages so, and one whose file is still there is as it
    /// was. A path the workspace cannot look at is taken to hold its file.
    fn settle(&mut self, workspace: &chan_workspace::Workspace) {
        let gone = |path: &str| !workspace.try_exists(path).unwrap_or(true);
        for leaving in self.documents.drain(..) {
            let gone = gone(leaving.path());
            leaving.settle(gone);
        }
        for leaving in self.drawings.drain(..) {
            let gone = gone(leaving.path());
            leaving.settle(gone);
        }
    }
}

/// Write every live document and drawing session at one of `sources`, or
/// under one of them as a folder, before a move renames them, each under its
/// path's lock; the answer holds those locks, for the caller to keep through
/// its rename and [`MoveHold::settle`]. A session that still holds text its
/// file lacks after that (a conflict, a conflict over its file's removal, a
/// write that failed) refuses the whole move ([`unwritten_edits_refusal`]),
/// so a moved file never leaves behind an edit its pages were told was
/// taken.
///
/// A push takes no path lock. So once every session is written, each is
/// written again under its io lock until it holds no text its file lacks
/// and is marked removed in the same look at its state: a push read after
/// that is refused `moving` and stays unsent in its page, which dials again
/// and meets the session once the move settles it, one read before it is in
/// the moved file, and no session at a path the file left keeps an edit
/// there. A refusal marks no session, or takes its marks back.
async fn write_sessions_a_move_takes(
    state: &AppState,
    workspace: &Arc<chan_workspace::Workspace>,
    sources: &[&str],
) -> Result<MoveHold, Response> {
    let mut paths = Vec::new();
    for source in sources {
        // A path the workspace refuses holds no session; the move refuses it.
        let Ok(source) = session_path(source) else {
            continue;
        };
        paths.extend(state.doc_sessions.paths_at_or_under(&source));
        paths.extend(state.scene_sessions.paths_at_or_under(&source));
    }
    // Every move takes its locks in one order, so two moves never each hold
    // a lock the other waits for.
    paths.sort();
    paths.dedup();
    let mut hold = MoveHold::default();
    for path in &paths {
        hold.paths
            .push(state.doc_sessions.path_locks().lock(path).await);
    }
    // Every session first, so a refusal names each file that holds text it
    // lacks and marks no session.
    let mut unwritten = Vec::new();
    for path in &paths {
        let doc_unwritten = state
            .doc_sessions
            .flush_path(path, workspace, &state.self_writes)
            .await;
        let scene_unwritten = state
            .scene_sessions
            .flush_path(path, workspace, &state.self_writes)
            .await;
        if doc_unwritten || scene_unwritten {
            unwritten.push(path.clone());
        }
    }
    if !unwritten.is_empty() {
        return Err(unwritten_edits_refusal(&unwritten));
    }
    for path in &paths {
        let mut held_back = false;
        match state
            .doc_sessions
            .write_for_move(path, workspace, &state.self_writes)
            .await
        {
            crate::doc_sessions::MoveWrite::Leaving(leaving) => hold.documents.push(leaving),
            crate::doc_sessions::MoveWrite::Unwritten => held_back = true,
            crate::doc_sessions::MoveWrite::Nothing => {}
        }
        match state
            .scene_sessions
            .write_for_move(path, workspace, &state.self_writes)
            .await
        {
            crate::scene_sessions::MoveWrite::Leaving(leaving) => hold.drawings.push(leaving),
            crate::scene_sessions::MoveWrite::Unwritten => held_back = true,
            crate::scene_sessions::MoveWrite::Nothing => {}
        }
        if held_back {
            unwritten.push(path.clone());
        }
    }
    if unwritten.is_empty() {
        Ok(hold)
    } else {
        Err(unwritten_edits_refusal(&unwritten))
    }
}

/// The `409 unwritten_edits` refusal of a move over `paths`, whose live
/// sessions hold edits their files lack: nothing was moved.
fn unwritten_edits_refusal(paths: &[String]) -> Response {
    let error = match paths.split_last() {
        Some((only, [])) => format!(
            "nothing was moved: {only} holds edits not yet written to its file; move again once \
             they are saved or its conflict is resolved"
        ),
        Some((last, first)) => format!(
            "nothing was moved: {} and {last} hold edits not yet written to their files; move \
             again once they are saved or their conflicts are resolved",
            first.join(", ")
        ),
        None => "nothing was moved: edits not yet written to their files are held".into(),
    };
    err_code(
        StatusCode::CONFLICT,
        error,
        "unwritten_edits",
        serde_json::json!({ "paths": paths }),
    )
}

#[derive(Deserialize)]
pub struct MoveBody {
    pub(crate) from: String,
    pub(crate) to: String,
    #[serde(flatten)]
    tag: WorkspaceMutationTag,
}

pub async fn api_move(
    State(state): State<Arc<AppState>>,
    Query(window): Query<MutationWindowQuery>,
    Json(body): Json<MoveBody>,
) -> Response {
    if window.refuses_workspace_identity() || body.tag.refuses_workspace_identity() {
        return workspace_post_tag_refusal();
    }
    // Run the rename + link-rewrite pass on a blocking thread; the
    // rewrite walks N source files synchronously and can take a few
    // hundred ms on big directory moves. Keeping it off the tokio
    // worker pool avoids blocking other requests during the walk.
    let workspace = match state.try_workspace() {
        Ok(workspace) => workspace,
        Err(e) => return err_state(&e),
    };
    // The sessions the move takes write first, so the file moves with every
    // edit its pages were told was taken; their path locks are held through
    // the rename, and the sessions stay marked removed until it is done.
    let hold = match write_sessions_a_move_takes(&state, &workspace, &[body.from.as_str()]).await {
        Ok(hold) => hold,
        Err(refusal) => return refusal,
    };
    let from = body.from.clone();
    let to = body.to.clone();
    // Rename emits two notify events on most kernels (a Removed at
    // `from` and a Created at `to`); the rewrite pass also touches
    // every rewritten source. Note the endpoints before the blocking
    // rename (paths known up front) and the rewritten sources inside
    // the task as the rewrite reports them - all BEFORE the await
    // returns. A named window receives the name events with its writer;
    // a note taken after the await would race the watcher (see
    // api_write_file).
    // A failed rename moved nothing, so both endpoint reservations are
    // withdrawn on error.
    let reservations = [
        state.self_writes.reserve_from(&body.from, window.window()),
        state.self_writes.reserve_from(&body.to, window.window()),
    ];
    let self_writes = Arc::clone(&state.self_writes);
    let outcome = match run_blocking("move", move || {
        let mut hold = hold;
        #[cfg(test)]
        move_rename_hold::run(workspace.root(), &from);
        let outcome = workspace.rename_with_link_rewrite(&from, &to);
        hold.settle(&workspace);
        let outcome = outcome?;
        for path in &outcome.rewritten {
            self_writes.note(path);
        }
        Ok::<_, chan_workspace::ChanError>(outcome)
    })
    .await
    {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => {
            for reservation in reservations {
                state.self_writes.cancel(reservation);
            }
            return err_from(&e);
        }
        Err(failed) => {
            for reservation in reservations {
                state.self_writes.cancel(reservation);
            }
            return failed.into_response();
        }
    };
    Json(MoveResponse {
        renamed: outcome.renamed,
        rewritten: outcome.rewritten,
        conflicts: outcome.conflicts,
    })
    .into_response()
}

#[derive(Serialize)]
pub(crate) struct MoveResponse {
    pub(crate) renamed: Vec<(String, String)>,
    pub(crate) rewritten: Vec<String>,
    pub(crate) conflicts: Vec<String>,
}

/// Multi-entry move/copy for the File Browser clipboard + multi-drag
/// (FB capabilities). `op` selects move (cut/paste, drag) vs copy
/// (copy/paste); `sources` are the workspace-rooted POSIX paths of the
/// selection; `dest_dir` is the target directory ("" = workspace root).
#[derive(Deserialize)]
pub struct TransferBody {
    pub(crate) op: TransferOp,
    pub(crate) sources: Vec<String>,
    pub(crate) dest_dir: String,
    #[serde(flatten)]
    tag: WorkspaceMutationTag,
}

#[derive(Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum TransferOp {
    Move,
    Copy,
}

#[derive(Serialize, Default)]
pub(crate) struct TransferResponse {
    /// Completed source/destination pairs in request order, with collision-suffixed destinations.
    pub(crate) moved: Vec<TransferItem>,
    /// Sources skipped because the destination is their current parent (a no-op move). Resolution and mutation errors fail the batch; earlier entries stay applied, but no partial response is returned.
    pub(crate) skipped: Vec<String>,
    /// Link-rewrite CAS conflicts accumulated across all moved entries.
    pub(crate) conflicts: Vec<String>,
}

#[derive(Serialize)]
pub(crate) struct TransferItem {
    pub(crate) from: String,
    pub(crate) to: String,
}

/// Basename of a workspace-rooted POSIX path.
pub(crate) fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Parent dir of a workspace-rooted POSIX path ("" for a top-level entry).
pub(crate) fn parent_dir(path: &str) -> &str {
    match path.rfind('/') {
        Some(i) => &path[..i],
        None => "",
    }
}

pub async fn api_fs_transfer(
    State(state): State<Arc<AppState>>,
    Query(window): Query<MutationWindowQuery>,
    headers: HeaderMap,
    Json(body): Json<TransferBody>,
) -> Response {
    if window.refuses_workspace_identity() || body.tag.refuses_workspace_identity() {
        return workspace_post_tag_refusal();
    }
    let workspace = match state.try_workspace() {
        Ok(workspace) => workspace,
        Err(e) => return err_state(&e),
    };
    let dest_dir = body.dest_dir.trim_end_matches('/').to_string();
    let op = body.op;
    let sources = body.sources;
    let self_writes = Arc::clone(&state.self_writes);
    let source_w = window.window().map(str::to_string);

    // A copy moves bytes and is admitted to the transfer lane. A move is not,
    // and that is deliberate rather than an omission: it is a rename plus a
    // link-rewrite walk over markdown, which is metadata-sized work, and
    // putting it behind a two-slot bound would make an ordinary file-browser
    // drag wait behind two multi-gigabyte downloads. The lane exists to keep
    // interactive work ahead of bulk work, so admitting a move would invert it.
    let tracking = if matches!(op, TransferOp::Copy) {
        match crate::routes::transfer::TransferTracking::noncancellable(&headers, &state) {
            Ok(tracking) => tracking,
            Err(response) => return *response,
        }
    } else {
        None
    };
    let result = match op {
        TransferOp::Copy => {
            let job = match state.bulk_transfer.submit(move |cancel| {
                fs_transfer_batch_sync(
                    &workspace,
                    &self_writes,
                    op,
                    &dest_dir,
                    &sources,
                    source_w.as_deref(),
                    Some(cancel),
                )
            }) {
                Ok(job) => job,
                Err(full) => return full.into_response(),
            };
            let (_alive_tx, alive_rx) = tokio::sync::oneshot::channel::<std::convert::Infallible>();
            if let Some(tracking) = &tracking {
                crate::routes::ws::spawn_transfer_queue_reporter(
                    state.events_tx.clone(),
                    tracking.window_id.clone(),
                    tracking.transfer_id.clone(),
                    job.tracker(),
                    alive_rx,
                );
            }
            match job.outcome().await {
                crate::bulk_transfer::BulkOutcome::Done(result) => result,
                // A copy streams through no client channel, so its job never
                // parks at the no-progress bound.
                crate::bulk_transfer::BulkOutcome::Cancelled
                | crate::bulk_transfer::BulkOutcome::ClientCancelled
                | crate::bulk_transfer::BulkOutcome::Stalled => {
                    return err(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "copy did not complete".into(),
                    )
                }
            }
        }
        TransferOp::Move => {
            // As a move does: the sessions of every source the batch moves
            // write first, and any that cannot refuses the whole batch.
            let moving: Vec<&str> = sources
                .iter()
                .map(String::as_str)
                .filter(|src| parent_dir(src) != dest_dir)
                .collect();
            let hold = match write_sessions_a_move_takes(&state, &workspace, &moving).await {
                Ok(hold) => hold,
                Err(refusal) => return refusal,
            };
            match run_blocking("transfer", move || {
                let mut hold = hold;
                #[cfg(test)]
                for source in &sources {
                    move_rename_hold::run(workspace.root(), source);
                }
                let moved = fs_transfer_batch_sync(
                    &workspace,
                    &self_writes,
                    op,
                    &dest_dir,
                    &sources,
                    source_w.as_deref(),
                    None,
                );
                hold.settle(&workspace);
                moved
            })
            .await
            {
                Ok(result) => result,
                Err(failed) => return failed.into_response(),
            }
        }
    };

    let resp = match result {
        Ok(v) => v,
        Err(e) => return err_from(&e),
    };
    Json(resp).into_response()
}

/// Run one copy or move batch synchronously.
///
/// Created, moved and rewritten paths are noted after each workspace op reports
/// them. The watcher may publish an event before its note, without a writer;
/// a name event after a named note carries that window. Rewritten existing files
/// use windowless notes, which suppress matching events after the note.
///
/// `cancel` is `Some` only on the admitted copy path; a move holds no
/// admission, so it has no signal to observe.
fn fs_transfer_batch_sync(
    workspace: &chan_workspace::Workspace,
    self_writes: &crate::self_writes::SelfWrites,
    op: TransferOp,
    dest_dir: &str,
    sources: &[String],
    source_w: Option<&str>,
    cancel: Option<&crate::bulk_transfer::BulkCancel>,
) -> chan_workspace::Result<TransferResponse> {
    let mut resp = TransferResponse::default();
    for src in sources {
        // Checked per source, so an abandoned batch returns its admission slot
        // at the next entry rather than at the end of the batch. One entry is
        // the finest granularity available here: `Workspace::copy` owns the
        // per-file work and takes no cancellation signal, so a single very
        // large file still holds its slot until that file finishes.
        if cancel.is_some_and(|cancel| cancel.is_cancelled()) {
            return Err(chan_workspace::ChanError::Io(
                "transfer cancelled before it completed".into(),
            ));
        }
        let name = basename(src);
        // A move into the source's own current parent is a no-op
        // (and would otherwise resolve a needless " copy" suffix).
        if op == TransferOp::Move && parent_dir(src) == dest_dir {
            resp.skipped.push(src.clone());
            continue;
        }
        // Resolve a non-colliding destination name; both copy and a
        // cut-into-a-collision get a Finder-style " copy" suffix so
        // we never overwrite.
        let dest = workspace.resolve_free_name(dest_dir, name)?;
        match op {
            TransferOp::Move => {
                let outcome = workspace.rename_with_link_rewrite(src, &dest)?;
                for (from, to) in &outcome.renamed {
                    self_writes.note_from(from, source_w);
                    self_writes.note_from(to, source_w);
                }
                for path in &outcome.rewritten {
                    self_writes.note(path);
                }
                resp.conflicts.extend(outcome.conflicts);
            }
            TransferOp::Copy => {
                let outcome = workspace.copy(src, &dest)?;
                for path in &outcome.created {
                    self_writes.note_from(path, source_w);
                }
            }
        }
        self_writes.note_from(src, source_w);
        self_writes.note_from(&dest, source_w);
        resp.moved.push(TransferItem {
            from: src.clone(),
            to: dest,
        });
    }
    Ok(resp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn write_precondition_refusals_have_code_and_fields() {
        super::super::refusal_tests::assert_refusal(
            write_precondition_response(
                StatusCode::CONFLICT,
                Some(1_234_567_890),
                Some(LiveAuthority {
                    version: 7,
                    epoch: None,
                }),
                true,
            ),
            StatusCode::CONFLICT,
            serde_json::json!({
                "error": "file changed on disk since it was read",
                "code": "write_conflict",
                "current_mtime": 1,
                "current_mtime_ns": "1234567890",
                "current_authority_version": 7,
                "disk_conflicted": true,
            }),
        )
        .await;
        // A document session's refusal names its object beside its version.
        super::super::refusal_tests::assert_refusal(
            write_precondition_response(
                StatusCode::CONFLICT,
                Some(1_234_567_890),
                Some(LiveAuthority {
                    version: 7,
                    epoch: Some("0123456789abcdef0123456789abcdef"),
                }),
                false,
            ),
            StatusCode::CONFLICT,
            serde_json::json!({
                "error": "file changed on disk since it was read",
                "code": "write_conflict",
                "current_mtime": 1,
                "current_mtime_ns": "1234567890",
                "current_authority_version": 7,
                "current_authority_epoch": "0123456789abcdef0123456789abcdef",
                "disk_conflicted": false,
            }),
        )
        .await;
        super::super::refusal_tests::assert_refusal(
            write_precondition_response(StatusCode::PRECONDITION_REQUIRED, None, None, false),
            StatusCode::PRECONDITION_REQUIRED,
            serde_json::json!({
                "error": "a changed write must echo the authority version it last read",
                "code": "write_conflict",
                "current_mtime": null,
                "disk_conflicted": false,
            }),
        )
        .await;
    }

    /// The two answers a session builds for a classic write it refused over
    /// the conflict it holds, from its replace gate's refusal and from its
    /// forced flush's, name the conflict's disk side by its time
    /// (`conflict_disk_mtime_ns`) and its name (`conflict_disk_side`), a
    /// gone side by a null time and its name.
    #[tokio::test]
    async fn a_session_write_refused_over_its_conflict_names_the_side_by_name() {
        let body = |response: Response| async {
            assert_eq!(response.status(), StatusCode::CONFLICT);
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let refused = serde_json::from_slice::<serde_json::Value>(&bytes).unwrap();
            (
                refused["disk_conflicted"].clone(),
                refused.get("conflict_disk_mtime_ns").cloned(),
                refused.get("conflict_disk_side").cloned(),
            )
        };
        let mut outcomes = Vec::new();
        for (time, name) in [
            (Some(3_000_000_000), "0123456789abcdef"),
            (None, "fedcba9876543210"),
        ] {
            let view = || HttpWriteView {
                disk_mtime_ns: Some(2_000_000_000),
                authority_version: 5,
                epoch: None,
                conflict_mtime_ns: Some(time),
                conflict_disk_side: Some(name.to_string()),
                write_budget: 1024,
            };
            let refused = session_replace_response(
                HttpReplaceOutcome::Conflicted {
                    disk_mtime_ns: time,
                    disk_side: name.to_string(),
                },
                None,
                view,
            )
            .expect("a refusal");
            let unflushed = session_write_flush_response(false, 5, view, "scene");
            outcomes.push((body(refused).await, body(unflushed).await));
        }
        let named = |time: serde_json::Value, name: &str| {
            (
                serde_json::json!(true),
                Some(time),
                Some(serde_json::json!(name)),
            )
        };
        assert_eq!(
            outcomes,
            vec![
                (
                    named(serde_json::json!("3000000000"), "0123456789abcdef"),
                    named(serde_json::json!("3000000000"), "0123456789abcdef"),
                ),
                (
                    named(serde_json::Value::Null, "fedcba9876543210"),
                    named(serde_json::Value::Null, "fedcba9876543210"),
                ),
            ],
            "(the replace gate's refusal, the forced flush's), for a present side and a gone one"
        );
    }

    /// Each place that answers a session's refusal or acceptance of a write
    /// names the session object beside the version: the replace gate's three
    /// refusals, the conflict that arrives between replace and flush, and
    /// the accepted write. A drawing session names none at any of them.
    #[tokio::test]
    async fn epoch_rides_each_answer_a_session_write_builds() {
        const EPOCH: &str = "0123456789abcdef0123456789abcdef";
        let view = |epoch: Option<&str>, conflict: Option<Option<i64>>| HttpWriteView {
            disk_mtime_ns: Some(2_000_000_000),
            authority_version: 5,
            epoch: epoch.map(str::to_string),
            conflict_mtime_ns: conflict,
            conflict_disk_side: conflict.map(|_| "0123456789abcdef".to_string()),
            write_budget: 1024,
        };
        let body = |response: Response| async {
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
        };

        for epoch in [Some(EPOCH), None] {
            let named = epoch.map_or(serde_json::Value::Null, serde_json::Value::from);
            let outcomes = [
                (
                    HttpReplaceOutcome::PreconditionRequired {
                        current_version: 5,
                        disk_mtime_ns: Some(2_000_000_000),
                    },
                    StatusCode::PRECONDITION_REQUIRED,
                ),
                (
                    HttpReplaceOutcome::Stale {
                        current_version: 5,
                        disk_mtime_ns: Some(2_000_000_000),
                    },
                    StatusCode::CONFLICT,
                ),
                (
                    HttpReplaceOutcome::Conflicted {
                        disk_mtime_ns: Some(3_000_000_000),
                        disk_side: "0123456789abcdef".into(),
                    },
                    StatusCode::CONFLICT,
                ),
            ];
            for (outcome, status) in outcomes {
                let response = session_replace_response(outcome, epoch, || view(epoch, None))
                    .expect("a refusal");
                assert_eq!(response.status(), status);
                let refused = body(response).await;
                assert_eq!(refused["code"], "write_conflict", "{refused}");
                assert_eq!(refused["current_authority_version"], 5, "{refused}");
                assert_eq!(
                    refused
                        .get("current_authority_epoch")
                        .cloned()
                        .unwrap_or_default(),
                    named,
                    "{refused}"
                );
            }
            assert!(session_replace_response(
                HttpReplaceOutcome::Applied { version: 5 },
                epoch,
                || view(epoch, None)
            )
            .is_none());

            let response = session_write_flush_response(
                false,
                5,
                || view(epoch, Some(Some(3_000_000_000))),
                "doc",
            );
            assert_eq!(response.status(), StatusCode::CONFLICT);
            let refused = body(response).await;
            assert_eq!(refused["disk_conflicted"], true, "{refused}");
            assert_eq!(
                refused
                    .get("current_authority_epoch")
                    .cloned()
                    .unwrap_or_default(),
                named,
                "{refused}"
            );

            // The session moved past the write before its flush failed: the
            // answer names the version that holds the write's own text.
            let response = session_write_flush_response(false, 4, || view(epoch, None), "doc");
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            let unflushed = body(response).await;
            assert_eq!(unflushed["code"], "write_unflushed", "{unflushed}");
            assert_eq!(unflushed["authority_version"], 4, "{unflushed}");
            assert_eq!(
                unflushed
                    .get("authority_epoch")
                    .cloned()
                    .unwrap_or_default(),
                named,
                "{unflushed}"
            );

            let response = session_write_flush_response(true, 5, || view(epoch, None), "doc");
            assert_eq!(response.status(), StatusCode::OK);
            let written = body(response).await;
            assert_eq!(written["authority_version"], 5, "{written}");
            assert_eq!(
                written.get("authority_epoch").cloned().unwrap_or_default(),
                named,
                "{written}"
            );
        }
    }

    /// Only Markdown (.md) is the `document` wire kind; .txt is editable +
    /// searchable but rides `text` alongside source/config files. Contacts
    /// and directories take their own branches ahead of the classifier.
    #[test]
    fn project_kind_marks_only_markdown_as_document() {
        assert_eq!(project_kind("notes/a.md", false, false), Some("document"));
        assert_eq!(project_kind("notes/plain.txt", false, false), Some("text"));
        assert_eq!(project_kind("src/main.rs", false, false), Some("text"));
        assert_eq!(project_kind("logo.png", false, false), Some("media"));
        // Unknown extension is "pending" from the path alone; the
        // per-directory listing sniff (list_files_sync) resolves it to
        // text/binary. project_kind is path-only and never sniffs.
        assert_eq!(project_kind("archive.zip", false, false), Some("pending"));
        // Contact frontmatter wins over the .md document mapping.
        assert_eq!(
            project_kind("contacts/alex.md", false, true),
            Some("contact")
        );
        // Directories carry no wire kind.
        assert_eq!(project_kind("notes", true, false), None);
    }

    #[test]
    fn file_response_serializes_path_class_for_inspector_payload() {
        let response = FileResponse {
            path: "notes/a.md".to_string(),
            content: "hello".to_string(),
            mtime: Some(1),
            mtime_ns: Some("1000000000".to_string()),
            authority_version: None,
            authority_epoch: None,
            disk_conflicted: false,
            conflict_disk_mtime_ns: None,
            conflict_disk_side: None,
            path_class: Some(chan_workspace::PathClass {
                kind: chan_workspace::PathKind::RegularFile,
                permission: chan_workspace::PathPermission::ReadWrite,
                link_count: 2,
                target: None,
                target_escapes_workspace: false,
            }),
            writable: true,
            max_editable_bytes: chan_workspace::TEXT_WRITE_LIMIT,
        };

        let value = serde_json::to_value(response).unwrap();
        assert_eq!(value["path_class"]["kind"], "regular_file");
        assert_eq!(value["path_class"]["permission"], "read_write");
        assert_eq!(value["path_class"]["link_count"], 2);
        assert_eq!(
            value["max_editable_bytes"],
            chan_workspace::TEXT_WRITE_LIMIT
        );
    }

    #[test]
    fn tree_entry_serializes_path_class_for_file_browser_inspector() {
        let entry = TreeEntryView {
            path: "alias.md".to_string(),
            is_dir: false,
            mtime: None,
            size: 0,
            path_class: Some(chan_workspace::PathClass {
                kind: chan_workspace::PathKind::Symlink,
                permission: chan_workspace::PathPermission::ReadWrite,
                link_count: 1,
                target: Some(std::path::PathBuf::from("/etc/hosts")),
                target_escapes_workspace: true,
            }),
            kind: Some("binary"),
        };

        let value = serde_json::to_value(entry).unwrap();
        assert_eq!(value["path_class"]["kind"], "symlink");
        assert_eq!(value["path_class"]["target"], "/etc/hosts");
        assert_eq!(value["path_class"]["target_escapes_workspace"], true);
    }

    #[test]
    fn transfer_body_deserializes_the_fb_clipboard_wire_shape() {
        // The FB clipboard + multi-drag posts this shape; pin it so a
        // wire change is an explicit edit, not silent client breakage.
        let body: TransferBody = serde_json::from_value(serde_json::json!({
            "op": "copy",
            "sources": ["notes/a.md", "notes/sub"],
            "dest_dir": "archive"
        }))
        .unwrap();
        assert!(matches!(body.op, TransferOp::Copy));
        assert_eq!(body.sources, vec!["notes/a.md", "notes/sub"]);
        assert_eq!(body.dest_dir, "archive");

        let mv: TransferBody = serde_json::from_value(serde_json::json!({
            "op": "move",
            "sources": ["x.md"],
            "dest_dir": ""
        }))
        .unwrap();
        assert!(matches!(mv.op, TransferOp::Move));
    }

    #[test]
    fn basename_and_parent_dir_split_workspace_rooted_paths() {
        assert_eq!(basename("notes/sub/a.md"), "a.md");
        assert_eq!(basename("top.md"), "top.md");
        assert_eq!(parent_dir("notes/sub/a.md"), "notes/sub");
        assert_eq!(parent_dir("top.md"), "");
    }

    #[cfg(unix)]
    #[test]
    fn directory_listing_keeps_symlink_with_path_class() {
        use std::os::unix::fs::symlink;

        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        std::fs::write(root.path().join("note.md"), "hi").unwrap();
        symlink("note.md", root.path().join("alias.md")).unwrap();

        let entries = list_dir_entries(&workspace, "").unwrap();
        assert!(entries.iter().any(|entry| entry.path == "alias.md"));
        let class = path_class_for_wire(&workspace, "alias.md").expect("symlink path class");
        assert_eq!(class.kind, chan_workspace::PathKind::Symlink);
    }
}

#[cfg(test)]
mod doc_divert_tests {
    use std::convert::Infallible;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use crate::extract::{Json, Path as AxumPath, Query};
    use axum::body::{to_bytes, Body, Bytes};
    use axum::extract::State;
    use axum::http::{header, HeaderMap, Request, StatusCode};
    use chan_workspace::{WatchEvent, WatchKind};
    use serde_json::Value;
    use tempfile::TempDir;
    use tower::ServiceExt;

    use super::{
        api_read_file, api_write_file as api_write_file_raw, download_path_sync,
        stream_binary_download, DownloadPayload, ReadFileQuery, WriteBody, WriteFileQuery,
    };
    use crate::doc_sessions::changes::{replace_diff, UpdateJson};
    use crate::state::test_support::workspace_app_state;
    use crate::state::AppState;

    pub(super) fn divert_app() -> (TempDir, TempDir, Arc<AppState>) {
        divert_app_with_tenant(
            crate::state::test_support::make_test_bulk_transfer_tenant(),
            None,
        )
    }

    /// `divert_app` over a caller-supplied tenant, for tests that saturate
    /// admission and therefore must not use the shared test lane. The caller
    /// keeps the lane alive; dropping it shuts the workers down.
    ///
    /// `transfer_cap` configures the workspace's effective transfer ceiling, so
    /// a route-level boundary test can cross it without writing gigabytes.
    pub(super) fn divert_app_with_tenant(
        bulk: crate::bulk_transfer::BulkTransferTenant,
        transfer_cap: Option<u64>,
    ) -> (TempDir, TempDir, Arc<AppState>) {
        let cfg = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let config_path = cfg.path().join("config.toml");
        if let Some(cap) = transfer_cap {
            std::fs::write(
                &config_path,
                format!("workspaces = []\n[transfer]\nmax_bytes = {cap}\n"),
            )
            .unwrap();
        }
        let lib = chan_workspace::Library::open_at(config_path).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();

        let state = Arc::new(AppState {
            bulk_transfer: bulk,
            ..workspace_app_state(lib, root.path().to_path_buf(), workspace)
        });
        (cfg, root, state)
    }

    pub(super) async fn body_json(resp: axum::response::Response) -> Value {
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    pub(super) async fn raw_put(
        state: State<Arc<AppState>>,
        path: AxumPath<String>,
        content: String,
        expected_mtime: Option<i64>,
        expected_mtime_ns: Option<String>,
        authority_version: Option<u64>,
    ) -> axum::response::Response {
        raw_put_body(
            state,
            path,
            Body::from(content),
            expected_mtime,
            expected_mtime_ns,
            authority_version,
        )
        .await
    }

    /// A first attach of a path and classic writes of it on the disk path
    /// all finish on a blocking pool of one thread and of two, documents and
    /// drawings: no thread of the pool waits for the path's lock while the
    /// attach that holds it waits for a thread. The writes' bodies are still
    /// arriving when the attach starts, so each write that took a thread
    /// would wait for the path's lock once its body ended.
    #[test]
    fn a_first_attach_and_disk_writes_of_its_path_finish_on_a_small_blocking_pool() {
        const WRITES: usize = 2;
        let scene = r#"{"type":"excalidraw","version":2,"source":"t","elements":[],"appState":{},"files":{}}"#;
        for pool in [1, 2] {
            for (path, content) in [("a.md", "seed text"), ("b.excalidraw", scene)] {
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .max_blocking_threads(pool)
                    .enable_all()
                    .build()
                    .unwrap();
                let (_cfg, _root, state) = runtime.block_on(async { divert_app() });
                let outcome = runtime.block_on(async {
                    let workspace = state.try_workspace().unwrap();
                    workspace.write_text(path, content).unwrap();
                    let mut bodies = Vec::new();
                    let mut writes = Vec::new();
                    for _ in 0..WRITES {
                        let (tx, rx) =
                            tokio::sync::mpsc::unbounded_channel::<Result<Bytes, std::io::Error>>();
                        let stream = futures::stream::unfold(rx, |mut rx| async move {
                            rx.recv().await.map(|chunk| (chunk, rx))
                        });
                        for chunk in content.as_bytes().chunks(4) {
                            tx.send(Ok(Bytes::copy_from_slice(chunk))).unwrap();
                        }
                        bodies.push(tx);
                        let state = state.clone();
                        writes.push(tokio::spawn(async move {
                            raw_put_body(
                                State(state),
                                AxumPath(path.to_string()),
                                Body::from_stream(stream),
                                None,
                                None,
                                None,
                            )
                            .await
                            .status()
                        }));
                    }
                    // The writes' consumers take the pool's threads before
                    // the attach looks for one.
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    let attach = {
                        let state = state.clone();
                        let workspace = workspace.clone();
                        tokio::spawn(async move {
                            if path.ends_with(".excalidraw") {
                                state
                                    .scene_sessions
                                    .attach(&workspace, path, "w1")
                                    .await
                                    .map(drop)
                                    .map_err(|error| error.to_string())
                            } else {
                                state
                                    .doc_sessions
                                    .attach(&workspace, path, "w1", None)
                                    .await
                                    .map(drop)
                                    .map_err(|error| error.to_string())
                            }
                        })
                    };
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    drop(bodies);
                    let all = async {
                        let mut statuses = Vec::new();
                        for write in &mut writes {
                            statuses.push(write.await.unwrap());
                        }
                        (statuses, attach.await.unwrap())
                    };
                    tokio::time::timeout(std::time::Duration::from_secs(10), all).await
                });
                // A stalled pool is not waited for: its threads stay parked.
                runtime.shutdown_background();
                let (statuses, attached) = outcome.unwrap_or_else(|_| {
                    panic!(
                        "a first attach of {path} and {WRITES} disk writes of it did not finish \
                         on a blocking pool of {pool}"
                    )
                });
                assert!(
                    attached.is_ok(),
                    "the attach of {path} answered {attached:?}"
                );
                assert!(
                    statuses
                        .iter()
                        .all(|status| matches!(*status, StatusCode::OK | StatusCode::CONFLICT)),
                    "the writes of {path} answered {statuses:?}"
                );
            }
        }
    }

    /// Classic writes of a path whose first attach holds its lock wait for
    /// the lock without a thread of the blocking pool: on a pool of two,
    /// with the attach held between its disk read and its insert and two
    /// writes' bodies whole, other blocking work still runs, and the attach
    /// and the writes end once the attach lets the path go.
    #[test]
    fn writes_waiting_for_a_path_an_attach_holds_take_no_thread_of_the_pool() {
        const POOL: usize = 2;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(POOL)
            .enable_all()
            .build()
            .unwrap();
        let (_cfg, _root, state) = runtime.block_on(async { divert_app() });
        let (held, free, ended) = runtime.block_on(async {
            let workspace = state.try_workspace().unwrap();
            workspace.write_text("a.md", "seed").unwrap();
            let (entered_tx, entered) = tokio::sync::oneshot::channel();
            let (release, release_rx) = tokio::sync::oneshot::channel();
            state
                .doc_sessions
                .test_hold_next_build(crate::doc_sessions::RecordGate {
                    entered: entered_tx,
                    release: release_rx,
                });
            let attach = {
                let state = state.clone();
                let workspace = workspace.clone();
                tokio::spawn(async move {
                    state
                        .doc_sessions
                        .attach(&workspace, "a.md", "w1", None)
                        .await
                        .map(drop)
                        .map_err(|error| error.to_string())
                })
            };
            let held = tokio::time::timeout(std::time::Duration::from_secs(10), entered)
                .await
                .is_ok();
            let mut writes = Vec::new();
            for i in 0..POOL {
                let state = state.clone();
                writes.push(tokio::spawn(async move {
                    raw_put_body(
                        State(state),
                        AxumPath("a.md".to_string()),
                        Body::from(format!("text {i}")),
                        None,
                        None,
                        None,
                    )
                    .await
                    .status()
                }));
            }
            // The writes' bodies are whole: their commits wait for the path.
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            let free = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                tokio::task::spawn_blocking(|| ()),
            )
            .await
            .is_ok();
            let _ = release.send(());
            let ended = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                let attached = attach.await.unwrap();
                let mut statuses = Vec::new();
                for write in writes {
                    statuses.push(write.await.unwrap());
                }
                (attached, statuses)
            })
            .await;
            (held, free, ended)
        });
        // A stalled pool is not waited for: its threads stay parked.
        runtime.shutdown_background();
        assert!(held, "fixture: the attach was held past its disk read");
        assert!(
            free,
            "a thread of the blocking pool waited for the lock of a path an attach held"
        );
        let (attached, statuses) =
            ended.expect("the attach and the writes ended once the attach let the path go");
        assert!(attached.is_ok(), "the attach answered {attached:?}");
        assert!(
            statuses
                .iter()
                .all(|status| matches!(*status, StatusCode::OK | StatusCode::CONFLICT)),
            "the writes answered {statuses:?}"
        );
    }

    /// A classic write whose session closed while its body was arriving,
    /// and was replaced at its path since, is judged by the session that
    /// holds the path now: it named the closed session's object, so it is
    /// refused naming the new one, and neither the file nor a record takes
    /// its text.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_classic_write_whose_session_closed_meanwhile_is_judged_by_its_replacement() {
        let (_cfg, _root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("a.md", "base").unwrap();
        let (first, first_frames) = {
            let mut handle = state
                .doc_sessions
                .attach(&workspace, "a.md", "w1", None)
                .await
                .unwrap();
            let frames = handle.take_frames();
            (handle, frames)
        };
        let first_epoch = first.session().epoch().to_string();
        let token = first
            .session()
            .http_write_view()
            .disk_mtime_ns
            .expect("the file's token");
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Result<Bytes, std::io::Error>>();
        tx.send(Ok(Bytes::from_static(b"zombie"))).unwrap();
        let stream =
            futures::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|c| (c, rx)) });
        let put = {
            let app = crate::router(state.clone());
            let uri = format!(
                "/api/fs/a.md?authority_version=0&authority_epoch={first_epoch}\
                 &expected_mtime_ns={token}"
            );
            tokio::spawn(async move {
                app.oneshot(
                    Request::builder()
                        .method("PUT")
                        .uri(uri)
                        .body(Body::from_stream(stream))
                        .unwrap(),
                )
                .await
                .unwrap()
            })
        };
        // The route has found the first session and waits for the body.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        drop(first);
        drop(first_frames);
        state
            .doc_sessions
            .close_all("reset", Some(&workspace), &state.self_writes)
            .await;
        let mut second = state
            .doc_sessions
            .attach(&workspace, "a.md", "w2", None)
            .await
            .unwrap();
        let _second_frames = second.take_frames();
        let second_epoch = second.session().epoch().to_string();
        assert_ne!(first_epoch, second_epoch, "fixture: a new object");
        drop(tx);
        let response = tokio::time::timeout(std::time::Duration::from_secs(10), put)
            .await
            .expect("the write answered")
            .unwrap();
        let status = response.status();
        let body = body_json(response).await;
        let record = crate::doc_sessions::recovery::read(
            &workspace,
            crate::doc_sessions::recovery::RecoveryKind::Document,
            "a.md",
        );
        assert_eq!(
            (
                status,
                body["current_authority_epoch"].as_str().map(str::to_string),
                workspace.read_text("a.md").unwrap(),
                second.session().http_read_view().content,
                matches!(record, Ok(crate::doc_sessions::recovery::Stored::Missing)),
            ),
            (
                StatusCode::CONFLICT,
                Some(second_epoch),
                "base".to_string(),
                "base".to_string(),
                true,
            ),
            "(status, the object the refusal names, the file, the live text, no record) after a \
             write whose session closed while its body arrived; body {body}"
        );
    }

    #[tokio::test]
    async fn a_new_upload_names_its_window_and_a_replacement_does_not() {
        use crate::self_writes::SelfWriteOrigin;
        use axum::extract::FromRequest;

        async fn upload(state: Arc<AppState>, part: &str) -> axum::response::Response {
            let boundary = "window-upload";
            let destination = if part == "dir" {
                "notes"
            } else {
                "notes/note.bin"
            };
            let body = format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{part}\"\r\n\r\n{destination}\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"note.bin\"\r\n\r\nbytes\r\n--{boundary}--\r\n"
            );
            let request = Request::builder()
                .method("POST")
                .uri("/api/fs/upload?w=w-1")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(body))
                .unwrap();
            let multipart = crate::extract::Multipart::from_request(request, &())
                .await
                .unwrap();
            let query = serde_json::from_value(serde_json::json!({ "w": "w-1" })).unwrap();
            super::api_upload_file(State(state), Query(query), HeaderMap::new(), multipart).await
        }

        let (_cfg, root, state) = divert_app();
        std::fs::create_dir(root.path().join("notes")).unwrap();
        let created = upload(state.clone(), "dir").await;
        assert_eq!(created.status(), StatusCode::OK);
        assert_eq!(
            state.self_writes.origin("notes/note.bin"),
            SelfWriteOrigin::Window("w-1".into()),
            "new upload named no window"
        );
        let replaced = upload(state.clone(), "path").await;
        assert_eq!(replaced.status(), StatusCode::OK);
        assert_eq!(
            state.self_writes.origin("notes/note.bin"),
            SelfWriteOrigin::Windowless,
            "replacement upload named a window"
        );
    }

    #[tokio::test]
    async fn multipart_upload_rejects_non_utf8_editable_text_with_415() {
        let (_cfg, root, state) = divert_app();
        state
            .try_workspace()
            .unwrap()
            .write_text("note.md", "original")
            .unwrap();
        let boundary = "non-utf8-upload";
        let mut body = format!(
            "--{boundary}\r\n\
             Content-Disposition: form-data; name=\"path\"\r\n\r\n\
             note.md\r\n\
             --{boundary}\r\n\
             Content-Disposition: form-data; name=\"file\"; filename=\"note.md\"\r\n\
             Content-Type: application/octet-stream\r\n\r\n"
        )
        .into_bytes();
        body.extend_from_slice(&[0xff, 0xfe]);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

        let response = crate::router(state)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/fs/upload")
                    .header(
                        header::CONTENT_TYPE,
                        format!("multipart/form-data; boundary={boundary}"),
                    )
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert_eq!(
            body_json(response).await["error"],
            "io error: refusing to write non-UTF-8 bytes to editable text file: note.md"
        );
        assert_eq!(
            std::fs::read_to_string(root.path().join("note.md")).unwrap(),
            "original"
        );
    }

    #[tokio::test]
    async fn multipart_upload_streams_after_destination_metadata() {
        let (_cfg, root, state) = divert_app();
        state.try_workspace().unwrap().create_dir("docs").unwrap();
        let router = crate::router(state.clone());
        let boundary = "chan-upload-boundary";
        let body = format!(
            "--{boundary}\r\n\
             Content-Disposition: form-data; name=\"dir\"\r\n\r\n\
             docs\r\n\
             --{boundary}\r\n\
             Content-Disposition: form-data; name=\"file\"; filename=\"note.bin\"\r\n\
             Content-Type: application/octet-stream\r\n\r\n\
             streamed-bytes\r\n\
             --{boundary}--\r\n"
        );

        let response = router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/fs/upload")
                    .header(
                        header::CONTENT_TYPE,
                        format!("multipart/form-data; boundary={boundary}"),
                    )
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let response_body = body_json(response).await;
        assert_eq!(response_body["path"], "docs/note.bin");
        assert_eq!(
            std::fs::read(root.path().join("docs/note.bin")).unwrap(),
            b"streamed-bytes"
        );

        let file_first = format!(
            "--{boundary}\r\n\
             Content-Disposition: form-data; name=\"file\"; filename=\"wrong.bin\"\r\n\r\n\
             no-write\r\n\
             --{boundary}\r\n\
             Content-Disposition: form-data; name=\"dir\"\r\n\r\n\
             docs\r\n\
             --{boundary}--\r\n"
        );
        let response = crate::router(state)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/fs/upload")
                    .header(
                        header::CONTENT_TYPE,
                        format!("multipart/form-data; boundary={boundary}"),
                    )
                    .body(Body::from(file_first))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!root.path().join("wrong.bin").exists());
        assert!(!root.path().join("docs/wrong.bin").exists());
    }

    /// The destination parts precede the streaming `file` part. A body that
    /// leads with the file is refused before a byte is written, and the
    /// refusal names both parts this lane accepts.
    #[tokio::test]
    async fn workspace_upload_prologue_refuses_file_before_a_destination() {
        let (_cfg, root, state) = divert_app();
        let boundary = "workspace-prologue-file-first";
        let body = format!(
            "--{boundary}\r\n\
             Content-Disposition: form-data; name=\"file\"; filename=\"early.bin\"\r\n\r\n\
             no-write\r\n\
             --{boundary}\r\n\
             Content-Disposition: form-data; name=\"dir\"\r\n\r\n\
             \r\n\
             --{boundary}--\r\n"
        );

        let response = crate::router(state)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/fs/upload")
                    .header(
                        header::CONTENT_TYPE,
                        format!("multipart/form-data; boundary={boundary}"),
                    )
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            body_json(response).await["error"],
            "`dir` or `path` must precede the streaming `file` part"
        );
        assert!(!root.path().join("early.bin").exists());
    }

    /// `path` on its own is a destination on this lane: it names the file the
    /// upload replaces, so no `dir` part is needed.
    #[tokio::test]
    async fn workspace_upload_prologue_accepts_path_as_the_destination() {
        let (_cfg, root, state) = divert_app();
        state
            .try_workspace()
            .unwrap()
            .write_text("note.txt", "original")
            .unwrap();
        let boundary = "workspace-prologue-path";
        let body = format!(
            "--{boundary}\r\n\
             Content-Disposition: form-data; name=\"path\"\r\n\r\n\
             note.txt\r\n\
             --{boundary}\r\n\
             Content-Disposition: form-data; name=\"file\"; filename=\"ignored.bin\"\r\n\r\n\
             replaced\r\n\
             --{boundary}--\r\n"
        );

        let response = crate::router(state)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/fs/upload")
                    .header(
                        header::CONTENT_TYPE,
                        format!("multipart/form-data; boundary={boundary}"),
                    )
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let response_body = body_json(response).await;
        assert_eq!(response_body["path"], "note.txt");
        assert_eq!(response_body["size"], 8);
        assert_eq!(
            std::fs::read_to_string(root.path().join("note.txt")).unwrap(),
            "replaced"
        );
    }

    #[tokio::test]
    async fn workspace_router_serves_the_fs_namespace_only() {
        let (_cfg, _root, state) = divert_app();
        state
            .try_workspace()
            .unwrap()
            .write_text("alias.md", "namespace probe")
            .unwrap();
        let app = crate::router(state);

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/fs/alias.md")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(body_json(response).await["content"], "namespace probe");

        // The removed `/api/files` alias answers 404 like any unknown path.
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/files/alias.md")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn fs_file_routes_refuse_nul_marked_paths() {
        let (_cfg, root, state) = divert_app();
        let router = crate::router(state);
        for method in ["GET", "PUT"] {
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri("/api/fs/%00marked.md")
                        .body(Body::from("# marked\n"))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{method}");
            assert_eq!(
                body_json(response).await["error"],
                chan_workspace::ChanError::PathEscape.to_string()
            );
        }
        assert!(!root.path().join("marked.md").exists());
    }

    #[tokio::test]
    async fn tagged_delete_refuses_to_remove_the_same_named_user_file() {
        let (_cfg, _root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace
            .write_text("untitled/draft.md", "# user file\n")
            .unwrap();
        workspace.create_draft_dir("untitled").unwrap();
        let id = workspace.draft_id("untitled").unwrap();
        workspace
            .draft_files()
            .unwrap()
            .create_text_new("untitled/draft.md", &id, "# sidecar draft\n")
            .unwrap();
        let router = crate::router(state);

        for query in [
            format!("root=draft&draft_id={id}"),
            format!("draft_id={id}"),
            "root=draft".to_owned(),
        ] {
            let response = router
                .clone()
                .oneshot(
                    Request::delete(format!("/api/fs/untitled/draft.md?{query}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{query}");
            assert_eq!(
                workspace.read_text("untitled/draft.md").unwrap(),
                "# user file\n"
            );
            assert_eq!(
                workspace
                    .draft_files()
                    .unwrap()
                    .read_text_with_stat("untitled/draft.md", &id)
                    .unwrap()
                    .0,
                "# sidecar draft\n"
            );
        }
    }

    fn tagged_post_fixture() -> (TempDir, TempDir, Arc<AppState>, String) {
        let (cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace
            .write_text("untitled/draft.md", "# user file\n")
            .unwrap();
        workspace.create_draft_dir("untitled").unwrap();
        let id = workspace.draft_id("untitled").unwrap();
        workspace
            .draft_files()
            .unwrap()
            .create_text_new("untitled/draft.md", &id, "# sidecar draft\n")
            .unwrap();
        (cfg, root, state, id)
    }

    fn tagged_json_cases(body: Value, id: &str) -> Vec<(String, Value)> {
        let mut cases = vec![
            ("?root=draft".to_owned(), body.clone()),
            ("?root=filesystem".to_owned(), body.clone()),
            (format!("?draft_id={id}"), body.clone()),
        ];
        for (key, value) in [("root", "draft"), ("root", "filesystem"), ("draft_id", id)] {
            let mut tagged = body.clone();
            tagged[key] = serde_json::json!(value);
            cases.push((String::new(), tagged));
        }
        cases
    }

    async fn post_json(
        router: &axum::Router,
        uri: String,
        body: Value,
    ) -> axum::response::Response {
        router
            .clone()
            .oneshot(
                Request::post(uri)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn tagged_create_refuses_to_write_beside_the_same_named_user_file() {
        let (_cfg, _root, state, id) = tagged_post_fixture();
        let workspace = state.try_workspace().unwrap();
        let router = crate::router(state);
        let body =
            serde_json::json!({"path":"untitled/new.md","is_dir":false,"content":"wrong root"});
        for (suffix, tagged_body) in tagged_json_cases(body, &id) {
            let response = post_json(&router, format!("/api/fs{suffix}"), tagged_body).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{suffix}");
            assert_eq!(
                workspace.read_text("untitled/draft.md").unwrap(),
                "# user file\n"
            );
            assert!(workspace.stat("untitled/new.md").is_err());
            assert_eq!(
                workspace
                    .draft_files()
                    .unwrap()
                    .read_text_with_stat("untitled/draft.md", &id)
                    .unwrap()
                    .0,
                "# sidecar draft\n"
            );
        }
    }

    #[tokio::test]
    async fn tagged_move_refuses_to_rename_the_same_named_user_file() {
        let (_cfg, _root, state, id) = tagged_post_fixture();
        let workspace = state.try_workspace().unwrap();
        let router = crate::router(state);
        let body = serde_json::json!({"from":"untitled/draft.md","to":"untitled/moved.md"});
        for (suffix, tagged_body) in tagged_json_cases(body, &id) {
            let response = post_json(&router, format!("/api/move{suffix}"), tagged_body).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{suffix}");
            assert_eq!(
                workspace.read_text("untitled/draft.md").unwrap(),
                "# user file\n"
            );
            assert!(workspace.stat("untitled/moved.md").is_err());
            assert_eq!(
                workspace
                    .draft_files()
                    .unwrap()
                    .read_text_with_stat("untitled/draft.md", &id)
                    .unwrap()
                    .0,
                "# sidecar draft\n"
            );
        }
    }

    #[tokio::test]
    async fn tagged_transfer_refuses_to_move_the_same_named_user_file() {
        let (_cfg, _root, state, id) = tagged_post_fixture();
        let workspace = state.try_workspace().unwrap();
        workspace.create_dir("target").unwrap();
        let router = crate::router(state);
        let body =
            serde_json::json!({"op":"move","sources":["untitled/draft.md"],"dest_dir":"target"});
        for (suffix, tagged_body) in tagged_json_cases(body, &id) {
            let response =
                post_json(&router, format!("/api/fs/transfer{suffix}"), tagged_body).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{suffix}");
            assert_eq!(
                workspace.read_text("untitled/draft.md").unwrap(),
                "# user file\n"
            );
            assert!(workspace.stat("target/draft.md").is_err());
            assert_eq!(
                workspace
                    .draft_files()
                    .unwrap()
                    .read_text_with_stat("untitled/draft.md", &id)
                    .unwrap()
                    .0,
                "# sidecar draft\n"
            );
        }
    }

    #[tokio::test]
    async fn tagged_upload_refuses_to_replace_the_same_named_user_file() {
        let (_cfg, root, state, id) = tagged_post_fixture();
        let workspace = state.try_workspace().unwrap();
        let router = crate::router(state);
        let absolute_user_dir = root.path().join("untitled").to_string_lossy().into_owned();
        let cases = [
            (
                "?root=draft".to_owned(),
                None,
                "path",
                "untitled/draft.md".to_owned(),
            ),
            (
                format!("?draft_id={id}"),
                None,
                "path",
                "untitled/draft.md".to_owned(),
            ),
            (
                format!("?root=filesystem&draft_id={id}"),
                None,
                "dir",
                absolute_user_dir.clone(),
            ),
            (
                String::new(),
                Some(("root", "draft")),
                "path",
                "untitled/draft.md".to_owned(),
            ),
            (
                String::new(),
                Some(("root", "filesystem")),
                "path",
                "untitled/draft.md".to_owned(),
            ),
            (
                String::new(),
                Some(("draft_id", id.as_str())),
                "path",
                "untitled/draft.md".to_owned(),
            ),
            (
                "?root=filesystem".to_owned(),
                Some(("root", "draft")),
                "dir",
                absolute_user_dir.clone(),
            ),
            (
                "?root=filesystem".to_owned(),
                Some(("root", "filesystem")),
                "dir",
                absolute_user_dir.clone(),
            ),
            (
                "?root=filesystem".to_owned(),
                Some(("draft_id", id.as_str())),
                "dir",
                absolute_user_dir.clone(),
            ),
        ];
        for (suffix, tag, destination_name, destination) in cases {
            let boundary = "tagged-workspace-upload";
            let mut body = String::new();
            if let Some((key, value)) = tag {
                body.push_str(&format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{key}\"\r\n\r\n{value}\r\n"));
            }
            body.push_str(&format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{destination_name}\"\r\n\r\n{destination}\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"draft.md\"\r\n\r\nwrong root\r\n--{boundary}--\r\n"));
            let response = router
                .clone()
                .oneshot(
                    Request::post(format!("/api/fs/upload{suffix}"))
                        .header(
                            header::CONTENT_TYPE,
                            format!("multipart/form-data; boundary={boundary}"),
                        )
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::BAD_REQUEST,
                "{suffix} {tag:?}"
            );
            assert_eq!(
                workspace.read_text("untitled/draft.md").unwrap(),
                "# user file\n"
            );
            assert_eq!(
                workspace
                    .draft_files()
                    .unwrap()
                    .read_text_with_stat("untitled/draft.md", &id)
                    .unwrap()
                    .0,
                "# sidecar draft\n"
            );
        }
    }

    #[tokio::test]
    async fn tagged_draft_read_does_not_alias_the_same_named_user_file() {
        let (_cfg, _root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace
            .write_text("untitled/draft.md", "# user file\n")
            .unwrap();
        workspace.create_draft_dir("untitled").unwrap();
        let id = workspace.draft_id("untitled").unwrap();
        workspace
            .draft_files()
            .unwrap()
            .create_text_new("untitled/draft.md", &id, "# sidecar draft\n")
            .unwrap();
        let app = crate::router(state);

        let draft = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/api/fs/untitled/draft.md?root=draft&draft_id={id}"
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(draft.status(), StatusCode::OK);
        assert_eq!(body_json(draft).await["content"], "# sidecar draft\n");

        let user = app
            .oneshot(
                Request::builder()
                    .uri("/api/fs/untitled/draft.md")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(user.status(), StatusCode::OK);
        assert_eq!(body_json(user).await["content"], "# user file\n");
    }

    #[tokio::test]
    async fn tagged_draft_write_does_not_overwrite_the_same_named_user_file() {
        let (_cfg, _root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace
            .write_text("untitled/draft.md", "# user file\n")
            .unwrap();
        workspace.create_draft_dir("untitled").unwrap();
        let id = workspace.draft_id("untitled").unwrap();
        workspace
            .draft_files()
            .unwrap()
            .create_text_new("untitled/draft.md", &id, "# original draft\n")
            .unwrap();

        let response = crate::router(state)
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(format!(
                        "/api/fs/untitled/draft.md?root=draft&draft_id={id}"
                    ))
                    .body(Body::from("# updated draft\n"))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            workspace
                .draft_files()
                .unwrap()
                .read_text_with_stat("untitled/draft.md", &id)
                .unwrap()
                .0,
            "# updated draft\n"
        );
        assert_eq!(
            workspace.read_text("untitled/draft.md").unwrap(),
            "# user file\n"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn held_tagged_put_settles_before_discard_and_cannot_write_a_reused_name() {
        use futures::StreamExt;

        let (_cfg, _root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.create_draft_dir("untitled").unwrap();
        let id = workspace.draft_id("untitled").unwrap();
        workspace
            .draft_files()
            .unwrap()
            .create_text_new("untitled/draft.md", &id, "# seed\n")
            .unwrap();
        let router = crate::router(state);
        let (paused, reached) = tokio::sync::oneshot::channel();
        let (resume, released) = tokio::sync::oneshot::channel();
        let stream =
            futures::stream::once(async { Ok::<_, Infallible>(Bytes::from_static(b"# changed")) })
                .chain(futures::stream::once(async move {
                    paused.send(()).unwrap();
                    released.await.unwrap();
                    Ok::<_, Infallible>(Bytes::from_static(b"\n"))
                }));
        let put_router = router.clone();
        let put_uri = format!("/api/fs/untitled/draft.md?root=draft&draft_id={id}");
        let mut put = tokio::spawn(async move {
            put_router
                .oneshot(
                    Request::put(put_uri)
                        .body(Body::from_stream(stream))
                        .unwrap(),
                )
                .await
                .unwrap()
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), reached)
            .await
            .expect("PUT reached its body pause")
            .unwrap();

        let discard_router = router.clone();
        let source =
            serde_json::json!({"source":{"root":"draft","path":"untitled/draft.md","draft_id":id}});
        let mut discard = tokio::spawn(async move {
            discard_router
                .oneshot(
                    Request::post("/api/drafts/discard")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(source.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap()
        });
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(150), &mut discard)
                .await
                .is_err(),
            "discard crossed an active PUT pin"
        );
        resume.send(()).unwrap();
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(5), &mut put)
                .await
                .unwrap()
                .unwrap()
                .status(),
            StatusCode::OK
        );
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(5), discard)
                .await
                .unwrap()
                .unwrap()
                .status(),
            StatusCode::NO_CONTENT
        );
        assert!(!workspace.drafts_dir().join("untitled").exists());

        workspace.create_draft_dir("untitled").unwrap();
        let next_id = workspace.draft_id("untitled").unwrap();
        assert_ne!(next_id, id);
        workspace
            .draft_files()
            .unwrap()
            .create_text_new("untitled/draft.md", &next_id, "# next seed\n")
            .unwrap();
        let old_put = router
            .oneshot(
                Request::put(format!(
                    "/api/fs/untitled/draft.md?root=draft&draft_id={id}"
                ))
                .body(Body::from("# old tab\n"))
                .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(old_put.status(), StatusCode::CONFLICT);
        assert_eq!(body_json(old_put).await["code"], "draft_stale");
        assert_eq!(
            workspace
                .draft_files()
                .unwrap()
                .read_text_with_stat("untitled/draft.md", &next_id)
                .unwrap()
                .0,
            "# next seed\n"
        );
    }

    pub(super) async fn raw_put_body(
        state: State<Arc<AppState>>,
        path: AxumPath<String>,
        body: Body,
        expected_mtime: Option<i64>,
        expected_mtime_ns: Option<String>,
        authority_version: Option<u64>,
    ) -> axum::response::Response {
        api_write_file_raw(
            state,
            path,
            Query(WriteFileQuery {
                expected_mtime,
                expected_mtime_ns,
                authority_version,
                ..WriteFileQuery::default()
            }),
            body,
        )
        .await
    }

    pub(super) async fn api_write_file(
        state: State<Arc<AppState>>,
        path: AxumPath<String>,
        Json(body): Json<WriteBody>,
    ) -> axum::response::Response {
        let rel = path.0.clone();
        let authority_version = state
            .0
            .doc_sessions
            .get(&rel)
            .map(|session| session.http_write_view().authority_version)
            .or_else(|| {
                state
                    .0
                    .scene_sessions
                    .get(&rel)
                    .map(|session| session.http_write_view().authority_version)
            });
        raw_put(
            state,
            path,
            body.content,
            body.expected_mtime,
            body.expected_mtime_ns,
            authority_version,
        )
        .await
    }

    /// A legacy-oversize file's save must reach the workspace's own
    /// size check: axum's 2 MiB default body limit would otherwise
    /// reject every save of a >2 MiB document before the handler runs,
    /// defeating the max(prev_size, limit) legacy rule with an opaque
    /// HTTP-layer error. Mirrors window.rs's reply-body test.
    #[tokio::test]
    async fn put_files_accepts_legacy_oversize_bodies() {
        let (_cfg, root, state) = divert_app();
        let prev = "y".repeat(3 * 1024 * 1024);
        std::fs::write(root.path().join("legacy.md"), &prev).unwrap();
        let token_ns = state
            .try_workspace()
            .unwrap()
            .stat("legacy.md")
            .unwrap()
            .mtime_ns
            .unwrap();
        let router = crate::router(state);

        // 2.5 MiB body: under prev_size (allowed by the legacy rule),
        // over axum's 2 MiB default (rejected without the raised
        // DefaultBodyLimit on the route).
        let shrunk = "z".repeat(5 * 1024 * 1024 / 2);
        let uri = format!("/api/fs/legacy.md?expected_mtime_ns={}", token_ns);
        let resp = router
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(uri)
                    .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
                    .body(Body::from(shrunk.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "the raised DefaultBodyLimit on PUT /api/fs was removed"
        );
        assert_eq!(
            std::fs::read_to_string(root.path().join("legacy.md")).unwrap(),
            shrunk
        );
    }

    /// `?root=filesystem&download=1` re-roots a read at `/`, outside the
    /// workspace sandbox. A grant is shell-equivalent, so a grantee reads there
    /// as the owner and a local caller do.
    #[tokio::test]
    async fn a_grantee_can_download_through_the_filesystem_root() {
        use crate::route_authority::test_support::Caller;

        let (_cfg, _root, state) = divert_app();
        let router = crate::router(state);
        let outside = TempDir::new().unwrap();
        let secret = outside.path().join("secret.txt");
        std::fs::write(&secret, "outside\n").unwrap();
        // The route re-roots at `/`, matching how the control socket sends it.
        let uri = format!(
            "/api/fs/{}?root=filesystem&download=1",
            secret.to_string_lossy().trim_start_matches('/')
        );
        for caller in Caller::ALL {
            let request = caller
                .stamp(Request::builder().uri(&uri), None)
                .body(Body::empty())
                .unwrap();
            let response = router.clone().oneshot(request).await.unwrap();
            assert_eq!(
                response.status(),
                StatusCode::OK,
                "{caller:?} download refused"
            );
            let body = to_bytes(response.into_body(), 1024).await.unwrap();
            assert_eq!(
                body.as_ref(),
                b"outside\n",
                "{caller:?} read the wrong bytes"
            );
        }
    }

    #[tokio::test]
    async fn svg_read_is_an_attached_sandboxed_resource() {
        let (_cfg, root, state) = divert_app();
        std::fs::write(
            root.path().join("active.svg"),
            r#"<svg xmlns="http://www.w3.org/2000/svg"><script>alert(1)</script></svg>"#,
        )
        .unwrap();

        let resp = api_read_file(
            State(state),
            AxumPath("active.svg".to_string()),
            Query(ReadFileQuery::default()),
            HeaderMap::new(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(header::CONTENT_DISPOSITION).unwrap(),
            "attachment; filename=\"active.svg\""
        );
        assert_eq!(
            resp.headers().get("content-security-policy").unwrap(),
            "sandbox"
        );
        assert_eq!(
            resp.headers().get("x-content-type-options").unwrap(),
            "nosniff"
        );
    }

    #[tokio::test]
    async fn get_divert_serves_authority_text_and_session_token_in_all_modes() {
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("n.md", "disk v1\n").unwrap();

        let mut handle = state
            .doc_sessions
            .attach(&workspace, "n.md", "win-1", None)
            .await
            .unwrap();
        let _frames = handle.take_frames();
        // Live edit, not yet flushed: authority and disk now differ.
        handle
            .push(
                0,
                None,
                vec![UpdateJson {
                    client_id: "c-1".into(),
                    changes: replace_diff("disk v1\n", "live v2\n"),
                }],
            )
            .unwrap();
        let token = handle.session().token().expect("seeded token");
        let authority_version = handle.session().http_write_view().authority_version;

        // Plain JSON: authority text under the session token.
        let resp = api_read_file(
            State(state.clone()),
            AxumPath("n.md".to_string()),
            Query(ReadFileQuery {
                download: None,
                stream: None,
                root: None,

                draft_id: None,
            }),
            HeaderMap::new(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let v = body_json(resp).await;
        assert_eq!(v["content"], "live v2\n");
        assert_eq!(v["mtime_ns"], token.to_string());
        assert_eq!(v["authority_version"], authority_version);
        assert_eq!(v["disk_conflicted"], false);
        assert_eq!(v["writable"], true);

        // Stream: Meta + ONE Chunk + Done, same token, same text; the
        // shape is indistinguishable from the disk stream.
        let resp = api_read_file(
            State(state.clone()),
            AxumPath("n.md".to_string()),
            Query(ReadFileQuery {
                download: None,
                stream: Some("1".into()),
                root: None,

                draft_id: None,
            }),
            HeaderMap::new(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let lines: Vec<Value> = std::str::from_utf8(&bytes)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert_eq!(lines[0]["type"], "meta");
        assert_eq!(lines[0]["mtime_ns"], token.to_string());
        assert_eq!(lines[0]["authority_version"], authority_version);
        assert_eq!(lines[0]["disk_conflicted"], false);
        assert_eq!(lines[0]["size"].as_u64(), Some("live v2\n".len() as u64));
        assert_eq!(lines[1]["type"], "chunk");
        assert_eq!(lines[1]["content"], "live v2\n");
        assert_eq!(lines[2]["type"], "done");

        // Download: raw authority bytes with attachment headers.
        let resp = api_read_file(
            State(state.clone()),
            AxumPath("n.md".to_string()),
            Query(ReadFileQuery {
                download: Some("1".into()),
                stream: None,
                root: None,

                draft_id: None,
            }),
            HeaderMap::new(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(resp.headers().get(header::CONTENT_DISPOSITION).is_some());
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        assert_eq!(std::str::from_utf8(&bytes).unwrap(), "live v2\n");

        // Disk still holds v1: reads never touch it while attached.
        assert_eq!(
            std::fs::read_to_string(root.path().join("n.md")).unwrap(),
            "disk v1\n"
        );
    }

    /// The workspace file download keeps the sandbox CSP conditional on
    /// `is_active_content_path` and sets `x-content-type-options: nosniff`
    /// unconditionally on every file attachment. HTML and SVG are sandboxed and
    /// never sniffed; a raster image and an ordinary binary carry nosniff but
    /// no CSP; HTML bytes under a non-active extension are not sandboxed but
    /// are still never sniffed. No session is attached, so each body is the
    /// bytes on disk. The directory arm of the same route is pinned by
    /// `a_workspace_directory_download_is_an_attachment_with_nosniff`.
    #[tokio::test]
    async fn a_workspace_download_sandboxes_only_active_content() {
        let (_cfg, root, state) = divert_app();

        for (path, content_type, content, sandboxed) in [
            (
                "page.html",
                "text/html; charset=utf-8",
                &b"<script>top.chan = 1</script>"[..],
                true,
            ),
            (
                "figure.svg",
                "image/svg+xml",
                &b"<svg xmlns=\"http://www.w3.org/2000/svg\"><script>1</script></svg>"[..],
                true,
            ),
            (
                "page.txt",
                "text/plain; charset=utf-8",
                &b"<script>top.chan = 1</script>"[..],
                false,
            ),
            ("photo.png", "image/png", &b"\x89PNG\r\n\x1a\n"[..], false),
            (
                "bundle.zip",
                "application/octet-stream",
                &b"PK\x03\x04"[..],
                false,
            ),
        ] {
            std::fs::write(root.path().join(path), content).unwrap();

            let resp = api_read_file(
                State(state.clone()),
                AxumPath(path.to_string()),
                Query(ReadFileQuery {
                    download: Some("1".into()),
                    stream: None,
                    root: None,

                    draft_id: None,
                }),
                HeaderMap::new(),
            )
            .await;
            assert_eq!(resp.status(), StatusCode::OK, "{path}");
            let headers = resp.headers().clone();
            let value = |name: &str| {
                headers
                    .get(name)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned)
            };
            assert_eq!(
                value("content-type").as_deref(),
                Some(content_type),
                "{path}"
            );
            assert_eq!(
                value("content-disposition"),
                Some(format!("attachment; filename=\"{path}\"")),
                "{path}"
            );
            assert_eq!(
                value("content-security-policy").as_deref(),
                sandboxed.then_some("sandbox"),
                "{path}: {headers:?}"
            );
            assert_eq!(
                value("x-content-type-options").as_deref(),
                Some("nosniff"),
                "{path}: {headers:?}"
            );
            let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
            assert_eq!(bytes.as_ref(), content, "{path}");
        }
    }

    /// A workspace directory download is an attachment too: the archive arm
    /// declares a tar and sets `x-content-type-options: nosniff`. It carries no
    /// sandbox CSP, because it always declares `application/x-tar` whatever its
    /// root is named. The root here is named with an active-content extension,
    /// so the absent CSP is the archive arm's doing and not the predicate's.
    #[tokio::test]
    async fn a_workspace_directory_download_is_an_attachment_with_nosniff() {
        let (_cfg, root, state) = divert_app();
        let tree = root.path().join("tree.html");
        std::fs::create_dir(&tree).unwrap();
        std::fs::write(tree.join("a.txt"), b"a").unwrap();

        let resp = api_read_file(
            State(state),
            AxumPath("tree.html".to_string()),
            Query(ReadFileQuery {
                download: Some("1".into()),
                stream: None,
                root: None,

                draft_id: None,
            }),
            HeaderMap::new(),
        )
        .await;

        assert_eq!(resp.status(), StatusCode::OK);
        let headers = resp.headers().clone();
        let value = |name: &str| {
            headers
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned)
        };
        assert_eq!(
            value("content-type").as_deref(),
            Some("application/x-tar"),
            "{headers:?}"
        );
        assert_eq!(
            value("content-disposition").as_deref(),
            Some("attachment; filename=\"tree.html.tar\""),
            "{headers:?}"
        );
        assert_eq!(
            value("x-content-type-options").as_deref(),
            Some("nosniff"),
            "{headers:?}"
        );
        assert_eq!(value("content-security-policy"), None, "{headers:?}");

        let bytes = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            to_bytes(resp.into_body(), usize::MAX),
        )
        .await
        .unwrap()
        .unwrap();
        let mut archive = tar::Archive::new(bytes.as_ref());
        let names: Vec<String> = archive
            .entries()
            .unwrap()
            .map(|entry| {
                entry
                    .unwrap()
                    .path()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert!(
            names.iter().any(|name| name.ends_with("a.txt")),
            "the streamed tar carries the tree: {names:?}"
        );
    }

    /// A session download keeps the sandbox CSP conditional on
    /// `is_active_content_path` and sets `x-content-type-options: nosniff`
    /// unconditionally on every attachment. The disk download of the HTML file
    /// already carries the headers, so each body is asserted to be the
    /// session's unflushed text: that is what shows the session served the
    /// response.
    #[tokio::test]
    async fn session_download_sandboxes_only_active_content() {
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        let disk = "<p>disk</p>\n";
        let live = "<script>top.chan = 1</script>\n";

        for (path, content_type, sandboxed) in [
            ("page.html", "text/html; charset=utf-8", true),
            ("n.md", "text/plain; charset=utf-8", false),
            ("n.txt", "text/plain; charset=utf-8", false),
        ] {
            workspace.write_text(path, disk).unwrap();
            let mut handle = state
                .doc_sessions
                .attach(&workspace, path, "win-1", None)
                .await
                .unwrap();
            let _frames = handle.take_frames();
            handle
                .push(
                    0,
                    None,
                    vec![UpdateJson {
                        client_id: "c-1".into(),
                        changes: replace_diff(disk, live),
                    }],
                )
                .unwrap();

            let resp = api_read_file(
                State(state.clone()),
                AxumPath(path.to_string()),
                Query(ReadFileQuery {
                    download: Some("1".into()),
                    stream: None,
                    root: None,

                    draft_id: None,
                }),
                HeaderMap::new(),
            )
            .await;
            assert_eq!(resp.status(), StatusCode::OK, "{path}");
            let headers = resp.headers().clone();
            let value = |name: &str| {
                headers
                    .get(name)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned)
            };
            assert_eq!(
                value("content-type").as_deref(),
                Some(content_type),
                "{path}"
            );
            assert_eq!(
                value("content-disposition"),
                Some(format!("attachment; filename=\"{path}\"")),
                "{path}"
            );
            assert_eq!(
                value("content-security-policy").as_deref(),
                sandboxed.then_some("sandbox"),
                "{path}: {headers:?}"
            );
            assert_eq!(
                value("x-content-type-options").as_deref(),
                Some("nosniff"),
                "{path}: {headers:?}"
            );
            let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
            assert_eq!(std::str::from_utf8(&bytes).unwrap(), live, "{path}");
            assert_eq!(
                std::fs::read_to_string(root.path().join(path)).unwrap(),
                disk,
                "{path}: the edit must still be unflushed"
            );
        }
    }

    /// The shared binary plan helper sets `x-content-type-options: nosniff`
    /// unconditionally when the caller asks for an attachment, and keeps the
    /// sandbox CSP conditional on `is_active_content_path`. HTML bytes under a
    /// non-active extension are not sandboxed but are still never sniffed.
    ///
    /// `attachment = true` reaches `stream_binary_plan` only from the
    /// `#[cfg(test)]` helpers `stream_binary_download` and
    /// `stream_binary_download_with_completion`; `standalone_read_file` passes
    /// `false`, and `binary_stream_response` forwards its own `attachment`
    /// parameter, which its two callers, `api_read_file` and the
    /// `#[cfg(test)]` `media_stream_response`, both set to `false`. This
    /// therefore covers a path production does not take. The half of the
    /// condition production does take, an inline read of active content, is
    /// pinned by `svg_read_is_an_attached_sandboxed_resource`.
    #[tokio::test]
    async fn binary_attachment_plan_sends_nosniff_unconditionally() {
        use axum::body::to_bytes;

        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        let content = b"<script>top.chan = 1</script>";
        workspace.write_bytes("page.txt", content).unwrap();

        let plan = match download_path_sync(&workspace, "page.txt", None).unwrap() {
            DownloadPayload::File(plan) => plan,
            DownloadPayload::Archive => panic!("expected file download"),
        };
        let response = stream_binary_download("page.txt", plan);

        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/plain; charset=utf-8"
        );
        assert_eq!(
            response.headers().get(header::CONTENT_DISPOSITION).unwrap(),
            "attachment; filename=\"page.txt\""
        );
        assert!(
            response
                .headers()
                .get(header::CONTENT_SECURITY_POLICY)
                .is_none(),
            "non-active extension must not get sandbox CSP"
        );
        assert_eq!(
            response.headers().get("x-content-type-options").unwrap(),
            "nosniff"
        );
        let actual = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(actual.as_ref(), content.as_slice());
    }

    #[tokio::test]
    async fn put_divert_cas_matrix() {
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("n.md", "one\n").unwrap();
        let mut handle = state
            .doc_sessions
            .attach(&workspace, "n.md", "win-1", None)
            .await
            .unwrap();
        let mut frames = handle.take_frames();
        let session = handle.session().clone();
        let token0 = session.token().expect("seeded token");

        // Wrong ns token: 409 carrying the SESSION token, nothing
        // applied anywhere.
        let resp = api_write_file(
            State(state.clone()),
            AxumPath("n.md".into()),
            Json(WriteBody {
                content: "x\n".into(),
                expected_mtime: None,
                expected_mtime_ns: Some((token0 + 1).to_string()),
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let v = body_json(resp).await;
        assert_eq!(v["current_mtime_ns"], token0.to_string());
        assert_eq!(session.authority_view().0, "one\n");

        // Correct ns token: 200, $http update fanned live, disk
        // flushed, reply carries the post-flush session token.
        let resp = api_write_file(
            State(state.clone()),
            AxumPath("n.md".into()),
            Json(WriteBody {
                content: "two\n".into(),
                expected_mtime: None,
                expected_mtime_ns: Some(token0.to_string()),
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let v = body_json(resp).await;
        // Coherence, not delta: coarse filesystem clocks can hand
        // back-to-back writes identical mtimes, so the pin is that the
        // reply token IS the session token, whatever its value.
        let token1 = session.token().expect("post-flush token");
        assert_eq!(v["mtime_ns"], token1.to_string());
        assert_eq!(session.authority_view().0, "two\n");
        assert_eq!(
            std::fs::read_to_string(root.path().join("n.md")).unwrap(),
            "two\n"
        );
        let mut saw_http = false;
        while let Ok(raw) = frames.try_recv() {
            let f: Value = serde_json::from_str(&raw).unwrap();
            if f["type"] == "updates" && f["updates"][0]["clientID"] == "$http" {
                saw_http = true;
            }
        }
        assert!(saw_http, "attached clients must see the PUT as $http");

        // Legacy seconds token, matching: accepted.
        let resp = api_write_file(
            State(state.clone()),
            AxumPath("n.md".into()),
            Json(WriteBody {
                content: "three\n".into(),
                expected_mtime: Some(token1 / 1_000_000_000),
                expected_mtime_ns: None,
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let token2 = session.token().expect("post-flush token");

        // Legacy seconds token, stale: 409.
        let resp = api_write_file(
            State(state.clone()),
            AxumPath("n.md".into()),
            Json(WriteBody {
                content: "nope\n".into(),
                expected_mtime: Some(token2 / 1_000_000_000 - 10),
                expected_mtime_ns: None,
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        assert_eq!(session.authority_view().0, "three\n");

        // A changed write under a live authority also requires its open-time
        // disk token. Disk-only writes use no-token last-write-wins behavior.
        let resp = api_write_file(
            State(state.clone()),
            AxumPath("n.md".into()),
            Json(WriteBody {
                content: "four\n".into(),
                expected_mtime: None,
                expected_mtime_ns: None,
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::PRECONDITION_REQUIRED);
        assert_eq!(
            std::fs::read_to_string(root.path().join("n.md")).unwrap(),
            "three\n"
        );
    }

    #[tokio::test]
    async fn put_divert_changed_body_without_authority_version_is_precondition_required() {
        let (_cfg, _root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("n.md", "one\n").unwrap();
        let handle = state
            .doc_sessions
            .attach(&workspace, "n.md", "win-1", None)
            .await
            .unwrap();
        let token = handle.session().token().expect("seeded token");

        let resp = raw_put(
            State(state),
            AxumPath("n.md".into()),
            "two\n".into(),
            None,
            Some(token.to_string()),
            None,
        )
        .await;

        assert_eq!(resp.status(), StatusCode::PRECONDITION_REQUIRED);
        assert_eq!(handle.session().authority_view().0, "one\n");
    }

    #[tokio::test]
    async fn put_divert_stale_authority_or_missing_disk_token_is_rejected() {
        let (_cfg, _root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("n.md", "one\n").unwrap();
        let handle = state
            .doc_sessions
            .attach(&workspace, "n.md", "win-1", None)
            .await
            .unwrap();
        let token = handle.session().token().expect("seeded token");

        let stale = raw_put(
            State(state.clone()),
            AxumPath("n.md".into()),
            "two\n".into(),
            None,
            Some(token.to_string()),
            Some(1),
        )
        .await;
        assert_eq!(stale.status(), StatusCode::CONFLICT);
        let stale_body = body_json(stale).await;
        assert_eq!(stale_body["current_authority_version"], 0);

        let missing_disk_token = raw_put(
            State(state),
            AxumPath("n.md".into()),
            "two\n".into(),
            None,
            None,
            Some(0),
        )
        .await;
        assert_eq!(
            missing_disk_token.status(),
            StatusCode::PRECONDITION_REQUIRED
        );
        assert_eq!(handle.session().authority_view().0, "one\n");
    }

    #[tokio::test]
    async fn oversized_stream_stops_early_and_leaves_target_unchanged() {
        let (_cfg, _root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("n.md", "original\n").unwrap();
        let token = workspace.stat("n.md").unwrap().mtime_ns.unwrap();
        let chunks_seen = Arc::new(AtomicUsize::new(0));
        let stream = futures::stream::unfold(
            (0usize, Arc::clone(&chunks_seen)),
            |(index, chunks_seen)| async move {
                if index == 100 {
                    return None;
                }
                chunks_seen.fetch_add(1, Ordering::Relaxed);
                Some((
                    Ok::<Bytes, Infallible>(Bytes::from(vec![b'x'; 64 * 1024])),
                    (index + 1, chunks_seen),
                ))
            },
        );

        let resp = raw_put_body(
            State(state.clone()),
            AxumPath("n.md".into()),
            Body::from_stream(stream),
            None,
            Some(token.to_string()),
            None,
        )
        .await;

        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(workspace.read_text("n.md").unwrap(), "original\n");
        assert!(
            chunks_seen.load(Ordering::Relaxed) < 100,
            "the producer must stop when the bounded consumer rejects overflow"
        );
        assert!(!state.self_writes.should_suppress("n.md"));
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn workspace_symlinks_download_as_links() {
        const CAP: u64 = 4096;
        let (_lane, bulk) = crate::bulk_transfer::test_support::isolated_tenant();
        let (_cfg, root, state) = divert_app_with_tenant(bulk, Some(CAP));
        let workspace = state.try_workspace().unwrap();
        workspace.create_dir("docs").unwrap();
        workspace.write_bytes("docs/a.txt", b"a").unwrap();
        let outside = tempfile::tempdir().unwrap();
        let large = outside.path().join("large.bin");
        std::fs::write(&large, vec![b'x'; CAP as usize * 2]).unwrap();
        let targets = [
            ("large", large),
            ("dangling", outside.path().join("missing")),
            ("directory", outside.path().to_path_buf()),
        ];
        for (name, target) in &targets {
            std::os::unix::fs::symlink(target, root.path().join("docs").join(name)).unwrap();
        }
        for path in ["docs", "docs/large", "docs/dangling", "docs/directory"] {
            let response = super::stream_planned_workspace_download_tracked(
                &state.bulk_transfer,
                None,
                None,
                workspace.clone(),
                path.into(),
                None,
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            assert_eq!(
                response.headers()[header::CONTENT_TYPE],
                "application/x-tar"
            );
            let bytes = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                to_bytes(response.into_body(), CAP as usize),
            )
            .await
            .unwrap()
            .unwrap();
            let mut archive = tar::Archive::new(bytes.as_ref());
            let mut links = 0;
            let mut payload = 0;
            for entry in archive.entries().unwrap() {
                let entry = entry.unwrap();
                payload += entry.size();
                if entry.header().entry_type().is_symlink() {
                    let name = entry.path().unwrap();
                    let name = name.file_name().unwrap().to_str().unwrap();
                    let target = targets
                        .iter()
                        .find(|(expected, _)| *expected == name)
                        .unwrap();
                    assert_eq!(entry.link_name().unwrap().unwrap().as_ref(), target.1);
                    assert_eq!(entry.size(), 0);
                    links += 1;
                }
            }
            assert_eq!(links, if path == "docs" { 3 } else { 1 });
            assert_eq!(payload, u64::from(path == "docs"));
        }
    }

    #[tokio::test]
    async fn streamed_put_preserves_an_external_edit_during_the_body() {
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("n.md", "original\n").unwrap();
        let token = workspace.stat("n.md").unwrap().mtime_ns.unwrap();
        let (paused_tx, paused_rx) = tokio::sync::oneshot::channel();
        let (resume_tx, resume_rx) = tokio::sync::oneshot::channel();
        let stream =
            futures::stream::once(async { Ok::<_, Infallible>(Bytes::from_static(b"put")) })
                .chain(futures::stream::iter(
                    (0..9).map(|_| Ok::<_, Infallible>(Bytes::from_static(b" body"))),
                ))
                .chain(futures::stream::once(async move {
                    // Ten chunks exceed the consumer channel's capacity. Reaching
                    // this point proves the consumer passed its initial CAS check.
                    paused_tx.send(()).unwrap();
                    resume_rx.await.unwrap();
                    Ok::<_, Infallible>(Bytes::from_static(b" end"))
                }));
        use futures::StreamExt;
        let request_state = state.clone();
        let request = tokio::spawn(async move {
            raw_put_body(
                State(request_state),
                AxumPath("n.md".into()),
                Body::from_stream(stream),
                None,
                Some(token.to_string()),
                None,
            )
            .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), paused_rx)
            .await
            .expect("body reaches the pause")
            .unwrap();
        std::fs::write(root.path().join("n.md"), "external edit\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(root.path().join("n.md"))
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000))
            .unwrap();
        let external_token = workspace.stat("n.md").unwrap().mtime_ns.unwrap();
        assert_ne!(token, external_token);
        resume_tx.send(()).unwrap();
        let response = tokio::time::timeout(std::time::Duration::from_secs(5), request)
            .await
            .expect("PUT completes")
            .unwrap();
        let content = workspace.read_text("n.md").unwrap();
        eprintln!("PUT status={}, disk={content:?}", response.status());
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(content, "external edit\n");
        let body = body_json(response).await;
        assert_eq!(body["current_mtime_ns"], external_token.to_string());
        assert!(!state.self_writes.should_suppress("n.md"));
    }

    #[tokio::test]
    async fn streamed_put_accepts_a_legacy_file_larger_than_fifty_mib() {
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        // A text write, so the budget under test is the semantic one rather
        // than the transfer ceiling; fifty MiB is simply well past it.
        let replacement_size = 50 * 1024 * 1024 + 64 * 1024;
        let legacy = std::fs::File::create(root.path().join("legacy.md")).unwrap();
        legacy.set_len(replacement_size + 64 * 1024).unwrap();
        drop(legacy);
        let token = workspace.stat("legacy.md").unwrap().mtime_ns.unwrap();
        let stream = futures::stream::unfold(replacement_size, |remaining| async move {
            if remaining == 0 {
                return None;
            }
            let chunk_len = remaining.min(64 * 1024) as usize;
            Some((
                Ok::<Bytes, Infallible>(Bytes::from(vec![b'z'; chunk_len])),
                remaining - chunk_len as u64,
            ))
        });

        let resp = raw_put_body(
            State(state),
            AxumPath("legacy.md".into()),
            Body::from_stream(stream),
            None,
            Some(token.to_string()),
            None,
        )
        .await;

        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            std::fs::metadata(root.path().join("legacy.md"))
                .unwrap()
                .len(),
            replacement_size
        );
    }

    #[tokio::test]
    async fn put_divert_equal_body_forces_durable_flush() {
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("n.md", "one\n").unwrap();
        let mut handle = state
            .doc_sessions
            .attach(&workspace, "n.md", "win-1", None)
            .await
            .unwrap();
        let mut frames = handle.take_frames();
        let session = handle.session().clone();
        let token0 = session.token().expect("seeded token");

        // Stale token + byte-identical body: the funnel-fallback shape
        // (the client re-sends the text the authority already holds
        // while the freshest flush token is still in flight to it).
        // Durable confirmation: 200 carrying the session token, no
        // synthetic $http update.
        let resp = api_write_file(
            State(state.clone()),
            AxumPath("n.md".into()),
            Json(WriteBody {
                content: "one\n".into(),
                expected_mtime: None,
                expected_mtime_ns: Some((token0 + 1).to_string()),
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let v = body_json(resp).await;
        let durable_token = session.token().expect("forced-flush token");
        assert_eq!(v["mtime_ns"], durable_token.to_string());
        while let Ok(raw) = frames.try_recv() {
            let f: Value = serde_json::from_str(&raw).unwrap();
            assert_ne!(
                f["updates"][0]["clientID"], "$http",
                "an equal-body adopt must not fan a replace"
            );
        }

        // Live unflushed edit: authority text moves ahead of disk while
        // the token stays put. An equal-to-authority body must force or
        // confirm a durable flush before returning 200.
        handle
            .push(
                0,
                None,
                vec![UpdateJson {
                    client_id: "c-1".into(),
                    changes: replace_diff("one\n", "live v2\n"),
                }],
            )
            .unwrap();
        let resp = api_write_file(
            State(state.clone()),
            AxumPath("n.md".into()),
            Json(WriteBody {
                content: "live v2\n".into(),
                expected_mtime: None,
                expected_mtime_ns: Some((token0 + 1).to_string()),
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let v = body_json(resp).await;
        let forced_token = session.token().expect("forced-flush token");
        assert_eq!(v["mtime_ns"], forced_token.to_string());
        assert_eq!(
            std::fs::read_to_string(root.path().join("n.md")).unwrap(),
            "live v2\n"
        );

        // Stale token + DIFFERENT body: a real potential lost update,
        // still 409 with the session token, nothing applied.
        let resp = api_write_file(
            State(state.clone()),
            AxumPath("n.md".into()),
            Json(WriteBody {
                content: "three\n".into(),
                expected_mtime: None,
                expected_mtime_ns: Some((token0 + 1).to_string()),
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let v = body_json(resp).await;
        assert_eq!(v["current_mtime_ns"], forced_token.to_string());
        assert_eq!(session.authority_view().0, "live v2\n");
    }

    #[tokio::test]
    async fn put_divert_refuses_conflicted_doc_without_dropping_body() {
        let (_cfg, _root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("n.md", "base\n").unwrap();
        let mut handle = state
            .doc_sessions
            .attach(&workspace, "n.md", "win-1", None)
            .await
            .unwrap();
        let mut frames = handle.take_frames();
        let session = handle.session().clone();
        session.apply_replace("c-1", "local\n").unwrap();
        while frames.try_recv().is_ok() {}

        workspace.write_text("n.md", "disk\n").unwrap();
        let stat = workspace.stat("n.md").unwrap();
        session.test_force_conflict("disk\n".into(), &stat);
        // Drain the conflict announcement; the assertions below are
        // about the PUT staying silent.
        while frames.try_recv().is_ok() {}
        let conflict_token = stat.mtime_ns.expect("conflicting disk token");
        let authority_version = session.http_read_view().authority_version;

        let get = api_read_file(
            State(state.clone()),
            AxumPath("n.md".into()),
            Query(ReadFileQuery::default()),
            HeaderMap::new(),
        )
        .await;
        let get_body = body_json(get).await;
        assert_eq!(get_body["authority_version"], authority_version);
        assert_eq!(get_body["disk_conflicted"], true);

        let stream = api_read_file(
            State(state.clone()),
            AxumPath("n.md".into()),
            Query(ReadFileQuery {
                download: None,
                stream: Some("1".into()),
                root: None,

                draft_id: None,
            }),
            HeaderMap::new(),
        )
        .await;
        let stream_bytes = to_bytes(stream.into_body(), usize::MAX).await.unwrap();
        let first: Value = serde_json::from_str(
            std::str::from_utf8(&stream_bytes)
                .unwrap()
                .lines()
                .next()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(first["type"], "meta");
        assert_eq!(first["authority_version"], authority_version);
        assert_eq!(first["disk_conflicted"], true);

        let resp = api_write_file(
            State(state.clone()),
            AxumPath("n.md".into()),
            Json(WriteBody {
                content: "local\n".into(),
                expected_mtime: None,
                expected_mtime_ns: None,
            }),
        )
        .await;

        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let body = body_json(resp).await;
        assert_eq!(body["current_mtime_ns"], conflict_token.to_string());
        assert_eq!(session.authority_view().0, "local\n");
        assert_eq!(workspace.read_text("n.md").unwrap(), "disk\n");
        assert!(frames.try_recv().is_err(), "conflicted PUT must not fan");
    }

    #[tokio::test]
    async fn conflict_resolution_route_reloads_disk_and_overwrites_from_doc_authority() {
        let (_cfg, _root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("resolve.md", "baseline\n").unwrap();
        let handle = state
            .doc_sessions
            .attach(&workspace, "resolve.md", "win-1", None)
            .await
            .unwrap();
        let session = handle.session().clone();

        session.apply_replace("local", "local\n").unwrap();
        workspace.write_text("resolve.md", "disk\n").unwrap();
        let stat = workspace.stat("resolve.md").unwrap();
        session.test_force_conflict("disk\n".into(), &stat);

        let response = crate::router(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/session-conflicts/resolve")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"path":"resolve.md","action":"reload"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        assert_eq!(body["content"], "disk\n");
        assert_eq!(body["disk_conflicted"], false);
        assert_eq!(session.authority_view().0, "disk\n");

        session.apply_replace("local", "authority\n").unwrap();
        workspace.write_text("resolve.md", "disk again\n").unwrap();
        let stat = workspace.stat("resolve.md").unwrap();
        session.test_force_conflict("disk again\n".into(), &stat);

        let response = crate::router(state)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/session-conflicts/resolve")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"path":"resolve.md","action":"overwrite"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        assert_eq!(body["content"], "authority\n");
        assert_eq!(body["disk_conflicted"], false);
        assert_eq!(workspace.read_text("resolve.md").unwrap(), "authority\n");
    }

    /// A draft's path can spell a user file's, and this route takes a bare
    /// path. A body that names another file root is refused before the
    /// route looks for a session, so it neither reloads nor overwrites the
    /// session of the user file with that spelling.
    #[tokio::test]
    async fn conflict_resolution_route_refuses_a_body_that_names_another_root() {
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        std::fs::create_dir_all(root.path().join("untitled")).unwrap();
        workspace
            .write_text("untitled/draft.md", "baseline\n")
            .unwrap();
        let handle = state
            .doc_sessions
            .attach(&workspace, "untitled/draft.md", "win-1", None)
            .await
            .unwrap();
        let session = handle.session().clone();
        session.apply_replace("local", "local\n").unwrap();
        workspace.write_text("untitled/draft.md", "disk\n").unwrap();
        let stat = workspace.stat("untitled/draft.md").unwrap();
        session.test_force_conflict("disk\n".into(), &stat);

        for (tag, action) in [
            (r#""root":"draft","draft_id":"d1""#, "reload"),
            (r#""root":"draft","draft_id":"d1""#, "overwrite"),
            (r#""root":"draft""#, "reload"),
            (r#""draft_id":"d1""#, "overwrite"),
            (r#""root":"filesystem""#, "reload"),
        ] {
            let body = format!(r#"{{"path":"untitled/draft.md","action":"{action}",{tag}}}"#);
            let response = crate::router(state.clone())
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/session-conflicts/resolve")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(body.clone()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(
                session.authority_view().0,
                "local\n",
                "{body}: the session of the user file was reloaded"
            );
            assert_eq!(
                workspace.read_text("untitled/draft.md").unwrap(),
                "disk\n",
                "{body}: the user file was overwritten"
            );
        }
    }

    /// Naming the workspace root is the untagged body said aloud.
    #[tokio::test]
    async fn conflict_resolution_route_takes_the_workspace_root_by_name() {
        let (_cfg, _root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("resolve.md", "baseline\n").unwrap();
        let handle = state
            .doc_sessions
            .attach(&workspace, "resolve.md", "win-1", None)
            .await
            .unwrap();
        let session = handle.session().clone();
        session.apply_replace("local", "local\n").unwrap();
        workspace.write_text("resolve.md", "disk\n").unwrap();
        let stat = workspace.stat("resolve.md").unwrap();
        session.test_force_conflict("disk\n".into(), &stat);

        let response = crate::router(state)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/session-conflicts/resolve")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"path":"resolve.md","action":"reload","root":"workspace"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        assert_eq!(body["content"], "disk\n");
        assert_eq!(session.authority_view().0, "disk\n");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn put_divert_answers_503_when_the_forced_flush_fails() {
        use std::os::unix::fs::PermissionsExt;

        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("n.md", "one\n").unwrap();
        let mut handle = state
            .doc_sessions
            .attach(&workspace, "n.md", "win-1", None)
            .await
            .unwrap();
        let _frames = handle.take_frames();
        let session = handle.session().clone();
        let token0 = session.token().expect("seeded token");

        // The workspace preflight refuses a read-only destination directory,
        // including when the test runs as root.
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
        let resp = api_write_file(
            State(state.clone()),
            AxumPath("n.md".into()),
            Json(WriteBody {
                content: "two\n".into(),
                expected_mtime: None,
                expected_mtime_ns: Some(token0.to_string()),
            }),
        )
        .await;
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o755)).unwrap();

        // Honest 503: the content is authoritative in the session, the
        // disk is untouched, and a retry (writable again) succeeds and
        // lands it.
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            body_json(resp).await["error"],
            "doc session accepted the write but the disk flush failed; retry"
        );
        assert_eq!(session.authority_view().0, "two\n");
        assert_eq!(
            std::fs::read_to_string(root.path().join("n.md")).unwrap(),
            "one\n"
        );
        let resp = api_write_file(
            State(state.clone()),
            AxumPath("n.md".into()),
            Json(WriteBody {
                content: "two\n".into(),
                expected_mtime: None,
                expected_mtime_ns: None,
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            std::fs::read_to_string(root.path().join("n.md")).unwrap(),
            "two\n"
        );
    }

    #[tokio::test]
    async fn put_on_removed_session_takes_the_classic_recreate_path() {
        // Root's flagged edge: an equal-content PUT on a session in the
        // removed state no-ops in apply_replace and flushes "true", so
        // the divert would 200 with the file still absent. The gate
        // sends removed-state PUTs down the classic path, which
        // recreates.
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("n.md", "one\n").unwrap();
        let mut handle = state
            .doc_sessions
            .attach(&workspace, "n.md", "win-1", None)
            .await
            .unwrap();
        let _frames = handle.take_frames();
        let session = handle.session().clone();

        std::fs::remove_file(root.path().join("n.md")).unwrap();
        state
            .doc_sessions
            .reconcile_event(
                &workspace,
                WatchEvent::file(
                    WatchKind::Removed,
                    "n.md",
                    chan_workspace::WorkspaceGeneration::default(),
                ),
            )
            .await;
        // Absence corroborates across two observations.
        session.test_backdate_pending_removal();
        state.doc_sessions.reconcile_pending(&workspace).await;
        assert_eq!(session.token(), None, "removed state");

        // Equal content, no CAS token: must recreate on disk, not 200
        // into the void.
        let resp = api_write_file(
            State(state.clone()),
            AxumPath("n.md".into()),
            Json(WriteBody {
                content: "one\n".into(),
                expected_mtime: None,
                expected_mtime_ns: None,
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            std::fs::read_to_string(root.path().join("n.md")).unwrap(),
            "one\n"
        );
    }

    // ---- the session object's id over HTTP --------------------------------

    /// An id no session object has.
    const ANOTHER_EPOCH: &str = "00000000000000000000000000000000";

    /// One request through the tenant's router: its status and its JSON
    /// body, which for an NDJSON stream is the first line.
    pub(super) async fn http(
        state: &Arc<AppState>,
        method: &str,
        uri: &str,
        body: &str,
    ) -> (StatusCode, Value) {
        let content_type = if method == "POST" {
            "application/json"
        } else {
            "text/plain; charset=utf-8"
        };
        let response = crate::router(state.clone())
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header(header::CONTENT_TYPE, content_type)
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let first = std::str::from_utf8(&bytes)
            .unwrap()
            .lines()
            .next()
            .unwrap_or("null");
        (status, serde_json::from_str(first).unwrap_or(Value::Null))
    }

    /// A document session over `n.md` holding `text`, with its snapshot
    /// frame.
    async fn attached_note(
        state: &Arc<AppState>,
        text: &str,
    ) -> (crate::doc_sessions::DocAttachHandle, Value) {
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("n.md", text).unwrap();
        let mut handle = state
            .doc_sessions
            .attach(&workspace, "n.md", "win-1", None)
            .await
            .unwrap();
        let mut frames = handle.take_frames();
        let snapshot: Value = serde_json::from_str(&frames.try_recv().unwrap()).unwrap();
        (handle, snapshot)
    }

    /// The id a session's snapshot frame names its object by.
    fn epoch_of(snapshot: &Value) -> String {
        snapshot["epoch"]
            .as_str()
            .unwrap_or_else(|| panic!("the snapshot names no session object: {snapshot}"))
            .to_string()
    }

    fn write_uri(token: i64, version: Option<u64>, epoch: Option<&str>) -> String {
        let mut uri = format!("/api/fs/n.md?expected_mtime_ns={token}");
        if let Some(version) = version {
            uri.push_str(&format!("&authority_version={version}"));
        }
        if let Some(epoch) = epoch {
            uri.push_str(&format!("&authority_epoch={epoch}"));
        }
        uri
    }

    #[tokio::test]
    async fn epoch_rides_every_http_answer_that_carries_the_authority_version() {
        let (_cfg, _root, state) = divert_app();
        let (handle, snapshot) = attached_note(&state, "one\n").await;
        let epoch = epoch_of(&snapshot);
        let session = handle.session().clone();
        let token = session.token().expect("seeded token");

        // Both reads.
        let (status, read) = http(&state, "GET", "/api/fs/n.md", "").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(read["authority_version"], 0, "{read}");
        assert_eq!(read["authority_epoch"], epoch.as_str(), "{read}");
        let (status, meta) = http(&state, "GET", "/api/fs/n.md?stream=1", "").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(meta["type"], "meta", "{meta}");
        assert_eq!(meta["authority_version"], 0, "{meta}");
        assert_eq!(meta["authority_epoch"], epoch.as_str(), "{meta}");

        // A refused write: the version is missing, then stale.
        let (status, required) = http(&state, "PUT", &write_uri(token, None, None), "two\n").await;
        assert_eq!(status, StatusCode::PRECONDITION_REQUIRED);
        assert_eq!(required["current_authority_version"], 0, "{required}");
        assert_eq!(
            required["current_authority_epoch"],
            epoch.as_str(),
            "{required}"
        );
        let (status, stale) = http(&state, "PUT", &write_uri(token, Some(4), None), "two\n").await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(stale["current_authority_version"], 0, "{stale}");
        assert_eq!(stale["current_authority_epoch"], epoch.as_str(), "{stale}");

        // An accepted write.
        let (status, written) =
            http(&state, "PUT", &write_uri(token, Some(0), None), "two\n").await;
        assert_eq!(status, StatusCode::OK, "{written}");
        assert_eq!(written["authority_version"], 1, "{written}");
        assert_eq!(written["authority_epoch"], epoch.as_str(), "{written}");

        // A session in disk conflict: the refusal, then the resolution.
        let workspace = state.try_workspace().unwrap();
        session.apply_replace("c-1", "local\n").unwrap();
        workspace.write_text("n.md", "disk\n").unwrap();
        let stat = workspace.stat("n.md").unwrap();
        session.test_force_conflict("disk\n".into(), &stat);
        let (status, conflicted) =
            http(&state, "PUT", &write_uri(token, Some(2), None), "mine\n").await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(conflicted["disk_conflicted"], true, "{conflicted}");
        assert_eq!(
            conflicted["current_authority_epoch"],
            epoch.as_str(),
            "{conflicted}"
        );
        let (status, resolved) = http(
            &state,
            "POST",
            "/api/session-conflicts/resolve",
            r#"{"path":"n.md","action":"reload"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{resolved}");
        assert_eq!(resolved["content"], "disk\n", "{resolved}");
        assert_eq!(resolved["authority_epoch"], epoch.as_str(), "{resolved}");
    }

    #[tokio::test]
    async fn epoch_is_absent_from_answers_where_no_session_holds_the_path() {
        let (_cfg, _root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("n.md", "one\n").unwrap();
        let token = workspace.stat("n.md").unwrap().mtime_ns.unwrap();

        let (status, read) = http(&state, "GET", "/api/fs/n.md", "").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(read["authority_version"], Value::Null, "{read}");
        assert!(read.get("authority_epoch").is_none(), "{read}");
        let (_, meta) = http(&state, "GET", "/api/fs/n.md?stream=1", "").await;
        assert_eq!(meta["type"], "meta", "{meta}");
        assert!(meta.get("authority_epoch").is_none(), "{meta}");

        let (status, refused) =
            http(&state, "PUT", &write_uri(token + 1, None, None), "two\n").await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(
            refused.get("current_authority_epoch").is_none(),
            "{refused}"
        );
        let (status, written) = http(&state, "PUT", &write_uri(token, None, None), "two\n").await;
        assert_eq!(status, StatusCode::OK, "{written}");
        assert!(written.get("authority_epoch").is_none(), "{written}");
    }

    #[tokio::test]
    async fn epoch_named_on_a_write_decides_before_the_version_and_the_token() {
        let (_cfg, root, state) = divert_app();
        let (handle, snapshot) = attached_note(&state, "one\n").await;
        let session = handle.session().clone();
        let token = session.token().expect("seeded token");

        // Another object's id, with this object's current version and token:
        // refused as the write conflict, and nothing is applied.
        let (status, refused) = http(
            &state,
            "PUT",
            &write_uri(token, Some(0), Some(ANOTHER_EPOCH)),
            "two\n",
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{refused}");
        let epoch = epoch_of(&snapshot);
        assert_eq!(refused["code"], "write_conflict", "{refused}");
        assert_eq!(refused["current_authority_version"], 0, "{refused}");
        assert_eq!(
            refused["current_authority_epoch"],
            epoch.as_str(),
            "{refused}"
        );
        assert_eq!(refused["current_mtime_ns"], token.to_string(), "{refused}");
        assert_eq!(session.authority_view().0, "one\n");
        assert_eq!(
            std::fs::read_to_string(root.path().join("n.md")).unwrap(),
            "one\n"
        );

        // The refusal holds with no version named and with no token named:
        // the id answers before either is asked for.
        let (status, _) = http(
            &state,
            "PUT",
            &format!("/api/fs/n.md?authority_epoch={ANOTHER_EPOCH}"),
            "two\n",
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);

        // Equal text passes whatever the id: equal bytes lose no update.
        let (status, equal) = http(
            &state,
            "PUT",
            &write_uri(token, Some(0), Some(ANOTHER_EPOCH)),
            "one\n",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{equal}");

        // This object's id passes as a write that names none does.
        let (status, written) = http(
            &state,
            "PUT",
            &write_uri(token, Some(0), Some(&epoch)),
            "two\n",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{written}");
        assert_eq!(written["authority_version"], 1, "{written}");
        assert_eq!(session.authority_view().0, "two\n");
    }

    #[tokio::test]
    async fn epoch_named_on_a_write_is_not_compared_where_no_object_takes_the_write() {
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("n.md", "one\n").unwrap();
        let token = workspace.stat("n.md").unwrap().mtime_ns.unwrap();

        // No session: the disk token decides, for and against.
        let (status, _) = http(
            &state,
            "PUT",
            &write_uri(token + 1, Some(3), Some(ANOTHER_EPOCH)),
            "two\n",
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        let (status, written) = http(
            &state,
            "PUT",
            &write_uri(token, Some(3), Some(ANOTHER_EPOCH)),
            "two\n",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{written}");
        assert_eq!(
            std::fs::read_to_string(root.path().join("n.md")).unwrap(),
            "two\n"
        );

        // A session in the removed state does not take the write either:
        // the write recreates the file on the disk path.
        let mut handle = state
            .doc_sessions
            .attach(&workspace, "n.md", "win-1", None)
            .await
            .unwrap();
        let _frames = handle.take_frames();
        let session = handle.session().clone();
        std::fs::remove_file(root.path().join("n.md")).unwrap();
        state
            .doc_sessions
            .reconcile_event(
                &workspace,
                WatchEvent::file(
                    WatchKind::Removed,
                    "n.md",
                    chan_workspace::WorkspaceGeneration::default(),
                ),
            )
            .await;
        session.test_backdate_pending_removal();
        state.doc_sessions.reconcile_pending(&workspace).await;
        assert_eq!(session.token(), None, "removed state");
        let (status, recreated) = http(
            &state,
            "PUT",
            &format!("/api/fs/n.md?authority_epoch={ANOTHER_EPOCH}"),
            "three\n",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{recreated}");
        assert_eq!(
            std::fs::read_to_string(root.path().join("n.md")).unwrap(),
            "three\n"
        );
    }

    /// A write that names no id is judged as the previous release judges
    /// it: the version and the token under a live session, the equal-text
    /// pass, and the answers' codes.
    #[tokio::test]
    async fn epoch_not_named_on_a_write_is_judged_as_the_previous_release_judges_it() {
        let (_cfg, _root, state) = divert_app();
        let (handle, _snapshot) = attached_note(&state, "one\n").await;
        let session = handle.session().clone();
        let token = session.token().expect("seeded token");

        let (status, _) = http(&state, "PUT", &write_uri(token, None, None), "two\n").await;
        assert_eq!(status, StatusCode::PRECONDITION_REQUIRED, "no version");
        let (status, _) = http(&state, "PUT", "/api/fs/n.md?authority_version=0", "two\n").await;
        assert_eq!(status, StatusCode::PRECONDITION_REQUIRED, "no token");
        let (status, _) = http(&state, "PUT", &write_uri(token, Some(1), None), "two\n").await;
        assert_eq!(status, StatusCode::CONFLICT, "stale version");
        let (status, _) = http(&state, "PUT", &write_uri(token + 1, Some(0), None), "two\n").await;
        assert_eq!(status, StatusCode::CONFLICT, "stale token");
        let (status, _) = http(&state, "PUT", "/api/fs/n.md", "one\n").await;
        assert_eq!(status, StatusCode::OK, "equal text");
        assert_eq!(session.authority_view().0, "one\n");
        let (status, written) =
            http(&state, "PUT", &write_uri(token, Some(0), None), "two\n").await;
        assert_eq!(status, StatusCode::OK, "{written}");
        assert_eq!(written["authority_version"], 1, "{written}");
        assert_eq!(written["disk_conflicted"], false, "{written}");
        assert_eq!(session.authority_view().0, "two\n");
    }
}

#[cfg(test)]
mod scene_divert_tests {
    use crate::extract::{Json, Path as AxumPath, Query};
    use axum::body::Body;
    use axum::extract::State;
    use axum::http::{header, HeaderMap, Request, StatusCode};
    use chan_workspace::{WatchEvent, WatchKind};
    use serde_json::{json, Value};
    use tower::ServiceExt;

    use super::doc_divert_tests::{api_write_file, body_json, divert_app, http, raw_put};
    use super::{api_read_file, ReadFileQuery, WriteBody};

    fn scene_body(elements: Value) -> String {
        json!({
            "type": "excalidraw",
            "version": 2,
            "source": "t",
            "elements": elements,
            "appState": {},
            "files": {},
        })
        .to_string()
    }

    fn elem(id: &str, version: u64, nonce: u64, index: &str) -> Value {
        json!({
            "id": id,
            "type": "rectangle",
            "version": version,
            "versionNonce": nonce,
            "index": index,
            "isDeleted": false,
        })
    }

    /// A classic write to a path a live session holds is refused while the
    /// editors are frozen (a removal, a reset, an import or a close holds
    /// them), documents and drawings alike: 503 with `Retry-After`, nothing
    /// entering the session or the file, so the holder's look at the text
    /// stands through its close and the page keeps its text unsaved. Once
    /// the hold ends, the same write lands.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_classic_write_is_refused_with_a_retry_while_the_editors_are_frozen() {
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("n.md", "one\n").unwrap();
        let board = scene_body(json!([elem("x", 5, 10, "a1")]));
        workspace.write_text("b.excalidraw", &board).unwrap();
        let mut doc = state
            .doc_sessions
            .attach(&workspace, "n.md", "win-1", None)
            .await
            .unwrap();
        let _doc_frames = doc.take_frames();
        let mut canvas = state
            .scene_sessions
            .attach(&workspace, "b.excalidraw", "win-1")
            .await
            .unwrap();
        let _canvas_frames = canvas.take_frames();
        drop(workspace);
        let doc_token = doc.session().token().expect("seeded token").to_string();
        let doc_version = doc.session().http_write_view().authority_version;
        let scene_token = canvas.session().token().expect("seeded token").to_string();
        let scene_version = canvas.session().http_write_view().authority_version;
        let put_doc = |state: &std::sync::Arc<crate::state::AppState>| {
            raw_put(
                State(state.clone()),
                AxumPath("n.md".into()),
                "two\n".into(),
                None,
                Some(doc_token.clone()),
                Some(doc_version),
            )
        };
        let put_scene = |state: &std::sync::Arc<crate::state::AppState>| {
            raw_put(
                State(state.clone()),
                AxumPath("b.excalidraw".into()),
                scene_body(json!([])),
                None,
                Some(scene_token.clone()),
                Some(scene_version),
            )
        };
        let hold = crate::routes::hold_editors(state.clone())
            .await
            .expect("a hold on the editors")
            .0;
        let refused = |resp: &axum::response::Response| {
            (
                resp.status(),
                resp.headers().contains_key(header::RETRY_AFTER),
            )
        };
        let doc_answer = put_doc(&state).await;
        let scene_answer = put_scene(&state).await;
        assert_eq!(
            (refused(&doc_answer), refused(&scene_answer)),
            (
                (StatusCode::SERVICE_UNAVAILABLE, true),
                (StatusCode::SERVICE_UNAVAILABLE, true)
            ),
            "classic writes while the editors are frozen"
        );
        let words = body_json(doc_answer).await["error"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        assert!(
            words.contains("retry once it is open") && !words.contains("  "),
            "the words of a classic write refused while frozen: {words:?}"
        );
        assert_eq!(doc.session().authority_view().0, "one\n");
        assert_eq!(
            canvas.session().http_write_view().authority_version,
            scene_version
        );
        assert_eq!(
            std::fs::read_to_string(root.path().join("n.md")).unwrap(),
            "one\n"
        );
        drop(hold);
        assert_eq!(put_doc(&state).await.status(), StatusCode::OK);
        assert_eq!(
            std::fs::read_to_string(root.path().join("n.md")).unwrap(),
            "two\n"
        );
    }

    /// A conflicted document and a conflicted drawing, each with a change
    /// of its own beside the disk side it conflicts with.
    async fn conflicted_note_and_board(
        state: &std::sync::Arc<crate::state::AppState>,
    ) -> (
        crate::doc_sessions::DocAttachHandle,
        crate::scene_sessions::SceneAttachHandle,
    ) {
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("n.md", "one\n").unwrap();
        workspace
            .write_text("b.excalidraw", &scene_body(json!([elem("x", 1, 1, "a1")])))
            .unwrap();
        let mut doc = state
            .doc_sessions
            .attach(&workspace, "n.md", "win-1", None)
            .await
            .unwrap();
        let _ = doc.take_frames();
        let mut canvas = state
            .scene_sessions
            .attach(&workspace, "b.excalidraw", "win-1")
            .await
            .unwrap();
        let _ = canvas.take_frames();
        doc.session().apply_replace("$test", "mine\n").unwrap();
        workspace.write_text("n.md", "theirs\n").unwrap();
        let stat = workspace.stat("n.md").unwrap();
        doc.session().test_force_conflict("theirs\n".into(), &stat);
        canvas
            .push(vec![elem("x", 2, 2, "a1")], None, None)
            .unwrap();
        let disk = scene_body(json!([elem("x", 2, 3, "a1")]));
        workspace.write_text("b.excalidraw", &disk).unwrap();
        let stat = workspace.stat("b.excalidraw").unwrap();
        canvas.session().test_force_conflict(disk, &stat);
        (doc, canvas)
    }

    async fn resolve(
        state: &std::sync::Arc<crate::state::AppState>,
        path: &str,
        action: &str,
    ) -> axum::response::Response {
        crate::router(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/session-conflicts/resolve")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({ "path": path, "action": action }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    /// A session conflict is not resolved while the editors are frozen, by
    /// a reload or by an overwrite, for a document or a drawing: the answer
    /// is 503 with `Retry-After` and words a person can read, the session
    /// stays conflicted, and once the hold ends the resolve goes through.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_session_conflict_is_not_resolved_while_the_editors_are_frozen() {
        let (_cfg, _root, state) = divert_app();
        let (doc, canvas) = conflicted_note_and_board(&state).await;
        let hold = crate::routes::hold_editors(state.clone())
            .await
            .expect("a hold on the editors")
            .0;
        for (path, action) in [
            ("n.md", "reload"),
            ("n.md", "overwrite"),
            ("b.excalidraw", "reload"),
            ("b.excalidraw", "overwrite"),
        ] {
            let answer = resolve(&state, path, action).await;
            let status = answer.status();
            let retry = answer.headers().contains_key(header::RETRY_AFTER);
            let body = body_json(answer).await;
            let words = body["error"].as_str().unwrap_or_default().to_string();
            assert_eq!(
                (status, retry),
                (StatusCode::SERVICE_UNAVAILABLE, true),
                "a {action} of {path} while the editors are frozen: {body}"
            );
            assert!(
                words.contains("retry") && !words.contains("  "),
                "the words of a {action} of {path} refused while frozen: {words:?}"
            );
        }
        assert_eq!(
            (
                doc.session().http_read_view().disk_conflicted,
                canvas.session().http_read_view().disk_conflicted,
                doc.session().authority_view().0,
            ),
            (true, true, "mine\n".to_string()),
            "(the document conflicted, the drawing conflicted, the document's text) while frozen"
        );
        drop(hold);
        assert_eq!(
            resolve(&state, "n.md", "overwrite").await.status(),
            StatusCode::OK
        );
        assert_eq!(
            resolve(&state, "b.excalidraw", "overwrite").await.status(),
            StatusCode::OK
        );
    }

    /// An overwrite whose write fails leaves its session conflicted, with
    /// the record saying so: the resolve did not happen, so nothing may
    /// read it as a session that only waits to be written.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_overwrite_whose_write_fails_keeps_the_session_conflicted() {
        use std::os::unix::fs::PermissionsExt;
        let (_cfg, root, state) = divert_app();
        let (doc, canvas) = conflicted_note_and_board(&state).await;
        let store = state
            .try_workspace()
            .unwrap()
            .paths()
            .editor_sessions
            .clone();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
        let privileged = std::fs::write(root.path().join("probe"), b"").is_ok();
        let doc_answer = resolve(&state, "n.md", "overwrite").await.status();
        let scene_answer = resolve(&state, "b.excalidraw", "overwrite").await.status();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        if privileged {
            eprintln!("SKIPPED: this process writes into a 0o555 directory");
            return;
        }
        let recorded = |kind: &str, path: &str| -> Value {
            let record = store.join(format!("v1/{kind}/{path}.json"));
            serde_json::from_str(&std::fs::read_to_string(&record).unwrap()).unwrap()
        };
        assert_eq!(
            (doc_answer, scene_answer),
            (StatusCode::CONFLICT, StatusCode::CONFLICT),
            "fixture: the overwrites' writes failed"
        );
        assert_eq!(
            (
                doc.session().http_read_view().disk_conflicted,
                canvas.session().http_read_view().disk_conflicted,
            ),
            (true, true),
            "(the document conflicted, the drawing conflicted) after a failed overwrite"
        );
        assert_eq!(
            (
                recorded("documents", "n.md")["lifecycle"]["state"].clone(),
                recorded("scenes", "b.excalidraw")["lifecycle"]["state"].clone(),
            ),
            (json!("conflicted"), json!("conflicted")),
            "the records after a failed overwrite"
        );
    }

    /// A resolve that names what the page decided over: the session's
    /// version and, where given, the session object that counts it.
    async fn resolve_over(
        state: &std::sync::Arc<crate::state::AppState>,
        path: &str,
        action: &str,
        version: u64,
        epoch: Option<&str>,
    ) -> axum::response::Response {
        let mut body = json!({ "path": path, "action": action, "authority_version": version });
        if let Some(epoch) = epoch {
            body["authority_epoch"] = json!(epoch);
        }
        crate::router(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/session-conflicts/resolve")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    /// The ids of a drawing session's elements that are not deleted, from its
    /// file form.
    fn scene_ids(canvas: &crate::scene_sessions::SceneAttachHandle) -> Vec<String> {
        let scene: Value =
            serde_json::from_str(&canvas.session().http_read_view().content).unwrap();
        let mut ids: Vec<String> = scene["elements"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|el| el["isDeleted"] != json!(true))
            .map(|el| el["id"].as_str().unwrap().to_string())
            .collect();
        ids.sort();
        ids
    }

    /// A resolution decides only over what the page saw. A reload or an
    /// overwrite that names a version of a document's or a drawing's session
    /// the session has moved past since (another window's edit after the
    /// person chose) is refused with 409 `stale_resolution` and takes
    /// nothing: the conflict stands, the later edit stays in the session, and
    /// the file is as it was. Asked again over the version the session holds
    /// now, each resolves.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_resolution_asked_over_a_version_the_session_has_moved_past_takes_nothing() {
        for action in ["reload", "overwrite"] {
            let (_cfg, root, state) = divert_app();
            let (doc, canvas) = conflicted_note_and_board(&state).await;
            let doc_seen = doc.session().http_read_view();
            let scene_seen = canvas.session().http_read_view().authority_version;
            let board_on_disk = std::fs::read_to_string(root.path().join("b.excalidraw")).unwrap();
            doc.session()
                .apply_replace("$peer", "mine\npeer\n")
                .unwrap();
            canvas
                .push(
                    vec![elem("x", 2, 2, "a1"), elem("y", 1, 1, "a2")],
                    None,
                    None,
                )
                .unwrap();

            let doc_answer = resolve_over(
                &state,
                "n.md",
                action,
                doc_seen.authority_version,
                doc_seen.epoch.as_deref(),
            )
            .await;
            let scene_answer = resolve_over(&state, "b.excalidraw", action, scene_seen, None).await;
            let (doc_status, scene_status) = (doc_answer.status(), scene_answer.status());
            let (doc_body, scene_body_seen) =
                (body_json(doc_answer).await, body_json(scene_answer).await);
            assert_eq!(
                (doc_status, scene_status),
                (StatusCode::CONFLICT, StatusCode::CONFLICT),
                "a {action} asked over a passed version: {doc_body} {scene_body_seen}"
            );
            assert_eq!(
                doc_body,
                json!({
                    "error": "the document changed since this choice was asked; nothing was resolved",
                    "code": "stale_resolution",
                }),
                "the refusal of a document's {action}"
            );
            assert_eq!(
                scene_body_seen,
                json!({
                    "error": "the drawing changed since this choice was asked; nothing was resolved",
                    "code": "stale_resolution",
                }),
                "the refusal of a drawing's {action}"
            );
            assert_eq!(
                (
                    doc.session().authority_view().0,
                    doc.session().http_read_view().disk_conflicted,
                    canvas.session().http_read_view().disk_conflicted,
                    scene_ids(&canvas),
                ),
                (
                    "mine\npeer\n".to_string(),
                    true,
                    true,
                    vec!["x".to_string(), "y".to_string()],
                ),
                "(the document's text, its conflict, the drawing's conflict, its elements) after a refused {action}"
            );
            assert_eq!(
                (
                    std::fs::read_to_string(root.path().join("n.md")).unwrap(),
                    std::fs::read_to_string(root.path().join("b.excalidraw")).unwrap(),
                ),
                ("theirs\n".to_string(), board_on_disk.clone()),
                "the files after a refused {action}"
            );

            let doc_now = doc.session().http_read_view();
            let scene_now = canvas.session().http_read_view().authority_version;
            assert_eq!(
                resolve_over(
                    &state,
                    "n.md",
                    action,
                    doc_now.authority_version,
                    doc_now.epoch.as_deref()
                )
                .await
                .status(),
                StatusCode::OK,
                "a document's {action} asked over the version the session holds"
            );
            assert_eq!(
                resolve_over(&state, "b.excalidraw", action, scene_now, None)
                    .await
                    .status(),
                StatusCode::OK,
                "a drawing's {action} asked over the version the session holds"
            );
            if action == "reload" {
                assert_eq!(doc.session().authority_view().0, "theirs\n");
                assert_eq!(scene_ids(&canvas), vec!["x".to_string()]);
            } else {
                assert_eq!(
                    std::fs::read_to_string(root.path().join("n.md")).unwrap(),
                    "mine\npeer\n"
                );
                assert!(std::fs::read_to_string(root.path().join("b.excalidraw"))
                    .unwrap()
                    .contains("\"y\""));
            }
        }
    }

    /// A document's version counts in one session object: a resolve that
    /// names another object is refused whatever version it names, and one
    /// that names a version and no object is judged by the version alone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_document_resolution_asked_over_another_object_takes_nothing() {
        for action in ["reload", "overwrite"] {
            let (_cfg, root, state) = divert_app();
            let (doc, _canvas) = conflicted_note_and_board(&state).await;
            let seen = doc.session().http_read_view();
            let answer = resolve_over(
                &state,
                "n.md",
                action,
                seen.authority_version,
                Some("another-object"),
            )
            .await;
            assert_eq!(
                answer.status(),
                StatusCode::CONFLICT,
                "a {action} asked over another object"
            );
            assert_eq!(body_json(answer).await["code"], json!("stale_resolution"));
            assert_eq!(
                (
                    doc.session().authority_view().0,
                    doc.session().http_read_view().disk_conflicted,
                    std::fs::read_to_string(root.path().join("n.md")).unwrap(),
                ),
                ("mine\n".to_string(), true, "theirs\n".to_string()),
                "(text, conflict, file) after a {action} over another object"
            );
            assert_eq!(
                resolve_over(&state, "n.md", action, seen.authority_version, None)
                    .await
                    .status(),
                StatusCode::OK,
                "a {action} that names the version the session holds and no object"
            );
        }
    }

    /// A resolve request with the body given.
    async fn resolve_with(
        state: &std::sync::Arc<crate::state::AppState>,
        body: Value,
    ) -> axum::response::Response {
        crate::router(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/session-conflicts/resolve")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    /// What a read of `path` names of its session's conflict with the disk,
    /// as the page is told it: absent (`None`) where it names nothing.
    async fn read_names_conflict_disk(
        state: &std::sync::Arc<crate::state::AppState>,
        path: &str,
    ) -> Option<Value> {
        let (status, read) = http(state, "GET", &format!("/api/fs/{path}"), "").await;
        assert_eq!(
            status,
            StatusCode::OK,
            "fixture: the read of {path}: {read}"
        );
        read.get("conflict_disk_mtime_ns").cloned()
    }

    /// Move the file time of `path` a second on, so a write within one tick
    /// of the last still gives the file another time.
    fn advance_mtime(root: &std::path::Path, path: &str) {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(root.join(path))
            .unwrap();
        let later =
            file.metadata().unwrap().modified().unwrap() + std::time::Duration::from_secs(1);
        file.set_times(std::fs::FileTimes::new().set_modified(later))
            .unwrap();
    }

    /// The watcher reports a change of each of `paths` on disk, and the
    /// change holds past the corroboration window: each session at one of
    /// them reconciles it as the watcher's loop and the flusher's tick do.
    async fn watcher_reports(state: &std::sync::Arc<crate::state::AppState>, paths: &[&str]) {
        watcher_saw(state, paths).await;
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        let workspace = state.try_workspace().unwrap();
        state.doc_sessions.reconcile_pending(&workspace).await;
        state.scene_sessions.reconcile_pending(&workspace).await;
    }

    /// The watcher reports a change of each of `paths` on disk, once: each
    /// session at one of them reconciles it as the watcher's loop does,
    /// before the change can have held for the corroboration window.
    async fn watcher_saw(state: &std::sync::Arc<crate::state::AppState>, paths: &[&str]) {
        let workspace = state.try_workspace().unwrap();
        for path in paths {
            let event = || {
                WatchEvent::file(
                    WatchKind::Modified,
                    *path,
                    chan_workspace::WorkspaceGeneration::default(),
                )
            };
            state
                .doc_sessions
                .reconcile_event(&workspace, event())
                .await;
            state
                .scene_sessions
                .reconcile_event(&workspace, event())
                .await;
        }
    }

    /// What `frames` has heard since it was last read, each frame parsed.
    fn heard(frames: &mut tokio::sync::mpsc::UnboundedReceiver<String>) -> Vec<Value> {
        let mut out = Vec::new();
        while let Ok(frame) = frames.try_recv() {
            out.push(serde_json::from_str(&frame).unwrap());
        }
        out
    }

    /// Set the file time of `path` to `ns`, as a program that keeps or puts
    /// back a file's time does, and check that the workspace reads that time.
    fn set_file_time(
        state: &std::sync::Arc<crate::state::AppState>,
        root: &std::path::Path,
        path: &str,
        ns: i64,
    ) {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(root.join(path))
            .unwrap();
        let at = std::time::UNIX_EPOCH + std::time::Duration::from_nanos(ns.try_into().unwrap());
        file.set_times(std::fs::FileTimes::new().set_modified(at))
            .unwrap();
        drop(file);
        assert_eq!(
            state.try_workspace().unwrap().stat(path).unwrap().mtime_ns,
            Some(ns),
            "fixture: the workspace reads the time set on {path}"
        );
    }

    /// The ids and version nonces of the elements of the drawing `text`
    /// holds that are not deleted, by id.
    fn board_elements(text: &str) -> Vec<(String, u64)> {
        let board: Value = serde_json::from_str(text).unwrap();
        let mut elements: Vec<(String, u64)> = board["elements"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|element| element["isDeleted"] != json!(true))
            .map(|element| {
                (
                    element["id"].as_str().unwrap().to_string(),
                    element["versionNonce"].as_u64().unwrap(),
                )
            })
            .collect();
        elements.sort();
        elements
    }

    /// A document session and a drawing session, each holding text its file
    /// lacks, whose files another program removed: each is in a conflict
    /// over its file's removal, which names no file time.
    async fn conflicted_over_removal(
        state: &std::sync::Arc<crate::state::AppState>,
        root: &std::path::Path,
    ) -> (
        crate::doc_sessions::DocAttachHandle,
        crate::scene_sessions::SceneAttachHandle,
    ) {
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("n.md", "one\n").unwrap();
        workspace
            .write_text("b.excalidraw", &scene_body(json!([elem("x", 1, 1, "a1")])))
            .unwrap();
        let mut doc = state
            .doc_sessions
            .attach(&workspace, "n.md", "win-1", None)
            .await
            .unwrap();
        let _ = doc.take_frames();
        let mut canvas = state
            .scene_sessions
            .attach(&workspace, "b.excalidraw", "win-1")
            .await
            .unwrap();
        let _ = canvas.take_frames();
        doc.session().apply_replace("$test", "mine\n").unwrap();
        canvas
            .push(vec![elem("x", 2, 2, "a1")], None, None)
            .unwrap();
        std::fs::remove_file(root.join("n.md")).unwrap();
        std::fs::remove_file(root.join("b.excalidraw")).unwrap();
        watcher_reports(state, &["n.md", "b.excalidraw"]).await;
        assert_eq!(
            (
                doc.session().http_write_view().conflict_mtime_ns,
                canvas.session().http_write_view().conflict_mtime_ns,
            ),
            (Some(None), Some(None)),
            "fixture: both sessions are in a conflict over their file's removal"
        );
        (doc, canvas)
    }

    /// The conflict's disk side as the page names it back: the file time as
    /// a decimal string, or null for a file that was gone.
    fn as_wire(token: Option<i64>) -> Value {
        token.map_or(Value::Null, |ns| json!(ns.to_string()))
    }

    /// An overwrite that names the session's version the person was shown and
    /// the disk side its conflict showed.
    fn overwrite_over(path: &str, version: u64, disk: Value) -> Value {
        json!({
            "path": path,
            "action": "overwrite",
            "authority_version": version,
            "disk_mtime_ns": disk,
        })
    }

    /// An Overwrite decides only over the disk it was shown. One that names
    /// the file time the session's conflict showed, or null where it showed
    /// a gone file, is refused with 409 `stale_resolution` and writes nothing
    /// once another program wrote the file, removed it or created it since:
    /// the file keeps that program's change, and the session its text, still
    /// in conflict. The conflict takes the change in, so a read names its
    /// disk side as it is now, and an Overwrite naming that lands. Documents
    /// and drawings alike.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_overwrite_over_a_file_another_program_changed_since_takes_nothing() {
        let theirs_board = scene_body(json!([elem("z", 1, 1, "a1")]));
        let mut outcomes = Vec::new();
        let mut expected = Vec::new();
        for change in ["wrote", "removed", "created"] {
            let (_cfg, root, state) = divert_app();
            let workspace = state.try_workspace().unwrap();
            let (doc, canvas) = if change == "created" {
                conflicted_over_removal(&state, root.path()).await
            } else {
                conflicted_note_and_board(&state).await
            };
            let conflict_tokens = || {
                (
                    doc.session().http_write_view().conflict_mtime_ns,
                    canvas.session().http_write_view().conflict_mtime_ns,
                )
            };
            let (Some(doc_shown), Some(board_shown)) = conflict_tokens() else {
                panic!("fixture: both sessions are in conflict");
            };
            let read_shown = (
                read_names_conflict_disk(&state, "n.md").await,
                read_names_conflict_disk(&state, "b.excalidraw").await,
            );

            match change {
                "wrote" => {
                    workspace.write_text("n.md", "later\n").unwrap();
                    workspace.write_text("b.excalidraw", &theirs_board).unwrap();
                }
                "removed" => {
                    std::fs::remove_file(root.path().join("n.md")).unwrap();
                    std::fs::remove_file(root.path().join("b.excalidraw")).unwrap();
                }
                _ => {
                    workspace.write_text("n.md", "again\n").unwrap();
                    workspace.write_text("b.excalidraw", &theirs_board).unwrap();
                }
            }
            if change != "removed" {
                advance_mtime(root.path(), "n.md");
                advance_mtime(root.path(), "b.excalidraw");
            }
            // Each file's disk side as it is now: its time, or none for a
            // gone file.
            let disk_side = |path: &str| match workspace.stat(path) {
                Ok(stat) => Some(stat.mtime_ns),
                Err(_) => Some(None),
            };
            let disk_now = (disk_side("n.md"), disk_side("b.excalidraw"));
            watcher_reports(&state, &["n.md", "b.excalidraw"]).await;
            let (Some(doc_now), Some(board_now)) = conflict_tokens() else {
                panic!("fixture: both sessions are still in conflict after the change");
            };
            assert!(
                disk_now.0 != Some(doc_shown) && disk_now.1 != Some(board_shown),
                "fixture: the change moved both files' disk sides: \
                 {doc_shown:?}, {board_shown:?} -> {disk_now:?}"
            );

            let doc_version = doc.session().http_read_view().authority_version;
            let board_version = canvas.session().http_read_view().authority_version;
            let answer = |response: axum::response::Response| async move {
                (response.status(), body_json(response).await)
            };
            let first_doc = answer(
                resolve_with(
                    &state,
                    overwrite_over("n.md", doc_version, as_wire(doc_shown)),
                )
                .await,
            )
            .await;
            let first_board = answer(
                resolve_with(
                    &state,
                    overwrite_over("b.excalidraw", board_version, as_wire(board_shown)),
                )
                .await,
            )
            .await;
            let disk = || {
                (
                    std::fs::read_to_string(root.path().join("n.md")).ok(),
                    std::fs::read_to_string(root.path().join("b.excalidraw"))
                        .ok()
                        .map(|board| board.contains("\"z\"")),
                )
            };
            let after_first = (
                disk(),
                doc.session().authority_view().0,
                scene_ids(&canvas),
                doc.session().http_read_view().disk_conflicted,
                canvas.session().http_read_view().disk_conflicted,
            );
            let read_now = (
                read_names_conflict_disk(&state, "n.md").await,
                read_names_conflict_disk(&state, "b.excalidraw").await,
            );
            let doc_again = resolve_with(
                &state,
                overwrite_over(
                    "n.md",
                    doc_version,
                    read_now.0.clone().unwrap_or(Value::Null),
                ),
            )
            .await
            .status();
            let board_again = resolve_with(
                &state,
                overwrite_over(
                    "b.excalidraw",
                    board_version,
                    read_now.1.clone().unwrap_or(Value::Null),
                ),
            )
            .await
            .status();
            outcomes.push((
                change,
                read_shown,
                (Some(doc_now), Some(board_now)),
                first_doc,
                first_board,
                after_first,
                read_now,
                (doc_again, board_again),
                (
                    std::fs::read_to_string(root.path().join("n.md")).ok(),
                    std::fs::read_to_string(root.path().join("b.excalidraw"))
                        .ok()
                        .map(|board| board_elements(&board)),
                ),
            ));

            let refused = |kind: &str| {
                (
                    StatusCode::CONFLICT,
                    json!({
                        "error": format!(
                            "the {kind} changed since this choice was asked; nothing was resolved"
                        ),
                        "code": "stale_resolution",
                    }),
                )
            };
            let theirs = match change {
                "wrote" => (Some("later\n".to_string()), Some(true)),
                "removed" => (None, None),
                _ => (Some("again\n".to_string()), Some(true)),
            };
            expected.push((
                change,
                (Some(as_wire(doc_shown)), Some(as_wire(board_shown))),
                disk_now,
                refused("document"),
                refused("drawing"),
                (
                    theirs,
                    "mine\n".to_string(),
                    vec!["x".to_string()],
                    true,
                    true,
                ),
                (disk_now.0.map(as_wire), disk_now.1.map(as_wire)),
                (StatusCode::OK, StatusCode::OK),
                (Some("mine\n".to_string()), Some(vec![("x".to_string(), 2)])),
            ));
        }
        assert_eq!(
            outcomes, expected,
            "(the change, what a read named of each conflict's disk side when shown, each \
             conflict's disk side after the change, the document's overwrite over what was \
             shown, the drawing's, then (the files, the document's text, the drawing's \
             elements, both conflicts), what a read names now, the document's and the \
             drawing's overwrite over that, then n.md and b.excalidraw's elements with their \
             version nonces)"
        );
    }

    /// An Overwrite that names the disk as it is lands, for a document and a
    /// drawing alike: over the file at the time its conflict showed, and
    /// over a gone file that is still gone, which the overwrite writes. A
    /// disk side that is neither a decimal file time nor null is refused with
    /// 400 and nothing is written.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_overwrite_naming_the_disk_as_it_is_lands() {
        let mut outcomes = Vec::new();
        for gone in [false, true] {
            let (_cfg, root, state) = divert_app();
            let (doc, canvas) = if gone {
                conflicted_over_removal(&state, root.path()).await
            } else {
                conflicted_note_and_board(&state).await
            };
            let disk = || {
                (
                    std::fs::read_to_string(root.path().join("n.md")).ok(),
                    std::fs::read_to_string(root.path().join("b.excalidraw")).ok(),
                )
            };
            let before = disk();
            let doc_version = doc.session().http_read_view().authority_version;
            let board_version = canvas.session().http_read_view().authority_version;
            let malformed =
                resolve_with(&state, overwrite_over("n.md", doc_version, json!("soon")))
                    .await
                    .status();
            let unchanged_by_malformed = disk() == before;
            let read = (
                read_names_conflict_disk(&state, "n.md").await,
                read_names_conflict_disk(&state, "b.excalidraw").await,
            );
            let doc_answer = resolve_with(
                &state,
                overwrite_over("n.md", doc_version, read.0.clone().unwrap_or(Value::Null)),
            )
            .await
            .status();
            let board_answer = resolve_with(
                &state,
                overwrite_over(
                    "b.excalidraw",
                    board_version,
                    read.1.clone().unwrap_or(Value::Null),
                ),
            )
            .await
            .status();
            let (doc_file, board_file) = disk();
            outcomes.push((
                gone,
                malformed,
                unchanged_by_malformed,
                read.0.as_ref().map(Value::is_null),
                read.1.as_ref().map(Value::is_null),
                doc_answer,
                board_answer,
                doc_file,
                board_file.and_then(|board| {
                    let board: Value = serde_json::from_str(&board).ok()?;
                    board["elements"]
                        .as_array()?
                        .iter()
                        .find(|element| element["id"] == "x")?["versionNonce"]
                        .as_u64()
                }),
                doc.session().http_read_view().disk_conflicted,
                canvas.session().http_read_view().disk_conflicted,
            ));
        }
        let landed = |gone: bool| {
            (
                gone,
                StatusCode::BAD_REQUEST,
                true,
                Some(gone),
                Some(gone),
                StatusCode::OK,
                StatusCode::OK,
                Some("mine\n".to_string()),
                Some(2),
                false,
                false,
            )
        };
        assert_eq!(
            outcomes,
            [landed(false), landed(true)],
            "(the files were gone, a malformed disk side's answer, the files unchanged by it, \
             a read names a gone file for the document and the drawing, the document's \
             overwrite over what the read named, the drawing's, n.md, the version nonce of \
             b.excalidraw's element (the session's is 2, the other program's 3), both \
             conflicts after)"
        );
    }

    /// A document's conflict follows its file's time. Another program
    /// rewrites the file with the bytes the conflict holds (a touch, a
    /// formatter's save that changes nothing): the conflict takes the new
    /// time in, and every page attached hears a `conflict` frame naming it,
    /// so a page names the time the server compares, and an Overwrite naming
    /// the time the page heard lands.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_conflicted_documents_file_rewritten_with_the_same_bytes_is_told_to_its_pages() {
        const LATER: i64 = 1_700_000_000_000_000_777;
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        let (doc, _canvas) = conflicted_note_and_board(&state).await;
        let mut page = state
            .doc_sessions
            .attach(&workspace, "n.md", "win-2", None)
            .await
            .unwrap();
        let mut frames = page.take_frames();
        let opening = heard(&mut frames);
        let shown = doc.session().http_write_view().conflict_mtime_ns;
        assert!(
            opening.len() == 1
                && opening[0]["type"] == "snapshot"
                && opening[0]["conflicted"] == json!(true)
                && matches!(shown, Some(Some(ns)) if ns != LATER),
            "fixture: a page attached to the conflicted document: {opening:?}, its disk side \
             {shown:?}"
        );

        workspace.write_text("n.md", "theirs\n").unwrap();
        set_file_time(&state, root.path(), "n.md", LATER);
        watcher_reports(&state, &["n.md"]).await;

        let told = heard(&mut frames);
        let held = doc.session().http_write_view().conflict_mtime_ns;
        let held_side = doc.session().http_write_view().conflict_disk_side;
        let read = read_names_conflict_disk(&state, "n.md").await;
        // The page names the disk side its last `conflict` frame named.
        let named = told
            .iter()
            .rev()
            .find(|frame| frame["type"] == "conflict")
            .map_or(json!(shown.flatten().map(|ns| ns.to_string())), |frame| {
                frame["disk_mtime_ns"].clone()
            });
        let version = doc.session().http_read_view().authority_version;
        let answer = resolve_with(&state, overwrite_over("n.md", version, named))
            .await
            .status();
        assert_eq!(
            (
                told,
                held,
                read,
                answer,
                std::fs::read_to_string(root.path().join("n.md")).unwrap(),
            ),
            (
                vec![json!({
                    "type": "conflict",
                    "active": true,
                    "disk_mtime_ns": LATER.to_string(),
                    "disk_side": held_side,
                })],
                Some(Some(LATER)),
                Some(json!(LATER.to_string())),
                StatusCode::OK,
                "mine\n".to_string(),
            ),
            "(what the page heard after the rewrite, the conflict's disk side, what a read \
             names, an Overwrite naming the time the page was last told, n.md after it)"
        );
    }

    /// A drawing's conflict takes in a later change of its file, as a
    /// document's does. Another program writes the file again, rewrites it
    /// with the same bytes at a later time, removes it, or creates it where
    /// the conflict held its removal. A change of content or presence swaps
    /// nothing until it holds past the corroboration window, and a later
    /// time over the same bytes is taken at once; then the conflict holds
    /// the file as it is now, every page attached hears one `conflict` frame
    /// naming its time (none for a gone file), and a read names it. A Reload
    /// then installs the file's scene as it is now, or leaves the session
    /// removed where the file is gone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_conflicted_drawings_file_changed_again_is_taken_in_and_told_to_its_pages() {
        const LATER: i64 = 1_700_000_000_000_000_555;
        let theirs_board = scene_body(json!([elem("z", 1, 1, "a1")]));
        let mut outcomes = Vec::new();
        let mut expected = Vec::new();
        for change in ["wrote", "touched", "removed", "created"] {
            let (_cfg, root, state) = divert_app();
            let workspace = state.try_workspace().unwrap();
            let (_doc, canvas) = if change == "created" {
                conflicted_over_removal(&state, root.path()).await
            } else {
                conflicted_note_and_board(&state).await
            };
            let mut page = state
                .scene_sessions
                .attach(&workspace, "b.excalidraw", "win-2")
                .await
                .unwrap();
            let mut frames = page.take_frames();
            let opening = heard(&mut frames);
            let shown = canvas.session().http_write_view().conflict_mtime_ns;
            assert!(
                opening.len() == 1
                    && opening[0]["type"] == "snapshot"
                    && opening[0]["conflicted"] == json!(true)
                    && shown.is_some()
                    && shown != Some(Some(LATER)),
                "fixture: a page attached to the conflicted drawing ({change}): {opening:?}, \
                 its disk side {shown:?}"
            );

            let path = root.path().join("b.excalidraw");
            match change {
                "wrote" | "created" => workspace.write_text("b.excalidraw", &theirs_board).unwrap(),
                "touched" => {
                    let same = std::fs::read_to_string(&path).unwrap();
                    workspace.write_text("b.excalidraw", &same).unwrap();
                }
                _ => std::fs::remove_file(&path).unwrap(),
            }
            if change != "removed" {
                set_file_time(&state, root.path(), "b.excalidraw", LATER);
            }
            watcher_saw(&state, &["b.excalidraw"]).await;
            let first = (
                heard(&mut frames),
                canvas.session().http_write_view().conflict_mtime_ns,
            );
            watcher_reports(&state, &["b.excalidraw"]).await;
            let told = heard(&mut frames);
            let held = canvas.session().http_write_view().conflict_mtime_ns;
            let held_side = canvas.session().http_write_view().conflict_disk_side;
            let read = read_names_conflict_disk(&state, "b.excalidraw").await;
            let version = canvas.session().http_read_view().authority_version;
            let reload = resolve_over(&state, "b.excalidraw", "reload", version, None)
                .await
                .status();
            let removed = canvas.session().is_removed();
            outcomes.push((
                change,
                first,
                told,
                held,
                read,
                reload,
                removed,
                (!removed).then(|| scene_ids(&canvas)),
                std::fs::read_to_string(&path)
                    .ok()
                    .map(|board| board_elements(&board)),
            ));

            let gone = change == "removed";
            let now = if gone { None } else { Some(LATER) };
            let frame = match now {
                Some(ns) => json!({
                    "type": "conflict",
                    "active": true,
                    "disk_mtime_ns": ns.to_string(),
                    "disk_side": held_side,
                }),
                None => json!({"type": "conflict", "active": true, "disk_side": held_side}),
            };
            // A change of content or presence is taken in once it holds; a
            // later time over the same bytes, at once.
            let first = if change == "touched" {
                (vec![frame.clone()], Some(now))
            } else {
                (Vec::new(), shown)
            };
            let told = if change == "touched" {
                Vec::new()
            } else {
                vec![frame]
            };
            let (session_now, file_now) = match change {
                "touched" => (
                    Some(vec!["x".to_string()]),
                    Some(vec![("x".to_string(), 3)]),
                ),
                "removed" => (None, None),
                _ => (
                    Some(vec!["z".to_string()]),
                    Some(vec![("z".to_string(), 1)]),
                ),
            };
            expected.push((
                change,
                first,
                told,
                Some(now),
                Some(as_wire(now)),
                if gone {
                    StatusCode::NOT_FOUND
                } else {
                    StatusCode::OK
                },
                gone,
                session_now,
                file_now,
            ));
        }
        assert_eq!(
            outcomes, expected,
            "(the change, (what the page heard and the conflict's disk side after the watcher's \
             first report), what the page heard once the change held, the conflict's disk side \
             then, what a read names, a Reload's answer, the session removed, its elements \
             after the Reload, the file's with their version nonces)"
        );
    }

    /// An Overwrite never replaces a write that kept the file's time.
    /// Another program writes the file of a conflicted document and of a
    /// conflicted drawing and puts the file's time back as it was (a restore
    /// from a backup, `rsync --times`, a coarse clock). An Overwrite naming
    /// the disk side the conflict showed is refused with 409
    /// `stale_resolution` and writes nothing: the file's time is the
    /// conflict's, but its bytes are not. The file keeps the other program's
    /// bytes, and each session its text, still in conflict. So is one that
    /// names no disk side, as a page of the previous release sends it. Once
    /// the change holds, each conflict takes it in at that same time, its
    /// pages hear so, and an Overwrite asked over that lands.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_overwrite_over_a_write_that_kept_the_files_time_takes_nothing() {
        let theirs_board = scene_body(json!([elem("z", 1, 1, "a1")]));
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        let (doc, canvas) = conflicted_note_and_board(&state).await;
        let mut doc_page = state
            .doc_sessions
            .attach(&workspace, "n.md", "win-2", None)
            .await
            .unwrap();
        let mut doc_frames = doc_page.take_frames();
        let mut board_page = state
            .scene_sessions
            .attach(&workspace, "b.excalidraw", "win-2")
            .await
            .unwrap();
        let mut board_frames = board_page.take_frames();
        let _ = (heard(&mut doc_frames), heard(&mut board_frames));
        let (Some(Some(doc_shown)), Some(Some(board_shown))) = (
            doc.session().http_write_view().conflict_mtime_ns,
            canvas.session().http_write_view().conflict_mtime_ns,
        ) else {
            panic!("fixture: both sessions are in conflict over a present file");
        };

        workspace.write_text("n.md", "later\n").unwrap();
        workspace.write_text("b.excalidraw", &theirs_board).unwrap();
        set_file_time(&state, root.path(), "n.md", doc_shown);
        set_file_time(&state, root.path(), "b.excalidraw", board_shown);
        watcher_saw(&state, &["n.md", "b.excalidraw"]).await;

        let doc_version = doc.session().http_read_view().authority_version;
        let board_version = canvas.session().http_read_view().authority_version;
        let overwrite = |path: &'static str, version: u64, shown: i64| {
            let state = state.clone();
            async move {
                let response =
                    resolve_with(&state, overwrite_over(path, version, as_wire(Some(shown)))).await;
                (response.status(), body_json(response).await)
            }
        };
        // A page of the previous release names no disk side.
        let unnamed = |path: &'static str, version: u64| {
            let state = state.clone();
            async move {
                let response = resolve_over(&state, path, "overwrite", version, None).await;
                (response.status(), body_json(response).await)
            }
        };
        let first_unnamed = (
            unnamed("n.md", doc_version).await,
            unnamed("b.excalidraw", board_version).await,
        );
        let first = (
            overwrite("n.md", doc_version, doc_shown).await,
            overwrite("b.excalidraw", board_version, board_shown).await,
        );
        let files = || {
            (
                std::fs::read_to_string(root.path().join("n.md")).unwrap(),
                board_elements(&std::fs::read_to_string(root.path().join("b.excalidraw")).unwrap()),
            )
        };
        let after_first = (
            files(),
            doc.session().authority_view().0,
            scene_ids(&canvas),
            doc.session().http_read_view().disk_conflicted,
            canvas.session().http_read_view().disk_conflicted,
        );

        watcher_reports(&state, &["n.md", "b.excalidraw"]).await;
        let told = (heard(&mut doc_frames), heard(&mut board_frames));
        let sides = (
            doc.session().http_write_view().conflict_disk_side,
            canvas.session().http_write_view().conflict_disk_side,
        );
        let again = (
            overwrite("n.md", doc_version, doc_shown).await.0,
            overwrite("b.excalidraw", board_version, board_shown)
                .await
                .0,
        );
        let refused = |kind: &str| {
            (
                StatusCode::CONFLICT,
                json!({
                    "error": format!(
                        "the {kind} changed since this choice was asked; nothing was resolved"
                    ),
                    "code": "stale_resolution",
                }),
            )
        };
        let taken_in = |ns: i64, side: &Option<String>| {
            vec![json!({
                "type": "conflict",
                "active": true,
                "disk_mtime_ns": ns.to_string(),
                "disk_side": side,
            })]
        };
        assert_eq!(
            (first_unnamed, first, after_first, told, again, files()),
            (
                (refused("document"), refused("drawing")),
                (refused("document"), refused("drawing")),
                (
                    ("later\n".to_string(), vec![("z".to_string(), 1)]),
                    "mine\n".to_string(),
                    vec!["x".to_string()],
                    true,
                    true,
                ),
                (
                    taken_in(doc_shown, &sides.0),
                    taken_in(board_shown, &sides.1)
                ),
                (StatusCode::OK, StatusCode::OK),
                ("mine\n".to_string(), vec![("x".to_string(), 2)]),
            ),
            "(the document's and the drawing's Overwrite naming no time, then over the time they \
             were shown, then \
             (the files, the document's text, the drawing's elements, both conflicts), what \
             each page heard once the change held, each Overwrite asked again over that time, \
             the files after)"
        );
    }

    /// An Overwrite's write compares the file's bytes as well as its time.
    /// Another program writes the file between the overwrite's look at it
    /// and its write, and puts the file's time back as it was: the write
    /// takes nothing, so the overwrite fails with 409 and the file keeps the
    /// other program's bytes, the session its text, in conflict. Documents
    /// and drawings alike.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_overwrites_write_takes_nothing_over_a_change_after_its_look_that_kept_the_time() {
        let theirs_board = scene_body(json!([elem("z", 1, 1, "a1")]));
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        let (doc, canvas) = conflicted_note_and_board(&state).await;
        let mut outcomes = Vec::new();
        for (path, theirs) in [
            ("n.md", "later\n".to_string()),
            ("b.excalidraw", theirs_board.clone()),
        ] {
            let view = if path == "n.md" {
                doc.session().http_write_view()
            } else {
                canvas.session().http_write_view()
            };
            let Some(Some(shown)) = view.conflict_mtime_ns else {
                panic!("fixture: {path} is in conflict over a present file");
            };
            let (entered_tx, entered) = tokio::sync::oneshot::channel();
            let (release, release_rx) = tokio::sync::oneshot::channel();
            let gate = crate::doc_sessions::RecordGate {
                entered: entered_tx,
                release: release_rx,
            };
            if path == "n.md" {
                doc.session().test_hold_next_write(gate);
            } else {
                canvas.session().test_hold_next_write(gate);
            }
            let resolving = tokio::spawn({
                let state = state.clone();
                let body = overwrite_over(path, view.authority_version, as_wire(Some(shown)));
                async move { resolve_with(&state, body).await }
            });
            tokio::time::timeout(std::time::Duration::from_secs(10), entered)
                .await
                .expect("the overwrite's write reaches its gate")
                .expect("the gate says so");
            workspace.write_text(path, &theirs).unwrap();
            set_file_time(&state, root.path(), path, shown);
            release.send(()).unwrap();
            let answer = tokio::time::timeout(std::time::Duration::from_secs(10), resolving)
                .await
                .expect("the overwrite answers")
                .unwrap();
            let status = answer.status();
            outcomes.push((
                path,
                status,
                body_json(answer).await,
                std::fs::read_to_string(root.path().join(path)).unwrap() == theirs,
                if path == "n.md" {
                    doc.session().http_read_view().disk_conflicted
                } else {
                    canvas.session().http_read_view().disk_conflicted
                },
            ));
        }
        assert_eq!(
            (
                outcomes,
                doc.session().authority_view().0,
                scene_ids(&canvas)
            ),
            (
                vec![
                    (
                        "n.md",
                        StatusCode::CONFLICT,
                        json!({"error": "document session conflict could not be resolved"}),
                        true,
                        true,
                    ),
                    (
                        "b.excalidraw",
                        StatusCode::CONFLICT,
                        json!({"error": "scene session conflict could not be resolved"}),
                        true,
                        true,
                    ),
                ],
                "mine\n".to_string(),
                vec!["x".to_string()],
            ),
            "(each path, the overwrite's answer and its body, the file holding the other \
             program's bytes, the session in conflict), the document's text, the drawing's \
             elements"
        );
    }

    /// A drawing's Reload takes the file as it is, as a document's does: it
    /// reads the file under the session's io lock, whatever disk side the
    /// conflict last took in. Another program writes the file again, removes
    /// it, or writes into it what is no drawing, and the person reloads
    /// before the conflict has taken the change in. Over a written file the
    /// session installs the file's scene, and every page hears the change and
    /// then a clean `flush` naming the file's time and size; over a gone file
    /// the session is removed, its pages hear `removed`, and the Reload
    /// answers 404 as a read of the path does; over what is no drawing the
    /// Reload fails (409) and the session keeps its conflict and its scene.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_drawings_reload_takes_the_file_as_it_is_not_the_side_its_conflict_held() {
        const LATER: i64 = 1_700_000_000_000_000_333;
        let theirs_board = scene_body(json!([elem("z", 1, 1, "a1")]));
        let mut outcomes = Vec::new();
        for change in ["wrote", "removed", "garbled"] {
            let (_cfg, root, state) = divert_app();
            let workspace = state.try_workspace().unwrap();
            let (_doc, canvas) = conflicted_note_and_board(&state).await;
            let mut page = state
                .scene_sessions
                .attach(&workspace, "b.excalidraw", "win-2")
                .await
                .unwrap();
            let mut frames = page.take_frames();
            let _ = heard(&mut frames);
            let path = root.path().join("b.excalidraw");
            match change {
                "wrote" => {
                    workspace.write_text("b.excalidraw", &theirs_board).unwrap();
                    set_file_time(&state, root.path(), "b.excalidraw", LATER);
                }
                "removed" => std::fs::remove_file(&path).unwrap(),
                _ => std::fs::write(&path, "no drawing").unwrap(),
            }
            let version = canvas.session().http_read_view().authority_version;
            let answer = resolve_over(&state, "b.excalidraw", "reload", version, None).await;
            let status = answer.status();
            let told = heard(&mut frames);
            let removed = canvas.session().is_removed();
            outcomes.push((
                change,
                status,
                told.iter()
                    .map(|frame| frame["type"].as_str().unwrap_or_default().to_string())
                    .collect::<Vec<_>>(),
                told.iter().find(|frame| frame["type"] == "flush").cloned(),
                removed,
                canvas.session().http_read_view().disk_conflicted,
                (!removed).then(|| scene_ids(&canvas)),
            ));
        }
        let strings = |types: &[&str]| types.iter().map(|t| t.to_string()).collect::<Vec<_>>();
        assert_eq!(
            outcomes,
            [
                (
                    "wrote",
                    StatusCode::OK,
                    strings(&["update", "flush"]),
                    Some(json!({
                        "type": "flush",
                        "dirty": false,
                        "mtime_ns": LATER.to_string(),
                        "size": theirs_board.len(),
                    })),
                    false,
                    false,
                    Some(vec!["z".to_string()]),
                ),
                (
                    "removed",
                    StatusCode::NOT_FOUND,
                    strings(&["removed"]),
                    None,
                    true,
                    false,
                    None,
                ),
                (
                    "garbled",
                    StatusCode::CONFLICT,
                    Vec::new(),
                    None,
                    false,
                    true,
                    Some(vec!["x".to_string()]),
                ),
            ],
            "(the change, the Reload's answer, what the page heard, the flush it heard, the \
             session removed, in conflict, its elements)"
        );
    }

    /// A page learns the disk side of a session's conflict from every answer
    /// that tells it of the conflict. A page that attaches to a conflicted
    /// document or drawing gets a snapshot naming that side as
    /// `conflict_disk_mtime_ns` (the file's time as a decimal string, or null
    /// for a gone file), and a classic write the session refuses for its
    /// conflict is answered 409 naming it the same way. A snapshot of a
    /// session in no conflict names nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn every_answer_that_tells_a_page_of_a_conflict_names_its_disk_side() {
        let mut outcomes = Vec::new();
        let mut expected = Vec::new();
        for gone in [false, true] {
            let (_cfg, root, state) = divert_app();
            let workspace = state.try_workspace().unwrap();
            let (doc, canvas) = if gone {
                conflicted_over_removal(&state, root.path()).await
            } else {
                conflicted_note_and_board(&state).await
            };
            let (Some(doc_side), Some(board_side)) = (
                doc.session().http_write_view().conflict_mtime_ns,
                canvas.session().http_write_view().conflict_mtime_ns,
            ) else {
                panic!("fixture: both sessions are in conflict");
            };
            let mut doc_page = state
                .doc_sessions
                .attach(&workspace, "n.md", "win-2", None)
                .await
                .unwrap();
            let mut board_page = state
                .scene_sessions
                .attach(&workspace, "b.excalidraw", "win-2")
                .await
                .unwrap();
            let snapshot_names = |frames: Vec<Value>| {
                frames
                    .into_iter()
                    .find(|frame| frame["type"] == "snapshot")
                    .map(|frame| frame.get("conflict_disk_mtime_ns").cloned())
            };
            let snapshots = (
                snapshot_names(heard(&mut doc_page.take_frames())),
                snapshot_names(heard(&mut board_page.take_frames())),
            );
            let refusal = |response: axum::response::Response| async move {
                let status = response.status();
                let body = body_json(response).await;
                (
                    status,
                    body["disk_conflicted"].clone(),
                    body.get("conflict_disk_mtime_ns").cloned(),
                )
            };
            let doc_put = raw_put(
                State(state.clone()),
                AxumPath("n.md".into()),
                "page\n".into(),
                None,
                None,
                Some(doc.session().http_write_view().authority_version),
            )
            .await;
            let board_put = raw_put(
                State(state.clone()),
                AxumPath("b.excalidraw".into()),
                scene_body(json!([])),
                None,
                None,
                Some(canvas.session().http_write_view().authority_version),
            )
            .await;
            outcomes.push((
                gone,
                snapshots,
                refusal(doc_put).await,
                refusal(board_put).await,
            ));
            expected.push((
                gone,
                (
                    Some(Some(as_wire(doc_side))),
                    Some(Some(as_wire(board_side))),
                ),
                (StatusCode::CONFLICT, json!(true), Some(as_wire(doc_side))),
                (StatusCode::CONFLICT, json!(true), Some(as_wire(board_side))),
            ));
        }
        let (_cfg, _root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("c.md", "clean\n").unwrap();
        let mut clean = state
            .doc_sessions
            .attach(&workspace, "c.md", "win-1", None)
            .await
            .unwrap();
        let clean_snapshot = heard(&mut clean.take_frames())
            .into_iter()
            .find(|frame| frame["type"] == "snapshot")
            .map(|frame| frame.get("conflict_disk_mtime_ns").cloned());
        assert_eq!(
            (outcomes, clean_snapshot),
            (expected, Some(None)),
            "((the disk side was a gone file, what a page's snapshot of the document and of \
             the drawing names, the document's classic write's (answer, disk_conflicted, \
             conflict_disk_mtime_ns), the drawing's), what a snapshot of a clean session names)"
        );
    }

    /// A conflict that takes its disk side again at another time tells its
    /// pages the new time, whichever path takes it: a document's and a
    /// drawing's conflict entered again over the bytes they hold, with the
    /// file at a later time, fan one `conflict` frame naming that time.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_conflict_entered_again_at_another_time_tells_its_pages_the_time() {
        const LATER: i64 = 1_700_000_000_000_000_999;
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        let (doc, canvas) = conflicted_note_and_board(&state).await;
        let mut doc_page = state
            .doc_sessions
            .attach(&workspace, "n.md", "win-2", None)
            .await
            .unwrap();
        let mut board_page = state
            .scene_sessions
            .attach(&workspace, "b.excalidraw", "win-2")
            .await
            .unwrap();
        let mut doc_frames = doc_page.take_frames();
        let mut board_frames = board_page.take_frames();
        let _ = (heard(&mut doc_frames), heard(&mut board_frames));
        let board_disk = std::fs::read_to_string(root.path().join("b.excalidraw")).unwrap();
        workspace.write_text("n.md", "theirs\n").unwrap();
        workspace.write_text("b.excalidraw", &board_disk).unwrap();
        set_file_time(&state, root.path(), "n.md", LATER);
        set_file_time(&state, root.path(), "b.excalidraw", LATER);
        doc.session()
            .test_force_conflict("theirs\n".into(), &workspace.stat("n.md").unwrap());
        canvas
            .session()
            .test_force_conflict(board_disk, &workspace.stat("b.excalidraw").unwrap());
        let taken_in = |side: Option<String>| {
            vec![json!({
                "type": "conflict",
                "active": true,
                "disk_mtime_ns": LATER.to_string(),
                "disk_side": side,
            })]
        };
        assert_eq!(
            (
                heard(&mut doc_frames),
                heard(&mut board_frames),
                doc.session().http_write_view().conflict_mtime_ns,
                canvas.session().http_write_view().conflict_mtime_ns,
            ),
            (
                taken_in(doc.session().http_write_view().conflict_disk_side),
                taken_in(canvas.session().http_write_view().conflict_disk_side),
                Some(Some(LATER)),
                Some(Some(LATER)),
            ),
            "(what the document's page heard, the drawing's, each conflict's disk side)"
        );
    }

    /// What a read of `path` names of its session's conflict's disk side: its
    /// time (`conflict_disk_mtime_ns`) and its name (`conflict_disk_side`),
    /// each `None` where the read leaves it out.
    async fn read_names_disk_side(
        state: &std::sync::Arc<crate::state::AppState>,
        path: &str,
    ) -> (Option<Value>, Option<Value>) {
        let (status, read) = http(state, "GET", &format!("/api/fs/{path}"), "").await;
        assert_eq!(
            status,
            StatusCode::OK,
            "fixture: the read of {path}: {read}"
        );
        (
            read.get("conflict_disk_mtime_ns").cloned(),
            read.get("conflict_disk_side").cloned(),
        )
    }

    /// An Overwrite that names the session's version the person was shown and
    /// the disk side the page was shown, by its time and its name, as a read
    /// named them (`shown`).
    fn overwrite_over_side(
        path: &str,
        version: u64,
        shown: &(Option<Value>, Option<Value>),
    ) -> Value {
        let mut body = overwrite_over(path, version, shown.0.clone().unwrap_or(Value::Null));
        body["disk_side"] = shown.1.clone().unwrap_or(Value::Null);
        body
    }

    /// A conflict's disk side is named by its bytes as well as its time.
    /// Another program writes the file of a conflicted document and of a
    /// conflicted drawing and puts the file's time back as it was; once the
    /// change holds, each conflict takes it in at that same time, and its
    /// pages hear a `conflict` frame naming that time and a new `disk_side`,
    /// which a read names too. An Overwrite chosen before that frame reached
    /// its page names the side the page was shown, at the time it still
    /// names: it is refused with 409 `stale_resolution` and writes nothing,
    /// the file keeping the other program's bytes and the session its text,
    /// in conflict. One naming the side the frame named lands.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_overwrite_chosen_before_a_write_that_kept_the_time_was_taken_in_takes_nothing() {
        let theirs_board = scene_body(json!([elem("z", 1, 1, "a1")]));
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        let (doc, canvas) = conflicted_note_and_board(&state).await;
        let mut doc_page = state
            .doc_sessions
            .attach(&workspace, "n.md", "win-2", None)
            .await
            .unwrap();
        let mut board_page = state
            .scene_sessions
            .attach(&workspace, "b.excalidraw", "win-2")
            .await
            .unwrap();
        let mut doc_frames = doc_page.take_frames();
        let mut board_frames = board_page.take_frames();
        let _ = (heard(&mut doc_frames), heard(&mut board_frames));
        let (Some(Some(doc_time)), Some(Some(board_time))) = (
            doc.session().http_write_view().conflict_mtime_ns,
            canvas.session().http_write_view().conflict_mtime_ns,
        ) else {
            panic!("fixture: both sessions are in conflict over a present file");
        };
        // What each page was shown when the person chose.
        let doc_shown = read_names_disk_side(&state, "n.md").await;
        let board_shown = read_names_disk_side(&state, "b.excalidraw").await;

        workspace.write_text("n.md", "later\n").unwrap();
        workspace.write_text("b.excalidraw", &theirs_board).unwrap();
        set_file_time(&state, root.path(), "n.md", doc_time);
        set_file_time(&state, root.path(), "b.excalidraw", board_time);
        watcher_reports(&state, &["n.md", "b.excalidraw"]).await;
        let told = (heard(&mut doc_frames), heard(&mut board_frames));

        let doc_version = doc.session().http_read_view().authority_version;
        let board_version = canvas.session().http_read_view().authority_version;
        let overwrite = |body: Value| {
            let state = state.clone();
            async move {
                let response = resolve_with(&state, body).await;
                (response.status(), body_json(response).await)
            }
        };
        let chosen_before = (
            overwrite(overwrite_over_side("n.md", doc_version, &doc_shown)).await,
            overwrite(overwrite_over_side(
                "b.excalidraw",
                board_version,
                &board_shown,
            ))
            .await,
        );
        let files = || {
            (
                std::fs::read_to_string(root.path().join("n.md")).unwrap(),
                board_elements(&std::fs::read_to_string(root.path().join("b.excalidraw")).unwrap()),
            )
        };
        let after_refusal = (
            files(),
            doc.session().authority_view().0,
            scene_ids(&canvas),
            doc.session().http_read_view().disk_conflicted,
            canvas.session().http_read_view().disk_conflicted,
        );
        let doc_now = read_names_disk_side(&state, "n.md").await;
        let board_now = read_names_disk_side(&state, "b.excalidraw").await;
        let chosen_after = (
            overwrite(overwrite_over_side("n.md", doc_version, &doc_now))
                .await
                .0,
            overwrite(overwrite_over_side(
                "b.excalidraw",
                board_version,
                &board_now,
            ))
            .await
            .0,
        );
        // Once both conflicts are resolved, an Overwrite naming a side, at
        // the version each session holds now, finds no conflict of that name.
        let by_name_alone = |path: &str, version: u64, side: &(Option<Value>, Option<Value>)| {
            json!({
                "path": path,
                "action": "overwrite",
                "authority_version": version,
                "disk_side": side.1.clone().unwrap_or(Value::Null),
            })
        };
        let after_resolved = (
            overwrite(by_name_alone(
                "n.md",
                doc.session().http_read_view().authority_version,
                &doc_now,
            ))
            .await,
            overwrite(by_name_alone(
                "b.excalidraw",
                canvas.session().http_read_view().authority_version,
                &board_now,
            ))
            .await,
        );
        let name = |side: &(Option<Value>, Option<Value>)| {
            side.1.as_ref().and_then(Value::as_str).map(str::to_string)
        };
        let refused = |kind: &str| {
            (
                StatusCode::CONFLICT,
                json!({
                    "error": format!(
                        "the {kind} changed since this choice was asked; nothing was resolved"
                    ),
                    "code": "stale_resolution",
                }),
            )
        };
        let taken_in = |ns: i64, now: &(Option<Value>, Option<Value>)| {
            vec![json!({
                "type": "conflict",
                "active": true,
                "disk_mtime_ns": ns.to_string(),
                "disk_side": now.1.clone().unwrap_or(Value::Null),
            })]
        };
        assert_eq!(
            (
                chosen_before,
                after_refusal,
                told,
                (doc_now.0.clone(), board_now.0.clone()),
                [&doc_shown, &doc_now, &board_shown, &board_now].map(|side| name(side).is_some()),
                (
                    name(&doc_shown) != name(&doc_now),
                    name(&board_shown) != name(&board_now)
                ),
                chosen_after,
                after_resolved,
                files(),
            ),
            (
                (refused("document"), refused("drawing")),
                (
                    ("later\n".to_string(), vec![("z".to_string(), 1)]),
                    "mine\n".to_string(),
                    vec!["x".to_string()],
                    true,
                    true,
                ),
                (
                    taken_in(doc_time, &doc_now),
                    taken_in(board_time, &board_now)
                ),
                (
                    Some(json!(doc_time.to_string())),
                    Some(json!(board_time.to_string()))
                ),
                [true; 4],
                (true, true),
                (StatusCode::OK, StatusCode::OK),
                (refused("document"), refused("drawing")),
                ("mine\n".to_string(), vec![("x".to_string(), 2)]),
            ),
            "(the document's and the drawing's Overwrite naming the side each page was shown, \
             (the files, the document's text, the drawing's elements, both conflicts), what \
             each page heard once the change held, the time a read names now, whether the read \
             named a side (document before and now, drawing before and now), whether the side \
             named now is another, each Overwrite naming the side named now, each Overwrite \
             naming that side by its name alone once resolved, the files after)"
        );
    }

    /// A page learns a conflict's disk side by its name as well as its time,
    /// from every answer that tells it of the conflict, and the name moves
    /// whenever the side's bytes or its time do. Over a present file and over
    /// a gone one, for a document and a drawing, a read names the side as
    /// `conflict_disk_side`, a string, beside `conflict_disk_mtime_ns`, and so
    /// do the snapshot a page gets at its attach, the meta of a streamed read
    /// and the 409 a classic write meets; a document page's resume restates
    /// the conflict in a `conflict` frame naming it as `disk_side`. Another
    /// program then touches each present file, which keeps its bytes at a
    /// later time: each page hears a `conflict` frame naming the later time
    /// and another `disk_side`, the one a read names. A session in no
    /// conflict names no side.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn every_answer_that_tells_a_page_of_a_conflict_names_its_disk_side_by_name() {
        const LATER: i64 = 1_700_000_000_000_000_555;
        type Named = (Option<Value>, Option<Value>);
        let names = |answer: &Value, time: &str, side: &str| -> Named {
            (answer.get(time).cloned(), answer.get(side).cloned())
        };
        let mut outcomes = Vec::new();
        let mut expected = Vec::new();
        for gone in [false, true] {
            let (_cfg, root, state) = divert_app();
            let workspace = state.try_workspace().unwrap();
            let (doc, canvas) = if gone {
                conflicted_over_removal(&state, root.path()).await
            } else {
                conflicted_note_and_board(&state).await
            };
            let doc_read = read_names_disk_side(&state, "n.md").await;
            let board_read = read_names_disk_side(&state, "b.excalidraw").await;
            let mut doc_page = state
                .doc_sessions
                .attach(&workspace, "n.md", "win-2", None)
                .await
                .unwrap();
            let mut board_page = state
                .scene_sessions
                .attach(&workspace, "b.excalidraw", "win-2")
                .await
                .unwrap();
            let mut doc_frames = doc_page.take_frames();
            let mut board_frames = board_page.take_frames();
            let snapshot = |frames: Vec<Value>| {
                frames
                    .into_iter()
                    .find(|frame| frame["type"] == "snapshot")
                    .map(|frame| names(&frame, "conflict_disk_mtime_ns", "conflict_disk_side"))
            };
            let snapshots = (
                snapshot(heard(&mut doc_frames)),
                snapshot(heard(&mut board_frames)),
            );
            let streamed = |path: &'static str| {
                let state = state.clone();
                async move {
                    let (status, meta) =
                        http(&state, "GET", &format!("/api/fs/{path}?stream=1"), "").await;
                    assert_eq!(
                        (status, meta["type"].clone()),
                        (StatusCode::OK, json!("meta")),
                        "fixture: the streamed read of {path} opens with its meta: {meta}"
                    );
                    names(&meta, "conflict_disk_mtime_ns", "conflict_disk_side")
                }
            };
            let streams = (streamed("n.md").await, streamed("b.excalidraw").await);
            let doc_put = raw_put(
                State(state.clone()),
                AxumPath("n.md".into()),
                "page\n".into(),
                None,
                None,
                Some(doc.session().http_write_view().authority_version),
            )
            .await;
            let board_put = raw_put(
                State(state.clone()),
                AxumPath("b.excalidraw".into()),
                scene_body(json!([])),
                None,
                None,
                Some(canvas.session().http_write_view().authority_version),
            )
            .await;
            let refusal = |response: axum::response::Response| async move {
                assert_eq!(response.status(), StatusCode::CONFLICT, "fixture: refused");
                let body = body_json(response).await;
                names(&body, "conflict_disk_mtime_ns", "conflict_disk_side")
            };
            let refusals = (refusal(doc_put).await, refusal(board_put).await);
            let epoch = doc.session().epoch().to_string();
            let mut resumed = state
                .doc_sessions
                .attach(
                    &workspace,
                    "n.md",
                    "win-3",
                    Some(crate::doc_sessions::Resume {
                        version: doc.session().http_read_view().authority_version,
                        epoch: Some(&epoch),
                    }),
                )
                .await
                .unwrap();
            let restated = heard(&mut resumed.take_frames())
                .into_iter()
                .find(|frame| frame["type"] == "conflict")
                .map(|frame| names(&frame, "disk_mtime_ns", "disk_side"));
            let touched = if gone {
                None
            } else {
                let _ = (heard(&mut doc_frames), heard(&mut board_frames));
                set_file_time(&state, root.path(), "n.md", LATER);
                set_file_time(&state, root.path(), "b.excalidraw", LATER);
                watcher_saw(&state, &["n.md", "b.excalidraw"]).await;
                let told = (heard(&mut doc_frames), heard(&mut board_frames));
                let now = (
                    read_names_disk_side(&state, "n.md").await,
                    read_names_disk_side(&state, "b.excalidraw").await,
                );
                Some((
                    told,
                    (now.0 .0.clone(), now.1 .0.clone()),
                    (now.0 .1 != doc_read.1, now.1 .1 != board_read.1),
                    now,
                ))
            };
            let is_named = |side: &Named| side.1.as_ref().is_some_and(Value::is_string);
            let touched_expected = touched.as_ref().map(|(_, _, _, now)| {
                let frame = |side: &Named| {
                    vec![json!({
                        "type": "conflict",
                        "active": true,
                        "disk_mtime_ns": LATER.to_string(),
                        "disk_side": side.1.clone().unwrap_or(Value::Null),
                    })]
                };
                (
                    (frame(&now.0), frame(&now.1)),
                    (
                        Some(json!(LATER.to_string())),
                        Some(json!(LATER.to_string())),
                    ),
                    (true, true),
                    now.clone(),
                )
            });
            outcomes.push((
                gone,
                (is_named(&doc_read), is_named(&board_read)),
                snapshots,
                streams,
                refusals,
                restated,
                touched,
            ));
            expected.push((
                gone,
                (true, true),
                (Some(doc_read.clone()), Some(board_read.clone())),
                (doc_read.clone(), board_read.clone()),
                (doc_read.clone(), board_read.clone()),
                // A gone side's frame leaves its time out.
                Some((
                    doc_read.0.clone().filter(|time| !time.is_null()),
                    doc_read.1.clone(),
                )),
                touched_expected,
            ));
        }
        let (_cfg, _root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("c.md", "clean\n").unwrap();
        let mut clean = state
            .doc_sessions
            .attach(&workspace, "c.md", "win-1", None)
            .await
            .unwrap();
        let clean_snapshot = heard(&mut clean.take_frames())
            .into_iter()
            .find(|frame| frame["type"] == "snapshot")
            .map(|frame| names(&frame, "conflict_disk_mtime_ns", "conflict_disk_side"));
        let clean_read = read_names_disk_side(&state, "c.md").await;
        assert_eq!(
            (outcomes, clean_snapshot, clean_read),
            (expected, Some((None, None)), (None, None)),
            "((the disk side was a gone file, whether a read of the document and of the \
             drawing names a side, what a page's snapshot of each names (time, side), the \
             streamed read's meta, the classic write's 409, the document's resume's conflict \
             frame, (what the pages heard once the files were touched, the time a read names, \
             whether its side is another, the read)), what a clean session's snapshot names, \
             its read)"
        );
    }

    /// A document's Overwrite whose write fails tells its pages the conflict
    /// it holds again by the disk side's name as well as its time. Another
    /// program writes the file between the overwrite's look and its write
    /// and puts the file's time back: the write takes nothing, the overwrite
    /// answers 409, and the page hears the conflict end and then start again
    /// over the side it held, named as a read named it before the overwrite
    /// and names it still.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_documents_overwrite_that_fails_names_the_side_its_conflict_holds_again() {
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        let (doc, _canvas) = conflicted_note_and_board(&state).await;
        let mut page = state
            .doc_sessions
            .attach(&workspace, "n.md", "win-2", None)
            .await
            .unwrap();
        let mut frames = page.take_frames();
        let _ = heard(&mut frames);
        let shown = read_names_disk_side(&state, "n.md").await;
        let view = doc.session().http_write_view();
        let Some(Some(time)) = view.conflict_mtime_ns else {
            panic!("fixture: n.md is in conflict over a present file");
        };
        let (entered_tx, entered) = tokio::sync::oneshot::channel();
        let (release, release_rx) = tokio::sync::oneshot::channel();
        doc.session()
            .test_hold_next_write(crate::doc_sessions::RecordGate {
                entered: entered_tx,
                release: release_rx,
            });
        let resolving = tokio::spawn({
            let state = state.clone();
            let body = overwrite_over_side("n.md", view.authority_version, &shown);
            async move { resolve_with(&state, body).await }
        });
        tokio::time::timeout(std::time::Duration::from_secs(10), entered)
            .await
            .expect("the overwrite's write reaches its gate")
            .expect("the gate says so");
        workspace.write_text("n.md", "later\n").unwrap();
        set_file_time(&state, root.path(), "n.md", time);
        release.send(()).unwrap();
        let answer = tokio::time::timeout(std::time::Duration::from_secs(10), resolving)
            .await
            .expect("the overwrite answers")
            .unwrap();
        let conflict_frames: Vec<Value> = heard(&mut frames)
            .into_iter()
            .filter(|frame| frame["type"] == "conflict")
            .collect();
        assert_eq!(
            (
                answer.status(),
                conflict_frames,
                read_names_disk_side(&state, "n.md").await,
                shown.1.as_ref().is_some_and(Value::is_string),
            ),
            (
                StatusCode::CONFLICT,
                vec![
                    json!({"type": "conflict", "active": false, "disk_mtime_ns": time.to_string()}),
                    json!({
                        "type": "conflict",
                        "active": true,
                        "disk_mtime_ns": time.to_string(),
                        "disk_side": shown.1.clone().unwrap_or(Value::Null),
                    }),
                ],
                shown.clone(),
                true,
            ),
            "(the overwrite's answer, the conflict frames the page heard, what a read names \
             now, whether the read named a side before)"
        );
    }

    /// A conflict over a file that turned unreadable as text can still be
    /// resolved. Another program rewrites the file of a conflicted document
    /// and of a conflicted drawing with bytes that are not UTF-8, at another
    /// time or putting the conflict's time back. The watcher's first report
    /// takes nothing in: the pages hear nothing and a read names the side
    /// they were shown. Once the file has held steady past the corroboration
    /// window, each conflict takes it in as its disk side, and its pages hear
    /// a `conflict` frame naming the file's time and a new `disk_side`, which
    /// a read names too. A Reload then answers 409, as over any file it
    /// cannot read, and keeps the conflict, the session's text and the file.
    /// An Overwrite naming the side the pages were told lands: the session's
    /// text replaces the unreadable file.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_conflict_over_a_file_that_turned_unreadable_takes_it_in_and_can_be_resolved() {
        const LATER: i64 = 1_700_000_000_000_000_777;
        const DOC_BYTES: &[u8] = b"\xff\xfe not text\n";
        const BOARD_BYTES: &[u8] = b"{\"type\":\"excalidraw\",\"elements\":[\xff]}";
        type Named = (Option<Value>, Option<Value>);
        for put_time_back in [false, true] {
            let (_cfg, root, state) = divert_app();
            let workspace = state.try_workspace().unwrap();
            let (doc, canvas) = conflicted_note_and_board(&state).await;
            let mut doc_page = state
                .doc_sessions
                .attach(&workspace, "n.md", "win-2", None)
                .await
                .unwrap();
            let mut board_page = state
                .scene_sessions
                .attach(&workspace, "b.excalidraw", "win-2")
                .await
                .unwrap();
            let mut doc_frames = doc_page.take_frames();
            let mut board_frames = board_page.take_frames();
            let _ = (heard(&mut doc_frames), heard(&mut board_frames));
            let (Some(Some(doc_time)), Some(Some(board_time))) = (
                doc.session().http_write_view().conflict_mtime_ns,
                canvas.session().http_write_view().conflict_mtime_ns,
            ) else {
                panic!("fixture: both sessions are in conflict over a present file");
            };
            let doc_shown = read_names_disk_side(&state, "n.md").await;
            let board_shown = read_names_disk_side(&state, "b.excalidraw").await;

            std::fs::write(root.path().join("n.md"), DOC_BYTES).unwrap();
            std::fs::write(root.path().join("b.excalidraw"), BOARD_BYTES).unwrap();
            let (doc_at, board_at) = if put_time_back {
                (doc_time, board_time)
            } else {
                (LATER, LATER)
            };
            set_file_time(&state, root.path(), "n.md", doc_at);
            set_file_time(&state, root.path(), "b.excalidraw", board_at);
            assert!(
                workspace.read_text_with_stat("n.md").is_err()
                    && workspace.read_text_with_stat("b.excalidraw").is_err(),
                "fixture: neither file reads as text"
            );

            watcher_saw(&state, &["n.md", "b.excalidraw"]).await;
            let at_first_report = (
                heard(&mut doc_frames),
                heard(&mut board_frames),
                read_names_disk_side(&state, "n.md").await == doc_shown,
                read_names_disk_side(&state, "b.excalidraw").await == board_shown,
            );
            watcher_reports(&state, &["n.md", "b.excalidraw"]).await;
            let told = (heard(&mut doc_frames), heard(&mut board_frames));
            let doc_now = read_names_disk_side(&state, "n.md").await;
            let board_now = read_names_disk_side(&state, "b.excalidraw").await;

            let doc_version = doc.session().http_read_view().authority_version;
            let board_version = canvas.session().http_read_view().authority_version;
            let ask = |body: Value| {
                let state = state.clone();
                async move {
                    let response = resolve_with(&state, body).await;
                    (response.status(), body_json(response).await)
                }
            };
            let reload = |path: &str, version: u64| json!({ "path": path, "action": "reload", "authority_version": version });
            let reloads = (
                ask(reload("n.md", doc_version)).await,
                ask(reload("b.excalidraw", board_version)).await,
            );
            let after_reload = (
                std::fs::read(root.path().join("n.md")).unwrap(),
                std::fs::read(root.path().join("b.excalidraw")).unwrap(),
                doc.session().authority_view().0,
                scene_ids(&canvas),
                doc.session().http_read_view().disk_conflicted,
                canvas.session().http_read_view().disk_conflicted,
                read_names_disk_side(&state, "n.md").await == doc_now,
                read_names_disk_side(&state, "b.excalidraw").await == board_now,
            );
            let overwrites = (
                ask(overwrite_over_side("n.md", doc_version, &doc_now))
                    .await
                    .0,
                ask(overwrite_over_side(
                    "b.excalidraw",
                    board_version,
                    &board_now,
                ))
                .await
                .0,
            );
            // Bytes, and the drawing's elements only where it reads as text, so
            // a file the Overwrite left unreadable is a finding, not a panic.
            let after_overwrite = (
                std::fs::read(root.path().join("n.md")).unwrap(),
                String::from_utf8(std::fs::read(root.path().join("b.excalidraw")).unwrap())
                    .ok()
                    .map(|board| board_elements(&board)),
                doc.session().http_read_view().disk_conflicted,
                canvas.session().http_read_view().disk_conflicted,
            );

            let name = |side: &Named| side.1.as_ref().and_then(Value::as_str).map(str::to_string);
            let taken_in = |ns: i64, now: &Named| {
                vec![json!({
                    "type": "conflict",
                    "active": true,
                    "disk_mtime_ns": ns.to_string(),
                    "disk_side": now.1.clone().unwrap_or(Value::Null),
                })]
            };
            let failed = |kind: &str| {
                (
                    StatusCode::CONFLICT,
                    json!({ "error": format!("{kind} session conflict could not be resolved") }),
                )
            };
            assert_eq!(
                (
                    at_first_report,
                    told,
                    (doc_now.0.clone(), board_now.0.clone()),
                    [&doc_shown, &doc_now, &board_shown, &board_now]
                        .map(|side| name(side).is_some()),
                    (
                        name(&doc_shown) != name(&doc_now),
                        name(&board_shown) != name(&board_now),
                    ),
                    reloads,
                    after_reload,
                    overwrites,
                    after_overwrite,
                ),
                (
                    (Vec::new(), Vec::new(), true, true),
                    (taken_in(doc_at, &doc_now), taken_in(board_at, &board_now)),
                    (
                        Some(json!(doc_at.to_string())),
                        Some(json!(board_at.to_string())),
                    ),
                    [true; 4],
                    (true, true),
                    (failed("document"), failed("scene")),
                    (
                        DOC_BYTES.to_vec(),
                        BOARD_BYTES.to_vec(),
                        "mine\n".to_string(),
                        vec!["x".to_string()],
                        true,
                        true,
                        true,
                        true,
                    ),
                    (StatusCode::OK, StatusCode::OK),
                    (
                        b"mine\n".to_vec(),
                        Some(vec![("x".to_string(), 2)]),
                        false,
                        false,
                    ),
                ),
                "the time put back: {put_time_back}; ((what the document's and the drawing's \
                 pages heard at the first report, whether each read named the side shown then), \
                 what each page heard once the file held, the time a read names now, whether \
                 the read named a side (document before and now, drawing before and now), \
                 whether the side named now is another, each Reload's answer, (the files, the \
                 document's text, the drawing's elements, both conflicts, whether each read \
                 names the same side) after the Reloads, each Overwrite naming the side named \
                 now, (the files, both conflicts) after the Overwrites)"
            );
        }
    }

    /// Reload from disk works in every state of a document session, and
    /// discards what the session holds unwritten. Asked over a version the
    /// session has passed since (a page that gave up on its request and
    /// typed on, or another window that typed after the click), it is
    /// refused and discards nothing: the later text stays in the session,
    /// whether the file is there or gone. Over the version it holds, the
    /// reload takes the disk.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reload_from_disk_asked_over_a_passed_version_discards_nothing() {
        for gone in [false, true] {
            let (_cfg, root, state) = divert_app();
            let workspace = state.try_workspace().unwrap();
            workspace.write_text("n.md", "one\n").unwrap();
            let mut doc = state
                .doc_sessions
                .attach(&workspace, "n.md", "win-1", None)
                .await
                .unwrap();
            let _ = doc.take_frames();
            doc.session().apply_replace("$test", "one\nmine\n").unwrap();
            let seen = doc.session().http_read_view();
            doc.session()
                .apply_replace("$test", "one\nmine\nlater\n")
                .unwrap();
            if gone {
                std::fs::remove_file(root.path().join("n.md")).unwrap();
            }
            let answer = resolve_over(
                &state,
                "n.md",
                "reload",
                seen.authority_version,
                seen.epoch.as_deref(),
            )
            .await;
            assert_eq!(
                answer.status(),
                StatusCode::CONFLICT,
                "a reload over a passed version (file gone: {gone})"
            );
            assert_eq!(body_json(answer).await["code"], json!("stale_resolution"));
            assert_eq!(
                (doc.session().authority_view().0, doc.session().is_removed()),
                ("one\nmine\nlater\n".to_string(), false),
                "(the session's text, removed) after a refused reload (file gone: {gone})"
            );
            let now = doc.session().http_read_view();
            let answer = resolve_over(
                &state,
                "n.md",
                "reload",
                now.authority_version,
                now.epoch.as_deref(),
            )
            .await;
            if gone {
                assert_eq!(answer.status(), StatusCode::NOT_FOUND);
                assert!(doc.session().is_removed());
            } else {
                assert_eq!(answer.status(), StatusCode::OK);
                assert_eq!(doc.session().authority_view().0, "one\n");
            }
        }
    }

    #[tokio::test]
    async fn get_divert_serves_the_scene_file_form_under_the_session_token() {
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace
            .write_text("b.excalidraw", &scene_body(json!([elem("x", 1, 1, "a1")])))
            .unwrap();
        let mut handle = state
            .scene_sessions
            .attach(&workspace, "b.excalidraw", "win-1")
            .await
            .unwrap();
        let _frames = handle.take_frames();
        // Live push, not yet flushed: authority and disk now differ.
        handle
            .push(vec![elem("y", 1, 1, "a2")], None, None)
            .unwrap();
        let token = handle.session().token().expect("seeded token");
        let authority_version = handle.session().http_read_view().authority_version;

        let resp = api_read_file(
            State(state.clone()),
            AxumPath("b.excalidraw".to_string()),
            Query(ReadFileQuery {
                download: None,
                stream: None,
                root: None,

                draft_id: None,
            }),
            HeaderMap::new(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let v = body_json(resp).await;
        assert_eq!(v["mtime_ns"], token.to_string());
        assert_eq!(v["authority_version"], authority_version);
        assert_eq!(v["disk_conflicted"], false);
        let content: Value = serde_json::from_str(v["content"].as_str().unwrap()).unwrap();
        let ids: Vec<&str> = content["elements"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["x", "y"], "authority file form, not the disk bytes");

        // Disk still holds only x: reads never touch it while attached.
        let on_disk: Value = serde_json::from_str(
            &std::fs::read_to_string(root.path().join("b.excalidraw")).unwrap(),
        )
        .unwrap();
        assert_eq!(on_disk["elements"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn put_divert_cas_replace_and_bad_body() {
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace
            .write_text("b.excalidraw", &scene_body(json!([elem("x", 5, 10, "a1")])))
            .unwrap();
        let mut handle = state
            .scene_sessions
            .attach(&workspace, "b.excalidraw", "win-1")
            .await
            .unwrap();
        let mut frames = handle.take_frames();
        let session = handle.session().clone();
        let token0 = session.token().expect("seeded token");
        let authority_version0 = session.http_write_view().authority_version;
        while frames.try_recv().is_ok() {}

        // Wrong ns token: 409 carrying the SESSION token, nothing
        // applied anywhere.
        let resp = api_write_file(
            State(state.clone()),
            AxumPath("b.excalidraw".into()),
            Json(WriteBody {
                content: scene_body(json!([])),
                expected_mtime: None,
                expected_mtime_ns: Some((token0 + 1).to_string()),
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let v = body_json(resp).await;
        assert_eq!(v["current_mtime_ns"], token0.to_string());

        // A body that is not a scene against the live session: 400,
        // session untouched, nothing fanned.
        let resp = api_write_file(
            State(state.clone()),
            AxumPath("b.excalidraw".into()),
            Json(WriteBody {
                content: "{not a scene".into(),
                expected_mtime: None,
                expected_mtime_ns: Some(token0.to_string()),
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert!(frames.try_recv().is_err(), "nothing fanned");

        // Correct token: 200, the hand-edit fans live with a bumped
        // version, the disk flushes, and the reply carries the
        // post-flush session token.
        let mut edited = elem("x", 5, 10, "a1");
        edited
            .as_object_mut()
            .unwrap()
            .insert("angle".into(), json!(30));
        let resp = api_write_file(
            State(state.clone()),
            AxumPath("b.excalidraw".into()),
            Json(WriteBody {
                content: scene_body(json!([edited])),
                expected_mtime: None,
                expected_mtime_ns: Some(token0.to_string()),
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let v = body_json(resp).await;
        let token1 = session.token().expect("post-flush token");
        assert_eq!(v["mtime_ns"], token1.to_string());
        assert_eq!(
            workspace.stat("b.excalidraw").unwrap().mtime_ns,
            Some(token1)
        );
        let authority_version1 = session.http_write_view().authority_version;
        assert!(authority_version1 > authority_version0);
        assert_eq!(v["authority_version"], authority_version1);
        let fanned: Value = serde_json::from_str(&frames.try_recv().unwrap()).unwrap();
        assert_eq!(fanned["type"], "update");
        assert_eq!(fanned["version"], authority_version1);
        assert_eq!(
            fanned["elements"][0]["version"], 6,
            "replace bumps past the stored version"
        );
        let flush: Value = serde_json::from_str(&frames.try_recv().unwrap()).unwrap();
        assert_eq!(flush["type"], "flush");
        let on_disk: Value = serde_json::from_str(
            &std::fs::read_to_string(root.path().join("b.excalidraw")).unwrap(),
        )
        .unwrap();
        assert_eq!(on_disk["elements"][0]["angle"], 30);
    }

    #[tokio::test]
    async fn put_divert_rejects_stale_scene_authority_with_matching_disk_token() {
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        let baseline = scene_body(json!([elem("x", 1, 1, "a1")]));
        workspace.write_text("b.excalidraw", &baseline).unwrap();
        let handle = state
            .scene_sessions
            .attach(&workspace, "b.excalidraw", "win-1")
            .await
            .unwrap();
        let session = handle.session().clone();
        let open = session.http_read_view();
        let token = open.disk_mtime_ns.expect("open-time disk token");
        let on_disk = std::fs::read_to_string(root.path().join("b.excalidraw")).unwrap();

        session
            .apply_replace(&scene_body(json!([
                elem("x", 1, 1, "a1"),
                elem("y", 1, 2, "a2")
            ])))
            .unwrap();
        let current = session.http_read_view();
        assert!(current.authority_version > open.authority_version);
        assert_eq!(current.disk_mtime_ns, Some(token));
        assert_eq!(
            std::fs::read_to_string(root.path().join("b.excalidraw")).unwrap(),
            on_disk
        );

        let resp = raw_put(
            State(state),
            AxumPath("b.excalidraw".into()),
            scene_body(json!([elem("z", 1, 3, "a3")])),
            None,
            Some(token.to_string()),
            Some(open.authority_version),
        )
        .await;
        let retained = session.http_read_view();
        assert_eq!(
            retained.content, current.content,
            "stale PUT replaced scene authority"
        );
        assert_eq!(
            std::fs::read_to_string(root.path().join("b.excalidraw")).unwrap(),
            on_disk,
            "stale PUT replaced disk content"
        );
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let body = body_json(resp).await;
        assert_eq!(body["current_mtime_ns"], token.to_string());
        assert_eq!(body["current_authority_version"], current.authority_version);
        assert_eq!(retained.authority_version, current.authority_version);
        assert_eq!(retained.disk_mtime_ns, Some(token));
    }

    /// A drawing session answers no id, and one a write names is compared
    /// with nothing: its version and its token decide alone.
    #[tokio::test]
    async fn epoch_is_neither_answered_nor_compared_by_a_drawing_session() {
        let (_cfg, _root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace
            .write_text("b.excalidraw", &scene_body(json!([elem("x", 1, 1, "a1")])))
            .unwrap();
        let handle = state
            .scene_sessions
            .attach(&workspace, "b.excalidraw", "win-1")
            .await
            .unwrap();
        let open = handle.session().http_read_view();
        let token = open.disk_mtime_ns.expect("open-time disk token");

        let (status, read) = http(&state, "GET", "/api/fs/b.excalidraw", "").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(read["authority_version"], open.authority_version, "{read}");
        assert!(read.get("authority_epoch").is_none(), "{read}");
        let (_, meta) = http(&state, "GET", "/api/fs/b.excalidraw?stream=1", "").await;
        assert_eq!(meta["type"], "meta", "{meta}");
        assert!(meta.get("authority_epoch").is_none(), "{meta}");

        let uri = format!(
            "/api/fs/b.excalidraw?expected_mtime_ns={token}&authority_version={}\
             &authority_epoch=00000000000000000000000000000000",
            open.authority_version
        );
        let (status, written) = http(
            &state,
            "PUT",
            &uri,
            &scene_body(json!([elem("z", 1, 3, "a3")])),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{written}");
        assert!(written.get("authority_epoch").is_none(), "{written}");
        let (status, refused) = http(
            &state,
            "PUT",
            &uri,
            &scene_body(json!([elem("q", 1, 4, "a4")])),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "the version is stale now");
        assert!(
            refused.get("current_authority_epoch").is_none(),
            "{refused}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn put_divert_answers_503_when_the_forced_scene_flush_fails() {
        use std::os::unix::fs::PermissionsExt;

        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            let (_cfg, root, state) = divert_app();
            let workspace = state.try_workspace().unwrap();
            let baseline = scene_body(json!([elem("x", 1, 1, "a1")]));
            workspace.write_text("b.excalidraw", &baseline).unwrap();
            let mut handle = state
                .scene_sessions
                .attach(&workspace, "b.excalidraw", "win-1")
                .await
                .unwrap();
            let _frames = handle.take_frames();
            let session = handle.session().clone();
            let token0 = session.token().expect("seeded token");
            let mut edited = elem("x", 2, 2, "a1");
            edited["angle"] = json!(30);

            // The workspace preflight rejects read-only parents even for root.
            let permissions = std::fs::metadata(root.path()).unwrap().permissions();
            std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
            let resp = api_write_file(
                State(state.clone()),
                AxumPath("b.excalidraw".into()),
                Json(WriteBody {
                    content: scene_body(json!([edited])),
                    expected_mtime: None,
                    expected_mtime_ns: Some(token0.to_string()),
                }),
            )
            .await;
            std::fs::set_permissions(root.path(), permissions).unwrap();

            assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(
                body_json(resp).await["error"],
                "scene session accepted the write but the disk flush failed; retry"
            );
            let authority = session.authority_view().0;
            let value: Value = serde_json::from_str(&authority).unwrap();
            assert_eq!(value["elements"][0]["angle"], 30);
            assert_eq!(workspace.read_text("b.excalidraw").unwrap(), baseline);
            let resp = api_write_file(
                State(state.clone()),
                AxumPath("b.excalidraw".into()),
                Json(WriteBody {
                    content: authority,
                    expected_mtime: None,
                    expected_mtime_ns: None,
                }),
            )
            .await;
            assert_eq!(resp.status(), StatusCode::OK);
            let disk: Value =
                serde_json::from_str(&workspace.read_text("b.excalidraw").unwrap()).unwrap();
            assert_eq!(disk["elements"][0]["angle"], 30);
        })
        .await
        .expect("scene flush refusal and retry finish within the bound");
    }

    #[tokio::test]
    async fn put_divert_refuses_conflicted_scene_without_dropping_body() {
        let (_cfg, _root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        let mut baseline = elem("x", 1, 1, "a1");
        baseline["angle"] = json!(0);
        workspace
            .write_text("b.excalidraw", &scene_body(json!([baseline])))
            .unwrap();
        let mut handle = state
            .scene_sessions
            .attach(&workspace, "b.excalidraw", "win-1")
            .await
            .unwrap();
        let mut frames = handle.take_frames();
        let session = handle.session().clone();

        let mut local = elem("x", 2, 2, "a1");
        local["angle"] = json!(20);
        handle.push(vec![local], None, None).unwrap();
        while frames.try_recv().is_ok() {}

        let mut disk = elem("x", 2, 3, "a1");
        disk["angle"] = json!(30);
        let disk_text = scene_body(json!([disk]));
        workspace.write_text("b.excalidraw", &disk_text).unwrap();
        let stat = workspace.stat("b.excalidraw").unwrap();
        session.test_force_conflict(disk_text.clone(), &stat);
        let authority = session.authority_view().0;
        let conflict_token = stat.mtime_ns.expect("conflicting disk token");

        let resp = api_write_file(
            State(state.clone()),
            AxumPath("b.excalidraw".into()),
            Json(WriteBody {
                content: authority.clone(),
                expected_mtime: None,
                expected_mtime_ns: None,
            }),
        )
        .await;

        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let body = body_json(resp).await;
        assert_eq!(body["current_mtime_ns"], conflict_token.to_string());
        assert_eq!(session.authority_view().0, authority);
        assert_eq!(workspace.read_text("b.excalidraw").unwrap(), disk_text);
        assert!(frames.try_recv().is_err(), "conflicted PUT must not fan");
    }

    #[tokio::test]
    async fn conflict_resolution_route_reloads_and_overwrites_scene_authority() {
        let (_cfg, _root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        let mut baseline = elem("x", 1, 1, "a1");
        baseline["angle"] = json!(0);
        workspace
            .write_text("resolve.excalidraw", &scene_body(json!([baseline])))
            .unwrap();
        let handle = state
            .scene_sessions
            .attach(&workspace, "resolve.excalidraw", "win-1")
            .await
            .unwrap();
        let session = handle.session().clone();

        let mut local = elem("x", 2, 2, "a1");
        local["angle"] = json!(20);
        handle.push(vec![local], None, None).unwrap();
        let mut disk = elem("x", 2, 3, "a1");
        disk["angle"] = json!(30);
        let disk_text = scene_body(json!([disk]));
        workspace
            .write_text("resolve.excalidraw", &disk_text)
            .unwrap();
        let stat = workspace.stat("resolve.excalidraw").unwrap();
        session.test_force_conflict(disk_text, &stat);

        let response = crate::router(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/session-conflicts/resolve")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"path":"resolve.excalidraw","action":"reload"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        let reloaded: Value = serde_json::from_str(body["content"].as_str().unwrap()).unwrap();
        assert_eq!(reloaded["elements"][0]["angle"], 30);
        assert_eq!(body["disk_conflicted"], false);

        let mut authority = elem("x", 4, 4, "a1");
        authority["angle"] = json!(40);
        handle.push(vec![authority], None, None).unwrap();
        let mut disk = elem("x", 4, 5, "a1");
        disk["angle"] = json!(50);
        let disk_text = scene_body(json!([disk]));
        workspace
            .write_text("resolve.excalidraw", &disk_text)
            .unwrap();
        let stat = workspace.stat("resolve.excalidraw").unwrap();
        session.test_force_conflict(disk_text, &stat);

        let response = crate::router(state)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/session-conflicts/resolve")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"path":"resolve.excalidraw","action":"overwrite"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        let resolved: Value = serde_json::from_str(body["content"].as_str().unwrap()).unwrap();
        assert_eq!(resolved["elements"][0]["angle"], 40);
        let persisted: Value =
            serde_json::from_str(&workspace.read_text("resolve.excalidraw").unwrap()).unwrap();
        assert_eq!(persisted["elements"][0]["angle"], 40);
    }

    /// The same refusal ahead of the scene registry: a body that names the
    /// draft root leaves the session of the user drawing with that spelling
    /// on its own side, and the file on its own.
    #[tokio::test]
    async fn conflict_resolution_route_refuses_a_scene_body_that_names_another_root() {
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        let path = "untitled-1/untitled-1.excalidraw";
        std::fs::create_dir_all(root.path().join("untitled-1")).unwrap();
        let mut baseline = elem("x", 1, 1, "a1");
        baseline["angle"] = json!(0);
        workspace
            .write_text(path, &scene_body(json!([baseline])))
            .unwrap();
        let handle = state
            .scene_sessions
            .attach(&workspace, path, "win-1")
            .await
            .unwrap();
        let session = handle.session().clone();

        let mut local = elem("x", 2, 2, "a1");
        local["angle"] = json!(20);
        handle.push(vec![local], None, None).unwrap();
        let mut disk = elem("x", 2, 3, "a1");
        disk["angle"] = json!(30);
        let disk_text = scene_body(json!([disk]));
        workspace.write_text(path, &disk_text).unwrap();
        let stat = workspace.stat(path).unwrap();
        session.test_force_conflict(disk_text, &stat);

        for action in ["reload", "overwrite"] {
            let body = format!(
                r#"{{"path":"{path}","action":"{action}","root":"draft","draft_id":"d1"}}"#
            );
            let response = crate::router(state.clone())
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/session-conflicts/resolve")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(body.clone()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{body}");
            let held: Value = serde_json::from_str(&session.http_read_view().content).unwrap();
            assert_eq!(
                held["elements"][0]["angle"], 20,
                "{body}: the session of the user drawing was reloaded"
            );
            let persisted: Value =
                serde_json::from_str(&workspace.read_text(path).unwrap()).unwrap();
            assert_eq!(
                persisted["elements"][0]["angle"], 30,
                "{body}: the user drawing was overwritten"
            );
        }
    }

    #[tokio::test]
    async fn put_on_a_removed_state_session_falls_through_to_classic() {
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace
            .write_text("b.excalidraw", &scene_body(json!([elem("x", 1, 1, "a1")])))
            .unwrap();
        let mut handle = state
            .scene_sessions
            .attach(&workspace, "b.excalidraw", "win-1")
            .await
            .unwrap();
        let mut frames = handle.take_frames();
        let session = handle.session().clone();

        std::fs::remove_file(root.path().join("b.excalidraw")).unwrap();
        state
            .scene_sessions
            .reconcile_event(
                &workspace,
                WatchEvent::file(
                    WatchKind::Removed,
                    "b.excalidraw",
                    chan_workspace::WorkspaceGeneration::default(),
                ),
            )
            .await;
        // Absence corroborates across two observations.
        session.test_backdate_pending_removal();
        state.scene_sessions.reconcile_pending(&workspace).await;
        assert_eq!(session.token(), None, "removed state");
        while frames.try_recv().is_ok() {}

        // A PUT there is an explicit re-create intent: the classic
        // disk path recreates the file (the reconciler then folds it
        // back into the session).
        let resp = api_write_file(
            State(state.clone()),
            AxumPath("b.excalidraw".into()),
            Json(WriteBody {
                content: scene_body(json!([elem("z", 1, 1, "a1")])),
                expected_mtime: None,
                expected_mtime_ns: None,
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(
            root.path().join("b.excalidraw").exists(),
            "classic path recreated the file"
        );
    }
}

#[cfg(test)]
mod raw_body_tests {
    use super::*;

    #[tokio::test]
    async fn a_complete_feed_waits_for_its_consumer() {
        let (tx, mut rx) = mpsc::channel(1);
        let (received_tx, received_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let consumer = tokio::task::spawn_blocking(move || {
            let message = rx.blocking_recv();
            let _ = received_tx.send(matches!(message, Some(RequestBodyMessage::Complete)));
            let _ = release_rx.recv();
            42
        });
        let request = feed_body_until_consumed(Body::empty(), tx, consumer);
        tokio::pin!(request);
        let observed = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::select! {
                result = &mut request => (Some(result), false),
                received = received_rx => (None, received.unwrap()),
            }
        })
        .await;
        let _ = release_tx.send(());
        let (early, complete) = observed.expect("fixture: the feed or consumer advances");
        let answered_early = early.is_some();
        let result = match early {
            Some(result) => result,
            None => tokio::time::timeout(std::time::Duration::from_secs(10), request)
                .await
                .expect("released consumer finishes"),
        };
        assert!(!answered_early, "a complete feed still joins its consumer");
        assert!(complete, "the feed delivers its completion marker");
        assert_eq!(result.unwrap(), 42);
    }
}

/// Text safety of the files route beside live document sessions: a classic
/// write is safe to repeat and cannot land behind the live path. A test
/// named `known_defect_...` states what should happen and is ignored, saying
/// what happens instead.
#[cfg(test)]
mod text_safety_tests {
    use std::convert::Infallible;
    use std::sync::Arc;

    use axum::body::{Body, Bytes};
    use axum::extract::State;
    use axum::http::StatusCode;
    use chan_workspace::{WatchEvent, WatchKind, WorkspaceGeneration};
    use futures::SinkExt;
    use serde_json::{json, Value};
    use tokio::sync::mpsc::UnboundedReceiver;

    use super::doc_divert_tests::{divert_app, http};
    use super::WriteFileQuery;
    use crate::doc_sessions::changes::UpdateJson;
    use crate::doc_sessions::{flush_session, DocAttachHandle, DocRegistry, HeldWrite};
    use crate::extract::Path as AxumPath;
    use crate::state::AppState;

    fn update(client: &str, changes: Value) -> UpdateJson {
        UpdateJson {
            client_id: client.into(),
            changes: serde_json::from_value(changes).expect("valid change set"),
        }
    }

    fn drain(frames: &mut UnboundedReceiver<String>) -> Vec<Value> {
        let mut out = Vec::new();
        while let Ok(raw) = frames.try_recv() {
            out.push(serde_json::from_str(&raw).unwrap());
        }
        out
    }

    fn hex(hash: &[u8; 32]) -> String {
        hash.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    /// A page's first attach to `path`: the handle, its frames, and the
    /// snapshot it was answered with.
    async fn attach_page(
        state: &Arc<AppState>,
        path: &str,
        window: &str,
    ) -> (DocAttachHandle, UnboundedReceiver<String>, Value) {
        let workspace = state.try_workspace().unwrap();
        let mut handle = state
            .doc_sessions
            .attach(&workspace, path, window, None)
            .await
            .expect("attach");
        let mut frames = handle.take_frames();
        let snapshot = drain(&mut frames).into_iter().next().expect("a snapshot");
        (handle, frames, snapshot)
    }

    /// A classic write whose body has not arrived: its handler has run up
    /// to the body, past the check for a live session, and waits there.
    async fn stalled_put(
        state: &Arc<AppState>,
        path: &str,
        expected_mtime_ns: Option<String>,
    ) -> (
        tokio::task::JoinHandle<axum::response::Response>,
        futures::channel::mpsc::Sender<Result<Bytes, Infallible>>,
    ) {
        stalled_put_query(
            state,
            path,
            WriteFileQuery {
                expected_mtime_ns,
                ..WriteFileQuery::default()
            },
        )
        .await
    }

    /// [`stalled_put`] with the whole query the write names.
    async fn stalled_put_query(
        state: &Arc<AppState>,
        path: &str,
        query: WriteFileQuery,
    ) -> (
        tokio::task::JoinHandle<axum::response::Response>,
        futures::channel::mpsc::Sender<Result<Bytes, Infallible>>,
    ) {
        let (body, rx) = futures::channel::mpsc::channel::<Result<Bytes, Infallible>>(1);
        let put = tokio::spawn(super::api_write_file(
            State(state.clone()),
            AxumPath(path.to_string()),
            crate::extract::Query(query),
            Body::from_stream(rx),
        ));
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        (put, body)
    }

    async fn finish(
        put: tokio::task::JoinHandle<axum::response::Response>,
        mut body: futures::channel::mpsc::Sender<Result<Bytes, Infallible>>,
        content: &'static str,
    ) -> StatusCode {
        body.send(Ok(Bytes::from_static(content.as_bytes())))
            .await
            .unwrap();
        drop(body);
        put.await.unwrap().status()
    }

    /// Move a file's time forward, so the session sees the write the test
    /// made as a change whatever the filesystem clock's granularity.
    fn advance_mtime(root: &std::path::Path, path: &str) {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(root.join(path))
            .unwrap();
        let later =
            file.metadata().unwrap().modified().unwrap() + std::time::Duration::from_secs(1);
        file.set_times(std::fs::FileTimes::new().set_modified(later))
            .unwrap();
    }

    /// After a restart, a document's recovery record (text a live session
    /// confirmed and had not written) is a session from the workspace's
    /// open on: a read serves the recovered text with its version, a classic
    /// write from a tab that read the file before the restart (a token, no
    /// version) is refused for the version it must name, and the attach
    /// finds the recovered text with no conflict.
    #[tokio::test]
    async fn a_classic_write_after_a_restart_meets_the_recovered_session() {
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("n.md", "hello\n").unwrap();
        let token = workspace.stat("n.md").unwrap().mtime_ns.unwrap();
        {
            // Before the restart: a page's session takes Y, the flusher's
            // tick records it, and the process ends before the disk write.
            let before = Arc::new(DocRegistry::new());
            let mut page = before
                .attach(&workspace, "n.md", "w-page", None)
                .await
                .unwrap();
            let _frames = page.take_frames();
            page.push(0, None, vec![update("page", json!([5, [0, "Y"], 1]))])
                .unwrap();
            before.flush_pass(&workspace, &state.self_writes).await;
        }
        assert_eq!(workspace.read_text("n.md").unwrap(), "hello\n");
        // The restarted process opens the workspace, which loads the record
        // before any request is served.
        crate::routes::load_editor_recoveries(&state, &workspace).await;

        // After the restart and before any attach: a read, then the save of
        // a tab that read the file before the restart and typed Z.
        let (_, read) = http(&state, "GET", "/api/fs/n.md", "").await;
        let (written, _) = http(
            &state,
            "PUT",
            &format!("/api/fs/n.md?expected_mtime_ns={token}"),
            "hello\nZ",
        )
        .await;
        let disk = std::fs::read_to_string(root.path().join("n.md")).unwrap();
        let (_page, _frames, snapshot) = attach_page(&state, "n.md", "w-page").await;

        assert_eq!(
            (
                read["content"].as_str(),
                read["authority_version"].is_u64(),
                written == StatusCode::OK,
                disk.as_str(),
                snapshot["doc"].as_str(),
                snapshot["conflicted"].as_bool(),
            ),
            (
                Some("helloY\n"),
                true,
                false,
                "hello\n",
                Some("helloY\n"),
                Some(false)
            ),
            "(read text, read names a version, write landed, disk, snapshot text, \
             snapshot conflicted); the write answered {written}"
        );
    }

    /// A classic write that names a version, from a tab with no session of
    /// its own (its read was served by another window's session), can land
    /// after the same page's first attach to the file. The snapshot the page
    /// judges was built before the write; the write is applied as a `$http`
    /// update at the version the page holds, which the page hears; the
    /// page's first push, the same edit found by comparing texts, is
    /// answered `push-stale` and applies nothing. A page of this release
    /// sends nothing more: the edit its first attach built from two texts is
    /// held when another writer's update arrives before its echo, and the
    /// person is asked. The session holds the edit once.
    #[tokio::test]
    async fn a_late_classic_write_naming_the_version_lands_once_and_the_first_attach_edit_is_stale()
    {
        let (_cfg, _root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("n.md", "hello").unwrap();
        let (_other, _other_frames, _) = attach_page(&state, "n.md", "w-other").await;
        let (_, read) = http(&state, "GET", "/api/fs/n.md", "").await;
        let version = read["authority_version"].as_u64().expect("a version");
        let epoch = read["authority_epoch"].as_str().expect("an id").to_string();
        let token = read["mtime_ns"].as_str().expect("a token").to_string();

        // The tab saves helloY. Its answer is lost; the request is still on
        // its way when the page attaches the tab.
        let (page, mut frames, snapshot) = attach_page(&state, "n.md", "w-page").await;
        assert_eq!(snapshot["doc"], "hello");
        let (written, _) = http(
            &state,
            "PUT",
            &format!(
                "/api/fs/n.md?expected_mtime_ns={token}&authority_version={version}&authority_epoch={epoch}"
            ),
            "helloY",
        )
        .await;
        // The page judged its snapshot by text: Y is its unsent edit.
        page.push(0, Some(&epoch), vec![update("page", json!([5, [0, "Y"]]))])
            .unwrap();
        let heard: Vec<(String, Option<u64>, Vec<String>)> = drain(&mut frames)
            .iter()
            .filter(|frame| {
                ["updates", "push-ok", "push-stale"].contains(&frame["type"].as_str().unwrap_or(""))
            })
            .map(|frame| {
                (
                    frame["type"].as_str().unwrap_or_default().to_string(),
                    frame["version"].as_u64(),
                    frame["updates"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|update| update["clientID"].as_str().unwrap_or_default().to_string())
                        .collect(),
                )
            })
            .collect();

        assert_eq!(
            (written, heard, session_text(&state, "n.md")),
            (
                StatusCode::OK,
                vec![
                    ("updates".to_string(), Some(0), vec!["$http".to_string()]),
                    ("push-stale".to_string(), Some(1), Vec::new()),
                ],
                "helloY".to_string(),
            ),
            "(the write, the updates and push answers the page heard, the session's text)"
        );
    }

    /// The same late write, met by a page of v0.137, which sends its first
    /// attach's edit again: `@codemirror/collab` rebases the page's
    /// unconfirmed edit over the `$http` update that carried it and pushes it
    /// at the new version, which the last push here is, and the edit lands a
    /// second time. A page of this release holds that edit and asks instead
    /// (`a_late_classic_write_naming_the_version_lands_once_and_the_first_attach_edit_is_stale`),
    /// so only the previous release's page sends this second push.
    #[tokio::test]
    #[ignore = "known defect with a v0.137 page only: it sends its first attach edit again, \
                rebased over the late classic write that carried it, and the edit lands a \
                second time; this release's page holds that edit and asks, sending no second \
                push; the attach fence refuses only a write that arrived before the attach"]
    async fn known_defect_a_late_classic_write_naming_the_version_doubles_the_first_attach_edit() {
        let (_cfg, _root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("n.md", "hello").unwrap();
        let (_other, _other_frames, _) = attach_page(&state, "n.md", "w-other").await;
        let (_, read) = http(&state, "GET", "/api/fs/n.md", "").await;
        let version = read["authority_version"].as_u64().expect("a version");
        let epoch = read["authority_epoch"].as_str().expect("an id").to_string();
        let token = read["mtime_ns"].as_str().expect("a token").to_string();

        // The tab saves helloY. Its answer is lost; the request is still on
        // its way when the page attaches the tab.
        let (page, mut frames, snapshot) = attach_page(&state, "n.md", "w-page").await;
        assert_eq!(snapshot["doc"], "hello");
        let (written, _) = http(
            &state,
            "PUT",
            &format!(
                "/api/fs/n.md?expected_mtime_ns={token}&authority_version={version}&authority_epoch={epoch}"
            ),
            "helloY",
        )
        .await;
        // The page judged its snapshot by text: Y is its unsent edit.
        page.push(0, Some(&epoch), vec![update("page", json!([5, [0, "Y"]]))])
            .unwrap();
        let answered: Vec<Value> = drain(&mut frames);
        page.push(1, Some(&epoch), vec![update("page", json!([6, [0, "Y"]]))])
            .unwrap();

        let text = state
            .doc_sessions
            .get("n.md")
            .unwrap()
            .http_read_view()
            .content;
        assert_eq!(
            text, "helloY",
            "the write answered {written}; the first push was answered {answered:?}"
        );
    }

    /// The same late write, at the server: it reached the route before the
    /// page's first attach (its body still arriving) and names the version
    /// that attach's snapshot holds. The attach fence refuses it, so the
    /// snapshot is final for it: the page's push of the same edit lands once.
    #[tokio::test]
    async fn a_classic_write_that_arrived_before_a_first_attach_and_names_its_version_is_fenced() {
        let (_cfg, _root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("n.md", "hello").unwrap();
        let (_other, _other_frames, _) = attach_page(&state, "n.md", "w-other").await;
        let (_, read) = http(&state, "GET", "/api/fs/n.md", "").await;
        let version = read["authority_version"].as_u64().expect("a version");
        let epoch = read["authority_epoch"].as_str().expect("an id").to_string();
        let token = read["mtime_ns"].as_str().expect("a token").to_string();

        let (put, body) = stalled_put_query(
            &state,
            "n.md",
            WriteFileQuery {
                expected_mtime_ns: Some(token),
                authority_version: Some(version),
                authority_epoch: Some(epoch.clone()),
                ..WriteFileQuery::default()
            },
        )
        .await;
        let (page, mut frames, snapshot) = attach_page(&state, "n.md", "w-page").await;
        assert_eq!(snapshot["doc"], "hello");
        let written = finish(put, body, "helloY").await;
        page.push(0, Some(&epoch), vec![update("page", json!([5, [0, "Y"]]))])
            .unwrap();
        let answered: Vec<Value> = drain(&mut frames);
        if answered.iter().any(|frame| frame["type"] == "push-stale") {
            page.push(1, Some(&epoch), vec![update("page", json!([6, [0, "Y"]]))])
                .unwrap();
        }

        let text = state
            .doc_sessions
            .get("n.md")
            .unwrap()
            .http_read_view()
            .content;
        assert_eq!(
            (written, text.as_str()),
            (StatusCode::CONFLICT, "helloY"),
            "the page heard {answered:?}"
        );
    }

    /// A tab that attached at a version, pushed nothing and left live
    /// editing saves after its attach, naming that version: the fence is
    /// about writes that arrived before the attach, so this one applies.
    #[tokio::test]
    async fn a_save_made_after_a_tab_left_live_editing_at_its_version_is_not_fenced() {
        let (_cfg, _root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("n.md", "hello").unwrap();
        let (_other, _other_frames, _) = attach_page(&state, "n.md", "w-other").await;
        let (tab, _frames, snapshot) = attach_page(&state, "n.md", "w-tab").await;
        let version = snapshot["version"].as_u64().unwrap();
        let epoch = snapshot["epoch"].as_str().unwrap().to_string();
        let token = snapshot["mtime_ns"].as_str().unwrap().to_string();
        drop(tab);
        let (written, answer) = http(
            &state,
            "PUT",
            &format!(
                "/api/fs/n.md?expected_mtime_ns={token}&authority_version={version}&authority_epoch={epoch}"
            ),
            "helloZ",
        )
        .await;
        assert_eq!(written, StatusCode::OK, "{answer}");
        assert_eq!(
            state
                .doc_sessions
                .get("n.md")
                .unwrap()
                .http_read_view()
                .content,
            "helloZ"
        );
    }

    /// A classic write from a tab that holds no version is refused by a live
    /// session (428) when it arrives after the attach. One whose handler
    /// passed the check for a live session before the attach built it, and
    /// whose body was still arriving, goes on to the disk path; there it
    /// takes the path's lock, which the attach held from its disk read to
    /// its insert, finds the session and is refused. The page's push of the
    /// edit lands once.
    #[tokio::test]
    async fn a_classic_write_in_flight_across_a_first_attach_is_refused_by_the_new_session() {
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("n.md", "hello").unwrap();
        let token = workspace.stat("n.md").unwrap().mtime_ns.unwrap();

        let (put, body) = stalled_put(&state, "n.md", Some(token.to_string())).await;
        let (page, mut frames, snapshot) = attach_page(&state, "n.md", "w-page").await;
        assert_eq!(snapshot["doc"], "hello");
        let epoch = snapshot["epoch"].as_str().unwrap().to_string();
        let written = finish(put, body, "helloY").await;
        advance_mtime(root.path(), "n.md");
        state
            .doc_sessions
            .reconcile_event(
                &workspace,
                WatchEvent::file(WatchKind::Modified, "n.md", WorkspaceGeneration::default()),
            )
            .await;
        page.push(0, Some(&epoch), vec![update("page", json!([5, [0, "Y"]]))])
            .unwrap();
        let answered: Vec<Value> = drain(&mut frames);
        // collab re-sends a rebased edit only after a stale answer.
        if answered.iter().any(|frame| frame["type"] == "push-stale") {
            page.push(1, Some(&epoch), vec![update("page", json!([6, [0, "Y"]]))])
                .unwrap();
        }

        let text = state
            .doc_sessions
            .get("n.md")
            .unwrap()
            .http_read_view()
            .content;
        assert_eq!(
            (written, text.as_str()),
            (StatusCode::CONFLICT, "helloY"),
            "the page heard {answered:?}"
        );
    }

    /// "Save here" on a missing file names neither a version nor a disk
    /// token; it names create-only (`if_absent`). Here the first such
    /// request is still on its way when the page, which lost its answer,
    /// sends it again; that one creates the file, the person types Z and
    /// saves with the token it got, and then the first request lands: the
    /// file exists and holds other text, so it is refused.
    #[tokio::test]
    async fn a_late_save_here_is_refused_once_the_file_exists() {
        let (_cfg, root, state) = divert_app();
        let (first, body) = stalled_put_query(
            &state,
            "n.md",
            WriteFileQuery {
                if_absent: Some("1".into()),
                ..WriteFileQuery::default()
            },
        )
        .await;
        let (again, created) = http(&state, "PUT", "/api/fs/n.md?if_absent=1", "helloY").await;
        let token = created["mtime_ns"].as_str().expect("a token").to_string();
        let (later, _) = http(
            &state,
            "PUT",
            &format!("/api/fs/n.md?expected_mtime_ns={token}"),
            "helloYZ",
        )
        .await;
        let late = finish(first, body, "helloY").await;
        let disk = std::fs::read_to_string(root.path().join("n.md")).unwrap();
        assert_eq!(
            (again, later, late == StatusCode::OK, disk.as_str()),
            (StatusCode::OK, StatusCode::OK, false, "helloYZ"),
            "the late write answered {late}"
        );
    }

    /// A classic save whose answer was lost, sent again unchanged: the
    /// first landed, so the token the retry names is stale, but the file
    /// holds the body, which the disk path compares before the token, and
    /// the retry succeeds as a live session's divert answers it.
    #[tokio::test]
    async fn a_retried_classic_write_that_landed_succeeds_as_it_is() {
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("n.md", "hello").unwrap();
        let token = workspace.stat("n.md").unwrap().mtime_ns.unwrap();
        let uri = format!("/api/fs/n.md?expected_mtime_ns={token}");
        let (first, _) = http(&state, "PUT", &uri, "helloY").await;
        advance_mtime(root.path(), "n.md");
        let (retry, refusal) = http(&state, "PUT", &uri, "helloY").await;
        assert_eq!(
            (first, retry),
            (StatusCode::OK, StatusCode::OK),
            "{refusal}"
        );
    }

    /// A writer can change a file and keep its time (`rsync --times`, a
    /// restore from backup, a filesystem with a coarse clock), which the
    /// token alone cannot see. A write that names the hash of the text it
    /// was based on is judged by that text instead, and is refused.
    #[tokio::test]
    async fn a_classic_write_naming_its_base_is_refused_by_a_disk_change_that_kept_the_file_time() {
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("n.md", "hello").unwrap();
        let token = workspace.stat("n.md").unwrap().mtime_ns.unwrap();
        workspace.write_text("n.md", "theirs").unwrap();
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(root.path().join("n.md"))
            .unwrap();
        let kept = std::time::UNIX_EPOCH + std::time::Duration::from_nanos(token as u64);
        file.set_times(std::fs::FileTimes::new().set_modified(kept))
            .unwrap();
        assert_eq!(workspace.stat("n.md").unwrap().mtime_ns, Some(token));

        let base = hex(&crate::self_writes::normalized_text_sha256("hello"));
        let (written, _) = http(
            &state,
            "PUT",
            &format!("/api/fs/n.md?expected_mtime_ns={token}&base_sha256={base}"),
            "helloY",
        )
        .await;
        let disk = std::fs::read_to_string(root.path().join("n.md")).unwrap();
        assert_eq!(
            (written == StatusCode::OK, disk.as_str()),
            (false, "theirs"),
            "the write answered {written}"
        );
    }

    /// A move writes the document session at the moved path before its
    /// rename: a confirmed edit the flusher has not written yet goes into the
    /// file first, so the page that follows the file attaches at the new
    /// path, a first attach to a session built from the disk, and finds the
    /// edit there.
    #[tokio::test]
    async fn a_move_within_the_flush_delay_takes_the_confirmed_edit_with_the_file() {
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("a.md", "hello").unwrap();
        let (page, mut frames, _) = attach_page(&state, "a.md", "w-page").await;
        page.push(0, None, vec![update("page", json!([5, [0, "Y"]]))])
            .unwrap();
        let confirmed = drain(&mut frames)
            .iter()
            .any(|frame| frame["type"] == "push-ok");
        let (moved, _) = http(
            &state,
            "POST",
            "/api/move",
            r#"{"from":"a.md","to":"b.md"}"#,
        )
        .await;
        // The page rekeys its tab: it releases the old path.
        drop(page);
        state
            .doc_sessions
            .reconcile_event(
                &workspace,
                WatchEvent::rename(
                    Some("a.md".into()),
                    Some("b.md".into()),
                    false,
                    None,
                    WorkspaceGeneration::default(),
                ),
            )
            .await;
        let old = state.doc_sessions.get("a.md");
        let flushed_old = match &old {
            Some(old) => flush_session(old, &workspace, &state.self_writes).await,
            None => false,
        };
        let (_page, _frames, snapshot) = attach_page(&state, "b.md", "w-page").await;

        assert_eq!(
            (confirmed, moved, snapshot["doc"].as_str()),
            (true, StatusCode::OK, Some("helloY")),
            "the old path's session holds {:?} (its flush returned {flushed_old}); \
             a.md on disk: {}",
            old.map(|old| old.http_read_view().content),
            root.path().join("a.md").exists()
        );
    }

    /// A page's edit of `path`, written "hello" first, to "helloY", which
    /// the session confirmed and has not written yet: the page and its
    /// frames.
    async fn confirmed_unwritten_edit(
        state: &Arc<AppState>,
        path: &str,
    ) -> (DocAttachHandle, UnboundedReceiver<String>) {
        let workspace = state.try_workspace().unwrap();
        workspace.write_text(path, "hello").unwrap();
        let (page, mut frames, snapshot) = attach_page(state, path, "w-page").await;
        let epoch = snapshot["epoch"].as_str().unwrap().to_string();
        page.push(0, Some(&epoch), vec![update("page", json!([5, [0, "Y"]]))])
            .unwrap();
        assert_eq!(
            (
                drain(&mut frames)
                    .iter()
                    .any(|frame| frame["type"] == "push-ok"),
                workspace.read_text(path).unwrap(),
            ),
            (true, "hello".to_string()),
            "fixture: {path}'s edit is confirmed and not yet written"
        );
        (page, frames)
    }

    /// A folder's move writes every document session under it first, at any
    /// depth, so each file the move takes holds the edit its page was told
    /// was taken. The move route and the file browser's transfer alike.
    #[tokio::test]
    async fn a_folder_move_takes_the_confirmed_edits_under_it_with_its_files() {
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.create_dir("shelf").unwrap();
        let _pages = [
            confirmed_unwritten_edit(&state, "notes/a.md").await,
            confirmed_unwritten_edit(&state, "notes/deep/b.md").await,
            confirmed_unwritten_edit(&state, "papers/c.md").await,
        ];
        let (moved, moved_answer) = http(
            &state,
            "POST",
            "/api/move",
            r#"{"from":"notes","to":"archive"}"#,
        )
        .await;
        let (transferred, transferred_answer) = http(
            &state,
            "POST",
            "/api/fs/transfer",
            r#"{"op":"move","sources":["papers"],"dest_dir":"shelf"}"#,
        )
        .await;
        let read = |path: &str| std::fs::read_to_string(root.path().join(path)).ok();
        assert_eq!(
            (
                moved,
                transferred,
                read("archive/a.md"),
                read("archive/deep/b.md"),
                read("shelf/papers/c.md"),
            ),
            (
                StatusCode::OK,
                StatusCode::OK,
                Some("helloY".to_string()),
                Some("helloY".to_string()),
                Some("helloY".to_string()),
            ),
            "(the move, the transfer, the moved files): {moved_answer} {transferred_answer}"
        );
    }

    /// A drawing moved within the flush delay takes its confirmed elements
    /// with it, as a document does: the move writes the drawing's session
    /// before its rename.
    #[tokio::test]
    async fn a_drawing_moved_within_the_flush_delay_takes_its_confirmed_elements_with_it() {
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("d.excalidraw", BOARD).unwrap();
        let mut canvas = state
            .scene_sessions
            .attach(&workspace, "d.excalidraw", "w-page")
            .await
            .unwrap();
        let mut frames = canvas.take_frames();
        canvas.push(vec![element("drawn", 1)], None, None).unwrap();
        let confirmed = drain(&mut frames)
            .iter()
            .any(|frame| frame["type"] == "push-ok");
        let (moved, answer) = http(
            &state,
            "POST",
            "/api/move",
            r#"{"from":"d.excalidraw","to":"e.excalidraw"}"#,
        )
        .await;
        let file = std::fs::read_to_string(root.path().join("e.excalidraw")).unwrap_or_default();
        assert_eq!(
            (confirmed, moved, file.contains("drawn")),
            (true, StatusCode::OK, true),
            "(the push confirmed, the move, the moved file holds the element): {answer} {file}"
        );
    }

    /// A move over a session that still holds text its file lacks after the
    /// move's write of it is refused, and nothing moves: a session in a
    /// conflict, one whose write fails, and, under a moved folder, one whose
    /// file a delete took while it held unwritten text (its conflict over
    /// the removal). The answer is 409 `unwritten_edits`, naming those
    /// files. A transfer's move is refused whole, a clean file it names
    /// first included.
    #[tokio::test]
    async fn a_move_over_edits_it_cannot_write_is_refused_and_moves_nothing() {
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.create_dir("shelf").unwrap();
        workspace.write_text("t.md", "plain").unwrap();
        workspace.write_text("gone/keep.md", "kept").unwrap();

        let (conflicted, _conflicted_frames) = confirmed_unwritten_edit(&state, "c.md").await;
        let stat = workspace.stat("c.md").unwrap();
        conflicted
            .session()
            .test_force_conflict("theirs\n".to_string(), &stat);

        let (_unwritable, _unwritable_frames) = confirmed_unwritten_edit(&state, "ro.md").await;
        let ro = root.path().join("ro.md");
        let writable = std::fs::metadata(&ro).unwrap().permissions();
        let mut permissions = writable.clone();
        permissions.set_readonly(true);
        std::fs::set_permissions(&ro, permissions).unwrap();

        let (removed, _removed_frames) = confirmed_unwritten_edit(&state, "gone/r.md").await;
        std::fs::remove_file(root.path().join("gone/r.md")).unwrap();
        let event = WatchEvent::file(
            WatchKind::Removed,
            "gone/r.md",
            WorkspaceGeneration::default(),
        );
        state.doc_sessions.reconcile_event(&workspace, event).await;
        removed.session().test_backdate_pending_removal();
        state.doc_sessions.reconcile_pending(&workspace).await;
        assert_eq!(
            (
                conflicted.session().http_write_view().conflict_mtime_ns,
                removed.session().http_write_view().conflict_mtime_ns,
            ),
            (Some(stat.mtime_ns), Some(None)),
            "fixture: c.md's session is in a conflict, gone/r.md's in one over its removal"
        );

        let mut answers = Vec::new();
        for (uri, body, kept, absent) in [
            (
                "/api/move",
                r#"{"from":"c.md","to":"c2.md"}"#,
                vec!["c.md"],
                vec!["c2.md"],
            ),
            (
                "/api/move",
                r#"{"from":"ro.md","to":"ro2.md"}"#,
                vec!["ro.md"],
                vec!["ro2.md"],
            ),
            (
                "/api/move",
                r#"{"from":"gone","to":"went"}"#,
                vec!["gone/keep.md"],
                vec!["went"],
            ),
            (
                "/api/fs/transfer",
                r#"{"op":"move","sources":["t.md","c.md","ro.md"],"dest_dir":"shelf"}"#,
                vec!["t.md", "c.md", "ro.md"],
                vec!["shelf/t.md", "shelf/c.md", "shelf/ro.md"],
            ),
        ] {
            let (status, answer) = http(&state, "POST", uri, body).await;
            let stayed = kept.iter().all(|path| root.path().join(path).exists())
                && absent.iter().all(|path| !root.path().join(path).exists());
            answers.push((status, answer, stayed));
        }
        // A move that went ahead took ro.md away; the answers below say so.
        if ro.exists() {
            std::fs::set_permissions(&ro, writable).unwrap();
        }

        let refused = |error: &str, paths: &[&str]| {
            (
                StatusCode::CONFLICT,
                json!({ "error": error, "code": "unwritten_edits", "paths": paths }),
                true,
            )
        };
        assert_eq!(
            answers,
            vec![
                refused(
                    "nothing was moved: c.md holds edits not yet written to its file; move \
                     again once they are saved or its conflict is resolved",
                    &["c.md"],
                ),
                refused(
                    "nothing was moved: ro.md holds edits not yet written to its file; move \
                     again once they are saved or its conflict is resolved",
                    &["ro.md"],
                ),
                refused(
                    "nothing was moved: gone/r.md holds edits not yet written to its file; \
                     move again once they are saved or its conflict is resolved",
                    &["gone/r.md"],
                ),
                refused(
                    "nothing was moved: c.md and ro.md hold edits not yet written to their \
                     files; move again once they are saved or their conflicts are resolved",
                    &["c.md", "ro.md"],
                ),
            ],
            "(the answer, its body, nothing moved) of each move"
        );
    }

    /// A move of `from` to `to` held at its seam, once it has written the
    /// sessions it takes and before its rename: the move's task, and the
    /// seam's hold, which the move has reached.
    async fn held_move(
        state: &Arc<AppState>,
        from: &str,
        to: &str,
    ) -> (tokio::task::JoinHandle<(StatusCode, Value)>, HeldWrite) {
        held_at_rename(
            state,
            from,
            "/api/move",
            json!({ "from": from, "to": to }).to_string(),
        )
        .await
    }

    /// The request `body` to `uri`, a move of `from`, held at its seam as
    /// [`held_move`] is.
    async fn held_at_rename(
        state: &Arc<AppState>,
        from: &str,
        uri: &'static str,
        body: String,
    ) -> (tokio::task::JoinHandle<(StatusCode, Value)>, HeldWrite) {
        let workspace = state.try_workspace().unwrap();
        let (held, gate) = HeldWrite::new();
        super::move_rename_hold::set(
            workspace.root(),
            from,
            Box::new(move || {
                gate.hold();
                gate.landed();
            }),
        );
        let moving = tokio::spawn({
            let state = Arc::clone(state);
            async move { http(&state, "POST", uri, &body).await }
        });
        assert!(held.entered(), "the move of {from} never reached its seam");
        (moving, held)
    }

    /// Let a [`held_move`] go: its answer.
    async fn release_move(
        moving: tokio::task::JoinHandle<(StatusCode, Value)>,
        held: HeldWrite,
    ) -> (StatusCode, Value) {
        assert!(held.release_and_end(), "the move's seam never let go");
        tokio::time::timeout(std::time::Duration::from_secs(10), moving)
            .await
            .expect("the move is answered once its seam lets go")
            .unwrap()
    }

    /// What the watcher reports of a rename of `from` to `to`.
    fn renamed(from: &str, to: &str) -> WatchEvent {
        WatchEvent::rename(
            Some(from.into()),
            Some(to.into()),
            false,
            None,
            WorkspaceGeneration::default(),
        )
    }

    /// The corroboration window of a pending absence ends, and the
    /// flusher's tick looks again.
    async fn past_the_corroboration_window(state: &Arc<AppState>) {
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        let workspace = state.try_workspace().unwrap();
        state.doc_sessions.reconcile_pending(&workspace).await;
        state.scene_sessions.reconcile_pending(&workspace).await;
    }

    /// A move marks each document session it writes before it lets go of
    /// their paths: a push that reaches the session at the old path after the
    /// move's write is refused, `moving` before the rename and `removed`
    /// after it while the watcher corroborates the file's absence, and
    /// nothing of it stays there. The moved file holds the edit the page was
    /// told was taken, the old path's session is removed with no conflict
    /// and no recovery record, and another page of the file hears `removed`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_push_after_a_moves_write_is_refused_and_nothing_stays_at_the_old_path() {
        use crate::doc_sessions::recovery::{self, RecoveryKind};
        let mut answers = Vec::new();
        let mut expected = Vec::new();
        for window in ["before the rename", "after the rename"] {
            let (_cfg, root, state) = divert_app();
            let workspace = state.try_workspace().unwrap();
            let (page, _frames) = confirmed_unwritten_edit(&state, "a.md").await;
            let epoch = page.session().epoch().to_string();
            let (_other, mut other_frames, _) = attach_page(&state, "a.md", "w-other").await;
            let late = || page.push(1, Some(&epoch), vec![update("page", json!([6, [0, "Z"]]))]);
            let (moved, pushed) = if window == "before the rename" {
                let (moving, held) = held_move(&state, "a.md", "b.md").await;
                let pushed = late();
                let (moved, _) = release_move(moving, held).await;
                state
                    .doc_sessions
                    .reconcile_event(&workspace, renamed("a.md", "b.md"))
                    .await;
                (moved, pushed)
            } else {
                let (moved, _) = http(
                    &state,
                    "POST",
                    "/api/move",
                    r#"{"from":"a.md","to":"b.md"}"#,
                )
                .await;
                state
                    .doc_sessions
                    .reconcile_event(&workspace, renamed("a.md", "b.md"))
                    .await;
                (moved, late())
            };
            past_the_corroboration_window(&state).await;
            let old = page.session();
            answers.push((
                window,
                moved,
                format!("{pushed:?}"),
                std::fs::read_to_string(root.path().join("b.md")).ok(),
                old.is_removed(),
                old.http_write_view().conflict_mtime_ns,
                recovery::list(&workspace, RecoveryKind::Document).unwrap(),
                drain(&mut other_frames)
                    .iter()
                    .any(|frame| frame["type"] == "removed"),
            ));
            let refused = if window == "before the rename" {
                "Err(Moving)"
            } else {
                "Err(Removed)"
            };
            expected.push((
                window,
                StatusCode::OK,
                refused.to_string(),
                Some("helloY".to_string()),
                true,
                None,
                Vec::<String>::new(),
                true,
            ));
        }
        assert_eq!(
            answers, expected,
            "(window, the move, the late push, b.md, the old path's session removed, its \
             conflict, the records, another page heard `removed`)"
        );
    }

    /// The same for a drawing: a canvas's push after the move's write is
    /// refused, `moving` before the rename and `removed` after it while the
    /// watcher corroborates the file's absence. The moved file holds the
    /// elements the canvas was told were taken and not the refused one, and
    /// the old path's session is removed with no conflict and no recovery
    /// record, which another canvas of the drawing hears.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_drawings_push_after_a_moves_write_is_refused_and_nothing_stays_at_the_old_path() {
        use crate::doc_sessions::recovery::{self, RecoveryKind};
        let mut answers = Vec::new();
        let mut expected = Vec::new();
        for window in ["before the rename", "after the rename"] {
            let (_cfg, root, state) = divert_app();
            let workspace = state.try_workspace().unwrap();
            workspace.write_text("d.excalidraw", BOARD).unwrap();
            let mut canvas = state
                .scene_sessions
                .attach(&workspace, "d.excalidraw", "w-page")
                .await
                .unwrap();
            let mut frames = canvas.take_frames();
            canvas.push(vec![element("drawn", 1)], None, None).unwrap();
            assert!(
                drain(&mut frames)
                    .iter()
                    .any(|frame| frame["type"] == "push-ok"),
                "fixture: the element is confirmed"
            );
            let mut other = state
                .scene_sessions
                .attach(&workspace, "d.excalidraw", "w-other")
                .await
                .unwrap();
            let mut other_frames = other.take_frames();
            let late = || canvas.push(vec![element("late", 1)], None, None);
            let (moved, pushed) = if window == "before the rename" {
                let (moving, held) = held_move(&state, "d.excalidraw", "e.excalidraw").await;
                let pushed = late();
                let (moved, _) = release_move(moving, held).await;
                state
                    .scene_sessions
                    .reconcile_event(&workspace, renamed("d.excalidraw", "e.excalidraw"))
                    .await;
                (moved, pushed)
            } else {
                let (moved, _) = http(
                    &state,
                    "POST",
                    "/api/move",
                    r#"{"from":"d.excalidraw","to":"e.excalidraw"}"#,
                )
                .await;
                state
                    .scene_sessions
                    .reconcile_event(&workspace, renamed("d.excalidraw", "e.excalidraw"))
                    .await;
                (moved, late())
            };
            past_the_corroboration_window(&state).await;
            let file =
                std::fs::read_to_string(root.path().join("e.excalidraw")).unwrap_or_default();
            answers.push((
                window,
                moved,
                format!("{pushed:?}"),
                file.contains("drawn"),
                file.contains("late"),
                canvas.session().is_removed(),
                canvas.session().http_write_view().conflict_mtime_ns,
                recovery::list(&workspace, RecoveryKind::Scene).unwrap(),
                drain(&mut other_frames)
                    .iter()
                    .any(|frame| frame["type"] == "removed"),
            ));
            let refused = if window == "before the rename" {
                "Err(Moving)"
            } else {
                "Err(Removed)"
            };
            expected.push((
                window,
                StatusCode::OK,
                refused.to_string(),
                true,
                false,
                true,
                None,
                Vec::<String>::new(),
                true,
            ));
        }
        assert_eq!(
            answers, expected,
            "(window, the move, the late push, the moved file holds the confirmed element, \
             the refused one, the old path's session removed, its conflict, the records, \
             another canvas heard `removed`)"
        );
    }

    /// The move holds each session's io lock from its write through its
    /// rename, so nothing reads the disk into a session it marked gone
    /// meanwhile: another program's write of the file between the move's
    /// write and its rename waits, as the watcher reports it, until the
    /// rename is done; a push then is refused `moving`; and the moved file
    /// holds that program's write. Documents and drawings alike.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_write_between_a_moves_write_and_its_rename_does_not_bring_the_session_back() {
        let bounded = std::time::Duration::from_millis(500);
        let modified = |path: &str| {
            WatchEvent::file(WatchKind::Modified, path, WorkspaceGeneration::default())
        };

        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        let (page, _frames) = confirmed_unwritten_edit(&state, "a.md").await;
        let epoch = page.session().epoch().to_string();
        let (moving, held) = held_move(&state, "a.md", "b.md").await;
        std::fs::write(root.path().join("a.md"), "theirs\n").unwrap();
        advance_mtime(root.path(), "a.md");
        let reported = tokio::time::timeout(
            bounded,
            state
                .doc_sessions
                .reconcile_event(&workspace, modified("a.md")),
        )
        .await
        .is_ok();
        let pushed = page.push(1, Some(&epoch), vec![update("page", json!([6, [0, "Z"]]))]);
        let (moved, _) = release_move(moving, held).await;
        for event in [modified("a.md"), renamed("a.md", "b.md")] {
            state.doc_sessions.reconcile_event(&workspace, event).await;
        }
        let document = (
            reported,
            format!("{pushed:?}"),
            moved,
            std::fs::read_to_string(root.path().join("b.md")).ok(),
            page.session().is_removed(),
        );

        workspace.write_text("d.excalidraw", BOARD).unwrap();
        let mut canvas = state
            .scene_sessions
            .attach(&workspace, "d.excalidraw", "w-page")
            .await
            .unwrap();
        let _canvas_frames = canvas.take_frames();
        canvas.push(vec![element("drawn", 1)], None, None).unwrap();
        let (moving, held) = held_move(&state, "d.excalidraw", "e.excalidraw").await;
        std::fs::write(root.path().join("d.excalidraw"), board_with("theirs")).unwrap();
        advance_mtime(root.path(), "d.excalidraw");
        let reported = tokio::time::timeout(
            bounded,
            state
                .scene_sessions
                .reconcile_event(&workspace, modified("d.excalidraw")),
        )
        .await
        .is_ok();
        let pushed = canvas.push(vec![element("late", 1)], None, None);
        let (moved, _) = release_move(moving, held).await;
        for event in [
            modified("d.excalidraw"),
            renamed("d.excalidraw", "e.excalidraw"),
        ] {
            state
                .scene_sessions
                .reconcile_event(&workspace, event)
                .await;
        }
        let file = std::fs::read_to_string(root.path().join("e.excalidraw")).unwrap_or_default();
        let drawing = (
            reported,
            format!("{pushed:?}"),
            moved,
            file.contains("theirs"),
            canvas.session().is_removed(),
        );

        assert_eq!(
            (document, drawing),
            (
                (
                    false,
                    "Err(Moving)".to_string(),
                    StatusCode::OK,
                    Some("theirs\n".to_string()),
                    true,
                ),
                (false, "Err(Moving)".to_string(), StatusCode::OK, true, true),
            ),
            "per kind: (the watcher's report finished while the move held the file, the push, \
             the move, the moved file holds the other program's write, the old path's session \
             removed)"
        );
    }

    /// A move whose rename fails leaves each session it wrote as it was: a
    /// move onto a name another file holds is refused, no page hears
    /// `removed`, the session at the source takes its page's next push, and
    /// its next write reaches its file. Documents and drawings alike.
    #[tokio::test]
    async fn a_move_whose_rename_fails_leaves_the_sessions_it_wrote_as_they_were() {
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("b.md", "other").unwrap();
        workspace.write_text("d.excalidraw", BOARD).unwrap();
        workspace.write_text("e.excalidraw", BOARD).unwrap();
        let (page, mut frames) = confirmed_unwritten_edit(&state, "a.md").await;
        let epoch = page.session().epoch().to_string();
        let mut canvas = state
            .scene_sessions
            .attach(&workspace, "d.excalidraw", "w-page")
            .await
            .unwrap();
        let mut canvas_frames = canvas.take_frames();
        canvas.push(vec![element("drawn", 1)], None, None).unwrap();
        drain(&mut canvas_frames);

        let (moved, _) = http(
            &state,
            "POST",
            "/api/move",
            r#"{"from":"a.md","to":"b.md"}"#,
        )
        .await;
        let (moved_drawing, _) = http(
            &state,
            "POST",
            "/api/move",
            r#"{"from":"d.excalidraw","to":"e.excalidraw"}"#,
        )
        .await;
        let pushed = page.push(1, Some(&epoch), vec![update("page", json!([6, [0, "Z"]]))]);
        let drawn = canvas.push(vec![element("late", 1)], None, None);
        let heard_removed = drain(&mut frames)
            .into_iter()
            .chain(drain(&mut canvas_frames))
            .any(|frame| frame["type"] == "removed");
        let flushed = flush_session(page.session(), &workspace, &state.self_writes).await;
        let read = |path: &str| std::fs::read_to_string(root.path().join(path)).ok();
        assert_eq!(
            (
                moved,
                moved_drawing,
                heard_removed,
                format!("{pushed:?}"),
                format!("{drawn:?}"),
                flushed,
                read("a.md"),
                read("b.md"),
            ),
            (
                StatusCode::CONFLICT,
                StatusCode::CONFLICT,
                false,
                "Ok(())".to_string(),
                "Ok(())".to_string(),
                true,
                Some("helloYZ".to_string()),
                Some("other".to_string()),
            ),
            "(the move, the drawing's move, a page heard `removed`, the next push, the \
             canvas's, the session's next write, a.md, b.md)"
        );
    }

    /// A move holds the path lock of each session it takes from the write
    /// of that session through its rename: a classic write of the source
    /// that arrives between the two, naming the file as the move's write
    /// left it, waits for the path's lock until the rename is done, and then
    /// finds no file to write over. The moved file holds the session's text.
    /// The move route and a transfer's move alike.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_classic_write_of_a_moving_file_waits_for_the_moves_rename() {
        let mut answers = Vec::new();
        let mut expected = Vec::new();
        for (route, uri, body, moved_to) in [
            (
                "move",
                "/api/move",
                r#"{"from":"a.md","to":"b.md"}"#,
                "b.md",
            ),
            (
                "transfer",
                "/api/fs/transfer",
                r#"{"op":"move","sources":["a.md"],"dest_dir":"shelf"}"#,
                "shelf/a.md",
            ),
        ] {
            let (_cfg, root, state) = divert_app();
            let workspace = state.try_workspace().unwrap();
            workspace.create_dir("shelf").unwrap();
            let (_page, _frames) = confirmed_unwritten_edit(&state, "a.md").await;
            let (moving, held) = held_at_rename(&state, "a.md", uri, body.to_string()).await;
            // The move wrote the session: a tab that reads the file now gets
            // this time.
            let token = workspace.stat("a.md").unwrap().mtime_ns.unwrap();
            let write = tokio::spawn({
                let state = Arc::clone(&state);
                let uri = format!("/api/fs/a.md?expected_mtime_ns={token}");
                async move { http(&state, "PUT", &uri, "helloW").await }
            });
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            let mut waited = true;
            while state.doc_sessions.path_locks().users("a.md") < 2 {
                if write.is_finished() || std::time::Instant::now() >= deadline {
                    waited = false;
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            let answered_while_held = write.is_finished();
            let (moved, _) = release_move(moving, held).await;
            let (written, answer) = tokio::time::timeout(std::time::Duration::from_secs(10), write)
                .await
                .expect("the write is answered once the move lets go")
                .unwrap();
            answers.push((
                route,
                waited,
                answered_while_held,
                moved,
                written,
                answer["code"].as_str().map(str::to_string),
                root.path().join("a.md").exists(),
                std::fs::read_to_string(root.path().join(moved_to)).ok(),
            ));
            expected.push((
                route,
                true,
                false,
                StatusCode::OK,
                StatusCode::CONFLICT,
                Some("write_conflict".to_string()),
                false,
                Some("helloY".to_string()),
            ));
        }
        assert_eq!(
            answers, expected,
            "(route, the write waited for the path's lock, it was answered while the move held \
             it, the move, the write, its code, a file at the source, the moved file)"
        );
    }

    /// Set `path`'s mtime to a fixed past instant and return it, so a
    /// rewrite, which stamps the present, shows.
    fn stamp_past_mtime(root: &std::path::Path, path: &str) -> i64 {
        let past = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        std::fs::OpenOptions::new()
            .write(true)
            .open(root.join(path))
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(past))
            .unwrap();
        1_000_000_000 * 1_000_000_000
    }

    fn mtime_ns(root: &std::path::Path, path: &str) -> i64 {
        std::fs::metadata(root.join(path))
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as i64
    }

    #[tokio::test]
    async fn an_equal_body_on_the_disk_path_writes_nothing() {
        let (_cfg, root, state) = divert_app();
        state
            .try_workspace()
            .unwrap()
            .write_text("n.md", "hello")
            .unwrap();
        let past = stamp_past_mtime(root.path(), "n.md");
        // A stale token: the write's text is on disk all the same.
        let (written, answer) =
            http(&state, "PUT", "/api/fs/n.md?expected_mtime_ns=1", "hello").await;
        assert_eq!(written, StatusCode::OK, "{answer}");
        assert_eq!(answer["mtime_ns"], past.to_string());
        assert_eq!(
            mtime_ns(root.path(), "n.md"),
            past,
            "the file was not rewritten"
        );
    }

    #[tokio::test]
    async fn create_only_creates_and_an_equal_body_beats_it() {
        let (_cfg, root, state) = divert_app();
        let (created, _) = http(&state, "PUT", "/api/fs/n.md?if_absent=1", "hello").await;
        assert_eq!(created, StatusCode::OK);
        let (again, _) = http(&state, "PUT", "/api/fs/n.md?if_absent=1", "hello").await;
        assert_eq!(
            again,
            StatusCode::OK,
            "a retried create that landed succeeds"
        );
        let (other, refusal) = http(&state, "PUT", "/api/fs/n.md?if_absent=true", "other").await;
        assert_eq!(other, StatusCode::CONFLICT, "{refusal}");
        assert_eq!(refusal["code"], "write_conflict");
        assert_eq!(
            std::fs::read_to_string(root.path().join("n.md")).unwrap(),
            "hello"
        );
    }

    #[tokio::test]
    async fn a_draft_write_is_safe_to_repeat_and_can_create_only() {
        let (_cfg, _root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        let id = workspace
            .create_draft("untitled", "draft.md", "seed")
            .unwrap();
        let draft_path = workspace.drafts_dir().join("untitled/draft.md");
        let seed = stamp_past_mtime(&workspace.drafts_dir().join("untitled"), "draft.md");
        let uri = format!("/api/fs/untitled/draft.md?root=draft&draft_id={id}");
        let named = format!("{uri}&expected_mtime_ns={seed}");
        let (first, answer) = http(&state, "PUT", &named, "hello").await;
        assert_eq!(first, StatusCode::OK, "{answer}");
        let token = answer["mtime_ns"].as_str().unwrap().to_string();
        let mut events = state.events_tx.subscribe();
        // The answer was lost; the same body again, naming the old token.
        let (retry, answer) = http(&state, "PUT", &named, "hello").await;
        assert_eq!(retry, StatusCode::OK, "{answer}");
        assert_eq!(answer["mtime_ns"], token, "nothing was rewritten");
        assert!(events.try_recv().is_err(), "nothing was announced");
        let (create_only_equal, answer) =
            http(&state, "PUT", &format!("{uri}&if_absent=1"), "hello").await;
        assert_eq!(create_only_equal, StatusCode::OK, "{answer}");
        let (create_only, _) = http(&state, "PUT", &format!("{uri}&if_absent=1"), "other").await;
        assert_eq!(create_only, StatusCode::CONFLICT);
        // A stale token with the base the file holds is taken; one with a
        // base the file does not hold is not.
        let base = hex(&crate::self_writes::normalized_text_sha256("hello"));
        let (based, answer) = http(
            &state,
            "PUT",
            &format!("{named}&base_sha256={base}"),
            "hello2",
        )
        .await;
        assert_eq!(based, StatusCode::OK, "{answer}");
        let (stale_base, _) = http(
            &state,
            "PUT",
            &format!("{named}&base_sha256={base}"),
            "hello3",
        )
        .await;
        assert_eq!(stale_base, StatusCode::CONFLICT);
        assert_eq!(std::fs::read_to_string(draft_path).unwrap(), "hello2");
    }

    #[tokio::test]
    async fn a_disk_write_naming_its_base_is_judged_by_the_normalized_file() {
        let (_cfg, root, state) = divert_app();
        std::fs::write(root.path().join("n.md"), "hello\r\n").unwrap();
        let base = hex(&crate::self_writes::normalized_text_sha256("hello\n"));
        // The token is stale; the text the tab saved is what the file holds,
        // line ends aside.
        let (written, answer) = http(
            &state,
            "PUT",
            &format!("/api/fs/n.md?expected_mtime_ns=1&base_sha256={base}"),
            "hello\nmore\n",
        )
        .await;
        assert_eq!(written, StatusCode::OK, "{answer}");
        let other = hex(&crate::self_writes::normalized_text_sha256(
            "hello\nmore\nX",
        ));
        let (refused, _) = http(
            &state,
            "PUT",
            &format!("/api/fs/n.md?base_sha256={other}"),
            "mine",
        )
        .await;
        assert_eq!(refused, StatusCode::CONFLICT);
        let (malformed, _) = http(&state, "PUT", "/api/fs/n.md?base_sha256=abc", "mine").await;
        assert_eq!(malformed, StatusCode::BAD_REQUEST);
        assert_eq!(
            std::fs::read_to_string(root.path().join("n.md")).unwrap(),
            "hello\nmore\n"
        );
    }

    /// A tab whose session stopped (a restart, a `closed` frame) still names
    /// the object it read from. Its base hash says it was based on the text
    /// the session holds now, so the write is taken by another object,
    /// whatever version it names; a base the session no longer holds is the
    /// write conflict, and a changed write still names a version.
    #[tokio::test]
    async fn a_session_write_naming_an_equal_base_is_taken_across_objects() {
        let (_cfg, _root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("n.md", "hello").unwrap();
        let (_page, _frames, _) = attach_page(&state, "n.md", "w-page").await;
        let base = hex(&crate::self_writes::normalized_text_sha256("hello"));
        let another = "00000000000000000000000000000000";
        let (taken, answer) = http(
            &state,
            "PUT",
            &format!("/api/fs/n.md?authority_version=7&authority_epoch={another}&expected_mtime_ns=1&base_sha256={base}"),
            "helloZ",
        )
        .await;
        assert_eq!(taken, StatusCode::OK, "{answer}");
        let (stale, _) = http(
            &state,
            "PUT",
            &format!(
                "/api/fs/n.md?authority_version=7&authority_epoch={another}&base_sha256={base}"
            ),
            "helloW",
        )
        .await;
        assert_eq!(
            stale,
            StatusCode::CONFLICT,
            "the base is no longer the text"
        );
        let current = hex(&crate::self_writes::normalized_text_sha256("helloZ"));
        let (unnamed, _) = http(
            &state,
            "PUT",
            &format!("/api/fs/n.md?base_sha256={current}"),
            "helloW",
        )
        .await;
        assert_eq!(unnamed, StatusCode::PRECONDITION_REQUIRED);
        assert_eq!(
            state
                .doc_sessions
                .get("n.md")
                .unwrap()
                .http_read_view()
                .content,
            "helloZ"
        );
    }

    /// A session in the removed state serves no read: the disk answers, a
    /// 404 while the file is gone and the file's own text once it is back,
    /// before the watcher has folded it in.
    #[tokio::test]
    async fn a_read_of_a_removed_session_goes_to_the_disk() {
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("n.md", "one\n").unwrap();
        let (page, _frames, _) = attach_page(&state, "n.md", "w-page").await;
        std::fs::remove_file(root.path().join("n.md")).unwrap();
        let removed = WatchEvent::file(WatchKind::Removed, "n.md", WorkspaceGeneration::default());
        state
            .doc_sessions
            .reconcile_event(&workspace, removed)
            .await;
        page.session().test_backdate_pending_removal();
        state.doc_sessions.reconcile_pending(&workspace).await;
        assert!(page.session().is_removed());

        let (gone, _) = http(&state, "GET", "/api/fs/n.md", "").await;
        assert_eq!(gone, StatusCode::NOT_FOUND);
        std::fs::write(root.path().join("n.md"), "two\n").unwrap();
        let (back, read) = http(&state, "GET", "/api/fs/n.md", "").await;
        assert_eq!(back, StatusCode::OK);
        assert_eq!(read["content"], "two\n");
        assert!(read["authority_version"].is_null(), "{read}");
    }

    // ---- the attach fence, whatever the write names ----------------------

    /// The page pushes Y, the edit it holds as unsent, and `@codemirror/collab`
    /// sends it again rebased only when the first push is stale. Returns what
    /// the page heard.
    fn push_y_as_collab_does(
        page: &DocAttachHandle,
        frames: &mut UnboundedReceiver<String>,
        epoch: &str,
        version: u64,
    ) -> Vec<Value> {
        page.push(
            version,
            Some(epoch),
            vec![update("page", json!([5, [0, "Y"]]))],
        )
        .unwrap();
        let answered = drain(frames);
        if answered.iter().any(|frame| frame["type"] == "push-stale") {
            page.push(
                version + 1,
                Some(epoch),
                vec![update("page", json!([6, [0, "Y"]]))],
            )
            .unwrap();
        }
        answered
    }

    fn session_text(state: &Arc<AppState>, path: &str) -> String {
        state
            .doc_sessions
            .get(path)
            .unwrap()
            .http_read_view()
            .content
    }

    /// A write that reached the route before a page's first attach, naming
    /// the object a restart or a reap replaced and the base hash of the text
    /// the snapshot holds: the snapshot is final for it, so the page's push
    /// of the same edit lands once.
    #[tokio::test]
    async fn a_write_that_arrived_before_an_attach_is_fenced_whatever_object_it_names() {
        let (_cfg, _root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("n.md", "hello").unwrap();
        let token = workspace.stat("n.md").unwrap().mtime_ns.unwrap();
        // The object at the path now, at version 0 with an id of its own.
        let (_other, _other_frames, _) = attach_page(&state, "n.md", "w-other").await;
        let (put, body) = stalled_put_query(
            &state,
            "n.md",
            WriteFileQuery {
                expected_mtime_ns: Some(token.to_string()),
                authority_version: Some(7),
                authority_epoch: Some("0000000000000000000000000000000a".into()),
                base_sha256: Some(hex(&crate::self_writes::normalized_text_sha256("hello"))),
                ..WriteFileQuery::default()
            },
        )
        .await;
        let (page, mut frames, snapshot) = attach_page(&state, "n.md", "w-page").await;
        let epoch = snapshot["epoch"].as_str().unwrap().to_string();
        let written = finish(put, body, "helloY").await;
        let answered = push_y_as_collab_does(&page, &mut frames, &epoch, 0);
        assert_eq!(
            (written, session_text(&state, "n.md").as_str()),
            (StatusCode::CONFLICT, "helloY"),
            "the page heard {answered:?}"
        );
    }

    /// The same write naming a version the session has since moved past and
    /// back to the same text (a peer typed and undid): its base hash matches
    /// the snapshot's text, its version does not, and the fence still holds.
    #[tokio::test]
    async fn a_write_that_arrived_before_an_attach_is_fenced_at_a_version_the_text_returned_to() {
        let (_cfg, _root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("n.md", "hello").unwrap();
        let (other, mut other_frames, opened) = attach_page(&state, "n.md", "w-other").await;
        let epoch = opened["epoch"].as_str().unwrap().to_string();
        let token = opened["mtime_ns"].as_str().unwrap().to_string();
        let (put, body) = stalled_put_query(
            &state,
            "n.md",
            WriteFileQuery {
                expected_mtime_ns: Some(token),
                authority_version: Some(0),
                authority_epoch: Some(epoch.clone()),
                base_sha256: Some(hex(&crate::self_writes::normalized_text_sha256("hello"))),
                ..WriteFileQuery::default()
            },
        )
        .await;
        // A peer types X and takes it back: version 2, text hello.
        other
            .push(0, Some(&epoch), vec![update("peer", json!([5, [0, "X"]]))])
            .unwrap();
        other
            .push(1, Some(&epoch), vec![update("peer", json!([5, [1]]))])
            .unwrap();
        drain(&mut other_frames);
        let (page, mut frames, snapshot) = attach_page(&state, "n.md", "w-page").await;
        assert_eq!(
            (snapshot["doc"].as_str(), snapshot["version"].as_u64()),
            (Some("hello"), Some(2))
        );
        let written = finish(put, body, "helloY").await;
        let answered = push_y_as_collab_does(&page, &mut frames, &epoch, 2);
        assert_eq!(
            (written, session_text(&state, "n.md").as_str()),
            (StatusCode::CONFLICT, "helloY"),
            "the page heard {answered:?}"
        );
    }

    // ---- one path, however it is spelled ---------------------------------

    /// Spellings the workspace takes for `notes/n.md`.
    const SPELLINGS: [&str; 4] = ["notes/./n.md", "notes//n.md", "/notes/n.md", "./notes/n.md"];

    async fn read_query(state: &Arc<AppState>, path: &str) -> (StatusCode, Value) {
        let response = super::api_read_file(
            State(state.clone()),
            AxumPath(path.to_string()),
            crate::extract::Query(super::ReadFileQuery::default()),
            axum::http::HeaderMap::new(),
        )
        .await;
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// A read, a classic write and a conflict's resolution that spell the
    /// path of a live session another way meet that session: the read serves
    /// its unwritten text, the write is judged by it and does not reach the
    /// file under it, and the resolution finds it.
    #[tokio::test]
    async fn every_spelling_of_a_path_meets_its_session() {
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("notes/n.md", "hello").unwrap();
        let token = workspace.stat("notes/n.md").unwrap().mtime_ns.unwrap();
        let (page, mut frames, snapshot) = attach_page(&state, "notes/n.md", "w-page").await;
        let epoch = snapshot["epoch"].as_str().unwrap().to_string();
        page.push(0, Some(&epoch), vec![update("page", json!([5, [0, "Y"]]))])
            .unwrap();
        drain(&mut frames);
        for spelling in SPELLINGS {
            let (read, answer) = read_query(&state, spelling).await;
            assert_eq!(
                (
                    read,
                    answer["content"].as_str(),
                    answer["authority_version"].as_u64()
                ),
                (StatusCode::OK, Some("helloY"), Some(1)),
                "a read of `{spelling}`: {answer}"
            );
            let (put, body) = stalled_put(&state, spelling, Some(token.to_string())).await;
            let written = finish(put, body, "replaced").await;
            assert_ne!(written, StatusCode::OK, "a write to `{spelling}`");
        }
        assert_eq!(
            std::fs::read_to_string(root.path().join("notes/n.md")).unwrap(),
            "hello",
            "no spelling wrote the file under the session"
        );
        assert_eq!(session_text(&state, "notes/n.md"), "helloY");
        // Reload from disk resolves in every session state; a path with no
        // session is answered 404.
        for spelling in SPELLINGS {
            let resolved = super::api_resolve_session_conflict(
                State(state.clone()),
                crate::extract::Json(
                    serde_json::from_value(json!({"path": spelling, "action": "reload"})).unwrap(),
                ),
            )
            .await;
            assert_eq!(
                resolved.status(),
                StatusCode::OK,
                "a resolution of `{spelling}`"
            );
        }
    }

    /// An attach that spells a path another way joins the session the path
    /// has, for documents and drawings.
    #[tokio::test]
    async fn every_spelling_of_a_path_attaches_to_its_one_session() {
        let (_cfg, _root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("notes/n.md", "hello").unwrap();
        workspace
            .write_text(
                "notes/b.excalidraw",
                r#"{"type":"excalidraw","version":2,"source":"t","elements":[],"appState":{},"files":{}}"#,
            )
            .unwrap();
        let (page, _frames, _) = attach_page(&state, "notes/n.md", "w-page").await;
        let canvas = state
            .scene_sessions
            .attach(&workspace, "notes/b.excalidraw", "w-page")
            .await
            .unwrap();
        for spelling in SPELLINGS {
            let other = state
                .doc_sessions
                .attach(&workspace, spelling, "w-other", None)
                .await
                .unwrap();
            assert!(
                Arc::ptr_eq(page.session(), other.session()),
                "an attach to `{spelling}`"
            );
            let drawing = spelling.replace("n.md", "b.excalidraw");
            let other = state
                .scene_sessions
                .attach(&workspace, &drawing, "w-other")
                .await
                .unwrap();
            assert!(
                Arc::ptr_eq(canvas.session(), other.session()),
                "an attach to `{drawing}`"
            );
        }
    }

    // ---- create-only on the session path ---------------------------------

    /// A Save here (create-only) to a path a live document session holds is
    /// the write conflict, naming the session's tokens, whatever else it
    /// names; an equal body still succeeds.
    #[tokio::test]
    async fn create_only_is_refused_by_a_live_document_session() {
        let (_cfg, _root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("n.md", "hello").unwrap();
        let (_page, _frames, snapshot) = attach_page(&state, "n.md", "w-page").await;
        let epoch = snapshot["epoch"].as_str().unwrap().to_string();
        let token = snapshot["mtime_ns"].as_str().unwrap().to_string();
        let (bare, refusal) = http(&state, "PUT", "/api/fs/n.md?if_absent=1", "other").await;
        assert_eq!(bare, StatusCode::CONFLICT, "{refusal}");
        assert_eq!(refusal["code"], "write_conflict", "{refusal}");
        assert_eq!(refusal["current_authority_version"], 0, "{refusal}");
        assert_eq!(refusal["current_mtime_ns"], token, "{refusal}");
        let (named, _) = http(
            &state,
            "PUT",
            &format!(
                "/api/fs/n.md?if_absent=1&authority_version=0&authority_epoch={epoch}&expected_mtime_ns={token}"
            ),
            "OVERWRITTEN",
        )
        .await;
        assert_eq!(named, StatusCode::CONFLICT);
        let (equal, _) = http(&state, "PUT", "/api/fs/n.md?if_absent=1", "hello").await;
        assert_eq!(equal, StatusCode::OK);
        assert_eq!(session_text(&state, "n.md"), "hello");
    }

    #[tokio::test]
    async fn create_only_is_refused_by_a_live_drawing_session() {
        let (_cfg, _root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        let board = r#"{"type":"excalidraw","version":2,"source":"t","elements":[],"appState":{},"files":{}}"#;
        workspace.write_text("b.excalidraw", board).unwrap();
        let mut canvas = state
            .scene_sessions
            .attach(&workspace, "b.excalidraw", "w-page")
            .await
            .unwrap();
        let _frames = canvas.take_frames();
        let token = canvas.session().token().unwrap();
        let other = json!({
            "type": "excalidraw", "version": 2, "source": "t",
            "elements": [{"id": "x", "type": "rectangle", "version": 1, "versionNonce": 1,
                          "index": "a1", "isDeleted": false}],
            "appState": {}, "files": {},
        })
        .to_string();
        let (bare, refusal) = http(&state, "PUT", "/api/fs/b.excalidraw?if_absent=1", &other).await;
        assert_eq!(bare, StatusCode::CONFLICT, "{refusal}");
        assert_eq!(refusal["current_authority_version"], 0, "{refusal}");
        let (named, _) = http(
            &state,
            "PUT",
            &format!(
                "/api/fs/b.excalidraw?if_absent=1&authority_version=0&expected_mtime_ns={token}"
            ),
            &other,
        )
        .await;
        assert_eq!(named, StatusCode::CONFLICT);
        let (equal, _) = http(&state, "PUT", "/api/fs/b.excalidraw?if_absent=1", board).await;
        assert_eq!(equal, StatusCode::OK);
        assert_eq!(
            canvas.session().http_read_view().authority_version,
            0,
            "nothing was applied"
        );
    }

    /// A live document session that holds no file time, with no file at its
    /// path ([`session_with_no_file_time`]). A tab that holds no token for
    /// the file writes create-only and meets the session's refusal, which
    /// names its version and object and no time. Overwrite of that refusal
    /// names both and asks for no create: the version of a named object says
    /// which text the write replaces, so the write lands, once, and the file
    /// holds it. A write that names another version or object is still the
    /// conflict, and one that names no object, or no version, still misses
    /// its precondition.
    #[tokio::test]
    async fn overwrite_of_a_refusal_by_a_session_with_no_file_time_lands_by_its_version() {
        let (_cfg, root, state) = divert_app();
        let (_page, mut frames, epoch) = session_with_no_file_time(&state, root.path()).await;

        // The tab reads the session's text and gets no time to name.
        let (read, answer) = http(&state, "GET", "/api/fs/n.md", "").await;
        assert_eq!(
            (
                read,
                answer["content"].as_str(),
                answer["authority_version"].as_u64(),
                answer["authority_epoch"].as_str(),
                answer["mtime_ns"].is_null(),
            ),
            (
                StatusCode::OK,
                Some("helloY"),
                Some(1),
                Some(epoch.as_str()),
                true
            ),
            "{answer}"
        );

        // Its save holds no token, so it creates only, and the session
        // refuses it, naming its version and object and no time.
        let named = |version: u64, object: &str| {
            format!("/api/fs/n.md?authority_version={version}&authority_epoch={object}")
        };
        let (refused, refusal) = http(
            &state,
            "PUT",
            &format!("{}&if_absent=1", named(1, &epoch)),
            "mine",
        )
        .await;
        assert_eq!(
            (
                refused,
                refusal["code"].as_str(),
                refusal["current_mtime"].is_null(),
                refusal["current_authority_version"].as_u64(),
                refusal["current_authority_epoch"].as_str(),
            ),
            (
                StatusCode::CONFLICT,
                Some("write_conflict"),
                true,
                Some(1),
                Some(epoch.as_str())
            ),
            "{refusal}"
        );

        let another = "00000000000000000000000000000000";
        let (stale, _) = http(&state, "PUT", &named(0, &epoch), "mine").await;
        let (other, _) = http(&state, "PUT", &named(1, another), "mine").await;
        let (unnamed, _) = http(&state, "PUT", "/api/fs/n.md?authority_version=1", "mine").await;
        let (versionless, _) = http(
            &state,
            "PUT",
            &format!("/api/fs/n.md?authority_epoch={epoch}"),
            "mine",
        )
        .await;
        assert_eq!(
            (stale, other, unnamed, versionless),
            (
                StatusCode::CONFLICT,
                StatusCode::CONFLICT,
                StatusCode::PRECONDITION_REQUIRED,
                StatusCode::PRECONDITION_REQUIRED,
            ),
            "another version, another object, no object, no version"
        );
        assert_eq!(
            session_text(&state, "n.md"),
            "helloY",
            "nothing refused was taken"
        );

        // Overwrite names the refusal's version and object, and no create.
        let (written, answer) = http(&state, "PUT", &named(1, &epoch), "mine").await;
        assert_eq!(
            (
                written,
                answer["authority_version"].as_u64(),
                answer["authority_epoch"].as_str(),
                answer["mtime_ns"].is_string(),
            ),
            (StatusCode::OK, Some(2), Some(epoch.as_str()), true),
            "{answer}"
        );
        assert_eq!(
            std::fs::read_to_string(root.path().join("n.md")).unwrap(),
            "mine"
        );
        let taken = drain(&mut frames)
            .iter()
            .filter(|frame| {
                frame["type"] == "updates" && frame["updates"][0]["clientID"] == "$http"
            })
            .count();
        assert_eq!(taken, 1, "the page heard the write once");
    }

    /// A live document session over `n.md` that holds no file time, with no
    /// file at its path: built over a file whose time is before 1970, which
    /// no file token names, as where the platform reports no time; a page's
    /// edit took it to "helloY", and the file was then deleted before the
    /// watcher told the session. The page's handle and frames, and the
    /// session's object.
    async fn session_with_no_file_time(
        state: &Arc<AppState>,
        root: &std::path::Path,
    ) -> (DocAttachHandle, UnboundedReceiver<String>, String) {
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("n.md", "hello").unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(root.join("n.md"))
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH - std::time::Duration::from_secs(86_400))
            .unwrap();
        let (page, mut frames, snapshot) = attach_page(state, "n.md", "w-page").await;
        let epoch = snapshot["epoch"].as_str().unwrap().to_string();
        assert_eq!(
            page.session().token(),
            None,
            "fixture: a file timed before 1970 gives the session no file time"
        );
        page.push(0, Some(&epoch), vec![update("page", json!([5, [0, "Y"]]))])
            .unwrap();
        std::fs::remove_file(root.join("n.md")).unwrap();
        drain(&mut frames);
        assert_eq!(
            (
                page.session().is_removed(),
                page.session().token(),
                session_text(state, "n.md"),
            ),
            (false, None, "helloY".to_string()),
            "fixture: the edit was taken, with no file time"
        );
        (page, frames, epoch)
    }

    /// What a version-only write over a file another program put at the path
    /// left: the session took nothing, the page heard nothing, and the file
    /// is the other program's.
    fn assert_took_nothing(
        state: &Arc<AppState>,
        root: &std::path::Path,
        page: &DocAttachHandle,
        frames: &mut UnboundedReceiver<String>,
    ) {
        let heard = drain(frames)
            .iter()
            .filter(|frame| frame["type"] == "updates")
            .count();
        assert_eq!(
            (
                session_text(state, "n.md"),
                page.session().http_read_view().authority_version,
                page.session().token(),
                heard,
                std::fs::read_to_string(root.join("n.md")).unwrap(),
            ),
            ("helloY".to_string(), 1, None, 0, "theirs\n".to_string()),
            "(session text, version, file time, updates heard, file)"
        );
    }

    /// The same session, when another program put a file at the path before
    /// the watcher told the session: Overwrite's write, naming the version
    /// and the object alone, would replace a file no one read. It is refused
    /// as a write over a changed disk is, naming that file's time, and
    /// nothing is taken.
    #[tokio::test]
    async fn a_version_only_write_over_a_file_another_program_put_there_takes_nothing() {
        let (_cfg, root, state) = divert_app();
        let (page, mut frames, epoch) = session_with_no_file_time(&state, root.path()).await;
        std::fs::write(root.path().join("n.md"), "theirs\n").unwrap();
        let theirs = std::fs::metadata(root.path().join("n.md"))
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
            .to_string();
        assert!(
            page.session().http_write_view().conflict_mtime_ns.is_none(),
            "fixture: the session has not met the file"
        );

        let (refused, refusal) = http(
            &state,
            "PUT",
            &format!("/api/fs/n.md?authority_version=1&authority_epoch={epoch}"),
            "mine",
        )
        .await;
        assert_eq!(
            (
                refused,
                refusal["code"].as_str(),
                refusal["disk_conflicted"].as_bool(),
                refusal["current_mtime_ns"].as_str(),
                refusal["current_authority_version"].as_u64(),
                refusal["current_authority_epoch"].as_str(),
            ),
            (
                StatusCode::CONFLICT,
                Some("write_conflict"),
                Some(true),
                Some(theirs.as_str()),
                Some(1),
                Some(epoch.as_str()),
            ),
            "{refusal}"
        );
        assert_took_nothing(&state, root.path(), &page, &mut frames);
    }

    /// The look at the path and the session's judgment run under the path's
    /// lock, which a classic write on the disk path holds from its last look
    /// through its rename: a file put at the path while another holder has
    /// the lock is seen.
    #[tokio::test]
    async fn a_version_only_write_looks_at_its_path_under_the_paths_lock() {
        let (_cfg, root, state) = divert_app();
        let (page, mut frames, epoch) = session_with_no_file_time(&state, root.path()).await;
        let held = state.doc_sessions.path_locks().lock("n.md").await;
        let write = tokio::spawn({
            let state = Arc::clone(&state);
            let uri = format!("/api/fs/n.md?authority_version=1&authority_epoch={epoch}");
            async move { http(&state, "PUT", &uri, "mine").await }
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while state.doc_sessions.path_locks().users("n.md") < 2 {
            assert!(
                !write.is_finished(),
                "the write was answered without waiting for the path's lock"
            );
            assert!(
                std::time::Instant::now() < deadline,
                "the write never waited for the path's lock"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        std::fs::write(root.path().join("n.md"), "theirs\n").unwrap();
        drop(held);
        let (status, body) = tokio::time::timeout(std::time::Duration::from_secs(10), write)
            .await
            .expect("the write is answered once the lock is let go")
            .unwrap();
        assert_eq!(
            (status, body["disk_conflicted"].as_bool()),
            (StatusCode::CONFLICT, Some(true)),
            "{body}"
        );
        assert_took_nothing(&state, root.path(), &page, &mut frames);
    }

    /// Not only a write the version alone decides: every write that names no
    /// file token, taken by a session that holds no file time, is held
    /// against the look at the path. One that names the base hash of the
    /// session's text, with or without the session's object, and one that
    /// sends the session's own text, over a file another program put at the
    /// path before the watcher told the session, are each refused as a
    /// changed disk is, naming that file's time, and nothing is taken.
    #[tokio::test]
    async fn a_tokenless_write_over_a_file_the_session_has_not_read_takes_nothing() {
        let base = hex(&chan_workspace::loaded_text_sha256("helloY"));
        let mut answers = Vec::new();
        let mut expected = Vec::new();
        for (arm, names_object, names_base, body) in [
            (
                "the base hash, the version and the object",
                true,
                true,
                "helloYZ",
            ),
            ("the base hash and the version", false, true, "helloYZ"),
            (
                "the session's own text, the version and the object",
                true,
                false,
                "helloY",
            ),
        ] {
            let (_cfg, root, state) = divert_app();
            let (page, mut frames, epoch) = session_with_no_file_time(&state, root.path()).await;
            std::fs::write(root.path().join("n.md"), "theirs\n").unwrap();
            let theirs = std::fs::metadata(root.path().join("n.md"))
                .unwrap()
                .modified()
                .unwrap()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
                .to_string();
            let mut uri = "/api/fs/n.md?authority_version=1".to_string();
            if names_object {
                uri.push_str(&format!("&authority_epoch={epoch}"));
            }
            if names_base {
                uri.push_str(&format!("&base_sha256={base}"));
            }

            let (refused, refusal) = http(&state, "PUT", &uri, body).await;
            let heard = drain(&mut frames)
                .iter()
                .filter(|frame| frame["type"] == "updates")
                .count();
            answers.push((
                arm,
                refused,
                refusal["code"].as_str().map(str::to_string),
                refusal["disk_conflicted"].as_bool(),
                refusal["current_mtime_ns"].as_str() == Some(theirs.as_str()),
                session_text(&state, "n.md"),
                page.session().http_read_view().authority_version,
                page.session().token(),
                heard,
                std::fs::read_to_string(root.path().join("n.md")).unwrap(),
            ));
            expected.push((
                arm,
                StatusCode::CONFLICT,
                Some("write_conflict".to_string()),
                Some(true),
                true,
                "helloY".to_string(),
                1,
                None,
                0,
                "theirs\n".to_string(),
            ));
        }
        assert_eq!(
            answers, expected,
            "(the write, its status, code and disk_conflicted, it names the file's time; the \
             session's text, version and file time, updates heard, the file)"
        );
    }

    /// The close's discard judges the file it takes, not its look at the
    /// path: a file another program writes after the look, into it or by
    /// putting a new file at the path, is found holding text once it is
    /// moved aside, goes back to its name, and the answer is 409. When
    /// another file took the name while the filled one was aside, that file
    /// keeps the name and the filled one is kept beside it, named in the
    /// answer. An empty file still goes to the trash under its own name, and
    /// nothing is left aside.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_empty_file_discard_keeps_a_file_written_after_its_look() {
        use chan_workspace::workspace::empty_removal_hooks::{at, Step};
        use std::io::Write as _;
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        for name in ["in-place.md", "replaced.md", "beside.md", "empty.md"] {
            workspace.write_text(name, "").unwrap();
        }
        let write_into = |name: &str| {
            let file = root.path().join(name);
            move || {
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(&file)
                    .unwrap()
                    .write_all(b"agent text\n")
                    .unwrap();
            }
        };
        let _in_place = at(
            &workspace.root().join("in-place.md"),
            Step::Looked,
            write_into("in-place.md"),
        );
        let _replaced = at(&workspace.root().join("replaced.md"), Step::Looked, {
            let workspace = Arc::clone(&workspace);
            move || workspace.write_text("replaced.md", "agent text\n").unwrap()
        });
        let _filled = at(
            &workspace.root().join("beside.md"),
            Step::Looked,
            write_into("beside.md"),
        );
        let _taken = at(&workspace.root().join("beside.md"), Step::MovedAside, {
            let file = root.path().join("beside.md");
            move || std::fs::write(&file, "another program's file\n").unwrap()
        });

        let mut answers = Vec::new();
        for name in ["in-place.md", "replaced.md", "beside.md", "empty.md"] {
            let (status, body) =
                http(&state, "DELETE", &format!("/api/fs/{name}?if_empty=1"), "").await;
            answers.push((
                name,
                status,
                body["code"].as_str().map(str::to_string),
                body["kept_as"].as_str().map(str::to_string),
                std::fs::read_to_string(root.path().join(name)).ok(),
            ));
        }
        let kept = |name, kept_as: Option<&str>, text: &str| {
            (
                name,
                StatusCode::CONFLICT,
                Some("file_not_empty".to_string()),
                kept_as.map(str::to_string),
                Some(text.to_string()),
            )
        };
        assert_eq!(
            answers,
            [
                kept("in-place.md", None, "agent text\n"),
                kept("replaced.md", None, "agent text\n"),
                kept(
                    "beside.md",
                    Some("beside copy.md"),
                    "another program's file\n"
                ),
                ("empty.md", StatusCode::NO_CONTENT, None, None, None),
            ],
            "(path, status, code, kept as, the file at the path after)"
        );
        assert_eq!(
            std::fs::read_to_string(root.path().join("beside copy.md")).ok(),
            Some("agent text\n".to_string()),
            "the filled file kept beside the name"
        );
        let trashed: Vec<String> = workspace
            .trash_list()
            .unwrap()
            .into_iter()
            .map(|entry| entry.original_path)
            .collect();
        assert_eq!(
            trashed,
            ["empty.md"],
            "the trash holds the empty file alone"
        );
        let left_aside: Vec<String> = std::fs::read_dir(root.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".chan-write-"))
            .collect();
        assert!(left_aside.is_empty(), "left aside: {left_aside:?}");
    }

    /// The close's discard notes its removal for the watcher, so the file
    /// leaving its path reads as the closing window's. A file it puts back,
    /// at its name or beside it, is not that window's write: the note is
    /// withdrawn before the file is back, so its return reads as any other
    /// program's create, as does the file another program put at the name.
    /// A file it removes stays noted for the closing window.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_empty_file_discard_notes_only_the_removal_it_makes() {
        use crate::self_writes::SelfWriteOrigin;
        use chan_workspace::workspace::empty_removal_hooks::{at, Step};
        use std::io::Write as _;
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        for name in ["kept.md", "beside.md", "empty.md"] {
            workspace.write_text(name, "").unwrap();
        }
        let write_into = |name: &str| {
            let file = root.path().join(name);
            move || {
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(&file)
                    .unwrap()
                    .write_all(b"agent text\n")
                    .unwrap();
            }
        };
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut hooks = vec![
            at(
                &workspace.root().join("kept.md"),
                Step::Looked,
                write_into("kept.md"),
            ),
            at(
                &workspace.root().join("beside.md"),
                Step::Looked,
                write_into("beside.md"),
            ),
            at(&workspace.root().join("beside.md"), Step::MovedAside, {
                let file = root.path().join("beside.md");
                move || std::fs::write(&file, "another program's file\n").unwrap()
            }),
        ];
        for (name, watched) in [
            ("kept.md", vec!["kept.md"]),
            ("beside.md", vec!["beside.md", "beside copy.md"]),
        ] {
            let (state, seen) = (Arc::clone(&state), Arc::clone(&seen));
            hooks.push(at(&workspace.root().join(name), Step::PutBack, move || {
                for path in watched {
                    let origin = state.self_writes.origin(path);
                    seen.lock().unwrap().push((path, origin));
                }
            }));
        }

        let mut answers = Vec::new();
        for name in ["kept.md", "beside.md", "empty.md"] {
            let (status, _) = http(
                &state,
                "DELETE",
                &format!("/api/fs/{name}?if_empty=1&w=w-closing"),
                "",
            )
            .await;
            answers.push((name, status));
        }
        drop(hooks);
        assert_eq!(
            answers,
            [
                ("kept.md", StatusCode::CONFLICT),
                ("beside.md", StatusCode::CONFLICT),
                ("empty.md", StatusCode::NO_CONTENT),
            ],
            "fixture: two files kept, the empty one removed"
        );
        assert_eq!(
            (
                seen.lock().unwrap().clone(),
                state.self_writes.origin("empty.md"),
            ),
            (
                vec![
                    ("kept.md", SelfWriteOrigin::Unnoted),
                    ("beside.md", SelfWriteOrigin::Unnoted),
                    ("beside copy.md", SelfWriteOrigin::Unnoted),
                ],
                SelfWriteOrigin::Window("w-closing".into()),
            ),
            "(each path's note as a file came back, the removed file's note)"
        );
    }

    /// The close's discard is a write like any other: while the workspace's
    /// editors are frozen (a removal's or a turn-off's hold, a reset, an
    /// import) it is refused as the classic writes are, 503 with a retry
    /// hint, and the file is kept.
    #[tokio::test]
    async fn an_empty_file_discard_waits_for_frozen_editors() {
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("e.md", "").unwrap();
        let frozen = state.doc_sessions.freeze();
        let (status, body) = http(&state, "DELETE", "/api/fs/e.md?if_empty=1", "").await;
        assert_eq!(
            (status, root.path().join("e.md").exists()),
            (StatusCode::SERVICE_UNAVAILABLE, true),
            "{body}"
        );
        drop(frozen);
        let (status, body) = http(&state, "DELETE", "/api/fs/e.md?if_empty=1", "").await;
        assert_eq!(
            (status, root.path().join("e.md").exists()),
            (StatusCode::NO_CONTENT, false),
            "{body}"
        );
    }

    /// The close's discard of a file whose live session holds text a page
    /// emptied writes nothing while the editors are frozen: the session's
    /// empty text is not written over the file, the answer is the frozen
    /// workspace's 503, and the file and the session keep what they held.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_empty_file_discard_writes_nothing_while_the_editors_are_frozen() {
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("n.md", "hello").unwrap();
        let (page, mut frames, snapshot) = attach_page(&state, "n.md", "w-page").await;
        let epoch = snapshot["epoch"].as_str().unwrap().to_string();
        page.push(0, Some(&epoch), vec![update("page", json!([[5]]))])
            .unwrap();
        drain(&mut frames);
        assert_eq!(
            session_text(&state, "n.md"),
            String::new(),
            "fixture: the session holds the emptied text, not yet written"
        );

        let frozen = state.doc_sessions.freeze();
        let (status, body) = http(&state, "DELETE", "/api/fs/n.md?if_empty=1", "").await;
        let file = std::fs::read_to_string(root.path().join("n.md")).ok();
        drop(frozen);
        assert_eq!(
            (status, file, session_text(&state, "n.md")),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Some("hello".to_string()),
                String::new()
            ),
            "(the answer, the file, the session's text) of a discard while the editors are \
             frozen: {body}"
        );
    }

    /// Another window's push into the clean session of an empty file while
    /// the discard has the file aside: the discard goes ahead, and the
    /// session keeps the pushed text and asks about the removal, as it does
    /// for any file removed under text it holds. Nothing pushed is lost.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_push_racing_an_empty_file_discard_is_kept_and_asked_about() {
        use chan_workspace::workspace::empty_removal_hooks::{at, Step};
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("e.md", "").unwrap();
        let (page, _frames, snapshot) = attach_page(&state, "e.md", "w-page").await;
        let (other, _other_frames, _) = attach_page(&state, "e.md", "w-other").await;
        let epoch = snapshot["epoch"].as_str().unwrap().to_string();
        let _push = at(
            &workspace.root().join("e.md"),
            Step::MovedAside,
            move || {
                other
                    .push(
                        0,
                        Some(&epoch),
                        vec![update("other", json!([[0, "typed"]]))],
                    )
                    .unwrap();
            },
        );

        let (status, body) = http(&state, "DELETE", "/api/fs/e.md?if_empty=1", "").await;
        assert_eq!(
            (status, root.path().join("e.md").exists()),
            (StatusCode::NO_CONTENT, false),
            "{body}"
        );
        let removed = WatchEvent::file(WatchKind::Removed, "e.md", WorkspaceGeneration::default());
        state
            .doc_sessions
            .reconcile_event(&workspace, removed)
            .await;
        page.session().test_backdate_pending_removal();
        state.doc_sessions.reconcile_pending(&workspace).await;
        assert_eq!(
            (
                page.session().authority_view().0,
                page.session().http_write_view().conflict_mtime_ns,
            ),
            ("typed".to_string(), Some(None)),
            "(the session's text, the removal it asks about)"
        );
    }

    /// A classic write's body enters a document session as every other text
    /// does, its line ends LF: a CRLF body puts no CR into the session or its
    /// file, and an unchanged save that spells the session's lines with CRLF
    /// is the session's own text, taken as equal whatever token it names.
    #[tokio::test]
    async fn a_crlf_classic_write_enters_a_session_as_lf() {
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("n.md", "a\nb\n").unwrap();
        workspace.write_text("m.md", "x\ny\n").unwrap();
        let (page, mut frames, snapshot) = attach_page(&state, "n.md", "w-page").await;
        let (other, mut other_frames, other_snapshot) = attach_page(&state, "m.md", "w-page").await;
        let (wrote, answer) = http(
            &state,
            "PUT",
            &format!(
                "/api/fs/n.md?expected_mtime_ns={}&authority_version=0&authority_epoch={}",
                snapshot["mtime_ns"].as_str().unwrap(),
                snapshot["epoch"].as_str().unwrap()
            ),
            "a\r\nb\r\nc\r\n",
        )
        .await;
        assert_eq!(wrote, StatusCode::OK, "{answer}");

        // The same lines in CRLF, naming a token the file no longer has.
        let (again, again_answer) = http(
            &state,
            "PUT",
            &format!(
                "/api/fs/m.md?expected_mtime_ns=1&authority_version=0&authority_epoch={}",
                other_snapshot["epoch"].as_str().unwrap()
            ),
            "x\r\ny\r\n",
        )
        .await;
        let changed = drain(&mut other_frames)
            .iter()
            .filter(|frame| frame["type"] == "updates")
            .count();
        drain(&mut frames);
        assert_eq!(
            (
                page.session().authority_view().0,
                std::fs::read_to_string(root.path().join("n.md")).unwrap(),
                again,
                again_answer["authority_version"].as_u64(),
                other.session().authority_view().0,
                changed,
            ),
            (
                "a\nb\nc\n".to_string(),
                "a\nb\nc\n".to_string(),
                StatusCode::OK,
                Some(0),
                "x\ny\n".to_string(),
                0,
            ),
            "(session text, file, the unchanged CRLF save's status and version, that \
             session's text, updates it made)"
        );
    }

    /// An attach to a removed session whose file is back (Save here, another
    /// program) before the watcher told the session: the file folds in under
    /// the path's lock first, so the page gets the file's text and no
    /// `removed`, and a page already attached stays live and holds the file.
    /// While the file is still absent the attach gets the removed session and
    /// `removed`. Documents and drawings alike.
    #[tokio::test]
    async fn an_attach_to_a_removed_session_whose_file_is_back_gets_the_file() {
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        let board = |id: &str| {
            json!({
                "type": "excalidraw", "version": 2, "source": "t",
                "elements": [{"id": id, "type": "rectangle", "version": 1, "versionNonce": 1,
                              "index": "a1", "isDeleted": false}],
                "appState": {}, "files": {},
            })
            .to_string()
        };
        workspace.write_text("n.md", "old text\n").unwrap();
        workspace.write_text("absent.md", "kept away\n").unwrap();
        workspace.write_text("b.excalidraw", &board("old")).unwrap();
        let (first, mut first_frames, _) = attach_page(&state, "n.md", "w-first").await;
        let (absent, _absent_frames, _) = attach_page(&state, "absent.md", "w-first").await;
        let mut canvas = state
            .scene_sessions
            .attach(&workspace, "b.excalidraw", "w-first")
            .await
            .unwrap();
        let _canvas_frames = canvas.take_frames();
        for name in ["n.md", "absent.md", "b.excalidraw"] {
            std::fs::remove_file(root.path().join(name)).unwrap();
            let removed =
                WatchEvent::file(WatchKind::Removed, name, WorkspaceGeneration::default());
            state
                .doc_sessions
                .reconcile_event(&workspace, removed.clone())
                .await;
            state
                .scene_sessions
                .reconcile_event(&workspace, removed)
                .await;
        }
        first.session().test_backdate_pending_removal();
        absent.session().test_backdate_pending_removal();
        canvas.session().test_backdate_pending_removal();
        state.doc_sessions.reconcile_pending(&workspace).await;
        state.scene_sessions.reconcile_pending(&workspace).await;
        assert!(
            first.session().is_removed()
                && absent.session().is_removed()
                && canvas.session().is_removed(),
            "fixture: every removal is held"
        );
        drain(&mut first_frames);

        // Save here puts the document back; another program the drawing.
        let (saved, answer) = http(&state, "PUT", "/api/fs/n.md?if_absent=1", "brand new\n").await;
        assert_eq!(saved, StatusCode::OK, "{answer}");
        std::fs::write(root.path().join("b.excalidraw"), board("new")).unwrap();

        let mut second = state
            .doc_sessions
            .attach(&workspace, "n.md", "w-second", None)
            .await
            .unwrap();
        let second_frames = drain(&mut second.take_frames());
        let mut still_absent = state
            .doc_sessions
            .attach(&workspace, "absent.md", "w-second", None)
            .await
            .unwrap();
        let absent_frames = drain(&mut still_absent.take_frames());
        let mut second_canvas = state
            .scene_sessions
            .attach(&workspace, "b.excalidraw", "w-second")
            .await
            .unwrap();
        let canvas_frames = drain(&mut second_canvas.take_frames());
        let first_heard = drain(&mut first_frames);
        let kinds = |frames: &[Value]| {
            frames
                .iter()
                .map(|frame| frame["type"].as_str().unwrap_or("").to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            (
                second_frames[0]["doc"].as_str(),
                second_frames[0]["mtime_ns"].is_string(),
                kinds(&second_frames).contains(&"removed".to_string()),
                canvas_frames[0]["elements"][0]["id"].as_str(),
                kinds(&canvas_frames).contains(&"removed".to_string()),
                first.session().authority_view().0,
                kinds(&first_heard).contains(&"closed".to_string()),
            ),
            (
                Some("brand new\n"),
                true,
                false,
                Some("new"),
                false,
                "brand new\n".to_string(),
                false,
            ),
            "(document snapshot, it names a file time, removed follows; drawing snapshot's \
             element, removed follows; the first page's session text, it heard closed)"
        );
        assert_eq!(
            (
                absent_frames[0]["doc"].as_str(),
                kinds(&absent_frames).contains(&"removed".to_string()),
            ),
            (Some("kept away\n"), true),
            "a file still absent: the removed session and removed"
        );
    }

    /// A removed session holds no text of its own: a file put back at its
    /// path folds in as it is, an empty one too, even right after the
    /// session's own write, when an empty read is otherwise waited out as a
    /// placeholder. A read serves the file, never the text the session held
    /// before the removal. Documents and drawings alike.
    #[tokio::test]
    async fn an_empty_file_back_at_a_removed_sessions_path_folds_in() {
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("n.md", "hello").unwrap();
        let (page, _frames, snapshot) = attach_page(&state, "n.md", "w-page").await;
        let board = r#"{"type":"excalidraw","version":2,"source":"t","elements":[],"appState":{},"files":{}}"#;
        workspace.write_text("b.excalidraw", board).unwrap();
        let mut canvas = state
            .scene_sessions
            .attach(&workspace, "b.excalidraw", "w-page")
            .await
            .unwrap();
        let _canvas_frames = canvas.take_frames();

        // Each session writes its file, so its echo of that write is fresh.
        let (wrote, answer) = http(
            &state,
            "PUT",
            &format!(
                "/api/fs/n.md?expected_mtime_ns={}&authority_version=0&authority_epoch={}",
                snapshot["mtime_ns"].as_str().unwrap(),
                snapshot["epoch"].as_str().unwrap()
            ),
            "hello there",
        )
        .await;
        assert_eq!(wrote, StatusCode::OK, "{answer}");
        let drawn = json!({
            "type": "excalidraw", "version": 2, "source": "t",
            "elements": [{"id": "stale", "type": "rectangle", "version": 1, "versionNonce": 1,
                          "index": "a1", "isDeleted": false}],
            "appState": {}, "files": {},
        })
        .to_string();
        let (wrote, answer) = http(
            &state,
            "PUT",
            &format!(
                "/api/fs/b.excalidraw?expected_mtime_ns={}&authority_version=0",
                canvas.session().token().unwrap()
            ),
            &drawn,
        )
        .await;
        assert_eq!(wrote, StatusCode::OK, "{answer}");

        // Both files go, the removals hold, and both come back empty.
        for name in ["n.md", "b.excalidraw"] {
            std::fs::remove_file(root.path().join(name)).unwrap();
            let removed =
                WatchEvent::file(WatchKind::Removed, name, WorkspaceGeneration::default());
            state
                .doc_sessions
                .reconcile_event(&workspace, removed.clone())
                .await;
            state
                .scene_sessions
                .reconcile_event(&workspace, removed)
                .await;
        }
        page.session().test_backdate_pending_removal();
        canvas.session().test_backdate_pending_removal();
        state.doc_sessions.reconcile_pending(&workspace).await;
        state.scene_sessions.reconcile_pending(&workspace).await;
        assert!(
            page.session().is_removed() && canvas.session().is_removed(),
            "fixture: both removals are held"
        );
        for name in ["n.md", "b.excalidraw"] {
            std::fs::write(root.path().join(name), "").unwrap();
        }
        crate::doc_sessions::reconcile_session(page.session(), &workspace).await;
        crate::scene_sessions::reconcile_session(canvas.session(), &workspace).await;

        let (_, read) = http(&state, "GET", "/api/fs/n.md", "").await;
        let (_, drawing) = http(&state, "GET", "/api/fs/b.excalidraw", "").await;
        assert_eq!(
            (
                read["content"].as_str(),
                page.session().authority_view().0,
                drawing["content"]
                    .as_str()
                    .is_some_and(|scene| scene.contains("stale")),
            ),
            (Some(""), String::new(), false),
            "(the document read, the document session's text, the drawing read holds the \
             element from before the removal)"
        );
    }

    /// A file back at a removed session's path that the session cannot take
    /// (bytes that are not UTF-8; for a drawing, text that is not a scene)
    /// leaves the session removed: it never comes back as a conflict over
    /// the text it let go, and keeps no record of that text. A read answers
    /// as it does for the same file at a path no session holds, and an
    /// attach meets the removed session, as while the file was absent.
    /// Documents and drawings.
    #[tokio::test]
    async fn a_file_back_that_cannot_be_read_leaves_a_removed_session_removed() {
        use crate::doc_sessions::recovery::{self, RecoveryKind};
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        let board = json!({
            "type": "excalidraw", "version": 2, "source": "t",
            "elements": [{"id": "let-go", "type": "rectangle", "version": 1, "versionNonce": 1,
                          "index": "a1", "isDeleted": false}],
            "appState": {}, "files": {},
        })
        .to_string();
        let binary: &[u8] = &[0xff, 0xfe, 0x00, 0x9f, b'\n'];
        let not_a_scene: &[u8] = b"this is not a drawing\n";
        // Each removed path, what comes back at it, and a path no session
        // holds where the same bytes are put.
        let paths: [(&str, &[u8], &str); 3] = [
            ("n.md", binary, "control.md"),
            ("b.excalidraw", not_a_scene, "control-b.excalidraw"),
            ("c.excalidraw", binary, "control-c.excalidraw"),
        ];
        workspace.write_text("n.md", "let go\n").unwrap();
        workspace.write_text("b.excalidraw", &board).unwrap();
        workspace.write_text("c.excalidraw", &board).unwrap();
        let (page, _frames, _) = attach_page(&state, "n.md", "w-first").await;
        let mut canvases = Vec::new();
        for name in ["b.excalidraw", "c.excalidraw"] {
            let mut canvas = state
                .scene_sessions
                .attach(&workspace, name, "w-first")
                .await
                .unwrap();
            let frames = canvas.take_frames();
            canvases.push((canvas, frames));
        }
        for (name, _, _) in paths {
            std::fs::remove_file(root.path().join(name)).unwrap();
            let removed =
                WatchEvent::file(WatchKind::Removed, name, WorkspaceGeneration::default());
            state
                .doc_sessions
                .reconcile_event(&workspace, removed.clone())
                .await;
            state
                .scene_sessions
                .reconcile_event(&workspace, removed)
                .await;
        }
        page.session().test_backdate_pending_removal();
        for (canvas, _) in &canvases {
            canvas.session().test_backdate_pending_removal();
        }
        state.doc_sessions.reconcile_pending(&workspace).await;
        state.scene_sessions.reconcile_pending(&workspace).await;
        let all_removed = |canvases: &[(crate::scene_sessions::SceneAttachHandle, _)]| {
            page.session().is_removed()
                && canvases
                    .iter()
                    .all(|(canvas, _)| canvas.session().is_removed())
        };
        assert!(all_removed(&canvases), "fixture: every removal is held");

        for (name, bytes, control) in paths {
            std::fs::write(root.path().join(name), bytes).unwrap();
            std::fs::write(root.path().join(control), bytes).unwrap();
            // The reads below compare whole answers, the file's time among
            // them, and two writes need not land on one time: the control
            // takes the time of the file back at the removed path.
            let modified = std::fs::metadata(root.path().join(name))
                .unwrap()
                .modified()
                .unwrap();
            std::fs::OpenOptions::new()
                .write(true)
                .open(root.path().join(control))
                .unwrap()
                .set_times(std::fs::FileTimes::new().set_modified(modified))
                .unwrap();
        }
        crate::doc_sessions::reconcile_session(page.session(), &workspace).await;
        for (canvas, _) in &canvases {
            crate::scene_sessions::reconcile_session(canvas.session(), &workspace).await;
        }
        let records = (
            recovery::list(&workspace, RecoveryKind::Document).unwrap(),
            recovery::list(&workspace, RecoveryKind::Scene).unwrap(),
        );
        assert_eq!(
            (all_removed(&canvases), records),
            (true, (Vec::new(), Vec::new())),
            "(every session still removed, the records kept) once the files came back"
        );

        // A read of each path answers as at the path no session holds.
        for (name, _, control) in paths {
            let (status, read) = http(&state, "GET", &format!("/api/fs/{name}"), "").await;
            let (expected, control_read) =
                http(&state, "GET", &format!("/api/fs/{control}"), "").await;
            assert_eq!(
                (status, read.to_string().replace(name, "PATH")),
                (expected, control_read.to_string().replace(control, "PATH")),
                "the read of {name} against the same file at {control}"
            );
        }

        // An attach meets the removed session and hears `removed`.
        let kinds = |frames: Vec<Value>| {
            frames
                .iter()
                .map(|frame| frame["type"].as_str().unwrap_or("").to_string())
                .collect::<Vec<_>>()
        };
        let mut second = state
            .doc_sessions
            .attach(&workspace, "n.md", "w-second", None)
            .await
            .unwrap();
        let mut heard = vec![kinds(drain(&mut second.take_frames()))];
        for name in ["b.excalidraw", "c.excalidraw"] {
            let mut canvas = state
                .scene_sessions
                .attach(&workspace, name, "w-second")
                .await
                .unwrap();
            heard.push(kinds(drain(&mut canvas.take_frames())));
        }
        assert_eq!(
            (
                heard
                    .iter()
                    .map(|kinds| kinds.contains(&"removed".to_string()))
                    .collect::<Vec<_>>(),
                all_removed(&canvases),
            ),
            (vec![true; 3], true),
            "(each attach heard removed, every session still removed): {heard:?}"
        );
    }

    /// A write that names a session's version or object and nothing of the
    /// file (no token, no base hash, no create-only), which only a session
    /// that holds no file time judges, finds no session to take it: the
    /// session closed, or turned removed and another program put the file
    /// back. Nothing it names says which file it would replace, so it creates
    /// only: a file at the path refuses it, naming that file's time, and the
    /// file is kept; with no file it is written. Documents and drawings alike.
    #[tokio::test]
    async fn a_write_naming_a_session_that_is_gone_creates_only() {
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        let object = "0123456789abcdef0123456789abcdef";
        let board = r#"{"type":"excalidraw","version":2,"source":"t","elements":[],"appState":{},"files":{}}"#;
        let theirs_board = json!({
            "type": "excalidraw", "version": 2, "source": "t",
            "elements": [{"id": "t", "type": "rectangle", "version": 1, "versionNonce": 1,
                          "index": "a1", "isDeleted": false}],
            "appState": {}, "files": {},
        })
        .to_string();
        workspace.write_text("n.md", "theirs\n").unwrap();
        workspace.write_text("b.excalidraw", &theirs_board).unwrap();
        let time_of = |name: &str| {
            std::fs::metadata(root.path().join(name))
                .unwrap()
                .modified()
                .unwrap()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
                .to_string()
        };

        // A session that turned removed, its file put back by another
        // program before the watcher told it.
        workspace.write_text("gone.md", "hello").unwrap();
        let (page, _frames, _) = attach_page(&state, "gone.md", "w-page").await;
        std::fs::remove_file(root.path().join("gone.md")).unwrap();
        let removed = WatchEvent::file(
            WatchKind::Removed,
            "gone.md",
            WorkspaceGeneration::default(),
        );
        state
            .doc_sessions
            .reconcile_event(&workspace, removed)
            .await;
        page.session().test_backdate_pending_removal();
        state.doc_sessions.reconcile_pending(&workspace).await;
        assert!(page.session().is_removed(), "fixture: the removal is held");
        std::fs::write(root.path().join("gone.md"), "theirs\n").unwrap();

        let mut answers = Vec::new();
        for (uri, body, file) in [
            (
                format!("/api/fs/n.md?authority_version=1&authority_epoch={object}"),
                "mine",
                "n.md",
            ),
            (
                format!("/api/fs/n.md?authority_epoch={object}"),
                "mine",
                "n.md",
            ),
            (
                format!("/api/fs/gone.md?authority_version=1&authority_epoch={object}"),
                "mine",
                "gone.md",
            ),
            (
                "/api/fs/b.excalidraw?authority_version=0".to_string(),
                board,
                "b.excalidraw",
            ),
        ] {
            let (status, refusal) = http(&state, "PUT", &uri, body).await;
            answers.push((
                file,
                status,
                refusal["code"].as_str().map(str::to_string),
                refusal["current_mtime_ns"].as_str().map(str::to_string),
            ));
        }
        let refused = |file: &'static str| {
            (
                file,
                StatusCode::CONFLICT,
                Some("write_conflict".to_string()),
                Some(time_of(file)),
            )
        };
        assert_eq!(
            answers,
            [
                refused("n.md"),
                refused("n.md"),
                refused("gone.md"),
                refused("b.excalidraw"),
            ],
            "(file, status, code, the time the refusal names)"
        );
        assert_eq!(
            (
                std::fs::read_to_string(root.path().join("n.md")).unwrap(),
                std::fs::read_to_string(root.path().join("gone.md")).unwrap(),
                std::fs::read_to_string(root.path().join("b.excalidraw")).unwrap(),
            ),
            (
                "theirs\n".to_string(),
                "theirs\n".to_string(),
                theirs_board.clone()
            ),
            "every file another program put there is kept"
        );

        // With no file at the path the write creates it.
        let (doc, _) = http(
            &state,
            "PUT",
            &format!("/api/fs/new.md?authority_version=1&authority_epoch={object}"),
            "mine",
        )
        .await;
        let (drawing, _) = http(
            &state,
            "PUT",
            "/api/fs/new.excalidraw?authority_version=0",
            board,
        )
        .await;
        assert_eq!(
            (
                doc,
                std::fs::read_to_string(root.path().join("new.md")).ok(),
                drawing,
                root.path().join("new.excalidraw").exists(),
            ),
            (
                StatusCode::OK,
                Some("mine".to_string()),
                StatusCode::OK,
                true
            )
        );
    }

    /// A write judged create-only, by `if_absent` or because it names a
    /// session that is gone, publishes only where no file is: a file another
    /// program puts at the path after the write's last look and before its
    /// rename refuses it as the write conflict naming that file's time, and
    /// that file is kept. The disk path's staged write and the draft path's
    /// one-step write alike.
    #[tokio::test]
    async fn a_create_only_write_never_replaces_a_file_that_appears_before_its_rename() {
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        let id = workspace.create_draft("d", "draft.md", "hello").unwrap();
        let object = "0123456789abcdef0123456789abcdef";
        let mut answers = Vec::new();
        let mut expected = Vec::new();
        for (rel, file, uri) in [
            (
                "absent.md",
                root.path().join("absent.md"),
                "/api/fs/absent.md?if_absent=1".to_string(),
            ),
            (
                "gone.md",
                root.path().join("gone.md"),
                format!("/api/fs/gone.md?authority_version=1&authority_epoch={object}"),
            ),
            (
                "d/new.md",
                workspace.drafts_dir().join("d/new.md"),
                format!("/api/fs/d/new.md?root=draft&draft_id={id}&if_absent=1"),
            ),
        ] {
            super::after_preflight_hold::set(workspace.root(), rel, {
                let file = file.clone();
                Box::new(move || std::fs::write(&file, "theirs\n").unwrap())
            });
            let (status, answer) = http(&state, "PUT", &uri, "mine\n").await;
            let theirs = std::fs::metadata(&file)
                .unwrap()
                .modified()
                .unwrap()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
                .to_string();
            answers.push((
                rel,
                status,
                answer["code"].as_str().map(str::to_string),
                answer["current_mtime_ns"].as_str() == Some(theirs.as_str()),
                std::fs::read_to_string(&file).unwrap(),
            ));
            expected.push((
                rel,
                StatusCode::CONFLICT,
                Some("write_conflict".to_string()),
                true,
                "theirs\n".to_string(),
            ));
        }
        assert_eq!(
            answers, expected,
            "(the path, the answer, its code, it names the time of the file that appeared, the \
             file) of each create-only write"
        );
    }

    /// Put "theirs\n" at `rel` in the next compare-and-swap write of it,
    /// after that write's last look and before its rename.
    fn theirs_before_publish(
        workspace: &chan_workspace::Workspace,
        rel: &str,
    ) -> chan_workspace::workspace::cas_write_hooks::HookGuard {
        let file = workspace.root().join(rel);
        chan_workspace::workspace::cas_write_hooks::before_publish(&file.clone(), move || {
            std::fs::write(&file, "theirs\n").unwrap()
        })
    }

    /// A session's write that names no file time creates its file only where
    /// none is: a file another program puts at the path after the write's
    /// last look and before its rename keeps its name and its bytes, and the
    /// session keeps its text, unwritten, to meet that file as a change on
    /// disk. The flusher's write of a session that holds no file time, and
    /// Overwrite of a conflict over the file's removal, whose write names no
    /// file time either.
    #[tokio::test]
    async fn a_session_write_naming_no_file_time_never_replaces_a_file_put_there_before_its_rename()
    {
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        let (page, _frames, _) = session_with_no_file_time(&state, root.path()).await;
        let hook = theirs_before_publish(&workspace, "n.md");
        let flushed = flush_session(page.session(), &workspace, &state.self_writes).await;
        drop(hook);
        let flusher = (
            flushed,
            std::fs::read_to_string(root.path().join("n.md")).unwrap(),
            session_text(&state, "n.md"),
        );

        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("o.md", "hello").unwrap();
        let (page, mut frames, snapshot) = attach_page(&state, "o.md", "w-page").await;
        let epoch = snapshot["epoch"].as_str().unwrap().to_string();
        page.push(0, Some(&epoch), vec![update("page", json!([5, [0, "Y"]]))])
            .unwrap();
        std::fs::remove_file(root.path().join("o.md")).unwrap();
        let removed = WatchEvent::file(WatchKind::Removed, "o.md", WorkspaceGeneration::default());
        state
            .doc_sessions
            .reconcile_event(&workspace, removed)
            .await;
        page.session().test_backdate_pending_removal();
        state.doc_sessions.reconcile_pending(&workspace).await;
        drain(&mut frames);
        assert_eq!(
            page.session().http_write_view().conflict_mtime_ns,
            Some(None),
            "fixture: the session holds a conflict over the file's removal"
        );
        let hook = theirs_before_publish(&workspace, "o.md");
        let (overwrote, _) = http(
            &state,
            "POST",
            "/api/session-conflicts/resolve",
            r#"{"path":"o.md","action":"overwrite"}"#,
        )
        .await;
        drop(hook);
        let overwrite = (
            overwrote,
            std::fs::read_to_string(root.path().join("o.md")).unwrap(),
            session_text(&state, "o.md"),
        );

        assert_eq!(
            (flusher, overwrite),
            (
                (false, "theirs\n".to_string(), "helloY".to_string()),
                (
                    StatusCode::CONFLICT,
                    "theirs\n".to_string(),
                    "helloY".to_string()
                ),
            ),
            "(the write's answer, the file, the session's text): the flusher's, then Overwrite's"
        );
    }

    /// The close of a tab whose live session the page emptied: the session
    /// writes the empty text on its own clock, and the discard that follows
    /// at once answers by that text, not by the file the session has not
    /// written yet. The discard has the session write first, finds the file
    /// empty and deletes it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_empty_file_discard_answers_by_the_text_its_session_will_write() {
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("n.md", "hello").unwrap();
        let (page, mut frames, snapshot) = attach_page(&state, "n.md", "w-page").await;
        let epoch = snapshot["epoch"].as_str().unwrap().to_string();
        page.push(0, Some(&epoch), vec![update("page", json!([[5]]))])
            .unwrap();
        drain(&mut frames);
        assert_eq!(
            (
                session_text(&state, "n.md"),
                std::fs::read_to_string(root.path().join("n.md")).unwrap(),
            ),
            (String::new(), "hello".to_string()),
            "fixture: the session holds the emptied text, not yet written"
        );

        let (status, body) = http(&state, "DELETE", "/api/fs/n.md?if_empty=1", "").await;
        assert_eq!(
            (status, root.path().join("n.md").exists()),
            (StatusCode::NO_CONTENT, false),
            "{body}"
        );
    }

    /// The close's discard of a file it found empty deletes the file only
    /// while it is still empty, as a read of it would find it: a file another
    /// writer filled since is kept, and the answer says so; an empty file a
    /// live session holds text for is kept too. An empty file is deleted.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_empty_file_discard_deletes_only_an_empty_file() {
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("empty.md", "").unwrap();
        workspace
            .write_text("filled.md", "an agent wrote this\n")
            .unwrap();
        workspace.write_text("live.md", "").unwrap();
        let (page, _frames, _) = attach_page(&state, "live.md", "w1").await;
        page.push(0, None, vec![update("c1", json!([[0, "typed"]]))])
            .unwrap();

        let (empty, _) = http(&state, "DELETE", "/api/fs/empty.md?if_empty=1", "").await;
        let (filled, filled_body) =
            http(&state, "DELETE", "/api/fs/filled.md?if_empty=1", "").await;
        let (live, live_body) = http(&state, "DELETE", "/api/fs/live.md?if_empty=1", "").await;
        assert_eq!(
            (
                empty,
                root.path().join("empty.md").exists(),
                filled,
                filled_body["code"].as_str(),
                std::fs::read_to_string(root.path().join("filled.md")).ok(),
                live,
                live_body["code"].as_str(),
                root.path().join("live.md").exists(),
                page.session().is_removed(),
            ),
            (
                StatusCode::NO_CONTENT,
                false,
                StatusCode::CONFLICT,
                Some("file_not_empty"),
                Some("an agent wrote this\n".to_string()),
                StatusCode::CONFLICT,
                Some("file_not_empty"),
                true,
                false,
            ),
            "(empty: answer, still there; filled: answer, code, text; live: answer, code, \
             still there, its session removed)"
        );
    }

    // ---- the early refusal reads what it may and looks again -------------

    async fn answered(response: axum::response::Response) -> (StatusCode, Value) {
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// A classic write of `n.md` naming the token `stale`, held with no body
    /// until the disk path has judged the file it found at its start.
    async fn put_judged_at_start(
        state: &Arc<AppState>,
        root: &std::path::Path,
        stale: i64,
    ) -> (
        tokio::task::JoinHandle<axum::response::Response>,
        futures::channel::mpsc::Sender<Result<Bytes, Infallible>>,
    ) {
        let judged = super::early_judgment_hold::watch(root, "n.md");
        let put = stalled_put(state, "n.md", Some(stale.to_string())).await;
        tokio::time::timeout(std::time::Duration::from_secs(30), judged)
            .await
            .expect("the write judged the file at its start")
            .unwrap();
        put
    }

    async fn finish_answered(
        put: tokio::task::JoinHandle<axum::response::Response>,
        mut body: futures::channel::mpsc::Sender<Result<Bytes, Infallible>>,
        content: &'static str,
    ) -> (StatusCode, Value) {
        body.send(Ok(Bytes::from_static(content.as_bytes())))
            .await
            .unwrap();
        drop(body);
        answered(put.await.unwrap()).await
    }

    /// A legacy text file just past the text write limit, and a body of its
    /// size with other text: the file stays rewritable at its own size, so a
    /// save of it is judged as any other. Its line ends are CRLFs, the first
    /// cut by the end of the first piece a judgment reads, the last at the
    /// file's end.
    fn past_the_text_write_limit() -> (String, String) {
        let limit = chan_workspace::TEXT_WRITE_LIMIT as usize;
        let piece = chan_workspace::BINARY_STREAM_CHUNK_SIZE;
        let body = |last: char| {
            let text = format!(
                "{}\r\n{}\r\n{last}",
                "a".repeat(piece - 1),
                "a".repeat(limit - piece - 3)
            );
            assert_eq!(
                (text.len(), &text.as_bytes()[piece - 1..=piece]),
                (limit + 1, &b"\r\n"[..])
            );
            text
        };
        (body('b'), body('c'))
    }

    /// Saves of a file past the text write limit, at `uri` (the file's
    /// write route with a query to add to), judged as any save is: an equal
    /// retry whose first attempt landed succeeds and names the file's token,
    /// a save naming a base the file does not hold (here the hash of its
    /// first `TEXT_WRITE_LIMIT` bytes alone) is refused, and a save naming
    /// the base the whole file holds is taken. `file` is the file on disk.
    async fn judge_saves_of_a_file_past_the_limit(
        state: &Arc<AppState>,
        uri: &str,
        file: &std::path::Path,
    ) {
        let (text, other) = past_the_text_write_limit();
        std::fs::write(file, &text).unwrap();
        let current = std::fs::metadata(file)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
            .to_string();
        let (retried, answer) =
            http(state, "PUT", &format!("{uri}expected_mtime_ns=1"), &text).await;
        assert_eq!(
            (retried, answer["mtime_ns"].as_str()),
            (StatusCode::OK, Some(current.as_str())),
            "an equal retry: {answer}"
        );
        let limit = chan_workspace::TEXT_WRITE_LIMIT as usize;
        let prefix = hex(&crate::self_writes::normalized_text_sha256(&text[..limit]));
        let (refused, answer) = http(
            state,
            "PUT",
            &format!("{uri}expected_mtime_ns=1&base_sha256={prefix}"),
            &other,
        )
        .await;
        assert_eq!(
            refused,
            StatusCode::CONFLICT,
            "a base of the first bytes: {answer}"
        );
        let base = hex(&crate::self_writes::normalized_text_sha256(&text));
        let (saved, answer) = http(
            state,
            "PUT",
            &format!("{uri}expected_mtime_ns=1&base_sha256={base}"),
            &other,
        )
        .await;
        assert_eq!(saved, StatusCode::OK, "a base of the whole file: {answer}");
        assert_eq!(std::fs::read_to_string(file).unwrap(), other);
    }

    /// A workspace file past the text write limit is judged whole.
    #[tokio::test]
    async fn a_file_past_the_text_write_limit_is_judged_whole() {
        let (_cfg, root, state) = divert_app();
        judge_saves_of_a_file_past_the_limit(
            &state,
            "/api/fs/big.md?",
            &root.path().join("big.md"),
        )
        .await;
    }

    /// A draft's file past the text write limit is judged whole too.
    #[tokio::test]
    async fn a_draft_past_the_text_write_limit_is_judged_whole() {
        let (_cfg, _root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        let id = workspace.create_draft("big", "draft.md", "seed").unwrap();
        judge_saves_of_a_file_past_the_limit(
            &state,
            &format!("/api/fs/big/draft.md?root=draft&draft_id={id}&"),
            &workspace.drafts_dir().join("big/draft.md"),
        )
        .await;
    }

    /// PUT `body` to `uri` streamed in chunks of `chunk` bytes, as a page's
    /// upload arrives.
    async fn put_in_chunks(
        state: &Arc<AppState>,
        uri: &str,
        body: &str,
        chunk: usize,
    ) -> (StatusCode, Value) {
        let chunks: Vec<Result<Bytes, Infallible>> = body
            .as_bytes()
            .chunks(chunk)
            .map(|piece| Ok(Bytes::copy_from_slice(piece)))
            .collect();
        let request = axum::http::Request::builder()
            .method("PUT")
            .uri(uri)
            .header(
                axum::http::header::CONTENT_TYPE,
                "text/plain; charset=utf-8",
            )
            .body(Body::from_stream(futures::stream::iter(chunks)))
            .unwrap();
        let response = tower::ServiceExt::oneshot(crate::router(state.clone()), request)
            .await
            .unwrap();
        answered(response).await
    }

    /// Judging a save of a file several times the text write limit reads the
    /// file through its readers a chunk at a time: through an equal retry,
    /// which the file's bytes under each arriving chunk of the body judge
    /// early and the file's hash judges at the end, and a save naming its
    /// base, whose hash is the file's read at the start and at the end, no
    /// piece the readers are handed is larger than a chunk of the core's
    /// read, and the whole file passes through them. It checks the size of
    /// the pieces and that the readers are used, not what the write keeps:
    /// a reader that kept every piece it was handed would pass it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn judging_a_save_reads_the_file_a_chunk_at_a_time() {
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        let limit = 4 * chan_workspace::TEXT_WRITE_LIMIT as usize;
        let text = format!("{}\r\nb", "a".repeat(limit));
        let other = format!("{}\r\nc", "a".repeat(limit));
        let size = text.len() as u64;
        let base = hex(&crate::self_writes::normalized_text_sha256(&text));
        std::fs::write(root.path().join("big.md"), &text).unwrap();
        let id = workspace.create_draft("big", "draft.md", "seed").unwrap();
        std::fs::write(workspace.drafts_dir().join("big/draft.md"), &text).unwrap();
        // The core's own streaming chunk, not the constant the route reads
        // with, bounds what a read may hand over at once.
        let chunk = chan_workspace::BINARY_STREAM_CHUNK_SIZE;
        for (rel, uri) in [
            ("big.md", "/api/fs/big.md?".to_string()),
            (
                "big/draft.md",
                format!("/api/fs/big/draft.md?root=draft&draft_id={id}&"),
            ),
        ] {
            for (save, query, body) in [
                ("an equal retry", "expected_mtime_ns=1".to_string(), &text),
                (
                    "a save naming its base",
                    format!("expected_mtime_ns=1&base_sha256={base}"),
                    &other,
                ),
            ] {
                let watched = super::judged_reads::watch(workspace.root(), rel);
                let (status, answer) =
                    put_in_chunks(&state, &format!("{uri}{query}"), body, chunk).await;
                let reads = watched
                    .recv_timeout(std::time::Duration::from_secs(30))
                    .expect("the judgment was watched");
                assert_eq!(status, StatusCode::OK, "{rel}, {save}: {answer}");
                assert!(
                    reads.largest <= chunk + 3 && reads.bytes >= 2 * size,
                    "{rel}, {save}: the largest piece of the file in hand was {} bytes, \
                     and {} bytes were read in all, of a file of {size}",
                    reads.largest,
                    reads.bytes
                );
            }
        }
    }

    /// An equal body answers the token of the file it was compared with, on
    /// the workspace and the draft disk paths alike: a writer that stored the
    /// same text after the write's last look at the file's stat leaves a
    /// token the next save must name.
    #[tokio::test]
    async fn an_equal_disk_body_answers_the_token_of_the_file_it_read() {
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("n.md", "hello").unwrap();
        let id = workspace.create_draft("d", "draft.md", "hello").unwrap();
        let past = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        for (rel, file, uri) in [
            ("n.md", root.path().join("n.md"), "/api/fs/n.md".to_string()),
            (
                "d/draft.md",
                workspace.drafts_dir().join("d/draft.md"),
                format!("/api/fs/d/draft.md?root=draft&draft_id={id}"),
            ),
        ] {
            super::after_preflight_hold::set(
                workspace.root(),
                rel,
                Box::new(move || {
                    std::fs::write(&file, "hello").unwrap();
                    std::fs::OpenOptions::new()
                        .write(true)
                        .open(&file)
                        .unwrap()
                        .set_times(std::fs::FileTimes::new().set_modified(past))
                        .unwrap();
                }),
            );
            let (status, answer) = http(&state, "PUT", &uri, "hello").await;
            assert_eq!(
                (status, answer["mtime_ns"].as_str()),
                (StatusCode::OK, Some("1000000000000000000")),
                "{rel}: {answer}"
            );
        }
    }

    /// A save sent again after its answer was lost, whose first attempt
    /// lands while the retry's body is arriving: the retry's stale token was
    /// refused at its start, but the file holds its body by the time the
    /// body differs from what the start saw, so it succeeds as an equal body
    /// and names the file's token.
    #[tokio::test]
    async fn a_retry_whose_first_attempt_lands_while_its_body_arrives_succeeds() {
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("n.md", "hello").unwrap();
        let stale = workspace.stat("n.md").unwrap().mtime_ns.unwrap();
        advance_mtime(root.path(), "n.md");
        let (retry, body) = put_judged_at_start(&state, root.path(), stale).await;
        // The first attempt lands.
        workspace.write_text("n.md", "helloY").unwrap();
        advance_mtime(root.path(), "n.md");
        let landed = mtime_ns(root.path(), "n.md");
        let (status, answer) = finish_answered(retry, body, "helloY").await;
        assert_eq!(
            (status, answer["mtime_ns"].as_str()),
            (StatusCode::OK, Some(landed.to_string().as_str())),
            "{answer}"
        );
    }

    /// The same retry when the file changed to other text meanwhile is
    /// refused, naming the token of the file as it is at the refusal.
    #[tokio::test]
    async fn an_early_refusal_names_the_file_as_it_is_when_the_body_differs() {
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("n.md", "hello").unwrap();
        let stale = workspace.stat("n.md").unwrap().mtime_ns.unwrap();
        advance_mtime(root.path(), "n.md");
        let (retry, body) = put_judged_at_start(&state, root.path(), stale).await;
        workspace.write_text("n.md", "theirs").unwrap();
        advance_mtime(root.path(), "n.md");
        let now = mtime_ns(root.path(), "n.md");
        let (status, answer) = finish_answered(retry, body, "helloY").await;
        assert_eq!(
            (status, answer["current_mtime_ns"].as_str()),
            (StatusCode::CONFLICT, Some(now.to_string().as_str())),
            "{answer}"
        );
        assert_eq!(
            std::fs::read_to_string(root.path().join("n.md")).unwrap(),
            "theirs"
        );
    }

    // ---- rules a deletion would leave green otherwise --------------------

    /// The late write of the fence test naming the base hash of the text the
    /// snapshot holds, as a page sends it: the fence holds before the base
    /// hash is looked at.
    #[tokio::test]
    async fn a_write_naming_its_base_that_arrived_before_a_first_attach_is_fenced() {
        let (_cfg, _root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("n.md", "hello").unwrap();
        let (_other, _other_frames, _) = attach_page(&state, "n.md", "w-other").await;
        let (_, read) = http(&state, "GET", "/api/fs/n.md", "").await;
        let version = read["authority_version"].as_u64().expect("a version");
        let epoch = read["authority_epoch"].as_str().expect("an id").to_string();
        let token = read["mtime_ns"].as_str().expect("a token").to_string();
        let (put, body) = stalled_put_query(
            &state,
            "n.md",
            WriteFileQuery {
                expected_mtime_ns: Some(token),
                authority_version: Some(version),
                authority_epoch: Some(epoch.clone()),
                base_sha256: Some(hex(&crate::self_writes::normalized_text_sha256("hello"))),
                ..WriteFileQuery::default()
            },
        )
        .await;
        let (page, mut frames, snapshot) = attach_page(&state, "n.md", "w-page").await;
        assert_eq!(snapshot["doc"], "hello");
        let written = finish(put, body, "helloY").await;
        let answered = push_y_as_collab_does(&page, &mut frames, &epoch, version);
        assert_eq!(
            (written, session_text(&state, "n.md").as_str()),
            (StatusCode::CONFLICT, "helloY"),
            "the page heard {answered:?}"
        );
    }

    /// The tenant's own build loads a workspace's recovery records before it
    /// serves: right after it is built, before any attach, a read serves the
    /// text the record kept, with a version.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_built_tenant_serves_a_recovered_record_before_any_attach() {
        let config = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let library = chan_workspace::Library::open_at(config.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let workspace = library.open_workspace(root.path()).unwrap();
        workspace.write_text("n.md", "hello").unwrap();
        workspace.stop_open_recovery();
        {
            // A process that recorded Y and ended before its disk write.
            let before = Arc::new(DocRegistry::new());
            let mut page = before
                .attach(&workspace, "n.md", "w-page", None)
                .await
                .unwrap();
            let _frames = page.take_frames();
            page.push(0, None, vec![update("page", json!([5, [0, "Y"]]))])
                .unwrap();
            before
                .flush_pass(&workspace, &crate::self_writes::SelfWrites::new())
                .await;
        }
        let serve = crate::ServeConfig {
            addr: ([127, 0, 0, 1], 0).into(),
            prefix: String::new(),
            no_token: true,
            idle_timeout: None,
            open_browser: false,
            search_aggression: None,
            settings_disabled: false,
            verbose: false,
        };
        let mut artifacts = crate::build_app(
            library,
            workspace,
            &serve,
            Default::default(),
            chan_library::UnserveMode::Unsupported,
            None,
        )
        .await
        .unwrap();
        let state = artifacts.state.clone();
        let (status, read) = http(&state, "GET", "/api/fs/n.md", "").await;
        artifacts.tasks.shutdown().await;
        drop(artifacts.mcp_bridge.take());
        assert_eq!(
            (
                status,
                read["content"].as_str(),
                read["authority_version"].is_u64()
            ),
            (StatusCode::OK, Some("helloY"), true),
            "{read}"
        );
    }

    /// The path's lock spans a first attach from its disk read to its
    /// insert: a classic write whose body is whole waits there, then meets
    /// the session and is refused, so no session holds a read the file has
    /// moved past.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_disk_write_waits_for_an_attach_between_its_read_and_its_insert() {
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("n.md", "hello").unwrap();
        let token = workspace.stat("n.md").unwrap().mtime_ns.unwrap();
        let (entered, at_insert) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        state
            .doc_sessions
            .test_hold_next_build(crate::doc_sessions::RecordGate {
                entered,
                release: released,
            });
        let attach = {
            let (state, workspace) = (state.clone(), workspace.clone());
            tokio::spawn(async move {
                state
                    .doc_sessions
                    .attach(&workspace, "n.md", "w-page", None)
                    .await
                    .map(|mut handle| (handle.take_frames(), handle))
            })
        };
        at_insert.await.unwrap();
        let put = {
            let state = state.clone();
            let uri = format!("/api/fs/n.md?expected_mtime_ns={token}");
            tokio::spawn(async move { http(&state, "PUT", &uri, "helloW").await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let waited = !put.is_finished();
        release.send(()).unwrap();
        let (written, answer) = put.await.unwrap();
        let (_frames, _handle) = attach.await.unwrap().unwrap();
        assert_eq!(
            (
                waited,
                written,
                session_text(&state, "n.md").as_str(),
                std::fs::read_to_string(root.path().join("n.md"))
                    .unwrap()
                    .as_str(),
            ),
            (true, StatusCode::CONFLICT, "hello", "hello"),
            "the write answered {answer}"
        );
    }

    /// The names in `dir` the atomic writer reserves for its temporaries.
    fn write_temporaries(dir: &std::path::Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .filter(|name| name.starts_with(".chan-write-"))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Whether `dir` holds a temporary of the atomic writer with bytes in
    /// it: a staged body, not the empty probe a writability check makes and
    /// removes in the same folder.
    fn holds_a_staged_body(dir: &std::path::Path) -> bool {
        std::fs::read_dir(dir).is_ok_and(|entries| {
            entries.filter_map(Result::ok).any(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".chan-write-")
                    && entry.metadata().is_ok_and(|meta| meta.len() > 0)
            })
        })
    }

    /// A disk-path write commits only into the folder it was judged in. Its
    /// body is staged beside the file before the path's lock is taken; if
    /// the file's folder is rotated meanwhile (moved aside, a new one with
    /// the file put at its path) or moved out of the workspace, the write
    /// answers the write conflict naming the file at the path now, the file
    /// at the path keeps its text, nothing is written into the moved folder
    /// or outside the workspace, the temporary is gone, and no folder is
    /// made at the path of one moved out.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_staged_write_whose_folder_moved_commits_nothing() {
        for outside in [false, true] {
            let (_cfg, root, state) = divert_app();
            let workspace = state.try_workspace().unwrap();
            workspace.write_text("notes/a.md", "base").unwrap();
            let away = tempfile::TempDir::new().unwrap();
            let notes = root.path().join("notes");
            let moved = if outside {
                away.path().join("moved")
            } else {
                root.path().join("notes_bak")
            };
            let judged = super::early_judgment_hold::watch(workspace.root(), "notes/a.md");
            let (tx, put) = put_arriving(&state, "/api/fs/notes/a.md".to_string(), "new ".into());
            tokio::time::timeout(std::time::Duration::from_secs(10), judged)
                .await
                .expect("fixture: the write judged the file at its start")
                .expect("fixture: the judgment's signal");
            // The body's temporary, its first chunk in it.
            let staged = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while !holds_a_staged_body(&notes) {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            })
            .await;
            assert!(
                staged.is_ok(),
                "fixture: the body's temporary in the folder"
            );
            std::fs::rename(&notes, &moved).unwrap();
            if !outside {
                std::fs::create_dir(&notes).unwrap();
                std::fs::write(notes.join("a.md"), "base").unwrap();
            }
            tx.send(Ok(Bytes::from_static(b"text"))).unwrap();
            drop(tx);
            let status = put_answered(put).await;
            assert_eq!(
                (
                    status,
                    std::fs::read_to_string(notes.join("a.md")).ok(),
                    std::fs::read_to_string(moved.join("a.md")).unwrap(),
                    write_temporaries(&moved),
                    notes.is_dir(),
                ),
                (
                    StatusCode::CONFLICT,
                    (!outside).then(|| "base".to_string()),
                    "base".to_string(),
                    Vec::<String>::new(),
                    !outside,
                ),
                "(the answer, the file at the path, the file in the moved folder, temporaries \
                 left there, a folder at the path) after a write whose folder was {} while its \
                 body arrived",
                if outside {
                    "moved out of the workspace"
                } else {
                    "rotated"
                }
            );
        }
    }

    /// A refused write makes no folder, and a folder replaced by a file is
    /// refused as a folder gone is. A write the file refused at its start
    /// unless its body matches (a stale token) judges the file again when a
    /// chunk differs; its folder moved out of the workspace by then, that
    /// look makes no folder, and the write is the conflict with no folder
    /// left at the path. A folder replaced by a regular file while the body
    /// arrives is the same conflict, the file kept, whether the write met it
    /// at that judgment or at its commit.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_write_whose_folder_went_makes_no_folder_and_is_the_conflict() {
        let mut answers = Vec::new();
        let mut expected = Vec::new();
        for (stale, replaced) in [(true, false), (true, true), (false, true)] {
            let (_cfg, root, state) = divert_app();
            let workspace = state.try_workspace().unwrap();
            workspace.write_text("notes/a.md", "base").unwrap();
            let token = workspace.stat("notes/a.md").unwrap().mtime_ns.unwrap();
            let named = if stale { token + 1 } else { token };
            let away = tempfile::TempDir::new().unwrap();
            let notes = root.path().join("notes");
            let judged = super::early_judgment_hold::watch(workspace.root(), "notes/a.md");
            let (tx, put) = put_arriving(
                &state,
                format!("/api/fs/notes/a.md?expected_mtime_ns={named}"),
                "base".into(),
            );
            tokio::time::timeout(std::time::Duration::from_secs(10), judged)
                .await
                .expect("fixture: the write judged the file at its start")
                .expect("fixture: the judgment's signal");
            // The body's temporary, its first chunk in it: the file holds
            // that chunk, so a stale write goes on streaming.
            let staged = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while !holds_a_staged_body(&notes) {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            })
            .await;
            assert!(
                staged.is_ok(),
                "fixture: the body's temporary in the folder"
            );
            std::fs::rename(&notes, away.path().join("moved")).unwrap();
            if replaced {
                std::fs::write(&notes, "not a folder\n").unwrap();
            }
            tx.send(Ok(Bytes::from_static(b" and more"))).unwrap();
            drop(tx);
            let status = put_answered(put).await;
            let arm = format!(
                "a {} write whose folder was {}",
                if stale { "stale" } else { "current" },
                if replaced {
                    "replaced by a file"
                } else {
                    "moved out of the workspace"
                }
            );
            answers.push((
                arm.clone(),
                status,
                notes.is_dir(),
                std::fs::read_to_string(&notes).ok(),
            ));
            expected.push((
                arm,
                StatusCode::CONFLICT,
                false,
                replaced.then(|| "not a folder\n".to_string()),
            ));
        }
        assert_eq!(
            answers, expected,
            "(the write, its answer, a folder at the path, the file there) after its folder went \
             while its body arrived"
        );
    }

    /// A drawing session in the removed state serves no read either.
    #[tokio::test]
    async fn a_read_of_a_removed_drawing_session_goes_to_the_disk() {
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        let board = r#"{"type":"excalidraw","version":2,"source":"t","elements":[],"appState":{},"files":{}}"#;
        workspace.write_text("b.excalidraw", board).unwrap();
        let mut canvas = state
            .scene_sessions
            .attach(&workspace, "b.excalidraw", "w-page")
            .await
            .unwrap();
        let _frames = canvas.take_frames();
        std::fs::remove_file(root.path().join("b.excalidraw")).unwrap();
        let removed = WatchEvent::file(
            WatchKind::Removed,
            "b.excalidraw",
            WorkspaceGeneration::default(),
        );
        state
            .scene_sessions
            .reconcile_event(&workspace, removed)
            .await;
        canvas.session().test_backdate_pending_removal();
        state.scene_sessions.reconcile_pending(&workspace).await;
        assert!(canvas.session().is_removed());

        let (gone, _) = http(&state, "GET", "/api/fs/b.excalidraw", "").await;
        assert_eq!(gone, StatusCode::NOT_FOUND);
        std::fs::write(root.path().join("b.excalidraw"), board).unwrap();
        let (back, read) = http(&state, "GET", "/api/fs/b.excalidraw", "").await;
        assert_eq!(back, StatusCode::OK);
        assert_eq!(read["content"], board);
        assert!(read["authority_version"].is_null(), "{read}");
    }

    /// A Reload of a session that holds text its gone file lacks lets that
    /// text go, and the resolve route answers as a read of the path does once
    /// the session is removed: the file is gone, 404, and the let-go text is
    /// never answered as the file's, with no file time. Documents and
    /// drawings.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reload_over_a_gone_file_answers_the_file_gone() {
        for drawing in [false, true] {
            let (_cfg, root, state) = divert_app();
            let workspace = state.try_workspace().unwrap();
            let (path, seed) = if drawing {
                ("b.excalidraw", BOARD)
            } else {
                ("a.md", "one\n")
            };
            workspace.write_text(path, seed).unwrap();
            let removed =
                WatchEvent::file(WatchKind::Removed, path, WorkspaceGeneration::default());
            let held: Box<dyn std::any::Any + Send> = if drawing {
                let mut canvas = state
                    .scene_sessions
                    .attach(&workspace, path, "w1")
                    .await
                    .unwrap();
                let frames = canvas.take_frames();
                canvas.push(vec![element("typed", 1)], None, None).unwrap();
                std::fs::remove_file(root.path().join(path)).unwrap();
                state
                    .scene_sessions
                    .reconcile_event(&workspace, removed)
                    .await;
                canvas.session().test_backdate_pending_removal();
                state.scene_sessions.reconcile_pending(&workspace).await;
                assert!(
                    canvas
                        .session()
                        .http_write_view()
                        .conflict_mtime_ns
                        .is_some(),
                    "fixture: the drawing holds its removal as a conflict"
                );
                Box::new((canvas, frames))
            } else {
                let mut page = state
                    .doc_sessions
                    .attach(&workspace, path, "w1", None)
                    .await
                    .unwrap();
                let frames = page.take_frames();
                page.push(0, None, vec![update("c1", json!([4, [0, "peer typed\n"]]))])
                    .unwrap();
                std::fs::remove_file(root.path().join(path)).unwrap();
                state
                    .doc_sessions
                    .reconcile_event(&workspace, removed)
                    .await;
                page.session().test_backdate_pending_removal();
                state.doc_sessions.reconcile_pending(&workspace).await;
                assert!(
                    page.session().http_write_view().conflict_mtime_ns.is_some(),
                    "fixture: the document holds its removal as a conflict"
                );
                Box::new((page, frames))
            };
            let (status, body) = http(
                &state,
                "POST",
                "/api/session-conflicts/resolve",
                &json!({ "path": path, "action": "reload" }).to_string(),
            )
            .await;
            let (read, _) = http(&state, "GET", &format!("/api/fs/{path}"), "").await;
            assert_eq!(
                (status, body.get("content").is_some(), read),
                (StatusCode::NOT_FOUND, false, StatusCode::NOT_FOUND),
                "(the reload's answer, it answered text, a read after it) for a {} whose \
                 file is gone: {body}",
                if drawing { "drawing" } else { "document" }
            );
            drop(held);
        }
    }

    // ---- a write the editors' closes and stops race --------------------

    const BOARD: &str =
        r#"{"type":"excalidraw","version":2,"source":"t","elements":[],"appState":{},"files":{}}"#;

    /// A drawing's file body holding one element `id`.
    fn board_with(id: &str) -> String {
        json!({
            "type": "excalidraw", "version": 2, "source": "t",
            "elements": [{
                "id": id, "type": "rectangle", "version": 1, "versionNonce": 1,
                "index": "a1", "isDeleted": false,
            }],
            "appState": {}, "files": {},
        })
        .to_string()
    }

    /// One element `id`, as a canvas pushes it.
    fn element(id: &str, version: u64) -> Value {
        json!({
            "id": id, "type": "rectangle", "version": version, "versionNonce": version,
            "index": "a1", "isDeleted": false,
        })
    }

    type ArrivingBody = tokio::sync::mpsc::UnboundedSender<Result<Bytes, std::io::Error>>;

    /// A PUT to `uri` through the tenant's router whose body is still
    /// arriving: `first` is sent now, and the body ends when the returned
    /// sender is dropped.
    fn put_arriving(
        state: &Arc<AppState>,
        uri: String,
        first: String,
    ) -> (
        ArrivingBody,
        tokio::task::JoinHandle<axum::response::Response>,
    ) {
        use axum::http::Request;
        use tower::ServiceExt;
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Result<Bytes, std::io::Error>>();
        tx.send(Ok(Bytes::from(first))).unwrap();
        let stream =
            futures::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|c| (c, rx)) });
        let app = crate::router(state.clone());
        let put = tokio::spawn(async move {
            app.oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(uri)
                    .body(Body::from_stream(stream))
                    .unwrap(),
            )
            .await
            .unwrap()
        });
        (tx, put)
    }

    async fn put_answered(put: tokio::task::JoinHandle<axum::response::Response>) -> StatusCode {
        tokio::time::timeout(std::time::Duration::from_secs(10), put)
            .await
            .expect("the write answered")
            .unwrap()
            .status()
    }

    /// A classic write whose body is arriving while a turn-off or a removal
    /// freezes the editors and closes the session that took it takes
    /// nothing and writes nothing: the editors are frozen through the close
    /// and the teardown that follows, so the write is refused as frozen (503)
    /// and is not judged again on the disk path, where it would land over
    /// the text the close wrote. Documents and drawings.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_classic_write_across_a_frozen_close_takes_nothing() {
        for drawing in [false, true] {
            let (_cfg, _root, state) = divert_app();
            let workspace = state.try_workspace().unwrap();
            let (path, body, kept) = if drawing {
                workspace.write_text("b.excalidraw", BOARD).unwrap();
                ("b.excalidraw", board_with("clobber"), "\"live\"")
            } else {
                workspace.write_text("a.md", "base").unwrap();
                ("a.md", "clobber".to_string(), "base live")
            };
            let page: Box<dyn std::any::Any + Send> = if drawing {
                let mut canvas = state
                    .scene_sessions
                    .attach(&workspace, path, "w1")
                    .await
                    .unwrap();
                let frames = canvas.take_frames();
                canvas.push(vec![element("live", 1)], None, None).unwrap();
                crate::scene_sessions::flush_session(
                    canvas.session(),
                    &workspace,
                    &state.self_writes,
                )
                .await;
                Box::new((canvas, frames))
            } else {
                let mut page = state
                    .doc_sessions
                    .attach(&workspace, path, "w1", None)
                    .await
                    .unwrap();
                let frames = page.take_frames();
                page.push(0, None, vec![update("c1", json!([4, [0, " live"]]))])
                    .unwrap();
                flush_session(page.session(), &workspace, &state.self_writes).await;
                Box::new((page, frames))
            };
            assert!(
                workspace.read_text(path).unwrap().contains(kept),
                "fixture: the live text is on disk"
            );
            let (tx, put) = put_arriving(&state, format!("/api/fs/{path}"), String::new());
            // The route found the session and waits for the body.
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            // A turn-off's hold: the editors frozen, the session closed, the
            // workspace's cell let go.
            let frozen = crate::routes::metadata::EditorFreeze::new(&state);
            drop(page);
            state
                .doc_sessions
                .close_all_at_shutdown(
                    Some(&workspace),
                    &state.self_writes,
                    chan_library::StopKind::Close,
                )
                .await;
            state
                .scene_sessions
                .close_all_at_shutdown(
                    Some(&workspace),
                    &state.self_writes,
                    chan_library::StopKind::Close,
                )
                .await;
            let cell = state.workspace_cell.try_write().unwrap().take();
            tx.send(Ok(Bytes::from(body))).unwrap();
            drop(tx);
            let status = put_answered(put).await;
            let on_disk = workspace.read_text(path).unwrap();
            drop(frozen);
            drop(cell);
            assert_eq!(
                (status, on_disk.contains(kept)),
                (StatusCode::SERVICE_UNAVAILABLE, true),
                "(the write's answer, the file keeps the live text) for {path}: {on_disk}"
            );
        }
    }

    /// A classic write whose session a process exit's close took while its
    /// body arrived is refused (503) rather than judged again on the disk
    /// path once the close let go of its freeze: the process is stopping,
    /// and the write never reaches that path.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_classic_write_across_an_exits_close_takes_nothing() {
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let library = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let opened = library.open_workspace(root.path()).unwrap();
        let state = Arc::new(AppState {
            shutdown_rx: stopped,
            ..crate::state::test_support::workspace_app_state(
                library,
                root.path().to_path_buf(),
                opened,
            )
        });
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("a.md", "base").unwrap();
        let mut page = state
            .doc_sessions
            .attach(&workspace, "a.md", "w1", None)
            .await
            .unwrap();
        let frames = page.take_frames();
        page.push(0, None, vec![update("c1", json!([4, [0, " live"]]))])
            .unwrap();
        flush_session(page.session(), &workspace, &state.self_writes).await;
        let (tx, put) = put_arriving(&state, "/api/fs/a.md".to_string(), String::new());
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        stop.send(true).unwrap();
        drop(page);
        drop(frames);
        state
            .doc_sessions
            .close_all_at_shutdown(
                Some(&workspace),
                &state.self_writes,
                chan_library::StopKind::Exit,
            )
            .await;
        let mut judged = super::early_judgment_hold::watch(workspace.root(), "a.md");
        tx.send(Ok(Bytes::from_static(b"clobber"))).unwrap();
        drop(tx);
        let status = put_answered(put).await;
        assert_eq!(
            (
                status,
                workspace.read_text("a.md").unwrap(),
                judged.try_recv().is_ok()
            ),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "base live".to_string(),
                false
            ),
            "(the write's answer, the file, the write reached the disk path) after an exit's \
             close took its session"
        );
    }

    /// A classic write judged again after a close took its session takes
    /// the workspace from the tenant's cell again: with the cell held by an
    /// operation that swaps it, as a reset holds it, the write is answered
    /// busy rather than written through the workspace it took before.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_classic_write_judged_again_takes_the_workspace_again() {
        let (_cfg, _root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("a.md", "base").unwrap();
        let mut page = state
            .doc_sessions
            .attach(&workspace, "a.md", "w1", None)
            .await
            .unwrap();
        let frames = page.take_frames();
        let (tx, put) = put_arriving(&state, "/api/fs/a.md".to_string(), String::new());
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        drop(page);
        drop(frames);
        state
            .doc_sessions
            .close_all("reset", Some(&workspace), &state.self_writes)
            .await;
        let held = crate::doc_sessions::held_cell::hold(&state.workspace_cell);
        tx.send(Ok(Bytes::from_static(b"zombie"))).unwrap();
        drop(tx);
        let status = put_answered(put).await;
        drop(held);
        assert_eq!(
            (status, workspace.read_text("a.md").unwrap()),
            (StatusCode::SERVICE_UNAVAILABLE, "base".to_string()),
            "(the write's answer, the file) beside a held cell after its session closed"
        );
    }

    /// A session in the removed state takes no edit, also while a classic
    /// write that recreates its file is between its last look at the sessions
    /// and its publication: the edit is refused, so a path whose session
    /// holds text the file lacks is never published over as free. Documents
    /// and drawings.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_removed_session_takes_no_edit_while_a_classic_write_publishes_its_file() {
        for drawing in [false, true] {
            let (_cfg, root, state) = divert_app();
            let workspace = state.try_workspace().unwrap();
            let (path, seed, body) = if drawing {
                ("b.excalidraw", BOARD.to_string(), board_with("classic"))
            } else {
                ("a.md", "one".to_string(), "classic".to_string())
            };
            workspace.write_text(path, &seed).unwrap();
            let removed =
                WatchEvent::file(WatchKind::Removed, path, WorkspaceGeneration::default());
            let pushed = Arc::new(std::sync::Mutex::new(None));
            let typed: Box<dyn FnOnce() + Send> = if drawing {
                let mut canvas = state
                    .scene_sessions
                    .attach(&workspace, path, "w1")
                    .await
                    .unwrap();
                let frames = canvas.take_frames();
                std::fs::remove_file(root.path().join(path)).unwrap();
                state
                    .scene_sessions
                    .reconcile_event(&workspace, removed)
                    .await;
                canvas.session().test_backdate_pending_removal();
                state.scene_sessions.reconcile_pending(&workspace).await;
                assert!(canvas.session().is_removed(), "fixture: removed");
                let pushed = Arc::clone(&pushed);
                Box::new(move || {
                    let result = canvas.push(vec![element("typed", 1)], None, None);
                    *pushed.lock().unwrap() = Some(result.is_ok());
                    drop((canvas, frames));
                })
            } else {
                let mut page = state
                    .doc_sessions
                    .attach(&workspace, path, "w1", None)
                    .await
                    .unwrap();
                let frames = page.take_frames();
                std::fs::remove_file(root.path().join(path)).unwrap();
                state
                    .doc_sessions
                    .reconcile_event(&workspace, removed)
                    .await;
                page.session().test_backdate_pending_removal();
                state.doc_sessions.reconcile_pending(&workspace).await;
                assert!(page.session().is_removed(), "fixture: removed");
                let pushed = Arc::clone(&pushed);
                Box::new(move || {
                    let result = page.push(0, None, vec![update("c1", json!([3, [0, " typed"]]))]);
                    *pushed.lock().unwrap() = Some(result.is_ok());
                    drop((page, frames));
                })
            };
            // The page types into the removed session after the write's last
            // look at the sessions and before its rename.
            super::after_preflight_hold::set(workspace.root(), path, typed);
            let (status, _) = http(
                &state,
                "PUT",
                &format!("/api/fs/{path}?if_absent=true"),
                &body,
            )
            .await;
            let taken = if drawing {
                state
                    .scene_sessions
                    .get(path)
                    .is_some_and(|session| !session.is_removed())
            } else {
                state
                    .doc_sessions
                    .get(path)
                    .is_some_and(|session| !session.is_removed())
            };
            assert_eq!(
                (
                    status,
                    workspace.read_text(path).unwrap() == body,
                    *pushed.lock().unwrap(),
                    taken,
                ),
                (StatusCode::OK, true, Some(false), false),
                "(the write's answer, the file holds it, the edit taken, the session holds text \
                 the file lacks) for {path}"
            );
        }
    }

    /// A disk-path write whose request is dropped while it waits for its
    /// path's lock drops its staged body on the blocking pool, never on the
    /// runtime worker that drops the request: removing its temporary asks
    /// the workspace's filesystem, which may not answer. On a runtime of one
    /// worker, with that drop held, the worker still runs other tasks.
    #[test]
    fn a_write_dropped_while_it_waits_for_its_path_drops_its_body_off_the_runtime() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(4)
            .enable_all()
            .build()
            .unwrap();
        let (_cfg, root, state) = runtime.block_on(async { divert_app() });
        let staged_temporaries = |root: &std::path::Path| {
            std::fs::read_dir(root)
                .unwrap()
                .filter(|entry| {
                    entry
                        .as_ref()
                        .unwrap()
                        .file_name()
                        .to_string_lossy()
                        .starts_with(".chan-write")
                })
                .count()
        };
        let outcome = runtime.block_on(async {
            let workspace = state.try_workspace().unwrap();
            workspace.write_text("a.md", "seed").unwrap();
            let (entered_tx, entered) = tokio::sync::oneshot::channel();
            let (release_attach, release_rx) = tokio::sync::oneshot::channel();
            state
                .doc_sessions
                .test_hold_next_build(crate::doc_sessions::RecordGate {
                    entered: entered_tx,
                    release: release_rx,
                });
            let attach = {
                let state = state.clone();
                let workspace = workspace.clone();
                tokio::spawn(async move {
                    state
                        .doc_sessions
                        .attach(&workspace, "a.md", "w1", None)
                        .await
                        .map(drop)
                        .map_err(|error| error.to_string())
                })
            };
            tokio::time::timeout(std::time::Duration::from_secs(10), entered)
                .await
                .expect("fixture: the attach holds the path")
                .unwrap();
            let (dropping_tx, dropping) = std::sync::mpsc::channel();
            let (release_drop, release_drop_rx) = std::sync::mpsc::channel::<()>();
            super::staged_drop_hold::set(
                workspace.root(),
                "a.md",
                Box::new(move || {
                    let _ = dropping_tx.send(());
                    let _ = release_drop_rx.recv_timeout(std::time::Duration::from_secs(10));
                }),
            );
            let put = {
                let state = state.clone();
                tokio::spawn(async move {
                    super::doc_divert_tests::raw_put_body(
                        State(state),
                        AxumPath("a.md".to_string()),
                        Body::from("text"),
                        None,
                        None,
                        None,
                    )
                    .await
                    .status()
                })
            };
            let staged = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while staged_temporaries(root.path()) == 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            })
            .await
            .is_ok();
            // The staged write now waits for the path's lock.
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            put.abort();
            // Timed in real time: only a worker drives the runtime's timers,
            // so a timeout of the runtime's would wait out a parked worker.
            let asked = std::time::Instant::now();
            let ran =
                tokio::time::timeout(std::time::Duration::from_secs(20), tokio::spawn(async {}))
                    .await
                    .is_ok();
            let worker_free = ran && asked.elapsed() < std::time::Duration::from_secs(3);
            let dropped = tokio::task::spawn_blocking(move || {
                dropping
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .is_ok()
            })
            .await
            .unwrap();
            let _ = release_drop.send(());
            let _ = release_attach.send(());
            let _ = tokio::time::timeout(std::time::Duration::from_secs(10), attach).await;
            let cleaned = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while staged_temporaries(root.path()) != 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            })
            .await
            .is_ok();
            (staged, worker_free, dropped, cleaned)
        });
        runtime.shutdown_background();
        assert_eq!(
            outcome,
            (true, true, true, true),
            "(fixture: staged, the worker ran a task while the body's drop was held, the body \
             was dropped, its temporary is gone)"
        );
    }

    /// Classic writes of a path whose first attach holds the path's lock and
    /// has not read the disk yet wait for that lock without a thread of the
    /// blocking pool, so the attach's read finds one: on a pool of one
    /// thread and of two, documents and drawings, writes whose bodies are
    /// whole while the attach holds the path before its read, and the
    /// attach, all end.
    #[test]
    fn writes_behind_an_attach_that_has_not_read_yet_end_on_a_small_pool() {
        const WRITES: usize = 2;
        for pool in [1, 2] {
            for (path, content) in [
                ("a.md", "seed text".to_string()),
                ("b.excalidraw", BOARD.to_string()),
            ] {
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .max_blocking_threads(pool)
                    .enable_all()
                    .build()
                    .unwrap();
                let (_cfg, _root, state) = runtime.block_on(async { divert_app() });
                let outcome = runtime.block_on(async {
                    let workspace = state.try_workspace().unwrap();
                    workspace.write_text(path, &content).unwrap();
                    let (entered_tx, entered) = tokio::sync::oneshot::channel();
                    let (release, release_rx) = tokio::sync::oneshot::channel();
                    let gate = crate::doc_sessions::RecordGate {
                        entered: entered_tx,
                        release: release_rx,
                    };
                    let drawing = path.ends_with(".excalidraw");
                    if drawing {
                        state.scene_sessions.test_hold_next_read(gate);
                    } else {
                        state.doc_sessions.test_hold_next_read(gate);
                    }
                    let attach = {
                        let state = state.clone();
                        let workspace = workspace.clone();
                        tokio::spawn(async move {
                            if drawing {
                                state
                                    .scene_sessions
                                    .attach(&workspace, path, "w1")
                                    .await
                                    .map(drop)
                                    .map_err(|error| error.to_string())
                            } else {
                                state
                                    .doc_sessions
                                    .attach(&workspace, path, "w1", None)
                                    .await
                                    .map(drop)
                                    .map_err(|error| error.to_string())
                            }
                        })
                    };
                    tokio::time::timeout(std::time::Duration::from_secs(10), entered)
                        .await
                        .expect("fixture: the attach holds the path before its read")
                        .unwrap();
                    let mut writes = Vec::new();
                    for _ in 0..WRITES {
                        let state = state.clone();
                        let body = content.clone();
                        writes.push(tokio::spawn(async move {
                            super::doc_divert_tests::raw_put_body(
                                State(state),
                                AxumPath(path.to_string()),
                                Body::from(body),
                                None,
                                None,
                                None,
                            )
                            .await
                            .status()
                        }));
                    }
                    // The writes' bodies are whole: their commits wait for
                    // the path before the attach's read asks for a thread.
                    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                    let _ = release.send(());
                    tokio::time::timeout(std::time::Duration::from_secs(10), async {
                        let attached = attach.await.unwrap();
                        let mut statuses = Vec::new();
                        for write in writes {
                            statuses.push(write.await.unwrap());
                        }
                        (attached, statuses)
                    })
                    .await
                });
                // A stalled pool is not waited for: its threads stay parked.
                runtime.shutdown_background();
                let (attached, statuses) = outcome.unwrap_or_else(|_| {
                    panic!(
                        "an attach of {path} held before its read and {WRITES} disk writes of it \
                         did not end on a blocking pool of {pool}"
                    )
                });
                assert!(
                    attached.is_ok(),
                    "the attach of {path} answered {attached:?}"
                );
                assert!(
                    statuses
                        .iter()
                        .all(|status| matches!(*status, StatusCode::OK | StatusCode::CONFLICT)),
                    "the writes of {path} answered {statuses:?}"
                );
            }
        }
    }

    /// The drawing twin of a classic write whose session a close took while
    /// its body arrived: with no freeze held and the process not stopping,
    /// the write is judged again by the session that holds the path now,
    /// which takes it, not refused for the close.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_drawings_classic_write_whose_session_closed_meanwhile_is_judged_by_its_replacement()
    {
        let (_cfg, _root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("b.excalidraw", BOARD).unwrap();
        let mut first = state
            .scene_sessions
            .attach(&workspace, "b.excalidraw", "w1")
            .await
            .unwrap();
        let first_frames = first.take_frames();
        let token = first
            .session()
            .http_write_view()
            .disk_mtime_ns
            .expect("the file's token");
        let (tx, put) = put_arriving(
            &state,
            format!("/api/fs/b.excalidraw?authority_version=0&expected_mtime_ns={token}"),
            String::new(),
        );
        // The route found the first session and waits for the body.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        drop(first);
        drop(first_frames);
        state
            .scene_sessions
            .close_all("reset", Some(&workspace), &state.self_writes)
            .await;
        let mut second = state
            .scene_sessions
            .attach(&workspace, "b.excalidraw", "w2")
            .await
            .unwrap();
        let _second_frames = second.take_frames();
        tx.send(Ok(Bytes::from(board_with("replaced")))).unwrap();
        drop(tx);
        let status = put_answered(put).await;
        assert_eq!(
            (
                status,
                second
                    .session()
                    .http_read_view()
                    .content
                    .contains("\"replaced\""),
            ),
            (StatusCode::OK, true),
            "(the write's answer, the replacement took it)"
        );
    }

    /// An attach builds a drawing's session on the blocking pool, its parse
    /// and its record's size check included, and a classic write's body is
    /// parsed there too: on a runtime whose only worker is the test's own
    /// thread, both run on another.
    #[tokio::test]
    async fn a_drawings_build_and_a_classic_writes_parse_run_on_the_blocking_pool() {
        let path = "parsed-on-the-pool.excalidraw";
        let (_cfg, _root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text(path, BOARD).unwrap();
        let worked = crate::collab_sessions::worked_on::watch(path);
        let mut canvas = state
            .scene_sessions
            .attach(&workspace, path, "w1")
            .await
            .unwrap();
        let _frames = canvas.take_frames();
        let token = canvas.session().token().expect("a token");
        let (status, body) = http(
            &state,
            "PUT",
            &format!("/api/fs/{path}?authority_version=0&expected_mtime_ns={token}"),
            &board_with("x"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "fixture: the classic write: {body}");
        let here = std::thread::current().id();
        let threads: Vec<_> = worked.try_iter().collect();
        assert_eq!(
            (
                threads.len(),
                threads.iter().filter(|thread| **thread == here).count()
            ),
            (2, 0),
            "(the build and the parse, those on the runtime's worker)"
        );
    }

    /// A tenant over a fresh workspace whose stop signal the test sends.
    fn stoppable_app() -> (
        tempfile::TempDir,
        tempfile::TempDir,
        Arc<AppState>,
        tokio::sync::watch::Sender<bool>,
    ) {
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let library = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let opened = library.open_workspace(root.path()).unwrap();
        let state = Arc::new(AppState {
            shutdown_rx: stopped,
            bulk_transfer: crate::state::test_support::make_test_bulk_transfer_tenant(),
            ..crate::state::test_support::workspace_app_state(
                library,
                root.path().to_path_buf(),
                opened,
            )
        });
        (cfg, root, state, stop)
    }

    /// A classic write on the disk path commits nothing once the editors
    /// are frozen or the process is stopping, whenever that began: its
    /// commit looks at both under the path's lock, after its last look at
    /// the file, and answers the frozen 503, so a close under way never
    /// meets a file written after its look. The page keeps its text unsaved
    /// and sends it again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_classic_write_commits_nothing_once_the_editors_freeze_or_the_process_stops() {
        /// What lands after the write's last look at the file.
        #[derive(Clone, Copy, Debug)]
        enum Lands {
            /// A close's freeze of both registries.
            BothFrozen,
            /// The drawing registry's freeze alone, as its own close takes.
            DrawingsFrozen,
            /// The process's stop.
            Stop,
        }
        for lands in [Lands::BothFrozen, Lands::DrawingsFrozen, Lands::Stop] {
            let (_cfg, _root, state, stop) = stoppable_app();
            let workspace = state.try_workspace().unwrap();
            workspace.write_text("a.md", "base").unwrap();
            let frozen: Arc<std::sync::Mutex<Option<Box<dyn std::any::Any + Send>>>> =
                Arc::new(std::sync::Mutex::new(None));
            {
                let (state, frozen) = (state.clone(), Arc::clone(&frozen));
                super::after_preflight_hold::set(
                    workspace.root(),
                    "a.md",
                    Box::new(move || match lands {
                        Lands::Stop => stop.send(true).unwrap(),
                        Lands::BothFrozen => {
                            *frozen.lock().unwrap() =
                                Some(Box::new(crate::routes::metadata::EditorFreeze::new(&state)));
                        }
                        Lands::DrawingsFrozen => {
                            *frozen.lock().unwrap() = Some(Box::new(state.scene_sessions.freeze()));
                        }
                    }),
                );
            }
            let (status, _) = http(&state, "PUT", "/api/fs/a.md", "clobber").await;
            let on_disk = workspace.read_text("a.md").unwrap();
            frozen.lock().unwrap().take();
            assert_eq!(
                (status, on_disk.as_str()),
                (StatusCode::SERVICE_UNAVAILABLE, "base"),
                "(the write's answer, the file) when {lands:?} landed after the write's last look \
                 at the file"
            );
        }
    }

    /// The flush a request's change to a live session ends with, and the
    /// session's own bookkeeping of it, are not cut short when the request
    /// is dropped (a closed tab, the page's deadline, an ended tunnel
    /// substream).
    ///
    /// A classic write diverted into a document session, dropped while its
    /// flush writes the file: the session still knows what it wrote, so the
    /// page's next edit, which reverts line one and changes line two, lands
    /// as typed. Cut short, the write is a stranger's to the session, and
    /// the next flush merges against a baseline the file has moved past,
    /// undoing the revert.
    ///
    /// A "keep mine" resolve, dropped before its flush writes, while the file
    /// changes again after the overwrite's look found the file its conflict
    /// holds: the overwrite still meets that change and the session stays in
    /// conflict over it. Cut short, the session is left dirty against the
    /// conflict's old token, and the flusher merges the newer file in and
    /// writes over it, a choice the person never made.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dropped_write_or_resolve_runs_its_session_change_to_its_end() {
        use crate::doc_sessions::{io_free, settle, HeldWrite, RecordGate};
        let (_cfg, root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        let advance = |path: &str| {
            let file = std::fs::OpenOptions::new()
                .write(true)
                .open(root.path().join(path))
                .unwrap();
            let later =
                file.metadata().unwrap().modified().unwrap() + std::time::Duration::from_secs(1);
            file.set_times(std::fs::FileTimes::new().set_modified(later))
                .unwrap();
        };

        // A classic write dropped while its flush writes the file.
        workspace.write_text("a.md", "alpha\nbeta\n").unwrap();
        let mut page = state
            .doc_sessions
            .attach(&workspace, "a.md", "w1", None)
            .await
            .unwrap();
        let _frames = page.take_frames();
        let session = Arc::clone(page.session());
        let (held, gate) = HeldWrite::new();
        session.test_hold_in_next_write(gate);
        // A changed write to a session names the token and the version it
        // was based on.
        let view = session.http_write_view();
        let uri = format!(
            "/api/fs/a.md?expected_mtime_ns={}&authority_version={}",
            view.disk_mtime_ns.unwrap(),
            view.authority_version
        );
        let put = {
            let state = state.clone();
            tokio::spawn(async move { http(&state, "PUT", &uri, "alpha-http\nbeta\n").await })
        };
        assert!(
            held.entered(),
            "fixture: the write's flush reached its write"
        );
        put.abort();
        let _ = put.await;
        assert!(held.release_and_end(), "the write's job ended");
        assert!(
            io_free(session.test_io_lock()).await,
            "the write let go of the session"
        );
        assert_eq!(
            workspace.read_text("a.md").unwrap(),
            "alpha-http\nbeta\n",
            "fixture: the write landed"
        );
        session
            .apply_replace("writer", "alpha\nbeta-live\n")
            .unwrap();
        settle(&session, &workspace, &state.self_writes).await;
        let written = (
            session.http_read_view().content,
            workspace.read_text("a.md").unwrap(),
        );

        // A "keep mine" resolve dropped before its flush writes.
        workspace.write_text("b.md", "alpha\nbeta\n").unwrap();
        let mut page = state
            .doc_sessions
            .attach(&workspace, "b.md", "w1", None)
            .await
            .unwrap();
        let _frames = page.take_frames();
        let session = Arc::clone(page.session());
        session
            .apply_replace("writer", "alpha local\nbeta\n")
            .unwrap();
        workspace.write_text("b.md", "alpha disk\nbeta\n").unwrap();
        advance("b.md");
        session.test_force_conflict(
            "alpha disk\nbeta\n".into(),
            &workspace.stat("b.md").unwrap(),
        );
        assert!(
            session.http_read_view().disk_conflicted,
            "fixture: the session is in conflict"
        );
        let (entered_tx, entered) = tokio::sync::oneshot::channel();
        let (release, release_rx) = tokio::sync::oneshot::channel();
        session.test_hold_next_write(RecordGate {
            entered: entered_tx,
            release: release_rx,
        });
        let resolve = {
            let state = state.clone();
            tokio::spawn(async move {
                http(
                    &state,
                    "POST",
                    "/api/session-conflicts/resolve",
                    r#"{"path":"b.md","action":"overwrite"}"#,
                )
                .await
            })
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), entered)
            .await
            .expect("fixture: the resolve's flush reached its write")
            .unwrap();
        workspace.write_text("b.md", "alpha\nbeta disk2\n").unwrap();
        advance("b.md");
        resolve.abort();
        let _ = resolve.await;
        let _ = release.send(());
        assert!(
            io_free(session.test_io_lock()).await,
            "the resolve let go of the session"
        );
        settle(&session, &workspace, &state.self_writes).await;
        let resolved = (
            session.http_read_view().disk_conflicted,
            workspace.read_text("b.md").unwrap(),
        );

        assert_eq!(
            (written, resolved),
            (
                (
                    "alpha\nbeta-live\n".to_string(),
                    "alpha\nbeta-live\n".to_string()
                ),
                (true, "alpha\nbeta disk2\n".to_string())
            ),
            "((the text, the file) after a dropped write and the next edit, (in conflict, the \
             file) after a dropped resolve and the flusher's ticks)"
        );
    }

    /// A classic write to a live document or drawing whose request is
    /// dropped before its flush writes still reaches the file: the request's
    /// work runs as a task of its own, so its answer, had it been read,
    /// would have told the truth.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dropped_write_to_a_live_session_still_reaches_its_file() {
        use crate::doc_sessions::RecordGate;
        for drawing in [false, true] {
            let (_cfg, _root, state) = divert_app();
            let workspace = state.try_workspace().unwrap();
            let (path, seed, body) = if drawing {
                ("b.excalidraw", BOARD.to_string(), board_with("put"))
            } else {
                ("a.md", "one\n".to_string(), "one\ntwo\n".to_string())
            };
            workspace.write_text(path, &seed).unwrap();
            let (entered_tx, entered) = tokio::sync::oneshot::channel();
            let (release, release_rx) = tokio::sync::oneshot::channel();
            let gate = RecordGate {
                entered: entered_tx,
                release: release_rx,
            };
            // A changed write to a session names the token and the version it
            // was based on.
            let based;
            let (page, io): (Box<dyn std::any::Any + Send>, Box<dyn Fn() -> bool + Send>) =
                if drawing {
                    let mut canvas = state
                        .scene_sessions
                        .attach(&workspace, path, "w1")
                        .await
                        .unwrap();
                    let frames = canvas.take_frames();
                    canvas.session().test_hold_next_write(gate);
                    let session = Arc::clone(canvas.session());
                    let view = session.http_write_view();
                    based = (view.disk_mtime_ns.unwrap(), view.authority_version);
                    (
                        Box::new((canvas, frames)),
                        Box::new(move || session.test_io_lock().try_lock().is_ok()),
                    )
                } else {
                    let mut page = state
                        .doc_sessions
                        .attach(&workspace, path, "w1", None)
                        .await
                        .unwrap();
                    let frames = page.take_frames();
                    page.session().test_hold_next_write(gate);
                    let session = Arc::clone(page.session());
                    let view = session.http_write_view();
                    based = (view.disk_mtime_ns.unwrap(), view.authority_version);
                    (
                        Box::new((page, frames)),
                        Box::new(move || session.test_io_lock().try_lock().is_ok()),
                    )
                };
            let put = {
                let (state, uri, body) = (
                    state.clone(),
                    format!(
                        "/api/fs/{path}?expected_mtime_ns={}&authority_version={}",
                        based.0, based.1
                    ),
                    body.clone(),
                );
                tokio::spawn(async move { http(&state, "PUT", &uri, &body).await })
            };
            tokio::time::timeout(std::time::Duration::from_secs(10), entered)
                .await
                .expect("fixture: the write's flush reached its write")
                .unwrap();
            put.abort();
            let _ = put.await;
            let _ = release.send(());
            let ended = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while !io() {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            })
            .await
            .is_ok();
            let on_disk = workspace.read_text(path).unwrap();
            drop(page);
            assert!(ended, "the write let go of the session");
            assert!(
                if drawing {
                    on_disk.contains("\"put\"")
                } else {
                    on_disk == body
                },
                "a dropped write to a live {} left the file {on_disk:?}",
                if drawing { "drawing" } else { "document" }
            );
        }
    }

    /// A classic write a session took, whose flush then failed, answers 503
    /// naming the version the session took it at, and for a document the
    /// session object, so the page can base its next save on the text it
    /// sent: that save lands, never meeting the write conflict over the
    /// page's own text. Documents and drawings.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_accepted_unflushed_write_names_the_version_it_took() {
        use std::os::unix::fs::PermissionsExt;
        for drawing in [false, true] {
            let (_cfg, root, state) = divert_app();
            let workspace = state.try_workspace().unwrap();
            let (path, seed, sent, next) = if drawing {
                (
                    "b.excalidraw",
                    BOARD.to_string(),
                    board_with("x"),
                    board_with("y"),
                )
            } else {
                ("a.md", "one\n".into(), "two\n".into(), "two!\n".into())
            };
            workspace.write_text(path, &seed).unwrap();
            let (held, token, epoch): (Box<dyn std::any::Any + Send>, i64, Option<String>) =
                if drawing {
                    let mut canvas = state
                        .scene_sessions
                        .attach(&workspace, path, "w1")
                        .await
                        .unwrap();
                    let frames = canvas.take_frames();
                    let token = canvas.session().token().expect("a token");
                    (Box::new((canvas, frames)), token, None)
                } else {
                    let (page, frames, snapshot) = attach_page(&state, path, "w1").await;
                    let token = page.session().token().expect("a token");
                    let epoch = snapshot["epoch"].as_str().map(str::to_string);
                    (Box::new((page, frames)), token, epoch)
                };
            let query = |version: u64, base: &str| {
                let mut query =
                    format!("/api/fs/{path}?authority_version={version}&expected_mtime_ns={token}");
                if let Some(epoch) = &epoch {
                    let base = hex(&chan_workspace::loaded_text_sha256(base));
                    query.push_str(&format!("&authority_epoch={epoch}&base_sha256={base}"));
                }
                query
            };
            std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
            let (status, body) = http(&state, "PUT", &query(0, &seed), &sent).await;
            std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(
                (
                    status,
                    body["code"].as_str(),
                    body["authority_version"].as_u64(),
                    body["authority_epoch"].as_str(),
                ),
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Some("write_unflushed"),
                    Some(1),
                    epoch.as_deref(),
                ),
                "the answer to a {} write the session took and could not flush: {body}",
                if drawing { "drawing" } else { "document" }
            );
            let version = body["authority_version"].as_u64().unwrap_or(0);
            let (status, body) = http(&state, "PUT", &query(version, &sent), &next).await;
            // A drawing's file holds its serialized form, not the body.
            let on_disk = workspace.read_text(path).unwrap();
            let landed = if drawing {
                serde_json::from_str::<Value>(&on_disk).unwrap()["elements"]
                    .as_array()
                    .is_some_and(|elements| elements.iter().any(|element| element["id"] == "y"))
            } else {
                on_disk == next
            };
            assert_eq!(
                (status, landed),
                (StatusCode::OK, true),
                "the next {} save, based on the text the session took: {body}",
                if drawing { "drawing" } else { "document" }
            );
            drop(held);
        }
    }

    /// Whether `session_removed` turns false (true), or the write waits for
    /// the path's lock or `judged` hears (false), within ten seconds: what a
    /// classic write did once it had its body.
    async fn took_or_judged(
        session_removed: impl Fn() -> bool,
        waits_for_the_path: impl Fn() -> bool,
        judged: tokio::sync::oneshot::Receiver<()>,
    ) -> Option<bool> {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::pin!(judged);
            loop {
                if !session_removed() {
                    return true;
                }
                if waits_for_the_path() {
                    return false;
                }
                tokio::select! {
                    _ = &mut judged => return false,
                    () = tokio::time::sleep(std::time::Duration::from_millis(5)) => {}
                }
            }
        })
        .await
        .ok()
    }

    /// A classic write whose session turned removed while its body arrived
    /// (the file deleted and the removal reconciled) is not taken by that
    /// session: the session takes no write in the removed state, and the
    /// write is judged on the disk path, under the path's lock, as a write
    /// to a path no session holds.
    ///
    /// A changed save that names the session's version and the base hash of
    /// its text, arriving while another write recreates the file and holds
    /// the path, is refused there (the file is not what it was based on),
    /// and the session never holds text the recreated file lacks. A save of
    /// the session's own text recreates the file, so its 200 means the file
    /// holds it. Documents, and drawings, whose saves name no base hash.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_classic_write_to_a_session_that_turned_removed_is_judged_on_the_disk_path() {
        for (drawing, changed) in [(false, true), (false, false), (true, false)] {
            let (_cfg, root, state) = divert_app();
            let workspace = state.try_workspace().unwrap();
            let (path, seed) = if drawing {
                ("b.excalidraw", BOARD.to_string())
            } else {
                ("a.md", "one\n".to_string())
            };
            workspace.write_text(path, &seed).unwrap();
            let removed =
                WatchEvent::file(WatchKind::Removed, path, WorkspaceGeneration::default());
            let (page, is_removed): (Box<dyn std::any::Any + Send>, Box<dyn Fn() -> bool + Send>) =
                if drawing {
                    let mut canvas = state
                        .scene_sessions
                        .attach(&workspace, path, "w1")
                        .await
                        .unwrap();
                    let frames = canvas.take_frames();
                    let session = Arc::clone(canvas.session());
                    (
                        Box::new((canvas, frames)),
                        Box::new(move || session.is_removed()),
                    )
                } else {
                    let mut page = state
                        .doc_sessions
                        .attach(&workspace, path, "w1", None)
                        .await
                        .unwrap();
                    let frames = page.take_frames();
                    let session = Arc::clone(page.session());
                    (
                        Box::new((page, frames)),
                        Box::new(move || session.is_removed()),
                    )
                };
            let uri = if changed {
                let view = state.doc_sessions.get(path).unwrap().http_write_view();
                let base = hex(&crate::self_writes::normalized_text_sha256(&seed));
                format!(
                    "/api/fs/{path}?authority_version={}&base_sha256={base}",
                    view.authority_version
                )
            } else {
                format!("/api/fs/{path}")
            };
            let (tx, put) = put_arriving(&state, uri, String::new());
            // The route found the session, which takes its writes, and waits
            // for the body; the file is deleted and the removal reconciled.
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            std::fs::remove_file(root.path().join(path)).unwrap();
            if drawing {
                let session = state.scene_sessions.get(path).unwrap();
                state
                    .scene_sessions
                    .reconcile_event(&workspace, removed)
                    .await;
                session.test_backdate_pending_removal();
                state.scene_sessions.reconcile_pending(&workspace).await;
            } else {
                let session = state.doc_sessions.get(path).unwrap();
                state
                    .doc_sessions
                    .reconcile_event(&workspace, removed)
                    .await;
                session.test_backdate_pending_removal();
                state.doc_sessions.reconcile_pending(&workspace).await;
            }
            assert!(is_removed(), "fixture: removed");
            if changed {
                // Another write recreates the file: between its last look at
                // the sessions and its rename, the first write's body arrives.
                let took = Arc::new(std::sync::Mutex::new(None));
                {
                    let took = Arc::clone(&took);
                    let root = workspace.root().to_path_buf();
                    let runtime = tokio::runtime::Handle::current();
                    // The first write names no file token, so it waits for
                    // the path's lock, which this write holds, before a
                    // session judges it.
                    let locks = Arc::clone(state.doc_sessions.path_locks());
                    super::after_preflight_hold::set(
                        workspace.root(),
                        path,
                        Box::new(move || {
                            // Past this write's own early judgment: the next
                            // one is the first write's, on the disk path.
                            let judged = super::early_judgment_hold::watch(&root, path);
                            tx.send(Ok(Bytes::from("one\nlocal\n"))).unwrap();
                            drop(tx);
                            *took.lock().unwrap() = runtime.block_on(took_or_judged(
                                is_removed,
                                || locks.users(path) > 1,
                                judged,
                            ));
                        }),
                    );
                }
                let (recreated, _) = http(
                    &state,
                    "PUT",
                    &format!("/api/fs/{path}?if_absent=true"),
                    "two\n",
                )
                .await;
                let first = put_answered(put).await;
                let session_text = state.doc_sessions.get(path).unwrap().http_read_view();
                drop(page);
                assert_eq!(
                    (
                        recreated,
                        *took.lock().unwrap(),
                        first,
                        workspace.read_text(path).unwrap()
                    ),
                    (
                        StatusCode::OK,
                        Some(false),
                        StatusCode::CONFLICT,
                        "two\n".to_string()
                    ),
                    "(the recreating write's answer, the removed session took the first write \
                     while it held the path, the first write's answer, the file); the session \
                     holds {:?}",
                    session_text.content
                );
            } else {
                tx.send(Ok(Bytes::from(seed.clone()))).unwrap();
                drop(tx);
                let status = put_answered(put).await;
                let on_disk = workspace.read_text(path).ok();
                drop(page);
                assert_eq!(
                    (status, on_disk),
                    (StatusCode::OK, Some(seed.clone())),
                    "(the save's answer, the file) for {path}"
                );
            }
        }
    }

    /// A classic write whose session a close took, with no freeze held at
    /// its answer, is refused as frozen (503) by the route when a freeze
    /// began before it is judged again, and never reaches the disk path,
    /// even past a freeze that ends before that path would look at it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_classic_write_judged_again_once_a_freeze_began_is_refused() {
        let (_cfg, _root, state) = divert_app();
        let workspace = state.try_workspace().unwrap();
        workspace.write_text("a.md", "base").unwrap();
        let mut page = state
            .doc_sessions
            .attach(&workspace, "a.md", "w1", None)
            .await
            .unwrap();
        let frames = page.take_frames();
        let (tx, put) = put_arriving(&state, "/api/fs/a.md".to_string(), String::new());
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        drop(page);
        drop(frames);
        state
            .doc_sessions
            .close_all("reset", Some(&workspace), &state.self_writes)
            .await;
        let frozen = Arc::new(std::sync::Mutex::new(None));
        {
            let (state, frozen) = (state.clone(), Arc::clone(&frozen));
            super::judged_again_hold::set(
                workspace.root(),
                "a.md",
                Box::new(move || {
                    *frozen.lock().unwrap() =
                        Some(crate::routes::metadata::EditorFreeze::new(&state));
                }),
            );
        }
        {
            let frozen = Arc::clone(&frozen);
            super::after_preflight_hold::set(
                workspace.root(),
                "a.md",
                Box::new(move || {
                    frozen.lock().unwrap().take();
                }),
            );
        }
        tx.send(Ok(Bytes::from_static(b"zombie"))).unwrap();
        drop(tx);
        let status = put_answered(put).await;
        let on_disk = workspace.read_text("a.md").unwrap();
        frozen.lock().unwrap().take();
        assert_eq!(
            (status, on_disk.as_str()),
            (StatusCode::SERVICE_UNAVAILABLE, "base"),
            "(the write's answer, the file) once a freeze began before it was judged again"
        );
    }
}
