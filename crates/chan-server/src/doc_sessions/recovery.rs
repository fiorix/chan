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
//!
//! A record this reader cannot use, by what it holds, is never removed or
//! written over: the first open, attach or scan that meets it moves it
//! aside, under `unusable/` in the same store ([`set_aside`]), where it stays
//! until the person removes it, and until then every wipe of the store
//! refuses ([`unsettled`], and the store's own guard,
//! [`refuse_over_unsaved_text`](chan_workspace::sidecar_store::refuse_over_unsaved_text)).
//! A record a read fails on for an I/O error is not judged: it stays where it
//! is for a later read ([`Stored::Unreadable`]).

use std::io::{self, Write};
use std::path::PathBuf;

use chan_workspace::sidecar_store::{RECOVERY_RECORDS, RECOVERY_SET_ASIDE};
use chan_workspace::{
    AtomicWriteKind, AtomicWriteSink, ChanError, SidecarStore, Workspace, WorkspacePath,
};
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

/// What an open-time load does with a dirty or conflicted record whose file
/// is gone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GoneFiles {
    /// Keep its text as a draft, which the open tells of, and remove the
    /// record: every open the person is shown.
    Draft,
    /// Leave the record where it is: the load of an Everything reset, which
    /// would wipe a draft it made before anyone saw it, and refuses over the
    /// record instead.
    Leave,
}

/// What the store holds for one path, as the open-time loader sorts it.
pub(crate) enum Stored {
    Missing,
    Record(RecoveryRecord),
    /// An older release's marker for a record that did not fit.
    Skipped,
    /// A record this reader cannot use, by what it holds: it does not
    /// parse, is of another format or not its path's, is over the reader's
    /// limit, or is not a regular file. It is set aside ([`set_aside`]).
    Unusable(ChanError),
    /// A record the read failed on for an I/O error (a mode that refuses
    /// the read, no descriptor left, a mount that stopped answering):
    /// nothing says it cannot be used, so it is left where it is, and no
    /// session is built that could remove or write over it.
    Unreadable(ChanError),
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
        // A document's baseline is judged with its line ends normalized, as
        // the loader settles it: chan writes none with a carriage return, and
        // one whose hash is of the raw bytes holds a carriage return the
        // loader's hash would not match.
        let baseline_hash = match kind {
            RecoveryKind::Document => {
                crate::disk_echo::content_hash(&super::normalize_lf(self.baseline.content.clone()))
            }
            RecoveryKind::Scene => crate::disk_echo::content_hash(&self.baseline.content),
        };
        if baseline_hash != self.baseline.content_hash {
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
    Ok(format!("{}/{}.json", records_dir(kind), path))
}

/// The store directory of the records of `kind`.
fn records_dir(kind: RecoveryKind) -> String {
    format!("{RECOVERY_RECORDS}/{}", kind.directory())
}

/// The store directory the records of `kind` this reader cannot use are set
/// aside in, each named as in [`records_dir`], or with `~N` after its
/// `.json` when an earlier one holds that name.
fn aside_dir(kind: RecoveryKind) -> String {
    format!("{RECOVERY_SET_ASIDE}/{}", kind.directory())
}

/// The workspace paths the records and unreadable parts of a recovery store
/// are for, as the store's guard names them relative to the store
/// ([`ChanError::UnsavedRecoveryText`]), each once: a record's path, set
/// aside or not, and a part's directory with its trailing `/`, `./` for a
/// whole tree. An entry that spells neither is named as it is.
pub(crate) fn held_paths(records: &[String], unreadable: &[String]) -> Vec<String> {
    let dirs: Vec<(String, bool)> = [RecoveryKind::Document, RecoveryKind::Scene]
        .into_iter()
        .flat_map(|kind| [(records_dir(kind), false), (aside_dir(kind), true)])
        .collect();
    let mut paths: Vec<String> = records
        .iter()
        .map(|rel| {
            dirs.iter()
                .find_map(|(dir, aside)| {
                    if *aside {
                        aside_path(dir, rel)
                    } else {
                        recorded_path(dir, rel)
                    }
                })
                .unwrap_or_else(|| rel.clone())
        })
        .chain(unreadable.iter().map(|part| {
            dirs.iter()
                .find(|(dir, _)| under(dir, part))
                .map(|(dir, aside)| covered_path(dir, part, *aside))
                .unwrap_or_else(|| {
                    if part.ends_with('/') && part.matches('/').count() == 1 {
                        "./".to_string()
                    } else {
                        part.clone()
                    }
                })
        }))
        .collect();
    paths.sort();
    paths.dedup();
    paths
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

/// The workspace path whose record the entry `rel` set aside under `dir` is,
/// when its name spells a set-aside record's.
fn aside_path(dir: &str, rel: &str) -> Option<String> {
    let name = rel.strip_prefix(dir)?.strip_prefix('/')?;
    let path = match name.rsplit_once(".json~") {
        Some((path, n)) if !n.is_empty() && n.bytes().all(|byte| byte.is_ascii_digit()) => path,
        _ => name.strip_suffix(".json")?,
    };
    chan_workspace::fs_ops::validate_rel(path)
        .is_ok()
        .then(|| path.to_string())
}

/// Whether `part` is the store directory `dir` or under it: `dir` itself,
/// with or without its trailing slash, or a path that goes on from it at a
/// `/`, so `v1/documents_extra` is not under `v1/documents`.
fn under(dir: &str, part: &str) -> bool {
    part.strip_prefix(dir)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// The workspace path the records under a part of the store under `dir`
/// are for: `./`, the whole workspace, for `dir` itself; the directory, with
/// its trailing slash, for a directory; the record's path for an entry that
/// spells one (a set-aside one's, numbered or not, when `aside`), and the
/// entry as a directory for anything else.
fn covered_path(dir: &str, part: &str, aside: bool) -> String {
    let spelled = if aside {
        aside_path(dir, part)
    } else {
        recorded_path(dir, part)
    };
    match part
        .strip_prefix(dir)
        .map(|rest| rest.trim_start_matches('/'))
    {
        None | Some("") => "./".to_string(),
        Some(rest) if rest.ends_with('/') => rest.to_string(),
        Some(rest) => spelled.unwrap_or_else(|| format!("{rest}/")),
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

/// Remove from `store` the records that hold no text a file lacks, documents
/// and drawings, as every open sweeps them: a clean or removed record, and
/// an older release's skipped marker, which that release left behind. What
/// cannot be read or used, and every dirty or conflicted record, stays.
///
/// The step a forget's guard runs under the workspace's writer lock before
/// it looks at the store
/// ([`SettleRecords`](chan_workspace::SettleRecords)), so records an older
/// release left settled do not refuse a forget of a workspace no open has
/// swept since.
pub fn settle_recovery_records(store: &SidecarStore) {
    for kind in [RecoveryKind::Document, RecoveryKind::Scene] {
        let dir = records_dir(kind);
        let listing = match store.list(&dir) {
            Ok(listing) => listing,
            Err(error) => {
                tracing::warn!(?kind, %error, "the recovery records cannot be listed to settle");
                continue;
            }
        };
        for path in listing
            .records
            .iter()
            .filter_map(|rel| recorded_path(&dir, rel))
        {
            let settled = match read_in(store, kind, &path) {
                Ok(Stored::Skipped) => true,
                Ok(Stored::Record(record)) => matches!(
                    record.lifecycle,
                    RecoveryState::Clean | RecoveryState::Removed
                ),
                _ => false,
            };
            if !settled {
                continue;
            }
            let removed = recovery_path(kind, &path).and_then(|rel| store.remove(&rel));
            if let Err(error) = removed {
                tracing::warn!(path, ?kind, %error, "a settled recovery record could not be removed");
            }
        }
    }
}

/// A record this reader cannot use, set aside in its store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UnusableRecord {
    /// The workspace path it is a record of.
    pub path: String,
    /// Where it is: the store's directory joined with its place there.
    pub record: PathBuf,
    /// Why it cannot be used.
    pub reason: String,
}

impl UnusableRecord {
    /// The notice that tells the person of it.
    pub(crate) fn notice(&self) -> RecoveryNotice {
        RecoveryNotice::Unusable {
            path: self.path.clone(),
            record: self.record.to_string_lossy().into_owned(),
            reason: self.reason.clone(),
        }
    }
}

/// A record a read failed on for an I/O error: it stays where it is, and a
/// wipe's refusal names where that is, for the person to fix what keeps it
/// from being read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UnreadableRecord {
    /// The workspace path it is a record of.
    pub path: String,
    /// Where it is: the store's directory joined with its place there.
    pub record: PathBuf,
}

/// What the record store holds that no file does, which a wipe of the store
/// would lose: the paths of that text, the records among them that this
/// reader cannot use, with where they are and why, and those it could not
/// read, with where they are; and, for a wipe of the drafts, the drafts that
/// hold text, by name.
#[derive(Debug, Default)]
pub(crate) struct Unsettled {
    pub paths: Vec<String>,
    pub unusable: Vec<UnusableRecord>,
    pub unreadable: Vec<UnreadableRecord>,
    pub drafts: Vec<String>,
}

impl Unsettled {
    pub(crate) fn is_empty(&self) -> bool {
        self.paths.is_empty()
            && self.unusable.is_empty()
            && self.unreadable.is_empty()
            && self.drafts.is_empty()
    }

    /// Add `other` to this, each path and each record named once.
    pub(crate) fn extend(&mut self, other: Unsettled) {
        self.paths.extend(other.paths);
        self.paths.sort();
        self.paths.dedup();
        self.unusable.extend(other.unusable);
        self.unusable
            .sort_by(|a, b| (&a.path, &a.record).cmp(&(&b.path, &b.record)));
        self.unusable.dedup();
        self.unreadable.extend(other.unreadable);
        self.unreadable
            .sort_by(|a, b| (&a.path, &a.record).cmp(&(&b.path, &b.record)));
        self.unreadable.dedup();
        self.drafts.extend(other.drafts);
        self.drafts.sort();
        self.drafts.dedup();
    }
}

/// What the store may hold of `kind` that no file does: the path of every
/// dirty or conflicted record, of every record that cannot be read or used
/// (which may be either), and of every part of the store that cannot be read
/// ([`covered_path`]). A record this reader cannot use, a drawing's whose
/// drawing does not parse included, is set aside here, if it is not yet, and
/// is named with its place and reason; one a read fails on for an I/O error
/// is named by its path and left where it is. An Everything reset, which
/// wipes the store, refuses while any is left.
pub(crate) fn unsettled(workspace: &Workspace, kind: RecoveryKind) -> Unsettled {
    match workspace.editor_sessions() {
        Ok(store) => unsettled_in(store, kind),
        Err(error) => {
            tracing::warn!(?kind, %error, "the recovery records cannot be opened");
            Unsettled {
                paths: vec!["./".to_string()],
                ..Unsettled::default()
            }
        }
    }
}

/// [`unsettled`] in `store`.
fn unsettled_in(store: &SidecarStore, kind: RecoveryKind) -> Unsettled {
    let dir = records_dir(kind);
    let mut found = Unsettled::default();
    match store.list(&dir) {
        Err(error) => {
            tracing::warn!(?kind, %error, "the recovery records cannot be listed");
            found.paths.push(covered_path(&dir, &dir, false));
        }
        Ok(listing) => {
            found.paths.extend(
                listing
                    .unreadable
                    .iter()
                    .map(|part| covered_path(&dir, part, false)),
            );
            for path in listing
                .records
                .iter()
                .filter_map(|rel| recorded_path(&dir, rel))
            {
                // Why the record cannot be used, if it is one this reader
                // cannot use: a drawing's is judged by its drawing too, as the
                // open and an attach judge it.
                let unusable = match read_in(store, kind, &path) {
                    Ok(Stored::Missing | Stored::Skipped) => continue,
                    Ok(Stored::Record(record))
                        if matches!(
                            record.lifecycle,
                            RecoveryState::Clean | RecoveryState::Removed
                        ) =>
                    {
                        continue
                    }
                    Ok(Stored::Record(record)) if kind == RecoveryKind::Scene => {
                        crate::scene_sessions::usable_scene_record(&path, record).err()
                    }
                    Ok(Stored::Record(_)) => None,
                    Ok(Stored::Unusable(error)) => Some(error.to_string()),
                    Ok(Stored::Unreadable(error)) | Err(error) => {
                        tracing::warn!(path, ?kind, %error, "a recovery record cannot be read");
                        found.unreadable.push(UnreadableRecord {
                            path: path.clone(),
                            record: store.root().join(format!("{dir}/{path}.json")),
                        });
                        None
                    }
                };
                if let Some(reason) = unusable {
                    if let Err(moved) = set_aside_in(store, kind, &path, &reason) {
                        found.unusable.push(UnusableRecord {
                            record: store.root().join(format!("{dir}/{path}.json")),
                            reason: format!("{reason}; it could not be set aside: {moved}"),
                            path: path.clone(),
                        });
                    }
                }
                found.paths.push(path);
            }
        }
    }
    let aside = unusable_in(store, kind);
    found.paths.extend(
        aside
            .unreadable
            .iter()
            .map(|part| covered_path(&aside_dir(kind), part, true)),
    );
    found.extend(Unsettled {
        paths: aside
            .records
            .iter()
            .map(|record| record.path.clone())
            .collect(),
        unusable: aside.records,
        ..Unsettled::default()
    });
    found
}

/// Why a drawing record that reads as a record is unusable: a drawing it
/// holds does not parse. The same words whether the record is met in its
/// place or read again where it was set aside.
pub(crate) const UNREADABLE_DRAWING: &str = "the drawing it holds cannot be read";

/// The records of `kind` set aside in a store, and the parts of where they
/// are set aside that cannot be read.
pub(crate) struct Aside {
    pub records: Vec<UnusableRecord>,
    pub unreadable: Vec<String>,
}

/// The records of `kind` set aside in `workspace`'s store, each with why it
/// cannot be used, read again from what it holds.
pub(crate) fn unusable(workspace: &Workspace, kind: RecoveryKind) -> Vec<UnusableRecord> {
    match workspace.editor_sessions() {
        Ok(store) => unusable_in(store, kind).records,
        Err(_) => Vec::new(),
    }
}

fn unusable_in(store: &SidecarStore, kind: RecoveryKind) -> Aside {
    let dir = aside_dir(kind);
    let listing = match store.list(&dir) {
        Ok(listing) => listing,
        Err(error) => {
            tracing::warn!(?kind, %error, "the set-aside recovery records cannot be listed");
            return Aside {
                records: Vec::new(),
                unreadable: vec![dir],
            };
        }
    };
    let mut records: Vec<UnusableRecord> = listing
        .records
        .iter()
        .filter_map(|rel| {
            let path = aside_path(&dir, rel)?;
            let reason = match load_inner(store, kind, &path, rel) {
                Err(error) | Ok(Stored::Unusable(error) | Stored::Unreadable(error)) => {
                    error.to_string()
                }
                Ok(Stored::Record(_)) if kind == RecoveryKind::Scene => {
                    UNREADABLE_DRAWING.to_string()
                }
                Ok(_) => "set aside as unusable".to_string(),
            };
            Some(UnusableRecord {
                record: store.root().join(rel),
                path,
                reason,
            })
        })
        .collect();
    records.sort_by(|a, b| (&a.path, &a.record).cmp(&(&b.path, &b.record)));
    Aside {
        records,
        unreadable: listing.unreadable,
    }
}

/// Move `path`'s record of `kind`, which this reader cannot use for
/// `reason`, aside in `workspace`'s store, so no session removes or writes
/// over it, and return it as set aside. A record already gone is `None`. The
/// first free name past those earlier records of the path hold is taken, so
/// a name is always found.
pub(crate) fn set_aside(
    workspace: &Workspace,
    kind: RecoveryKind,
    path: &str,
    reason: &str,
) -> Result<Option<UnusableRecord>, ChanError> {
    set_aside_in(workspace.editor_sessions()?, kind, path, reason)
}

fn set_aside_in(
    store: &SidecarStore,
    kind: RecoveryKind,
    path: &str,
    reason: &str,
) -> Result<Option<UnusableRecord>, ChanError> {
    let from = recovery_path(kind, path)?;
    let first = format!("{}/{path}.json", aside_dir(kind));
    let mut n: u64 = 1;
    loop {
        let to = if n == 1 {
            first.clone()
        } else {
            format!("{first}~{n}")
        };
        match store.move_record(&from, &to) {
            Ok(()) => {
                tracing::warn!(
                    path,
                    ?kind,
                    reason,
                    aside = %store.root().join(&to).display(),
                    "set aside a recovery record this reader cannot use"
                );
                return Ok(Some(UnusableRecord {
                    path: path.to_string(),
                    record: store.root().join(&to),
                    reason: reason.to_string(),
                }));
            }
            Err(ChanError::PathAlreadyExists(_)) => {
                n = n
                    .checked_add(1)
                    .ok_or_else(|| ChanError::PathAlreadyExists(first.clone()))?;
            }
            Err(ChanError::NotFound(_)) => return Ok(None),
            Err(error) => return Err(error),
        }
    }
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

/// The record an attach builds `path`'s session from, if it has one it can
/// use. A record it cannot use is set aside first, so the session it builds
/// from the file never removes or writes over it, and is returned as the
/// second value for the attach to tell of.
///
/// A record the read fails on for an I/O error, and a store that cannot be
/// opened, refuse the attach: a session built then could write or remove
/// the path's record once the store answers again, a record this attach
/// never read.
pub(crate) fn load(
    workspace: &Workspace,
    kind: RecoveryKind,
    path: &str,
) -> Result<(Option<RecoveryRecord>, Option<UnusableRecord>), ChanError> {
    // A path that is not a workspace path has no record: refused, as before.
    recovery_path(kind, path)?;
    let refused = |error: &ChanError| {
        tracing::warn!(path, ?kind, %error, "the recovery record cannot be read; attach refused");
        ChanError::Io(format!(
            "the recovery record of {path} cannot be read ({error}); retry once it can"
        ))
    };
    match read(workspace, kind, path) {
        Ok(Stored::Record(record)) => Ok((Some(record), None)),
        Ok(Stored::Missing | Stored::Skipped) => Ok((None, None)),
        Ok(Stored::Unusable(error)) => {
            let aside = set_aside(workspace, kind, path, &error.to_string())?;
            Ok((None, aside))
        }
        Ok(Stored::Unreadable(error)) | Err(error) => Err(refused(&error)),
    }
}

/// Read `path`'s record of `kind` as the open-time loader sorts it. An error
/// is the store's own (it cannot be opened, or the record's path does not
/// validate); a record that cannot be used is [`Stored::Unusable`], and one
/// the read failed on for an I/O error [`Stored::Unreadable`].
pub(crate) fn read(
    workspace: &Workspace,
    kind: RecoveryKind,
    path: &str,
) -> Result<Stored, ChanError> {
    read_in(workspace.editor_sessions()?, kind, path)
}

fn read_in(store: &SidecarStore, kind: RecoveryKind, path: &str) -> Result<Stored, ChanError> {
    let recovery_path = recovery_path(kind, path)?;
    Ok(load_inner(store, kind, path, &recovery_path).unwrap_or_else(Stored::Unreadable))
}

/// The record at `recovery_path` as the loader sorts it. A verdict on what
/// it holds is [`Stored::Unusable`]; an error is an I/O error of the read,
/// which says nothing of the record.
fn load_inner(
    store: &SidecarStore,
    kind: RecoveryKind,
    path: &str,
    recovery_path: &str,
) -> Result<Stored, ChanError> {
    let over_limit = || {
        Stored::Unusable(ChanError::Io(format!(
            "editor-session recovery record exceeds {RECOVERY_RECORD_LIMIT} bytes"
        )))
    };
    match store.classify(recovery_path)? {
        WorkspacePath::Missing => return Ok(Stored::Missing),
        WorkspacePath::Regular(stat) if stat.size <= RECOVERY_RECORD_LIMIT => {}
        WorkspacePath::Regular(_) => return Ok(over_limit()),
        WorkspacePath::Directory(_) | WorkspacePath::Special(_) => {
            return Ok(Stored::Unusable(ChanError::Io(
                "editor-session recovery record is not a regular file".into(),
            )));
        }
    }

    let mut reader = store.read_bytes_bounded(recovery_path)?;
    let capacity = usize::try_from(reader.stat().size)
        .unwrap_or(usize::MAX)
        .min(RECOVERY_RECORD_LIMIT as usize);
    let mut bytes = Vec::with_capacity(capacity);
    for chunk in &mut reader {
        let chunk = chunk?;
        let within = bytes
            .len()
            .checked_add(chunk.len())
            .is_some_and(|next_len| next_len as u64 <= RECOVERY_RECORD_LIMIT);
        if !within {
            return Ok(over_limit());
        }
        bytes.extend_from_slice(&chunk);
    }
    let stored: StoredRecovery = match serde_json::from_slice(&bytes) {
        Ok(stored) => stored,
        Err(error) => {
            return Ok(Stored::Unusable(ChanError::Io(format!(
                "parse editor-session recovery: {error}"
            ))))
        }
    };
    Ok(match stored {
        StoredRecovery::Record(record) => match record.validate_identity(kind, path) {
            Ok(()) => Stored::Record(record),
            Err(error) => Stored::Unusable(error),
        },
        StoredRecovery::Skipped(marker) => match marker.validate_identity(kind, path) {
            Ok(()) => Stored::Skipped,
            Err(error) => Stored::Unusable(error),
        },
    })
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

    /// A corrupt or incompatible record is no record to an attach, and is set
    /// aside rather than left where the session built from the file would
    /// remove or write over it; a second one at the path is set aside beside
    /// the first.
    #[test]
    fn corrupt_or_incompatible_record_is_set_aside() {
        let (_config, _root, workspace) = fixture();

        write_raw(&workspace, b"{not json");
        let (loaded, first) = load(&workspace, RecoveryKind::Document, "a.md").unwrap();
        let first = first.expect("set aside");
        assert!(loaded.is_none());
        assert!(first.reason.contains("parse"), "{first:?}");
        assert_eq!(std::fs::read(&first.record).unwrap(), b"{not json");
        assert!(matches!(stored_file(&workspace), WorkspacePath::Missing));

        let mut incompatible = record(
            "authority".into(),
            "baseline".into(),
            1024,
            RecoveryState::Dirty,
        );
        incompatible.format = RECOVERY_FORMAT + 1;
        write_raw(&workspace, &serde_json::to_vec(&incompatible).unwrap());
        let (loaded, second) = load(&workspace, RecoveryKind::Document, "a.md").unwrap();
        let second = second.expect("set aside");
        assert!(loaded.is_none());
        assert_ne!(first.record, second.record);
        assert!(second.reason.contains("format"), "{second:?}");
        assert_eq!(
            unusable(&workspace, RecoveryKind::Document)
                .into_iter()
                .map(|aside| (aside.path, aside.record, aside.reason))
                .collect::<Vec<_>>(),
            vec![
                ("a.md".to_string(), first.record, first.reason),
                ("a.md".to_string(), second.record, second.reason),
            ]
        );
        let unsettled = unsettled(&workspace, RecoveryKind::Document);
        assert_eq!(
            (unsettled.paths, unsettled.unusable.len()),
            (vec!["a.md".to_string()], 2)
        );
    }

    /// The scan of a wipe judges a drawing's record as the open and an
    /// attach do: a dirty record whose drawing does not parse is one this
    /// reader cannot use, set aside and named with where it is and why.
    #[test]
    fn the_scan_sets_aside_a_drawing_record_whose_drawing_does_not_parse() {
        let (_config, _root, workspace) = fixture();
        let mut bad = record(
            "{not a drawing".into(),
            "{also not a drawing".into(),
            1024,
            RecoveryState::Dirty,
        );
        bad.kind = RecoveryKind::Scene;
        bad.path = "bad.excalidraw".into();
        store(&workspace, &bad).unwrap();

        let found = unsettled(&workspace, RecoveryKind::Scene);
        let aside = workspace
            .paths()
            .editor_sessions
            .join("unusable/scenes/bad.excalidraw.json");
        assert_eq!(
            (
                found.paths,
                found
                    .unusable
                    .into_iter()
                    .map(|record| (record.path, record.record, record.reason))
                    .collect::<Vec<_>>(),
            ),
            (
                vec!["bad.excalidraw".to_string()],
                vec![(
                    "bad.excalidraw".to_string(),
                    aside.clone(),
                    UNREADABLE_DRAWING.to_string()
                )],
            )
        );
        assert!(aside.is_file());
    }

    /// A record set aside always finds a name: one more past every name its
    /// path's earlier records hold, however many there are.
    #[test]
    fn a_record_set_aside_always_finds_a_name() {
        let (_config, _root, workspace) = fixture();
        let aside = workspace.paths().editor_sessions.join("unusable/documents");
        std::fs::create_dir_all(&aside).unwrap();
        std::fs::write(aside.join("a.md.json"), b"first").unwrap();
        for n in 2..=70 {
            std::fs::write(aside.join(format!("a.md.json~{n}")), b"earlier").unwrap();
        }
        write_raw(&workspace, b"{not json");
        let moved = set_aside(&workspace, RecoveryKind::Document, "a.md", "parse");
        assert_eq!(
            moved.ok().flatten().map(|record| record.record),
            Some(aside.join("a.md.json~71"))
        );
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
            .0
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
            .0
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
            .0
            .is_some());
    }

    #[test]
    fn an_older_skipped_marker_reads_as_no_record() {
        let (_config, _root, workspace) = fixture();
        write_raw(
            &workspace,
            br#"{"format":1,"kind":"document","path":"a.md","skipped":true}"#,
        );
        assert!(matches!(
            load(&workspace, RecoveryKind::Document, "a.md").unwrap(),
            (None, None)
        ));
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

    /// A document record whose baseline holds a carriage return, its hash of
    /// those raw bytes, is one the loader cannot use (it hashes the baseline
    /// with its line ends normalized, as every baseline chan writes is): it
    /// is set aside at first sight, so no attach fails on it and a wipe's
    /// refusal names where it is.
    #[test]
    fn a_record_whose_baseline_holds_a_carriage_return_is_set_aside() {
        let (_config, _root, workspace) = fixture();
        let crlf = "line one\r\nline two\r\n".to_string();
        let mut raw = record(
            "line one\nline two\nmore\n".into(),
            crlf.clone(),
            1024,
            RecoveryState::Dirty,
        );
        raw.baseline.content_hash = crate::disk_echo::content_hash(&crlf);
        write_raw(&workspace, &serde_json::to_vec(&raw).unwrap());
        let (loaded, aside) = load(&workspace, RecoveryKind::Document, "a.md").unwrap();
        assert!(
            loaded.is_none(),
            "an attach would build its session from a record the loader refuses"
        );
        let aside = aside.expect("set aside");
        assert!(aside.reason.contains("hash"), "{aside:?}");
        assert!(aside.record.is_file());
    }

    /// The workspace paths a guard's refusal names: a record set aside
    /// under a numbered name is its path's, and a part of the store is
    /// matched to a record directory only at a `/`.
    #[test]
    fn held_paths_reads_numbered_set_aside_names_and_matches_directories_at_a_slash() {
        assert_eq!(
            held_paths(
                &["unusable/documents/a.md.json~2".to_string()],
                &[
                    "unusable/documents/b.md.json~3".to_string(),
                    "v1/documents_extra/c.md.json".to_string(),
                ],
            ),
            vec![
                "a.md".to_string(),
                "b.md".to_string(),
                "v1/documents_extra/c.md.json".to_string(),
            ]
        );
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
