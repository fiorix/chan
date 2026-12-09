//! Chan metadata archive routes.
//!
//! The CLI owns path-based import/export commands. The web surface
//! exposes browser-safe archive endpoints without giving the browser
//! host filesystem paths.

use std::path::Path;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chan_workspace::{
    Library, MetadataExportOptions, MetadataImportOptions, MetadataImportReport, SearchAggression,
    WatchCallback, WatchHandle, Workspace,
};

use crate::bus::{make_progress_broadcast, make_watch_bridge};
use crate::collab_sessions::FreezeHold;
use crate::doc_sessions::recovery::{GoneFiles, Unsettled};
use crate::error::{err, err_code, err_from};
use crate::extract::Multipart;
use crate::indexer::Indexer;
use crate::routes::run_blocking;
use crate::state::{AppState, WorkspaceCell};
use crate::terminal_sessions::CloseReason;

struct MetadataExportDownload {
    bytes: Vec<u8>,
    filename: String,
    files: usize,
    size: u64,
}

pub async fn api_metadata_export(State(state): State<Arc<AppState>>) -> Response {
    let library = state.library.clone();
    let workspace_root = state.workspace_root.clone();
    let result = run_blocking("export metadata", move || {
        export_metadata_download(&library, &workspace_root)
    })
    .await;

    match result {
        Ok(Ok(download)) => metadata_download_response(download),
        Ok(Err(e)) => err_from(&e),
        Err(failed) => failed.into_response(),
    }
}

pub async fn api_metadata_import(
    State(state): State<Arc<AppState>>,
    mut multipart: Multipart,
) -> Response {
    let mut archive_bytes: Option<Vec<u8>> = None;
    let mut rescan = true;
    let mut force_scm = false;

    loop {
        match multipart.next_field().await {
            Ok(Some(field)) => {
                let name = field.name().unwrap_or("").to_owned();
                match name.as_str() {
                    "file" if archive_bytes.is_none() => match field.bytes().await {
                        Ok(bytes) => archive_bytes = Some(bytes.to_vec()),
                        Err(e) => {
                            return err(StatusCode::BAD_REQUEST, format!("multipart read: {e}"));
                        }
                    },
                    "rescan" => match field.text().await {
                        Ok(value) => rescan = parse_bool_field(&value),
                        Err(e) => {
                            return err(StatusCode::BAD_REQUEST, format!("multipart read: {e}"));
                        }
                    },
                    "force_scm" => match field.text().await {
                        Ok(value) => force_scm = parse_bool_field(&value),
                        Err(e) => {
                            return err(StatusCode::BAD_REQUEST, format!("multipart read: {e}"));
                        }
                    },
                    _ => {
                        let _ = field.bytes().await;
                    }
                }
            }
            Ok(None) => break,
            Err(e) => return err(StatusCode::BAD_REQUEST, format!("multipart parse: {e}")),
        }
    }

    let Some(bytes) = archive_bytes else {
        return err(
            StatusCode::BAD_REQUEST,
            "missing `file` part in multipart body".into(),
        );
    };
    if bytes.is_empty() {
        return err(StatusCode::BAD_REQUEST, "empty metadata archive".into());
    }

    // The import runs on the runtime, its filesystem work on the blocking
    // pool: every wait it makes, for the cell, a path's lock, the editors'
    // writes and the workspace's release, takes no thread of the pool. It
    // runs as a task of its own, so a request dropped while the workspace is
    // out of its cell leaves the swap to put one back.
    let swap = crate::routes::run_to_end("import", async move {
        perform_metadata_import(&state, bytes, rescan, force_scm).await
    });
    match swap.await {
        Ok(Ok(report)) => Json(report).into_response(),
        Ok(Err(e)) => err_from_metadata_import(&e),
        Err(failed) => failed.into_response(),
    }
}

fn export_metadata_download(
    library: &Library,
    workspace_root: &Path,
) -> chan_workspace::Result<MetadataExportDownload> {
    let tmp = tempfile::tempdir()?;
    let archive = tmp.path().join("chan-metadata.tar.zst");
    let report = library.export_metadata_archive(
        workspace_root,
        &archive,
        MetadataExportOptions {
            chan_version: env!("CARGO_PKG_VERSION").to_string(),
        },
    )?;
    let bytes = std::fs::read(&archive)?;
    Ok(MetadataExportDownload {
        bytes,
        filename: format!(
            "chan-metadata-{}.tar.zst",
            safe_filename_fragment(&report.manifest.source_metadata_key)
        ),
        files: report.files,
        size: report.bytes,
    })
}

fn metadata_download_response(download: MetadataExportDownload) -> Response {
    let mut response = download.bytes.into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/zstd"),
    );
    headers.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&format!("attachment; filename=\"{}\"", download.filename))
            .unwrap_or_else(|_| HeaderValue::from_static("attachment")),
    );
    if let Ok(value) = HeaderValue::from_str(&download.files.to_string()) {
        headers.insert("x-chan-metadata-files", value);
    }
    if let Ok(value) = HeaderValue::from_str(&download.size.to_string()) {
        headers.insert("x-chan-metadata-bytes", value);
    }
    response
}

#[cfg(not(test))]
pub(super) const IMPORT_DRAIN_DEADLINE: Duration = Duration::from_secs(5);
// Under test, the value of the reset's test bound (`routes::storage`):
// the late-owner fixtures that size it run both routes.
#[cfg(test)]
pub(super) const IMPORT_DRAIN_DEADLINE: Duration = Duration::from_millis(2000);

#[derive(Debug)]
enum MetadataImportError {
    Busy,
    /// The import closes every document and drawing, and these paths hold
    /// text that did not reach their files.
    Unwritten(Unsettled),
    Core(chan_workspace::ChanError),
    Poisoned(&'static str),
}

/// What a reset or an import refused over, beside the sentence: the paths
/// whose text no file holds, when there are any, the records among them this
/// reader cannot use, with where each is and why, and the drafts: those that
/// now hold the text of some of those paths (`path` and `draft`), and those
/// a wipe of the drafts would lose, which hold text (`draft` alone).
#[derive(serde::Serialize)]
struct UnsavedText<'a> {
    paths: &'a [String],
    #[serde(skip_serializing_if = "Vec::is_empty")]
    unusable: Vec<UnusableView<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    unreadable: Vec<UnreadableView<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    drafts: Vec<DraftView<'a>>,
}

#[derive(serde::Serialize)]
struct DraftView<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<&'a str>,
    draft: &'a str,
}

#[derive(serde::Serialize)]
struct UnusableView<'a> {
    path: &'a str,
    record: String,
    reason: &'a str,
}

#[derive(serde::Serialize)]
struct UnreadableView<'a> {
    path: &'a str,
    record: String,
}

/// A draft that holds the text of `path`, whose file is gone: an open made
/// it of the path's recovery record.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub(crate) struct KeptDraft {
    pub(crate) path: String,
    pub(crate) draft: String,
}

/// The `409 unsaved_documents` refusal of an operation that would close or
/// wipe `unsettled`, with [`unsaved_text_sentence`] and the paths, records
/// and drafts beside it.
pub(crate) fn unsaved_text_refusal(
    unsettled: &Unsettled,
    drafts: &[KeptDraft],
    why: &str,
    consequence: &str,
) -> Response {
    err_code(
        StatusCode::CONFLICT,
        unsaved_text_sentence(unsettled, drafts, why, consequence),
        "unsaved_documents",
        UnsavedText {
            paths: &unsettled.paths,
            unusable: unsettled
                .unusable
                .iter()
                .map(|aside| UnusableView {
                    path: &aside.path,
                    record: aside.record.to_string_lossy().into_owned(),
                    reason: &aside.reason,
                })
                .collect(),
            unreadable: unsettled
                .unreadable
                .iter()
                .map(|record| UnreadableView {
                    path: &record.path,
                    record: record.record.to_string_lossy().into_owned(),
                })
                .collect(),
            drafts: drafts
                .iter()
                .map(|kept| DraftView {
                    path: Some(&kept.path),
                    draft: &kept.draft,
                })
                .chain(held_drafts(unsettled, drafts).map(|draft| DraftView { path: None, draft }))
                .collect(),
        },
    )
}

/// The drafts of `unsettled` that hold text, beside the `kept` drafts that
/// hold the text of a gone file, each named once.
fn held_drafts<'a>(
    unsettled: &'a Unsettled,
    kept: &'a [KeptDraft],
) -> impl Iterator<Item = &'a str> {
    unsettled
        .drafts
        .iter()
        .filter(|draft| !kept.iter().any(|kept| &kept.draft == *draft))
        .map(String::as_str)
}

/// The sentence of a refusal over `unsettled`: the paths, `why` their text
/// may not be on disk, and `consequence`, what the operation would have done
/// and that it did nothing; then, when a path is a directory whose records
/// cannot be read, to fix that directory's permissions; then where each
/// record this reader cannot use was set aside, why, and how to clear it;
/// then where each record a read failed on is, and to fix its permissions;
/// then which draft holds the text of a path whose file is gone; then which
/// drafts hold text a wipe of the drafts would lose, and how to clear them.
fn unsaved_text_sentence(
    unsettled: &Unsettled,
    drafts: &[KeptDraft],
    why: &str,
    consequence: &str,
) -> String {
    let mut sentence = if unsettled.paths.is_empty() {
        format!("unsaved text: drafts hold text that is in no file; {consequence}")
    } else {
        format!(
            "unsaved text: {} not written to disk ({why}); {consequence}",
            unsettled.paths.join(", ")
        )
    };
    if unsettled.paths.iter().any(|path| path.ends_with('/')) {
        sentence.push_str(
            ". A path ending in / is a directory whose recovery copies chan cannot read \
             (./ for all of them): fix the permissions of the recovery store's directory \
             for it so chan can read it, then try again",
        );
    }
    if !unsettled.unusable.is_empty() {
        let records: Vec<String> = unsettled
            .unusable
            .iter()
            .map(|aside| {
                format!(
                    "{} at {} ({})",
                    aside.path,
                    aside.record.display(),
                    aside.reason
                )
            })
            .collect();
        sentence.push_str(&format!(
            ". Recovery copies chan cannot use were set aside: {}; remove each such file once \
             nothing in it is needed, then try again",
            records.join("; ")
        ));
    }
    if !unsettled.unreadable.is_empty() {
        let records: Vec<String> = unsettled
            .unreadable
            .iter()
            .map(|record| format!("{} at {}", record.path, record.record.display()))
            .collect();
        sentence.push_str(&format!(
            ". Recovery copies chan cannot read: {}; fix the permissions of each so chan can \
             read it, then try again",
            records.join("; ")
        ));
    }
    if !drafts.is_empty() {
        sentence.push_str(&kept_drafts_sentence(drafts));
    }
    let held: Vec<&str> = held_drafts(unsettled, drafts).collect();
    if !held.is_empty() {
        sentence.push_str(&format!(
            ". Drafts hold text that exists nowhere else: {}; save each as a file or discard \
             it in the open workspace, then try again",
            held.join(", ")
        ));
    }
    sentence
}

/// Why text the record store holds may not be on disk, as a wipe of the
/// store refuses over it.
pub(super) const UNSETTLED_WHY: &str = "a failed write, an unresolved conflict, a file that is \
     gone, or a recovery copy that cannot be read";

/// The words of a wipe the guard over the editor recovery store and the
/// drafts refused
/// ([`ChanError::UnsavedRecoveryText`](chan_workspace::ChanError::UnsavedRecoveryText)):
/// the guard's own (where the store and the drafts are, what they hold or
/// could not read, and to fix the permissions of a part it could not read),
/// then what clears each of the rest: text in a recovery copy in use is saved
/// or resolved by opening the workspace; a copy set aside as one chan cannot
/// use, named where it is, is removed once nothing in it is needed; a draft
/// is saved as a file or deleted from the open workspace. `kept` are the
/// drafts that hold the text of a gone file whose record a reopen turned into
/// a draft. A forget of the workspace at `forgetting` also names the discard
/// that forgets it anyway, for a workspace that cannot be opened (its folder
/// gone or unreachable). Another error is its own words.
pub(crate) fn held_records_sentence(
    error: &chan_workspace::ChanError,
    kept: &[KeptDraft],
    forgetting: Option<&Path>,
) -> String {
    use chan_workspace::sidecar_store::{RECOVERY_RECORDS, RECOVERY_SET_ASIDE};
    let chan_workspace::ChanError::UnsavedRecoveryText {
        store,
        records,
        drafts,
        ..
    } = error
    else {
        return error.to_string();
    };
    let in_dir = |dir: &str, record: &String| {
        record
            .strip_prefix(dir)
            .is_some_and(|rest| rest.starts_with('/'))
    };
    let mut ways = Vec::new();
    if records
        .iter()
        .any(|record| in_dir(RECOVERY_RECORDS, record))
    {
        ways.push(
            "open the workspace to save or resolve the text of its recovery copies".to_string(),
        );
    }
    let aside: Vec<String> = records
        .iter()
        .filter(|record| in_dir(RECOVERY_SET_ASIDE, record))
        .map(|record| store.join(record).display().to_string())
        .collect();
    if !aside.is_empty() {
        ways.push(format!(
            "remove each recovery copy chan set aside as one it cannot use ({}) once nothing in \
             it is needed",
            aside.join(", ")
        ));
    }
    if drafts.iter().any(|draft| draft != "./") {
        ways.push("open the workspace to save each draft as a file or delete it".to_string());
    }
    let mut sentence = format!("{UNSAVED_TEXT}{error}");
    if !ways.is_empty() {
        sentence.push_str(&format!(
            ". To keep or clear that text: {}",
            ways.join("; ")
        ));
    }
    if !kept.is_empty() {
        sentence.push_str(&kept_drafts_sentence(kept));
    }
    if let Some(root) = forgetting {
        sentence.push_str(&discard_sentence(root));
    }
    sentence
}

/// How to let go of the unsaved text of the workspace at `root`, after a
/// refusal's words: a forget that discards it, its root quoted so the
/// command pastes into a shell whatever the root holds.
fn discard_sentence(root: &Path) -> String {
    format!(
        "; or, if none of it is needed, forget the workspace and discard that text with \
         `chan workspace forget --discard-unsaved {}`",
        shell_word(&root.to_string_lossy())
    )
}

/// `text` as one word of the shell a person types a command into: POSIX
/// single quotes, or PowerShell's on Windows, each doubling or escaping a
/// single quote inside.
fn shell_word(text: &str) -> String {
    #[cfg(not(windows))]
    {
        super::team_config::sh_squote(text)
    }
    #[cfg(windows)]
    {
        format!("'{}'", text.replace('\'', "''"))
    }
}

/// The words of a refusal of a close or a removal whose hold on the
/// workspace's editors found text in neither its file nor its record
/// ([`Error::UnwrittenText`](chan_library::Error::UnwrittenText)): the
/// error's own, which say how to keep that text, and, where the caller names
/// the workspace's `root`, how to let go of it. Another error is its own
/// words.
pub fn unwritten_text_sentence(error: &chan_library::Error, root: Option<&Path>) -> String {
    let mut sentence = error.to_string();
    if let (chan_library::Error::UnwrittenText { .. }, Some(root)) = (error, root) {
        sentence.push_str(&discard_sentence(root));
    }
    sentence
}

/// Where the text of gone files is kept now: in the drafts a reopen made of
/// their records, which a wipe that goes ahead removes too.
fn kept_drafts_sentence(kept: &[KeptDraft]) -> String {
    let kept: Vec<String> = kept
        .iter()
        .map(|kept| format!("{} in the draft {}", kept.path, kept.draft))
        .collect();
    format!(
        ". The text of a file that is gone is kept as a draft: {}; a wipe refuses over that \
         draft until it is saved as a file or discarded",
        kept.join(", ")
    )
}

/// The `409 unsaved_documents` refusal of a wipe the guard over the editor
/// recovery store and the drafts refused, with [`held_records_sentence`]:
/// `paths`, the workspace paths the records and the unreadable parts are
/// for, beside `store`, the store's directory, `records` and, when any,
/// `unreadable`, relative to it; and, when any, `drafts`, each a draft the
/// guard found (`draft`, its name in `drafts_dir`) or one a reopen made of a
/// gone file's record (`path` and `draft`, from `kept`). Another error
/// answers as [`err_from`] maps it.
pub(crate) fn held_records_refusal(
    error: &chan_workspace::ChanError,
    kept: &[KeptDraft],
    forgetting: Option<&Path>,
) -> Response {
    let chan_workspace::ChanError::UnsavedRecoveryText {
        store,
        records,
        unreadable,
        drafts,
    } = error
    else {
        return err_from(error);
    };
    #[derive(serde::Serialize)]
    struct DraftView<'a> {
        #[serde(skip_serializing_if = "Option::is_none")]
        path: Option<&'a str>,
        draft: &'a str,
    }
    #[derive(serde::Serialize)]
    struct HeldRecords<'a> {
        paths: Vec<String>,
        store: String,
        records: &'a [String],
        #[serde(skip_serializing_if = "<[String]>::is_empty")]
        unreadable: &'a [String],
        #[serde(skip_serializing_if = "Option::is_none")]
        drafts_dir: Option<String>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        drafts: Vec<DraftView<'a>>,
    }
    let held_drafts = drafts
        .iter()
        .map(|draft| DraftView { path: None, draft })
        .chain(kept.iter().map(|kept| DraftView {
            path: Some(&kept.path),
            draft: &kept.draft,
        }))
        .collect();
    err_code(
        StatusCode::CONFLICT,
        held_records_sentence(error, kept, forgetting),
        "unsaved_documents",
        HeldRecords {
            paths: crate::doc_sessions::recovery::held_paths(records, unreadable),
            store: store.to_string_lossy().into_owned(),
            records,
            unreadable,
            drafts_dir: error
                .held_drafts_dir()
                .filter(|_| !drafts.is_empty())
                .map(|dir| dir.to_string_lossy().into_owned()),
            drafts: held_drafts,
        },
    )
}

/// What every refusal over unsaved text begins with, after what the answer
/// names it does to which path: the guard's words, and a removal's hold on a
/// mounted workspace's editors alike.
const UNSAVED_TEXT: &str = "unsaved text: ";

/// The words a removal of the workspace at `root` answers with when the
/// guard over its recovery records and drafts, or its hold on its editors,
/// refused it over unsaved text; `None` for another error. A desktop and a
/// control socket answer with them, behind what they were doing to which
/// path, and a CLI tells them apart by [`answers_unsaved_text`].
pub fn removal_refusal_sentence(error: &chan_library::Error, root: &Path) -> Option<String> {
    match error {
        chan_library::Error::Core(
            error @ chan_workspace::ChanError::UnsavedRecoveryText { .. },
        ) => Some(held_records_sentence(error, &[], Some(root))),
        error @ chan_library::Error::UnwrittenText { .. } => {
            Some(unwritten_text_sentence(error, Some(root)))
        }
        _ => None,
    }
}

/// Whether a host's answer to a removal or a close, as `doing path: words`,
/// is a refusal over unsaved text ([`removal_refusal_sentence`], or a hold
/// on the editors that found text in neither file nor record).
pub fn answers_unsaved_text(message: &str) -> bool {
    message.contains(&format!(": {UNSAVED_TEXT}"))
}

/// The words of a refusal over unsaved text without what the host was doing
/// to which path ([`answers_unsaved_text`]), for a caller that names the
/// path itself; another answer whole.
pub fn unsaved_text_words(message: &str) -> &str {
    match message.find(&format!(": {UNSAVED_TEXT}")) {
        Some(at) => &message[at + 2..],
        None => message,
    }
}

/// The `409 unsaved_documents` refusal of a removal or a turn-off of a
/// mounted workspace whose text reached neither its file nor its recovery
/// record ([`Error::UnwrittenText`](chan_library::Error::UnwrittenText)),
/// refused before the close closed anything, with the paths beside its
/// words ([`unwritten_text_sentence`], naming the forget that discards the
/// text when `root` is known). Another error answers as a server fault.
pub(crate) fn unwritten_text_refusal(error: &chan_library::Error, root: Option<&Path>) -> Response {
    let chan_library::Error::UnwrittenText { paths } = error else {
        return err(StatusCode::INTERNAL_SERVER_ERROR, error.to_string());
    };
    err_code(
        StatusCode::CONFLICT,
        unwritten_text_sentence(error, root),
        "unsaved_documents",
        serde_json::json!({ "paths": paths }),
    )
}

#[derive(Debug)]
pub(super) enum WorkspaceCellInstallError {
    Poisoned(&'static str),
}

impl From<WorkspaceCellInstallError> for MetadataImportError {
    fn from(error: WorkspaceCellInstallError) -> Self {
        match error {
            WorkspaceCellInstallError::Poisoned(what) => Self::Poisoned(what),
        }
    }
}

fn err_from_metadata_import(e: &MetadataImportError) -> Response {
    match e {
        MetadataImportError::Busy => err(
            StatusCode::CONFLICT,
            "workspace busy: in-flight requests still hold the writer lock; retry in a moment"
                .into(),
        ),
        MetadataImportError::Unwritten(unwritten) => unsaved_text_refusal(
            unwritten,
            &[],
            "a failed write or an unresolved conflict",
            "an import closes every open document, so nothing was imported",
        ),
        MetadataImportError::Core(c) => err_from(c),
        MetadataImportError::Poisoned(what) => err(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("{what} poisoned"),
        ),
    }
}

fn parse_bool_field(value: &str) -> bool {
    let value = value.trim().to_ascii_lowercase();
    matches!(value.as_str(), "true" | "1" | "yes" | "on")
}

async fn perform_metadata_import(
    state: &Arc<AppState>,
    archive_bytes: Vec<u8>,
    rescan: bool,
    force_scm: bool,
) -> Result<MetadataImportReport, MetadataImportError> {
    perform_metadata_import_with(
        state,
        archive_bytes,
        MetadataImportOptions { rescan, force_scm },
        Arc::new(LiveImportWorkspaceOps),
    )
    .await
}

/// The two calls an import makes to chan-workspace once it has let its
/// workspace go, so a test can stand in for either. Each runs on the
/// blocking pool.
trait ImportWorkspaceOps: Send + Sync + 'static {
    fn import_archive(
        &self,
        state: &AppState,
        archive: &Path,
        options: MetadataImportOptions,
    ) -> chan_workspace::Result<MetadataImportReport>;

    fn open_workspace(&self, state: &AppState) -> chan_workspace::Result<Arc<Workspace>>;
}

struct LiveImportWorkspaceOps;

impl ImportWorkspaceOps for LiveImportWorkspaceOps {
    fn import_archive(
        &self,
        state: &AppState,
        archive: &Path,
        options: MetadataImportOptions,
    ) -> chan_workspace::Result<MetadataImportReport> {
        state
            .library
            .import_metadata_archive(&state.workspace_root, archive, options)
    }

    fn open_workspace(&self, state: &AppState) -> chan_workspace::Result<Arc<Workspace>> {
        state.library.open_workspace(&state.workspace_root)
    }
}

async fn perform_metadata_import_with(
    state: &Arc<AppState>,
    archive_bytes: Vec<u8>,
    options: MetadataImportOptions,
    ops: Arc<impl ImportWorkspaceOps>,
) -> Result<MetadataImportReport, MetadataImportError> {
    let archive = on_the_pool("write the metadata archive", move || {
        let archive = tempfile::Builder::new()
            .prefix("chan-metadata-import-")
            .suffix(".tar.zst")
            .tempfile()?;
        std::fs::write(archive.path(), archive_bytes)?;
        Ok(crate::routes::DropOnPool::new(archive))
    })
    .await
    .map_err(MetadataImportError::Core)?;

    let search_aggression = workspace_search_aggression(state)?;
    // Hold the cell's write guard across the whole import, the same shape
    // as `perform_reset_with`. A concurrent request then reads the held
    // lock as Busy (503 with Retry-After) for the life of the drain,
    // extraction, and reopen; releasing the guard around the empty slot
    // would instead read as Missing, a permanent-looking 500 for a window
    // that clears in seconds. A reopen that fails leaves the slot empty: its
    // error returns below, and the tenant asks for its workspace again
    // ([`owe_a_reopen`]), answering that it is being reopened meanwhile.
    let mut cell_guard = Arc::clone(&state.workspace_cell).write_owned().await;
    let Some(cell) = cell_guard.take() else {
        return Err(MetadataImportError::Busy);
    };
    let workspace_strong = let_the_cell_go(cell).await;

    let drain_bound = IMPORT_DRAIN_DEADLINE;
    #[cfg(all(test, unix))]
    let drain_bound = test_wait_bound(
        &workspace_strong.paths().lock,
        RouteWait::Drain,
        drain_bound,
    );
    if !drained(&workspace_strong, drain_bound).await {
        install_workspace_cell(state, &mut cell_guard, workspace_strong, search_aggression).await;
        return Err(MetadataImportError::Busy);
    }
    // As a reset: no push changes a document or a drawing from here on, and
    // text the closing flush cannot write closes nothing and refuses the
    // import, the sessions, their records and the terminals as they were.
    let _frozen = EditorFreeze::new(state);
    let unwritten =
        close_workspace_sessions(state, &workspace_strong, "import", Keep::Unwritten).await;
    if !unwritten.paths.is_empty() {
        install_workspace_cell(state, &mut cell_guard, workspace_strong, search_aggression).await;
        return Err(MetadataImportError::Unwritten(unwritten));
    }
    let released = Arc::downgrade(&workspace_strong);
    let lock_dir = workspace_strong.paths().lock.clone();
    let_go_of(workspace_strong).await;
    let releasing = match held_past_release(&released, &lock_dir, IMPORT_DRAIN_DEADLINE).await {
        Release::Held(workspace) => {
            install_workspace_cell(state, &mut cell_guard, workspace, search_aggression).await;
            return Err(MetadataImportError::Busy);
        }
        Release::LetGo => false,
        Release::LockNotFreed => true,
    };

    let import_result = {
        let (state, ops, archive) = (
            Arc::clone(state),
            Arc::clone(&ops),
            archive.path().to_path_buf(),
        );
        on_the_pool("import the metadata archive", move || {
            ops.import_archive(&state, &archive, options)
        })
        .await
    };
    let reopened = match reopen_released(IMPORT_DRAIN_DEADLINE, &lock_dir, || {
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
                IMPORT_DRAIN_DEADLINE,
                lock_dir,
                open,
                search_aggression,
            );
            return Err(MetadataImportError::Core(error));
        }
    };
    install_workspace_cell(
        state,
        &mut cell_guard,
        reopened.workspace,
        search_aggression,
    )
    .await;

    match (import_result, reopened.recovered_from) {
        // The lock this route gave up waiting for was still on its way out
        // when chan-workspace refused the import over it, and is free again
        // by the reopen: a retry finds it free. A lock refusal after the wait
        // saw the lock free is another process's, and answers as that. A
        // lock the reopen waited for is in neither answer: an import that
        // was done answers success over the workspace it reopened.
        (Err(error), _) if releasing && lock_still_held(&error) => Err(MetadataImportError::Busy),
        (Err(error), _) | (Ok(_), Some(error)) => Err(MetadataImportError::Core(error)),
        (Ok(report), None) => Ok(report),
    }
}

/// How long a tenant waits before it first asks again for the workspace a
/// reset or an import let go and could not reopen, and the most it waits
/// between two asks.
#[cfg(not(test))]
const REOPEN_ASK_FIRST: Duration = Duration::from_secs(1);
#[cfg(not(test))]
const REOPEN_ASK_MOST: Duration = Duration::from_secs(30);
#[cfg(test)]
const REOPEN_ASK_FIRST: Duration = Duration::from_millis(50);
#[cfg(test)]
const REOPEN_ASK_MOST: Duration = Duration::from_millis(400);

/// How a tenant asks for its workspace again: the open its reset or import
/// made, run on the blocking pool.
pub(super) type Reopen =
    Arc<dyn Fn(&AppState) -> chan_workspace::Result<Arc<Workspace>> + Send + Sync>;

/// A reset's or an import's reopen failed with `error`, its old workspace let
/// go and the cell empty: unless the workspace is no longer registered, which
/// no reopen mends, the tenant owes its cell a workspace. Requests that find
/// the cell empty then answer that it is being reopened (503 with
/// `Retry-After`) rather than that it is missing, and a task asks for it
/// again after [`REOPEN_ASK_FIRST`], then at twice the last wait up to
/// [`REOPEN_ASK_MOST`], each ask the reopen the swap made within `bound`,
/// with the cell's write guard held, until one fills the cell
/// ([`install_workspace_cell`]). The asks end at the tenant's stop and once
/// the tenant is dropped; the task holds the tenant only for an ask.
///
/// Called with the swap's write guard still held, so no request sees the cell
/// empty before the tenant owes it.
pub(super) fn owe_a_reopen(
    state: &Arc<AppState>,
    error: &chan_workspace::ChanError,
    bound: Duration,
    lock_dir: std::path::PathBuf,
    open: Reopen,
    search_aggression: SearchAggression,
) {
    if matches!(error, chan_workspace::ChanError::WorkspaceNotRegistered(_)) {
        return;
    }
    state
        .reopen_owed
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let tenant = Arc::downgrade(state);
    let mut stop = state.shutdown_rx.clone();
    tokio::spawn(async move {
        let mut wait = REOPEN_ASK_FIRST;
        loop {
            tokio::select! {
                () = tokio::time::sleep(wait) => {}
                () = stopped(&mut stop) => return,
            }
            let Some(state) = tenant.upgrade() else {
                return;
            };
            if ask_for_the_workspace(&state, bound, &lock_dir, &open, search_aggression).await {
                return;
            }
            wait = (wait * 2).min(REOPEN_ASK_MOST);
        }
    });
}

/// Once the tenant is told to stop. A stop signal whose sender is gone never
/// resolves: the tenant's state is gone with it, which ends the asks.
async fn stopped(stop: &mut tokio::sync::watch::Receiver<bool>) {
    while !*stop.borrow_and_update() {
        if stop.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// One ask of [`owe_a_reopen`]: whether the tenant is done asking, the cell
/// filled (by this ask, or another fill), the workspace no longer registered,
/// or the tenant stopping.
async fn ask_for_the_workspace(
    state: &Arc<AppState>,
    bound: Duration,
    lock_dir: &Path,
    open: &Reopen,
    search_aggression: SearchAggression,
) -> bool {
    let mut cell = Arc::clone(&state.workspace_cell).write_owned().await;
    if cell.is_some() {
        state
            .reopen_owed
            .store(false, std::sync::atomic::Ordering::SeqCst);
        return true;
    }
    if *state.shutdown_rx.borrow() {
        return true;
    }
    let reopened = reopen_released(bound, lock_dir, || {
        let (state, open) = (Arc::clone(state), Arc::clone(open));
        on_the_pool("reopen the workspace", move || open(state.as_ref()))
    })
    .await;
    match reopened {
        Ok(reopened) => {
            install_workspace_cell(state, &mut cell, reopened.workspace, search_aggression).await;
            state
                .reopen_owed
                .store(false, std::sync::atomic::Ordering::SeqCst);
            tracing::info!(
                root = %state.workspace_root.display(),
                "reopened the workspace a reset or an import could not"
            );
            true
        }
        Err(chan_workspace::ChanError::WorkspaceNotRegistered(_)) => {
            state
                .reopen_owed
                .store(false, std::sync::atomic::Ordering::SeqCst);
            true
        }
        Err(error) => {
            tracing::warn!(
                root = %state.workspace_root.display(),
                %error,
                "the workspace a reset or an import let go is still not reopened; asking again"
            );
            false
        }
    }
}

/// Run `work`, filesystem work that waits on no path lock, freeze, cell or
/// job another holder keeps, on the blocking pool. A job that panicked, or
/// that a stopping runtime cancelled before it ran, is an I/O error naming
/// `what`.
pub(super) async fn on_the_pool<T: Send + 'static>(
    what: &'static str,
    work: impl FnOnce() -> chan_workspace::Result<T> + Send + 'static,
) -> chan_workspace::Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| chan_workspace::ChanError::Io(format!("{what}: {error}")))?
}

/// Take a route's cell apart for its swap: the indexer told to stop, the
/// watcher and the cell's own clones let go on the blocking pool (the
/// watcher's drop joins its thread, which may be in the filesystem), and
/// one strong reference kept for the drain to count against.
pub(super) async fn let_the_cell_go(cell: WorkspaceCell) -> Arc<Workspace> {
    // Nudge the rebuild to bail at its next per-file check so a long
    // cold-boot reindex doesn't pin the workspace past the deadline.
    cell.indexer.cancel();
    let workspace = cell.workspace.clone();
    let _ = tokio::task::spawn_blocking(move || drop(cell)).await;
    workspace
}

/// Whether every other strong reference to `workspace` (in-flight handlers
/// and MCP tool bodies, the dropped indexer's detached tasks) went within
/// `bound`, looked at again every 25 ms without a thread.
pub(super) async fn drained(workspace: &Arc<Workspace>, bound: Duration) -> bool {
    let deadline = Instant::now() + bound;
    while Arc::strong_count(workspace) > 1 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    Arc::strong_count(workspace) == 1
}

/// Drop a route's reference to the workspace it let go on the blocking pool:
/// when it is the last, the workspace's drop joins its workers and releases
/// its writer lock there.
pub(super) async fn let_go_of(workspace: Arc<Workspace>) {
    let _ = tokio::task::spawn_blocking(move || drop(workspace)).await;
}

/// How often a route looks again for the workspace it let go.
const RELEASE_POLL: Duration = Duration::from_millis(2);

/// One of a reset's or an import's four waits for the workspace it lets go.
#[cfg(all(test, unix))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RouteWait {
    /// For in-flight clones to drain.
    Drain,
    /// For the workspace's last owner.
    Owners,
    /// For its writer lock.
    Lock,
    /// For a reopen refused over that lock.
    Reopen,
}

/// The bounds a test sets on a reset's or an import's four waits for one
/// workspace; `None` keeps the bound the route passes. A test that waits
/// one of them out keeps it and lengthens the others past any host's cost,
/// so its outcome reads which wait ran out, never how fast the host ran
/// the others.
#[cfg(all(test, unix))]
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct TestWaitBounds {
    pub(super) drain: Option<Duration>,
    pub(super) owners: Option<Duration>,
    pub(super) lock: Option<Duration>,
    pub(super) reopen: Option<Duration>,
}

#[cfg(all(test, unix))]
impl TestWaitBounds {
    fn of(&self, wait: RouteWait) -> Option<Duration> {
        match wait {
            RouteWait::Drain => self.drain,
            RouteWait::Owners => self.owners,
            RouteWait::Lock => self.lock,
            RouteWait::Reopen => self.reopen,
        }
    }
}

/// A test's bounds for one workspace's waits, and the bound the route
/// passed for each wait it made, in order. A lengthened wait no longer runs
/// at the route's bound, so the record is what keeps that bound under test.
#[cfg(all(test, unix))]
struct TestWaits {
    bounds: TestWaitBounds,
    passed: Vec<(RouteWait, Duration)>,
}

#[cfg(all(test, unix))]
static TEST_WAITS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, TestWaits>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// Set the bounds of the waits a reset or an import makes for the workspace
/// whose writer lock is `lock_dir`.
#[cfg(all(test, unix))]
pub(super) fn set_test_wait_bounds(lock_dir: &Path, bounds: TestWaitBounds) {
    let waits = TestWaits {
        bounds,
        passed: Vec::new(),
    };
    assert!(TEST_WAITS
        .lock()
        .unwrap()
        .insert(lock_dir.to_path_buf(), waits)
        .is_none());
}

/// The bound `wait` over `lock_dir` runs at: the test's, or the route's own
/// `bound` when the test set none or kept that one. Records `bound` when
/// the test set bounds for `lock_dir`.
#[cfg(all(test, unix))]
pub(super) fn test_wait_bound(lock_dir: &Path, wait: RouteWait, bound: Duration) -> Duration {
    let mut waits = TEST_WAITS.lock().unwrap();
    let Some(waits) = waits.get_mut(lock_dir) else {
        return bound;
    };
    waits.passed.push((wait, bound));
    waits.bounds.of(wait).unwrap_or(bound)
}

/// The bound the route passed for each wait it made over `lock_dir`, in
/// the order it made them.
#[cfg(all(test, unix))]
pub(super) fn test_waits_passed(lock_dir: &Path) -> Vec<(RouteWait, Duration)> {
    TEST_WAITS
        .lock()
        .unwrap()
        .get(lock_dir)
        .map(|waits| waits.passed.clone())
        .unwrap_or_default()
}

#[cfg(all(test, unix))]
type TestHook = Box<dyn FnOnce() + Send>;

#[cfg(all(test, unix))]
static TEST_LOCK_WAIT_HOOKS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, TestHook>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// Hooks run at a reopen's first refusal over a held writer lock, keyed by
/// that lock's directory. A map of their own: the wait for the lock takes
/// its hook at its first look, before the route's operation is refused.
#[cfg(all(test, unix))]
static TEST_REOPEN_REFUSED_HOOKS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, TestHook>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

#[cfg(all(test, unix))]
pub(super) fn on_test_lock_wait(lock_dir: &Path, hook: impl FnOnce() + Send + 'static) {
    assert!(TEST_LOCK_WAIT_HOOKS
        .lock()
        .unwrap()
        .insert(lock_dir.to_path_buf(), Box::new(hook))
        .is_none());
}

#[cfg(all(test, unix))]
pub(super) fn on_test_reopen_refused(lock_dir: &Path, hook: impl FnOnce() + Send + 'static) {
    assert!(TEST_REOPEN_REFUSED_HOOKS
        .lock()
        .unwrap()
        .insert(lock_dir.to_path_buf(), Box::new(hook))
        .is_none());
}

/// How often a route asks again for a workspace whose lock is still held.
const REOPEN_POLL: Duration = Duration::from_millis(25);

/// Wait, once a route has dropped its own reference, until the workspace is
/// let go: no strong reference left and its writer lock free, the two facts
/// the host's teardown waits for before it answers.
///
/// A route counts its reference down to one before it drops it, but the count
/// does not see a weak reference, and an owner that upgrades one between the
/// count and the drop becomes the workspace's last owner. The workspace and
/// its lock then go when that owner lets go, on its thread, and until then
/// chan-workspace refuses a reset or an import as a workspace still open in
/// this process.
///
/// The wait has two bounds of `bound` each. The first is for that owner. The
/// second starts when no owner is left: the workspace's drop is then under
/// way on its last owner's thread, and it releases the lock last, after it
/// has joined the recovery worker and closed the index.
///
/// What the wait ended on is the caller's to act on: see [`Release`]. It
/// waits without a thread: the owner it waits for may be a job queued for
/// the blocking pool. Each look at the lock asks the filesystem on the pool.
pub(super) async fn held_past_release(
    released: &Weak<Workspace>,
    lock_dir: &Path,
    bound: Duration,
) -> Release {
    let (owners_bound, lock_bound) = (bound, bound);
    #[cfg(all(test, unix))]
    let (owners_bound, lock_bound) = (
        test_wait_bound(lock_dir, RouteWait::Owners, owners_bound),
        test_wait_bound(lock_dir, RouteWait::Lock, lock_bound),
    );
    let owners_deadline = Instant::now() + owners_bound;
    while released.strong_count() > 0 {
        if Instant::now() >= owners_deadline {
            // An owner that lets go between the count and this upgrade leaves
            // nothing to put back, and its drop is under way.
            if let Some(workspace) = released.upgrade() {
                return Release::Held(workspace);
            }
            break;
        }
        tokio::time::sleep(RELEASE_POLL).await;
    }
    let lock_deadline = Instant::now() + lock_bound;
    while !lock_is_free(lock_dir).await {
        #[cfg(all(test, unix))]
        {
            let hook = TEST_LOCK_WAIT_HOOKS.lock().unwrap().remove(lock_dir);
            if let Some(hook) = hook {
                hook();
            }
        }
        if Instant::now() >= lock_deadline {
            return Release::LockNotFreed;
        }
        tokio::time::sleep(RELEASE_POLL).await;
    }
    Release::LetGo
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

/// What [`held_past_release`] ended on.
pub(super) enum Release {
    /// No owner is left and the writer lock was seen free. A lock that
    /// chan-workspace then refuses the caller over was taken since, by
    /// another process.
    LetGo,
    /// An owner still holds the workspace at the end of the first bound. The
    /// caller puts it back in its cell and answers busy.
    Held(Arc<Workspace>),
    /// No owner is left and the wait gave up on the writer lock at the end
    /// of the second bound: the drop this process started still holds it.
    /// The caller's own call to chan-workspace is then refused over it, and
    /// the answer to that refusal is busy.
    LockNotFreed,
}

/// True for chan-workspace's two refusals of a root whose writer lock is
/// held. The drop of a workspace this process let go answers the first while
/// the lock's record still names this process, and the second once the drop
/// has cleared the record and not yet closed the lock. Another process that
/// holds the lock answers the second too, so a caller reads a refusal as its
/// own late release only after [`Release::LockNotFreed`].
pub(super) fn lock_still_held(error: &chan_workspace::ChanError) -> bool {
    matches!(
        error,
        chan_workspace::ChanError::WorkspaceAlreadyOpen
            | chan_workspace::ChanError::WorkspaceLocked
    )
}

/// A workspace reopened for a route's cell, with the first failure of a
/// reopen that a retry recovered from. A refusal over a held lock is a wait
/// and is not such a failure.
pub(super) struct Reopened {
    pub(super) workspace: Arc<Workspace>,
    pub(super) recovered_from: Option<chan_workspace::ChanError>,
}

/// Reopen the workspace a route let go, as restoration work for its cell: a
/// cell left empty reads as a missing workspace to every later request. That
/// is what an `Err` from here leaves: the route returns it with its cell
/// empty, since no workspace is left to put back.
///
/// A reopen refused because the writer lock is held is asked again until
/// `bound` has passed, whoever holds the lock: the drop of the workspace the
/// route let go, which releases it last, or another process that took it
/// since. The cell is filled only by a reopen that succeeds, so such a
/// refusal is a wait, and it is not reported once a reopen succeeds: the
/// route's answer rests on its operation and on what its wait for the
/// release ended on. Any other failure is retried once and kept for the
/// caller's answer when the retry recovers.
///
/// `lock_dir` is the lock directory of the workspace the route let go, by
/// which a test observes the reopen's refusal over that lock. Each reopen is
/// `open`'s job on the blocking pool; the waits between them take no thread.
pub(super) async fn reopen_released<F, Opened>(
    bound: Duration,
    #[cfg_attr(not(all(test, unix)), allow(unused_variables))] lock_dir: &Path,
    mut open: F,
) -> chan_workspace::Result<Reopened>
where
    F: FnMut() -> Opened,
    Opened: std::future::Future<Output = chan_workspace::Result<Arc<Workspace>>>,
{
    #[cfg(all(test, unix))]
    let bound = test_wait_bound(lock_dir, RouteWait::Reopen, bound);
    let deadline = Instant::now() + bound;
    let mut recovered_from = None;
    loop {
        match open().await {
            Ok(workspace) => {
                return Ok(Reopened {
                    workspace,
                    recovered_from,
                })
            }
            Err(error) if lock_still_held(&error) => {
                #[cfg(all(test, unix))]
                {
                    let hook = TEST_REOPEN_REFUSED_HOOKS.lock().unwrap().remove(lock_dir);
                    if let Some(hook) = hook {
                        hook();
                    }
                }
                if Instant::now() >= deadline {
                    return Err(error);
                }
                tokio::time::sleep(REOPEN_POLL).await;
            }
            Err(error) => {
                if recovered_from.is_some() {
                    return Err(error);
                }
                recovered_from = Some(error);
            }
        }
    }
}

#[cfg(all(test, unix))]
struct TestSessionCloseGate {
    entered: tokio::sync::oneshot::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
}

/// How long a session-close test gate holds when its test does not let it
/// go. Every test lets its gate go once it has seen what the gate holds, so
/// a green run never waits this out; it ends a run whose test is stuck
/// behind the route, red and not hung. A test reads that the gate ran out
/// by itself from its release sender, whose receiver is gone by then.
#[cfg(all(test, unix))]
const TEST_SESSION_CLOSE_GATE_GUARD: Duration = Duration::from_secs(60);

#[cfg(all(test, unix))]
static TEST_SESSION_CLOSE_GATES: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, TestSessionCloseGate>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

#[cfg(all(test, unix))]
pub(crate) fn install_test_session_close_gate(
    root: &Path,
    entered: tokio::sync::oneshot::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
) {
    let root = std::fs::canonicalize(root).unwrap();
    assert!(TEST_SESSION_CLOSE_GATES
        .lock()
        .unwrap()
        .insert(root, TestSessionCloseGate { entered, release })
        .is_none());
}

/// When a stand-in for another process that took the workspace's writer lock
/// lets it go, counted from a route's asks for its workspace at its reopen.
#[cfg(all(test, unix))]
#[derive(Clone, Copy)]
pub(super) enum LetsGo {
    /// As the route asks the given time. At the first the lock is free
    /// before the route reopens. A later ask is reached only by a route that
    /// waits at its reopen for the lock, since every ask before it is
    /// refused over that lock.
    AtOpen(usize),
    /// Three of the route's bounds after it first asked, so a reopen that
    /// has no bound ends too.
    PastTheBound,
}

#[cfg(all(test, unix))]
impl LetsGo {
    /// Whether the other process lets go at the route's `ask`th ask for its
    /// workspace, `since_first` after the first of them, beside a reopen
    /// whose bound is `bound`.
    pub(super) fn at(self, ask: usize, since_first: Duration, bound: Duration) -> bool {
        match self {
            LetsGo::AtOpen(open) => ask >= open,
            LetsGo::PastTheBound => since_first >= bound * 3,
        }
    }
}

/// Hold `root`'s writer lock the way another process does: the lock is taken
/// and its record names a live process that is not this one, so chan-workspace
/// refuses this process as it refuses any other and never as the lock's owner.
#[cfg(all(test, unix))]
pub(super) fn another_processes_lock(
    library: &Library,
    root: &Path,
) -> chan_workspace::lock::WorkspaceLock {
    let paths = library
        .workspace_paths_for(root)
        .expect("a registered workspace");
    let lock =
        chan_workspace::lock::WorkspaceLock::acquire(&paths.lock, root).expect("a free lock");
    let record = chan_workspace::lock::LockRecord {
        // Process 1 is alive on every unix and is never this process.
        pid: 1,
        path: std::fs::canonicalize(root)
            .unwrap()
            .to_string_lossy()
            .into_owned(),
        started_at: "2000-01-01T00:00:00Z".to_string(),
    };
    std::fs::write(
        paths.lock.join("writer.lock"),
        serde_json::to_vec(&record).unwrap(),
    )
    .unwrap();
    lock
}

/// Refuses every push to the tenant's documents and drawings while it lives,
/// and every classic write their sessions would take: a share of both
/// registries' freezes, held for a storage reset's or a metadata import's
/// span and by a removal's or a turn-off's hold on the editors. With the
/// cell's write guard, which keeps out every HTTP write that has not taken
/// its workspace yet and the flusher and reconciler, nothing changes a
/// session between the closing flush and the close. One holder's end lets
/// go of its own share only, so overlapping holders never thaw each other.
/// A refused push closes its socket with the `resetting` reason, and a
/// refused classic write answers 503 with `Retry-After`, which a page takes
/// as transient: it keeps its text and sends it again once it can.
pub(crate) struct EditorFreeze {
    _documents: FreezeHold,
    _drawings: FreezeHold,
}

impl EditorFreeze {
    pub(crate) fn new(state: &AppState) -> Self {
        Self {
            _documents: state.doc_sessions.freeze(),
            _drawings: state.scene_sessions.freeze(),
        }
    }
}

/// What a route's close keeps open when text is not on disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Keep {
    /// Nothing: every session closes, and a record keeps what a session
    /// could not write for the next open (a workspace-mode reset).
    Nothing,
    /// Every session, while one holds text its closing flush cannot write
    /// (an import).
    Unwritten,
    /// Every session, while one holds text its closing flush cannot write,
    /// the record store holds text no session does or cannot be read, or a
    /// draft holds text (an Everything reset, which wipes the store and the
    /// drafts). What the store holds is loaded first, so the flush writes
    /// what it can; a record whose file is gone is left for the refusal's
    /// reopen, which keeps it as a draft the person is told of, rather than
    /// made a draft the wipe would take.
    UnwrittenAndRecords,
}

/// Run only after the old workspace has drained, while its cell write guard
/// still excludes new handlers. The flush futures use the retained workspace
/// directly and never read the cell; their record and file writes are leaf
/// jobs of the blocking pool, which no caller holds a thread of meanwhile.
/// The sessions stay closed when the caller then answers busy, whether
/// [`held_past_release`] found the workspace still held or chan-workspace
/// refused the operation over a lock still held.
///
/// Unless `keep` is [`Keep::Nothing`], the closing flush runs with every
/// session still open, and text not on disk closes nothing: every session
/// stays in its registry and every terminal open, and the paths of that text
/// are returned for the caller to refuse on. Past that, the paths returned
/// are those whose text the close could not write.
pub(super) async fn close_workspace_sessions(
    state: &AppState,
    workspace: &Arc<Workspace>,
    reason: &'static str,
    keep: Keep,
) -> Unsettled {
    #[cfg(all(test, unix))]
    {
        let gate = TEST_SESSION_CLOSE_GATES
            .lock()
            .unwrap()
            .remove(workspace.root());
        if let Some(gate) = gate {
            gate.entered.send(()).unwrap();
            tokio::task::spawn_blocking(move || {
                gate.release.recv_timeout(TEST_SESSION_CLOSE_GATE_GUARD)
            })
            .await
            .unwrap()
            .expect("session-close test gate was not released");
        }
    }
    if keep == Keep::UnwrittenAndRecords {
        // A record the opens left (a file they could not look at, one left
        // since) becomes a session the flush below writes, if it can.
        load_editor_recoveries_with(state, workspace, GoneFiles::Leave).await;
    }
    record_every_session(state, workspace).await;
    if keep != Keep::Nothing {
        let mut unwritten = Unsettled {
            paths: flush_workspace_sessions(state, workspace).await,
            ..Unsettled::default()
        };
        if keep == Keep::UnwrittenAndRecords {
            let looked_at = Arc::clone(workspace);
            let (records, drafts) = tokio::task::spawn_blocking(move || {
                (
                    unsettled_records(&looked_at),
                    chan_workspace::sidecar_store::drafts_holding_text(&looked_at.paths().drafts),
                )
            })
            .await
            .unwrap_or_else(|error| {
                // A look that did not return read nothing: the whole store
                // refuses, as one that cannot be opened does.
                tracing::warn!(%error, "looking at the record store and the drafts failed");
                let unread = Unsettled {
                    paths: vec!["./".to_string()],
                    ..Unsettled::default()
                };
                (unread, Vec::new())
            });
            unwritten.extend(records);
            unwritten.drafts = drafts;
        }
        if !unwritten.is_empty() {
            return unwritten;
        }
    }
    let (documents, drawings) = (
        state
            .doc_sessions
            .close_all(reason, Some(workspace), &state.self_writes)
            .await,
        state
            .scene_sessions
            .close_all(reason, Some(workspace), &state.self_writes)
            .await,
    );
    let terminals = Arc::clone(&state.terminal_sessions);
    let _ = tokio::task::spawn_blocking(move || terminals.close_all(CloseReason::Workspace)).await;
    let kept: Vec<&String> = documents.kept.iter().chain(&drawings.kept).collect();
    if !kept.is_empty() {
        tracing::warn!(
            ?kept,
            reason,
            "the close kept open sessions whose text reached neither its file nor its record"
        );
    }
    let mut unsettled = Unsettled {
        paths: documents.unwritten,
        ..Unsettled::default()
    };
    unsettled.paths.extend(drawings.unwritten);
    unsettled.paths.extend(documents.kept);
    unsettled.paths.extend(drawings.kept);
    unsettled.paths.sort();
    unsettled.paths.dedup();
    unsettled
}

/// How long a hold on the editors waits for the workspace's cell, which a
/// reset or an import holds for its whole swap, before it gives its share
/// of the freeze back: the close's hop budget, by which the close has
/// answered anyway.
const HOLD_CELL_WAIT: std::time::Duration = chan_library::host::REMOVAL_HOP_TIMEOUT;

/// A tenant's one hold on its editors in flight
/// ([`AppState::editor_hold_in_flight`]), claimed without waiting and let go
/// as it drops, once the hold's work has ended.
pub(crate) struct HoldClaim(Arc<AppState>);

impl HoldClaim {
    /// Claim `state`'s hold, or `None` while another is in flight.
    pub(crate) fn take(state: &Arc<AppState>) -> Option<Self> {
        state
            .editor_hold_in_flight
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
            )
            .ok()?;
        Some(Self(Arc::clone(state)))
    }
}

impl Drop for HoldClaim {
    fn drop(&mut self) {
        self.0
            .editor_hold_in_flight
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

/// The tenant's side of a hold on a mounted workspace's editors before a
/// removal or a turn-off closes it
/// (`chan_library::WorkspaceCellHandle::hold_editors`): freeze them, then,
/// with the cell's write guard held so no HTTP write, flusher or reconciler
/// changes a session meanwhile, write the record of every document and
/// every drawing, and only then flush every session of both kinds, with
/// every session open. Answers the freeze, which the caller keeps through
/// its close or drops to thaw, beside the paths whose text reached neither
/// its file nor its record. The cell is waited for within
/// [`HOLD_CELL_WAIT`]: one another operation (a reset, an import) holds past
/// it answers `EditorsStillWriting`, with this hold's share of the freeze let
/// go. Once the cell is taken, the freeze and the cell's guard last as long
/// as the writes do: on a root that stopped answering, until it answers.
///
/// Every wait here, for the cell and for each session's locks and writes,
/// is made without a thread of the blocking pool; each write is a leaf job
/// of the pool. So however many tenants hold at once, the writes they ask
/// of the pool find its threads.
pub(crate) async fn hold_editors(
    state: Arc<AppState>,
) -> Result<(EditorFreeze, Vec<String>), chan_library::Error> {
    let freeze = EditorFreeze::new(&state);
    let Ok(cell) = tokio::time::timeout(
        HOLD_CELL_WAIT,
        Arc::clone(&state.workspace_cell).write_owned(),
    )
    .await
    else {
        return Err(chan_library::Error::EditorsStillWriting);
    };
    let workspace = cell.as_ref().map(|cell| Arc::clone(&cell.workspace));
    if let Some(workspace) = &workspace {
        record_every_session(&state, workspace).await;
    }
    let mut unrecorded = state
        .doc_sessions
        .flush_and_record_all(workspace.as_ref(), &state.self_writes)
        .await;
    unrecorded.extend(
        state
            .scene_sessions
            .flush_and_record_all(workspace.as_ref(), &state.self_writes)
            .await,
    );
    unrecorded.sort();
    drop(cell);
    Ok((freeze, unrecorded))
}

/// Write or remove the record of every document and every drawing session
/// for its state now, both kinds before either is flushed to the workspace,
/// so a file write that stalls keeps no session of either kind from its
/// record.
async fn record_every_session(state: &AppState, workspace: &Arc<Workspace>) {
    state.doc_sessions.record_all(workspace).await;
    state.scene_sessions.record_all(workspace).await;
}

/// What the record store holds that no file does, or cannot be read,
/// documents and drawings
/// ([`recovery::unsettled`](crate::doc_sessions::recovery::unsettled)).
fn unsettled_records(workspace: &Workspace) -> Unsettled {
    use crate::doc_sessions::recovery::{unsettled, RecoveryKind};
    let mut found = unsettled(workspace, RecoveryKind::Document);
    found.extend(unsettled(workspace, RecoveryKind::Scene));
    found
}

/// Flush every document and drawing session of `workspace`, closing none,
/// and return the paths whose text is still not on disk.
async fn flush_workspace_sessions(state: &AppState, workspace: &Arc<Workspace>) -> Vec<String> {
    let mut unwritten = state
        .doc_sessions
        .flush_all(workspace, &state.self_writes)
        .await;
    unwritten.extend(
        state
            .scene_sessions
            .flush_all(workspace, &state.self_writes)
            .await,
    );
    unwritten
}

/// A route's close of a stopped tenant's editors, as its flushers would
/// close them: both registries frozen and the record of every session of
/// both kinds written before either kind is written to its file, then both
/// kinds closed at once, a page told of text that reached neither, and told
/// `closed` only when the stop is a close.
async fn close_editors_at_shutdown(state: &AppState, workspace: &Arc<Workspace>) {
    let _frozen = EditorFreeze::new(state);
    record_every_session(state, workspace).await;
    let kind = state.tenant_stop.kind();
    let (documents, drawings) = futures::join!(
        state
            .doc_sessions
            .close_all_at_shutdown(Some(workspace), &state.self_writes, kind),
        state
            .scene_sessions
            .close_all_at_shutdown(Some(workspace), &state.self_writes, kind),
    );
    let lost: Vec<&String> = documents.lost.iter().chain(&drawings.lost).collect();
    if !lost.is_empty() {
        tracing::warn!(
            ?lost,
            "at a stop, text reached neither its file nor a recovery copy; its pages were told \
             it is lost on the server"
        );
    }
}

pub(super) fn workspace_search_aggression(
    state: &AppState,
) -> Result<SearchAggression, WorkspaceCellInstallError> {
    state
        .server_config
        .lock()
        .map(|config| config.search.aggression)
        .map_err(|_| WorkspaceCellInstallError::Poisoned("server config lock"))
}

/// Load the editor recovery records a previous process (or the sessions
/// this one closed) left for `workspace`, documents and drawings, into the
/// tenant's registries. Called before the workspace serves a request: at
/// startup and at every fill of the cell, which its write guard keeps from
/// handlers until it returns. Each path's lock is awaited without a thread,
/// and only then is that record's filesystem work a job of the blocking
/// pool, so an attach that holds a path while its own read waits for a
/// thread of the pool always gets one.
pub(crate) async fn load_editor_recoveries(state: &AppState, workspace: &Arc<Workspace>) {
    load_editor_recoveries_with(state, workspace, GoneFiles::Draft).await;
}

/// [`load_editor_recoveries`], doing `gone` with a record whose file is gone.
async fn load_editor_recoveries_with(
    state: &AppState,
    workspace: &Arc<Workspace>,
    gone: GoneFiles,
) {
    state
        .doc_sessions
        .load_recoveries_with(workspace, gone)
        .await;
    state
        .scene_sessions
        .load_recoveries_with(workspace, gone)
        .await;
}

/// Fill the cell with `workspace`, whose recovery records are loaded into the
/// registries first, and stand in for the flushers of a tenant told to stop:
/// every fill a route makes, its swap's end, its busy restore and the restore
/// after a refusal, and the tenant's own later ask for a workspace a swap
/// could not reopen.
///
/// A flusher told to stop closes the sessions once it can read the cell, but
/// the tenant's task owner aborts a flusher that has not ended by the end of
/// its shutdown grace, and a swap or a hold that begins as the stop lands, or
/// after it, can last past that. So at a stop the fill flushes and closes the
/// document and drawing sessions itself, those it loaded from records and
/// those a close kept included, as a stopped flusher does, and leaves the
/// terminals to the tenant's teardown.
///
/// The stop signal is read last, with the cell filled and its write guard
/// still held. A stop that lands after that read finds a cell its flushers
/// can read at their next look, with their whole grace ahead of them. The
/// signal's value is all that is read: the task owner sends it before every
/// abort it makes, so a tenant whose signal reads false has aborted nothing.
pub(super) async fn install_workspace_cell(
    state: &AppState,
    cell_slot: &mut Option<WorkspaceCell>,
    workspace: Arc<Workspace>,
    search_aggression: SearchAggression,
) {
    load_editor_recoveries(state, &workspace).await;
    #[cfg(test)]
    {
        let hook = TEST_CELL_FILL_HOOKS
            .lock()
            .unwrap()
            .remove(&watch_failure_key(workspace.root()));
        if let Some(hook) = hook {
            hook();
        }
    }
    let bridge = make_watch_bridge(
        &state.events_tx,
        &state.index_events_tx,
        &state.self_writes,
        &state.scope_registry,
        workspace.root().to_path_buf(),
    );
    // A watcher is an accelerator, not workspace authority. Boot already
    // serves without one when the host exhausts its watch limit; a cell swap
    // must preserve the same degraded-but-serving contract. Registering it
    // walks the workspace, and starting the indexer reads its index: both
    // are the blocking pool's.
    let index_events = state.index_events_tx.subscribe();
    let progress = make_progress_broadcast(&state.events_tx);
    let events_tx = state.events_tx.clone();
    let started = Arc::clone(&workspace);
    let (watch_handle, indexer) = tokio::task::spawn_blocking(move || {
        let watch_handle = match register_workspace_watch(&started, bridge) {
            Ok(handle) => Some(handle),
            Err(error) => {
                tracing::warn!(
                    %error,
                    path = %started.root().display(),
                    "filesystem watcher registration failed after workspace swap"
                );
                None
            }
        };
        let indexer = Arc::new(Indexer::spawn(
            Arc::clone(&started),
            index_events,
            true,
            search_aggression,
            progress,
            events_tx,
        ));
        (watch_handle, indexer)
    })
    .await
    .expect("starting the workspace's watcher and indexer");
    *cell_slot = Some(WorkspaceCell {
        workspace: Arc::clone(&workspace),
        watch_handle,
        indexer,
    });
    let stopped = *state.shutdown_rx.borrow();
    if stopped {
        close_editors_at_shutdown(state, &workspace).await;
    }
}

fn register_workspace_watch(
    workspace: &Arc<Workspace>,
    bridge: Arc<dyn WatchCallback>,
) -> chan_workspace::Result<WatchHandle> {
    #[cfg(test)]
    if take_test_watch_registration_failure(workspace.root()) {
        return Err(chan_workspace::ChanError::Io(
            "injected watcher registration failure".into(),
        ));
    }
    workspace.watch(bridge)
}

/// Roots whose next watcher registration fails, process-wide: the
/// registration runs on a thread of the blocking pool, not the test's.
#[cfg(test)]
static TEST_WATCH_REGISTRATION_FAILURES: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashSet<std::path::PathBuf>>,
> = std::sync::LazyLock::new(Default::default);

/// What a test runs inside one fill of the workspace cell of a root.
#[cfg(test)]
type TestCellFillHook = Box<dyn FnOnce() + Send>;

/// Test seam: hooks keyed by root, each run once at the start of the next
/// fill of that root's workspace cell, on the thread that fills it, so that
/// what a hook does lands inside the fill.
#[cfg(test)]
static TEST_CELL_FILL_HOOKS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, TestCellFillHook>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// Key both ends of the injection on the canonical path.
///
/// The injecting side holds a raw `TempDir` path while the consuming side
/// asks `Workspace::root()`, which is the registry's already-canonicalized
/// `root_path`. On Linux a `/tmp` path canonicalizes to itself and the two
/// agree by accident. On macOS `/var` is a symlink to `/private/var`, so the
/// same workspace is `/var/folders/...` on one side and `/private/var/folders/...`
/// on the other, the lookup misses, no failure is injected, and a test that
/// asserts the watcher did NOT register sees a healthy handle instead.
///
/// Falling back to the input when canonicalization fails matches
/// `Library`'s own `canonical_key`: a root that cannot be resolved still has
/// to produce a stable key rather than an error.
#[cfg(test)]
fn watch_failure_key(root: &Path) -> std::path::PathBuf {
    std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())
}

#[cfg(test)]
pub(super) fn inject_test_watch_registration_failure(root: &Path) {
    TEST_WATCH_REGISTRATION_FAILURES
        .lock()
        .unwrap()
        .insert(watch_failure_key(root));
}

/// Run `hook` inside the next fill of the workspace cell of `root`.
#[cfg(test)]
pub(crate) fn on_test_cell_fill(root: &Path, hook: impl FnOnce() + Send + 'static) {
    TEST_CELL_FILL_HOOKS
        .lock()
        .unwrap()
        .insert(watch_failure_key(root), Box::new(hook));
}

#[cfg(test)]
fn take_test_watch_registration_failure(root: &Path) -> bool {
    TEST_WATCH_REGISTRATION_FAILURES
        .lock()
        .unwrap()
        .remove(&watch_failure_key(root))
}

fn safe_filename_fragment(value: &str) -> String {
    let out: String = value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "workspace".to_string()
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A host's refusal of a removal over unsaved text, in the words a
    /// control socket and a desktop answer with behind what they were doing
    /// to which path, is read as that refusal, from the guard and from the
    /// editors' hold alike; another answer is not.
    #[test]
    fn a_removal_refused_over_unsaved_text_is_read_as_that_refusal() {
        let root = Path::new("/srv/notes");
        let guard = chan_library::Error::Core(chan_workspace::ChanError::UnsavedRecoveryText {
            store: "/home/u/.chan/workspaces/k/editor-sessions".into(),
            records: vec!["v1/documents/a.md.json".into()],
            unreadable: Vec::new(),
            drafts: vec!["untitled-1".into()],
        });
        let hold = chan_library::Error::UnwrittenText {
            paths: vec!["a.md".into()],
        };
        for refused in [&guard, &hold] {
            let words = removal_refusal_sentence(refused, root).expect("a refusal's words");
            let answer = format!("removing {}: {words}", root.display());
            assert!(answers_unsaved_text(&answer), "{answer}");
        }
        assert!(
            removal_refusal_sentence(&guard, root)
                .is_some_and(|words| words.contains("untitled-1") && words.contains("draft")),
            "the refusal does not name the draft"
        );
        for other in [
            "removing /srv/notes: workspace is still releasing; retry",
            r#"{"error":"live_terminals","active_terminals":2}"#,
            "no workspace registered for /srv/notes",
            "removing /srv/unsaved text/notes: workspace is locked",
        ] {
            assert!(!answers_unsaved_text(other), "{other}");
        }
        assert!(removal_refusal_sentence(
            &chan_library::Error::Core(chan_workspace::ChanError::WorkspaceAlreadyOpen),
            root
        )
        .is_none());
    }

    /// The words of a refusal over text in neither its file nor its record
    /// offer only what clears it: fixing what stops the writes, saving the
    /// text elsewhere, or a forget that discards it, which a surface that
    /// knows the workspace's root names as the command to run. No close,
    /// forced or not, goes past such text. A hold that does not answer says
    /// it may be waiting on another operation, not only on the disk.
    #[test]
    fn unwritten_text_words_name_only_what_clears_it() {
        let hold = chan_library::Error::UnwrittenText {
            paths: vec!["a.md".into()],
        };
        let words = hold.to_string();
        assert!(
            words.contains("fix what stops the writes")
                && words.contains("save that text elsewhere")
                && !words.contains("forced"),
            "{words}"
        );
        let removal =
            removal_refusal_sentence(&hold, Path::new("/srv/notes")).expect("a refusal's words");
        assert!(
            removal.contains("`chan workspace forget --discard-unsaved '/srv/notes'`")
                && !removal.contains("forced"),
            "{removal}"
        );
        let still = chan_library::Error::EditorsStillWriting.to_string();
        assert!(
            still.contains("still writing, or waiting for another operation on this workspace")
                && still.ends_with(chan_library::WORKSPACE_STILL_RELEASING),
            "{still}"
        );
    }

    /// The forget that discards a workspace's unsaved text is a command a
    /// person can paste into a shell whatever its root holds: the root is
    /// quoted, a single quote in it too, in the words of a removal's
    /// refusal over text in neither file nor record and over its records.
    #[cfg(unix)]
    #[test]
    fn the_discard_command_quotes_the_root_for_a_shell() {
        let root = Path::new("/srv/my notes/it's $HOME");
        let quoted = r#"`chan workspace forget --discard-unsaved '/srv/my notes/it'\''s $HOME'`"#;
        let hold = chan_library::Error::UnwrittenText {
            paths: vec!["a.md".into()],
        };
        let records = chan_library::Error::Core(chan_workspace::ChanError::UnsavedRecoveryText {
            store: std::path::PathBuf::from("/home/me/.chan/w/editor-sessions"),
            records: vec!["v1/documents/a.md.json".into()],
            unreadable: Vec::new(),
            drafts: Vec::new(),
        });
        for refused in [hold, records] {
            let words = removal_refusal_sentence(&refused, root).expect("a refusal's words");
            assert!(words.contains(quoted), "{words}");
        }
    }

    /// A removal or a close refused before it closed anything, over text that
    /// reached neither its file nor its record, answers 409
    /// `unsaved_documents` with the paths beside its words.
    #[tokio::test]
    async fn an_unwritten_text_refusal_is_a_409_naming_the_paths() {
        let response = unwritten_text_refusal(
            &chan_library::Error::UnwrittenText {
                paths: vec!["a.md".into(), "b.excalidraw".into()],
            },
            None,
        );
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["code"], "unsaved_documents", "{body}");
        assert_eq!(
            body["paths"],
            serde_json::json!(["a.md", "b.excalidraw"]),
            "{body}"
        );
        assert!(
            body["error"]
                .as_str()
                .is_some_and(|said| said.starts_with("unsaved text: a.md, b.excalidraw")),
            "{body}"
        );
    }

    /// A writer lock held with no owner left, which is what the drop of a
    /// workspace looks like from outside: its last reference is gone and
    /// its lock goes last.
    fn a_held_lock() -> (
        tempfile::TempDir,
        std::path::PathBuf,
        chan_workspace::lock::WorkspaceLock,
    ) {
        let dir = tempfile::TempDir::new().unwrap();
        let lock_dir = dir.path().join("lock");
        let held = chan_workspace::lock::WorkspaceLock::acquire(&lock_dir, dir.path()).unwrap();
        (dir, lock_dir, held)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_wait_for_a_released_workspace_ends_only_once_its_lock_is_free() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let (_dir, lock_dir, held) = a_held_lock();
        let freed = Arc::new(AtomicBool::new(false));
        let holder = std::thread::spawn({
            let freed = freed.clone();
            move || {
                std::thread::sleep(Duration::from_millis(100));
                freed.store(true, Ordering::SeqCst);
                drop(held);
            }
        });

        let release = held_past_release(&Weak::new(), &lock_dir, Duration::from_secs(30)).await;

        assert!(
            freed.load(Ordering::SeqCst),
            "the wait ended while the writer lock was still held"
        );
        assert!(matches!(release, Release::LetGo));
        holder.join().unwrap();
    }

    #[test]
    fn the_wait_for_a_released_workspace_gives_up_on_its_lock_at_its_bound() {
        let (_dir, lock_dir, held) = a_held_lock();
        let bound = Duration::from_millis(100);
        // A wait that has no bound never returns, so it runs on a thread of
        // its own and the pin gives it this long past its bound.
        let margin = Duration::from_secs(5);
        let (ended, wait_ended) = std::sync::mpsc::channel();
        let started = Instant::now();
        let waiter = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let release = runtime.block_on(held_past_release(&Weak::new(), &lock_dir, bound));
            let gave_up_on_the_lock = matches!(release, Release::LockNotFreed);
            let _ = ended.send((started.elapsed(), gave_up_on_the_lock));
        });

        let outcome = wait_ended.recv_timeout(bound + margin);
        // Free the lock, so a wait that outlasted its bound can end.
        drop(held);
        waiter.join().unwrap();

        let (waited, gave_up_on_the_lock) = outcome.unwrap_or_else(|_| {
            panic!(
                "the wait for a held lock was still going {margin:?} past its bound of {bound:?}"
            )
        });
        assert!(
            waited >= bound,
            "the wait for a held lock ended after {waited:?}, inside its bound of {bound:?}"
        );
        assert!(
            gave_up_on_the_lock,
            "the wait did not say that it gave up on a lock still held at its bound"
        );
    }

    #[test]
    fn safe_filename_fragment_strips_path_characters() {
        assert_eq!(
            safe_filename_fragment("/tmp/workspace root"),
            "tmp-workspace-root"
        );
        assert_eq!(safe_filename_fragment(""), "workspace");
    }

    #[test]
    fn export_metadata_download_returns_archive_bytes() {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        workspace.write_text("note.md", "hello").unwrap();
        drop(workspace);

        let download = export_metadata_download(&lib, root.path()).unwrap();

        assert!(download.filename.ends_with(".tar.zst"));
        assert!(!download.bytes.is_empty());
    }

    #[cfg(unix)]
    struct ImportTestState {
        _config: tempfile::TempDir,
        _root: tempfile::TempDir,
        state: Arc<AppState>,
        archive: Vec<u8>,
    }

    /// A served workspace and an archive of its own metadata. Called inside a
    /// runtime, where the state's indexer starts its tasks.
    #[cfg(unix)]
    fn import_test_state() -> ImportTestState {
        let config = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let library = Library::open_at(config.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let workspace = library.open_workspace(root.path()).unwrap();
        workspace.write_text("note.md", "hello").unwrap();
        let state = Arc::new(crate::state::test_support::workspace_app_state(
            library,
            root.path().to_path_buf(),
            workspace,
        ));
        let exported = tempfile::TempDir::new().unwrap();
        let path = exported.path().join("metadata.tar.zst");
        state
            .library
            .export_metadata_archive(
                &state.workspace_root,
                &path,
                MetadataExportOptions {
                    chan_version: "test".into(),
                },
            )
            .unwrap();
        let archive = std::fs::read(path).unwrap();
        ImportTestState {
            _config: config,
            _root: root,
            state,
            archive,
        }
    }

    /// Stands in for another process that takes the workspace's writer lock
    /// once the archive is imported: the route has let its workspace go and
    /// seen the lock free by then. The import's rescan reopens the
    /// workspace, which that lock refuses; an import with no rescan is done.
    #[cfg(unix)]
    struct BesideAnotherProcess {
        lock: std::sync::Mutex<Option<chan_workspace::lock::WorkspaceLock>>,
        rescans: bool,
        lets_go: LetsGo,
        open_calls: std::sync::atomic::AtomicUsize,
        first_open: std::sync::Mutex<Option<Instant>>,
        import_ended: std::sync::Mutex<Option<Instant>>,
    }

    #[cfg(unix)]
    impl BesideAnotherProcess {
        fn that_refuses_the_rescan(lets_go: LetsGo) -> Arc<Self> {
            Self::new(true, lets_go)
        }

        fn that_locks_once_the_import_is_done(lets_go: LetsGo) -> Arc<Self> {
            Self::new(false, lets_go)
        }

        fn new(rescans: bool, lets_go: LetsGo) -> Arc<Self> {
            Arc::new(Self {
                lock: std::sync::Mutex::new(None),
                rescans,
                lets_go,
                open_calls: std::sync::atomic::AtomicUsize::new(0),
                first_open: std::sync::Mutex::new(None),
                import_ended: std::sync::Mutex::new(None),
            })
        }

        async fn import(
            self: &Arc<Self>,
            state: &Arc<AppState>,
            archive: &[u8],
        ) -> Result<MetadataImportReport, MetadataImportError> {
            perform_metadata_import_with(
                state,
                archive.to_vec(),
                MetadataImportOptions {
                    rescan: self.rescans,
                    force_scm: false,
                },
                Arc::clone(self),
            )
            .await
        }
    }

    #[cfg(unix)]
    impl ImportWorkspaceOps for BesideAnotherProcess {
        fn import_archive(
            &self,
            state: &AppState,
            archive: &Path,
            options: MetadataImportOptions,
        ) -> chan_workspace::Result<MetadataImportReport> {
            let report = state.library.import_metadata_archive(
                &state.workspace_root,
                archive,
                MetadataImportOptions {
                    rescan: false,
                    ..options
                },
            )?;
            *self.lock.lock().unwrap() = Some(another_processes_lock(
                &state.library,
                &state.workspace_root,
            ));
            let imported = if self.rescans {
                // The rescan's own reopen, which the other process's lock refuses.
                state
                    .library
                    .open_workspace(&state.workspace_root)
                    .map(|_| report)
            } else {
                Ok(report)
            };
            *self.import_ended.lock().unwrap() = Some(Instant::now());
            imported
        }

        fn open_workspace(&self, state: &AppState) -> chan_workspace::Result<Arc<Workspace>> {
            let open_calls = self
                .open_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                + 1;
            let first_open = *self
                .first_open
                .lock()
                .unwrap()
                .get_or_insert_with(Instant::now);
            let lets_go = self
                .lets_go
                .at(open_calls, first_open.elapsed(), IMPORT_DRAIN_DEADLINE);
            if lets_go {
                self.lock.lock().unwrap().take();
            }
            state.library.open_workspace(&state.workspace_root)
        }
    }

    /// The import of `archive`, as the route runs it: its answer's status
    /// and body.
    #[cfg(unix)]
    async fn import(
        state: Arc<AppState>,
        archive: Vec<u8>,
    ) -> (axum::http::StatusCode, serde_json::Value) {
        let response = match perform_metadata_import(&state, archive, false, false).await {
            Ok(report) => Json(report).into_response(),
            Err(error) => err_from_metadata_import(&error),
        };
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    #[cfg(unix)]
    fn open_terminal(state: &AppState) -> crate::terminal_sessions::AttachHandle {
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

    /// A page's push during an import, here as it reaches its close, is
    /// refused for a document and a drawing alike, as during a reset: what
    /// the closing flush finds written stays written through the close.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_push_during_an_import_is_refused() {
        let test = import_test_state();
        let state = test.state.clone();
        let workspace = state.try_workspace().unwrap();
        let board = r#"{"type":"excalidraw","version":2,"source":"t","elements":[],"appState":{},"files":{}}"#;
        workspace.write_text("live.excalidraw", board).unwrap();
        let mut doc = state
            .doc_sessions
            .attach(&workspace, "note.md", "window", None)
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
        let importing = tokio::spawn(import(state.clone(), test.archive.clone()));
        at_close.await.unwrap();
        let pushed = doc.push(
            0,
            None,
            vec![crate::doc_sessions::changes::UpdateJson {
                client_id: "c1".into(),
                changes: serde_json::from_value(serde_json::json!([5, [0, "Y"]])).unwrap(),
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
        let (status, body) = importing.await.unwrap();
        assert_eq!(
            (pushed.is_err(), drawn.is_err(), held),
            (true, true, ("hello".to_string(), 0)),
            "the pushes answered {pushed:?} and {drawn:?}"
        );
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
    }

    /// Text a session holds unwritten when an import closes it (set on the
    /// session at the close, past the freeze no page's push gets through),
    /// with a closing flush that cannot write it, keeps the import from
    /// closing anything: it is refused naming the path, and the same session
    /// is in its registry with its text, the terminals open, its record on
    /// disk.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_import_whose_closing_flush_fails_changes_nothing() {
        use std::os::unix::fs::PermissionsExt;
        let test = import_test_state();
        let state = test.state.clone();
        let workspace = state.try_workspace().unwrap();
        let doc = {
            let mut doc = state
                .doc_sessions
                .attach(&workspace, "note.md", "window", None)
                .await
                .unwrap();
            let _ = doc.take_frames();
            doc
        };
        let terminal = open_terminal(&state);
        let file = workspace.root().join("note.md");
        let record = workspace
            .paths()
            .editor_sessions
            .join("v1/documents/note.md.json");
        drop(workspace);
        let (entered, at_close) = tokio::sync::oneshot::channel();
        let (release, released) = std::sync::mpsc::channel();
        install_test_session_close_gate(&state.workspace_root, entered, released);
        let importing = tokio::spawn(import(state.clone(), test.archive.clone()));
        at_close.await.unwrap();
        doc.session().apply_replace("c1", "helloY").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o444)).unwrap();
        release.send(()).unwrap();
        let (status, body) = importing.await.unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            (status, body["code"].clone(), body["paths"].clone()),
            (
                axum::http::StatusCode::CONFLICT,
                serde_json::json!("unsaved_documents"),
                serde_json::json!(["note.md"])
            ),
            "{body}"
        );
        let kept = state
            .doc_sessions
            .get("note.md")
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
            (true, "helloY", true, true),
            "(same session, its text, terminal open, record on disk)"
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_import_whose_rescan_meets_another_processes_lock_answers_that_lock() {
        let test = import_test_state();
        let ops = BesideAnotherProcess::that_refuses_the_rescan(LetsGo::AtOpen(1));

        let result = ops.import(&test.state, &test.archive).await;

        assert!(
            matches!(
                result,
                Err(MetadataImportError::Core(
                    chan_workspace::ChanError::WorkspaceLocked
                ))
            ),
            "an import that completed and whose rescan met another process's lock \
             must answer that lock: {:?}",
            result.as_ref().err()
        );
        test.state
            .try_workspace()
            .expect("the reopen after the other process let go fills the cell");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_import_refused_over_a_lock_let_go_inside_its_reopens_bound_fills_its_cell() {
        let test = import_test_state();
        let ops = BesideAnotherProcess::that_refuses_the_rescan(LetsGo::AtOpen(3));

        let result = ops.import(&test.state, &test.archive).await;

        assert!(
            matches!(
                result,
                Err(MetadataImportError::Core(
                    chan_workspace::ChanError::WorkspaceLocked
                ))
            ),
            "an import whose rescan met another process's lock must answer that lock: {:?}",
            result.as_ref().err()
        );
        assert!(
            test.state.try_workspace().is_ok(),
            "an import left its cell empty beside a lock that was let go inside its reopen's bound: {:?}",
            test.state.try_workspace().err()
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_import_done_beside_a_lock_let_go_at_its_second_reopen_answers_success() {
        let test = import_test_state();
        let ops = BesideAnotherProcess::that_locks_once_the_import_is_done(LetsGo::AtOpen(2));

        let result = ops.import(&test.state, &test.archive).await;

        assert!(
            result.is_ok(),
            "an import that was done must answer success over the workspace it reopened: {:?}",
            result.as_ref().err()
        );
        test.state
            .try_workspace()
            .expect("the reopen after the other process let go fills the cell");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_import_done_beside_a_lock_let_go_inside_its_reopens_bound_answers_success() {
        let test = import_test_state();
        let ops = BesideAnotherProcess::that_locks_once_the_import_is_done(LetsGo::AtOpen(3));

        let result = ops.import(&test.state, &test.archive).await;

        assert!(
            result.is_ok(),
            "an import that was done must answer success over the workspace it reopened: {:?}",
            result.as_ref().err()
        );
        test.state
            .try_workspace()
            .expect("the reopen after the other process let go fills the cell");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_import_beside_a_lock_held_past_its_reopens_bound_answers_that_lock_and_reopens_later(
    ) {
        let test = import_test_state();
        let ops = BesideAnotherProcess::that_refuses_the_rescan(LetsGo::PastTheBound);

        let result = ops.import(&test.state, &test.archive).await;

        // Timed from the end of the import, which the route's reopen
        // follows: the reopen starts its bound after that end, and before
        // its first ask for the workspace, a job the blocking pool may pick
        // up late. The waits the route makes before its import are no part
        // of the reopen's bound.
        let took = ops
            .import_ended
            .lock()
            .unwrap()
            .expect("the import ran")
            .elapsed();
        assert!(
            matches!(
                result,
                Err(MetadataImportError::Core(
                    chan_workspace::ChanError::WorkspaceLocked
                ))
            ),
            "an import beside a lock held past its reopen's bound must answer that lock: {:?}",
            result.as_ref().err()
        );
        assert!(
            took >= IMPORT_DRAIN_DEADLINE,
            "the import gave up on another process's lock after {took:?}, inside its \
             reopen's bound of {IMPORT_DRAIN_DEADLINE:?}"
        );
        // Until the other process lets go, a request is told to come back;
        // once it has, the tenant's own ask fills the cell.
        let meanwhile = crate::error::err_state(
            &test
                .state
                .try_workspace()
                .expect_err("no workspace while the other process holds the lock"),
        );
        let filled = tokio::time::timeout(IMPORT_DRAIN_DEADLINE * 10, async {
            while test.state.try_workspace().is_err() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .is_ok();
        assert_eq!(
            (
                meanwhile.status(),
                meanwhile
                    .headers()
                    .get(axum::http::header::RETRY_AFTER)
                    .is_some(),
                filled
            ),
            (axum::http::StatusCode::SERVICE_UNAVAILABLE, true, true),
            "(the answer meanwhile, Retry-After, the cell filled once the lock was let go)"
        );
    }
}
