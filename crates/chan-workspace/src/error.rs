// One umbrella error type for the Workspace, Library and MiniWorkspace
// facades. Payloads are strings, paths and integers: a dependency error
// converted into `ChanError` keeps only its text.

use std::path::PathBuf;

use thiserror::Error;

pub type Result<T> = std::result::Result<T, ChanError>;

#[derive(Debug, Error)]
pub enum ChanError {
    #[error("path is empty")]
    PathEmpty,
    #[error("path escapes workspace root")]
    PathEscape,
    #[error("path is not editable text: {0}")]
    NotEditableText(String),
    #[error("refusing to operate on non-regular file ({kind}): {path}")]
    SpecialFile { kind: String, path: PathBuf },
    #[error("path resolves through a symlink that escapes workspace root: {0}")]
    SymlinkEscape(PathBuf),
    #[error("invalid blob key: {0}")]
    InvalidKey(String),
    #[error("workspace not registered: {0}")]
    WorkspaceNotRegistered(PathBuf),
    #[error("workspace root does not exist: {0}")]
    WorkspaceRootMissing(PathBuf),
    /// The workspace root is not reachable right now, and we cannot say
    /// whether its contents still exist.
    ///
    /// Distinct from [`ChanError::WorkspaceRootMissing`], which is terminal:
    /// this is a TRANSPORT failure. A network filesystem whose client has
    /// stalled, been killed, or been remounted answers every syscall
    /// `ENOTCONN`/`ESTALE`/`EIO` rather than `ENOENT`, and folding that into
    /// "the root is gone" tells an editor its file was deleted when the file
    /// is fine and the mount is not. Callers hold their state and retry;
    /// they must not treat this as removal.
    #[error("workspace root is unavailable ({reason}): {path}")]
    RootUnavailable { path: PathBuf, reason: String },
    #[error("workspace is locked by another process")]
    WorkspaceLocked,
    #[error("workspace is already open in this process; drop the existing handle first")]
    WorkspaceAlreadyOpen,
    #[error("file-descriptor pressure: {active} open workspaces at capacity {capacity}; close a workspace or retry shortly")]
    WorkspaceFdPressure { active: usize, capacity: usize },
    #[error("workspace is already registered at: {0}")]
    WorkspaceAlreadyRegistered(PathBuf),
    #[error("write conflict: file changed on disk (current mtime ns: {current_mtime_ns:?})")]
    WriteConflict { current_mtime_ns: Option<i64> },
    #[error("path already exists: {0}")]
    PathAlreadyExists(String),
    #[error("directory is not empty: {0}")]
    DirectoryNotEmpty(String),
    #[error("path is protected: {0}")]
    ProtectedPath(String),
    #[error("destination is inside the source tree: {0}")]
    DestinationInsideSource(String),
    #[error("draft `{name}` is broken: {message}")]
    DraftBroken { name: String, message: String },
    #[error(
        "draft `{name}` session closed, is closing, or its name was reused; refetch its identity"
    )]
    StaleDraft { name: String },
    #[error("draft `{name}` is busy; retry the same lifecycle request")]
    BusyDraft { name: String },
    #[error("write too large: {size} bytes exceeds {limit} byte cap for {kind}")]
    WriteTooLarge {
        kind: &'static str,
        size: u64,
        limit: u64,
    },
    /// An imported metadata archive holds more of `unit` than extraction
    /// accepts; nothing from it replaces the live metadata.
    #[error("metadata archive exceeds its limit of {limit} {unit}")]
    ArchiveLimit { unit: &'static str, limit: u64 },
    #[error("listing exceeds {limit} entries (encountered at least {observed}); narrow the path or clean up the directory")]
    ListingTooLarge { observed: usize, limit: usize },
    #[error("config decode error in {path}: {message}")]
    ConfigDecode { path: PathBuf, message: String },
    #[error("invalid transfer.max_bytes {value}: expected a value from 1 through {max} bytes")]
    InvalidTransferMaxBytes { value: u64, max: u64 },
    #[error("config encode error: {0}")]
    ConfigEncode(String),
    #[error("search error: {0}")]
    Search(String),
    #[error("graph error: {0}")]
    Graph(String),
    #[error("watch error: {0}")]
    Watch(String),
    #[error("report error: {0}")]
    Report(String),
    #[error("contacts error: {0}")]
    Contacts(String),
    #[error("trash entry not found: {0}")]
    TrashEntryNotFound(String),
    #[error("trash entry corrupt ({id}): {message}")]
    TrashCorrupt { id: String, message: String },
    #[error("trash restore target already exists: {0}")]
    TrashOccupied(String),
    /// A missing path, with the original I/O message preserved for callers.
    #[error("io error: {0}")]
    NotFound(String),
    /// A byte write would put invalid UTF-8 in an editable text file.
    #[error("io error: {0}")]
    NonUtf8EditableText(String),
    #[error("io error: {0}")]
    Io(String),
    /// A streamed request body failed or ended before it completed, so the
    /// write it fed was not made: the client's request is incomplete, which
    /// is not a failure of the workspace.
    #[error("request body {0}")]
    IncompleteBody(String),
    /// A streamed request body made no progress for the transfer's
    /// no-progress bound, so the write it fed to `destination` was not made:
    /// the client stopped sending, which is not a failure of the workspace.
    /// `detail` says how far it got and under which bound.
    #[error("request body {detail}")]
    BodyStalled { destination: String, detail: String },
    #[error("operation cancelled")]
    Cancelled,
    /// A forget, or an Everything reset (`Wipe::Everything`), would wipe text
    /// that may be in no file: the workspace's editor recovery store holds
    /// records, or its drafts directory holds drafts. `store` is the store's
    /// directory; `records` are the records found and `unreadable` the parts
    /// of the store that could not be read (a directory, with a trailing
    /// `/`, or an entry), both relative to it. `drafts` are the drafts
    /// found, by name, `./` for a drafts directory that could not be read,
    /// in the drafts directory beside the store
    /// ([`held_drafts_dir`](Self::held_drafts_dir)). Nothing was removed.
    #[error("{}", unsaved_recovery_text(.store, .records, .unreadable, .drafts))]
    UnsavedRecoveryText {
        store: PathBuf,
        records: Vec<String>,
        unreadable: Vec<String>,
        drafts: Vec<String>,
    },
}

/// How many entries the sentence of a [`ChanError::UnsavedRecoveryText`]
/// names of each list before it counts the rest.
const NAMED_ENTRIES: usize = 8;

fn unsaved_recovery_text(
    store: &std::path::Path,
    records: &[String],
    unreadable: &[String],
    drafts: &[String],
) -> String {
    let named = |entries: &[String]| {
        let mut list = entries
            .iter()
            .take(NAMED_ENTRIES)
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(", ");
        if entries.len() > NAMED_ENTRIES {
            list.push_str(&format!(" and {} more", entries.len() - NAMED_ENTRIES));
        }
        list
    };
    let mut parts = Vec::new();
    if !records.is_empty() || !unreadable.is_empty() {
        let mut part = format!(
            "the editor's recovery store {} may hold unsaved text",
            store.display()
        );
        if !records.is_empty() {
            part.push_str(&format!(" in {}", named(records)));
        }
        if !unreadable.is_empty() {
            part.push_str(&format!(
                "{} cannot read {} (fix its permissions so chan can read it)",
                if records.is_empty() { " and" } else { ", and" },
                named(unreadable)
            ));
        }
        parts.push(part);
    }
    let dir = format!(" {}", crate::paths::drafts_beside(store).display());
    let (unlisted, named_drafts): (Vec<String>, Vec<String>) =
        drafts.iter().cloned().partition(|draft| draft == "./");
    if !named_drafts.is_empty() {
        parts.push(format!(
            "the drafts{dir} hold text that is in no file: {}",
            named(&named_drafts)
        ));
    }
    if !unlisted.is_empty() {
        parts.push(format!(
            "chan cannot read the drafts{dir}, which may hold text that is in no file (fix \
             their permissions so chan can read them)"
        ));
    }
    let mut sentence = parts.join("; ");
    sentence.push_str("; nothing was removed");
    sentence
}

impl ChanError {
    /// The drafts directory the drafts an
    /// [`UnsavedRecoveryText`](Self::UnsavedRecoveryText) names are in: the
    /// one beside its recovery store, in the workspace's metadata directory.
    /// `None` for another error.
    pub fn held_drafts_dir(&self) -> Option<PathBuf> {
        match self {
            Self::UnsavedRecoveryText { store, .. } => Some(crate::paths::drafts_beside(store)),
            _ => None,
        }
    }

    /// Add operation/resource context without losing a missing-path kind.
    pub fn io_with_context(error: std::io::Error, context: impl std::fmt::Display) -> Self {
        let kind = error.kind();
        let message = format!("{context}: {error}");
        Self::from(std::io::Error::new(kind, message))
    }
}

impl From<std::io::Error> for ChanError {
    fn from(e: std::io::Error) -> Self {
        if e.kind() == std::io::ErrorKind::NotFound {
            ChanError::NotFound(e.to_string())
        } else {
            ChanError::Io(e.to_string())
        }
    }
}

impl From<toml::de::Error> for ChanError {
    fn from(e: toml::de::Error) -> Self {
        ChanError::ConfigDecode {
            path: PathBuf::new(),
            message: e.to_string(),
        }
    }
}

impl From<toml::ser::Error> for ChanError {
    fn from(e: toml::ser::Error) -> Self {
        ChanError::ConfigEncode(e.to_string())
    }
}

impl From<rusqlite::Error> for ChanError {
    fn from(e: rusqlite::Error) -> Self {
        ChanError::Graph(e.to_string())
    }
}

impl From<notify::Error> for ChanError {
    fn from(e: notify::Error) -> Self {
        ChanError::Watch(e.to_string())
    }
}

impl From<crate::index::IndexError> for ChanError {
    fn from(e: crate::index::IndexError) -> Self {
        ChanError::Search(e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_kind_survives_io_context() {
        let error = std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "The system cannot find the path specified. (os error 3)",
        );
        let mapped = ChanError::io_with_context(error, "read notes/x.md");
        assert_eq!(
            mapped.to_string(),
            "io error: read notes/x.md: The system cannot find the path specified. (os error 3)"
        );
        assert!(
            matches!(mapped, ChanError::NotFound(_)),
            "kind lost: {mapped:?}"
        );
    }

    #[test]
    fn io_variants_preserve_display() {
        let message = "No such file or directory (os error 2)";
        assert_eq!(
            ChanError::NotFound(message.into()).to_string(),
            ChanError::Io(message.into()).to_string()
        );
        let message = "refusing to write non-UTF-8 bytes to editable text file: note.md";
        assert_eq!(
            ChanError::NonUtf8EditableText(message.into()).to_string(),
            ChanError::Io(message.into()).to_string()
        );
        for kind in [
            std::io::ErrorKind::PermissionDenied,
            std::io::ErrorKind::AlreadyExists,
            std::io::ErrorKind::NotADirectory,
        ] {
            let error =
                ChanError::io_with_context(std::io::Error::new(kind, "not found"), "operation");
            assert!(matches!(error, ChanError::Io(_)));
            assert_eq!(error.to_string(), "io error: operation: not found");
        }
    }
}
