//! Durable document/scene authority metadata.
//!
//! A session owns one bounded JSON record under the `v1/` tree of the
//! workspace's editor-session store, which lives in the workspace's sidecar
//! directory in the chan home and not in the workspace's own tree
//! ([`Workspace::editor_sessions`]). Records use the store's chunk-fed
//! atomic writer, so a crash exposes either the previous complete record or
//! the next one, never a partial JSON file. The matching reader is the
//! store's bounded reader and refuses records above
//! [`RECOVERY_RECORD_LIMIT`].
//!
//! A record exists only while its session holds text the file lacks: a
//! session that turns clean or removed removes its record, and every open of
//! the workspace lists the records a previous process left ([`list`]), loads
//! the dirty and conflicted ones and sweeps the rest. A record is serialized
//! once, through the atomic writer, under [`record_budget`]: one that would
//! not fit is not written, and the record it would have replaced is removed,
//! so no older text stays behind as if it were the session's.

use std::io::{self, Write};

use chan_workspace::{AtomicWriteKind, AtomicWriteSink, ChanError, Workspace, WorkspacePath};
use serde::{Deserialize, Serialize};

use crate::collab_sessions::RecoveryNotice;

const RECOVERY_FORMAT: u8 = 1;

/// Largest editor-session recovery record this reader will accept.
///
/// This deliberately does NOT track the workspace transfer ceiling, and the
/// two being equal today is coincidence rather than duplication. A recovery
/// record is read whole into memory on the editor-open path, so its bound is
/// an allocation bound; the transfer ceiling governs streamed writes and is
/// configured in the tens of gigabytes. Pointing this at the transfer ceiling
/// would turn a corrupt or hostile record into a multi-gigabyte allocation the
/// moment a user opens a file. Do not unify the two constants.
const RECOVERY_RECORD_LIMIT: u64 = 50 * 1024 * 1024;

/// Slack over the two escaped copies of the text a record carries: the
/// field names, the numbers and the conflict's ids.
const RECORD_SLACK: u64 = 64 * 1024;

/// The largest record a session with `write_budget` may write: two copies of
/// the text (the authority and the baseline) at JSON's worst escaping, six
/// bytes for each control character, plus slack, and never more than the
/// reader accepts. Any text within the budget fits until the budget passes
/// about 4 MiB, where the reader's limit takes over.
pub(crate) fn record_budget(write_budget: u64) -> u64 {
    write_budget
        .saturating_mul(12)
        .saturating_add(RECORD_SLACK)
        .min(RECOVERY_RECORD_LIMIT)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RecoveryKind {
    Document,
    Scene,
}

impl RecoveryKind {
    fn directory(self) -> &'static str {
        match self {
            Self::Document => "documents",
            Self::Scene => "scenes",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RecoveryBaseline {
    pub content: String,
    pub content_hash: u64,
    pub mtime_ns: Option<i64>,
    pub authority_version: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RecoveryConflict {
    pub id: String,
    pub baseline_version: u64,
    pub disk_version: u64,
    pub authority_version: u64,
    pub disk_mtime_ns: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum RecoveryState {
    Clean,
    Dirty,
    Conflicted { conflict: RecoveryConflict },
    Removed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RecoveryRecord {
    format: u8,
    pub kind: RecoveryKind,
    pub path: String,
    #[serde(flatten)]
    pub authority: RecoveryAuthority,
    pub baseline: RecoveryBaseline,
    pub lifecycle: RecoveryState,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RecoveryAuthority {
    #[serde(rename = "authority")]
    pub content: String,
    #[serde(rename = "authority_version")]
    pub version: u64,
    pub write_budget: u64,
    pub flushed_mtime_ns: Option<i64>,
}

/// The marker an older release wrote in place of a record that did not fit
/// its budget. It is read, as no record, and swept at the next open; nothing
/// writes one now.
#[derive(Debug, Serialize, Deserialize)]
struct SkippedRecovery {
    format: u8,
    kind: RecoveryKind,
    path: String,
    skipped: bool,
}

/// What the store holds for one path, as the open-time loader sorts it.
pub(crate) enum Stored {
    Missing,
    Record(RecoveryRecord),
    /// An older release's marker for a record that did not fit.
    Skipped,
    /// A record this reader cannot use: corrupt, of another format, or not
    /// its path's. It is left where it is.
    Unusable(ChanError),
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum StoredRecovery {
    Record(RecoveryRecord),
    Skipped(SkippedRecovery),
}

impl RecoveryRecord {
    pub fn new(
        kind: RecoveryKind,
        path: String,
        authority: RecoveryAuthority,
        baseline: RecoveryBaseline,
        lifecycle: RecoveryState,
    ) -> Self {
        Self {
            format: RECOVERY_FORMAT,
            kind,
            path,
            authority,
            baseline,
            lifecycle,
        }
    }

    fn validate_identity(&self, kind: RecoveryKind, path: &str) -> Result<(), ChanError> {
        if self.format != RECOVERY_FORMAT {
            return Err(ChanError::Io(format!(
                "unsupported editor-session recovery format {}",
                self.format
            )));
        }
        if self.kind != kind || self.path != path {
            return Err(ChanError::Io(
                "editor-session recovery identity does not match its path".into(),
            ));
        }
        if self.authority.content.len() as u64 > self.authority.write_budget {
            return Err(ChanError::Io(
                "editor-session recovery authority exceeds its write budget".into(),
            ));
        }
        if crate::disk_echo::content_hash(&self.baseline.content) != self.baseline.content_hash {
            return Err(ChanError::Io(
                "editor-session recovery baseline hash mismatch".into(),
            ));
        }
        if self.baseline.authority_version > self.authority.version {
            return Err(ChanError::Io(
                "editor-session recovery baseline version is ahead of authority".into(),
            ));
        }
        if let RecoveryState::Conflicted { conflict } = &self.lifecycle {
            if conflict.baseline_version != self.baseline.content_hash
                || conflict.authority_version != self.authority.version
            {
                return Err(ChanError::Io(
                    "editor-session recovery conflict version mismatch".into(),
                ));
            }
        }
        Ok(())
    }
}

impl SkippedRecovery {
    fn validate_identity(&self, kind: RecoveryKind, path: &str) -> Result<(), ChanError> {
        if self.format != RECOVERY_FORMAT || self.kind != kind || self.path != path || !self.skipped
        {
            return Err(ChanError::Io(
                "invalid editor-session skipped-recovery marker".into(),
            ));
        }
        Ok(())
    }
}

/// A record's path in the workspace's editor-session store.
fn recovery_path(kind: RecoveryKind, path: &str) -> Result<String, ChanError> {
    chan_workspace::fs_ops::validate_rel(path)?;
    Ok(format!("v1/{}/{}.json", kind.directory(), path))
}

/// The store directory of the records of `kind`.
fn records_dir(kind: RecoveryKind) -> String {
    format!("v1/{}", kind.directory())
}

/// The workspace path whose record the store entry `rel`, under `dir`, is,
/// when its name spells a record's.
fn recorded_path(dir: &str, rel: &str) -> Option<String> {
    let path = rel
        .strip_prefix(dir)?
        .strip_prefix('/')?
        .strip_suffix(".json")?;
    chan_workspace::fs_ops::validate_rel(path)
        .is_ok()
        .then(|| path.to_string())
}

/// The workspace path the records under a part of the store under `dir`
/// are for: `./`, the whole workspace, for `dir` itself; the directory, with
/// its trailing slash, for a directory; the record's path for an entry that
/// spells one, and the entry as a directory for anything else.
fn covered_path(dir: &str, part: &str) -> String {
    match part
        .strip_prefix(dir)
        .map(|rest| rest.trim_start_matches('/'))
    {
        None | Some("") => "./".to_string(),
        Some(rest) if rest.ends_with('/') => rest.to_string(),
        Some(rest) => recorded_path(dir, part).unwrap_or_else(|| format!("{rest}/")),
    }
}

/// The workspace path of every record of `kind` in the store, whatever the
/// record holds. A store entry whose name does not spell a record's is left
/// out, and so is what the store could not read.
pub(crate) fn list(workspace: &Workspace, kind: RecoveryKind) -> Result<Vec<String>, ChanError> {
    let dir = records_dir(kind);
    let mut paths: Vec<String> = workspace
        .editor_sessions()?
        .list(&dir)?
        .records
        .iter()
        .filter_map(|rel| recorded_path(&dir, rel))
        .collect();
    paths.sort();
    Ok(paths)
}

/// What the store may hold of `kind` that no file does: the path of every
/// dirty or conflicted record, of every record that cannot be read or used
/// (which may be either), and of every part of the store that cannot be read
/// ([`covered_path`]). An Everything reset, which wipes the store, refuses
/// while any is left.
pub(crate) fn unsettled(workspace: &Workspace, kind: RecoveryKind) -> Vec<String> {
    let dir = records_dir(kind);
    let listing = match workspace
        .editor_sessions()
        .and_then(|store| store.list(&dir))
    {
        Ok(listing) => listing,
        Err(error) => {
            tracing::warn!(?kind, %error, "the recovery records cannot be listed");
            return vec![covered_path(&dir, &dir)];
        }
    };
    let mut paths: Vec<String> = listing
        .unreadable
        .iter()
        .map(|part| covered_path(&dir, part))
        .collect();
    for path in listing
        .records
        .iter()
        .filter_map(|rel| recorded_path(&dir, rel))
    {
        match read(workspace, kind, &path) {
            Ok(Stored::Missing | Stored::Skipped) => {}
            Ok(Stored::Record(record))
                if matches!(
                    record.lifecycle,
                    RecoveryState::Clean | RecoveryState::Removed
                ) => {}
            Ok(Stored::Record(_)) => paths.push(path),
            Ok(Stored::Unusable(error)) | Err(error) => {
                tracing::warn!(path, ?kind, %error, "a recovery record cannot be read");
                paths.push(path);
            }
        }
    }
    paths
}

/// Classify the file of a record's `path` as the loaders judge it: a path
/// that runs through a file where a directory was can name no file, so it
/// is missing, as surely as a path whose file is gone. Any other error is
/// the error: a file that cannot be looked at is not missing.
pub(crate) fn classify_recorded_file(
    workspace: &Workspace,
    path: &str,
) -> Result<WorkspacePath, ChanError> {
    match workspace.classify_workspace_path(path) {
        Err(_) if parent_is_a_file(workspace, path) => Ok(WorkspacePath::Missing),
        classified => classified,
    }
}

/// Whether a directory `path` runs through is a file now (or another entry
/// that is not a directory, a symlink aside).
fn parent_is_a_file(workspace: &Workspace, path: &str) -> bool {
    let mut parent = String::new();
    let mut names = path.split('/').peekable();
    while let Some(name) = names.next() {
        if names.peek().is_none() {
            break;
        }
        if !parent.is_empty() {
            parent.push('/');
        }
        parent.push_str(name);
        match workspace.classify_workspace_path(&parent) {
            Ok(WorkspacePath::Directory(_)) => {}
            Ok(WorkspacePath::Regular(_)) => return true,
            Ok(WorkspacePath::Special(kind)) => {
                return !matches!(kind, chan_workspace::PathKind::Symlink)
            }
            Ok(WorkspacePath::Missing) | Err(_) => return false,
        }
    }
    false
}

/// Remove `path`'s record of `kind`; a record already gone is removed.
pub(crate) fn remove(
    workspace: &Workspace,
    kind: RecoveryKind,
    path: &str,
) -> Result<(), ChanError> {
    workspace
        .editor_sessions()?
        .remove(&recovery_path(kind, path)?)
}

pub(crate) fn load(
    workspace: &Workspace,
    kind: RecoveryKind,
    path: &str,
) -> Result<Option<RecoveryRecord>, ChanError> {
    // A path that is not a workspace path has no record: refused, as before.
    recovery_path(kind, path)?;
    match read(workspace, kind, path) {
        Ok(Stored::Record(record)) => Ok(Some(record)),
        Ok(Stored::Missing | Stored::Skipped) => Ok(None),
        // A store that cannot be opened offers no recovery, as a record
        // that cannot be used does not.
        Ok(Stored::Unusable(error)) | Err(error) => {
            tracing::warn!(
                path,
                ?kind,
                %error,
                "ignoring unusable editor-session recovery record"
            );
            Ok(None)
        }
    }
}

/// Read `path`'s record of `kind` as the open-time loader sorts it. An error
/// is the store's own (it cannot be opened, or the record's path does not
/// validate); a record that cannot be used is [`Stored::Unusable`].
pub(crate) fn read(
    workspace: &Workspace,
    kind: RecoveryKind,
    path: &str,
) -> Result<Stored, ChanError> {
    let recovery_path = recovery_path(kind, path)?;
    workspace.editor_sessions()?;
    Ok(match load_inner(workspace, kind, path, &recovery_path) {
        Ok(stored) => stored,
        Err(error) => Stored::Unusable(error),
    })
}

fn load_inner(
    workspace: &Workspace,
    kind: RecoveryKind,
    path: &str,
    recovery_path: &str,
) -> Result<Stored, ChanError> {
    let store = workspace.editor_sessions()?;
    match store.classify(recovery_path)? {
        WorkspacePath::Missing => return Ok(Stored::Missing),
        WorkspacePath::Regular(stat) if stat.size <= RECOVERY_RECORD_LIMIT => {}
        WorkspacePath::Regular(_) => {
            return Err(ChanError::Io(format!(
                "editor-session recovery record exceeds {RECOVERY_RECORD_LIMIT} bytes"
            )));
        }
        WorkspacePath::Directory(_) | WorkspacePath::Special(_) => {
            return Err(ChanError::Io(
                "editor-session recovery record is not a regular file".into(),
            ));
        }
    }

    let mut reader = store.read_bytes_bounded(recovery_path)?;
    let capacity = usize::try_from(reader.stat().size)
        .unwrap_or(usize::MAX)
        .min(RECOVERY_RECORD_LIMIT as usize);
    let mut bytes = Vec::with_capacity(capacity);
    for chunk in &mut reader {
        let chunk = chunk?;
        let next_len = bytes
            .len()
            .checked_add(chunk.len())
            .ok_or_else(|| ChanError::Io("editor-session recovery size overflow".into()))?;
        if next_len as u64 > RECOVERY_RECORD_LIMIT {
            return Err(ChanError::Io(format!(
                "editor-session recovery record exceeds {RECOVERY_RECORD_LIMIT} bytes"
            )));
        }
        bytes.extend_from_slice(&chunk);
    }
    let stored: StoredRecovery = serde_json::from_slice(&bytes)
        .map_err(|error| ChanError::Io(format!("parse editor-session recovery: {error}")))?;
    match stored {
        StoredRecovery::Record(record) => {
            record.validate_identity(kind, path)?;
            Ok(Stored::Record(record))
        }
        StoredRecovery::Skipped(marker) => {
            marker.validate_identity(kind, path)?;
            Ok(Stored::Skipped)
        }
    }
}

/// How many numbered names a recovered draft tries past its first.
const DRAFT_NAME_TRIES: u32 = 64;

/// The longest draft name derived from a path, in bytes: well under the
/// usual 255-byte file name limit, with room for a numbered suffix.
const DRAFT_NAME_MAX: usize = 200;

/// The first draft name for the recovered text of `path`: the path with its
/// separators turned into dashes, under a prefix that keeps it from starting
/// with a dot and says what it is. A drawing's name leaves out the
/// `.excalidraw` its primary file adds back.
fn draft_name(kind: RecoveryKind, path: &str) -> String {
    let stem = match kind {
        RecoveryKind::Document => path,
        RecoveryKind::Scene => path.strip_suffix(".excalidraw").unwrap_or(path),
    };
    let mut name = String::from("recovered-");
    for c in stem.chars() {
        let c = if c == '/' || c == '\\' { '-' } else { c };
        if name.len() + c.len_utf8() > DRAFT_NAME_MAX {
            break;
        }
        name.push(c);
    }
    name
}

/// The primary file of the draft `name` that holds a recovered record of
/// `kind`, named as the drafts module finds a draft's primary beside its
/// attachments: a note's `draft.md`, a drawing's `<name>.excalidraw`.
fn draft_primary(kind: RecoveryKind, name: &str) -> String {
    match kind {
        RecoveryKind::Document => "draft.md".to_string(),
        RecoveryKind::Scene => format!("{name}.excalidraw"),
    }
}

/// The lifetime id of the draft `name` when its primary file `primary` holds
/// exactly `content`: a draft an earlier open made of this record before it
/// ended without removing the record. Read only when the sizes agree.
fn draft_holding(
    workspace: &Workspace,
    name: &str,
    primary: &str,
    content: &str,
) -> Option<String> {
    let id = workspace.draft_id(name).ok()?;
    let files = workspace.draft_files().ok()?;
    let rel = format!("{name}/{primary}");
    if files.stat(&rel, &id).ok()?.size != content.len() as u64 {
        return None;
    }
    let (text, _) = files.read_text_with_stat(&rel, &id).ok()?;
    (text == content).then_some(id)
}

/// Keep the text of `record`, whose file is gone, as a draft named after its
/// path, and remove the record. A name another draft holds is tried again
/// with a number, unless that draft already holds this text: an open that
/// made it and ended before it removed the record left it, and it is kept
/// instead of a second copy. Returns the notice that names the draft.
pub(crate) fn keep_as_draft(
    workspace: &Workspace,
    record: &RecoveryRecord,
) -> Result<RecoveryNotice, ChanError> {
    let path = record.path.as_str();
    let content = record.authority.content.as_str();
    let base = draft_name(record.kind, path);
    let mut tries = std::iter::once(base.clone())
        .chain((2..=DRAFT_NAME_TRIES + 1).map(|n| format!("{base}-{n}")));
    let (draft, draft_id) = loop {
        let Some(name) = tries.next() else {
            return Err(ChanError::PathAlreadyExists(base));
        };
        let primary = draft_primary(record.kind, &name);
        match workspace.create_draft(&name, &primary, content) {
            Ok(id) => break (name, id),
            Err(ChanError::PathAlreadyExists(_)) => {
                if let Some(id) = draft_holding(workspace, &name, &primary, content) {
                    break (name, id);
                }
            }
            Err(error) => return Err(error),
        }
    };
    tracing::info!(
        path,
        draft,
        "kept a recovered text whose file is gone as a draft"
    );
    remove(workspace, record.kind, path)?;
    Ok(RecoveryNotice::Draft {
        path: path.to_string(),
        draft,
        draft_id,
    })
}

/// Write `record` in one pass under [`record_budget`] of its write budget.
/// A record that does not fit is refused with `WriteTooLarge`, and the record
/// it would have replaced is removed: what the store keeps for the path is
/// then nothing, never an older state of it.
pub(crate) fn store(workspace: &Workspace, record: &RecoveryRecord) -> Result<(), ChanError> {
    record.validate_identity(record.kind, &record.path)?;
    let recovery_path = recovery_path(record.kind, &record.path)?;
    let budget = record_budget(record.authority.write_budget);
    let mut overflow = false;
    let written = workspace.editor_sessions()?.write_atomic_stream(
        &recovery_path,
        AtomicWriteKind::Bytes,
        |sink| {
            let mut writer = SinkWriter {
                sink,
                written: 0,
                budget,
                overflow: &mut overflow,
            };
            serde_json::to_writer(&mut writer, record).map_err(|error| {
                ChanError::io_with_context(error.into(), "serialize editor-session recovery")
            })
        },
    );
    if overflow {
        tracing::warn!(
            path = record.path,
            ?record.kind,
            budget,
            "editor-session recovery record exceeds its budget; removing the older record"
        );
        remove(workspace, record.kind, &record.path)?;
        return Err(ChanError::WriteTooLarge {
            kind: "editor-session recovery record",
            size: budget.saturating_add(1),
            limit: budget,
        });
    }
    written.map(|_| ())
}

/// Whether `record` serializes within [`record_budget`] of its write budget,
/// read without writing anything.
pub(crate) fn fits(record: &RecoveryRecord) -> bool {
    let budget = record_budget(record.authority.write_budget);
    let mut counter = SizeCounter { bytes: 0, budget };
    serde_json::to_writer(&mut counter, record).is_ok()
}

/// Counts serialized bytes and fails past `budget`, so sizing a record that
/// does not fit stops at the budget.
struct SizeCounter {
    bytes: u64,
    budget: u64,
}

impl Write for SizeCounter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.bytes = self.bytes.saturating_add(bytes.len() as u64);
        if self.bytes > self.budget {
            return Err(io::Error::other(
                "editor-session recovery record over budget",
            ));
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Feeds serialized bytes to the atomic writer and fails past `budget`; the
/// writer then discards its temporary, so a record that does not fit leaves
/// the target as it was.
struct SinkWriter<'a> {
    sink: &'a mut dyn AtomicWriteSink,
    written: u64,
    budget: u64,
    overflow: &'a mut bool,
}

impl Write for SinkWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.written = self.written.saturating_add(bytes.len() as u64);
        if self.written > self.budget {
            *self.overflow = true;
            return Err(io::Error::other(
                "editor-session recovery record over budget",
            ));
        }
        self.sink.write_chunk(bytes).map_err(|error| {
            let kind = if matches!(error, ChanError::NotFound(_)) {
                io::ErrorKind::NotFound
            } else {
                io::ErrorKind::Other
            };
            io::Error::new(kind, error.to_string())
        })?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (
        tempfile::TempDir,
        tempfile::TempDir,
        std::sync::Arc<Workspace>,
    ) {
        let config = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let library = chan_workspace::Library::open_at(config.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let workspace = library.open_workspace(root.path()).unwrap();
        (config, root, workspace)
    }

    fn record(
        authority: String,
        baseline: String,
        write_budget: u64,
        lifecycle: RecoveryState,
    ) -> RecoveryRecord {
        RecoveryRecord::new(
            RecoveryKind::Document,
            "a.md".into(),
            RecoveryAuthority {
                content: authority,
                version: 2,
                write_budget,
                flushed_mtime_ns: None,
            },
            RecoveryBaseline {
                content_hash: crate::disk_echo::content_hash(&baseline),
                content: baseline,
                mtime_ns: None,
                authority_version: 1,
            },
            lifecycle,
        )
    }

    fn write_raw(workspace: &Workspace, bytes: &[u8]) {
        let path = recovery_path(RecoveryKind::Document, "a.md").unwrap();
        workspace
            .editor_sessions()
            .unwrap()
            .write_atomic_stream(&path, AtomicWriteKind::Bytes, |sink| {
                sink.write_chunk(bytes)
            })
            .unwrap();
    }

    #[test]
    fn corrupt_or_incompatible_record_is_treated_as_absent() {
        let (_config, _root, workspace) = fixture();

        write_raw(&workspace, b"{not json");
        assert!(load(&workspace, RecoveryKind::Document, "a.md")
            .unwrap()
            .is_none());

        let mut incompatible = record(
            "authority".into(),
            "baseline".into(),
            1024,
            RecoveryState::Dirty,
        );
        incompatible.format = RECOVERY_FORMAT + 1;
        write_raw(&workspace, &serde_json::to_vec(&incompatible).unwrap());
        assert!(load(&workspace, RecoveryKind::Document, "a.md")
            .unwrap()
            .is_none());
    }

    fn stored_file(workspace: &Workspace) -> WorkspacePath {
        workspace
            .editor_sessions()
            .unwrap()
            .classify(&recovery_path(RecoveryKind::Document, "a.md").unwrap())
            .unwrap()
    }

    #[test]
    fn a_record_over_its_budget_is_refused_and_removes_the_older_record() {
        let (_config, _root, workspace) = fixture();
        let small = record("local".into(), "disk".into(), 1024, RecoveryState::Dirty);
        store(&workspace, &small).unwrap();
        assert!(load(&workspace, RecoveryKind::Document, "a.md")
            .unwrap()
            .is_some());

        // A baseline far past twelve times the budget: a legacy file the
        // session may only shrink.
        let large = record(
            "local".into(),
            "b".repeat(200_000),
            1024,
            RecoveryState::Dirty,
        );
        assert!(!fits(&large));
        assert!(matches!(
            store(&workspace, &large),
            Err(ChanError::WriteTooLarge { .. })
        ));
        assert!(
            matches!(stored_file(&workspace), WorkspacePath::Missing),
            "no older record and no skipped marker stays behind"
        );
    }

    #[test]
    fn a_document_past_half_the_write_limit_keeps_its_record() {
        let (_config, _root, workspace) = fixture();
        let large = record(
            "a".repeat(1_100_000),
            "b".repeat(1_100_000),
            chan_workspace::TEXT_WRITE_LIMIT,
            RecoveryState::Dirty,
        );
        assert!(fits(&large));
        store(&workspace, &large).unwrap();
        let loaded = load(&workspace, RecoveryKind::Document, "a.md")
            .unwrap()
            .expect("the record");
        assert_eq!(loaded.authority.content.len(), 1_100_000);
    }

    /// Two copies of a text at the write limit, every byte a control
    /// character JSON writes as six: the worst record the budget must hold.
    #[test]
    fn the_record_budget_holds_two_copies_at_the_worst_escaping() {
        let (_config, _root, workspace) = fixture();
        let limit = chan_workspace::TEXT_WRITE_LIMIT;
        let text = "\u{1}".repeat(limit as usize);
        let worst = record(text.clone(), text, limit, RecoveryState::Dirty);
        assert!(fits(&worst));
        store(&workspace, &worst).unwrap();
        assert!(load(&workspace, RecoveryKind::Document, "a.md")
            .unwrap()
            .is_some());
    }

    #[test]
    fn an_older_skipped_marker_reads_as_no_record() {
        let (_config, _root, workspace) = fixture();
        write_raw(
            &workspace,
            br#"{"format":1,"kind":"document","path":"a.md","skipped":true}"#,
        );
        assert!(load(&workspace, RecoveryKind::Document, "a.md")
            .unwrap()
            .is_none());
        assert!(matches!(
            read(&workspace, RecoveryKind::Document, "a.md").unwrap(),
            Stored::Skipped
        ));
        assert_eq!(
            list(&workspace, RecoveryKind::Document).unwrap(),
            vec!["a.md".to_string()]
        );
        remove(&workspace, RecoveryKind::Document, "a.md").unwrap();
        assert!(list(&workspace, RecoveryKind::Document).unwrap().is_empty());
    }

    #[test]
    fn conflicted_record_does_not_serialize_a_third_full_content_copy() {
        let conflict = RecoveryConflict {
            id: "doc-1".into(),
            baseline_version: 1,
            disk_version: 2,
            authority_version: 2,
            disk_mtime_ns: None,
        };
        let value = serde_json::to_value(record(
            "authority".into(),
            "baseline".into(),
            1024,
            RecoveryState::Conflicted { conflict },
        ))
        .unwrap();
        assert!(
            value["lifecycle"]["conflict"].get("disk_content").is_none(),
            "live disk content is reconstructed from disk and must not be persisted"
        );
    }
}
