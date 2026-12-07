//! Track watcher events that echo our own writes.
//!
//! Every successful chan-server write to the workspace (the editor's
//! save, file create, attachment upload, answer save, rename) fires
//! a notify event right back at us via the watcher. A save echoed as
//! an external edit makes the frontend try to reload the buffer the
//! user is still typing in.
//!
//! Each chan-server write notes its path here; WatchBroadcast checks
//! the newest live note before forwarding. A create, removal or rename
//! that names its writer's window reaches the other windows with that
//! source, while windowless notes and other event kinds are suppressed.
//! Entries expire after 1500 ms, empirically enough for the watcher burst
//! after an atomic rename on macOS FSEvents and Linux inotify.
//!
//! A genuine external event inside that window can inherit the newest
//! note: a windowless note hides it, and a name event may carry a window
//! even if another writer caused it. The editor's save flow still checks
//! conflicts with CAS.
//!
//! The note lookup is read-only: an entry is NOT consumed on
//! first match. notify often emits 2-3 events per logical write
//! (especially on macOS); a pop-on-match strategy would let the
//! second/third event through and re-trigger the bad behavior.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long after a self-write the matching watcher event(s) are
/// suppressed. notify's coalesced delivery is well under 500 ms in
/// practice; 1500 ms is comfortable headroom for slow IO + a busy
/// CPU without swallowing too many external edits.
const SELF_WRITE_WINDOW: Duration = Duration::from_millis(1500);

#[derive(Debug)]
pub struct SelfWrites {
    inner: Mutex<VecDeque<SelfWriteEntry>>,
    window: Duration,
    next_id: AtomicU64,
}

#[derive(Debug)]
struct SelfWriteEntry {
    id: u64,
    path: String,
    source_w: Option<String>,
    noted_at: Instant,
}

/// What the newest live note for a path says about its writer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SelfWriteOrigin {
    Unnoted,
    Windowless,
    Window(String),
}

impl SelfWriteOrigin {
    #[cfg(test)]
    pub(crate) fn is_noted(&self) -> bool {
        !matches!(self, Self::Unnoted)
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct SelfWriteReservation {
    id: u64,
}

/// Open-time concurrency metadata carried by a raw text write.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct WritePreconditions {
    pub expected_mtime: Option<i64>,
    pub expected_mtime_ns: Option<i64>,
    pub authority_version: Option<u64>,
    /// The id of the session object the caller read `authority_version`
    /// from, when that object named itself.
    pub authority_epoch: Option<String>,
    /// SHA-256 of the text the write was based on, with its line ends
    /// normalized to LF: the document a tab last saw saved. Held against
    /// the normalized file on the disk path and the authority text on a
    /// document session's; equal, it satisfies the precondition whichever
    /// object or token the write names.
    pub base_sha256: Option<[u8; 32]>,
    /// Create only: a file at the path refuses the write, unless it holds
    /// the write's text already.
    pub if_absent: bool,
    /// When the request reached the server, stamped before its body is read.
    pub arrived: Option<std::time::Instant>,
    /// What the server found at the path before a session judged the write,
    /// looked for where the version alone may decide it
    /// ([`WritePreconditions::names_only_a_version`]).
    pub at_path: PathLook,
}

impl WritePreconditions {
    /// Whether a write no session takes is create-only: it asks to be, or it
    /// names a session's version or object and nothing of the file (no file
    /// token, no base hash). Only a session that holds no file time judges
    /// such a write, by its version; with no session to judge it, nothing it
    /// names says which file it would replace, so it is written only where
    /// no file is, as that session's own flush would write it.
    pub(crate) fn creates_only_without_a_session(&self) -> bool {
        self.if_absent
            || ((self.authority_version.is_some() || self.authority_epoch.is_some())
                && self.expected_mtime.is_none()
                && self.expected_mtime_ns.is_none()
                && self.base_sha256.is_none())
    }

    /// Whether the write names a version and an object and nothing else that
    /// judges it (no file token, no base hash, no create-only): the write a
    /// session that holds no file time judges by its version alone.
    pub(crate) fn names_only_a_version(&self) -> bool {
        self.authority_version.is_some()
            && self.authority_epoch.is_some()
            && self.expected_mtime.is_none()
            && self.expected_mtime_ns.is_none()
            && self.base_sha256.is_none()
            && !self.if_absent
    }
}

/// What the server found at a write's path, under the path's lock, before a
/// session judged the write.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum PathLook {
    /// Nobody looked. A write the version alone would decide is refused as
    /// missing its precondition.
    #[default]
    NotLooked,
    /// No regular file: nothing at the path, or an entry a write cannot
    /// replace, which the session's flush refuses as it always does.
    NoFile,
    /// A regular file, with its modification time.
    File { mtime_ns: Option<i64> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WritePreconditionError {
    Required,
    Conflict,
}

/// How a write passed [`judge_write_preconditions`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Judged {
    /// By equal content, a base hash, a file token, or with no live
    /// authority to take it.
    Passed,
    /// By the version of a named object alone, at an authority that holds no
    /// file time: nothing the write names says whether a file is at the path
    /// now, so the authority holds the write against what its route found
    /// there ([`WritePreconditions::at_path`]).
    ByVersionAlone,
}

/// The live authority a write lands on: its version, and for a document
/// session the id of the session object that counts it. A drawing session
/// names no object.
#[derive(Clone, Copy, Debug)]
pub(crate) struct LiveAuthority<'a> {
    pub version: u64,
    pub epoch: Option<&'a str>,
}

/// The SHA-256 of `text` with its line ends normalized to LF (CRLF and a
/// lone CR each become LF), as a write's base hash names it: the base a
/// test's write names.
#[cfg(test)]
pub(crate) fn normalized_text_sha256(text: &str) -> [u8; 32] {
    let mut hasher = NormalizedSha256::new();
    hasher.update(text.as_bytes());
    hasher.finalize()
}

/// [`normalized_text_sha256`] of a text fed in pieces, so a file is hashed
/// as it is read and never held whole. However the pieces cut a CRLF, the
/// hash is the whole text's.
pub(crate) struct NormalizedSha256 {
    hasher: sha2::Sha256,
    /// The last piece ended in a CR: an LF that starts the next piece is
    /// the rest of its line end.
    after_cr: bool,
}

impl NormalizedSha256 {
    pub(crate) fn new() -> Self {
        use sha2::Digest;
        Self {
            hasher: sha2::Sha256::new(),
            after_cr: false,
        }
    }

    pub(crate) fn update(&mut self, mut piece: &[u8]) {
        use sha2::Digest;
        if self.after_cr {
            if let Some(rest) = piece.strip_prefix(b"\n") {
                piece = rest;
                self.after_cr = false;
            } else if !piece.is_empty() {
                self.after_cr = false;
            }
        }
        while let Some(cr) = piece.iter().position(|&byte| byte == b'\r') {
            self.hasher.update(&piece[..cr]);
            self.hasher.update(b"\n");
            piece = &piece[cr + 1..];
            if piece.is_empty() {
                self.after_cr = true;
            } else if let Some(rest) = piece.strip_prefix(b"\n") {
                piece = rest;
            }
        }
        self.hasher.update(piece);
    }

    pub(crate) fn finalize(self) -> [u8; 32] {
        use sha2::Digest;
        self.hasher.finalize().into()
    }
}

/// Apply the one raw-text CAS matrix used by disk, document-session,
/// and scene-session writes.
///
/// Equal authority content is always safe to retry: callers still
/// force or confirm durability before returning success. Changed
/// content under a live authority requires both its version and an
/// open-time disk token. A disk-only write uses no-token last-write-wins
/// behavior.
///
/// A version counts the updates of one session object, so a write that
/// names another object's id is a conflict before its version or its token
/// is read: both were taken from an object that no longer holds the path.
/// The id is compared only where both sides have one. A write that names
/// none, and a write no live authority takes, are judged without it.
///
/// An authority that holds no file time (`current_mtime_ns` is `None`) has
/// no token for a write to name. A write that names its object and its
/// version needs none there: the version of a named object says which text
/// the write replaces. Without an object on both sides the version could be
/// another object's, so the token is still required. Such a write passes
/// here; the authority that takes it still refuses it over a file its route
/// found at the path ([`Judged::ByVersionAlone`]).
pub(crate) fn check_write_preconditions(
    current_mtime_ns: Option<i64>,
    authority: Option<LiveAuthority<'_>>,
    content_equal: bool,
    requested: &WritePreconditions,
) -> Result<(), WritePreconditionError> {
    check_write_preconditions_based(current_mtime_ns, authority, content_equal, None, requested)
}

/// [`check_write_preconditions`] for a write whose base hash the caller has
/// held against the current text: `base_matches` is `None` when the write
/// names no base hash, and otherwise whether the hash is the current text's.
///
/// A named base hash decides alone where it applies: equal, the write is
/// based on exactly the current text, so it loses nothing whichever object,
/// version or token it names; unequal, the text moved since. A changed
/// write to a live authority must still name a version, so a write from a
/// tab that never saw a session keeps today's answer there.
///
/// A create-only write that a live authority takes is the conflict whatever
/// else it names: an authority holds the path, so the file is not absent.
/// The disk path judges create-only by the file itself.
pub(crate) fn check_write_preconditions_based(
    current_mtime_ns: Option<i64>,
    authority: Option<LiveAuthority<'_>>,
    content_equal: bool,
    base_matches: Option<bool>,
    requested: &WritePreconditions,
) -> Result<(), WritePreconditionError> {
    judge_write_preconditions(
        current_mtime_ns,
        authority,
        content_equal,
        base_matches,
        requested,
    )
    .map(|_| ())
}

/// [`check_write_preconditions_based`], saying how a write passed: an
/// authority that takes a write the version alone decided holds it against
/// what is at the path.
pub(crate) fn judge_write_preconditions(
    current_mtime_ns: Option<i64>,
    authority: Option<LiveAuthority<'_>>,
    content_equal: bool,
    base_matches: Option<bool>,
    requested: &WritePreconditions,
) -> Result<Judged, WritePreconditionError> {
    if content_equal {
        return Ok(Judged::Passed);
    }
    if authority.is_some() && requested.if_absent {
        return Err(WritePreconditionError::Conflict);
    }
    if let Some(base_matches) = base_matches {
        if authority.is_some() && requested.authority_version.is_none() {
            return Err(WritePreconditionError::Required);
        }
        return if base_matches {
            Ok(Judged::Passed)
        } else {
            Err(WritePreconditionError::Conflict)
        };
    }
    if let Some(authority) = authority {
        if let (Some(current), Some(named)) =
            (authority.epoch, requested.authority_epoch.as_deref())
        {
            if named != current {
                return Err(WritePreconditionError::Conflict);
            }
        }
        let Some(expected_version) = requested.authority_version else {
            return Err(WritePreconditionError::Required);
        };
        if expected_version != authority.version {
            return Err(WritePreconditionError::Conflict);
        }
        let names_token =
            requested.expected_mtime_ns.is_some() || requested.expected_mtime.is_some();
        let names_this_object =
            authority.epoch.is_some() && requested.authority_epoch.as_deref() == authority.epoch;
        let version_decides = current_mtime_ns.is_none() && names_this_object;
        if !(names_token || version_decides) {
            return Err(WritePreconditionError::Required);
        }
        if !names_token {
            return Ok(Judged::ByVersionAlone);
        }
    }
    let conflict = if let Some(expected) = requested.expected_mtime_ns {
        current_mtime_ns != Some(expected)
    } else if let Some(expected) = requested.expected_mtime {
        current_mtime_ns.map(|ns| ns / 1_000_000_000) != Some(expected)
    } else {
        false
    };
    if conflict {
        Err(WritePreconditionError::Conflict)
    } else {
        Ok(Judged::Passed)
    }
}

impl Default for SelfWrites {
    fn default() -> Self {
        Self::with_window(SELF_WRITE_WINDOW)
    }
}

impl SelfWrites {
    pub fn new() -> Self {
        Self::default()
    }

    /// Construct with a custom window. Tests use a short window
    /// (microseconds / milliseconds) so eviction can be observed
    /// without sleeping past the production 1500 ms.
    pub fn with_window(window: Duration) -> Self {
        Self {
            inner: Mutex::new(VecDeque::new()),
            window,
            next_id: AtomicU64::new(1),
        }
    }

    /// Record a server-side write. The path is the workspace-relative
    /// POSIX form returned by Workspace's accessors; the dedupe queue
    /// lives in that same coordinate system since the watcher's
    /// `WatchEvent.path` is also workspace-relative.
    pub fn note(&self, rel: &str) {
        self.note_from(rel, None);
    }

    /// Record a write made for a window. Without a requesting window, the
    /// watcher suppresses the matching echo instead of naming a writer.
    pub(crate) fn note_from(&self, rel: &str, source_w: Option<&str>) {
        self.reserve_from(rel, source_w);
    }

    /// `note` against an explicit clock reading, so tests drive
    /// synthetic times instead of sleeping.
    #[cfg(test)]
    fn note_at(&self, rel: &str, now: Instant) {
        self.reserve_from_at(rel, None, now);
    }

    /// Reserve after the caller has completed the canonical strict
    /// writability preflight. Streaming writers call this at the end
    /// of the body feed, immediately before fsync + rename, so the
    /// suppression window starts near the actual watcher event.
    pub(crate) fn reserve_after_preflight(&self, rel: &str) -> SelfWriteReservation {
        self.reserve(rel)
    }

    /// Reserve a suppression window for a write the caller is about to make,
    /// to be [`cancel`](Self::cancel)led if the write does not happen.
    pub(crate) fn reserve(&self, rel: &str) -> SelfWriteReservation {
        self.reserve_from(rel, None)
    }

    pub(crate) fn reserve_from(&self, rel: &str, source_w: Option<&str>) -> SelfWriteReservation {
        self.reserve_from_at(rel, source_w, Instant::now())
    }

    fn reserve_from_at(
        &self,
        rel: &str,
        source_w: Option<&str>,
        now: Instant,
    ) -> SelfWriteReservation {
        let mut q = self.inner.lock().expect("self-writes queue poisoned");
        evict_expired(&mut q, now, self.window);
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        q.push_back(SelfWriteEntry {
            id,
            path: rel.to_string(),
            source_w: source_w.map(str::to_string),
            noted_at: now,
        });
        SelfWriteReservation { id }
    }

    /// Remove a reservation for a write that did not commit.
    pub(crate) fn cancel(&self, reservation: SelfWriteReservation) {
        let mut q = self.inner.lock().expect("self-writes queue poisoned");
        q.retain(|entry| entry.id != reservation.id);
    }

    /// True when `rel` has a live self-write note. Lookup does not consume
    /// the entry, so every event in a watcher's burst sees the same note.
    #[cfg(test)]
    pub fn should_suppress(&self, rel: &str) -> bool {
        self.should_suppress_at(rel, Instant::now())
    }

    /// `should_suppress` against an explicit clock reading, so tests
    /// drive synthetic times instead of sleeping.
    #[cfg(test)]
    pub(crate) fn should_suppress_at(&self, rel: &str, now: Instant) -> bool {
        self.origin_at(rel, now).is_noted()
    }

    pub(crate) fn origin(&self, rel: &str) -> SelfWriteOrigin {
        self.origin_at(rel, Instant::now())
    }

    /// The last live note for this path decides its writer.
    fn origin_at(&self, rel: &str, now: Instant) -> SelfWriteOrigin {
        let mut q = self.inner.lock().expect("self-writes queue poisoned");
        evict_expired(&mut q, now, self.window);
        match q.iter().rev().find(|entry| entry.path == rel) {
            None => SelfWriteOrigin::Unnoted,
            Some(entry) => match &entry.source_w {
                None => SelfWriteOrigin::Windowless,
                Some(window) => SelfWriteOrigin::Window(window.clone()),
            },
        }
    }
}

fn evict_expired(q: &mut VecDeque<SelfWriteEntry>, now: Instant, window: Duration) {
    while let Some(entry) = q.front() {
        if now.duration_since(entry.noted_at) > window {
            q.pop_front();
        } else {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newest_self_write_origin_decides_until_expiry() {
        let sw = SelfWrites::with_window(Duration::from_millis(20));
        let base = Instant::now();
        assert_eq!(sw.origin_at("notes/foo.md", base), SelfWriteOrigin::Unnoted);
        sw.reserve_from_at("notes/foo.md", Some("w-1"), base);
        assert_eq!(
            sw.origin_at("notes/foo.md", base),
            SelfWriteOrigin::Window("w-1".into())
        );
        sw.reserve_from_at("notes/foo.md", None, base + Duration::from_millis(1));
        assert_eq!(
            sw.origin_at("notes/foo.md", base + Duration::from_millis(1)),
            SelfWriteOrigin::Windowless
        );
        assert_eq!(
            sw.origin_at("notes/foo.md", base + Duration::from_millis(40)),
            SelfWriteOrigin::Unnoted
        );
    }

    #[test]
    fn unrecorded_path_passes_through() {
        let sw = SelfWrites::new();
        assert!(!sw.should_suppress("notes/foo.md"));
    }

    #[test]
    fn recorded_path_is_suppressed_within_window() {
        let sw = SelfWrites::new();
        sw.note("notes/foo.md");
        assert!(sw.should_suppress("notes/foo.md"));
        // Second lookup still suppresses (no consume-on-match): the
        // burst of notify events for one logical write all collapse.
        assert!(sw.should_suppress("notes/foo.md"));
    }

    #[test]
    fn unrelated_path_not_suppressed() {
        let sw = SelfWrites::new();
        sw.note("notes/foo.md");
        assert!(!sw.should_suppress("notes/bar.md"));
    }

    #[test]
    fn entry_expires_after_window() {
        let sw = SelfWrites::with_window(Duration::from_millis(20));
        let base = Instant::now();
        sw.note_at("notes/foo.md", base);
        assert!(!sw.should_suppress_at("notes/foo.md", base + Duration::from_millis(40)));
    }

    #[test]
    fn fresh_note_after_expiry_resuppresses() {
        let sw = SelfWrites::with_window(Duration::from_millis(20));
        let base = Instant::now();
        sw.note_at("notes/foo.md", base);
        sw.note_at("notes/foo.md", base + Duration::from_millis(40));
        assert!(sw.should_suppress_at("notes/foo.md", base + Duration::from_millis(45)));
    }

    /// The base hash of a text fed in pieces is the whole text's with its
    /// line ends normalized, wherever the pieces cut it, a CRLF included.
    #[test]
    fn a_text_hashed_in_pieces_has_its_normalized_hash_wherever_it_is_cut() {
        let normalized = |text: &str| {
            chan_workspace::loaded_text_sha256(&text.replace("\r\n", "\n").replace('\r', "\n"))
        };
        for text in [
            "",
            "plain",
            "a\r\nb",
            "a\rb",
            "a\r\r\nb\n\r",
            "\r\n\r\n",
            "\r",
            "x\r",
            "\n\r\r\n\n",
        ] {
            assert_eq!(
                normalized_text_sha256(text),
                normalized(text),
                "{text:?} whole"
            );
            let bytes = text.as_bytes();
            for first in 0..=bytes.len() {
                for second in first..=bytes.len() {
                    let mut hasher = NormalizedSha256::new();
                    hasher.update(&bytes[..first]);
                    hasher.update(&bytes[first..second]);
                    hasher.update(&bytes[second..]);
                    assert_eq!(
                        hasher.finalize(),
                        normalized(text),
                        "{text:?} cut at {first} and {second}"
                    );
                }
            }
        }
    }

    /// A live authority at `version` that names no session object.
    fn unnamed(version: u64) -> Option<LiveAuthority<'static>> {
        Some(LiveAuthority {
            version,
            epoch: None,
        })
    }

    #[test]
    fn live_changed_write_requires_version_and_disk_token() {
        let current = WritePreconditions {
            expected_mtime_ns: Some(10),
            authority_version: Some(3),
            ..WritePreconditions::default()
        };
        assert_eq!(
            check_write_preconditions(10.into(), unnamed(3), false, &WritePreconditions::default()),
            Err(WritePreconditionError::Required)
        );
        assert_eq!(
            check_write_preconditions(
                10.into(),
                unnamed(3),
                false,
                &WritePreconditions {
                    authority_version: Some(3),
                    ..WritePreconditions::default()
                },
            ),
            Err(WritePreconditionError::Required)
        );
        assert_eq!(
            check_write_preconditions(10.into(), unnamed(3), false, &current),
            Ok(())
        );
    }

    #[test]
    fn stale_tokens_conflict_but_equal_content_is_retry_safe() {
        let stale = WritePreconditions {
            expected_mtime_ns: Some(9),
            authority_version: Some(2),
            ..WritePreconditions::default()
        };
        assert_eq!(
            check_write_preconditions(10.into(), unnamed(3), false, &stale),
            Err(WritePreconditionError::Conflict)
        );
        assert_eq!(
            check_write_preconditions(10.into(), unnamed(3), true, &stale),
            Ok(())
        );
    }

    /// The whole matrix of the id on a write: each row is the object's id,
    /// the id the write names, whether the write's version and token are
    /// current, and the answer.
    #[test]
    fn epoch_on_a_write_is_compared_only_where_both_sides_name_one() {
        use WritePreconditionError::{Conflict, Required};

        let requested = |epoch: Option<&str>, current: bool| WritePreconditions {
            expected_mtime_ns: Some(if current { 10 } else { 9 }),
            authority_version: Some(if current { 3 } else { 2 }),
            authority_epoch: epoch.map(str::to_string),
            ..WritePreconditions::default()
        };
        let named = |epoch: Option<&'static str>| Some(LiveAuthority { version: 3, epoch });
        /// The object's id, the id the write names, whether the write's
        /// numbers are current, and the answer.
        type Row = (
            Option<&'static str>,
            Option<&'static str>,
            bool,
            Result<(), WritePreconditionError>,
        );
        let rows: [Row; 8] = [
            // The object's own id: the version and the token decide.
            (Some("a"), Some("a"), true, Ok(())),
            (Some("a"), Some("a"), false, Err(Conflict)),
            // Another object's id: a conflict whatever the numbers say.
            (Some("a"), Some("b"), true, Err(Conflict)),
            (Some("a"), Some("b"), false, Err(Conflict)),
            // No id named: as a write of the previous release.
            (Some("a"), None, true, Ok(())),
            (Some("a"), None, false, Err(Conflict)),
            // An authority that names no object compares none.
            (None, Some("b"), true, Ok(())),
            (None, Some("b"), false, Err(Conflict)),
        ];
        for (object, write, current, answer) in rows {
            assert_eq!(
                check_write_preconditions(
                    10.into(),
                    named(object),
                    false,
                    &requested(write, current)
                ),
                answer,
                "object {object:?}, write names {write:?}, current numbers: {current}"
            );
        }

        // Another object's id answers before a missing version or token is
        // asked for, and equal text passes whatever the id.
        let id_alone = WritePreconditions {
            authority_epoch: Some("b".into()),
            ..WritePreconditions::default()
        };
        assert_eq!(
            check_write_preconditions(10.into(), named(Some("a")), false, &id_alone),
            Err(Conflict)
        );
        assert_eq!(
            check_write_preconditions(10.into(), named(Some("a")), true, &id_alone),
            Ok(())
        );
        assert_eq!(
            check_write_preconditions(
                10.into(),
                named(Some("a")),
                false,
                &WritePreconditions {
                    authority_epoch: Some("a".into()),
                    ..WritePreconditions::default()
                }
            ),
            Err(Required),
            "the object's own id does not stand in for the version"
        );

        // No live authority takes the write: the id is not compared and the
        // disk token decides.
        assert_eq!(
            check_write_preconditions(10.into(), None, false, &requested(Some("b"), true)),
            Ok(())
        );
        assert_eq!(
            check_write_preconditions(10.into(), None, false, &requested(Some("b"), false)),
            Err(Conflict)
        );
        assert_eq!(
            check_write_preconditions(10.into(), None, false, &id_alone),
            Ok(())
        );
    }

    /// A session that holds no file time has none for a write to name: a
    /// write that names the session's object and its version says which text
    /// it replaces, and the version decides. A write that names no object,
    /// or an authority that names none, cannot tell this object's version
    /// from another's, and a session that holds a time still asks for it.
    #[test]
    fn a_session_that_holds_no_file_time_is_judged_by_its_object_and_version() {
        use WritePreconditionError::{Conflict, Required};

        let write =
            |epoch: Option<&str>, version: Option<u64>, token: Option<i64>| WritePreconditions {
                expected_mtime_ns: token,
                authority_version: version,
                authority_epoch: epoch.map(str::to_string),
                ..WritePreconditions::default()
            };
        /// The session's file time, its object's id, the write, the answer,
        /// and what the row is.
        type Row = (
            Option<i64>,
            Option<&'static str>,
            WritePreconditions,
            Result<(), WritePreconditionError>,
            &'static str,
        );
        let rows: [Row; 9] = [
            (
                None,
                Some("a"),
                write(Some("a"), Some(3), None),
                Ok(()),
                "its object and its version",
            ),
            (
                None,
                Some("a"),
                write(Some("a"), Some(2), None),
                Err(Conflict),
                "another version",
            ),
            (
                None,
                Some("a"),
                write(Some("b"), Some(3), None),
                Err(Conflict),
                "another object",
            ),
            (
                None,
                Some("a"),
                write(Some("a"), Some(3), Some(10)),
                Err(Conflict),
                "a file time the session does not hold",
            ),
            (
                None,
                Some("a"),
                write(None, Some(3), None),
                Err(Required),
                "no object named",
            ),
            (
                None,
                Some("a"),
                write(Some("a"), None, None),
                Err(Required),
                "no version named",
            ),
            (
                None,
                None,
                write(None, Some(3), None),
                Err(Required),
                "an authority that names no object",
            ),
            (
                None,
                None,
                write(Some("a"), Some(3), None),
                Err(Required),
                "an authority that names no object, whatever the write names",
            ),
            (
                Some(10),
                Some("a"),
                write(Some("a"), Some(3), None),
                Err(Required),
                "a session that holds a file time",
            ),
        ];
        for (time, object, requested, answer, row) in rows {
            assert_eq!(
                check_write_preconditions(
                    time,
                    Some(LiveAuthority {
                        version: 3,
                        epoch: object,
                    }),
                    false,
                    &requested,
                ),
                answer,
                "{row}"
            );
        }
    }
}
