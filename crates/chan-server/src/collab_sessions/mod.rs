use std::time::Instant;

use crate::disk_echo::content_hash;

/// What a conflict holds, hashed, as the disk side of a file gone from its
/// path.
pub(crate) const REMOVED_DISK_MARKER: &str = "\0chan:removed";
/// The start of what a conflict holds as the disk side of a file it could
/// not read ([`unreadable_disk_hash`]).
pub(crate) const UNREADABLE_DISK_MARKER: &str = "\0chan:unreadable";

/// What a conflict holds as the disk side of a file that `stat` describes
/// and whose read failed with `error`: the hash of a marker of the three, so
/// a file read again with another size, time or failure is another side.
pub(crate) fn unreadable_disk_hash(
    stat: &chan_workspace::FileStat,
    error: &dyn std::fmt::Display,
) -> u64 {
    content_hash(&format!(
        "{UNREADABLE_DISK_MARKER}:{}:{:?}:{error}",
        stat.size, stat.mtime_ns
    ))
}

/// A session's file as an overwrite's look found it ([`look_at_disk`]).
#[derive(Debug)]
pub(crate) struct DiskFound {
    /// The file's time, `None` for a gone file.
    pub(crate) mtime_ns: Option<i64>,
    /// What a conflict over the file as found holds as its disk side
    /// ([`SessionConflict::disk_version`]): the hash of its text as the
    /// session's kind takes it in, or of the marker of a file it could not
    /// read or of a gone file.
    pub(crate) hash: u64,
    /// The file's bytes, where the look could read them as text.
    pub(crate) text: Option<String>,
}

/// Look at the file at `path` as a session's reconcile takes it in, for an
/// overwrite to judge ([`ChosenOver::finds`]): its time, and the hash its
/// conflict would hold of it, its text hashed by `text_hash` (a document
/// session folds the line ends first). `None` where the disk cannot be
/// looked at. The stat and the read run on the blocking pool.
pub(crate) async fn look_at_disk(
    workspace: &std::sync::Arc<chan_workspace::Workspace>,
    path: &str,
    text_hash: fn(&str) -> u64,
) -> Option<DiskFound> {
    let (workspace, path) = (std::sync::Arc::clone(workspace), path.to_string());
    tokio::task::spawn_blocking(move || {
        let stat = match workspace.stat(&path) {
            Ok(stat) => stat,
            // `try_exists`, as the reconciler reads absence: an error is not
            // a gone file.
            Err(_) => {
                return match workspace.try_exists(&path) {
                    Ok(false) => Some(DiskFound {
                        mtime_ns: None,
                        hash: content_hash(REMOVED_DISK_MARKER),
                        text: None,
                    }),
                    _ => None,
                };
            }
        };
        Some(match workspace.read_text_with_stat(&path) {
            Ok((text, read)) => DiskFound {
                mtime_ns: read.mtime_ns,
                hash: text_hash(&text),
                text: Some(text),
            },
            Err(error) => DiskFound {
                mtime_ns: stat.mtime_ns,
                hash: unreadable_disk_hash(&stat, &error),
                text: None,
            },
        })
    })
    .await
    .ok()
    .flatten()
}

/// The guard of a session's `io_lock`, owned so that the blocking job of a
/// flush's file write can keep it until the session has taken in the write.
pub(crate) type IoGuard = tokio::sync::OwnedMutexGuard<()>;

/// What the blocking job of a flush's file write did, its part of the
/// session's bookkeeping done under the io lock it owned.
pub(crate) enum FlushWrite {
    /// The file holds the text, and the session took in the write: its token,
    /// its baseline and its echo, and its dirty mark cleared when no edit
    /// landed meanwhile.
    Written,
    /// The file changed since the session's token and nothing was written:
    /// the caller reconciles, and may write once more.
    Conflict { current_mtime_ns: Option<i64> },
    /// The write failed, or the stat after it did once the file held the text
    /// (`committed`); the failure was fanned to the session's attachments.
    Failed { committed: bool },
}

/// Whether the session path `path` is `at` or lies under it as a folder:
/// the sessions a move of `at` takes.
pub(crate) fn at_or_under(path: &str, at: &str) -> bool {
    path.strip_prefix(at)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

use crate::self_writes::LiveAuthority;

#[derive(Debug)]
pub(crate) enum SessionState {
    Clean,
    Dirty {
        since: Instant,
    },
    Observing {
        dirty_since: Option<Instant>,
        observation: DiskObservation,
    },
    Conflicted(SessionConflict),
    Removed,
}

#[derive(Debug)]
pub(crate) enum DiskObservation {
    Content {
        hash: u64,
        mtime_ns: Option<i64>,
        seen: Instant,
    },
    Removal {
        seen: Instant,
    },
}

#[derive(Debug)]
pub(crate) struct DurableBaseline {
    pub(crate) content: String,
    pub(crate) content_hash: u64,
    pub(crate) mtime_ns: Option<i64>,
    pub(crate) authority_version: u64,
    /// Whether `content` is byte-for-byte what the file holds, rather
    /// than a canonical rendering of it. A scene baseline is a
    /// re-serialised scene and a document baseline is newline
    /// normalised, so neither is safe to compare against raw disk
    /// bytes unless it happens to match. Only a verbatim baseline can
    /// answer "is the disk still what we last saw", which is what
    /// lets the CAS verify a matching mtime instead of trusting it.
    pub(crate) verbatim: bool,
}

#[derive(Debug)]
pub(crate) struct SessionConflict {
    pub(crate) id: String,
    pub(crate) baseline_version: u64,
    pub(crate) disk_version: u64,
    pub(crate) authority_version: u64,
    pub(crate) disk_mtime_ns: Option<i64>,
    /// An uncorroborated disk observation diverging from the retained
    /// disk side. The retained side refreshes only after the
    /// observation holds unchanged for the corroboration window,
    /// mirroring the dirty-session fold-in guard, so a lying read can
    /// never swap the side a user is about to resolve to.
    pub(crate) pending: Option<ConflictObservation>,
}

impl SessionConflict {
    /// The name of the disk side this conflict holds, which every answer
    /// that names the side's time names beside it and an overwrite names
    /// back: 16 hexadecimal digits of a hash of the hash the conflict holds
    /// of the side's bytes (`disk_version`) and of its time. It moves
    /// whenever the bytes or the time do, so an overwrite that names the
    /// side its page was shown names the bytes the page was shown, which a
    /// time alone does not once another program kept the file's time over
    /// other bytes. It is derived from the side each time it is named,
    /// never kept, so no path that changes the side can leave it behind.
    pub(crate) fn disk_side(&self) -> String {
        let time = self
            .disk_mtime_ns
            .map_or_else(|| "gone".to_string(), |ns| ns.to_string());
        format!(
            "{:016x}",
            content_hash(&format!("{:016x}:{time}", self.disk_version))
        )
    }
}

#[derive(Debug)]
pub(crate) struct ConflictObservation {
    pub(crate) hash: u64,
    pub(crate) mtime_ns: Option<i64>,
    pub(crate) seen: Instant,
}

/// What the open-time load of a recovery record turned into that the
/// person has to be told: unsaved text from before a restart that now
/// conflicts with the file, that was kept as a draft because its file is
/// gone, or that is in a record this reader cannot use.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RecoveryNotice {
    /// The path's session holds the recovered text and the file's, for the
    /// person to resolve.
    Conflict { path: String },
    /// The recovered text of `path` is the draft `draft`, whose lifetime id
    /// is `draft_id`.
    Draft {
        path: String,
        draft: String,
        draft_id: String,
    },
    /// A record of `path` this reader cannot use, for `reason`, is set
    /// aside at `record`, a file in the chan home.
    Unusable {
        path: String,
        record: String,
        reason: String,
    },
}

/// A recovery notice as a registry keeps it. A conflict's notice lasts while
/// the session at its path holds the conflict it was loaded in, whose
/// baseline does not move until the conflict is resolved: a session that is
/// resolved, turns clean or is removed ends it. A draft's lasts while that
/// draft is at its name, and an unusable record's while its file is there,
/// which a look on the disk tells ([`RecoveryNotice::is_gone`]).
#[derive(Clone, Debug)]
pub(crate) struct KeptNotice {
    pub(crate) notice: RecoveryNotice,
    /// The baseline hash of the conflict a `Conflict` notice tells of.
    pub(crate) conflict_baseline: Option<u64>,
}

impl KeptNotice {
    /// A notice that lasts as long as the registry keeps it.
    pub(crate) fn of(notice: RecoveryNotice) -> Self {
        Self {
            notice,
            conflict_baseline: None,
        }
    }

    /// Whether the notice still holds by what the registry knows, given
    /// `conflict_now`: the baseline of the conflict the session at a path
    /// holds now, if it holds one. A draft's and an unusable record's hold
    /// here; the disk tells when they end.
    pub(crate) fn holds(&self, conflict_now: impl Fn(&str) -> Option<u64>) -> bool {
        match (&self.notice, self.conflict_baseline) {
            (RecoveryNotice::Conflict { path }, Some(baseline)) => {
                conflict_now(path) == Some(baseline)
            }
            _ => true,
        }
    }
}

/// Of `listed`, the notices a registry keeps in `kept`, those whose draft or
/// set-aside record is still there, as the disk of `workspace` tells; those
/// known gone are dropped from `kept` too. Blocking.
pub(crate) fn notices_still_there(
    kept: &std::sync::Mutex<Vec<KeptNotice>>,
    listed: Vec<RecoveryNotice>,
    workspace: &chan_workspace::Workspace,
) -> Vec<RecoveryNotice> {
    let (gone, there): (Vec<_>, Vec<_>) = listed
        .into_iter()
        .partition(|notice| notice.is_gone(workspace));
    if !gone.is_empty() {
        kept.lock()
            .unwrap_or_else(|error| error.into_inner())
            .retain(|kept| !gone.contains(&kept.notice));
    }
    there
}

/// Add the notices of an open to those `kept`: one that tells what a kept
/// notice tells replaces it, since its session is the one at the path now,
/// and one of a set-aside file replaces the kept one of that file, whatever
/// reason each gave, so a file is one warning.
pub(crate) fn keep_notices(kept: &mut Vec<KeptNotice>, fresh: Vec<KeptNotice>) {
    for notice in fresh {
        kept.retain(|old| !old.notice.tells_of(&notice.notice));
        kept.push(notice);
    }
}

impl RecoveryNotice {
    /// Whether what the notice tells of is known gone from the disk of
    /// `workspace`: a draft no longer at its name, or a draft of another
    /// lifetime there; a set-aside record no longer at its place. What cannot
    /// be looked at (a folder that cannot be searched, a store that does not
    /// answer) is not known gone, and its notice stays. A conflict's notice
    /// is never ended here. Blocking.
    pub(crate) fn is_gone(&self, workspace: &chan_workspace::Workspace) -> bool {
        match self {
            Self::Conflict { .. } => false,
            Self::Draft {
                draft, draft_id, ..
            } => match workspace.draft_id(draft) {
                Ok(id) => id != *draft_id,
                Err(chan_workspace::ChanError::NotFound(_)) => true,
                Err(_) => false,
            },
            Self::Unusable { record, .. } => matches!(
                std::fs::symlink_metadata(record),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound
            ),
        }
    }

    /// Whether `other` tells of what this notice does: the same set-aside
    /// file, or the same thing in the same words.
    fn tells_of(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Unusable { record, .. }, Self::Unusable { record: other, .. }) => {
                record == other
            }
            _ => self == other,
        }
    }
}

/// What a registry's `close_all` left of its sessions, by path: those
/// whose text did not reach its file, closed with their records keeping
/// it; those whose text reached neither its file nor its record, kept
/// open; and, at a tenant's shutdown, which keeps nothing, those whose text
/// reached neither and was let go, each told so before its end.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ClosedSessions {
    pub unwritten: Vec<String>,
    pub kept: Vec<String>,
    pub lost: Vec<String>,
}

/// The holders of a registry's freeze: while any holds, the registry takes
/// no push, and its sessions take no classic write. Held, not set, so one
/// holder's end lets go of its own share only, whichever holders overlap:
/// a removal, a reset, an import and every close.
#[derive(Debug, Default)]
pub(crate) struct Freezes {
    holders: std::sync::atomic::AtomicUsize,
}

impl Freezes {
    /// Take a share of the freeze, held until the returned value drops.
    pub(crate) fn hold(self: &std::sync::Arc<Self>) -> FreezeHold {
        self.holders
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        FreezeHold(std::sync::Arc::clone(self))
    }

    /// Whether any holder holds. A push or a classic write reads this under
    /// its session's state lock, so once a holder's share is taken, a capture
    /// that takes that lock after it has seen every change that will land.
    pub(crate) fn held(&self) -> bool {
        self.holders.load(std::sync::atomic::Ordering::SeqCst) > 0
    }

    /// How many holders hold now, for a test that waits for two holds to
    /// overlap.
    #[cfg(all(test, unix))]
    pub(crate) fn holders(&self) -> usize {
        self.holders.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// The first step of a tenant's close at its shutdown, shared by its
/// document and drawing flushers: whichever is told to stop first freezes
/// both registries and writes the record of every session of both kinds,
/// once, and the other waits for that step to end before it closes its own
/// sessions. So no file write of either kind at a shutdown comes before the
/// records of both, as at a removal's hold and a reset. The freezes last as
/// long as this does, which is until both flushers have ended. It also
/// carries the tenant's stop, whose kind decides how the flushers' closes
/// end their sessions.
pub(crate) struct RecordsFirst {
    documents: std::sync::Arc<crate::doc_sessions::DocRegistry>,
    drawings: std::sync::Arc<crate::scene_sessions::SceneRegistry>,
    taken: tokio::sync::OnceCell<[FreezeHold; 2]>,
    stop: std::sync::Arc<chan_library::TenantStop>,
}

impl RecordsFirst {
    pub(crate) fn new(
        documents: std::sync::Arc<crate::doc_sessions::DocRegistry>,
        drawings: std::sync::Arc<crate::scene_sessions::SceneRegistry>,
        stop: std::sync::Arc<chan_library::TenantStop>,
    ) -> Self {
        Self {
            documents,
            drawings,
            taken: tokio::sync::OnceCell::new(),
            stop,
        }
    }

    /// The tenant's stop: the process's exit, or a close for good.
    pub(crate) fn stop_kind(&self) -> chan_library::StopKind {
        self.stop.kind()
    }

    /// Take the step for `workspace`, the workspace the caller read from
    /// the tenant's cell, or wait for the caller that is taking it. A caller
    /// dropped inside the step, as a flusher aborted at the end of its
    /// grace, leaves the step to the other.
    pub(crate) async fn take(&self, workspace: Option<&std::sync::Arc<chan_workspace::Workspace>>) {
        self.taken
            .get_or_init(|| async {
                let frozen = [self.documents.freeze(), self.drawings.freeze()];
                if let Some(workspace) = workspace {
                    self.documents.record_all(workspace).await;
                    self.drawings.record_all(workspace).await;
                }
                frozen
            })
            .await;
    }
}

/// One holder's share of a registry's freeze ([`Freezes::hold`]).
#[derive(Debug)]
pub(crate) struct FreezeHold(std::sync::Arc<Freezes>);

impl Drop for FreezeHold {
    fn drop(&mut self) {
        self.0
            .holders
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Three-way merge result consumed by the session state transition.
pub(crate) enum MergeOutcome {
    Merged(String),
    Conflict,
}

/// What a resolve of a session's conflict did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Resolution {
    /// The session took the side asked for.
    Resolved,
    /// The side could not be taken: no conflict to resolve, a disk that
    /// cannot be read, or a write that failed. The session keeps its state.
    Failed,
    /// The editors are frozen by a close, a reset or an import, and the
    /// session took nothing; the resolve can be asked again once they thaw.
    Frozen,
    /// A close took the session (the reaper's, or a registry's) after the
    /// resolve looked it up: it takes and writes nothing, and the resolve
    /// can be asked again of what holds the path now.
    Closed,
    /// The session no longer holds what the resolve was chosen over
    /// ([`ChosenOver`]): it took and wrote nothing, and the person is asked
    /// again over what it holds now.
    Stale,
}

/// What the person who chose a resolution was shown of the session: its
/// version and, for a document, the id of the session object that counts it.
/// A resolution takes its side only while the session holds that version of
/// that object, so it never discards or writes over text that reached the
/// session after the choice. An overwrite also takes it only while the file
/// is the disk side its conflict holds, by time and content, is at the time
/// the request names, and is the side the request names, so it never writes
/// over another program's change to the file made since, one the conflict
/// took in after the page was shown its side included. A field the request
/// leaves out is not compared.
#[derive(Clone, Debug)]
pub(crate) struct ChosenOver {
    pub(crate) version: Option<u64>,
    pub(crate) epoch: Option<String>,
    /// The disk side of the conflict the person was shown: the file's time
    /// as the conflict named it, or `Some(None)` for a file that was gone.
    pub(crate) disk_mtime_ns: Option<Option<i64>>,
    /// The name of the disk side the person was shown
    /// ([`SessionConflict::disk_side`]).
    pub(crate) disk_side: Option<String>,
}

impl ChosenOver {
    /// A resolve that names nothing the person was shown, as a page of the
    /// previous release sends.
    #[cfg(test)]
    pub(crate) const UNNAMED: Self = Self {
        version: None,
        epoch: None,
        disk_mtime_ns: None,
        disk_side: None,
    };

    /// Whether a session at `version`, of the object `epoch` where it names
    /// one, holds another text than the one this choice was made over. A
    /// drawing session names no object, so only its version is compared.
    pub(crate) fn passed_by(&self, version: u64, epoch: Option<&str>) -> bool {
        let other_object = matches!(
            (self.epoch.as_deref(), epoch),
            (Some(named), Some(own)) if named != own
        );
        other_object || self.version.is_some_and(|named| named != version)
    }

    /// Whether the file an overwrite's look found (`found`, `None` where it
    /// could not look) is the one this choice was made over. Where the
    /// session holds a conflict (`held`), the file must be the disk side it
    /// holds, by its time and its content: another program's write, removal
    /// or creation of the file since makes it another, a write that put the
    /// file's time back included. Where the choice names a disk side's time,
    /// the file must also be at the time it names, or gone where it names a
    /// gone file. Where it names a side's name, the session must hold a
    /// conflict over the side of that name: a conflict that took in another
    /// side since the page was shown one, at the same time included, is not
    /// the one the person chose over. A disk that cannot be looked at is
    /// never the one, unless the session holds no conflict and the choice
    /// names no disk side's time.
    ///
    /// The caller looks under the session's io lock, which every reconcile
    /// takes, so the conflict takes no other side meanwhile. The write that
    /// follows compares the file's time with the conflict's and its bytes
    /// with those the look read, so a change after the look fails it; a file
    /// the look could not read as text is compared by its time alone.
    pub(crate) fn finds(&self, found: Option<&DiskFound>, held: Option<&SessionConflict>) -> bool {
        let at_the_named_time = self
            .disk_mtime_ns
            .is_none_or(|named| found.is_some_and(|found| found.mtime_ns == named));
        let the_held_side = held.is_none_or(|conflict| {
            found.is_some_and(|found| {
                found.mtime_ns == conflict.disk_mtime_ns && found.hash == conflict.disk_version
            })
        });
        let the_named_side = self
            .disk_side
            .as_deref()
            .is_none_or(|named| held.is_some_and(|conflict| conflict.disk_side() == named));
        at_the_named_time && the_held_side && the_named_side
    }
}

/// How a registry's close ends its sessions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CloseEnd {
    /// A tenant that lives on (a reset, an import): every record is written
    /// first, a session whose text reached neither its file nor its record
    /// is kept open, and the other sessions' pages hear `closed`.
    Keep,
    /// A tenant closed for good (a turn-off, a removal, a standalone
    /// serve's close): such a session is let go with its loss told, and
    /// every page hears `closed`.
    ForGood,
    /// The process's exit: as [`ForGood`](Self::ForGood), but no page hears
    /// `closed`; each dials again once the server is back.
    Exit,
}

/// Result of the conflict-aware PUT mutation gate.
pub(crate) enum HttpReplaceOutcome {
    /// The session holds the write's text, at `version`: the version the
    /// write's own change produced, or the session's when the text was
    /// already equal.
    Applied { version: u64 },
    PreconditionRequired {
        current_version: u64,
        disk_mtime_ns: Option<i64>,
    },
    Stale {
        current_version: u64,
        disk_mtime_ns: Option<i64>,
    },
    /// The session holds a conflict with the disk, over the side whose time
    /// is `disk_mtime_ns` and whose name is `disk_side`
    /// ([`SessionConflict::disk_side`]). Nothing was applied.
    Conflicted {
        disk_mtime_ns: Option<i64>,
        disk_side: String,
    },
    /// The write names no file token, the session holding no file time, and
    /// the write's route found a file at the path, which the session has not
    /// met and no page read: the file another program put there is not
    /// replaced. Nothing was applied. `disk_mtime_ns` is that file's time.
    FileAtPath {
        current_version: u64,
        disk_mtime_ns: Option<i64>,
    },
    /// The registry's editors are frozen: a removal, a reset, an import or
    /// a close is between its look at the session's text and its close.
    /// Nothing was applied; the write is safe to send again.
    Frozen,
    /// A close took the session (the reaper's, or a registry's) after the
    /// write looked it up. Nothing was applied, and the write is judged
    /// again by what holds the path now.
    Closed,
    /// The session turned removed (its file is gone) after the write looked
    /// it up. A removed session takes no classic write: nothing was applied,
    /// and the write is judged again, on the disk path under the path's lock,
    /// as a write to a path no session takes.
    Removed,
}

pub(crate) struct HttpWriteView {
    pub(crate) disk_mtime_ns: Option<i64>,
    pub(crate) authority_version: u64,
    /// The id of the session object `authority_version` counts in. A
    /// document session names its object; a drawing session answers none.
    pub(crate) epoch: Option<String>,
    pub(crate) conflict_mtime_ns: Option<Option<i64>>,
    /// The name of that disk side ([`SessionConflict::disk_side`]), taken
    /// with it: `Some` exactly where `conflict_mtime_ns` is.
    pub(crate) conflict_disk_side: Option<String>,
    pub(crate) write_budget: u64,
}

impl HttpWriteView {
    /// The authority this view was taken from, as a write's precondition
    /// reads it and its refusal names it.
    pub(crate) fn authority(&self) -> LiveAuthority<'_> {
        LiveAuthority {
            version: self.authority_version,
            epoch: self.epoch.as_deref(),
        }
    }
}

pub(crate) struct HttpReadView {
    pub(crate) content: String,
    pub(crate) disk_mtime_ns: Option<i64>,
    pub(crate) authority_version: u64,
    /// As [`HttpWriteView::epoch`].
    pub(crate) epoch: Option<String>,
    pub(crate) disk_conflicted: bool,
    /// The disk side of the conflict the session holds, as
    /// [`HttpWriteView::conflict_mtime_ns`]: `None` while it holds none.
    pub(crate) conflict_mtime_ns: Option<Option<i64>>,
    /// As [`HttpWriteView::conflict_disk_side`].
    pub(crate) conflict_disk_side: Option<String>,
}

impl SessionState {
    pub(crate) fn dirty_since(&self) -> Option<Instant> {
        match self {
            Self::Dirty { since } => Some(*since),
            Self::Observing { dirty_since, .. } => *dirty_since,
            _ => None,
        }
    }

    pub(crate) fn is_dirty(&self) -> bool {
        self.dirty_since().is_some() || matches!(self, Self::Conflicted(_))
    }

    pub(crate) fn mark_dirty(&mut self, authority_version: u64) {
        match self {
            Self::Clean | Self::Removed => {
                *self = Self::Dirty {
                    since: Instant::now(),
                };
            }
            Self::Dirty { .. } => {}
            Self::Observing { dirty_since, .. } => {
                dirty_since.get_or_insert_with(Instant::now);
            }
            Self::Conflicted(conflict) => conflict.authority_version = authority_version,
        }
    }

    pub(crate) fn observe_content(&mut self, hash: u64, mtime_ns: Option<i64>) {
        if matches!(self, Self::Conflicted(_)) {
            return;
        }
        let dirty_since = self.dirty_since();
        *self = Self::Observing {
            dirty_since,
            observation: DiskObservation::Content {
                hash,
                mtime_ns,
                seen: Instant::now(),
            },
        };
    }

    /// Start corroborating a file's absence. A conflicted session does that
    /// through its own pending slot. A removed one already let its text go
    /// with its file, so a later look that finds the file still away is no
    /// new absence: the session stays removed and takes no edit, where an
    /// observation would take edits until it held.
    pub(crate) fn observe_removal(&mut self) {
        if matches!(self, Self::Conflicted(_) | Self::Removed) {
            return;
        }
        let dirty_since = self.dirty_since();
        *self = Self::Observing {
            dirty_since,
            observation: DiskObservation::Removal {
                seen: Instant::now(),
            },
        };
    }

    pub(crate) fn clear_observation(&mut self) {
        let Self::Observing { dirty_since, .. } = self else {
            return;
        };
        *self = match *dirty_since {
            Some(since) => Self::Dirty { since },
            None => Self::Clean,
        };
    }

    pub(crate) fn content_observation(&self) -> Option<(u64, Option<i64>, Instant)> {
        match self {
            Self::Observing {
                observation:
                    DiskObservation::Content {
                        hash,
                        mtime_ns,
                        seen,
                    },
                ..
            } => Some((*hash, *mtime_ns, *seen)),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn content_observation_mut(&mut self) -> Option<&mut Instant> {
        match self {
            Self::Observing {
                observation: DiskObservation::Content { seen, .. },
                ..
            } => Some(seen),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn conflict_observation_mut(&mut self) -> Option<&mut Instant> {
        match self {
            Self::Conflicted(SessionConflict {
                pending: Some(observation),
                ..
            }) => Some(&mut observation.seen),
            _ => None,
        }
    }

    pub(crate) fn removal_observation(&self) -> Option<Instant> {
        match self {
            Self::Observing {
                observation: DiskObservation::Removal { seen },
                ..
            } => Some(*seen),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn removal_observation_mut(&mut self) -> Option<&mut Instant> {
        match self {
            Self::Observing {
                observation: DiskObservation::Removal { seen },
                ..
            } => Some(seen),
            _ => None,
        }
    }

    pub(crate) fn has_observation(&self) -> bool {
        match self {
            Self::Observing { .. } => true,
            Self::Conflicted(conflict) => conflict.pending.is_some(),
            _ => false,
        }
    }

    /// The pending conflicted-side observation, if any.
    pub(crate) fn conflict_observation(&self) -> Option<(u64, Option<i64>, Instant)> {
        match self {
            Self::Conflicted(SessionConflict {
                pending: Some(observation),
                ..
            }) => Some((observation.hash, observation.mtime_ns, observation.seen)),
            _ => None,
        }
    }

    /// Record (or restart) the conflicted-side observation clock. Only
    /// meaningful while conflicted; a no-op elsewhere.
    pub(crate) fn observe_conflict_content(&mut self, hash: u64, mtime_ns: Option<i64>) {
        if let Self::Conflicted(conflict) = self {
            conflict.pending = Some(ConflictObservation {
                hash,
                mtime_ns,
                seen: Instant::now(),
            });
        }
    }

    /// Drop the conflicted-side observation (the disk settled back to
    /// the retained side, or the conflict is being replaced).
    pub(crate) fn clear_conflict_observation(&mut self) {
        if let Self::Conflicted(conflict) = self {
            conflict.pending = None;
        }
    }

    pub(crate) fn conflict_disk_mtime_ns(&self) -> Option<Option<i64>> {
        match self {
            Self::Conflicted(conflict) => Some(conflict.disk_mtime_ns),
            _ => None,
        }
    }

    /// The name of the disk side of the conflict held
    /// ([`SessionConflict::disk_side`]), `None` while none is held.
    pub(crate) fn conflict_disk_side(&self) -> Option<String> {
        match self {
            Self::Conflicted(conflict) => Some(conflict.disk_side()),
            _ => None,
        }
    }

    pub(crate) fn clear_after_flush(&mut self) {
        match self {
            Self::Dirty { .. } => *self = Self::Clean,
            Self::Observing { dirty_since, .. } => *dirty_since = None,
            Self::Clean | Self::Conflicted(_) | Self::Removed => {}
        }
    }
}

/// Tells a test which thread did a session's costly work for a path: the
/// build of a session at an attach (a record's merge, a drawing's parse, the
/// record's size check) and a drawing's parse of a classic write's body. A
/// test on a runtime of one thread compares it with its own, the runtime's
/// only worker. Keyed by the path alone, so each test names a path no other
/// test uses.
#[cfg(test)]
pub(crate) mod worked_on {
    use std::collections::HashMap;
    use std::sync::mpsc::{Receiver, Sender};
    use std::sync::{LazyLock, Mutex};
    use std::thread::ThreadId;

    static WATCHERS: LazyLock<Mutex<HashMap<String, Sender<ThreadId>>>> =
        LazyLock::new(Default::default);

    /// Be told the thread of each piece of such work for `path`.
    pub(crate) fn watch(path: &str) -> Receiver<ThreadId> {
        let (tx, rx) = std::sync::mpsc::channel();
        WATCHERS
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(path.to_string(), tx);
        rx
    }

    pub(crate) fn note(path: &str) {
        if let Some(tx) = WATCHERS
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(path)
        {
            let _ = tx.send(std::thread::current().id());
        }
    }
}

#[cfg(test)]
pub(crate) mod characterization {
    use super::{SessionConflict, SessionState};

    #[derive(Debug, PartialEq, Eq)]
    pub(crate) struct ConflictTrace {
        pub id_retained: bool,
        pub baseline_version: u64,
        pub disk_version: u64,
        pub authority_version: u64,
        pub disk_mtime_ns: Option<i64>,
    }

    #[derive(Debug, PartialEq, Eq)]
    pub(crate) struct LifecycleTrace {
        pub first_dirty_instant_preserved: bool,
        pub observation_preserves_dirty_instant: bool,
        pub clear_observation_restores_dirty: bool,
        pub same_observation_matches: bool,
        pub changed_hash_does_not_match: bool,
        pub changed_mtime_does_not_match: bool,
        pub conflict_is_dirty: bool,
        pub conflict: ConflictTrace,
        pub removed_survives_flush_clear: bool,
    }

    pub(crate) fn lifecycle_trace() -> LifecycleTrace {
        let mut state = SessionState::Clean;
        state.mark_dirty(1);
        let first_dirty = state.dirty_since().expect("clean state becomes dirty");
        state.mark_dirty(2);
        let first_dirty_instant_preserved = state.dirty_since() == Some(first_dirty);

        state.observe_content(7, Some(8));
        let observation_preserves_dirty_instant = state.dirty_since() == Some(first_dirty);
        let same_observation_matches = matches!(
            state.content_observation(),
            Some((hash, mtime_ns, _)) if hash == 7 && mtime_ns == Some(8)
        );
        let changed_hash_does_not_match = !matches!(
            state.content_observation(),
            Some((hash, mtime_ns, _)) if hash == 9 && mtime_ns == Some(8)
        );
        let changed_mtime_does_not_match = !matches!(
            state.content_observation(),
            Some((hash, mtime_ns, _)) if hash == 7 && mtime_ns == Some(10)
        );
        state.clear_observation();
        let clear_observation_restores_dirty = matches!(
            state,
            SessionState::Dirty { since } if since == first_dirty
        );

        let mut state = SessionState::Conflicted(SessionConflict {
            id: "conflict".into(),
            baseline_version: 11,
            disk_version: 22,
            authority_version: 33,
            disk_mtime_ns: Some(55),
            pending: None,
        });
        state.mark_dirty(44);
        let conflict_is_dirty = state.is_dirty();
        state.clear_after_flush();
        let SessionState::Conflicted(conflict) = state else {
            panic!("flush clearing must retain a conflict");
        };
        let conflict = ConflictTrace {
            id_retained: conflict.id == "conflict",
            baseline_version: conflict.baseline_version,
            disk_version: conflict.disk_version,
            authority_version: conflict.authority_version,
            disk_mtime_ns: conflict.disk_mtime_ns,
        };

        let mut removed = SessionState::Removed;
        removed.clear_after_flush();

        LifecycleTrace {
            first_dirty_instant_preserved,
            observation_preserves_dirty_instant,
            clear_observation_restores_dirty,
            same_observation_matches,
            changed_hash_does_not_match,
            changed_mtime_does_not_match,
            conflict_is_dirty,
            conflict,
            removed_survives_flush_clear: matches!(removed, SessionState::Removed),
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    pub(crate) enum HttpOutcomeTrace {
        PreconditionRequired {
            current_version: u64,
            token_matches: bool,
        },
        Stale {
            current_version: u64,
            token_matches: bool,
        },
        Conflicted {
            token_matches: bool,
        },
    }

    #[derive(Debug, PartialEq, Eq)]
    pub(crate) struct HttpViewTrace {
        pub authority_version: u64,
        pub read_write_version_match: bool,
        pub read_write_token_match: bool,
        pub disk_conflicted: bool,
        pub conflict_layer_present: bool,
        pub conflict_token_matches: bool,
    }

    #[derive(Debug, PartialEq, Eq)]
    pub(crate) struct HttpTrace {
        pub precondition_required: HttpOutcomeTrace,
        pub stale: HttpOutcomeTrace,
        pub conflicted: HttpOutcomeTrace,
        pub conflicted_view: HttpViewTrace,
        pub reloaded_view: HttpViewTrace,
        pub overwritten_view: HttpViewTrace,
    }
}

#[cfg(test)]
mod tests {
    use super::characterization::{
        ConflictTrace, HttpOutcomeTrace, HttpTrace, HttpViewTrace, LifecycleTrace,
    };
    use super::{keep_notices, KeptNotice, RecoveryNotice};

    /// One set-aside file is one warning, whatever reason each sight of it
    /// gave: the newest notice of a file replaces the one kept.
    #[test]
    fn one_set_aside_file_is_one_notice() {
        let aside = |reason: &str| {
            KeptNotice::of(RecoveryNotice::Unusable {
                path: "a.md".into(),
                record: "/chan/unusable/documents/a.md.json".into(),
                reason: reason.into(),
            })
        };
        let other = KeptNotice::of(RecoveryNotice::Unusable {
            path: "a.md".into(),
            record: "/chan/unusable/documents/a.md.json~2".into(),
            reason: "parse".into(),
        });
        let mut kept = Vec::new();
        keep_notices(&mut kept, vec![aside("parse"), other]);
        keep_notices(&mut kept, vec![aside("set aside as unusable")]);
        let reasons: Vec<_> = kept
            .iter()
            .map(|kept| match &kept.notice {
                RecoveryNotice::Unusable { record, reason, .. } => (record.clone(), reason.clone()),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(
            reasons,
            vec![
                (
                    "/chan/unusable/documents/a.md.json~2".to_string(),
                    "parse".to_string()
                ),
                (
                    "/chan/unusable/documents/a.md.json".to_string(),
                    "set aside as unusable".to_string()
                ),
            ]
        );
    }

    #[test]
    fn shared_lifecycle_transitions_preserve_characterized_behavior() {
        let trace = super::characterization::lifecycle_trace();

        assert_eq!(
            trace,
            LifecycleTrace {
                first_dirty_instant_preserved: true,
                observation_preserves_dirty_instant: true,
                clear_observation_restores_dirty: true,
                same_observation_matches: true,
                changed_hash_does_not_match: true,
                changed_mtime_does_not_match: true,
                conflict_is_dirty: true,
                conflict: ConflictTrace {
                    id_retained: true,
                    baseline_version: 11,
                    disk_version: 22,
                    authority_version: 44,
                    disk_mtime_ns: Some(55),
                },
                removed_survives_flush_clear: true,
            }
        );
    }

    #[tokio::test]
    async fn document_and_scene_http_metadata_transitions_match() {
        let document = crate::doc_sessions::characterization_http_trace().await;
        let scene = crate::scene_sessions::characterization_http_trace().await;

        assert_eq!(document, scene);
        assert_eq!(
            document,
            HttpTrace {
                precondition_required: HttpOutcomeTrace::PreconditionRequired {
                    current_version: 0,
                    token_matches: true,
                },
                stale: HttpOutcomeTrace::Stale {
                    current_version: 0,
                    token_matches: true,
                },
                conflicted: HttpOutcomeTrace::Conflicted {
                    token_matches: true,
                },
                conflicted_view: HttpViewTrace {
                    authority_version: 0,
                    read_write_version_match: true,
                    read_write_token_match: true,
                    disk_conflicted: true,
                    conflict_layer_present: true,
                    conflict_token_matches: true,
                },
                reloaded_view: HttpViewTrace {
                    authority_version: 1,
                    read_write_version_match: true,
                    read_write_token_match: true,
                    disk_conflicted: false,
                    conflict_layer_present: false,
                    conflict_token_matches: true,
                },
                overwritten_view: HttpViewTrace {
                    authority_version: 2,
                    read_write_version_match: true,
                    read_write_token_match: true,
                    disk_conflicted: false,
                    conflict_layer_present: false,
                    conflict_token_matches: true,
                },
            }
        );
    }
}
