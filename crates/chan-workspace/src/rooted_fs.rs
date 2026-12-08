// Capability-rooted filesystem core: the open cap-std directory handle
// plus the root path, canonical form, and identity checks that every
// sandboxed user-path operation routes through.

use std::sync::{Arc, RwLock};

use crate::error::{ChanError, Result};
use crate::fs_ops::{self, map_cap_err, AtomicWriteKind, AtomicWriteSink};
use crate::workspace::{
    semantic_write_budget, BoundedFileReader, CopyOutcome, DirEntry, FileStat, TextReadEvent,
    WorkspacePath, WritableFile,
};

/// Whether an `io::Error` is the filesystem saying "gone" or "unreachable".
///
/// A network mount that has stalled, had its client killed, or been remounted
/// underneath us does not answer `ENOENT` -- it answers one of these. The
/// distinction is load-bearing: `ENOENT` is terminal and may tear a session
/// down, while these are transport failures that say nothing about whether
/// the content still exists, and must never be read as removal.
#[cfg(unix)]
fn is_transport_error(error: &std::io::Error) -> bool {
    // `ErrorKind` has no stable variant for most of these, so match the raw
    // errno. Anything not listed keeps its existing classification.
    let errno = error.raw_os_error();
    let is_transport = matches!(
        errno,
        Some(
            libc::ENOTCONN     // FUSE daemon gone: "Transport endpoint is not connected"
                | libc::ESTALE // handle invalidated by a remount / server restart
                | libc::EIO    // generic lower-layer failure
                | libc::ENODEV
                | libc::EHOSTDOWN
                | libc::EHOSTUNREACH
                | libc::ENETDOWN
                | libc::ENETUNREACH
                | libc::ETIMEDOUT
        )
    );
    // The shared set is POSIX or BSD-portable. `EREMOTEIO` is a Linux errno,
    // so only Linux adds it to the classification.
    #[cfg(target_os = "linux")]
    let is_transport = is_transport || errno == Some(libc::EREMOTEIO);
    is_transport
}

#[cfg(not(unix))]
fn is_transport_error(_error: &std::io::Error) -> bool {
    // These classifications are POSIX transport errnos. Windows reports
    // different Win32 codes, and classifying those requires separate evidence.
    // Leaving them unclassified preserves the platform's existing behavior.
    false
}

/// Map a root-level `io::Error` to the typed condition it represents:
/// absent (terminal) or unreachable (transient).
fn root_error(path: &std::path::Path, error: &std::io::Error) -> ChanError {
    if error.kind() == std::io::ErrorKind::NotFound {
        ChanError::WorkspaceRootMissing(path.to_path_buf())
    } else if is_transport_error(error) {
        ChanError::RootUnavailable {
            path: path.to_path_buf(),
            reason: error.to_string(),
        }
    } else {
        ChanError::Io(error.to_string())
    }
}

/// The part of a rooted filesystem that a remount replaces.
///
/// The capability `Dir` is bound to the mount's kernel connection, not to its
/// path: when a FUSE client dies, every operation on the retained fd answers
/// `ENOTCONN` forever, and mounting a fresh client at the same path does not
/// revive it. So the handle, the canonical path it resolved to, and the unix
/// identity it was opened against move together and are replaceable as a unit
/// by [`RootedFs::revalidate`].
struct RootHandle {
    canon: std::path::PathBuf,
    #[cfg(unix)]
    identity: (u64, u64),
    dir: Arc<cap_std::fs::Dir>,
}

/// Per-owner listing policy: the workspace hides its top-level control
/// dirs and tolerates lossy names; a standalone owner shows everything
/// ordinary and skips names its strict-UTF-8 wire cannot carry. Neither
/// policy lists the atomic writer's reserved temporaries.
#[derive(Clone, Copy)]
pub(crate) struct ListPolicy {
    pub(crate) hide_internal_top_level: bool,
    pub(crate) skip_non_utf8: bool,
}

/// A one-level listing and the count of entries it skipped because they
/// could not be read ([`RootedFs::list_counted`]).
pub(crate) struct Listed {
    pub(crate) entries: Vec<DirEntry>,
    pub(crate) unread: usize,
}

/// Crate-private capability-rooted filesystem core shared by `Workspace`
/// and future root-scoped owners: the display root, its canonical form and
/// unix identity, the cap-std directory handle every user-path operation
/// routes through, and the transfer ceiling that bounds opaque-byte writes.
pub(crate) struct RootedFs {
    /// Workspace root as registered; the display form used by errors and
    /// the live path re-checked by `ensure_root_available`.
    root_path: std::path::PathBuf,
    /// The replaceable half: the capability handle plus the canonical path and
    /// unix identity it was opened against.
    ///
    /// All filesystem ops on user-controllable paths route through the `Dir`
    /// so a mid-path symlink swap between path-resolution and the actual op
    /// cannot escape the sandbox: cap-std opens each path component with
    /// `O_NOFOLLOW` and refuses paths that walk outside the dir handle. The
    /// previous resolve_safe_strict + std::fs::op pair had a small TOCTOU
    /// window between the lexical sandbox check and the kernel-side path walk;
    /// cap-std closes it.
    ///
    /// Behind an `RwLock` because a remount must be able to swap the handle
    /// under concurrent readers ([`RootedFs::revalidate`]); the lock is taken
    /// for the length of an `Arc` clone, never across an IO call.
    root: RwLock<RootHandle>,
    /// Effective transfer ceiling inherited immutably from the owning Library.
    /// Kept separate from the current fixed transfer enforcement sites.
    transfer_max_bytes: u64,
}

impl RootedFs {
    /// Open the capability root at `root_path`: lstat shape check, ambient
    /// `Dir` open, canonical form, and unix identity capture.
    pub(crate) fn open(root_path: std::path::PathBuf, transfer_max_bytes: u64) -> Result<RootedFs> {
        // Defensive check: the registered path must still resolve to
        // a directory. A user (or another tool) could have replaced
        // the workspace directory with a symlink, file, or socket since
        // the registry entry was written, in which case our path
        // sandbox and per-op gates would still apply but the workspace
        // shape itself is no longer what the user signed up for.
        // `exists()` follows symlinks, so we use lstat here to catch
        // a "directory turned into a symlink" replacement.
        let root = Self::open_root_handle(&root_path)?;
        Ok(RootedFs {
            root_path,
            root: RwLock::new(root),
            transfer_max_bytes,
        })
    }

    /// Open one [`RootHandle`] for `root_path`: shape check, ambient `Dir`
    /// open, canonical form, and unix identity capture. Shared by the initial
    /// open and by [`revalidate`](Self::revalidate)'s re-open, so a refreshed
    /// handle is built through exactly the same gates as the original.
    fn open_root_handle(root_path: &std::path::Path) -> Result<RootHandle> {
        let meta = match std::fs::symlink_metadata(root_path) {
            Ok(m) => m,
            Err(e) => return Err(root_error(root_path, &e)),
        };
        let ft = meta.file_type();
        if !ft.is_dir() || ft.is_symlink() {
            return Err(ChanError::SpecialFile {
                kind: fs_ops::describe_file_kind(&ft).to_string(),
                path: root_path.to_path_buf(),
            });
        }
        let canon = match root_path.canonicalize() {
            Ok(path) => path,
            Err(error) => return Err(root_error(root_path, &error)),
        };
        let dir = cap_std::fs::Dir::open_ambient_dir(root_path, cap_std::ambient_authority())
            .map_err(|error| root_error(root_path, &error))?;
        #[cfg(unix)]
        let identity = {
            use cap_std::fs::MetadataExt as _;
            let opened = dir.dir_metadata().map_err(|e| root_error(root_path, &e))?;
            let identity = (opened.dev(), opened.ino());
            use std::os::unix::fs::MetadataExt as _;
            if identity != (meta.dev(), meta.ino()) {
                return Err(ChanError::WorkspaceRootMissing(root_path.to_path_buf()));
            }
            identity
        };
        Ok(RootHandle {
            canon,
            #[cfg(unix)]
            identity,
            dir: Arc::new(dir),
        })
    }

    /// Canonical form of the root as the live handle resolved it.
    fn canon(&self) -> std::path::PathBuf {
        self.root
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .canon
            .clone()
    }

    /// Validate `rel` into a pure-`Component::Normal` path for the `Dir`.
    pub(crate) fn rel(&self, rel: &str) -> Result<std::path::PathBuf> {
        fs_ops::validate_rel(rel)
    }

    /// Resolve a workspace-relative rel to the (cap-std dir, validated
    /// PathBuf inside that dir) pair the IO helpers operate against.
    /// User-root paths resolve through the workspace-root `dir` handle.
    /// Sidecar drafts use their own capability root.
    pub(crate) fn resolve_io(
        &self,
        rel: &str,
    ) -> Result<(Arc<cap_std::fs::Dir>, std::path::PathBuf)> {
        let validated = fs_ops::validate_rel(rel)?;
        Ok((self.dir(), validated))
    }

    /// Re-open the capability handle when the mount underneath the root has
    /// been replaced, and report whether it was.
    ///
    /// A FUSE handle is bound to the mount's kernel connection: once that
    /// client dies every operation on the retained fd answers `ENOTCONN`
    /// forever, and mounting a fresh client at the same path does NOT revive
    /// it. Re-opening the workspace is not an option either -- this process
    /// still holds the per-workspace flock, so a second open is refused
    /// `WorkspaceAlreadyOpen`. So the handle is refreshed in place instead.
    ///
    /// A remount is adopted only when the root still canonicalizes to the same
    /// path AND its inode is unchanged while its device number moved: that is
    /// the signature of the same directory reached through a new mount. A
    /// changed inode means a DIFFERENT directory now occupies the path (the
    /// `rm -rf root && mkdir root` shape), which stays terminal
    /// [`ChanError::WorkspaceRootMissing`] -- chan must never silently adopt a
    /// recreated root.
    ///
    /// Returns `Ok(true)` when the handle was replaced, `Ok(false)` when the
    /// existing one is still good, and the typed root condition otherwise.
    pub(crate) fn revalidate(&self) -> Result<bool> {
        #[cfg(any(test, feature = "test-hooks"))]
        crate::paths::root_stall::stall_point(&self.root_path);
        #[cfg(unix)]
        {
            let (current_canon, current_identity) = {
                let root = self.root.read().unwrap_or_else(|e| e.into_inner());
                (root.canon.clone(), root.identity)
            };
            let meta = match std::fs::symlink_metadata(&self.root_path) {
                Ok(meta) => meta,
                Err(error) => return Err(root_error(&self.root_path, &error)),
            };
            use std::os::unix::fs::MetadataExt as _;
            let live_identity = (meta.dev(), meta.ino());
            if live_identity == current_identity {
                // Same mount, same directory. The handle may still be dead if
                // the connection was aborted without the mount going away, so
                // prove it with a cheap op before declaring the root healthy.
                return match self.dir().dir_metadata() {
                    Ok(_) => Ok(false),
                    Err(error) if is_transport_error(&error) => Err(ChanError::RootUnavailable {
                        path: self.root_path.clone(),
                        reason: error.to_string(),
                    }),
                    Err(error) => Err(root_error(&self.root_path, &error)),
                };
            }
            let live_canon = match self.root_path.canonicalize() {
                Ok(path) => path,
                Err(error) => return Err(root_error(&self.root_path, &error)),
            };
            let remounted = live_canon == current_canon && live_identity.1 == current_identity.1;
            if !remounted {
                return Err(ChanError::WorkspaceRootMissing(self.root_path.clone()));
            }
            let refreshed = Self::open_root_handle(&self.root_path)?;
            tracing::warn!(
                root = %self.root_path.display(),
                from_dev = current_identity.0,
                to_dev = refreshed.identity.0,
                "workspace root was remounted; refreshing the capability handle in place",
            );
            *self.root.write().unwrap_or_else(|e| e.into_inner()) = refreshed;
            Ok(true)
        }
        #[cfg(not(unix))]
        {
            match self.dir().dir_metadata() {
                Ok(_) => Ok(false),
                Err(error) => Err(root_error(&self.root_path, &error)),
            }
        }
    }

    /// Map a public chan path to the real host path under the root.
    pub(crate) fn resolve_physical_path(&self, rel: &str) -> Result<std::path::PathBuf> {
        let trimmed = rel.trim_matches('/');
        if trimmed.is_empty() || trimmed == "." {
            return Ok(self.canon());
        }
        fs_ops::resolve_safe_strict_canon(self.root(), &self.canon(), trimmed)
    }

    /// Map a public chan path to an existing real directory.
    pub(crate) fn resolve_physical_dir(&self, rel: &str) -> Result<std::path::PathBuf> {
        let abs = self.resolve_physical_path(rel)?;
        let meta = std::fs::metadata(&abs).map_err(ChanError::from)?;
        if !meta.is_dir() {
            return Err(ChanError::Io("path is not a directory".into()));
        }
        Ok(abs)
    }

    /// Map a host path back into chan's public namespace when in-root.
    pub(crate) fn physical_path_to_virtual(&self, path: &std::path::Path) -> Option<String> {
        let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        let canon = self.canon();
        if path == canon {
            return Some(String::new());
        }
        if let Ok(rel) = path.strip_prefix(&canon) {
            return Some(fs_ops::rel_path_text(rel));
        }
        None
    }

    /// Root directory as registered.
    pub(crate) fn root(&self) -> &std::path::Path {
        &self.root_path
    }

    /// Effective ceiling for opaque-byte writes.
    pub(crate) fn transfer_max_bytes(&self) -> u64 {
        self.transfer_max_bytes
    }

    /// Verify that the root path still resolves to the opened directory.
    ///
    /// Three outcomes, deliberately kept apart. `Ok` is a healthy root.
    /// [`ChanError::WorkspaceRootMissing`] is terminal: the directory is gone
    /// or a different one now occupies the path. [`ChanError::RootUnavailable`]
    /// is transient: the mount is unreachable and says nothing about whether
    /// the content survives, so callers hold their state instead of tearing it
    /// down. A root that was merely REMOUNTED is none of the three -- it is
    /// adopted in place by [`revalidate`](Self::revalidate) and reads `Ok`.
    pub(crate) fn ensure_root_available(&self) -> Result<()> {
        let meta = match std::fs::symlink_metadata(&self.root_path) {
            Ok(meta) => meta,
            Err(error) => return Err(root_error(&self.root_path, &error)),
        };
        let file_type = meta.file_type();
        if !file_type.is_dir() || file_type.is_symlink() {
            return Err(ChanError::SpecialFile {
                kind: fs_ops::describe_file_kind(&file_type).to_string(),
                path: self.root_path.clone(),
            });
        }
        let live_canon = match self.root_path.canonicalize() {
            Ok(path) => path,
            Err(error) => return Err(root_error(&self.root_path, &error)),
        };
        if live_canon != self.canon() {
            return Err(ChanError::WorkspaceRootMissing(self.root_path.clone()));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            let identity = self.root.read().unwrap_or_else(|e| e.into_inner()).identity;
            if (meta.dev(), meta.ino()) != identity {
                // Either a remount (adopt it) or a different directory at the
                // same path (terminal). `revalidate` owns that distinction.
                self.revalidate()?;
            }
        }
        Ok(())
    }

    /// Canonical root as the live handle resolved it. Owned rather than
    /// borrowed: a remount can replace it, so there is no stable reference
    /// to hand out.
    pub(crate) fn canonical_root(&self) -> std::path::PathBuf {
        self.canon()
    }

    /// Capability handle to the root; sandboxed relative ops go through it.
    /// Cloned out under the lock so no IO call ever runs while the lock is
    /// held and a concurrent [`revalidate`](Self::revalidate) is never blocked
    /// behind a slow read.
    pub(crate) fn dir(&self) -> Arc<cap_std::fs::Dir> {
        Arc::clone(&self.root.read().unwrap_or_else(|e| e.into_inner()).dir)
    }

    /// Classify a path through the sandbox; a missing leaf is a value.
    pub(crate) fn classify_workspace_path(&self, rel: &str) -> Result<WorkspacePath> {
        let rel_path = self.rel(rel)?;
        let metadata = match self.dir().symlink_metadata(&rel_path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(WorkspacePath::Missing);
            }
            Err(error) => return Err(map_cap_err(error, &rel_path)),
        };
        let file_type = metadata.file_type();
        let stat = file_stat_from_cap(&metadata);
        if file_type.is_file() && !file_type.is_symlink() {
            return Ok(WorkspacePath::Regular(stat));
        }
        if file_type.is_dir() {
            return Ok(WorkspacePath::Directory(stat));
        }
        Ok(WorkspacePath::Special(path_kind_cap(&file_type)))
    }

    /// Strict write preflight: regular writable target, parents created.
    pub(crate) fn ensure_writable(&self, rel: &str) -> Result<WritableFile> {
        // A capability directory can outlive an unlinked workspace path on
        // Unix. Never preflight or create parents inside that unreachable
        // directory: callers need a typed root-loss error instead.
        self.ensure_root_available()?;
        let rel_path = self.rel(rel)?;
        let stat = match self.dir().symlink_metadata(&rel_path) {
            Ok(metadata) => Some(writable_target_stat(&metadata, &rel_path)?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(map_cap_err(error, &rel_path)),
        };

        if let Some(parent) = rel_path.parent() {
            if !parent.as_os_str().is_empty() {
                self.dir()
                    .create_dir_all(parent)
                    .map_err(|error| map_cap_err(error, &rel_path))?;
            }
        }
        let parent = rel_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty());
        let target_dir = match parent {
            Some(parent) => Arc::new(
                self.dir()
                    .open_dir(parent)
                    .map_err(|error| map_cap_err(error, &rel_path))?,
            ),
            None => self.dir(),
        };
        let parent_metadata = target_dir
            .dir_metadata()
            .map_err(|error| map_cap_err(error, &rel_path))?;
        if parent_metadata.permissions().readonly() {
            return Err(ChanError::Io(format!(
                "destination directory is read-only: {}",
                parent
                    .unwrap_or_else(|| std::path::Path::new("."))
                    .display()
            )));
        }
        let probe =
            fs_ops::AtomicWriteTemp::new(&*target_dir, fs_ops::AtomicWriteDestination::Replace)
                .map_err(|error| map_cap_err(error, &rel_path))?;
        probe
            .close()
            .map_err(|error| map_cap_err(error, &rel_path))?;
        Ok(WritableFile { stat })
    }

    /// The file a write at `rel` would replace, judged as
    /// [`ensure_writable`](Self::ensure_writable) judges its target, by a
    /// look that makes nothing: a writable regular file, or none where no
    /// entry is at the path, a folder on the way missing or a file where a
    /// folder was included. A special file or a read-only one refuses as
    /// there; the folder's own writability is not probed.
    pub(crate) fn writable_target(&self, rel: &str) -> Result<WritableFile> {
        self.ensure_root_available()?;
        let rel_path = self.rel(rel)?;
        let stat = match self.dir().symlink_metadata(&rel_path) {
            Ok(metadata) => Some(writable_target_stat(&metadata, &rel_path)?),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                None
            }
            Err(error) => return Err(map_cap_err(error, &rel_path)),
        };
        Ok(WritableFile { stat })
    }

    /// [`write_atomic_stream`](Self::write_atomic_stream) up to its
    /// publication: the same gates and budget, the body streamed into a
    /// temporary beside the target, which
    /// [`commit_staged`](Self::commit_staged) publishes later, on any
    /// thread, or a drop removes.
    pub(crate) fn stage_atomic_stream<F>(
        &self,
        rel: &str,
        kind: AtomicWriteKind,
        feed: F,
    ) -> Result<StagedWrite>
    where
        F: FnOnce(&mut dyn AtomicWriteSink) -> Result<()>,
    {
        if kind == AtomicWriteKind::Text && !self.editable_text_gate(rel) {
            return Err(ChanError::NotEditableText(rel.to_string()));
        }
        let writable = self.ensure_writable(rel)?;
        let destination = if writable.stat.is_some() {
            fs_ops::AtomicWriteDestination::Replace
        } else {
            fs_ops::AtomicWriteDestination::Create
        };
        let existing_size = writable.stat.as_ref().map(|stat| stat.size);
        let limit = match kind {
            AtomicWriteKind::Text => semantic_write_budget(existing_size),
            AtomicWriteKind::Bytes => {
                std::cmp::max(existing_size.unwrap_or(0), self.transfer_max_bytes)
            }
        };
        let bytes_target_is_text = kind == AtomicWriteKind::Bytes && fs_ops::is_editable_text(rel);
        let validate_utf8 = kind == AtomicWriteKind::Text || bytes_target_is_text;
        let (dir, rel_path) = self.resolve_io(rel)?;
        match fs_ops::stage_atomic_stream_in(
            &dir,
            &rel_path,
            destination,
            kind,
            limit,
            validate_utf8,
            feed,
        ) {
            Ok(stream) => Ok(StagedWrite {
                rel: rel.to_string(),
                stream,
            }),
            Err(error) => {
                self.ensure_root_available()?;
                if bytes_target_is_text
                    && matches!(
                        &error,
                        ChanError::Io(message)
                            if message == "invalid UTF-8 in streamed text write"
                    )
                {
                    return Err(non_utf8_editable_text(rel));
                }
                Err(error)
            }
        }
    }

    /// Whether the folder `staged` was made in is the folder its path names
    /// now, as its commit judges it, by a look that makes no folder.
    pub(crate) fn staged_folder_is_named(&self, staged: &StagedWrite) -> Result<bool> {
        let (dir, _) = self.resolve_io(&staged.rel)?;
        staged.stream.folder_is_named_in(&dir)
    }

    /// Publish a write [`stage_atomic_stream`](Self::stage_atomic_stream)
    /// staged, and stat the file it became, as
    /// [`write_atomic_stream`](Self::write_atomic_stream) ends, only into the
    /// folder its path names now. A folder moved or replaced since the body
    /// was staged publishes nothing, neither where the folder went nor at the
    /// path: the write conflict, naming the time of the file at the path now,
    /// since the path no longer names the file the body was staged beside. A
    /// [`fs_ops::Publication::CreateOnly`] commit is that conflict too where
    /// an entry has the file's name by its rename.
    pub(crate) fn commit_staged(
        &self,
        staged: StagedWrite,
        publication: fs_ops::Publication,
    ) -> Result<FileStat> {
        let StagedWrite { rel, stream } = staged;
        let (dir, _) = self.resolve_io(&rel)?;
        match stream.commit_in(&dir, publication) {
            Ok(true) => {}
            Ok(false) => {
                self.ensure_root_available()?;
                let current_mtime_ns = self.stat(&rel).ok().and_then(|stat| stat.mtime_ns);
                return Err(ChanError::WriteConflict { current_mtime_ns });
            }
            Err(error) => {
                self.ensure_root_available()?;
                return Err(error);
            }
        }
        self.ensure_root_available()?;
        self.stat(&rel)
    }

    /// Atomically replace one file from caller-fed chunks.
    pub(crate) fn write_atomic_stream<F>(
        &self,
        rel: &str,
        kind: AtomicWriteKind,
        feed: F,
    ) -> Result<FileStat>
    where
        F: FnOnce(&mut dyn AtomicWriteSink) -> Result<()>,
    {
        self.write_atomic_stream_as(rel, kind, fs_ops::Publication::Replace, feed)
    }

    /// [`write_atomic_stream`](Self::write_atomic_stream), publishing the
    /// file as `publication` says: a
    /// [`fs_ops::Publication::CreateOnly`] write is
    /// [`ChanError::WriteConflict`] where an entry has the file's name by
    /// its rename, which keeps that entry.
    pub(crate) fn write_atomic_stream_as<F>(
        &self,
        rel: &str,
        kind: AtomicWriteKind,
        publication: fs_ops::Publication,
        feed: F,
    ) -> Result<FileStat>
    where
        F: FnOnce(&mut dyn AtomicWriteSink) -> Result<()>,
    {
        if kind == AtomicWriteKind::Text && !self.editable_text_gate(rel) {
            return Err(ChanError::NotEditableText(rel.to_string()));
        }
        let writable = self.ensure_writable(rel)?;
        let destination = if writable.stat.is_some() {
            fs_ops::AtomicWriteDestination::Replace
        } else {
            fs_ops::AtomicWriteDestination::Create
        };
        let existing_size = writable.stat.as_ref().map(|stat| stat.size);
        let limit = match kind {
            AtomicWriteKind::Text => semantic_write_budget(existing_size),
            // The byte budget is this workspace's configured transfer ceiling,
            // not a compiled-in constant, so one server-reported value governs
            // uploads, copies and every other opaque-byte write. The
            // `max(existing_size, ...)` rule is unchanged: a file already
            // larger than the ceiling stays rewritable at its current size, so
            // lowering the ceiling cannot turn existing files read-only.
            AtomicWriteKind::Bytes => {
                std::cmp::max(existing_size.unwrap_or(0), self.transfer_max_bytes)
            }
        };
        let bytes_target_is_text = kind == AtomicWriteKind::Bytes && fs_ops::is_editable_text(rel);
        let validate_utf8 = kind == AtomicWriteKind::Text || bytes_target_is_text;
        let (dir, rel_path) = self.resolve_io(rel)?;
        if let Err(error) = fs_ops::atomic_write_stream_in(
            &dir,
            &rel_path,
            destination,
            kind,
            limit,
            validate_utf8,
            publication,
            feed,
        ) {
            // Prefer the terminal root-loss condition over an incidental
            // mid-delete I/O failure. This keeps an editor autosave racing
            // `rm -rf <root>` on the stable typed 404 path.
            self.ensure_root_available()?;
            if bytes_target_is_text
                && matches!(
                    &error,
                    ChanError::Io(message)
                        if message == "invalid UTF-8 in streamed text write"
                )
            {
                return Err(non_utf8_editable_text(rel));
            }
            return Err(error);
        }
        // The write may have begun while the root still existed and completed
        // through the retained capability after its pathname was removed.
        // Do not report that unreachable commit as success.
        self.ensure_root_available()?;
        self.stat(rel)
    }

    /// Stream one regular file as bounded byte chunks.
    pub(crate) fn read_bytes_bounded(&self, rel: &str) -> Result<BoundedFileReader> {
        self.read_bytes_bounded_slice(rel, 0, u64::MAX)
    }

    /// Stream a clamped byte window of one regular file.
    pub(crate) fn read_bytes_bounded_slice(
        &self,
        rel: &str,
        start: u64,
        len: u64,
    ) -> Result<BoundedFileReader> {
        use std::io::{Seek, SeekFrom};

        let (dir, rel_path) = self.resolve_io(rel)?;
        ensure_regular_file_in(&dir, &rel_path)?;
        let mut file = dir
            .open(&rel_path)
            .map_err(|error| map_cap_err(error, &rel_path))?;
        let stat = file_stat_from_cap(&file.metadata()?);
        let start = start.min(stat.size);
        let len = len.min(stat.size - start);
        let slice = (start, len);
        // Seek once, here, so a bad offset fails the caller before any
        // response framing is derived from the slice.
        file.seek(SeekFrom::Start(start)).map_err(ChanError::from)?;
        Ok(BoundedFileReader {
            stat,
            slice,
            file: Some(file),
            remaining: len,
        })
    }

    /// Read raw bytes from a regular file.
    pub(crate) fn read(&self, rel: &str) -> Result<Vec<u8>> {
        let (dir, rel_path) = self.resolve_io(rel)?;
        ensure_regular_file_in(&dir, &rel_path)?;
        let mut f = dir.open(&rel_path).map_err(ChanError::from)?;
        use std::io::Read;
        let mut buf = Vec::new();
        f.read_to_end(&mut buf)?;
        Ok(buf)
    }

    /// Content-sniff whether `rel` is editable text.
    pub(crate) fn sniff_is_text(&self, rel: &str) -> bool {
        use std::io::Read;
        let Ok((dir, rel_path)) = self.resolve_io(rel) else {
            return false;
        };
        if ensure_regular_file_in(&dir, &rel_path).is_err() {
            return false;
        }
        let Ok(f) = dir.open(&rel_path) else {
            return false;
        };
        let mut buf = Vec::with_capacity(fs_ops::TEXT_SNIFF_BYTES);
        if f.take(fs_ops::TEXT_SNIFF_BYTES as u64)
            .read_to_end(&mut buf)
            .is_err()
        {
            return false;
        }
        fs_ops::looks_like_text(&buf)
    }

    /// The editable-text gate for `read_text` / `write_text` and
    /// friends: a path the extension classifier already types as text,
    /// OR any other path (every path `fs_ops::is_editable_text` refuses)
    /// whose leading bytes sniff as text.
    /// Keep the sniff out of `fs_ops::is_editable_text` (which stays a
    /// pure, I/O-free path predicate used in hot index walks); the
    /// content read belongs only on the per-file read/write path.
    fn editable_text_gate(&self, rel: &str) -> bool {
        fs_ops::is_editable_text(rel) || self.sniff_is_text(rel)
    }

    /// Read UTF-8 text behind the editable-text gate.
    pub(crate) fn read_text(&self, rel: &str) -> Result<String> {
        if !self.editable_text_gate(rel) {
            return Err(ChanError::NotEditableText(rel.to_string()));
        }
        let (dir, rel_path) = self.resolve_io(rel)?;
        ensure_regular_file_in(&dir, &rel_path)?;
        let mut f = dir.open(&rel_path).map_err(ChanError::from)?;
        use std::io::Read;
        let mut buf = String::new();
        f.read_to_string(&mut buf)?;
        Ok(buf)
    }

    /// Read UTF-8 text plus the open-handle stat.
    pub(crate) fn read_text_with_stat(&self, rel: &str) -> Result<(String, FileStat)> {
        use std::io::Read;
        if !self.editable_text_gate(rel) {
            return Err(ChanError::NotEditableText(rel.to_string()));
        }
        let (dir, rel_path) = self.resolve_io(rel)?;
        ensure_regular_file_in(&dir, &rel_path)?;
        let mut f = dir.open(&rel_path).map_err(ChanError::from)?;
        let meta = f.metadata()?;
        let mut content = String::new();
        f.read_to_string(&mut content)?;
        let stat = FileStat {
            size: meta.len(),
            mtime: mtime_secs_cap(&meta),
            mtime_ns: mtime_ns_cap(&meta),
            is_dir: false,
        };
        Ok((content, stat))
    }

    /// Read at most `max_bytes` of UTF-8 text from the start of a file,
    /// behind the editable-text gate, plus the open-handle stat.
    pub(crate) fn read_text_with_stat_bounded(
        &self,
        rel: &str,
        max_bytes: usize,
    ) -> Result<(String, FileStat)> {
        self.read_text_with_stat_bounded_from(rel, max_bytes, 0)
    }

    /// Read one bounded UTF-8 page from a byte offset, including the open
    /// handle's stat. Up to three preceding bytes fit within the read cap so
    /// an offset inside a character can name that character's first byte.
    pub(crate) fn read_text_with_stat_bounded_from(
        &self,
        rel: &str,
        max_bytes: usize,
        offset: u64,
    ) -> Result<(String, FileStat)> {
        use std::io::{Read, Seek, SeekFrom};
        if offset > 0 && max_bytes < 7 {
            return Err(ChanError::Io(
                "bounded text page needs at least seven bytes at a nonzero offset".to_string(),
            ));
        }
        if !self.editable_text_gate(rel) {
            return Err(ChanError::NotEditableText(rel.to_string()));
        }
        let (dir, rel_path) = self.resolve_io(rel)?;
        ensure_regular_file_in(&dir, &rel_path)?;
        let mut f = dir.open(&rel_path).map_err(ChanError::from)?;
        let meta = f.metadata()?;
        let stat = FileStat {
            size: meta.len(),
            mtime: mtime_secs_cap(&meta),
            mtime_ns: mtime_ns_cap(&meta),
            is_dir: false,
        };
        if offset >= stat.size {
            return Ok((String::new(), stat));
        }
        // The window ends at the size the open handle reported, so bytes
        // the file gains after the open are not read.
        let start = offset.saturating_sub(3);
        let limit = (stat.size - start).min(max_bytes as u64);
        f.seek(SeekFrom::Start(start))?;
        let mut bytes = Vec::with_capacity(limit as usize);
        f.take(limit).read_to_end(&mut bytes)?;
        let prefix_len = (offset - start) as usize;
        if bytes.len() <= prefix_len {
            return Ok((String::new(), stat));
        }
        if offset > 0 && bytes[prefix_len] & 0xc0 == 0x80 {
            let mut first = prefix_len;
            while first > 0 && bytes[first] & 0xc0 == 0x80 {
                first -= 1;
            }
            return Err(ChanError::Io(format!(
                "offset {offset} falls inside a UTF-8 character starting at byte {}",
                start + first as u64
            )));
        }
        let cut = start + limit < stat.size && bytes.len() as u64 == limit;
        if cut {
            if let Err(error) = std::str::from_utf8(&bytes[prefix_len..]) {
                // Only a character the cut splits ends the bytes early; an
                // invalid byte before it is left for the check below.
                if error.error_len().is_none() {
                    bytes.truncate(prefix_len + error.valid_up_to());
                }
            }
        }
        // Validated as `read_text_with_stat` validates, with its error.
        let mut text = String::with_capacity(bytes.len() - prefix_len);
        (&bytes[prefix_len..]).read_to_string(&mut text)?;
        Ok((text, stat))
    }

    /// Stream UTF-8 text chunks after the open-handle stat, to the end of the
    /// file. `Done` follows only a read of the file the stat announced: the
    /// read fails instead, after whatever chunks it streamed, when it got
    /// fewer bytes than that stat's size, or when the handle's size or
    /// modification time at the end differs from the stat's, or its change
    /// time does while the file still has a name, so no reader takes for the
    /// file a part of it, or a text spliced from two versions of it (a file
    /// truncated, appended to or written again in place while it was read,
    /// its modification time put back or not). The change time is the
    /// inode's `ctime` on Unix and the handle's `ChangeTime` on Windows;
    /// where the platform or the handle reports none, the size and the
    /// modification time decide alone, and a rewrite in place that keeps the
    /// size and puts the modification time back is not seen there. A file
    /// with no link left at the end (replaced by a rename or removed while
    /// it was read, which moves its change time as its last link goes) reads
    /// whole: the handle read one version of it to the end. What that leaves
    /// unseen is a file both rewritten in place, its size and modification
    /// time put back, and replaced or removed during the same read. A file
    /// being written fails each read until it is quiet. A kernel pseudo-file
    /// whose stat does not move (procfs reports a size of 0 and holds text)
    /// says `Done` over everything it read; one that reports more than it
    /// holds (sysfs reports 4096) reads short and fails, as does a file on a
    /// mount whose cached size overstates it.
    pub(crate) fn read_text_with_stat_chunked<F>(
        &self,
        rel: &str,
        chunk_size: usize,
        mut on_event: F,
    ) -> Result<()>
    where
        F: FnMut(TextReadEvent<'_>) -> bool,
    {
        use std::io::Read;
        if !self.editable_text_gate(rel) {
            return Err(ChanError::NotEditableText(rel.to_string()));
        }
        let (dir, rel_path) = self.resolve_io(rel)?;
        ensure_regular_file_in(&dir, &rel_path)?;
        let mut f = dir.open(&rel_path).map_err(ChanError::from)?;
        let meta = f.metadata()?;
        let stat = FileStat {
            size: meta.len(),
            mtime: mtime_secs_cap(&meta),
            mtime_ns: mtime_ns_cap(&meta),
            is_dir: false,
        };
        let changed = change_time_cap(&f, &meta);
        if !on_event(TextReadEvent::Meta(&stat)) {
            return Ok(());
        }

        let mut read_buf = vec![0u8; chunk_size.max(1)];
        let mut pending = Vec::new();
        let mut streamed = 0u64;
        loop {
            let n = f.read(&mut read_buf)?;
            if n == 0 {
                break;
            }
            streamed += n as u64;
            pending.extend_from_slice(&read_buf[..n]);
            if !emit_valid_utf8_chunks(rel, &mut pending, &mut on_event)? {
                return Ok(());
            }
        }
        if streamed < stat.size {
            return Err(ChanError::Io(format!(
                "{rel} was cut short while it was read: it held {} bytes when the read began and \
                 {streamed} were read; read it again",
                stat.size
            )));
        }
        let end = f.metadata()?;
        if end.len() != stat.size
            || mtime_ns_cap(&end) != stat.mtime_ns
            || (change_time_cap(&f, &end) != changed && still_linked(&f, &end))
        {
            return Err(ChanError::Io(format!(
                "{rel} was written while it was read: it held {} bytes when the read began and \
                 {} at its end; read it again once it is quiet",
                stat.size,
                end.len()
            )));
        }
        if !pending.is_empty() {
            return Err(ChanError::Io(format!(
                "invalid UTF-8 in editable text file: {rel}"
            )));
        }
        let _ = on_event(TextReadEvent::Done);
        Ok(())
    }

    /// Atomically write UTF-8 text.
    pub(crate) fn write_text(&self, rel: &str, content: &str) -> Result<()> {
        self.write_atomic_stream(rel, AtomicWriteKind::Text, |sink| {
            sink.write_chunk(content.as_bytes())
        })
        .map(|_| ())
    }

    /// CAS write against the mtime token and optional last-observed bytes.
    /// A write that expects no file publishes only where none is, by the
    /// rename that refuses an existing name, so a file put at the path after
    /// the look below keeps its name and the write is the conflict naming
    /// its time.
    pub(crate) fn write_text_if_unchanged(
        &self,
        rel: &str,
        expected_mtime_ns: Option<i64>,
        expected_disk: Option<&str>,
        content: &str,
    ) -> Result<()> {
        if !self.editable_text_gate(rel) {
            return Err(ChanError::NotEditableText(rel.to_string()));
        }
        let writable = self.ensure_writable(rel)?;
        let (current, exists) = match writable.stat.as_ref() {
            Some(stat) => (stat.mtime_ns, true),
            None => (None, false),
        };
        let conflict = match (expected_mtime_ns, exists) {
            (None, false) => false,
            (Some(m), true) => current != Some(m) || !self.disk_still_holds(rel, expected_disk),
            _ => true,
        };
        if conflict {
            return Err(ChanError::WriteConflict {
                current_mtime_ns: current,
            });
        }
        let publication = match expected_mtime_ns {
            None => fs_ops::Publication::CreateOnly,
            Some(_) => fs_ops::Publication::Replace,
        };
        self.write_atomic_stream_as(rel, AtomicWriteKind::Text, publication, |sink| {
            #[cfg(any(test, feature = "test-hooks"))]
            crate::workspace::cas_write_hooks::run(&self.root_path.join(rel));
            sink.write_chunk(content.as_bytes())
        })
        .map(|_| ())
    }

    /// Whether the file still carries the bytes a CAS caller last
    /// observed. No belief to check means nothing to contradict, so
    /// the mtime stands alone. An unreadable disk answers false: a
    /// write that cannot be shown to be safe is refused rather than
    /// risked.
    fn disk_still_holds(&self, rel: &str, expected_disk: Option<&str>) -> bool {
        let Some(expected) = expected_disk else {
            return true;
        };
        self.read_text(rel).is_ok_and(|disk| disk == expected)
    }

    /// Atomically write raw bytes.
    pub(crate) fn write_bytes(&self, rel: &str, content: &[u8]) -> Result<()> {
        self.write_atomic_stream(rel, AtomicWriteKind::Bytes, |sink| {
            sink.write_chunk(content)
        })
        .map(|_| ())
    }

    pub(crate) fn create_bytes(&self, rel: &str, content: &[u8]) -> Result<()> {
        self.ensure_root_available()?;
        let (dir, rel_path) = self.resolve_io(rel)?;
        match dir.symlink_metadata(&rel_path) {
            Ok(_) => return Err(ChanError::PathAlreadyExists(rel.to_string())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(map_cap_err(e, &rel_path)),
        }
        let result = fs_ops::atomic_create_in(
            &dir,
            &rel_path,
            content,
            self.transfer_max_bytes,
            fs_ops::is_editable_text(rel),
        );
        self.ensure_root_available()?;
        result
    }

    /// True iff `rel` resolves under the root to a regular file.
    pub(crate) fn exists(&self, rel: &str) -> bool {
        self.try_exists(rel).unwrap_or(false)
    }

    /// [`exists`](Self::exists), but an unreachable mount is an error rather
    /// than a `false`.
    ///
    /// The bool form has to answer something when the filesystem itself is
    /// broken, and "absent" is the only choice it has -- which is a lie a
    /// caller must not act on destructively. Anything that would TEAR DOWN
    /// state on absence (the document reconciler's removal path) asks here
    /// instead, so a stalled network mount cannot be mistaken for the user
    /// deleting their file. Callers that only decorate a listing keep using
    /// the lenient bool.
    pub(crate) fn try_exists(&self, rel: &str) -> Result<bool> {
        let (dir, rel_path) = self.resolve_io(rel)?;
        match dir.symlink_metadata(&rel_path) {
            Ok(m) => Ok(m.is_file() && !m.file_type().is_symlink()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) if is_transport_error(&error) => Err(ChanError::RootUnavailable {
                path: self.root_path.join(&rel_path),
                reason: error.to_string(),
            }),
            Err(_) => Ok(false),
        }
    }

    /// True iff `rel` resolves under the root to a directory.
    pub(crate) fn is_dir(&self, rel: &str) -> bool {
        let Ok((dir, rel_path)) = self.resolve_io(rel) else {
            return false;
        };
        match dir.symlink_metadata(&rel_path) {
            Ok(m) => m.is_dir(),
            Err(_) => false,
        }
    }

    /// Read only the stored link target through the capability sandbox.
    pub(crate) fn read_link_contents(&self, rel: &str) -> Result<std::path::PathBuf> {
        self.ensure_root_available()?;
        let (dir, rel_path) = self.resolve_io(rel)?;
        dir.read_link_contents(&rel_path)
            .map_err(|e| map_cap_err(e, &rel_path))
    }

    /// Lstat `rel` into a `FileStat`.
    pub(crate) fn stat(&self, rel: &str) -> Result<FileStat> {
        let (dir, rel_path) = self.resolve_io(rel)?;
        let meta = dir.symlink_metadata(&rel_path).map_err(ChanError::from)?;
        Ok(FileStat {
            size: if meta.is_dir() { 0 } else { meta.len() },
            mtime: mtime_secs_cap(&meta),
            mtime_ns: mtime_ns_cap(&meta),
            is_dir: meta.is_dir(),
        })
    }

    /// One-level listing with the workspace posture: top-level `.chan` /
    /// `.git` and atomic-write temporaries hidden, non-UTF-8 names carried
    /// lossily.
    pub(crate) fn list(&self, rel: &str) -> Result<Vec<DirEntry>> {
        self.list_with(
            rel,
            ListPolicy {
                hide_internal_top_level: true,
                skip_non_utf8: false,
            },
        )
    }

    /// One-level listing under an explicit owner policy; see [`ListPolicy`].
    /// An entry that cannot be read is logged and skipped.
    pub(crate) fn list_with(&self, rel: &str, policy: ListPolicy) -> Result<Vec<DirEntry>> {
        self.list_counted(rel, policy).map(|listed| listed.entries)
    }

    /// [`list_with`](Self::list_with), counting the entries it skipped
    /// because they could not be read: an entry error, or a type that could
    /// not be read. A name the policy skips is not counted.
    pub(crate) fn list_counted(&self, rel: &str, policy: ListPolicy) -> Result<Listed> {
        let at_root = rel.is_empty() || rel == "." || rel == "/";
        // A `.Drafts/` in the user root is ordinary user content.
        let rel_path = if at_root { None } else { Some(self.rel(rel)?) };
        let read = match &rel_path {
            None => self.dir().read_dir("."),
            Some(rel_path) => self.dir().read_dir(rel_path),
        }
        .map_err(ChanError::from)?;
        #[cfg(any(test, feature = "test-hooks"))]
        let failing = list_entry_faults::failing(&match &rel_path {
            None => self.root_path.clone(),
            Some(rel_path) => self.root_path.join(rel_path),
        });
        let mut out = Vec::new();
        let mut skipped = 0usize;
        let mut unread = 0usize;
        for entry in read {
            if out.len() >= fs_ops::LIST_DIR_LIMIT {
                return Err(ChanError::ListingTooLarge {
                    observed: out.len(),
                    limit: fs_ops::LIST_DIR_LIMIT,
                });
            }
            #[cfg(any(test, feature = "test-hooks"))]
            let entry = match entry {
                Ok(_) if failing == Some(list_entry_faults::Fault::Entry) => {
                    Err(std::io::Error::other("injected listing entry failure"))
                }
                entry => entry,
            };
            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    tracing::warn!(?rel, ?e, "list: read_dir entry error; skipping");
                    skipped += 1;
                    unread += 1;
                    continue;
                }
            };
            let name = match entry.file_name().to_str() {
                Some(name) => name.to_owned(),
                // A lossy alias cannot round-trip through the wire and can
                // collide with a real UTF-8 name, so an owner that speaks
                // strict UTF-8 paths skips the entry instead of aliasing it.
                None if policy.skip_non_utf8 => {
                    skipped += 1;
                    continue;
                }
                None => entry.file_name().to_string_lossy().into_owned(),
            };
            if policy.hide_internal_top_level && at_root && (name == ".chan" || name == ".git") {
                continue;
            }
            // An atomic write's temporary sits beside its target until it is
            // renamed over it, so a listing taken mid-write (an upload in
            // progress) or after an interrupted one would otherwise show it.
            if fs_ops::is_atomic_write_temp_name(&name) {
                continue;
            }
            let ft = entry.file_type();
            #[cfg(any(test, feature = "test-hooks"))]
            let ft = match ft {
                Ok(_) if failing == Some(list_entry_faults::Fault::Type) => {
                    Err(std::io::Error::other("injected listing type failure"))
                }
                ft => ft,
            };
            let ft = match ft {
                Ok(ft) => ft,
                Err(e) => {
                    tracing::warn!(?rel, ?name, ?e, "list: file_type failed; skipping");
                    skipped += 1;
                    unread += 1;
                    continue;
                }
            };
            if !(ft.is_dir() || ft.is_symlink() || ft.is_file()) {
                continue;
            }
            out.push(DirEntry {
                name,
                is_dir: ft.is_dir(),
            });
        }
        if skipped > 0 {
            tracing::warn!(
                ?rel,
                skipped,
                returned = out.len(),
                "list: directory listing partial",
            );
        }
        Ok(Listed {
            entries: out,
            unread,
        })
    }

    /// Rename two validated root-relative paths, refusing an existing
    /// destination at the syscall rather than by an earlier check, so a
    /// destination created after the caller's check is never replaced. The
    /// refusal is `ErrorKind::AlreadyExists`; see `no_replace` for each
    /// platform's arm.
    pub(crate) fn rename_no_replace(
        &self,
        from: &std::path::Path,
        to: &std::path::Path,
    ) -> std::io::Result<()> {
        crate::no_replace::rename(&self.dir(), from, to)
    }

    /// Create `rel` as a new editable text file. The preflight matches
    /// [`ensure_writable`](Self::ensure_writable): the root is checked (and a
    /// remount adopted) before anything is created, and a path that resolves
    /// outside the root is `SymlinkEscape`. The name is then claimed with an
    /// exclusive create, so a path that exists by then, however recently it
    /// appeared, is `PathAlreadyExists` and is never written. Content then
    /// replaces the empty claim through the ordinary atomic write, so a reader
    /// sees the empty file or the whole content, never a prefix of it.
    pub(crate) fn create_text_new(&self, rel: &str, content: &str) -> Result<()> {
        if !self.editable_text_gate(rel) {
            return Err(ChanError::NotEditableText(rel.to_string()));
        }
        // A capability directory can outlive a root renamed or unlinked away.
        // Never create parents or claim a name inside that unreachable
        // directory, and let a remount be adopted before the handle is used.
        self.ensure_root_available()?;
        let (dir, rel_path) = self.resolve_io(rel)?;
        // Resolving the leaf is what names an escaping parent symlink: the
        // parent chain below answers a plain "File exists" for it.
        match dir.symlink_metadata(&rel_path) {
            Ok(_) => return Err(ChanError::PathAlreadyExists(rel.to_string())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(map_cap_err(error, &rel_path)),
        }
        if let Some(parent) = rel_path.parent() {
            if !parent.as_os_str().is_empty() {
                dir.create_dir_all(parent)
                    .map_err(|error| map_cap_err(error, &rel_path))?;
            }
        }
        let mut options = cap_std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(all(test, unix))]
        create_claim::reached();
        match dir.open_with(&rel_path, &options) {
            Ok(file) => drop(file),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(ChanError::PathAlreadyExists(rel.to_string()));
            }
            Err(error) => return Err(map_cap_err(error, &rel_path)),
        }
        if content.is_empty() {
            return Ok(());
        }
        if let Err(error) = self.write_text(rel, content) {
            // Withdraw the claim only while it is still the empty file this
            // call made; anything else there now belongs to another writer.
            if dir
                .symlink_metadata(&rel_path)
                .is_ok_and(|meta| meta.is_file() && meta.len() == 0)
            {
                let _ = dir.remove_file(&rel_path);
            }
            return Err(error);
        }
        Ok(())
    }

    /// Create a directory chain under the root.
    pub(crate) fn create_dir(&self, rel: &str) -> Result<()> {
        let rel_path = self.rel(rel)?;
        self.dir()
            .create_dir_all(&rel_path)
            .map_err(ChanError::from)?;
        Ok(())
    }

    /// Validate a rename without mutation and report what the destination
    /// holds: nothing, or the source itself. Anything else there is refused
    /// with `PathAlreadyExists`.
    pub(crate) fn preflight_rename(&self, from: &str, to: &str) -> Result<RenameDestination> {
        self.ensure_root_available()?;
        let from_rel = self.rel(from)?;
        let to_rel = self.rel(to)?;
        self.ensure_destination_outside_source(from, to)?;
        // Source must exist as a regular file or directory; refuse
        // to move a symlink or special file. (renaming a symlink
        // is well-defined at the syscall level but not something
        // the editor should ever do silently.)
        let src_meta = self
            .dir()
            .symlink_metadata(&from_rel)
            .map_err(ChanError::from)?;
        let src_ft = src_meta.file_type();
        if !(src_ft.is_dir() || (src_ft.is_file() && !src_ft.is_symlink())) {
            return Err(ChanError::SpecialFile {
                kind: describe_cap_file_kind(&src_ft).to_string(),
                path: self.root_path.join(&from_rel),
            });
        }
        let destination = match self.dir().symlink_metadata(&to_rel) {
            Ok(dst_meta) => {
                if dst_meta.file_type().is_symlink() {
                    return Err(ChanError::PathAlreadyExists(to.to_string()));
                }
                #[cfg(unix)]
                let same = {
                    use cap_std::fs::MetadataExt;
                    src_meta.dev() == dst_meta.dev() && src_meta.ino() == dst_meta.ino()
                };
                // Native canonical paths resolve Windows case aliases;
                // cap-std's manual canonicalization preserves input casing.
                #[cfg(not(unix))]
                let same = self.root_path.join(&from_rel).canonicalize()?
                    == self.root_path.join(&to_rel).canonicalize()?;
                if !same {
                    return Err(ChanError::PathAlreadyExists(to.to_string()));
                }
                RenameDestination::Source {
                    directory: src_ft.is_dir(),
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => RenameDestination::Absent,
            Err(error) => return Err(map_cap_err(error, &to_rel)),
        };
        Ok(destination)
    }

    /// Rename within the root through the capability handle. A destination
    /// the preflight found absent is committed with a rename that refuses an
    /// existing name, so one created after the check is kept and the rename
    /// is `PathAlreadyExists`: of two moves to one free name, one lands and
    /// the other keeps its source.
    pub(crate) fn rename(&self, from: &str, to: &str) -> Result<()> {
        let destination = self.preflight_rename(from, to)?;
        let from_rel = self.rel(from)?;
        let to_rel = self.rel(to)?;
        // A directory renamed onto itself, by the same path or another
        // spelling, needs no write probe; everything else is checked like
        // any write target.
        if destination != (RenameDestination::Source { directory: true }) {
            self.ensure_writable(to)?;
        }
        if let Some(parent) = to_rel.parent() {
            if !parent.as_os_str().is_empty() {
                self.dir().create_dir_all(parent).map_err(ChanError::from)?;
            }
        }
        #[cfg(test)]
        rename_window::open();
        match destination {
            RenameDestination::Absent => match self.rename_no_replace(&from_rel, &to_rel) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    Err(ChanError::PathAlreadyExists(to.to_string()))
                }
                Err(error) => Err(ChanError::from(error)),
            },
            // The destination is the source itself: the same path, another
            // spelling, or a hard link. A no-replace rename would refuse that,
            // or not, by platform (see `no_replace`), so these cases keep the
            // plain rename they mean.
            RenameDestination::Source { .. } => self
                .dir()
                .rename(&from_rel, &self.dir(), &to_rel)
                .map_err(ChanError::from),
        }
    }

    /// Duplicate a regular file or subtree; the destination must not exist.
    /// Both arms build the copy in a stage beside the destination and publish
    /// it with a rename that refuses an existing name, so a destination taken
    /// while the copy ran is kept and the copy is `PathAlreadyExists`: of two
    /// copies to one free name, one lands and the other is refused.
    pub(crate) fn copy(&self, from: &str, to: &str) -> Result<CopyOutcome> {
        let from_rel = self.rel(from)?;
        let to_rel = self.rel(to)?;
        self.ensure_destination_outside_source(from, to)?;
        let src_meta = self
            .dir()
            .symlink_metadata(&from_rel)
            .map_err(ChanError::from)?;
        let src_ft = src_meta.file_type();
        if src_ft.is_symlink() || !(src_ft.is_dir() || src_ft.is_file()) {
            return Err(ChanError::SpecialFile {
                kind: describe_cap_file_kind(&src_ft).to_string(),
                path: self.root_path.join(&from_rel),
            });
        }
        // Refuse to clobber before any stage exists. The server picks a free
        // name for a paste, so a destination that exists here was taken by
        // another writer: a conflict, answered like any other already-exists
        // refusal. The publishing rename refuses one that appears later.
        self.ensure_copy_destination_absent(to, &to_rel)?;
        let to_canon = canonical_posix(to);
        let mut created = Vec::new();
        if src_ft.is_file() {
            self.copy_file_exclusive(&from_rel, &to_rel, to, &to_canon)?;
            created.push(to_canon);
        } else {
            self.preflight_tree(&fs_ops::rel_path_text(&from_rel), true)?;
            let stage = self.create_copy_stage(&to_rel, &to_canon)?;
            if let Err(error) = self
                .copy_subtree(&from_rel, stage.rel(), &to_canon, &mut created)
                .and_then(|()| self.publish_copy(stage.rel(), &to_rel, to))
            {
                return Err(stage.discard(error));
            }
            stage.published();
        }
        created.sort();
        Ok(CopyOutcome { created })
    }

    /// Copy one regular file to `to_rel`, publishing it only while the name is
    /// still free: a destination taken meanwhile is kept and the copy is
    /// `PathAlreadyExists` for `to`. The file is staged under the
    /// destination's own name inside a stage directory, because the atomic
    /// writer keys the editable-text UTF-8 check on the path it writes and a
    /// dotted sibling name would classify by its last extension and skip it.
    /// `to_canon` is the final path a non-UTF-8 refusal names.
    pub(crate) fn copy_file_exclusive(
        &self,
        from_rel: &std::path::Path,
        to_rel: &std::path::Path,
        to: &str,
        to_canon: &str,
    ) -> Result<()> {
        let leaf = to_rel.file_name().ok_or(ChanError::PathEmpty)?;
        let stage = self.create_copy_stage(to_rel, to_canon)?;
        let staged = stage.rel().join(leaf);
        if let Err(error) = self
            .copy_one_file(from_rel, &staged, to_canon)
            .and_then(|()| self.publish_copy(&staged, to_rel, to))
        {
            return Err(stage.discard(error));
        }
        // The file has left its stage; dropping the guard removes the
        // emptied directory, best effort. A failure there is only logged
        // and the copy still succeeds: the file has already landed at
        // `to`, and an error now would report a finished copy as failed.
        drop(stage);
        // The atomic writer synced the stage directory and checked the
        // root before this rename committed; do both for the directory
        // that holds the destination name.
        let dir = self.dir();
        match to_rel.parent().filter(|p| !p.as_os_str().is_empty()) {
            Some(parent) => fs_ops::sync_dir_handle(
                &dir.open_dir(parent)
                    .map_err(|error| map_cap_err(error, to_rel))?,
            )?,
            None => fs_ops::sync_dir_handle(&dir)?,
        }
        self.ensure_root_available()
    }

    /// Reserve a fresh stage directory beside `to_rel` for a copy in flight,
    /// creating the destination's parents first, and return the guard that
    /// removes it unless it is published. Beside it, so the publishing
    /// rename never crosses filesystems; after a root check, so nothing is
    /// created inside a root that was renamed or unlinked away. The
    /// stage lives in the watched tree even when the copy is refused, so
    /// its create and remove events can reach the watcher.
    pub(crate) fn create_copy_stage(
        &self,
        to_rel: &std::path::Path,
        to_canon: &str,
    ) -> Result<CopyStage<'_>> {
        self.ensure_root_available()?;
        let name = self.temp_sibling_name(to_canon)?;
        let rel = self.rel(&name)?;
        if let Some(parent) = to_rel.parent().filter(|p| !p.as_os_str().is_empty()) {
            self.dir().create_dir_all(parent)?;
        }
        self.dir().create_dir(&rel)?;
        Ok(CopyStage {
            fs: self,
            name,
            rel,
            armed: true,
        })
    }

    /// Publish a finished copy at `to_rel` with a rename that refuses an
    /// existing destination, so a name taken after the absence check is kept
    /// and the copy is `PathAlreadyExists` for `to`.
    pub(crate) fn publish_copy(
        &self,
        staged: &std::path::Path,
        to_rel: &std::path::Path,
        to: &str,
    ) -> Result<()> {
        #[cfg(test)]
        copy_window::open();
        match self.rename_no_replace(staged, to_rel) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                Err(ChanError::PathAlreadyExists(to.to_string()))
            }
            Err(error) => Err(ChanError::from(error)),
        }
    }

    /// Refuse directory destinations whose physical ancestry contains the
    /// source. Run before creating parents or a copy stage. External path
    /// replacements between this check and the mutation remain a race.
    pub(crate) fn ensure_destination_outside_source(&self, from: &str, to: &str) -> Result<()> {
        use std::path::Path;

        let from_rel = self.rel(from)?;
        let to_rel = self.rel(to)?;
        let from_text = fs_ops::rel_path_text(&from_rel);
        let to_text = fs_ops::rel_path_text(&to_rel);
        if descends_into(&from_text, &to_text) {
            return Err(ChanError::DestinationInsideSource(to_text));
        }
        let dir = self.dir();
        let source = dir.symlink_metadata(&from_rel).map_err(ChanError::from)?;
        if !source.is_dir() {
            return Ok(());
        }
        let mut ancestor = to_rel.parent().unwrap_or(Path::new(""));
        let canonical = loop {
            let path = if ancestor.as_os_str().is_empty() {
                Path::new(".")
            } else {
                ancestor
            };
            match dir.canonicalize(path) {
                Ok(path) => break path,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    let Some(parent) = ancestor.parent() else {
                        return Err(map_cap_err(error, ancestor));
                    };
                    ancestor = parent;
                }
                Err(error) => return Err(map_cap_err(error, ancestor)),
            }
        };
        #[cfg(unix)]
        {
            use cap_std::fs::MetadataExt;
            // Canonical paths are sandboxed and root-relative. Checking every
            // physical prefix also catches aliases to descendants of source.
            for ancestor in canonical.ancestors() {
                let metadata = if ancestor.as_os_str().is_empty() {
                    dir.dir_metadata()
                } else {
                    dir.metadata(ancestor)
                }
                .map_err(|error| map_cap_err(error, ancestor))?;
                if source.dev() == metadata.dev() && source.ino() == metadata.ino() {
                    return Err(ChanError::DestinationInsideSource(to_text));
                }
            }
        }
        #[cfg(not(unix))]
        {
            // Native canonicalization normalizes case; cap-std preserves the
            // input casing. The capability check above validates the sandbox.
            let source = self.root_path.join(&from_rel).canonicalize()?;
            let destination = self.root_path.join(canonical).canonicalize()?;
            if destination.starts_with(source) {
                return Err(ChanError::DestinationInsideSource(to_text));
            }
        }
        Ok(())
    }

    fn ensure_copy_destination_absent(&self, to: &str, rel: &std::path::Path) -> Result<()> {
        match self.dir().symlink_metadata(rel) {
            Ok(_) => Err(ChanError::PathAlreadyExists(to.to_string())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(map_cap_err(error, rel)),
        }
    }

    /// Verify each copy source under `rel` is a readable regular file or directory before any mutation starts, so a failure cannot strand a half-copied destination. Reserved write temporaries are not sources.
    pub(crate) fn preflight_tree(&self, rel: &str, skip_control_dirs: bool) -> Result<()> {
        let (dir, rel_path) = self.resolve_io(rel)?;
        let meta = dir.symlink_metadata(&rel_path).map_err(ChanError::from)?;
        let ft = meta.file_type();
        if ft.is_symlink() || !(ft.is_file() || ft.is_dir()) {
            return Err(ChanError::SpecialFile {
                kind: describe_cap_file_kind(&ft).to_string(),
                path: rel_path,
            });
        }
        if ft.is_file() {
            dir.open(&rel_path)
                .map_err(|e| ChanError::io_with_context(e, format!("unreadable source {rel}")))?;
            return Ok(());
        }
        for entry in dir.read_dir(&rel_path).map_err(|e| {
            ChanError::io_with_context(e, format!("unreadable source directory {rel}"))
        })? {
            let entry = entry.map_err(ChanError::from)?;
            let name = entry.file_name();
            if fs_ops::is_atomic_write_temp_name(&name.to_string_lossy()) {
                continue;
            }
            let Some(name) = name.to_str().map(str::to_owned) else {
                return Err(ChanError::Io(format!(
                    "source tree under {rel} contains a non-UTF-8 name"
                )));
            };
            if skip_control_dirs && matches!(name.as_str(), ".chan" | ".git" | ".hg") {
                continue;
            }
            self.preflight_tree(&format!("{rel}/{name}"), skip_control_dirs)?;
        }
        Ok(())
    }

    /// Remove the tree at `rel` (regular files and directories only; the
    /// preflight already refused everything else).
    pub(crate) fn remove_tree(&self, rel: &str) -> Result<()> {
        let (dir, rel_path) = self.resolve_io(rel)?;
        let meta = dir.symlink_metadata(&rel_path).map_err(ChanError::from)?;
        if meta.is_dir() {
            dir.remove_dir_all(&rel_path).map_err(ChanError::from)
        } else {
            dir.remove_file(&rel_path).map_err(ChanError::from)
        }
    }

    pub(crate) fn remove_tree_best_effort(&self, rel: &str) {
        if let Err(error) = self.remove_tree(rel) {
            tracing::warn!(rel, %error, "cleaning up temporary copy tree failed");
        }
    }

    /// A uniquely named sibling of `to` for the in-flight tree: same
    /// parent (so the final rename never crosses filesystems), dot-hidden,
    /// suffixed from a clock-plus-counter source and existence-checked so
    /// collisions are unlikely. Directory callers reserve it with create_dir.
    pub(crate) fn temp_sibling_name(&self, to: &str) -> Result<String> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        let (parent, leaf) = match to.rsplit_once('/') {
            Some((parent, leaf)) => (parent, leaf),
            None => ("", to),
        };
        for _ in 0..16 {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos() as u64)
                .unwrap_or(0);
            let seq = SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let name = format!(".{leaf}.chan-copy-{nanos:08x}{seq:04x}");
            let candidate = if parent.is_empty() {
                name
            } else {
                format!("{parent}/{name}")
            };
            let (dir, candidate_path) = self.resolve_io(&candidate)?;
            if dir.symlink_metadata(&candidate_path).is_err() {
                return Ok(candidate);
            }
        }
        Err(ChanError::Io(format!(
            "could not allocate a temporary sibling for {to}"
        )))
    }

    /// Copy one regular file from `from` to `to` (both root-relative)
    /// through the bounded reader and the bytes-mode atomic sink. The sink
    /// supplies the real binary budget, incremental UTF-8 validation for
    /// editable destinations, same-directory atomic commit, and temp cleanup
    /// for every source-read or sink failure; a source larger than the
    /// budget is refused before any chunk is written.
    pub(crate) fn copy_file_stream(&self, from: &str, to: &str) -> Result<()> {
        let mut reader = self.read_bytes_bounded(from)?;
        self.write_atomic_stream(to, AtomicWriteKind::Bytes, |sink| {
            if reader.stat().size > sink.limit() {
                return Err(ChanError::WriteTooLarge {
                    kind: "bytes",
                    size: reader.stat().size,
                    limit: sink.limit(),
                });
            }
            for chunk in reader.by_ref() {
                sink.write_chunk(&chunk?)?;
            }
            Ok(())
        })?;
        Ok(())
    }

    /// Copy one regular file from `src_rel` to `dst_rel` (both relative
    /// to `self.dir()`). `dst_canon` is the file's final workspace-rooted
    /// POSIX path: `dst_rel` is inside a copy stage, so the final path is what
    /// a non-UTF-8 refusal names.
    fn copy_one_file(
        &self,
        src_rel: &std::path::Path,
        dst_rel: &std::path::Path,
        dst_canon: &str,
    ) -> Result<()> {
        let src_str = src_rel
            .to_str()
            .ok_or_else(|| ChanError::Io("source contains a non-UTF-8 name".into()))?;
        let dst_str = dst_rel
            .to_str()
            .ok_or_else(|| ChanError::Io("destination contains a non-UTF-8 name".into()))?;
        self.copy_file_stream(src_str, dst_str)
            .map_err(|error| match error {
                ChanError::NonUtf8EditableText(_) => non_utf8_editable_text(dst_canon),
                error => error,
            })
    }

    /// Recursively copy the contents of directory `src_rel` into the already-created `dst_rel`. Skips control dirs and reserved write temporaries; refuses special files; recreates child directories before copying their files.
    fn copy_subtree(
        &self,
        src_rel: &std::path::Path,
        dst_rel: &std::path::Path,
        dst_canon: &str,
        created: &mut Vec<String>,
    ) -> Result<()> {
        let read = self.dir().read_dir(src_rel).map_err(ChanError::from)?;
        for entry in read {
            let entry = entry.map_err(ChanError::from)?;
            let name = entry.file_name();
            if fs_ops::is_atomic_write_temp_name(&name.to_string_lossy()) {
                continue;
            }
            let name_str = name.to_str().ok_or_else(|| {
                ChanError::Io(format!(
                    "source tree under {} contains a non-UTF-8 name",
                    src_rel.display()
                ))
            })?;
            // Skip VCS / app control dirs: never duplicate them.
            if matches!(name_str, ".chan" | ".git" | ".hg") {
                continue;
            }
            let ft = entry.file_type().map_err(ChanError::from)?;
            let child_src = src_rel.join(&name);
            let child_dst = dst_rel.join(&name);
            let child_dst_canon = format!("{dst_canon}/{name_str}");
            if ft.is_symlink() || !(ft.is_dir() || ft.is_file()) {
                return Err(ChanError::SpecialFile {
                    kind: describe_cap_file_kind(&ft).to_string(),
                    path: self.root_path.join(&child_src),
                });
            }
            if ft.is_dir() {
                self.dir()
                    .create_dir_all(&child_dst)
                    .map_err(ChanError::from)?;
                self.copy_subtree(&child_src, &child_dst, &child_dst_canon, created)?;
            } else {
                self.copy_one_file(&child_src, &child_dst, &child_dst_canon)?;
                created.push(child_dst_canon);
            }
        }
        Ok(())
    }

    /// Finder-style collision-free destination name for pasting `name`
    /// into `dest_dir`.
    pub(crate) fn resolve_free_name(&self, dest_dir: &str, name: &str) -> Result<String> {
        let base_dir = canonical_posix(dest_dir);
        let prefix = if base_dir.is_empty() {
            String::new()
        } else {
            format!("{base_dir}/")
        };
        let (stem, ext) = split_name_ext(name);
        let mut candidate = format!("{prefix}{name}");
        if !self.path_exists_any(&candidate) {
            return Ok(candidate);
        }
        // First collision uses " copy", then " copy 2", " copy 3", ...
        let mut n = 1u32;
        loop {
            let suffixed = if n == 1 {
                format!("{stem} copy{ext}")
            } else {
                format!("{stem} copy {n}{ext}")
            };
            candidate = format!("{prefix}{suffixed}");
            if !self.path_exists_any(&candidate) {
                return Ok(candidate);
            }
            n += 1;
            if n > 10_000 {
                return Err(ChanError::Io(format!(
                    "could not find a free name for {name} in {dest_dir}"
                )));
            }
        }
    }

    /// Existence check for collision resolution: true if a file OR
    /// directory (or any non-regular node) occupies `rel`.
    fn path_exists_any(&self, rel: &str) -> bool {
        let Ok(rel_path) = self.rel(rel) else {
            return false;
        };
        self.dir().symlink_metadata(&rel_path).is_ok()
    }
}

/// What `RootedFs::preflight_rename` found at a rename's destination.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RenameDestination {
    /// Nothing: the commit must refuse whatever appears there meanwhile.
    Absent,
    /// The source itself: the same path, a case-only spelling of it, or on
    /// Unix a hard link to it (identity is device and inode there);
    /// `directory` says whether the source is a directory.
    Source { directory: bool },
}

/// A copy's stage directory beside its destination. Dropping it removes the
/// stage, best effort and logged on failure, unless it was published or
/// discarded, so a copy that unwinds between creating the stage and
/// publishing it strands nothing.
pub(crate) struct CopyStage<'a> {
    fs: &'a RootedFs,
    name: String,
    rel: std::path::PathBuf,
    armed: bool,
}

impl CopyStage<'_> {
    /// The stage's root-relative name.
    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    /// The stage's validated root-relative path.
    pub(crate) fn rel(&self) -> &std::path::Path {
        &self.rel
    }

    /// The stage itself became the destination; nothing is left to remove.
    pub(crate) fn published(mut self) {
        self.armed = false;
    }

    /// Remove the stage of a copy that failed and return the error to report,
    /// with any cleanup failure folded into it, so a failed copy that leaves
    /// its stage behind says so.
    pub(crate) fn discard(mut self, error: ChanError) -> ChanError {
        self.armed = false;
        let stage = &self.name;
        let Err(cleanup) = self.fs.remove_tree(stage) else {
            return error;
        };
        let message = format!("{error}; failed to remove temporary copy {stage}: {cleanup}");
        if matches!(error, ChanError::NotFound(_)) || matches!(cleanup, ChanError::NotFound(_)) {
            ChanError::NotFound(message)
        } else {
            ChanError::Io(message)
        }
    }
}

impl Drop for CopyStage<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.fs.remove_tree_best_effort(&self.name);
        }
    }
}

/// SHA-256 of a text file's content as a load delivers it.
///
/// A text read (`read_text_with_stat` and its chunked form, on
/// [`crate::Workspace`] and [`crate::MiniWorkspace`]) validates UTF-8 and
/// changes nothing, so the bytes of the text it returns are the bytes of the
/// file. A conditional write that carries the hash of what its writer loaded
/// compares it with this over the file's current text: the two differ exactly
/// when the file no longer holds the bytes that writer loaded, whatever its
/// mtime says.
pub fn loaded_text_sha256(text: &str) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(text.as_bytes()).into()
}

/// A write staged by
/// [`Workspace::stage_atomic_stream`](crate::Workspace::stage_atomic_stream):
/// its body is in a temporary beside its target, and nothing is published
/// until [`Workspace::commit_staged`](crate::Workspace::commit_staged) takes
/// it, which publishes it only while the target's folder is the one it was
/// staged in. Dropping it removes the temporary, which asks the workspace's
/// filesystem, so a caller on an async runtime drops it where it may block.
pub struct StagedWrite {
    rel: String,
    stream: fs_ops::StagedStream,
}

impl std::fmt::Debug for StagedWrite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StagedWrite")
            .field("rel", &self.rel)
            .finish_non_exhaustive()
    }
}

/// The refusal for non-UTF-8 bytes bound for the editable text file `rel`.
fn non_utf8_editable_text(rel: &str) -> ChanError {
    ChanError::NonUtf8EditableText(format!(
        "refusing to write non-UTF-8 bytes to editable text file: {rel}"
    ))
}

fn emit_valid_utf8_chunks<F>(rel: &str, pending: &mut Vec<u8>, on_event: &mut F) -> Result<bool>
where
    F: FnMut(TextReadEvent<'_>) -> bool,
{
    if pending.is_empty() {
        return Ok(true);
    }
    match std::str::from_utf8(pending) {
        Ok(s) => {
            let keep_going = s.is_empty() || on_event(TextReadEvent::Chunk(s));
            pending.clear();
            Ok(keep_going)
        }
        Err(e) => {
            if e.error_len().is_some() {
                return Err(ChanError::Io(format!(
                    "invalid UTF-8 in editable text file: {rel}"
                )));
            }
            let valid_up_to = e.valid_up_to();
            if valid_up_to > 0 {
                let keep_going = {
                    let valid = std::str::from_utf8(&pending[..valid_up_to]).map_err(|e| {
                        ChanError::Io(format!("invalid UTF-8 in editable text file: {rel}: {e}"))
                    })?;
                    on_event(TextReadEvent::Chunk(valid))
                };
                if !keep_going {
                    return Ok(false);
                }
                pending.drain(..valid_up_to);
            }
            if pending.len() > 4 {
                return Err(ChanError::Io(format!(
                    "invalid UTF-8 in editable text file: {rel}"
                )));
            }
            Ok(true)
        }
    }
}

/// cap-std variant of `mtime_secs` for `cap_std::fs::Metadata`.
fn mtime_secs_cap(meta: &cap_std::fs::Metadata) -> Option<i64> {
    meta.modified()
        .ok()
        .map(|t| t.into_std())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
}

/// cap-std variant of `mtime_ns` for `cap_std::fs::Metadata`.
fn mtime_ns_cap(meta: &cap_std::fs::Metadata) -> Option<i64> {
    meta.modified()
        .ok()
        .map(|t| t.into_std())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|d| i64::try_from(d.as_nanos()).ok())
}

/// The change time of an open file, `meta` being its handle's stat: the
/// inode's `ctime` with its nanoseconds on Unix, the handle's `ChangeTime`
/// on Windows. The system moves it on every change to the file's data or
/// attributes, a modification time set back included; on Unix no call sets
/// it back. Compared only for equality. `None` where the platform, or on
/// Windows the handle, reports none.
fn change_time_cap(file: &cap_std::fs::File, meta: &cap_std::fs::Metadata) -> Option<(i64, i64)> {
    #[cfg(unix)]
    {
        use cap_std::fs::MetadataExt as _;
        let _ = file;
        Some((meta.ctime(), meta.ctime_nsec()))
    }
    #[cfg(windows)]
    {
        let _ = meta;
        windows_change_time(file).ok().map(|ticks| (ticks, 0))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (file, meta);
        None
    }
}

/// Whether an open file still has a name, `meta` being its handle's stat:
/// on Unix a link count above zero; on Windows a file not marked for
/// deletion whose standard information counts a link. A file this cannot
/// tell about counts as linked.
fn still_linked(file: &cap_std::fs::File, meta: &cap_std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use cap_std::fs::MetadataExt as _;
        let _ = file;
        meta.nlink() > 0
    }
    #[cfg(windows)]
    {
        let _ = meta;
        windows_still_linked(file).unwrap_or(true)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (file, meta);
        true
    }
}

/// Whether an open file is neither marked for deletion nor without links,
/// from its standard information.
#[cfg(windows)]
fn windows_still_linked(file: &cap_std::fs::File) -> std::io::Result<bool> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileStandardInfo, GetFileInformationByHandleEx, FILE_STANDARD_INFO,
    };

    // SAFETY: an all-zero `FILE_STANDARD_INFO` is a valid value of the
    // plain-data struct the call fills.
    let mut info: FILE_STANDARD_INFO = unsafe { std::mem::zeroed() };
    // SAFETY: the handle stays open for the borrow of `file`, and `info` is
    // writable for the size passed.
    let filled = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileStandardInfo,
            (&mut info as *mut FILE_STANDARD_INFO).cast(),
            std::mem::size_of::<FILE_STANDARD_INFO>() as u32,
        )
    };
    if filled == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(info.DeletePending == 0 && info.NumberOfLinks > 0)
}

/// The `ChangeTime` of an open file's basic information, in 100 ns ticks.
#[cfg(windows)]
fn windows_change_time(file: &cap_std::fs::File) -> std::io::Result<i64> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileBasicInfo, GetFileInformationByHandleEx, FILE_BASIC_INFO,
    };

    // SAFETY: an all-zero `FILE_BASIC_INFO` is a valid value of the
    // plain-data struct the call fills.
    let mut info: FILE_BASIC_INFO = unsafe { std::mem::zeroed() };
    // SAFETY: the handle stays open for the borrow of `file`, and `info` is
    // writable for the size passed.
    let filled = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileBasicInfo,
            (&mut info as *mut FILE_BASIC_INFO).cast(),
            std::mem::size_of::<FILE_BASIC_INFO>() as u32,
        )
    };
    if filled == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(info.ChangeTime)
}

/// A test's fault in the listings of one directory: while its guard lives,
/// every entry a one-level listing of that directory reads is an entry
/// error, or has a type that cannot be read, the shapes a filesystem that
/// fails one entry gives. Keyed by the directory as the core's root path and
/// the listed path spell it.
///
/// Compiled for this crate's tests and for downstream test builds that
/// enable `test-hooks`.
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub mod list_entry_faults {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex, PoisonError};

    /// How the entries of a faulted directory fail.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Fault {
        /// The entry itself is an error.
        Entry,
        /// The entry reads, its type does not.
        Type,
    }

    static FAILING: LazyLock<Mutex<HashMap<PathBuf, Fault>>> = LazyLock::new(Default::default);

    /// Removes its fault when dropped.
    pub struct EntryFault(PathBuf);

    impl Drop for EntryFault {
        fn drop(&mut self) {
            FAILING
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&self.0);
        }
    }

    /// Fail every entry the listings of `dir` read, as `fault` says, until
    /// the guard drops.
    pub fn fail(dir: &Path, fault: Fault) -> EntryFault {
        FAILING
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(dir.to_path_buf(), fault);
        EntryFault(dir.to_path_buf())
    }

    /// Fail every entry the listings of `dir` read until the guard drops.
    pub fn fail_entries_of(dir: &Path) -> EntryFault {
        fail(dir, Fault::Entry)
    }

    pub(crate) fn failing(dir: &Path) -> Option<Fault> {
        FAILING
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(dir)
            .copied()
    }
}

pub(crate) fn file_stat_from_cap(meta: &cap_std::fs::Metadata) -> FileStat {
    FileStat {
        size: if meta.is_dir() { 0 } else { meta.len() },
        mtime: mtime_secs_cap(meta),
        mtime_ns: mtime_ns_cap(meta),
        is_dir: meta.is_dir(),
    }
}

/// The stat of a write's target at `rel_path`, from its `lstat`: a writable
/// regular file, or the refusal of a special file or a read-only one.
fn writable_target_stat(
    metadata: &cap_std::fs::Metadata,
    rel_path: &std::path::Path,
) -> Result<FileStat> {
    let file_type = metadata.file_type();
    if !file_type.is_file() || file_type.is_symlink() {
        return Err(ChanError::SpecialFile {
            kind: describe_cap_file_kind(&file_type).to_string(),
            path: rel_path.to_path_buf(),
        });
    }
    if metadata.permissions().readonly() {
        return Err(ChanError::Io(format!(
            "path is read-only: {}",
            rel_path.display()
        )));
    }
    Ok(file_stat_from_cap(metadata))
}

pub(crate) fn path_kind_cap(ft: &cap_std::fs::FileType) -> fs_ops::PathKind {
    if ft.is_dir() {
        return fs_ops::PathKind::Directory;
    }
    if ft.is_symlink() {
        return fs_ops::PathKind::Symlink;
    }
    if ft.is_file() {
        return fs_ops::PathKind::RegularFile;
    }
    #[cfg(unix)]
    {
        use cap_std::fs::FileTypeExt;
        if ft.is_fifo() {
            return fs_ops::PathKind::Fifo;
        }
        if ft.is_socket() {
            return fs_ops::PathKind::Socket;
        }
        if ft.is_block_device() {
            return fs_ops::PathKind::BlockDevice;
        }
        if ft.is_char_device() {
            return fs_ops::PathKind::CharDevice;
        }
    }
    fs_ops::PathKind::Other
}

/// Human-readable name for a cap-std `FileType`. Mirrors
/// `fs_ops::describe_file_kind`. cap-std exposes the same is_*
/// predicates plus the unix-only fifo/socket/char/block via
/// `FileTypeExt`.
pub(crate) fn describe_cap_file_kind(ft: &cap_std::fs::FileType) -> &'static str {
    if ft.is_dir() {
        return "directory";
    }
    if ft.is_symlink() {
        return "symlink";
    }
    if ft.is_file() {
        return "regular";
    }
    #[cfg(unix)]
    {
        use cap_std::fs::FileTypeExt;
        if ft.is_fifo() {
            return "fifo";
        }
        if ft.is_socket() {
            return "socket";
        }
        if ft.is_char_device() {
            return "char_device";
        }
        if ft.is_block_device() {
            return "block_device";
        }
    }
    "unknown"
}

/// cap-std equivalent of `fs_ops::ensure_regular_file`. Lstat
/// through the sandboxed `Dir`; refuse anything that isn't a real
/// regular file (symlink / FIFO / socket / device / directory).
pub(crate) fn ensure_regular_file_in(dir: &cap_std::fs::Dir, rel: &std::path::Path) -> Result<()> {
    let meta = dir.symlink_metadata(rel).map_err(|e| map_cap_err(e, rel))?;
    let ft = meta.file_type();
    if ft.is_file() && !ft.is_symlink() {
        return Ok(());
    }
    Err(ChanError::SpecialFile {
        kind: describe_cap_file_kind(&ft).to_string(),
        path: rel.to_path_buf(),
    })
}

/// Canonicalize a workspace-relative POSIX path for use as a mapping key.
/// Strips a leading `./` and a trailing `/`; leaves an empty string
/// for the workspace root. We intentionally do NOT collapse `..` here;
/// the rename API rejects those upstream via the cap-std sandbox.
pub(crate) fn canonical_posix(p: &str) -> String {
    let s = p.strip_prefix("./").unwrap_or(p);
    s.trim_end_matches('/').to_string()
}

/// Whether `to` sits strictly inside `from`. Both facades create the
/// destination before they read the source, so a destination inside the
/// source is enumerated as one of its own entries and recurses without
/// bound. Refused up front in preference to relying on the rename lane's
/// `EINVAL`, which neither the cross-device fallback nor either copy lane
/// reaches. `to == from` is deliberately not this rule's business: it
/// terminates on its own and the existing already-exists refusal names it
/// more accurately.
///
/// Both arguments must already be canonical, root-relative POSIX paths:
/// `wire_rel` output on the tree lane, `fs_ops::rel_path_text(rel(..))`
/// output on the workspace one.
pub(crate) fn descends_into(from: &str, to: &str) -> bool {
    to.strip_prefix(from)
        .is_some_and(|rest| rest.starts_with('/'))
}

/// Split a basename into `(stem, ext)` where `ext` includes the leading
/// dot, for collision-suffix insertion ("foo.md" -> ("foo", ".md") so a
/// collision becomes "foo copy.md"). A dotfile with no other extension
/// ("`.gitignore`") or a name with no dot keeps the whole name as stem
/// and an empty ext, so the suffix appends at the end ("`.gitignore`" ->
/// "`.gitignore copy`"). A trailing dot is treated as part of the stem.
pub(crate) fn split_name_ext(name: &str) -> (String, String) {
    match name.rfind('.') {
        // A leading dot at index 0 is a dotfile prefix, not an ext.
        Some(idx) if idx > 0 && idx < name.len() - 1 => {
            (name[..idx].to_string(), name[idx..].to_string())
        }
        _ => (name.to_string(), String::new()),
    }
}

#[cfg(test)]
mod loaded_text_tests {
    use super::*;

    fn hex(hash: [u8; 32]) -> String {
        hash.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    #[test]
    fn loaded_text_sha256_is_the_sha256_of_the_texts_utf8_bytes() {
        assert_eq!(
            hex(loaded_text_sha256("")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex(loaded_text_sha256("loaded")),
            "2cab953f2b3607b36259abeb3703329d6b301b31277402ebf9f2b3b93e31dd53"
        );
    }

    /// A read that ever stripped a byte-order mark or folded a line ending
    /// would hand a writer a text that hashes unlike its file, and every
    /// conditional save of that file would conflict.
    #[test]
    fn a_text_read_hashes_as_the_files_bytes_on_disk() {
        use sha2::{Digest, Sha256};
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
        let bytes = "\u{feff}one\r\ntwo\rthree\n\u{e9}\n".as_bytes();
        std::fs::write(root.path().join("note.md"), bytes).unwrap();
        let on_disk: [u8; 32] = Sha256::digest(bytes).into();

        let (text, _) = rooted.read_text_with_stat("note.md").unwrap();
        assert_eq!(loaded_text_sha256(&text), on_disk);

        let mut streamed = String::new();
        rooted
            .read_text_with_stat_chunked("note.md", 3, |event| {
                if let TextReadEvent::Chunk(chunk) = event {
                    streamed.push_str(chunk);
                }
                true
            })
            .unwrap();
        assert_eq!(loaded_text_sha256(&streamed), on_disk);
    }

    /// When a test changes the file a chunked read reads.
    #[derive(Clone, Copy)]
    enum Changed {
        /// Once the read has said its meta, before any chunk.
        AfterMeta,
        /// Once the read has streamed its first chunk.
        AfterFirstChunk,
    }

    /// A chunked read of `note.md`, holding "important text", in chunks of
    /// four bytes, whose file `change` changes in place `when`: the text the
    /// read streamed, whether it said `done`, and whether it failed.
    fn read_changed_in_place(
        when: Changed,
        change: impl FnOnce(&std::path::Path),
    ) -> (String, bool, bool) {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
        let file = root.path().join("note.md");
        std::fs::write(&file, "important text").unwrap();
        let mut change = Some(change);
        let mut streamed = String::new();
        let mut done = false;
        let result = rooted.read_text_with_stat_chunked("note.md", 4, |event| {
            match event {
                TextReadEvent::Meta(_) => {
                    if matches!(when, Changed::AfterMeta) {
                        if let Some(change) = change.take() {
                            change(&file);
                        }
                    }
                }
                TextReadEvent::Chunk(chunk) => {
                    streamed.push_str(chunk);
                    if let Some(change) = change.take() {
                        change(&file);
                    }
                }
                TextReadEvent::Done => done = true,
            }
            true
        });
        (streamed, done, result.is_err())
    }

    /// A read never says `done` over fewer bytes than its meta announced: a
    /// file another program truncates in place after the meta ends the read
    /// early, and the read fails instead, so no reader takes the prefix for
    /// the whole file.
    #[test]
    fn a_chunked_read_of_a_file_truncated_after_its_meta_fails_rather_than_says_done() {
        let (streamed, done, failed) = read_changed_in_place(Changed::AfterMeta, |file| {
            std::fs::OpenOptions::new()
                .write(true)
                .open(file)
                .unwrap()
                .set_len(3)
                .unwrap();
        });
        assert_eq!(
            (done, failed),
            (false, true),
            "(said done, failed) over a truncated file; streamed {streamed:?}"
        );
    }

    /// A read never says `done` over a file written while it was read: one
    /// appended to after the meta is not the file the meta announced, and
    /// the read fails once it finds the handle's size or modification time
    /// moved, though no byte of what it read is wrong.
    #[test]
    fn a_chunked_read_of_a_file_appended_to_while_it_is_read_fails_rather_than_says_done() {
        let (streamed, done, failed) = read_changed_in_place(Changed::AfterMeta, |file| {
            use std::io::Write;
            std::fs::OpenOptions::new()
                .append(true)
                .open(file)
                .unwrap()
                .write_all(b" and more")
                .unwrap();
        });
        assert_eq!(
            (done, failed),
            (false, true),
            "(said done, failed) over a file appended to; streamed {streamed:?}"
        );
    }

    /// Nor over a file truncated and written again, larger, once the read
    /// has streamed a part of it: the read then holds the old file's first
    /// bytes and the new file's rest, a text no version of the file held,
    /// and fails rather than hand that over as the file.
    #[test]
    fn a_chunked_read_of_a_file_rewritten_larger_while_it_is_read_fails_rather_than_says_done() {
        let (streamed, done, failed) = read_changed_in_place(Changed::AfterFirstChunk, |file| {
            use std::io::Write;
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(file)
                .unwrap();
            file.write_all(b"a different, longer text").unwrap();
        });
        assert_eq!(
            (done, failed),
            (false, true),
            "(said done, failed) over a file rewritten larger mid-read; streamed {streamed:?}"
        );
    }

    /// Nor over a file written again in place at its own size, once the read
    /// has streamed a part of it: its size does not move, its modification
    /// time does. The file's time is set back before the read, so the
    /// rewrite's own time differs from it on a filesystem whose clock ticks
    /// coarser than the test runs.
    #[test]
    fn a_chunked_read_of_a_file_rewritten_at_its_size_while_it_is_read_fails_rather_than_says_done()
    {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
        let file = root.path().join("note.md");
        std::fs::write(&file, "important text").unwrap();
        let long_ago = std::time::UNIX_EPOCH + std::time::Duration::from_secs(946_684_800);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&file)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(long_ago))
            .unwrap();
        let mut rewrite = true;
        let mut streamed = String::new();
        let mut done = false;
        let result = rooted.read_text_with_stat_chunked("note.md", 4, |event| {
            match event {
                TextReadEvent::Meta(_) => {}
                TextReadEvent::Chunk(chunk) => {
                    streamed.push_str(chunk);
                    if std::mem::take(&mut rewrite) {
                        use std::io::Write;
                        std::fs::OpenOptions::new()
                            .write(true)
                            .open(&file)
                            .unwrap()
                            .write_all(b"IMPORTANT TEXT")
                            .unwrap();
                    }
                }
                TextReadEvent::Done => done = true,
            }
            true
        });
        assert_eq!(
            (done, result.is_err()),
            (false, true),
            "(said done, failed) over a file rewritten at its size mid-read; streamed \
             {streamed:?}"
        );
    }

    /// Nor over a file written again in place at its own size whose
    /// modification time is put back before the read ends, as a tool that
    /// restores times does: its size and its modification time are the
    /// meta's again, and its change time is not.
    #[test]
    fn a_chunked_read_of_a_file_rewritten_with_its_time_put_back_fails_rather_than_says_done() {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
        let file = root.path().join("note.md");
        std::fs::write(&file, "important text").unwrap();
        let modified = std::fs::metadata(&file).unwrap().modified().unwrap();
        let mut rewrite = true;
        let mut streamed = String::new();
        let mut done = false;
        let result = rooted.read_text_with_stat_chunked("note.md", 4, |event| {
            match event {
                TextReadEvent::Meta(_) => {}
                TextReadEvent::Chunk(chunk) => {
                    streamed.push_str(chunk);
                    if std::mem::take(&mut rewrite) {
                        use std::io::Write;
                        let mut handle =
                            std::fs::OpenOptions::new().write(true).open(&file).unwrap();
                        handle.write_all(b"IMPORTANT TEXT").unwrap();
                        handle
                            .set_times(std::fs::FileTimes::new().set_modified(modified))
                            .unwrap();
                    }
                }
                TextReadEvent::Done => done = true,
            }
            true
        });
        let after = std::fs::metadata(&file).unwrap();
        assert_eq!(
            (after.len(), after.modified().unwrap()),
            (14, modified),
            "fixture: the rewrite kept the size and put the time back"
        );
        assert_eq!(
            (done, result.is_err()),
            (false, true),
            "(said done, failed) over a file rewritten in place with its time put back; \
             streamed {streamed:?}"
        );
    }

    /// A file replaced by a rename while it is read reads whole: the handle
    /// holds the replaced file, which has no link left at the end, so the
    /// text it read to the end is a version the file held, though the last
    /// link's going moved its change time.
    #[cfg(unix)]
    #[test]
    fn a_chunked_read_of_a_file_renamed_over_while_it_is_read_reads_the_replaced_file_whole() {
        let (streamed, done, failed) = read_changed_in_place(Changed::AfterFirstChunk, |file| {
            let fresh = file.with_file_name("fresh.md");
            std::fs::write(&fresh, "another text").unwrap();
            std::fs::rename(&fresh, file).unwrap();
        });
        assert_eq!(
            (streamed.as_str(), done, failed),
            ("important text", true, false),
            "(streamed, said done, failed) over a file renamed over mid-read"
        );
    }

    /// A file written again in place with its time put back, whose name goes
    /// while another name still holds it, is still linked at the end: its
    /// change time decides, and the read fails.
    #[cfg(unix)]
    #[test]
    fn a_chunked_read_of_a_file_rewritten_while_another_name_holds_it_fails() {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
        let file = root.path().join("note.md");
        std::fs::write(&file, "important text").unwrap();
        std::fs::hard_link(&file, root.path().join("other.md")).unwrap();
        let modified = std::fs::metadata(&file).unwrap().modified().unwrap();
        let mut rewrite = true;
        let mut streamed = String::new();
        let mut done = false;
        let result = rooted.read_text_with_stat_chunked("note.md", 4, |event| {
            match event {
                TextReadEvent::Meta(_) => {}
                TextReadEvent::Chunk(chunk) => {
                    streamed.push_str(chunk);
                    if std::mem::take(&mut rewrite) {
                        use std::io::Write;
                        let mut handle =
                            std::fs::OpenOptions::new().write(true).open(&file).unwrap();
                        handle.write_all(b"IMPORTANT TEXT").unwrap();
                        handle
                            .set_times(std::fs::FileTimes::new().set_modified(modified))
                            .unwrap();
                        std::fs::remove_file(&file).unwrap();
                    }
                }
                TextReadEvent::Done => done = true,
            }
            true
        });
        let other = std::fs::metadata(root.path().join("other.md")).unwrap();
        assert_eq!(
            (other.len(), other.modified().unwrap()),
            (14, modified),
            "fixture: the rewrite kept the size and put the time back"
        );
        assert_eq!(
            (done, result.is_err()),
            (false, true),
            "(said done, failed) over a still-linked file rewritten in place; streamed \
             {streamed:?}"
        );
    }

    /// A kernel attribute file that reports more than it holds (sysfs reports
    /// 4096) reads short with its stat unchanged, and fails: no text is taken
    /// for the file when fewer bytes came than its size said.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_chunked_read_of_a_kernel_attribute_that_reports_more_than_it_holds_fails() {
        let attribute = [
            "/sys/kernel/uevent_seqnum",
            "/sys/power/state",
            "/sys/kernel/profiling",
        ]
        .iter()
        .map(std::path::Path::new)
        .find(|path| std::fs::metadata(path).is_ok_and(|meta| meta.len() == 4096))
        .expect("a sysfs attribute that reports 4096 bytes");
        let rooted = RootedFs::open(attribute.parent().unwrap().to_path_buf(), 1024).unwrap();
        let name = attribute.file_name().unwrap().to_str().unwrap();
        let mut size = None;
        let mut done = false;
        let result = rooted.read_text_with_stat_chunked(name, 64, |event| {
            match event {
                TextReadEvent::Meta(stat) => size = Some(stat.size),
                TextReadEvent::Chunk(_) => {}
                TextReadEvent::Done => done = true,
            }
            true
        });
        assert_eq!(
            (size, done, result.is_err()),
            (Some(4096), false, true),
            "(the size the meta announced, said done, failed) over {}: {result:?}",
            attribute.display()
        );
    }

    /// A kernel pseudo-file, which reports no size and holds text, and whose
    /// stat does not move while it is read: it loads whole.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_chunked_read_of_a_file_that_holds_more_than_its_size_reads_it_whole_and_says_done() {
        let root = std::path::PathBuf::from(format!("/proc/{}", std::process::id()));
        let rooted = RootedFs::open(root, 1024).unwrap();
        let mut size = None;
        let mut streamed = String::new();
        let mut done = false;
        let result = rooted.read_text_with_stat_chunked("status", 64, |event| {
            match event {
                TextReadEvent::Meta(stat) => size = Some(stat.size),
                TextReadEvent::Chunk(chunk) => streamed.push_str(chunk),
                TextReadEvent::Done => done = true,
            }
            true
        });
        assert_eq!(
            (size, done, result.is_err(), streamed.contains("Pid:")),
            (Some(0), true, false, true),
            "(the size the meta announced, said done, failed, read its text) over a pseudo-file: \
             {result:?}"
        );
    }
}

#[cfg(test)]
mod mutation_tests {
    use super::*;
    use std::fs;

    #[cfg(unix)]
    #[test]
    fn rename_refuses_destination_through_directory_symlink_alias() {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
        fs::create_dir(root.path().join("a")).unwrap();
        fs::write(root.path().join("a/note.txt"), "source").unwrap();
        std::os::unix::fs::symlink("a", root.path().join("link")).unwrap();
        let result = rooted.rename("a", "link/x/y");
        let stray = root.path().join("a/x").exists();
        assert!(
            matches!(&result, Err(ChanError::DestinationInsideSource(_))) && !stray,
            "rename={result:?}; stray source directory={stray}"
        );
        assert_eq!(
            fs::read_to_string(root.path().join("a/note.txt")).unwrap(),
            "source"
        );
    }

    #[cfg(unix)]
    #[test]
    fn rename_refuses_destination_through_symlink_to_source_descendant() {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
        fs::create_dir_all(root.path().join("a/sub")).unwrap();
        std::os::unix::fs::symlink("a/sub", root.path().join("link")).unwrap();
        let result = rooted.rename("a", "link/x/y");
        let stray = root.path().join("a/sub/x").exists();
        assert!(
            matches!(&result, Err(ChanError::DestinationInsideSource(_))) && !stray,
            "rename={result:?}; stray source directory={stray}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn copy_refuses_destination_through_directory_symlink_alias() {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
        fs::create_dir(root.path().join("a")).unwrap();
        fs::write(root.path().join("a/note.txt"), "source").unwrap();
        std::os::unix::fs::symlink("a", root.path().join("link")).unwrap();
        let result = rooted.copy("a", "link/x/y");
        let stray = root.path().join("a/x").exists();
        let entries: Vec<_> = fs::read_dir(root.path().join("a"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert!(
            matches!(&result, Err(ChanError::DestinationInsideSource(_))) && !stray,
            "copy={result:?}; stray source directory={stray}; source entries={entries:?}"
        );
        assert_eq!(entries, ["note.txt"]);
        assert_eq!(
            fs::read_dir(root.path()).unwrap().count(),
            2,
            "no copy stage remains"
        );
    }

    #[cfg(unix)]
    #[test]
    fn mutations_allow_destination_through_sibling_symlink_alias() {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
        fs::create_dir(root.path().join("a")).unwrap();
        fs::create_dir(root.path().join("b")).unwrap();
        fs::write(root.path().join("a/note.txt"), "source").unwrap();
        std::os::unix::fs::symlink("b", root.path().join("link")).unwrap();
        rooted.copy("a", "link/copied").unwrap();
        rooted.rename("a", "link/moved").unwrap();
        for rel in ["b/copied/note.txt", "b/moved/note.txt"] {
            assert_eq!(fs::read_to_string(root.path().join(rel)).unwrap(), "source");
        }
        assert!(!root.path().join("a").exists());
    }

    #[test]
    fn mutations_refuse_destination_through_case_alias() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("probe")).unwrap();
        if !root.path().join("PROBE").is_dir() {
            eprintln!("skipping case alias checks: filesystem is case-sensitive");
            return;
        }
        let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
        let renamed = rooted.rename("probe", "PROBE/x/y");
        let copied = rooted.copy("probe", "PROBE/z/y");
        assert!(
            matches!(&renamed, Err(ChanError::DestinationInsideSource(_)))
                && matches!(&copied, Err(ChanError::DestinationInsideSource(_)))
                && fs::read_dir(root.path().join("probe")).unwrap().count() == 0,
            "rename={renamed:?}; copy={copied:?}"
        );
    }

    #[test]
    fn directory_copy_cleans_stage_after_transfer_failure() {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 16).unwrap();
        let source = root.path().join("source");
        fs::create_dir(&source).unwrap();
        for name in ["a.bin", "b.bin", "c.bin"] {
            fs::write(source.join(name), "source bytes").unwrap();
        }
        // Choose the final enumerated child so earlier copies really land.
        let last = fs::read_dir(&source)
            .unwrap()
            .last()
            .unwrap()
            .unwrap()
            .path();
        fs::write(&last, [b'x'; 17]).unwrap();
        let result = rooted.copy("source", "target");
        let partial = fs::read_dir(root.path().join("target")).map(|entries| {
            entries
                .map(|entry| entry.unwrap().file_name())
                .collect::<Vec<_>>()
        });
        eprintln!("copy={result:?}; partial destination={partial:?}");
        assert!(matches!(result, Err(ChanError::WriteTooLarge { .. })));
        assert!(!root.path().join("target").exists());
        assert_eq!(
            fs::read_dir(root.path()).unwrap().count(),
            1,
            "no stage remains"
        );
        assert_eq!(fs::read(&last).unwrap(), [b'x'; 17]);
        assert_eq!(fs::read_dir(&source).unwrap().count(), 3);
    }

    #[cfg(unix)]
    #[test]
    fn directory_copy_preflights_non_utf8_names_and_symlinks() {
        use std::os::unix::{ffi::OsStrExt, fs::symlink};
        for non_utf8 in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
            let source = root.path().join("source");
            fs::create_dir(&source).unwrap();
            fs::write(source.join("a.md"), "note").unwrap();
            if non_utf8 {
                if let Err(error) = fs::write(
                    source.join(std::ffi::OsStr::from_bytes(b"bad\xff")),
                    "opaque",
                ) {
                    eprintln!(
                        "skipping non-UTF-8 case: filesystem refused the fixture name: {error}"
                    );
                    continue;
                }
            } else {
                symlink("a.md", source.join("link")).unwrap();
            }
            let result = rooted.copy("source", "target");
            eprintln!(
                "non_utf8={non_utf8}; copy={result:?}; target exists={}",
                root.path().join("target").exists()
            );
            assert!(result.is_err());
            if non_utf8 {
                assert!(result.unwrap_err().to_string().contains("non-UTF-8"));
            }
            assert!(!root.path().join("target").exists());
            assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
            assert_eq!(fs::read_to_string(source.join("a.md")).unwrap(), "note");
            assert_eq!(fs::read_dir(&source).unwrap().count(), 2);
        }
    }

    #[test]
    fn directory_copy_omits_atomic_write_temporaries() {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1 << 20).unwrap();
        fs::create_dir_all(root.path().join("source/nested")).unwrap();
        for name in [".CHAN-WRITE-user", ".chan-writer", ".hidden"] {
            fs::write(root.path().join("source").join(name), b"user").unwrap();
        }
        rooted
            .write_atomic_stream("source/nested/save.bin", AtomicWriteKind::Bytes, |sink| {
                sink.write_chunk(b"partial")?;
                let temporary = fs::read_dir(root.path().join("source/nested"))
                    .unwrap()
                    .next()
                    .unwrap()
                    .unwrap()
                    .file_name();
                assert!(fs_ops::is_atomic_write_temp_name(
                    &temporary.to_string_lossy()
                ));
                let stage = root.path().join("source").join(temporary);
                fs::create_dir(&stage).unwrap();
                fs::write(stage.join("partial.bin"), b"partial").unwrap();
                let copied = rooted.copy("source", "target").unwrap();
                let mut paths = copied.created;
                paths.sort();
                assert_eq!(
                    paths,
                    [
                        "target/.CHAN-WRITE-user",
                        "target/.chan-writer",
                        "target/.hidden"
                    ],
                    "copy must omit the live temporary and its reserved stage"
                );
                assert_eq!(fs::read_dir(root.path().join("target")).unwrap().count(), 4);
                assert_eq!(
                    fs::read_dir(root.path().join("target/nested"))
                        .unwrap()
                        .count(),
                    0
                );
                Ok(())
            })
            .unwrap();
        assert_eq!(
            fs::read(root.path().join("source/nested/save.bin")).unwrap(),
            b"partial"
        );
    }

    #[cfg(unix)]
    #[test]
    fn directory_copy_preflight_ignores_atomic_write_temporaries() {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
        fs::create_dir_all(root.path().join("source/nested")).unwrap();
        rooted
            .write_atomic_stream("source/nested/save.bin", AtomicWriteKind::Bytes, |sink| {
                sink.write_chunk(b"partial")?;
                let temporary = fs::read_dir(root.path().join("source/nested"))
                    .unwrap()
                    .next()
                    .unwrap()
                    .unwrap()
                    .file_name();
                assert!(fs_ops::is_atomic_write_temp_name(
                    &temporary.to_string_lossy()
                ));
                let stage = root.path().join("source").join(temporary);
                fs::create_dir(&stage).unwrap();
                std::os::unix::fs::symlink("absent", stage.join("link")).unwrap();
                for skip_control_dirs in [false, true] {
                    rooted
                        .preflight_tree("source", skip_control_dirs)
                        .expect("a reserved subtree is not a copy source");
                }
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn directory_copy_records_final_paths_and_skips_control_dirs() {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
        for dir in ["sub", ".chan", ".git", ".hg"] {
            let path = root.path().join("source").join(dir);
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("note.md"), "note").unwrap();
        }
        let copied = rooted.copy("source", "new/target").unwrap();
        assert_eq!(copied.created, ["new/target/sub/note.md"]);
        assert_eq!(
            fs::read_to_string(root.path().join(&copied.created[0])).unwrap(),
            "note"
        );
        assert_eq!(
            fs::read_dir(root.path().join("new/target"))
                .unwrap()
                .count(),
            1
        );
        assert_eq!(fs::read_dir(root.path().join("new")).unwrap().count(), 1);
    }

    #[test]
    fn rename_refuses_to_overwrite_existing_file() {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
        fs::write(root.path().join("a.md"), "source content").unwrap();
        fs::write(root.path().join("b.md"), "destination content").unwrap();
        let result = rooted.rename("a.md", "b.md");
        eprintln!(
            "rename={result:?}; source={:?}; destination={:?}",
            fs::read_to_string(root.path().join("a.md")),
            fs::read_to_string(root.path().join("b.md"))
        );
        assert!(matches!(result, Err(ChanError::PathAlreadyExists(path)) if path == "b.md"));
        assert_eq!(
            fs::read_to_string(root.path().join("a.md")).unwrap(),
            "source content"
        );
        assert_eq!(
            fs::read_to_string(root.path().join("b.md")).unwrap(),
            "destination content"
        );
    }

    #[test]
    fn rename_to_missing_and_case_only_paths_preserves_content() {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
        fs::write(root.path().join("notes.md"), "note").unwrap();
        rooted.rename("notes.md", "Notes.md").unwrap();
        assert_eq!(
            fs::read_to_string(root.path().join("Notes.md")).unwrap(),
            "note"
        );
        rooted.rename("Notes.md", "new/parent/note.md").unwrap();
        assert_eq!(
            fs::read_to_string(root.path().join("new/parent/note.md")).unwrap(),
            "note"
        );
        assert!(!root.path().join("Notes.md").exists());
    }

    #[cfg(unix)]
    #[test]
    fn rename_allows_same_file_hard_link() {
        use std::os::unix::fs::MetadataExt;

        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
        fs::write(root.path().join("notes.md"), "note").unwrap();
        fs::hard_link(root.path().join("notes.md"), root.path().join("alias.md")).unwrap();
        let original = fs::metadata(root.path().join("notes.md")).unwrap();
        let identity = (original.dev(), original.ino());
        rooted.rename("notes.md", "alias.md").unwrap();
        let destination = root.path().join("alias.md");
        assert_eq!(fs::read_to_string(&destination).unwrap(), "note");
        let metadata = fs::metadata(&destination).unwrap();
        assert_eq!((metadata.dev(), metadata.ino()), identity);
        // Case-insensitive macOS filesystems may remove the source name.
        match fs::metadata(root.path().join("notes.md")) {
            Ok(metadata) => assert_eq!((metadata.dev(), metadata.ino()), identity),
            Err(error) => assert_eq!(error.kind(), std::io::ErrorKind::NotFound),
        }
    }

    #[test]
    fn rename_refuses_existing_directory() {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
        fs::write(root.path().join("a.md"), "note").unwrap();
        fs::create_dir(root.path().join("target")).unwrap();
        assert!(rooted.rename("a.md", "target").is_err());
        assert_eq!(
            fs::read_to_string(root.path().join("a.md")).unwrap(),
            "note"
        );
        assert!(root.path().join("target").is_dir());
    }

    fn copy_stages(dir: &std::path::Path) -> Vec<String> {
        fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains("chan-copy"))
            .collect()
    }

    #[test]
    fn a_file_copy_keeps_a_file_created_inside_the_race_window() {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
        fs::write(root.path().join("mine.txt"), "mine").unwrap();
        let theirs = root.path().join("taken.txt");
        copy_window::set(move || fs::write(theirs, "theirs").unwrap());

        let result = rooted.copy("mine.txt", "taken.txt");
        eprintln!(
            "copy={result:?}; taken.txt={:?}",
            fs::read_to_string(root.path().join("taken.txt"))
        );

        assert!(
            matches!(result, Err(ChanError::PathAlreadyExists(ref path)) if path == "taken.txt"),
            "a destination created after the check must be a conflict: {result:?}"
        );
        assert_eq!(
            fs::read_to_string(root.path().join("taken.txt")).unwrap(),
            "theirs",
            "the file created inside the window survives"
        );
        assert_eq!(
            fs::read_to_string(root.path().join("mine.txt")).unwrap(),
            "mine"
        );
        assert_eq!(
            copy_stages(root.path()),
            Vec::<String>::new(),
            "no copy stage remains"
        );
    }

    #[test]
    fn a_directory_copy_keeps_an_empty_directory_created_inside_the_race_window() {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
        fs::create_dir(root.path().join("src")).unwrap();
        fs::write(root.path().join("src/inner.txt"), "inner").unwrap();
        let theirs = root.path().join("dst");
        // POSIX rename(2) replaces an empty destination directory, so this
        // is the directory form of the same clobber.
        copy_window::set(move || fs::create_dir(theirs).unwrap());

        let result = rooted.copy("src", "dst");
        eprintln!(
            "copy={result:?}; dst entries={:?}",
            fs::read_dir(root.path().join("dst")).map(|entries| entries
                .map(|entry| entry.unwrap().file_name())
                .collect::<Vec<_>>())
        );

        assert!(
            matches!(result, Err(ChanError::PathAlreadyExists(ref path)) if path == "dst"),
            "a destination created after the check must be a conflict: {result:?}"
        );
        assert!(
            root.path().join("dst").is_dir(),
            "the directory created inside the window survives"
        );
        assert!(
            !root.path().join("dst/inner.txt").exists(),
            "nothing is moved into it"
        );
        assert_eq!(
            fs::read_to_string(root.path().join("src/inner.txt")).unwrap(),
            "inner"
        );
        assert_eq!(
            copy_stages(root.path()),
            Vec::<String>::new(),
            "no copy stage remains"
        );
    }

    #[test]
    fn a_directory_copy_names_the_destination_in_a_utf8_refusal() {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
        fs::create_dir(root.path().join("src")).unwrap();
        fs::write(root.path().join("src/inner.md"), b"\xff\xfe not text").unwrap();

        let refused = rooted.copy("src", "dst");
        eprintln!("copy={refused:?}");

        assert!(
            matches!(&refused, Err(ChanError::NonUtf8EditableText(message))
                if message.ends_with(": dst/inner.md") && !message.contains("chan-copy")),
            "the refusal names the destination, not the stage: {refused:?}"
        );
        assert!(!root.path().join("dst").exists());
        assert_eq!(
            copy_stages(root.path()),
            Vec::<String>::new(),
            "no copy stage remains"
        );
    }

    #[test]
    fn a_rename_keeps_a_file_created_inside_the_race_window() {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
        fs::write(root.path().join("mine.md"), "mine").unwrap();
        let theirs = root.path().join("taken.md");
        rename_window::set(move || fs::write(theirs, "theirs").unwrap());

        let result = rooted.rename("mine.md", "taken.md");
        eprintln!(
            "rename={result:?}; taken.md={:?}; mine.md={:?}",
            fs::read_to_string(root.path().join("taken.md")),
            fs::read_to_string(root.path().join("mine.md"))
        );

        assert!(
            matches!(result, Err(ChanError::PathAlreadyExists(ref path)) if path == "taken.md"),
            "a destination created after the check must be a conflict: {result:?}"
        );
        assert_eq!(
            fs::read_to_string(root.path().join("taken.md")).unwrap(),
            "theirs",
            "the file created inside the window survives"
        );
        assert_eq!(
            fs::read_to_string(root.path().join("mine.md")).unwrap(),
            "mine",
            "the source stays where it was"
        );
    }

    #[test]
    fn a_rename_keeps_an_empty_directory_created_inside_the_race_window() {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
        fs::create_dir(root.path().join("src")).unwrap();
        fs::write(root.path().join("src/inner.md"), "inner").unwrap();
        let theirs = root.path().join("dst");
        // POSIX rename(2) replaces an empty destination directory, so this
        // is the directory form of the same clobber.
        rename_window::set(move || fs::create_dir(theirs).unwrap());

        let result = rooted.rename("src", "dst");
        eprintln!(
            "rename={result:?}; dst entries={:?}",
            fs::read_dir(root.path().join("dst")).map(|entries| entries
                .map(|entry| entry.unwrap().file_name())
                .collect::<Vec<_>>())
        );

        assert!(
            matches!(result, Err(ChanError::PathAlreadyExists(ref path)) if path == "dst"),
            "a destination created after the check must be a conflict: {result:?}"
        );
        assert!(
            root.path().join("src/inner.md").exists(),
            "the source stays where it was"
        );
        assert!(
            !root.path().join("dst/inner.md").exists(),
            "nothing is moved into the directory created inside the window"
        );
    }

    /// A panic between creating the stage and publishing it, which
    /// `run_blocking` surfaces as a `JoinError`, must not strand the stage
    /// beside the destination.
    #[test]
    fn a_copy_that_panics_before_publishing_leaves_no_stage() {
        let mut left_behind = Vec::new();
        for (from, to) in [("mine.txt", "copied.txt"), ("src", "dst")] {
            let root = tempfile::tempdir().unwrap();
            let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
            fs::write(root.path().join("mine.txt"), "mine").unwrap();
            fs::create_dir(root.path().join("src")).unwrap();
            fs::write(root.path().join("src/inner.txt"), "inner").unwrap();
            copy_window::set(|| panic!("copy interrupted inside the publish window"));

            let unwound =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| rooted.copy(from, to)));

            assert!(
                unwound.is_err(),
                "the hook panics inside the copy of {from}"
            );
            assert!(!root.path().join(to).exists());
            left_behind.extend(
                copy_stages(root.path())
                    .into_iter()
                    .map(|stage| format!("{from}: {stage}")),
            );
        }
        assert_eq!(
            left_behind,
            Vec::<String>::new(),
            "a copy that panicked left its stage behind"
        );
    }

    /// The atomic writer decides whether to validate UTF-8 from the path it
    /// writes, so a file copy must write under a name that classifies like
    /// its destination.
    #[test]
    fn a_file_copy_to_a_markdown_name_refuses_non_utf8_bytes() {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
        fs::write(root.path().join("blob.bin"), b"\xff\xfe not text").unwrap();
        fs::write(root.path().join("plain.bin"), "text").unwrap();

        let refused = rooted.copy("blob.bin", "note.md");
        eprintln!(
            "copy={refused:?}; note.md exists={}",
            root.path().join("note.md").exists()
        );

        assert!(
            matches!(refused, Err(ChanError::NonUtf8EditableText(_))),
            "a markdown destination must refuse non-UTF-8 bytes: {refused:?}"
        );
        let message = refused.unwrap_err().to_string();
        assert!(
            message.ends_with(": note.md") && !message.contains("chan-copy"),
            "the refusal names the destination, not the stage: {message}"
        );
        assert!(!root.path().join("note.md").exists());
        let copied = rooted.copy("plain.bin", "copied.md").unwrap();
        assert_eq!(copied.created, ["copied.md"]);
        assert_eq!(
            fs::read_to_string(root.path().join("copied.md")).unwrap(),
            "text"
        );
        assert_eq!(
            copy_stages(root.path()),
            Vec::<String>::new(),
            "no copy stage remains"
        );
    }
}

/// Test-only pause between a rename's destination check and the rename that
/// commits it. A test installs a closure here to create the destination inside
/// that window, which is the race a check-then-rename loses; the closure runs
/// once, on the thread that set it.
#[cfg(test)]
mod rename_window {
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

/// Test-only pause between a copy's last destination check and the rename
/// that publishes it. A test installs a closure here to create the
/// destination inside that window, which is the race a check-then-publish
/// loses; the closure runs once, on the thread that set it.
#[cfg(test)]
mod copy_window {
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

/// Test-only marker at the exclusive claim in `create_text_new`. A test
/// installs a closure here to learn whether a create reached the claim, which
/// is how it tells a preflight that refused first from one that ran after the
/// name was already taken; the closure runs once, on the thread that set it.
/// Unix-only, like the tests that use it: they rename an open root away,
/// which Windows refuses.
#[cfg(all(test, unix))]
mod create_claim {
    use std::cell::RefCell;

    type Hook = Box<dyn FnOnce()>;

    thread_local! {
        static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }

    pub(super) fn set(hook: impl FnOnce() + 'static) {
        HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    pub(super) fn reached() {
        if let Some(hook) = HOOK.with(|slot| slot.borrow_mut().take()) {
            hook();
        }
    }
}

#[cfg(all(test, unix))]
mod create_text_new_tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;

    fn entries(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut out: Vec<_> = std::fs::read_dir(dir)
            .expect("read dir")
            .map(|entry| entry.expect("entry").path())
            .collect();
        out.sort();
        out
    }

    #[test]
    fn a_root_renamed_away_is_missing_and_gains_nothing_at_the_old_path() {
        let parent = tempfile::tempdir().expect("tempdir");
        let root = parent.path().join("ws");
        std::fs::create_dir(&root).expect("create root");
        let fs = RootedFs::open(root.clone(), 1 << 20).expect("open rooted fs");
        let old = parent.path().join("ws-old");
        std::fs::rename(&root, &old).expect("rename root away");

        let result = fs.create_text_new("sub/new.md", "");
        assert!(
            matches!(result, Err(ChanError::WorkspaceRootMissing(_))),
            "a root renamed away must answer missing: {result:?}"
        );
        assert_eq!(
            entries(&old),
            Vec::<std::path::PathBuf>::new(),
            "nothing may be created at the root's old location"
        );
    }

    #[test]
    fn the_root_check_runs_before_the_name_is_claimed() {
        let parent = tempfile::tempdir().expect("tempdir");
        let root = parent.path().join("ws");
        std::fs::create_dir(&root).expect("create root");
        let fs = RootedFs::open(root.clone(), 1 << 20).expect("open rooted fs");
        std::fs::rename(&root, parent.path().join("ws-old")).expect("rename root away");
        let claimed = Rc::new(Cell::new(false));
        let flag = Rc::clone(&claimed);
        create_claim::set(move || flag.set(true));

        let result = fs.create_text_new("new.md", "content");
        assert!(
            matches!(result, Err(ChanError::WorkspaceRootMissing(_))),
            "{result:?}"
        );
        assert!(
            !claimed.get(),
            "the root check must refuse before the exclusive claim runs"
        );
    }

    #[test]
    fn a_parent_symlink_escaping_the_root_is_a_symlink_escape() {
        let root = tempfile::tempdir().expect("tempdir");
        let outside = tempfile::tempdir().expect("outside");
        std::os::unix::fs::symlink(outside.path(), root.path().join("link"))
            .expect("symlink out of the root");
        let fs = RootedFs::open(root.path().to_path_buf(), 1 << 20).expect("open rooted fs");

        let result = fs.create_text_new("link/new.md", "content");
        assert!(
            matches!(result, Err(ChanError::SymlinkEscape(_))),
            "a parent escaping the root must be a symlink escape: {result:?}"
        );
        assert_eq!(entries(outside.path()), Vec::<std::path::PathBuf>::new());
    }
}

#[cfg(test)]
mod root_availability_tests {
    use super::*;

    fn fs_at(root: &std::path::Path) -> RootedFs {
        RootedFs::open(root.to_path_buf(), 1 << 20).expect("open rooted fs")
    }

    #[cfg(unix)]
    #[test]
    fn transport_errnos_are_not_not_found() {
        // The whole point of the split: a dead network mount answers one of
        // these, and reading any of them as "the file is gone" is what told an
        // editor its file had been deleted while the mount was merely stalled.
        for errno in [
            libc::ENOTCONN,
            libc::ESTALE,
            libc::EIO,
            libc::EHOSTDOWN,
            libc::ETIMEDOUT,
        ] {
            let error = std::io::Error::from_raw_os_error(errno);
            assert!(
                is_transport_error(&error),
                "errno {errno} must be transport"
            );
            assert_ne!(error.kind(), std::io::ErrorKind::NotFound);
        }
        assert!(!is_transport_error(&std::io::Error::from_raw_os_error(
            libc::ENOENT
        )));
        assert!(!is_transport_error(&std::io::Error::from_raw_os_error(
            libc::EACCES
        )));
        #[cfg(target_os = "linux")]
        assert!(is_transport_error(&std::io::Error::from_raw_os_error(
            libc::EREMOTEIO
        )));
    }

    #[cfg(unix)]
    #[test]
    fn root_error_separates_absent_from_unreachable() {
        let path = std::path::Path::new("/nonexistent/root");
        assert!(matches!(
            root_error(path, &std::io::Error::from_raw_os_error(libc::ENOENT)),
            ChanError::WorkspaceRootMissing(_)
        ));
        assert!(matches!(
            root_error(path, &std::io::Error::from_raw_os_error(libc::ENOTCONN)),
            ChanError::RootUnavailable { .. }
        ));
        // Anything unclassified keeps its previous generic mapping rather than
        // silently joining either terminal bucket.
        assert!(matches!(
            root_error(path, &std::io::Error::from_raw_os_error(libc::EACCES)),
            ChanError::Io(_)
        ));
    }

    #[test]
    fn try_exists_reports_absence_as_a_value() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("there.md"), "x").expect("seed");
        let fs = fs_at(dir.path());
        assert!(fs.try_exists("there.md").expect("present"));
        assert!(!fs.try_exists("gone.md").expect("absent is a value"));
    }

    #[test]
    fn revalidate_is_a_no_op_on_a_healthy_unchanged_root() {
        let dir = tempfile::tempdir().expect("tempdir");
        let fs = fs_at(dir.path());
        assert!(
            !fs.revalidate().expect("healthy root"),
            "nothing to refresh"
        );
        fs.ensure_root_available().expect("root is available");
    }

    #[cfg(unix)]
    #[test]
    fn a_recreated_root_stays_terminal_and_is_never_adopted() {
        // WL-13/WL-14: a root that was deleted and remade is a DIFFERENT
        // directory. The remount adoption path must not launder it back into a
        // healthy workspace, so the inode change keeps it terminal.
        let parent = tempfile::tempdir().expect("tempdir");
        let root = parent.path().join("ws");
        std::fs::create_dir(&root).expect("create root");
        let fs = fs_at(&root);
        std::fs::remove_dir_all(&root).expect("remove root");
        std::fs::create_dir(&root).expect("recreate root");
        assert!(
            matches!(fs.revalidate(), Err(ChanError::WorkspaceRootMissing(_))),
            "a recreated root must not be adopted as a remount"
        );
        assert!(matches!(
            fs.ensure_root_available(),
            Err(ChanError::WorkspaceRootMissing(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn a_deleted_root_reports_missing_not_unreachable() {
        let parent = tempfile::tempdir().expect("tempdir");
        let root = parent.path().join("ws");
        std::fs::create_dir(&root).expect("create root");
        let fs = fs_at(&root);
        std::fs::remove_dir_all(&root).expect("remove root");
        assert!(matches!(
            fs.ensure_root_available(),
            Err(ChanError::WorkspaceRootMissing(_))
        ));
    }
}

#[cfg(test)]
mod listing_tests {
    use super::*;
    use std::fs;

    const WORKSPACE: ListPolicy = ListPolicy {
        hide_internal_top_level: true,
        skip_non_utf8: false,
    };
    const STANDALONE: ListPolicy = ListPolicy {
        hide_internal_top_level: false,
        skip_non_utf8: true,
    };

    fn names(rooted: &RootedFs, rel: &str, policy: ListPolicy) -> Vec<String> {
        let mut names: Vec<String> = rooted
            .list_with(rel, policy)
            .unwrap()
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        names.sort();
        names
    }

    /// A listing taken while a streamed write is still feeding its temporary
    /// (an upload in progress) shows the directory as it was, under both
    /// owners' policies, for a create and for a replace.
    #[test]
    fn a_listing_omits_an_in_flight_atomic_write_temporary() {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1 << 20).unwrap();
        fs::create_dir(root.path().join("sub")).unwrap();
        // Names beside the reserved prefix stay ordinary user content.
        fs::write(root.path().join("sub/.chan-note"), "user").unwrap();
        fs::write(root.path().join("sub/.chan-writer"), "user").unwrap();
        for (policy, before) in [
            (WORKSPACE, vec![".chan-note", ".chan-writer"]),
            (STANDALONE, vec![".chan-note", ".chan-writer", "upload.bin"]),
        ] {
            rooted
                .write_atomic_stream("sub/upload.bin", AtomicWriteKind::Bytes, |sink| {
                    sink.write_chunk(b"partial")?;
                    let on_disk: Vec<String> = fs::read_dir(root.path().join("sub"))
                        .unwrap()
                        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                        .collect();
                    assert!(
                        on_disk
                            .iter()
                            .any(|name| fs_ops::is_atomic_write_temp_name(name)),
                        "the write's temporary is on disk: {on_disk:?}"
                    );
                    assert_eq!(names(&rooted, "sub", policy), before);
                    Ok(())
                })
                .unwrap();
        }
        assert_eq!(
            names(&rooted, "sub", WORKSPACE),
            [".chan-note", ".chan-writer", "upload.bin"]
        );
    }
}
