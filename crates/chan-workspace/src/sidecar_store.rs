//! A capability-rooted store for chan's own records about one workspace.
//!
//! A workspace's sidecar directory in the chan home holds the state chan
//! manages for it. A layer above that keeps records there, as chan-server
//! does for the editor's recovery, writes and reads them through a
//! `SidecarStore`: the crate-private `RootedFs` core a `Workspace` delegates
//! to, opened at one directory of the sidecar. A record gets the same
//! chunk-fed atomic writer and bounded reader as a file of the workspace,
//! and its path cannot leave the store's directory, without the record
//! passing through the facade that serves the user's own tree.
//!
//! The store also lists its records and removes them, so a layer that keeps
//! one record per unsaved state can drop a record once the state is saved
//! and find, at the next open, every record a previous process left. A
//! listing says which parts of the store it could not read, so that layer
//! can tell a store it saw whole from one that may hold records it did not
//! see.

use std::path::{Path, PathBuf};

use crate::error::{ChanError, Result};
use crate::fs_ops::{AtomicWriteKind, AtomicWriteSink};
use crate::rooted_fs::{ListPolicy, RootedFs};
use crate::workspace::{BoundedFileReader, FileStat, WorkspacePath};

/// The directory of a workspace's editor recovery store
/// ([`WorkspacePaths::editor_sessions`](crate::paths::WorkspacePaths::editor_sessions))
/// that holds the records in use, one per document or drawing with unsaved
/// text.
pub const RECOVERY_RECORDS: &str = "v1";

/// The directory of a workspace's editor recovery store that holds the
/// records the editor could not use, set aside until the person removes
/// them.
pub const RECOVERY_SET_ASIDE: &str = "unusable";

/// Refuse a wipe of the editor recovery store at `dir` while it holds any
/// record, in use or set aside, or any part of it cannot be read, and, with
/// `drafts`, while that drafts directory holds a draft that holds text or
/// cannot be read ([`drafts_holding_text`]):
/// [`ChanError::UnsavedRecoveryText`], naming what was found, the records
/// relative to `dir` and the drafts by name. A record and a draft hold text
/// that may be in no file. A record is judged by where it is, never by what
/// it holds, so whatever the editor can or cannot read of one keeps it; a
/// draft by whether any file in it has a byte. A store or a drafts directory
/// that does not exist holds nothing.
pub fn refuse_over_unsaved_text(dir: &Path, drafts: Option<&Path>) -> Result<()> {
    let mut records = Vec::new();
    let mut unreadable = Vec::new();
    match SidecarStore::open_existing(dir.to_path_buf()) {
        Ok(None) => {}
        Ok(Some(store)) => {
            for held in [RECOVERY_RECORDS, RECOVERY_SET_ASIDE] {
                match store.list(held) {
                    Ok(listing) => {
                        records.extend(listing.records);
                        unreadable.extend(listing.unreadable);
                    }
                    Err(error) => {
                        tracing::warn!(dir = %dir.display(), held, %error, "a recovery store directory cannot be listed");
                        unreadable.push(format!("{held}/"));
                    }
                }
            }
        }
        Err(error) => {
            tracing::warn!(dir = %dir.display(), %error, "a recovery store cannot be opened");
            unreadable.push("./".to_string());
        }
    }
    let held_drafts = drafts.map(drafts_holding_text).unwrap_or_default();
    if records.is_empty() && unreadable.is_empty() && held_drafts.is_empty() {
        return Ok(());
    }
    records.sort();
    unreadable.sort();
    Err(ChanError::UnsavedRecoveryText {
        store: dir.to_path_buf(),
        records,
        unreadable,
        drafts: held_drafts,
    })
}

/// The drafts in the drafts directory `dir` that hold text, by name, sorted:
/// every directory in it holding, at any depth, a file with a byte in it
/// other than the draft's own lifetime marker, and every draft or entry
/// whose type or listing cannot be read, which may hold text. A directory
/// with no file, or with only the marker and empty files, holds nothing the
/// person typed or added, and a wipe of it loses nothing. The drafts
/// directory itself, when it cannot be listed or its listing skipped an
/// entry, is named `./`. A file beside the drafts is no draft, and neither
/// is a symlink, which no draft is; a symlink inside a draft holds no bytes
/// of its own, and is not followed.
pub fn drafts_holding_text(dir: &Path) -> Vec<String> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => {
            tracing::warn!(dir = %dir.display(), %error, "a drafts directory cannot be listed");
            return vec!["./".to_string()];
        }
    };
    let mut drafts = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                tracing::warn!(dir = %dir.display(), %error, "a drafts directory entry cannot be read");
                drafts.push("./".to_string());
                continue;
            }
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => {
                if holds_text(&entry.path(), true) {
                    drafts.push(name);
                }
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(draft = name, %error, "a drafts directory entry cannot be looked at");
                drafts.push(name);
            }
        }
    }
    drafts.sort();
    drafts.dedup();
    drafts
}

/// Whether the draft directory `dir`, or a directory inside one, holds a
/// file with a byte in it, the lifetime marker at a draft's top (`top`)
/// aside, or anything that cannot be read, which may.
fn holds_text(dir: &Path, top: bool) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        tracing::warn!(dir = %dir.display(), "a draft cannot be listed");
        return true;
    };
    for entry in entries {
        let Ok(entry) = entry else {
            return true;
        };
        if top && entry.file_name() == crate::drafts::WORKSPACE_ID_FILE {
            continue;
        }
        let Ok(kind) = entry.file_type() else {
            return true;
        };
        let held = if kind.is_dir() {
            holds_text(&entry.path(), false)
        } else if kind.is_file() {
            entry.metadata().map_or(true, |meta| meta.len() > 0)
        } else {
            false
        };
        if held {
            return true;
        }
    }
    false
}

/// Records under one directory of a workspace's sidecar. Paths are relative
/// to that directory.
pub struct SidecarStore {
    fs: RootedFs,
}

/// What a listing of a directory of the store found.
#[derive(Debug, Default)]
pub struct SidecarListing {
    /// Every record found, as a store-relative path, in no set order.
    pub records: Vec<String>,
    /// What the listing could not read, as store-relative paths, in no set
    /// order: every directory, the listed one included, that could not be
    /// listed or had an entry that could not be read, named with a trailing
    /// `/`, and every entry that could not be looked at, named as it is.
    /// Records under them, or that they are, may be missing from `records`.
    pub unreadable: Vec<String>,
}

impl SidecarStore {
    /// Open the store at `dir`, creating the directory when it is absent.
    pub(crate) fn open(dir: PathBuf, transfer_max_bytes: u64) -> Result<Self> {
        std::fs::create_dir_all(&dir).map_err(|error| {
            ChanError::io_with_context(error, format!("creating {}", dir.display()))
        })?;
        Ok(Self {
            fs: RootedFs::open(dir, transfer_max_bytes)?,
        })
    }

    /// Open the store at `dir` to read what it holds, creating nothing:
    /// `None` when there is no directory there, so a store that was never
    /// written holds nothing. Its writer takes no bytes past the reader's
    /// own bounds.
    pub fn open_existing(dir: PathBuf) -> Result<Option<Self>> {
        match std::fs::symlink_metadata(&dir) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(ChanError::io_with_context(
                    error,
                    format!("looking at {}", dir.display()),
                ))
            }
        }
        Ok(Some(Self {
            fs: RootedFs::open(dir, 0)?,
        }))
    }

    /// The directory the store is opened at, as it was given.
    pub fn root(&self) -> &std::path::Path {
        self.fs.root()
    }

    /// Classify a store-relative path through the capability sandbox.
    ///
    /// A missing leaf is a normal value. Lexical traversal and mid-path
    /// symlink escapes remain typed errors.
    pub fn classify(&self, rel: &str) -> Result<WorkspacePath> {
        self.fs.classify_workspace_path(rel)
    }

    /// Atomically replace one record from caller-fed chunks, creating its
    /// parent directories.
    ///
    /// The target is untouched unless `feed` returns success and every chunk
    /// satisfies the selected budget and UTF-8 policy.
    pub fn write_atomic_stream<F>(
        &self,
        rel: &str,
        kind: AtomicWriteKind,
        feed: F,
    ) -> Result<FileStat>
    where
        F: FnOnce(&mut dyn AtomicWriteSink) -> Result<()>,
    {
        self.fs.write_atomic_stream(rel, kind, feed)
    }

    /// Open one regular file for synchronous reads of at most
    /// [`BINARY_STREAM_CHUNK_SIZE`](crate::BINARY_STREAM_CHUNK_SIZE) bytes on
    /// the caller's thread.
    pub fn read_bytes_bounded(&self, rel: &str) -> Result<BoundedFileReader> {
        self.fs.read_bytes_bounded(rel)
    }

    /// Every record under the store-relative directory `dir`, at any depth.
    /// A missing `dir` lists nothing, and one that cannot be listed is the
    /// error.
    ///
    /// Only regular files are records: a symlink, a FIFO or another special
    /// file in the store is skipped, never followed, and so is a name that
    /// is not UTF-8 (no record is named so) or an atomic writer's temporary.
    /// Each directory is held to the facade's one-level listing cap. A
    /// directory under `dir` that cannot be listed, a directory (`dir`
    /// included) whose listing skipped an entry it could not read, and an
    /// entry that cannot be looked at, is logged and named in
    /// [`SidecarListing::unreadable`]: it costs the records under it, never
    /// the rest, and the caller knows the listing may be short.
    pub fn list(&self, dir: &str) -> Result<SidecarListing> {
        let mut listing = SidecarListing::default();
        match self.fs.classify_workspace_path(dir)? {
            WorkspacePath::Directory(_) => self.list_into(dir, &mut listing)?,
            WorkspacePath::Missing => {}
            WorkspacePath::Regular(_) | WorkspacePath::Special(_) => {
                return Err(ChanError::Io(format!(
                    "sidecar record directory {dir} is not a directory"
                )));
            }
        }
        Ok(listing)
    }

    /// The records under `dir`, which must list; what is under it and
    /// cannot be read is named as unreadable.
    fn list_into(&self, dir: &str, listing: &mut SidecarListing) -> Result<()> {
        let listed = self.fs.list_counted(
            dir,
            ListPolicy {
                hide_internal_top_level: false,
                skip_non_utf8: true,
            },
        )?;
        if listed.unread > 0 {
            tracing::warn!(
                dir,
                unread = listed.unread,
                "a sidecar record directory has entries that could not be read"
            );
            listing.unreadable.push(format!("{dir}/"));
        }
        for entry in listed.entries {
            let rel = format!("{dir}/{}", entry.name);
            match self.fs.classify_workspace_path(&rel) {
                Ok(WorkspacePath::Regular(_)) => listing.records.push(rel),
                Ok(WorkspacePath::Directory(_)) => {
                    if let Err(error) = self.list_into(&rel, listing) {
                        tracing::warn!(dir = rel, %error, "skipping a sidecar record directory");
                        listing.unreadable.push(format!("{rel}/"));
                    }
                }
                // Gone since the listing, or not a record.
                Ok(WorkspacePath::Missing | WorkspacePath::Special(_)) => {}
                Err(error) => {
                    tracing::warn!(entry = rel, %error, "skipping a sidecar record entry");
                    listing.unreadable.push(rel);
                }
            }
        }
        Ok(())
    }

    /// Remove one record and make the removal durable in its directory. A
    /// record that is already gone is removed. Anything but a regular file
    /// at `rel` is refused and left in place.
    pub fn remove(&self, rel: &str) -> Result<()> {
        match self.fs.classify_workspace_path(rel)? {
            WorkspacePath::Missing => return Ok(()),
            WorkspacePath::Regular(_) => {}
            WorkspacePath::Directory(_) | WorkspacePath::Special(_) => {
                return Err(ChanError::Io(format!(
                    "sidecar record {rel} is not a regular file"
                )));
            }
        }
        let (dir, rel_path) = self.fs.resolve_io(rel)?;
        match dir.remove_file(&rel_path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                return Err(ChanError::io_with_context(
                    error,
                    format!("removing sidecar record {rel}"),
                ))
            }
        }
        let parent = rel_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty());
        match parent {
            Some(parent) => {
                let parent = dir.open_dir(parent).map_err(|error| {
                    ChanError::io_with_context(error, format!("opening the directory of {rel}"))
                })?;
                crate::fs_ops::sync_dir_handle(&parent)
            }
            None => crate::fs_ops::sync_dir_handle(&dir),
        }
    }

    /// Move one record to `to`, a name nothing in the store holds, creating
    /// its parent directories, and make the move durable in both
    /// directories. Anything but a regular file at `from` is refused and
    /// left; an entry at `to` is never replaced: the move is then
    /// `PathAlreadyExists` and the record stays where it was.
    pub fn move_record(&self, from: &str, to: &str) -> Result<()> {
        match self.fs.classify_workspace_path(from)? {
            WorkspacePath::Regular(_) => {}
            WorkspacePath::Missing => {
                return Err(ChanError::NotFound(format!("sidecar record {from}")));
            }
            WorkspacePath::Directory(_) | WorkspacePath::Special(_) => {
                return Err(ChanError::Io(format!(
                    "sidecar record {from} is not a regular file"
                )));
            }
        }
        self.fs.rename(from, to)?;
        for rel in [to, from] {
            let (dir, rel_path) = self.fs.resolve_io(rel)?;
            match rel_path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
            {
                Some(parent) => {
                    let parent = dir.open_dir(parent).map_err(|error| {
                        ChanError::io_with_context(error, format!("opening the directory of {rel}"))
                    })?;
                    crate::fs_ops::sync_dir_handle(&parent)?;
                }
                None => crate::fs_ops::sync_dir_handle(&dir)?,
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, SidecarStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = SidecarStore::open(dir.path().join("records"), 1 << 20).unwrap();
        (dir, store)
    }

    fn write(store: &SidecarStore, rel: &str, bytes: &[u8]) {
        store
            .write_atomic_stream(rel, AtomicWriteKind::Bytes, |sink| sink.write_chunk(bytes))
            .unwrap();
    }

    fn sorted(mut records: Vec<String>) -> Vec<String> {
        records.sort();
        records
    }

    // The store's directory is read only to plant a symlink, which needs a
    // unix host.
    #[cfg_attr(not(unix), allow(unused_variables))]
    #[test]
    fn list_finds_records_at_any_depth_and_only_regular_files() {
        let (dir, store) = store();
        write(&store, "v1/documents/a.md.json", b"{}");
        write(&store, "v1/documents/notes/deep/b.md.json", b"{}");
        write(&store, "v1/scenes/c.excalidraw.json", b"{}");
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            dir.path().join("records/v1/documents/a.md.json"),
            dir.path().join("records/v1/documents/link.md.json"),
        )
        .unwrap();

        let listing = store.list("v1/documents").unwrap();
        assert_eq!(
            sorted(listing.records),
            vec![
                "v1/documents/a.md.json".to_string(),
                "v1/documents/notes/deep/b.md.json".to_string(),
            ]
        );
        assert!(listing.unreadable.is_empty());
        assert!(store.list("v1/missing").unwrap().records.is_empty());
        assert!(store.list("v1/documents/a.md.json").is_err());
    }

    /// A directory of the store that cannot be listed, or whose entries
    /// cannot be looked at, costs its own records alone: every other record
    /// is still listed, and the listing names what it could not read.
    #[cfg(unix)]
    #[test]
    fn list_skips_what_it_cannot_read_and_lists_the_rest() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, store) = store();
        write(&store, "v1/documents/a.md.json", b"{}");
        write(&store, "v1/documents/locked/b.md.json", b"{}");
        write(&store, "v1/documents/unsearchable/c.md.json", b"{}");
        write(&store, "v1/documents/z/d.md.json", b"{}");
        let records = dir.path().join("records/v1/documents");
        let mode = |name: &str, mode| {
            std::fs::set_permissions(records.join(name), std::fs::Permissions::from_mode(mode))
                .unwrap()
        };
        // Not listable, and listable but its entries cannot be looked at.
        mode("locked", 0o000);
        mode("unsearchable", 0o400);
        let privileged = std::fs::read_dir(records.join("locked")).is_ok();
        let listed = store.list("v1/documents");
        mode("locked", 0o700);
        mode("unsearchable", 0o700);
        if privileged {
            eprintln!("SKIPPED: this process reads a 0o000 directory");
            return;
        }
        let listed = listed.expect("a listing despite the unreadable directories");
        assert_eq!(
            sorted(listed.records),
            vec![
                "v1/documents/a.md.json".to_string(),
                "v1/documents/z/d.md.json".to_string(),
            ]
        );
        // The directory that cannot be searched is named whole, or by the
        // entry in it that cannot be looked at, as the platform's listing
        // fails.
        let unreadable = sorted(listed.unreadable);
        assert!(
            matches!(
                unreadable.as_slice(),
                [locked, unsearchable] if locked == "v1/documents/locked/"
                    && unsearchable.starts_with("v1/documents/unsearchable")
            ),
            "{unreadable:?}"
        );
    }

    /// An entry a listing of a directory of the store skipped because it
    /// could not be read (an entry error, or a type that could not be read,
    /// here injected) may be a record: the listing names that directory as
    /// unreadable and lists the rest. A listing that reads every entry names
    /// nothing.
    #[test]
    fn list_names_a_directory_whose_entries_it_could_not_read() {
        use crate::rooted_fs::list_entry_faults::{fail, Fault};
        let (dir, store) = store();
        write(&store, "v1/documents/a.md.json", b"{}");
        write(&store, "v1/documents/sub/b.md.json", b"{}");
        let whole = store.list("v1/documents").unwrap();
        assert_eq!(
            (sorted(whole.records), whole.unreadable),
            (
                vec![
                    "v1/documents/a.md.json".to_string(),
                    "v1/documents/sub/b.md.json".to_string(),
                ],
                Vec::<String>::new()
            )
        );
        for fault in [Fault::Entry, Fault::Type] {
            let _fault = fail(&dir.path().join("records/v1/documents/sub"), fault);
            let partial = store.list("v1/documents").unwrap();
            assert_eq!(
                (sorted(partial.records), partial.unreadable),
                (
                    vec!["v1/documents/a.md.json".to_string()],
                    vec!["v1/documents/sub/".to_string()]
                ),
                "{fault:?}"
            );
        }
    }

    /// A record moves to a free name, its new directory made; a name that
    /// is taken is refused and both records stay as they were, and so is a
    /// move of what is not a record.
    #[test]
    fn move_record_takes_only_a_free_name() {
        let (dir, store) = store();
        write(&store, "v1/documents/a.md.json", b"first");
        store
            .move_record("v1/documents/a.md.json", "aside/documents/a.md.json")
            .unwrap();
        let records = dir.path().join("records");
        assert!(!records.join("v1/documents/a.md.json").exists());
        assert_eq!(
            std::fs::read(records.join("aside/documents/a.md.json")).unwrap(),
            b"first"
        );
        write(&store, "v1/documents/a.md.json", b"second");
        assert!(matches!(
            store.move_record("v1/documents/a.md.json", "aside/documents/a.md.json"),
            Err(ChanError::PathAlreadyExists(_))
        ));
        assert_eq!(
            std::fs::read(records.join("v1/documents/a.md.json")).unwrap(),
            b"second"
        );
        assert_eq!(
            std::fs::read(records.join("aside/documents/a.md.json")).unwrap(),
            b"first"
        );
        assert!(store.move_record("v1/documents", "aside/v1").is_err());
        assert!(records.join("v1/documents").is_dir());
    }

    /// Opening a store to read it creates nothing where there is none.
    #[test]
    fn open_existing_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        assert!(SidecarStore::open_existing(dir.path().join("records"))
            .unwrap()
            .is_none());
        assert!(!dir.path().join("records").exists());
        let (dir, store) = store();
        write(&store, "v1/documents/a.md.json", b"{}");
        let opened = SidecarStore::open_existing(dir.path().join("records"))
            .unwrap()
            .expect("the store");
        assert_eq!(
            opened.list("v1").unwrap().records,
            vec!["v1/documents/a.md.json".to_string()]
        );
    }

    #[test]
    fn remove_deletes_a_record_and_a_missing_one_is_removed_already() {
        let (_dir, store) = store();
        write(&store, "v1/documents/notes/a.md.json", b"{}");
        store.remove("v1/documents/notes/a.md.json").unwrap();
        assert!(matches!(
            store.classify("v1/documents/notes/a.md.json").unwrap(),
            WorkspacePath::Missing
        ));
        store.remove("v1/documents/notes/a.md.json").unwrap();
        assert!(store.list("v1/documents").unwrap().records.is_empty());
    }

    #[test]
    fn remove_refuses_what_is_not_a_record_and_cannot_leave_the_store() {
        let (dir, store) = store();
        write(&store, "v1/documents/notes/a.md.json", b"{}");
        assert!(store.remove("v1/documents/notes").is_err());
        assert!(store.remove("../outside.json").is_err());
        std::fs::write(dir.path().join("outside.json"), b"keep").unwrap();
        assert!(store.remove("../outside.json").is_err());
        assert_eq!(
            std::fs::read(dir.path().join("outside.json")).unwrap(),
            b"keep"
        );
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(
                dir.path().join("outside.json"),
                dir.path().join("records/v1/link.json"),
            )
            .unwrap();
            assert!(store.remove("v1/link.json").is_err());
            assert_eq!(
                std::fs::read(dir.path().join("outside.json")).unwrap(),
                b"keep"
            );
        }
    }
}
