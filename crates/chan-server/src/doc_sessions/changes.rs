//! ChangeSet JSON wire grammar and the UTF-16 applier for live doc
//! sessions.
//!
//! The grammar is pinned to `@codemirror/state`'s `ChangeSet.toJSON` /
//! `ChangeSet.fromJSON` (vendored copy under
//! `web/node_modules/@codemirror/state/dist/index.js`): a change set is
//! a JSON array of sections in document order, where a bare
//! non-negative integer `n` retains `n` UTF-16 code units, `[n]`
//! deletes `n` units, and `[n, "line0", "line1", ...]` replaces `n`
//! units with the lines joined by `"\n"` (so inserting a lone newline
//! is `[0, "", ""]`). Anything else is rejected at deserialization: a
//! malformed change set means a desynced or buggy client, and the doc
//! route closes that attach loudly rather than guessing.
//!
//! Positions count UTF-16 code units because that is CodeMirror's (and
//! JavaScript's) native string unit. The authority text stays a Rust
//! `String`: a `Vec<u16>` round-trip could silently rewrite content on
//! lossy conversion, and a rope is needless at the 2 MiB doc cap.
//! serde_json rejects unpaired surrogates, so client-inserted text is
//! always valid Unicode; the one CM-representable state a `String`
//! cannot hold (an edit boundary strictly inside a surrogate pair)
//! cannot be produced by interactive editing and is rejected as
//! [`ApplyError::SplitSurrogate`].
//!
//! Everything here is pure: no I/O, no tokio, no session state.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::fmt;
use std::ops::Range;

use chan_workspace::TEXT_WRITE_LIMIT;
use serde::de::{self, SeqAccess, Visitor};
use serde::ser::SerializeSeq;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// One section of a change set, in document order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Section {
    /// Keep the next `n` UTF-16 code units (`n` on the wire).
    Retain(u64),
    /// Replace the next `del` UTF-16 code units with `lines` joined by
    /// `"\n"` (`[del, lines...]` on the wire). A pure delete is an edit
    /// with no lines (`[del]`); a pure insert has `del == 0`.
    Edit { del: u64, lines: Vec<String> },
}

/// A CodeMirror `ChangeSet` in its `toJSON` wire form. The section
/// totals (retain + delete counts) must span the whole document; the
/// applier enforces that.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ChangeSetJson {
    pub sections: Vec<Section>,
}

/// One collab update: a change set plus the client id that produced
/// it. An `effects` field from the client is tolerated and dropped
/// (CodeMirror serializes shared store-effects there; the authority
/// does not interpret them and never re-broadcasts them).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateJson {
    #[serde(rename = "clientID")]
    pub client_id: String,
    pub changes: ChangeSetJson,
}

/// Result of a successful apply: the new document text plus its UTF-16
/// length, so callers keep the cached length without a recount.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Applied {
    pub text: String,
    pub len16: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ApplyError {
    /// A section boundary lands strictly inside a surrogate pair.
    #[error("change lands inside a surrogate pair at utf-16 offset {at}")]
    SplitSurrogate { at: u64 },
    /// The change set's section total does not span the document.
    #[error("change set spans {span} utf-16 units, document has {doc}")]
    LengthMismatch { span: u64, doc: u64 },
    /// The post-apply text would exceed the workspace text write limit.
    #[error("document would be {bytes} bytes, over the {limit} byte limit")]
    DocTooLarge { bytes: u64, limit: u64 },
}

/// UTF-16 code-unit length of a string.
pub fn utf16_len(s: &str) -> u64 {
    s.encode_utf16().count() as u64
}

/// Apply one change set to `doc` in a single forward pass.
///
/// `doc_len16` is the caller's cached UTF-16 length of `doc`; the
/// section totals are validated against it before any text work, and
/// the walk itself re-verifies against the real bytes. Pure: `doc` is
/// never modified, so a failed apply leaves the caller's text exactly
/// as it was.
pub fn apply(doc: &str, doc_len16: u64, cs: &ChangeSetJson) -> Result<Applied, ApplyError> {
    apply_with_limit(doc, doc_len16, cs, TEXT_WRITE_LIMIT)
}

/// Apply one change set under a caller-supplied semantic write budget.
pub fn apply_with_limit(
    doc: &str,
    doc_len16: u64,
    cs: &ChangeSetJson,
    limit: u64,
) -> Result<Applied, ApplyError> {
    // Saturating: an overflowing total cannot equal any real document
    // length (len16 <= 2 * byte length < u64::MAX).
    let span = cs
        .sections
        .iter()
        .map(|s| match s {
            Section::Retain(n) => *n,
            Section::Edit { del, .. } => *del,
        })
        .fold(0u64, u64::saturating_add);
    if span != doc_len16 {
        return Err(ApplyError::LengthMismatch {
            span,
            doc: doc_len16,
        });
    }

    let mut out = String::with_capacity(doc.len());
    let mut out_len16 = 0u64;
    let mut byte = 0usize;
    let mut pos16 = 0u64;

    for section in &cs.sections {
        match section {
            Section::Retain(n) => {
                let start = byte;
                advance(doc, &mut byte, &mut pos16, *n).map_err(|e| e.into_apply(span, doc))?;
                out.push_str(&doc[start..byte]);
                out_len16 += *n;
            }
            Section::Edit { del, lines } => {
                advance(doc, &mut byte, &mut pos16, *del).map_err(|e| e.into_apply(span, doc))?;
                let mut first = true;
                for line in lines {
                    if !first {
                        out.push('\n');
                        out_len16 += 1;
                    }
                    first = false;
                    out.push_str(line);
                    out_len16 += utf16_len(line);
                }
            }
        }
    }
    // The span pre-check makes this reachable only when `doc_len16`
    // disagrees with `doc` itself (a caller bug); report the truth.
    if byte != doc.len() {
        return Err(ApplyError::LengthMismatch {
            span,
            doc: utf16_len(doc),
        });
    }
    if out.len() as u64 > limit {
        return Err(ApplyError::DocTooLarge {
            bytes: out.len() as u64,
            limit,
        });
    }
    Ok(Applied {
        text: out,
        len16: out_len16,
    })
}

/// Apply a batch of updates in order, all-or-nothing: the first
/// failure aborts the batch, and because the whole path is pure the
/// caller's document is untouched unless every update applied.
// The session's push path applies per-update against its working copy;
// this batch form serves the reference and route tests.
#[allow(dead_code)]
pub fn apply_all(doc: &str, doc_len16: u64, updates: &[UpdateJson]) -> Result<Applied, ApplyError> {
    let mut applied = Applied {
        text: doc.to_owned(),
        len16: doc_len16,
    };
    for update in updates {
        applied = apply(&applied.text, applied.len16, &update.changes)?;
    }
    Ok(applied)
}

/// Express `old -> new` as a minimal whole-document replace: trim the
/// byte-level common prefix and suffix, backed off to char boundaries
/// (every char boundary is a UTF-16 boundary), and emit
/// retain / edit / retain. `apply(old, ..)` of the result yields `new`
/// exactly. Tests build a client's own edits with it.
#[cfg(test)]
pub fn replace_diff(old: &str, new: &str) -> ChangeSetJson {
    let mut sections = Vec::new();
    push_trimmed_replace(&mut sections, old, new);
    ChangeSetJson { sections }
}

// What `changeset_cost` charges a retain, an edit, and each line an edit
// inserts beyond its bytes.
const RETAIN_COST: usize = 8;
const EDIT_COST: usize = 8;
const LINE_COST: usize = 4;

/// Approximate wire bytes of a change set, for the session log's byte cap.
/// Exactness does not matter; the cap only bounds memory.
pub(crate) fn changeset_cost(cs: &ChangeSetJson) -> usize {
    cs.sections
        .iter()
        .map(|s| match s {
            Section::Retain(_) => RETAIN_COST,
            Section::Edit { lines, .. } => {
                EDIT_COST + lines.iter().map(|l| l.len() + LINE_COST).sum::<usize>()
            }
        })
        .sum()
}

/// The most items (lines, or the scalars of the merge's scalar pass) a diff
/// off the state lock may read, both sides together. A line costs the diff
/// about 130 bytes of maps and arrays.
const OFF_LOCK_ITEMS: usize = 1 << 18;
/// The steps of Myers' algorithm a diff off the state lock may take.
const OFF_LOCK_STEPS: usize = 1 << 26;
/// The largest edit distance a diff off the state lock measures. The pass to
/// distance `d` visits about `d * d / 2` diagonals, so this keeps the visits
/// alone within half of `OFF_LOCK_STEPS`.
const OFF_LOCK_MAX_D: usize = 1 << 13;
/// The most items a diff under the state lock may read.
const UNDER_LOCK_ITEMS: usize = 1 << 16;
/// The worst case of a diff under the state lock: its items times its edit
/// distance.
const UNDER_LOCK_STEPS: usize = 1 << 22;

/// What a diff may cost. Myers' algorithm takes up to the items it diffs
/// times their edit distance, and a 2 MiB text can hold a million lines, so
/// a diff runs only once its cost is known to fit. Its items are counted
/// before anything is allocated for them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffBudget {
    /// Off the session's state lock, on a blocking thread: up to 2^18 items,
    /// diffed outright when their count squared is within 2^26 steps, else
    /// once a forward pass of Myers' algorithm measures their edit distance
    /// within 2^13 in at most 2^26 steps.
    OffLock,
    /// Under the session's state lock: up to 2^16 items whose count times
    /// their edit distance, the diff's worst case, is within 2^22 steps.
    UnderLock,
}

impl DiffBudget {
    fn max_items(self) -> usize {
        match self {
            DiffBudget::OffLock => OFF_LOCK_ITEMS,
            DiffBudget::UnderLock => UNDER_LOCK_ITEMS,
        }
    }

    fn steps(self) -> usize {
        match self {
            DiffBudget::OffLock => OFF_LOCK_STEPS,
            DiffBudget::UnderLock => UNDER_LOCK_STEPS,
        }
    }

    /// The largest edit distance at which a diff of `len` items runs, and
    /// the steps the pass that measures it may take.
    fn probe(self, len: usize) -> (usize, usize) {
        match self {
            DiffBudget::OffLock => (OFF_LOCK_MAX_D, OFF_LOCK_STEPS),
            // The product bounds the pass too: it never takes more than
            // about `len * (2 * max_d + 1)` steps.
            DiffBudget::UnderLock => (UNDER_LOCK_STEPS / len, usize::MAX),
        }
    }
}

/// A whole-text replacement `old -> new` and the lines it changes: those
/// between the whole lines both texts begin with alike and the whole lines
/// they end with alike, where a line ends after its `\n`, so a `\r` is line
/// content. A last line without its `\n` reads as that line with one, so
/// lines added after it or removed from after it, or its newline alone, leave
/// it alike: the newline is then inserted or deleted after it with those
/// lines. Each change set built from it replaces whole changed lines and
/// retains the alike lines at both ends, and `apply(old, ..)` of it yields
/// `new` exactly.
pub(crate) struct ChangedLines<'a> {
    old: &'a str,
    new: &'a str,
    /// Bytes both texts begin with: their alike lines. Where one text is all
    /// alike lines, its last without the newline the other's has, the other's
    /// changed lines begin with that newline.
    head: usize,
    /// Bytes of the alike lines `old` ends with, after `head`.
    old_tail: usize,
    /// Bytes of the alike lines `new` ends with, after `head`: one more or
    /// one fewer than `old_tail` where one text's last line lacks the newline
    /// the other's has.
    new_tail: usize,
}

impl<'a> ChangedLines<'a> {
    pub(crate) fn of(old: &'a str, new: &'a str) -> Self {
        let (old_head, new_head) = alike_head(old, new);
        let head = old_head.min(new_head);
        let (old_tail, new_tail) = alike_tail(&old[head..], &new[head..]);
        Self {
            old,
            new,
            head,
            old_tail,
            new_tail,
        }
    }

    /// The changed lines of `old` and of `new`.
    fn regions(&self) -> (&'a str, &'a str) {
        (
            &self.old[self.head..self.old.len() - self.old_tail],
            &self.new[self.head..self.new.len() - self.new_tail],
        )
    }

    /// One replaced span per changed line hunk, or None when the line diff
    /// would cost more than `budget`.
    ///
    /// The hunks are those of `diffy`'s line diff (the diff the three-way
    /// merge uses) over the changed lines. Each hunk replaces its whole old
    /// lines with its whole new lines and the lines between hunks are
    /// retained. A client's unconfirmed edit outside every hunk then maps
    /// exactly; a deletion's part inside a hunk is consumed by it and never
    /// reaches a character of the new lines, so no two lines are joined and
    /// no character the writer wrote is deleted; an insertion inside a hunk
    /// lands at its edge.
    pub(crate) fn hunks(&self, budget: DiffBudget) -> Option<ChangeSetJson> {
        let (old_region, new_region) = self.regions();
        let mut sections = Vec::new();
        push_retain(&mut sections, utf16_len(&self.old[..self.head]));
        if old_region.is_empty() || new_region.is_empty() {
            // Lines only inserted or only deleted: the region is one hunk.
            push_lines(&mut sections, old_region, new_region);
        } else {
            if !region_diff_fits(old_region, new_region, budget) {
                return None;
            }
            // Only a region that ends its text can end without a newline. It
            // is copied with one to be diffed, so its last line is alike with
            // the same line, newline and all, in the other region.
            let (old_read, new_read) = (with_newline(old_region), with_newline(new_region));
            let patch = diffy::DiffOptions::new()
                .set_context_len(0)
                .create_patch(&old_read, &new_read);
            let mut old_lines = LineCursor::new(&old_read);
            let mut new_lines = LineCursor::new(&new_read);
            let mut retained_from = 0;
            for hunk in patch.hunks() {
                let old_hunk = hunk_lines(hunk.old_range());
                let new_hunk = hunk_lines(hunk.new_range());
                let (old_from, old_to) =
                    (old_lines.seek(old_hunk.start), old_lines.seek(old_hunk.end));
                let (new_from, new_to) =
                    (new_lines.seek(new_hunk.start), new_lines.seek(new_hunk.end));
                push_retain(&mut sections, utf16_len(&old_read[retained_from..old_from]));
                push_lines(
                    &mut sections,
                    &old_read[old_from..old_to],
                    &new_read[new_from..new_to],
                );
                retained_from = old_to;
            }
            push_retain(&mut sections, utf16_len(&old_read[retained_from..]));
            drop_supplied_newlines(
                &mut sections,
                old_read.len() > old_region.len(),
                new_read.len() > new_region.len(),
            );
        }
        self.push_tail(&mut sections);
        Some(ChangeSetJson { sections })
    }

    /// All the changed lines as one replaced span: every changed old line by
    /// every changed new line, whole. An unconfirmed edit outside it maps
    /// exactly and one inside it is consumed as inside a hunk, so it never
    /// joins two lines either; what it costs beside the hunks is the kept
    /// lines between them, consumed too.
    pub(crate) fn span(&self) -> ChangeSetJson {
        let (old_region, new_region) = self.regions();
        let mut sections = Vec::new();
        push_retain(&mut sections, utf16_len(&self.old[..self.head]));
        push_lines(&mut sections, old_region, new_region);
        self.push_tail(&mut sections);
        ChangeSetJson { sections }
    }

    /// What `span` costs by `changeset_cost`, counted without building it: a
    /// retain for each end whose alike lines hold anything, one edit of the
    /// changed new lines, which `split('\n')` cuts into one more line than
    /// they hold newlines, every byte but the newlines kept, and the edit of
    /// the newline a last line lacks, inserted as two empty lines or deleted.
    /// Equal texts are all head, one retain.
    pub(crate) fn span_cost(&self) -> usize {
        let (old_region, new_region) = self.regions();
        let retains =
            RETAIN_COST * (usize::from(self.head > 0) + usize::from(self.kept_tail() > 0));
        let edit = if !new_region.is_empty() {
            let newlines = new_region.bytes().filter(|&byte| byte == b'\n').count();
            EDIT_COST + new_region.len() - newlines + LINE_COST * (newlines + 1)
        } else if !old_region.is_empty() {
            EDIT_COST
        } else {
            0
        };
        let newline = match self.new_tail.cmp(&self.old_tail) {
            Ordering::Greater => EDIT_COST + 2 * LINE_COST,
            Ordering::Less => EDIT_COST,
            Ordering::Equal => 0,
        };
        retains + edit + newline
    }

    /// Bytes of the alike lines both texts end with, but for the newline
    /// one of their last lines lacks.
    fn kept_tail(&self) -> usize {
        self.old_tail.min(self.new_tail)
    }

    /// Retain the alike lines both texts end with, then insert the newline
    /// `old`'s last line lacks, or delete the one `new`'s lacks.
    fn push_tail(&self, sections: &mut Vec<Section>) {
        let from = self.old.len() - self.old_tail;
        push_retain(
            sections,
            utf16_len(&self.old[from..from + self.kept_tail()]),
        );
        match self.new_tail.cmp(&self.old_tail) {
            Ordering::Greater => sections.push(Section::Edit {
                del: 0,
                lines: vec![String::new(), String::new()],
            }),
            Ordering::Less => sections.push(Section::Edit {
                del: 1,
                lines: Vec::new(),
            }),
            Ordering::Equal => {}
        }
    }
}

/// `old -> new` as its line hunks within `budget`.
#[cfg(test)]
pub fn line_hunk_diff(old: &str, new: &str, budget: DiffBudget) -> Option<ChangeSetJson> {
    ChangedLines::of(old, new).hunks(budget)
}

/// Whether a line diff of the whole of `old` against the whole of `new`, as
/// the three-way merge runs one, stays within `budget`. That diff reads
/// every line of both texts, so their line counts together are held to the
/// budget's, and its work to the region between their common lines.
pub(crate) fn line_diff_fits(old: &str, new: &str, budget: DiffBudget) -> bool {
    if count_lines(old) + count_lines(new) > budget.max_items() {
        return false;
    }
    let head = common_head(old, new);
    let tail = common_tail(&old[head..], &new[head..]);
    region_diff_fits(
        &old[head..old.len() - tail],
        &new[head..new.len() - tail],
        budget,
    )
}

/// Whether a diff of the scalars of `old` against those of `new`, one item a
/// scalar, stays within `budget`. The scalars are counted before any is
/// collected, so sides past what the budget counts or measures cost only
/// that count.
pub(crate) fn scalar_diff_fits(old: &str, new: &str, budget: DiffBudget) -> bool {
    let (n, m) = (old.chars().count(), new.chars().count());
    fits_by_length(n, m, budget).unwrap_or_else(|| {
        let old: Vec<char> = old.chars().collect();
        let new: Vec<char> = new.chars().collect();
        let (max_d, max_steps) = budget.probe(n + m);
        edit_distance_within(&old, &new, max_d, max_steps)
    })
}

/// Whether diffing the lines of `old` against those of `new` stays within
/// `budget`. The lines are counted before anything is allocated for them,
/// so a region past the budget's line count, or whose counts alone put its
/// edit distance past what the budget measures, costs only that count.
fn region_diff_fits(old: &str, new: &str, budget: DiffBudget) -> bool {
    let (n, m) = (count_lines(old), count_lines(new));
    if let Some(fits) = fits_by_length(n, m, budget) {
        return fits;
    }
    let mut ids = HashMap::with_capacity(n + m);
    let old = line_ids(&mut ids, old, n);
    let new = line_ids(&mut ids, new, m);
    let (max_d, max_steps) = budget.probe(n + m);
    edit_distance_within(&old, &new, max_d, max_steps)
}

/// Whether a diff of `n` items against `m` fits `budget` when the lengths
/// alone decide it, None when a pass has to measure it. More items than the
/// budget reads never fit, whatever either side holds. Within that, one
/// empty side is no diff at all; a worst case (their count squared) within
/// the budget's steps fits whatever they hold; lengths apart by more than
/// the largest edit distance the budget measures do not fit.
fn fits_by_length(n: usize, m: usize, budget: DiffBudget) -> Option<bool> {
    let len = n + m;
    if len > budget.max_items() {
        return Some(false);
    }
    if n == 0 || m == 0 || len.saturating_mul(len) <= budget.steps() {
        return Some(true);
    }
    if n.abs_diff(m) > budget.probe(len).0 {
        return Some(false);
    }
    None
}

/// The byte length of the whole lines `old` and `new` begin with alike.
fn common_head(old: &str, new: &str) -> usize {
    old.split_inclusive('\n')
        .zip(new.split_inclusive('\n'))
        .take_while(|(a, b)| a == b)
        .map(|(line, _)| line.len())
        .sum()
}

/// The byte length of the whole lines `old` and `new` end with alike.
fn common_tail(old: &str, new: &str) -> usize {
    old.split_inclusive('\n')
        .rev()
        .zip(new.split_inclusive('\n').rev())
        .take_while(|(a, b)| a == b)
        .map(|(line, _)| line.len())
        .sum()
}

/// The byte lengths, in `old` and in `new`, of the whole lines both begin
/// with alike: equal, or equal but for the newline one text's last line
/// lacks.
fn alike_head(old: &str, new: &str) -> (usize, usize) {
    alike_lines(old.split_inclusive('\n'), new.split_inclusive('\n'))
}

/// The byte lengths, in `old` and in `new`, of the whole lines both end with
/// alike, as `alike_head` reads them.
fn alike_tail(old: &str, new: &str) -> (usize, usize) {
    alike_lines(
        old.split_inclusive('\n').rev(),
        new.split_inclusive('\n').rev(),
    )
}

fn alike_lines<'a>(
    old: impl Iterator<Item = &'a str>,
    new: impl Iterator<Item = &'a str>,
) -> (usize, usize) {
    let content = |line: &'a str| line.strip_suffix('\n').unwrap_or(line);
    old.zip(new)
        .take_while(|&(old, new)| content(old) == content(new))
        .fold((0, 0), |(old_len, new_len), (old, new)| {
            (old_len + old.len(), new_len + new.len())
        })
}

/// `region` with a newline after its last line where it has none.
fn with_newline(region: &str) -> Cow<'_, str> {
    if region.is_empty() || region.ends_with('\n') {
        Cow::Borrowed(region)
    } else {
        Cow::Owned(format!("{region}\n"))
    }
}

/// Turn `sections`, which change a text into another as each was read, a
/// newline supplied after its last line where `old_supplied` and
/// `new_supplied` say, into the change of the texts as they are. Every
/// section edge is a line edge of the texts as read, so a supplied newline is
/// retained or replaced with its whole line. The last unit read is the old
/// text's supplied newline: replaced, one fewer is deleted; retained, its line
/// is kept and the newline after it inserted instead. The last unit written
/// is the new text's: inserted, one fewer is inserted; retained, the newline
/// of the old text it was is deleted instead.
fn drop_supplied_newlines(sections: &mut Vec<Section>, old_supplied: bool, new_supplied: bool) {
    if old_supplied {
        let read = sections
            .iter()
            .rposition(|section| !matches!(section, Section::Edit { del: 0, .. }));
        if let Some(at) = read {
            match &mut sections[at] {
                Section::Edit { del, .. } => *del -= 1,
                Section::Retain(n) => {
                    *n -= 1;
                    match sections.get_mut(at + 1) {
                        Some(Section::Edit { lines, .. }) => lines.insert(0, String::new()),
                        _ => sections.insert(
                            at + 1,
                            Section::Edit {
                                del: 0,
                                lines: vec![String::new(), String::new()],
                            },
                        ),
                    }
                }
            }
        }
    }
    if new_supplied {
        let written = sections.iter().rposition(|section| match section {
            Section::Retain(n) => *n > 0,
            Section::Edit { lines, .. } => !lines.is_empty(),
        });
        if let Some(at) = written {
            match &mut sections[at] {
                Section::Edit { lines, .. } => {
                    lines.pop();
                    if lines.len() == 1 && lines[0].is_empty() {
                        lines.clear();
                    }
                }
                Section::Retain(n) => {
                    *n -= 1;
                    match sections.get_mut(at + 1) {
                        Some(Section::Edit { del, .. }) => *del += 1,
                        _ => sections.insert(
                            at + 1,
                            Section::Edit {
                                del: 1,
                                lines: Vec::new(),
                            },
                        ),
                    }
                }
            }
        }
    }
    sections.retain(|section| match section {
        Section::Retain(n) => *n > 0,
        Section::Edit { del, lines } => *del > 0 || !lines.is_empty(),
    });
}

/// The lines of `text` as `split_inclusive('\n')` cuts them, counted
/// without allocating.
fn count_lines(text: &str) -> usize {
    let newlines = text.bytes().filter(|&byte| byte == b'\n').count();
    newlines + usize::from(!text.is_empty() && !text.ends_with('\n'))
}

/// Each of the `lines` lines of `text` as an id, equal for equal lines, so
/// the measure compares numbers.
fn line_ids<'a>(ids: &mut HashMap<&'a str, usize>, text: &'a str, lines: usize) -> Vec<usize> {
    let mut out = Vec::with_capacity(lines);
    for line in text.split_inclusive('\n') {
        let next = ids.len();
        out.push(*ids.entry(line).or_insert(next));
    }
    out
}

/// Byte offsets of a text's lines, reached in increasing order.
struct LineCursor<'a> {
    lines: std::str::SplitInclusive<'a, char>,
    line: usize,
    byte: usize,
}

impl<'a> LineCursor<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            lines: text.split_inclusive('\n'),
            line: 0,
            byte: 0,
        }
    }

    /// The byte offset where line `line` starts (the text's length past its
    /// last line). `line` never goes back.
    fn seek(&mut self, line: usize) -> usize {
        while self.line < line {
            self.byte += self.lines.next().map_or(0, str::len);
            self.line += 1;
        }
        self.byte
    }
}

/// Append a retain of `n` units, merged into a retain that ends the list.
fn push_retain(sections: &mut Vec<Section>, n: u64) {
    if n == 0 {
        return;
    }
    match sections.last_mut() {
        Some(Section::Retain(last)) => *last += n,
        _ => sections.push(Section::Retain(n)),
    }
}

/// Append whole lines `old -> new` as one replaced span, nothing of either
/// retained, or nothing when both are empty.
fn push_lines(sections: &mut Vec<Section>, old: &str, new: &str) {
    if old.is_empty() && new.is_empty() {
        return;
    }
    sections.push(Section::Edit {
        del: utf16_len(old),
        lines: split_lines(new),
    });
}

/// `text` as the lines of an edit: none for an empty text, which makes the
/// edit a pure deletion.
fn split_lines(text: &str) -> Vec<String> {
    if text.is_empty() {
        Vec::new()
    } else {
        text.split('\n').map(str::to_owned).collect()
    }
}

/// Append `old -> new` as retain / edit / retain: the byte-level common
/// prefix and suffix, backed off to char boundaries, are retained and
/// the rest is one replaced span.
#[cfg(test)]
fn push_trimmed_replace(sections: &mut Vec<Section>, old: &str, new: &str) {
    let old_b = old.as_bytes();
    let new_b = new.as_bytes();

    let mut prefix = old_b.iter().zip(new_b).take_while(|(a, b)| a == b).count();
    while prefix > 0 && (!old.is_char_boundary(prefix) || !new.is_char_boundary(prefix)) {
        prefix -= 1;
    }

    let max_suffix = old.len().min(new.len()) - prefix;
    let mut suffix = (0..max_suffix)
        .take_while(|i| old_b[old.len() - 1 - i] == new_b[new.len() - 1 - i])
        .count();
    while suffix > 0
        && (!old.is_char_boundary(old.len() - suffix) || !new.is_char_boundary(new.len() - suffix))
    {
        suffix -= 1;
    }

    let mid_old = &old[prefix..old.len() - suffix];
    let mid_new = &new[prefix..new.len() - suffix];

    push_retain(sections, utf16_len(&old[..prefix]));
    if !mid_old.is_empty() || !mid_new.is_empty() {
        sections.push(Section::Edit {
            del: utf16_len(mid_old),
            lines: split_lines(mid_new),
        });
    }
    push_retain(sections, utf16_len(&old[old.len() - suffix..]));
}

/// A hunk's lines as a 0-based range. diffy's ranges are unified diff's:
/// counted from 1, with an empty range naming the line before it.
fn hunk_lines(range: diffy::HunkRange) -> Range<usize> {
    let start = if range.is_empty() {
        range.start()
    } else {
        range.start() - 1
    };
    start..start + range.len()
}

/// Whether the forward pass of Myers' greedy algorithm ("An O(ND)
/// Difference Algorithm and Its Variations", 1986) shows, within
/// `max_steps`, that the shortest script of deletions and insertions turning
/// `a` into `b` has at most `max_d` of them. A step is a diagonal visited or
/// an item compared along it; the pass to distance `max_d` takes at most
/// `(N + M) * (2 * max_d + 1)` of them.
fn edit_distance_within<T: PartialEq>(a: &[T], b: &[T], max_d: usize, max_steps: usize) -> bool {
    let (n, m) = (a.len(), b.len());
    // The furthest x reached on each diagonal k = x - y, at k + offset.
    let offset = max_d as isize + 1;
    let mut furthest = vec![0usize; 2 * max_d + 3];
    let mut steps = 0usize;
    for d in 0..=max_d as isize {
        for k in (-d..=d).step_by(2) {
            let at = (k + offset) as usize;
            let mut x = if k == -d || (k != d && furthest[at - 1] < furthest[at + 1]) {
                furthest[at + 1]
            } else {
                furthest[at - 1] + 1
            };
            // A path on diagonal k never has x below k.
            let mut y = (x as isize - k) as usize;
            let start = x;
            while x < n && y < m && a[x] == b[y] {
                x += 1;
                y += 1;
            }
            steps = steps.saturating_add(1 + x - start);
            if steps > max_steps {
                return false;
            }
            furthest[at] = x;
            if x >= n && y >= m {
                return true;
            }
        }
    }
    false
}

enum AdvanceErr {
    Eof,
    Split { at: u64 },
}

impl AdvanceErr {
    fn into_apply(self, span: u64, doc: &str) -> ApplyError {
        match self {
            // Only reachable when the caller's cached length overstates
            // the document; see the equivalent check in `apply`.
            AdvanceErr::Eof => ApplyError::LengthMismatch {
                span,
                doc: utf16_len(doc),
            },
            AdvanceErr::Split { at } => ApplyError::SplitSurrogate { at },
        }
    }
}

/// Move `byte` / `pos16` forward by `n` UTF-16 code units, requiring
/// the landing point to be a scalar-value boundary.
fn advance(doc: &str, byte: &mut usize, pos16: &mut u64, n: u64) -> Result<(), AdvanceErr> {
    let mut remaining = n;
    let mut chars = doc[*byte..].chars();
    while remaining > 0 {
        let ch = chars.next().ok_or(AdvanceErr::Eof)?;
        let units = ch.len_utf16() as u64;
        if units > remaining {
            return Err(AdvanceErr::Split {
                at: *pos16 + remaining,
            });
        }
        remaining -= units;
        *pos16 += units;
        *byte += ch.len_utf8();
    }
    Ok(())
}

impl Serialize for Section {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Section::Retain(n) => serializer.serialize_u64(*n),
            Section::Edit { del, lines } => {
                let mut seq = serializer.serialize_seq(Some(1 + lines.len()))?;
                seq.serialize_element(del)?;
                for line in lines {
                    seq.serialize_element(line)?;
                }
                seq.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for Section {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct SectionVisitor;

        impl<'de> Visitor<'de> for SectionVisitor {
            type Value = Section;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a non-negative retain count or a [deleted, \"line0\", ...] array")
            }

            fn visit_u64<E: de::Error>(self, n: u64) -> Result<Section, E> {
                Ok(Section::Retain(n))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Section, A::Error> {
                let del: u64 = seq
                    .next_element()?
                    .ok_or_else(|| de::Error::invalid_length(0, &"a non-empty section array"))?;
                let mut lines = Vec::new();
                while let Some(line) = seq.next_element::<String>()? {
                    lines.push(line);
                }
                Ok(Section::Edit { del, lines })
            }
        }

        deserializer.deserialize_any(SectionVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // What the session logs for a whole-text replacement, built from the
    // diffs here; the mapping fixture is recorded through it.
    use crate::doc_sessions::{synthetic_changes, DISK_CLIENT};

    fn parse(json: &str) -> ChangeSetJson {
        serde_json::from_str(json).expect("valid change set json")
    }

    // ---- grammar pins ----

    #[test]
    fn grammar_round_trips_the_pinned_wire_form() {
        let cs = ChangeSetJson {
            sections: vec![
                Section::Retain(3),
                Section::Edit {
                    del: 1,
                    lines: vec![],
                },
                Section::Edit {
                    del: 2,
                    lines: vec!["ab".into(), String::new()],
                },
                Section::Retain(4),
            ],
        };
        let wire = r#"[3,[1],[2,"ab",""],4]"#;
        assert_eq!(serde_json::to_string(&cs).unwrap(), wire);
        assert_eq!(parse(wire), cs);
        assert_eq!(parse("[]"), ChangeSetJson::default());
        assert_eq!(parse("[5]").sections, vec![Section::Retain(5)]);
    }

    #[test]
    fn grammar_rejects_malformed_sections() {
        for json in [
            "5", // not an array
            "{}",
            "\"x\"",
            "[[]]",      // empty section
            "[[\"a\"]]", // first element not a number
            "[[1,2]]",   // non-string after the delete count
            "[[1,\"a\",2]]",
            "[-1]",  // negative retain
            "[1.5]", // fractional retain
            "[[-1]]",
            "[[1.5,\"a\"]]",
            "[true]",
            "[null]",
            "[[1,null]]",
        ] {
            assert!(
                serde_json::from_str::<ChangeSetJson>(json).is_err(),
                "should reject {json}"
            );
        }
    }

    #[test]
    fn single_newline_insert_is_zero_del_two_empty_lines() {
        let cs = parse(r#"[1,[0,"",""],1]"#);
        assert_eq!(apply("ab", 2, &cs).unwrap().text, "a\nb");
        assert_eq!(replace_diff("ab", "a\nb"), cs);
        assert_eq!(apply("", 0, &parse(r#"[[0,"",""]]"#)).unwrap().text, "\n");
    }

    #[test]
    fn update_tolerates_and_drops_effects() {
        let update: UpdateJson = serde_json::from_str(
            r#"{"clientID":"c1","changes":[[0,"hi"]],"effects":["opaque",1]}"#,
        )
        .unwrap();
        assert_eq!(update.client_id, "c1");
        assert_eq!(
            serde_json::to_string(&update).unwrap(),
            r#"{"clientID":"c1","changes":[[0,"hi"]]}"#
        );
    }

    // ---- applier ----

    #[test]
    fn applies_across_two_unit_chars() {
        // U+1F600: one char, four UTF-8 bytes, two UTF-16 units.
        let doc = "a\u{1f600}b";
        assert_eq!(utf16_len(doc), 4);
        let applied = apply(doc, 4, &parse(r#"[1,[2,"X"],1]"#)).unwrap();
        assert_eq!(applied.text, "aXb");
        assert_eq!(applied.len16, 3);
        assert_eq!(apply(doc, 4, &parse("[4]")).unwrap().text, doc);
    }

    #[test]
    fn applies_cjk_combining_and_zwj() {
        // CJK stays one unit each.
        let cjk = "\u{6f22}\u{5b57}";
        assert_eq!(utf16_len(cjk), 2);
        let applied = apply(cjk, 2, &parse(r#"[[1,"\u548c"],1]"#)).unwrap();
        assert_eq!(applied.text, "\u{548c}\u{5b57}");

        // A combining mark is its own unit and independently deletable.
        let accented = "e\u{301}";
        assert_eq!(utf16_len(accented), 2);
        assert_eq!(apply(accented, 2, &parse("[1,[1]]")).unwrap().text, "e");

        // ZWJ sequence: U+1F468 (2) + U+200D (1) + U+1F469 (2).
        let family = "\u{1f468}\u{200d}\u{1f469}";
        assert_eq!(utf16_len(family), 5);
        let applied = apply(family, 5, &parse("[2,[1],2]")).unwrap();
        assert_eq!(applied.text, "\u{1f468}\u{1f469}");
        assert_eq!(applied.len16, 4);
    }

    #[test]
    fn insert_spanning_newlines_delete_to_empty_insert_into_empty() {
        let applied = apply("", 0, &parse(r#"[[0,"l1","l2","l3"]]"#)).unwrap();
        assert_eq!(applied.text, "l1\nl2\nl3");
        assert_eq!(applied.len16, 8);
        assert_eq!(apply("abc", 3, &parse("[[3]]")).unwrap().text, "");
        assert_eq!(
            apply("", 0, &parse(r#"[[0,"hello"]]"#)).unwrap().text,
            "hello"
        );
        assert_eq!(apply("", 0, &parse("[]")).unwrap().text, "");
    }

    #[test]
    fn rejects_surrogate_splits() {
        let doc = "a\u{1f600}b"; // units: 'a' | high | low | 'b'
        assert_eq!(
            apply(doc, 4, &parse("[2,[1],1]")),
            Err(ApplyError::SplitSurrogate { at: 2 })
        );
        assert_eq!(
            apply(doc, 4, &parse("[1,[1],2]")),
            Err(ApplyError::SplitSurrogate { at: 2 })
        );
    }

    #[test]
    fn rejects_length_mismatch_both_directions() {
        assert_eq!(
            apply("abc", 3, &parse("[2]")),
            Err(ApplyError::LengthMismatch { span: 2, doc: 3 })
        );
        assert_eq!(
            apply("abc", 3, &parse("[4]")),
            Err(ApplyError::LengthMismatch { span: 4, doc: 3 })
        );
        // A section total that overflows u64 cannot span any document.
        let cs = ChangeSetJson {
            sections: vec![Section::Retain(u64::MAX), Section::Retain(u64::MAX)],
        };
        assert!(matches!(
            apply("abc", 3, &cs),
            Err(ApplyError::LengthMismatch { .. })
        ));
        // Stale cached length: the pre-check passes, the walk runs out
        // of document and reports the real length.
        assert_eq!(
            apply("a", 2, &parse("[2]")),
            Err(ApplyError::LengthMismatch { span: 2, doc: 1 })
        );
    }

    #[test]
    fn rejects_oversized_result() {
        let line = "x".repeat(chan_workspace::TEXT_WRITE_LIMIT as usize + 1);
        let cs = ChangeSetJson {
            sections: vec![Section::Edit {
                del: 0,
                lines: vec![line],
            }],
        };
        assert!(matches!(
            apply("", 0, &cs),
            Err(ApplyError::DocTooLarge { .. })
        ));
    }

    #[test]
    fn apply_all_is_all_or_nothing() {
        let updates: Vec<UpdateJson> = serde_json::from_str(
            r#"[{"clientID":"c1","changes":[[0,"ab"]]},{"clientID":"c2","changes":[1,[1,"X"]]}]"#,
        )
        .unwrap();
        let applied = apply_all("", 0, &updates).unwrap();
        assert_eq!(applied.text, "aX");
        assert_eq!(applied.len16, 2);

        // The second update's span does not match the doc the first
        // produces, so the whole batch fails.
        let updates: Vec<UpdateJson> = serde_json::from_str(
            r#"[{"clientID":"c1","changes":[[0,"ab"]]},{"clientID":"c1","changes":[9]}]"#,
        )
        .unwrap();
        assert_eq!(
            apply_all("", 0, &updates),
            Err(ApplyError::LengthMismatch { span: 9, doc: 2 })
        );
    }

    // ---- replace_diff ----

    #[test]
    fn replace_diff_emits_trimmed_retain_edit_retain() {
        assert_eq!(
            replace_diff("abc", "abc").sections,
            vec![Section::Retain(3)]
        );
        assert_eq!(replace_diff("", ""), ChangeSetJson::default());
        assert_eq!(replace_diff("ab", "aXb"), parse(r#"[1,[0,"X"],1]"#));
        assert_eq!(replace_diff("aXb", "ab"), parse("[1,[1],1]"));
        assert_eq!(replace_diff("aa", "a"), parse("[1,[1]]"));
    }

    #[test]
    fn replace_diff_backs_off_to_char_boundaries() {
        // e-acute vs e-grave share their first UTF-8 byte; the trim
        // must not stop inside the char.
        let cs = replace_diff("a\u{e9}b", "a\u{e8}b");
        assert_eq!(
            cs.sections,
            vec![
                Section::Retain(1),
                Section::Edit {
                    del: 1,
                    lines: vec!["\u{e8}".into()],
                },
                Section::Retain(1),
            ]
        );

        // Two emoji sharing three of four UTF-8 bytes: the whole char
        // is replaced, never a byte prefix.
        let cs = replace_diff("\u{1f600}", "\u{1f601}");
        assert_eq!(
            cs.sections,
            vec![Section::Edit {
                del: 2,
                lines: vec!["\u{1f601}".into()],
            }]
        );

        // Common multibyte suffix is retained whole.
        let cs = replace_diff("x\u{1f600}", "y\u{1f600}");
        assert_eq!(
            cs.sections,
            vec![
                Section::Edit {
                    del: 1,
                    lines: vec!["y".into()],
                },
                Section::Retain(2),
            ]
        );
    }

    // ---- seeded randomized cross-check ----

    /// Deterministic xorshift64* so the randomized suites stay
    /// reproducible with zero new dependencies.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            self.0 = x;
            x.wrapping_mul(0x2545_f491_4f6c_dd1d)
        }

        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    /// ASCII, Latin-1, CJK, combining mark, ZWJ, and three astral
    /// (two-unit) chars, plus newlines to exercise line splitting.
    const POOL: &[char] = &[
        'a',
        'b',
        'Z',
        '0',
        ' ',
        '\n',
        '\t',
        '\u{e9}',
        '\u{6f22}',
        '\u{301}',
        '\u{200d}',
        '\u{1f600}',
        '\u{1f469}',
        '\u{1d54f}',
    ];

    fn random_string(rng: &mut Rng, max_chars: usize) -> String {
        let len = rng.below(max_chars + 1);
        (0..len).map(|_| POOL[rng.below(POOL.len())]).collect()
    }

    fn random_lines(rng: &mut Rng) -> Vec<String> {
        random_string(rng, 6)
            .split('\n')
            .map(str::to_owned)
            .collect()
    }

    /// Random change set with char-aligned section boundaries, so it is
    /// always valid against `doc`.
    fn random_changeset(rng: &mut Rng, doc: &str) -> ChangeSetJson {
        let chars: Vec<char> = doc.chars().collect();
        let mut sections = Vec::new();
        let mut i = 0;
        while i < chars.len() {
            let take = 1 + rng.below((chars.len() - i).min(5));
            let seg16 = chars[i..i + take]
                .iter()
                .map(|c| c.len_utf16() as u64)
                .sum();
            i += take;
            sections.push(match rng.below(3) {
                0 => Section::Retain(seg16),
                1 => Section::Edit {
                    del: seg16,
                    lines: vec![],
                },
                _ => Section::Edit {
                    del: seg16,
                    lines: random_lines(rng),
                },
            });
        }
        if rng.below(3) == 0 {
            sections.push(Section::Edit {
                del: 0,
                lines: random_lines(rng),
            });
        }
        ChangeSetJson { sections }
    }

    /// Naive reference applier: the document as raw UTF-16 units,
    /// sections applied by unit counts alone.
    fn reference_apply(doc: &str, cs: &ChangeSetJson) -> Vec<u16> {
        let units: Vec<u16> = doc.encode_utf16().collect();
        let mut out = Vec::new();
        let mut idx = 0usize;
        for section in &cs.sections {
            match section {
                Section::Retain(n) => {
                    out.extend_from_slice(&units[idx..idx + *n as usize]);
                    idx += *n as usize;
                }
                Section::Edit { del, lines } => {
                    idx += *del as usize;
                    out.extend(lines.join("\n").encode_utf16());
                }
            }
        }
        assert_eq!(idx, units.len(), "generated sections must span the doc");
        out
    }

    #[test]
    fn randomized_apply_matches_utf16_reference() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        for _ in 0..500 {
            let doc = random_string(&mut rng, 40);
            let cs = random_changeset(&mut rng, &doc);
            let expected = reference_apply(&doc, &cs);
            let applied = apply(&doc, utf16_len(&doc), &cs).expect("valid random set applies");
            assert_eq!(applied.text.encode_utf16().collect::<Vec<u16>>(), expected);
            assert_eq!(applied.len16, utf16_len(&applied.text));

            let json = serde_json::to_string(&cs).unwrap();
            assert_eq!(serde_json::from_str::<ChangeSetJson>(&json).unwrap(), cs);
        }
    }

    #[test]
    fn randomized_replace_diff_round_trips() {
        let mut rng = Rng(0x0123_4567_89ab_cdef);
        for _ in 0..500 {
            let old = random_string(&mut rng, 40);
            let new = random_string(&mut rng, 40);
            let cs = replace_diff(&old, &new);
            let applied = apply(&old, utf16_len(&old), &cs).expect("replace_diff applies");
            assert_eq!(applied.text, new);
            assert_eq!(applied.len16, utf16_len(&new));
        }
    }

    // ---- line_hunk_diff ----

    /// Line content: no newline. ASCII, Latin-1, CJK, a combining mark, ZWJ
    /// and astral chars, and `\r` where the pair may hold one: an HTTP save
    /// reaches the session as the client sent it.
    const LINE_POOL: &[char] = &[
        'a',
        'b',
        'Z',
        ' ',
        '\t',
        '\u{e9}',
        '\u{6f22}',
        '\u{301}',
        '\u{200d}',
        '\u{1f600}',
        '\u{1d54f}',
    ];

    fn line_char(rng: &mut Rng, cr: bool) -> char {
        if cr && rng.below(8) == 0 {
            '\r'
        } else {
            LINE_POOL[rng.below(LINE_POOL.len())]
        }
    }

    fn random_line_text(rng: &mut Rng, max_chars: usize, cr: bool) -> String {
        random_line_between(rng, 0, max_chars, cr)
    }

    fn random_line_between(rng: &mut Rng, min_chars: usize, max_chars: usize, cr: bool) -> String {
        let len = min_chars + rng.below(max_chars - min_chars + 1);
        (0..len).map(|_| line_char(rng, cr)).collect()
    }

    /// How long a generated pair's lines run, in characters past their tag:
    /// at least `min`, at most `kept` on a kept line and `changed` on a
    /// changed one.
    #[derive(Clone, Copy)]
    struct Widths {
        min: usize,
        kept: usize,
        changed: usize,
    }

    /// Short lines, so hunks sit close together.
    const SHORT: Widths = Widths {
        min: 0,
        kept: 4,
        changed: 5,
    };

    /// Lines as long as prose and code lines run.
    const LONG: Widths = Widths {
        min: 16,
        kept: 72,
        changed: 72,
    };

    /// `line_hunk_diff` within the budget it gets off the lock, for a pair
    /// small enough to fit it.
    fn hunks_of(old: &str, new: &str) -> ChangeSetJson {
        line_hunk_diff(old, new, DiffBudget::OffLock)
            .unwrap_or_else(|| panic!("{old:?} -> {new:?} is past the budget"))
    }

    fn edits(cs: &ChangeSetJson) -> usize {
        cs.sections
            .iter()
            .filter(|section| matches!(section, Section::Edit { .. }))
            .count()
    }

    /// A line no writer touched, at its UTF-16 offset in each text.
    #[derive(Debug, Clone, Copy)]
    struct KeptLine {
        old16: u64,
        new16: u64,
        len16: u64,
    }

    struct Pair {
        old: String,
        new: String,
        kept: Vec<KeptLine>,
    }

    /// A pair built from blocks whose untouched lines are known. A kept
    /// line is unique (it opens with its own `k<n>:`) and a changed
    /// region's lines open with `r<n>:`, so no line of a region equals a
    /// kept line or another region's line, and every line diff keeps all
    /// the kept lines. Inside a region lines repeat, so its hunks are
    /// ambiguous, and a region that ends the text may end it with no
    /// newline on either side.
    fn structured_pair(rng: &mut Rng, cr: bool) -> Pair {
        let mut pair = Pair {
            old: String::new(),
            new: String::new(),
            kept: Vec::new(),
        };
        let (mut keys, mut regions) = (0, 0);
        // Byte length of each text through its last kept line.
        let mut kept_end = (0, 0);
        let mut last_kept = false;
        for _ in 0..1 + rng.below(6) {
            last_kept = rng.below(2) == 0;
            if last_kept {
                for _ in 0..1 + rng.below(2) {
                    let line = format!("k{keys}:{}\n", random_line_text(rng, 4, cr));
                    keys += 1;
                    pair.kept.push(KeptLine {
                        old16: utf16_len(&pair.old),
                        new16: utf16_len(&pair.new),
                        len16: utf16_len(&line),
                    });
                    pair.old.push_str(&line);
                    pair.new.push_str(&line);
                }
                kept_end = (pair.old.len(), pair.new.len());
                continue;
            }
            let tag = format!("r{regions}:");
            regions += 1;
            let vocabulary: Vec<String> = (0..1 + rng.below(3))
                .map(|_| format!("{tag}{}\n", random_line_text(rng, 3, cr)))
                .collect();
            for _ in 0..rng.below(4) {
                let line = &vocabulary[rng.below(vocabulary.len())];
                pair.old.push_str(line);
                match rng.below(4) {
                    0 => {}
                    1 => pair
                        .new
                        .push_str(&format!("{tag}{}\n", random_line_text(rng, 3, cr))),
                    _ => pair.new.push_str(line),
                }
                if rng.below(3) == 0 {
                    pair.new.push_str(&vocabulary[rng.below(vocabulary.len())]);
                }
            }
            if rng.below(4) == 0 {
                pair.new.push_str(&vocabulary[rng.below(vocabulary.len())]);
            }
        }
        if rng.below(3) == 0 {
            if last_kept {
                pair.old.pop();
                pair.new.pop();
                if let Some(last) = pair.kept.last_mut() {
                    last.len16 -= 1;
                }
            } else {
                if pair.old.len() > kept_end.0 && rng.below(2) == 0 {
                    pair.old.pop();
                }
                if pair.new.len() > kept_end.1 && rng.below(2) == 0 {
                    pair.new.pop();
                }
            }
        }
        pair
    }

    /// A text of repeating lines and an edit of it by line: each line
    /// kept, dropped, rewritten or doubled, some with a line added after
    /// it, and a last line that may have no newline.
    fn line_edit_pair(rng: &mut Rng, cr: bool) -> (String, String) {
        let vocabulary: Vec<String> = (0..1 + rng.below(4))
            .map(|_| random_line_text(rng, 3, cr))
            .collect();
        let (mut old, mut new) = (String::new(), String::new());
        for _ in 0..rng.below(10) {
            let line = format!("{}\n", vocabulary[rng.below(vocabulary.len())]);
            old.push_str(&line);
            match rng.below(6) {
                0 => {}
                1 => new.push_str(&format!("{}\n", random_line_text(rng, 3, cr))),
                2 => {
                    new.push_str(&line);
                    new.push_str(&line);
                }
                _ => new.push_str(&line),
            }
            if rng.below(5) == 0 {
                new.push_str(&format!("{}\n", vocabulary[rng.below(vocabulary.len())]));
            }
        }
        if rng.below(3) == 0 {
            let last = random_line_text(rng, 3, cr);
            old.push_str(&last);
            if rng.below(2) == 0 {
                new.push_str(&last);
            }
        }
        (old, new)
    }

    /// A hunk as a pair's blocks give it, known without a diff: the old
    /// text's UTF-16 range it replaces and the new lines that replace it.
    /// It serializes as `[from, to, text]`.
    #[derive(Debug, Clone, Serialize)]
    struct OracleHunk(u64, u64, String);

    struct UniquePair {
        old: String,
        new: String,
        hunks: Vec<OracleHunk>,
    }

    /// `content` with one char replaced, removed or inserted, never equal
    /// to it.
    fn mutate(rng: &mut Rng, content: &str, cr: bool) -> String {
        let mut chars: Vec<char> = content.chars().collect();
        match rng.below(3) {
            0 if !chars.is_empty() => {
                let at = rng.below(chars.len());
                chars[at] = line_char(rng, cr);
            }
            1 if !chars.is_empty() => {
                chars.remove(rng.below(chars.len()));
            }
            _ => {
                let at = rng.below(chars.len() + 1);
                chars.insert(at, line_char(rng, cr));
            }
        }
        let out: String = chars.into_iter().collect();
        if out == content {
            format!("{content}Z")
        } else {
            out
        }
    }

    /// A pair whose every line is unique within its text. A kept line opens
    /// with its own `k<n>:` and is the same in both texts. A changed block's
    /// old lines open with `c<n>:`; its new lines take the same tags with
    /// other content, so a changed line and its replacement share a prefix
    /// or a suffix, or fresh tags. No line of one text equals a line of the
    /// other but the kept ones, so every minimal line diff keeps exactly
    /// the kept lines and its hunks are the changed blocks. Two changed
    /// blocks are never adjacent, and a last line may have no newline.
    fn unique_pair(rng: &mut Rng, cr: bool, widths: Widths) -> UniquePair {
        let Widths { min, kept, changed } = widths;
        let mut pair = UniquePair {
            old: String::new(),
            new: String::new(),
            hunks: Vec::new(),
        };
        let mut tag = 0;
        // The last block's old and new line counts when it was changed.
        let mut last: Option<(usize, usize)> = None;
        for _ in 0..1 + rng.below(6) {
            if last.is_none() && rng.below(2) == 0 {
                let (olds, news) = loop {
                    let counts = (rng.below(4), rng.below(4));
                    if counts != (0, 0) {
                        break counts;
                    }
                };
                let from16 = utf16_len(&pair.old);
                let contents: Vec<String> = (0..olds)
                    .map(|_| random_line_between(rng, min, changed, cr))
                    .collect();
                for (i, content) in contents.iter().enumerate() {
                    pair.old.push_str(&format!("c{}:{content}\n", tag + i));
                }
                let mut text = String::new();
                for j in 0..news {
                    let content = match contents.get(j) {
                        Some(content) => mutate(rng, content, cr),
                        None => random_line_between(rng, min, changed, cr),
                    };
                    text.push_str(&format!("c{}:{content}\n", tag + j));
                }
                tag += olds.max(news);
                pair.new.push_str(&text);
                pair.hunks
                    .push(OracleHunk(from16, utf16_len(&pair.old), text));
                last = Some((olds, news));
            } else {
                for _ in 0..1 + rng.below(2) {
                    let line = format!("k{tag}:{}\n", random_line_between(rng, min, kept, cr));
                    tag += 1;
                    pair.old.push_str(&line);
                    pair.new.push_str(&line);
                }
                last = None;
            }
        }
        if rng.below(3) == 0 {
            match last {
                None => {
                    pair.old.pop();
                    pair.new.pop();
                }
                Some((olds, news)) => {
                    let hunk = pair.hunks.last_mut().expect("a changed block is a hunk");
                    if olds > 0 && rng.below(2) == 0 {
                        pair.old.pop();
                        hunk.1 -= 1;
                    }
                    if news > 0 && rng.below(2) == 0 {
                        pair.new.pop();
                        hunk.2.pop();
                    }
                }
            }
        }
        pair
    }

    /// Prose-length lines, a few of them edited in place by one character
    /// each, as typing edits a text: the commonest whole-text replacement.
    /// Every line is unique within its text, as in `unique_pair`, and no two
    /// edited lines are adjacent, so each is a hunk of its own.
    fn edited_lines(rng: &mut Rng, cr: bool) -> UniquePair {
        loop {
            let mut pair = UniquePair {
                old: String::new(),
                new: String::new(),
                hunks: Vec::new(),
            };
            let mut edited = false;
            for tag in 0..3 + rng.below(20) {
                let content = random_line_between(rng, LONG.min, LONG.changed, cr);
                if !edited && rng.below(4) == 0 {
                    let from16 = utf16_len(&pair.old);
                    pair.old.push_str(&format!("c{tag}:{content}\n"));
                    let text = format!("c{tag}:{}\n", mutate(rng, &content, cr));
                    pair.new.push_str(&text);
                    pair.hunks
                        .push(OracleHunk(from16, utf16_len(&pair.old), text));
                    edited = true;
                } else {
                    let line = format!("k{tag}:{content}\n");
                    pair.old.push_str(&line);
                    pair.new.push_str(&line);
                    edited = false;
                }
            }
            if !pair.hunks.is_empty() {
                return pair;
            }
        }
    }

    /// Every UTF-16 offset of `text` that is a char boundary.
    fn utf16_boundaries(text: &str) -> Vec<u64> {
        let mut out = vec![0];
        let mut at = 0;
        for ch in text.chars() {
            at += ch.len_utf16() as u64;
            out.push(at);
        }
        out
    }

    /// An offset of `ends`, half the time within four units of an edge of
    /// one of `hunks`, so deletions inside, across and over hunks all occur.
    fn pick_near(rng: &mut Rng, ends: &[u64], hunks: &[OracleHunk]) -> u64 {
        if hunks.is_empty() || rng.below(2) == 0 {
            return ends[rng.below(ends.len())];
        }
        let OracleHunk(from, to, _) = &hunks[rng.below(hunks.len())];
        let near: Vec<u64> = ends
            .iter()
            .copied()
            .filter(|&i| i + 4 >= *from && i <= to + 4)
            .collect();
        near[rng.below(near.len())]
    }

    /// Push the units of `units[start..end]` that a deletion of
    /// `[from, to)` leaves.
    fn push_kept(units: &[u16], start: u64, end: u64, (from, to): (u64, u64), out: &mut Vec<u16>) {
        out.extend(
            (start..end)
                .filter(|&i| i < from || i >= to)
                .map(|i| units[i as usize]),
        );
    }

    /// What a client's unconfirmed deletion of `old[from..to)` (UTF-16)
    /// leaves once `cs` arrives over it, as CodeMirror carries one: the part
    /// inside a replaced span is consumed by it, the rest deletes the old
    /// text's own characters, and each span's new text stays whole.
    fn carry_deletion(old: &str, cs: &ChangeSetJson, deleted: (u64, u64)) -> Vec<u16> {
        let units: Vec<u16> = old.encode_utf16().collect();
        let mut out = Vec::new();
        let mut at = 0;
        for section in &cs.sections {
            match section {
                Section::Retain(n) => {
                    push_kept(&units, at, at + n, deleted, &mut out);
                    at += n;
                }
                Section::Edit { del, lines } => {
                    out.extend(lines.join("\n").encode_utf16());
                    at += del;
                }
            }
        }
        out
    }

    /// The same deletion over the pair's own hunks: the old text's
    /// characters outside every hunk less the deletion, and each hunk's new
    /// lines whole. A change set that does otherwise lets a pending deletion
    /// remove a character the writer wrote.
    fn oracle_deletion(pair: &UniquePair, deleted: (u64, u64)) -> Vec<u16> {
        let units: Vec<u16> = pair.old.encode_utf16().collect();
        let mut out = Vec::new();
        let mut at = 0;
        for OracleHunk(from, to, text) in &pair.hunks {
            push_kept(&units, at, *from, deleted, &mut out);
            out.extend(text.encode_utf16());
            at = *to;
        }
        push_kept(&units, at, units.len() as u64, deleted, &mut out);
        out
    }

    /// Whether `cs` has no empty section and no two retains in a row, as
    /// CodeMirror's own `toJSON` writes a change set.
    fn is_canonical(cs: &ChangeSetJson) -> bool {
        cs.sections
            .windows(2)
            .all(|pair| !matches!(pair, [Section::Retain(_), Section::Retain(_)]))
            && cs.sections.iter().all(|section| match section {
                Section::Retain(n) => *n > 0,
                Section::Edit { del, lines } => *del > 0 || !lines.is_empty(),
            })
    }

    /// Pairs whose change sets are pinned here and whose carry over a tab's
    /// unconfirmed edit the workspace app's `docSync.lineHunks.test.ts`
    /// pins by name: (name, old, new, the change set on the wire).
    const HAND_CASES: &[(&str, &str, &str, &str)] = &[
        (
            "one changed line",
            "a\nb\nc\n",
            "a\nB\nc\n",
            r#"[2,[2,"B",""],2]"#,
        ),
        (
            "two changed copies of a line",
            "a\nb\na\nb\n",
            "a\nB\na\nB\n",
            r#"[2,[2,"B",""],2,[2,"B",""]]"#,
        ),
        (
            "two lines changed at their end",
            "a\nbar\nx\nbar\nc\n",
            "a\nbaz\nx\nbaz\nc\n",
            r#"[2,[4,"baz",""],2,[4,"baz",""],2]"#,
        ),
        (
            "a word inserted inside a line",
            "a\nthe quick fox\nnext\n",
            "a\nthe quick brown fox\nnext\n",
            r#"[2,[14,"the quick brown fox",""],5]"#,
        ),
        (
            "a dropped first line",
            "foo1\nfoo2\n",
            "foo2\n",
            r#"[[5],5]"#,
        ),
        (
            "a changed line between kept ones",
            "one\ntwo\nthree\n",
            "one\ntwo!\nthree\n",
            r#"[4,[4,"two!",""],6]"#,
        ),
        (
            "a last line with no newline",
            "a\nb",
            "a\nc",
            r#"[2,[1,"c"]]"#,
        ),
        ("an added line", "a\n", "a\nb\n", r#"[2,[0,"b",""]]"#),
        // One span from the first changed character to the last would cost
        // under half of these hunks: a word inside a long line, and two long
        // lines changed at their inner ends around a short kept one.
        (
            "a long line edited in place",
            "a\nthe quick fox jumps over the dog\nnext\n",
            "a\nthe quick brown fox jumps over the dog\nnext\n",
            r#"[2,[33,"the quick brown fox jumps over the dog",""],5]"#,
        ),
        (
            "two long lines changed around a short one",
            "A line of prose that runs on for about sixty characters, ok.\n\
             keep this line\n\
             so does this one, which the writer edits at its very start.\n",
            "A line of prose that runs on for about sixty characters, OK.\n\
             keep this line\n\
             So does this one, which the writer edits at its very start.\n",
            r#"[[61,"A line of prose that runs on for about sixty characters, OK.",""],15,[60,"So does this one, which the writer edits at its very start.",""]]"#,
        ),
        // A last line with no newline reads as that line with one, so lines
        // added after it or removed from after it leave it retained: only
        // they and the newline between are logged.
        (
            "a line added after a last line with no newline",
            "a\nbob",
            "a\nbob\nc",
            r#"[5,[0,"","c"]]"#,
        ),
        (
            "the line after a last one removed, leaving no newline",
            "a\nbob\nc",
            "a\nbob",
            r#"[5,[2]]"#,
        ),
        (
            "a line changed and one added after a last line with no newline",
            "A\nbob",
            "a\nbob\nc",
            r#"[[2,"a",""],3,[0,"","c"]]"#,
        ),
        (
            "a line changed and a newline added after the last line",
            "A\nbob",
            "a\nbob\n",
            r#"[[2,"a",""],3,[0,"",""]]"#,
        ),
    ];

    #[test]
    fn line_hunk_diff_replaces_each_changed_hunk_by_its_whole_lines() {
        for (name, old, new, wire) in HAND_CASES {
            let cs = hunks_of(old, new);
            assert_eq!(cs, parse(wire), "{name}: {old:?} -> {new:?}");
            assert_eq!(
                apply(old, utf16_len(old), &cs).unwrap().text,
                *new,
                "{name}"
            );
        }
    }

    /// The session logs each hand case as its hunks, in either budget: no
    /// cost rule swaps them for a span over the lines between them.
    #[test]
    fn synthetic_changes_log_each_hand_case_as_its_hunks() {
        for (name, old, new, wire) in HAND_CASES {
            for budget in [DiffBudget::OffLock, DiffBudget::UnderLock] {
                assert_eq!(
                    synthetic_changes(old, new, DISK_CLIENT, budget),
                    parse(wire),
                    "{name} within {budget:?}"
                );
            }
        }
    }

    /// Ordinary edits keep their hunks: over lines edited in place, and pairs
    /// of prose-length lines and of short ones, what the session logs is the
    /// line hunks.
    #[test]
    fn synthetic_changes_keep_the_hunks_of_ordinary_edits() {
        let mut rng = Rng(0x0dd1_ed17_5a1e_0c0d);
        for round in 0..3000 {
            let pair = match round % 3 {
                0 => edited_lines(&mut rng, true),
                1 => unique_pair(&mut rng, true, LONG),
                _ => unique_pair(&mut rng, true, SHORT),
            };
            let hunks = hunks_of(&pair.old, &pair.new);
            for budget in [DiffBudget::OffLock, DiffBudget::UnderLock] {
                assert_eq!(
                    synthetic_changes(&pair.old, &pair.new, DISK_CLIENT, budget),
                    hunks,
                    "{:?} -> {:?} within {budget:?}",
                    pair.old,
                    pair.new
                );
            }
        }
    }

    #[test]
    fn line_hunk_diff_applies_to_the_new_text() {
        let mut rng = Rng(0x5eed_1e57_0bad_f00d);
        let mut pool = POOL.to_vec();
        pool.push('\r');
        let text = |rng: &mut Rng| -> String {
            let len = rng.below(41);
            (0..len).map(|_| pool[rng.below(pool.len())]).collect()
        };
        for round in 0..4000 {
            let (old, new) = match round % 4 {
                0 => {
                    let pair = structured_pair(&mut rng, true);
                    (pair.old, pair.new)
                }
                1 => line_edit_pair(&mut rng, true),
                2 => {
                    let pair = unique_pair(&mut rng, true, SHORT);
                    (pair.old, pair.new)
                }
                _ => (text(&mut rng), text(&mut rng)),
            };
            let cs = hunks_of(&old, &new);
            let applied = apply(&old, utf16_len(&old), &cs)
                .unwrap_or_else(|e| panic!("{old:?} -> {new:?}: {e}"));
            assert_eq!(applied.text, new, "{old:?} -> {new:?}: {cs:?}");
            assert_eq!(applied.len16, utf16_len(&new));
            assert!(is_canonical(&cs), "{cs:?}");
            let json = serde_json::to_string(&cs).unwrap();
            assert_eq!(serde_json::from_str::<ChangeSetJson>(&json).unwrap(), cs);
        }
    }

    /// Whether `line` lies inside one retain of `cs`, at its own offset in
    /// each text.
    fn is_retained(cs: &ChangeSetJson, line: &KeptLine) -> bool {
        let (mut old16, mut new16) = (0, 0);
        for section in &cs.sections {
            match section {
                Section::Retain(n) => {
                    if old16 <= line.old16
                        && line.old16 + line.len16 <= old16 + n
                        && line.new16 + old16 == new16 + line.old16
                    {
                        return true;
                    }
                    old16 += n;
                    new16 += n;
                }
                Section::Edit { del, lines } => {
                    old16 += del;
                    new16 += utf16_len(&lines.join("\n"));
                }
            }
        }
        false
    }

    #[test]
    fn line_hunk_diff_retains_every_unchanged_line() {
        let mut rng = Rng(0x7a11_c0de_d00d_b0a7);
        let mut checked = 0;
        for _ in 0..2000 {
            let pair = structured_pair(&mut rng, true);
            let cs = hunks_of(&pair.old, &pair.new);
            for line in &pair.kept {
                checked += 1;
                assert!(
                    is_retained(&cs, line),
                    "{:?} -> {:?}: kept line {line:?} is not retained in {cs:?}",
                    pair.old,
                    pair.new
                );
            }
        }
        assert!(checked > 2000, "only {checked} kept lines were checked");
    }

    /// A text whose last line has no newline, and the same text with lines
    /// added after that line, or only the newline it lacks, and some lines
    /// before it changed; half the time the two the other way round, the
    /// lines after the last one removed. Every line is unique within its
    /// text, as in `unique_pair`, so every minimal line diff keeps the kept
    /// lines, the last line among them.
    fn last_line_pair(rng: &mut Rng, cr: bool) -> Pair {
        let mut pair = Pair {
            old: String::new(),
            new: String::new(),
            kept: Vec::new(),
        };
        let keep = |pair: &mut Pair, line: &str| {
            pair.kept.push(KeptLine {
                old16: utf16_len(&pair.old),
                new16: utf16_len(&pair.new),
                len16: utf16_len(line),
            });
            pair.old.push_str(line);
            pair.new.push_str(line);
        };
        for tag in 0..rng.below(5) {
            let content = random_line_text(rng, 4, cr);
            if rng.below(3) == 0 {
                pair.old.push_str(&format!("c{tag}:{content}\n"));
                pair.new
                    .push_str(&format!("c{tag}:{}\n", mutate(rng, &content, cr)));
            } else {
                keep(&mut pair, &format!("k{tag}:{content}\n"));
            }
        }
        keep(&mut pair, &format!("z:{}", random_line_text(rng, 4, cr)));
        pair.new.push('\n');
        let added = rng.below(3);
        for tag in 0..added {
            pair.new
                .push_str(&format!("a{tag}:{}\n", random_line_text(rng, 4, cr)));
        }
        if added > 0 && rng.below(2) == 0 {
            pair.new.pop();
        }
        if rng.below(2) == 0 {
            std::mem::swap(&mut pair.old, &mut pair.new);
            for line in &mut pair.kept {
                std::mem::swap(&mut line.old16, &mut line.new16);
            }
        }
        pair
    }

    /// What a client's unconfirmed insertion of `text` at `at` (UTF-16) in
    /// `old` leaves once `cs` arrives over it, where `cs` retains the text
    /// around `at`, so the insertion maps exactly; None where it does not.
    fn carry_insertion(old: &str, cs: &ChangeSetJson, at: u64, text: &str) -> Option<String> {
        let new = apply(old, utf16_len(old), cs).ok()?.text;
        let (mut old16, mut new16) = (0, 0);
        for section in &cs.sections {
            match section {
                Section::Retain(n) => {
                    if old16 < at && at < old16 + n {
                        let mut units: Vec<u16> = new.encode_utf16().collect();
                        let pos = (new16 + at - old16) as usize;
                        units.splice(pos..pos, text.encode_utf16());
                        return String::from_utf16(&units).ok();
                    }
                    old16 += n;
                    new16 += n;
                }
                Section::Edit { del, lines } => {
                    old16 += del;
                    new16 += utf16_len(&lines.join("\n"));
                }
            }
        }
        None
    }

    /// A pending insertion or deletion inside a last line with no newline
    /// lands exactly when a line is added after that line or removed from
    /// after it: the line is retained, not replaced by itself.
    #[test]
    fn a_pending_edit_inside_a_last_line_with_no_newline_lands_exactly() {
        let cases = [
            ("a\nbob", "a\nbob\nc", "a\nboXb\nc", "a\nbb\nc"),
            ("a\nbob\nc", "a\nbob", "a\nboXb", "a\nbb"),
            ("A\nbob", "a\nbob\nc", "a\nboXb\nc", "a\nbb\nc"),
            ("A\nbob", "a\nbob\n", "a\nboXb\n", "a\nbb\n"),
        ];
        for (old, new, inserted, deleted) in cases {
            for budget in [DiffBudget::OffLock, DiffBudget::UnderLock] {
                let cs = synthetic_changes(old, new, DISK_CLIENT, budget);
                assert_eq!(
                    carry_insertion(old, &cs, 4, "X").as_deref(),
                    Some(inserted),
                    "{old:?} -> {new:?} within {budget:?}: an X typed inside \"bob\" over {cs:?}"
                );
                assert_eq!(
                    String::from_utf16(&carry_deletion(old, &cs, (3, 4))).unwrap(),
                    deleted,
                    "{old:?} -> {new:?} within {budget:?}: the \"o\" deleted over {cs:?}"
                );
            }
        }
    }

    /// A last line with no newline stays retained where no diff can run: the
    /// line counts alone put the edit distance past what every budget
    /// measures when 9,000 lines are added after it or removed from after
    /// it, and when 9,000 lines replace one before it while only its newline
    /// is added or removed. The one span the session then logs keeps it, as
    /// the hunks do.
    #[test]
    fn a_last_line_with_no_newline_is_retained_past_every_diff_budget() {
        let added: String = (0..9000).map(|i| format!("\nadded {i}")).collect();
        let before: String = (0..9000).map(|i| format!("before {i}\n")).collect();
        let pairs = [
            (String::from("a\nbob"), format!("a\nbob{added}")),
            (String::from("a\nbob"), format!("{before}bob\n")),
        ];
        for (old, new) in &pairs {
            for (old, new) in [(old, new), (new, old)] {
                let bob = KeptLine {
                    old16: utf16_len(&old[..old.find("bob").unwrap()]),
                    new16: utf16_len(&new[..new.find("bob").unwrap()]),
                    len16: 3,
                };
                for budget in [DiffBudget::OffLock, DiffBudget::UnderLock] {
                    let cs = synthetic_changes(old, new, DISK_CLIENT, budget);
                    assert_eq!(apply(old, utf16_len(old), &cs).unwrap().text, *new);
                    assert!(
                        is_retained(&cs, &bob),
                        "{} -> {} lines within {budget:?}: bob is not retained in {:?}",
                        old.lines().count(),
                        new.lines().count(),
                        &cs.sections[..cs.sections.len().min(3)]
                    );
                }
            }
        }
    }

    #[test]
    fn line_hunk_diff_retains_a_last_line_with_no_newline_that_lines_follow() {
        let mut rng = Rng(0x1a57_11fe_0000_7e57);
        for _ in 0..3000 {
            let pair = last_line_pair(&mut rng, true);
            let cs = hunks_of(&pair.old, &pair.new);
            let applied = apply(&pair.old, utf16_len(&pair.old), &cs).unwrap();
            assert_eq!(applied.text, pair.new, "{cs:?}");
            assert!(is_canonical(&cs), "{cs:?}");
            for line in &pair.kept {
                assert!(
                    is_retained(&cs, line),
                    "{:?} -> {:?}: kept line {line:?} is not retained in {cs:?}",
                    pair.old,
                    pair.new
                );
            }
        }
    }

    #[test]
    fn line_hunk_diff_replaces_one_changed_line_whole() {
        let mut rng = Rng(0x0e1e_11ae_5ca1_ab1e);
        let mut checked = 0;
        while checked < 2000 {
            let vocabulary: Vec<String> = (0..1 + rng.below(3))
                .map(|_| random_line_text(&mut rng, 4, true))
                .collect();
            let count = 1 + rng.below(8);
            let mut lines: Vec<String> = (0..count)
                .map(|_| format!("{}\n", vocabulary[rng.below(vocabulary.len())]))
                .collect();
            if rng.below(3) == 0 {
                lines.last_mut().unwrap().pop();
            }
            let at = rng.below(count);
            let (content, newline) = match lines[at].strip_suffix('\n') {
                Some(content) => (content.to_owned(), "\n"),
                None => (lines[at].clone(), ""),
            };
            let chars: Vec<char> = content.chars().collect();
            let from = rng.below(chars.len() + 1);
            let to = from + rng.below(chars.len() - from + 1);
            let edited: String = chars[..from]
                .iter()
                .copied()
                .chain(random_line_text(&mut rng, 3, true).chars())
                .chain(chars[to..].iter().copied())
                .collect();
            if edited == content {
                continue;
            }
            checked += 1;
            let old = lines.concat();
            let mut new_lines = lines.clone();
            new_lines[at] = format!("{edited}{newline}");
            let new = new_lines.concat();

            // The old line, its newline included, is replaced by the whole
            // new line; every other line is retained.
            let head = utf16_len(&lines[..at].concat());
            let tail = utf16_len(&lines[at + 1..].concat());
            let mut expected = Vec::new();
            if head > 0 {
                expected.push(Section::Retain(head));
            }
            expected.push(Section::Edit {
                del: utf16_len(&lines[at]),
                lines: if new_lines[at].is_empty() {
                    Vec::new()
                } else {
                    new_lines[at].split('\n').map(str::to_owned).collect()
                },
            });
            if tail > 0 {
                expected.push(Section::Retain(tail));
            }
            assert_eq!(
                hunks_of(&old, &new).sections,
                expected,
                "{old:?} -> {new:?}"
            );
        }
    }

    #[test]
    fn line_hunk_diff_never_carries_a_pending_deletion_into_new_lines() {
        let mut rng = Rng(0xb10c_a75e_1fd0_e5a1);
        let mut straddling = 0;
        for _ in 0..1500 {
            let pair = unique_pair(&mut rng, true, SHORT);
            let cs = hunks_of(&pair.old, &pair.new);
            let ends = utf16_boundaries(&pair.old);
            for _ in 0..12 {
                let a = pick_near(&mut rng, &ends, &pair.hunks);
                let b = pick_near(&mut rng, &ends, &pair.hunks);
                let deleted = (a.min(b), a.max(b));
                if deleted.0 == deleted.1 {
                    continue;
                }
                assert_eq!(
                    carry_deletion(&pair.old, &cs, deleted),
                    oracle_deletion(&pair, deleted),
                    "{:?} -> {:?}: a pending deletion of {deleted:?} over {cs:?}",
                    pair.old,
                    pair.new
                );
                let (from, to) = deleted;
                if pair.hunks.iter().any(|OracleHunk(start, end, _)| {
                    (from < *start && to > *start && to < *end)
                        || (from > *start && from < *end && to > *end)
                }) {
                    straddling += 1;
                }
            }
        }
        assert!(
            straddling > 1000,
            "only {straddling} deletions straddled a hunk's edge"
        );
    }

    #[test]
    fn line_hunk_diff_separates_hunks_by_whole_retained_lines() {
        let mut rng = Rng(0x1ead_0ff5_e7ba_c0de);
        let mut separated = 0;
        for round in 0..3000 {
            let (old, new) = if round % 2 == 0 {
                let pair = structured_pair(&mut rng, true);
                (pair.old, pair.new)
            } else {
                line_edit_pair(&mut rng, true)
            };
            let cs = hunks_of(&old, &new);
            let units: Vec<u16> = old.encode_utf16().collect();
            let newline = u16::from(b'\n');
            // Between two edits, the retained text holds a whole line: one
            // from its start through its newline, or through the end of its
            // content where the next edit begins with the newline after it,
            // deleted or inserted, or at the old text's end.
            let mut at = 0usize;
            let mut previous_edit_end = None;
            for section in &cs.sections {
                match section {
                    Section::Retain(n) => at += *n as usize,
                    Section::Edit { del, .. } => {
                        if let Some(from) = previous_edit_end {
                            let line_start =
                                (from..at).find(|&i| i == 0 || units[i - 1] == newline);
                            let whole = line_start.is_some_and(|start| {
                                units[start..at].contains(&newline)
                                    || (start < at && (at == units.len() || units[at] == newline))
                            });
                            assert!(whole, "{old:?} -> {new:?}: {cs:?} interleaves a hunk");
                            separated += 1;
                        }
                        at += *del as usize;
                        previous_edit_end = Some(at);
                    }
                }
            }
        }
        assert!(
            separated > 500,
            "only {separated} pairs of edits were checked"
        );
    }

    /// The one span replaces whole changed lines, applies exactly, and costs
    /// what `changeset_cost` charges it, counted without building it.
    #[test]
    fn changed_lines_count_their_span_s_cost_without_building_it() {
        let mut rng = Rng(0x5a1e_c057_0f5a_a11d);
        let mut pairs = vec![
            (String::new(), String::new()),
            ("a\n".to_owned(), "a\n".to_owned()),
            ("a\nb".to_owned(), "a\nb".to_owned()),
            ("a\nb\n".to_owned(), "a\n".to_owned()),
            ("a\n".to_owned(), String::new()),
            (String::new(), "b\n\n".to_owned()),
        ];
        for round in 0..4000 {
            pairs.push(match round % 5 {
                0 => {
                    let pair = structured_pair(&mut rng, true);
                    (pair.old, pair.new)
                }
                1 => line_edit_pair(&mut rng, true),
                2 => {
                    let pair = unique_pair(&mut rng, true, SHORT);
                    (pair.old, pair.new)
                }
                3 => {
                    let pair = unique_pair(&mut rng, true, LONG);
                    (pair.old, pair.new)
                }
                _ => (random_string(&mut rng, 40), random_string(&mut rng, 40)),
            });
        }
        // A whole-line range in UTF-16 units: both its ends start a line
        // (either end of the text, or just after a newline), or both end one
        // (the text's end, or just before a newline), as the newline a last
        // line lacks is inserted or deleted after it.
        let starts = |units: &[u16], at: usize| {
            at == 0 || at == units.len() || units[at - 1] == u16::from(b'\n')
        };
        let ends = |units: &[u16], at: usize| at == units.len() || units[at] == u16::from(b'\n');
        let whole = |units: &[u16], from: usize, to: usize| {
            (starts(units, from) && starts(units, to)) || (ends(units, from) && ends(units, to))
        };
        // The newline a last line lacks, inserted or deleted after it.
        let newline_only = |section: &Section| {
            matches!(section, Section::Edit { del: 0, lines } if lines == &["", ""])
                || matches!(section, Section::Edit { del: 1, lines } if lines.is_empty())
        };
        for (old, new) in &pairs {
            let lines = ChangedLines::of(old, new);
            let span = lines.span();
            assert_eq!(
                lines.span_cost(),
                changeset_cost(&span),
                "{old:?} -> {new:?}"
            );
            assert_eq!(apply(old, utf16_len(old), &span).unwrap().text, *new);
            // One edit over the changed lines, and after it at most the
            // newline.
            assert!(
                is_canonical(&span)
                    && (edits(&span) <= 1
                        || (edits(&span) == 2 && span.sections.last().is_some_and(newline_only))),
                "{old:?} -> {new:?}: {span:?}"
            );
            let old16: Vec<u16> = old.encode_utf16().collect();
            let new16: Vec<u16> = new.encode_utf16().collect();
            let (mut at, mut at_new) = (0, 0);
            for section in &span.sections {
                match section {
                    Section::Retain(n) => {
                        at += *n as usize;
                        at_new += *n as usize;
                    }
                    Section::Edit { del, lines } => {
                        let (del, inserted) =
                            (*del as usize, utf16_len(&lines.join("\n")) as usize);
                        assert!(
                            whole(&old16, at, at + del) && whole(&new16, at_new, at_new + inserted),
                            "{old:?} -> {new:?}: {span:?} cuts a line"
                        );
                        at += del;
                        at_new += inserted;
                    }
                }
            }
        }
    }

    /// Edit distance by deletions and insertions, by dynamic programming.
    fn edit_distance(a: &[u8], b: &[u8]) -> usize {
        let mut row: Vec<usize> = (0..=b.len()).collect();
        for (i, x) in a.iter().enumerate() {
            let mut next = vec![i + 1; b.len() + 1];
            for (j, y) in b.iter().enumerate() {
                next[j + 1] = if x == y {
                    row[j]
                } else {
                    1 + row[j + 1].min(next[j])
                };
            }
            row = next;
        }
        row[b.len()]
    }

    #[test]
    fn edit_distance_probe_is_exact() {
        let mut rng = Rng(0xd1ff_0b0d_9e7e_1234);
        for _ in 0..2000 {
            let a: Vec<u8> = (0..rng.below(12)).map(|_| rng.below(3) as u8).collect();
            let b: Vec<u8> = (0..rng.below(12)).map(|_| rng.below(3) as u8).collect();
            let distance = edit_distance(&a, &b);
            for max_d in 0..=a.len() + b.len() {
                assert_eq!(
                    edit_distance_within(&a, &b, max_d, usize::MAX),
                    distance <= max_d,
                    "{a:?} -> {b:?} within {max_d} (distance {distance})"
                );
            }
        }
    }

    #[test]
    fn edit_distance_probe_stops_at_its_step_budget() {
        // Edit distance 2 behind 1,000 equal items: the pass walks the
        // shared run once (1,001 steps on its first diagonal), then a few
        // more to reach the end.
        let a: Vec<u8> = std::iter::repeat_n(0, 1000).chain([1]).collect();
        let b: Vec<u8> = std::iter::repeat_n(0, 1000).chain([2]).collect();
        assert!(edit_distance_within(&a, &b, 2, usize::MAX));
        assert!(edit_distance_within(&a, &b, 2, 1010));
        assert!(!edit_distance_within(&a, &b, 2, 1000));
        assert!(!edit_distance_within(&a, &b, 1, usize::MAX));
    }

    /// 1,500 lines, every odd one changed.
    fn alternating_lines() -> (String, String) {
        let old: String = (0..1500).map(|i| format!("line {i}\n")).collect();
        let new: String = (0..1500)
            .map(|i| {
                if i % 2 == 0 {
                    format!("line {i}\n")
                } else {
                    format!("LINE {i}\n")
                }
            })
            .collect();
        (old, new)
    }

    #[test]
    fn line_hunk_diff_splits_ordinary_documents_off_the_lock() {
        let (old, new) = alternating_lines();
        let cs = line_hunk_diff(&old, &new, DiffBudget::OffLock)
            .expect("1,500 alternating lines fit the budget off the lock");
        assert_eq!(edits(&cs), 750);
        assert_eq!(apply(&old, utf16_len(&old), &cs).unwrap().text, new);

        // Just under 2 MiB: 49,900 lines of 42 bytes, every sixteenth of the
        // first 48,000 changed.
        let line = |i: usize, changed: bool| {
            let word = ["alpha", "beta ", "gamma", "delta"][i % 4];
            let head = if changed { "LINE" } else { "line" };
            format!("{head} {i:05} {word} {:>24}\n", i * 7919 % 100_003)
        };
        let old: String = (0..49_900).map(|i| line(i, false)).collect();
        let new: String = (0..49_900)
            .map(|i| line(i, i < 48_000 && i % 16 == 3))
            .collect();
        assert!(
            old.len() > (2 << 20) - 4096 && old.len() <= 2 << 20,
            "{}",
            old.len()
        );
        let cs = line_hunk_diff(&old, &new, DiffBudget::OffLock)
            .expect("a 2 MiB document with 3,000 changed lines fits the budget off the lock");
        assert_eq!(edits(&cs), 3000);
        assert_eq!(apply(&old, utf16_len(&old), &cs).unwrap().text, new);
    }

    #[test]
    fn line_hunk_diff_gives_up_past_its_budget() {
        // A region of more lines than any budget diffs: 300,000 short lines,
        // the first dropped and one added at the end.
        let old: String = (0..300_000).map(|i| format!("{i}\n")).collect();
        let new = format!("{}300000\n", &old[2..]);
        assert_eq!(line_hunk_diff(&old, &new, DiffBudget::OffLock), None);

        // Two lines become 9,000: the line counts alone put the edit
        // distance past what the pass measures.
        let new: String = (0..9000).map(|i| format!("n{i}\n")).collect();
        assert_eq!(line_hunk_diff("a\nb\n", &new, DiffBudget::OffLock), None);

        // Under the lock the budget bounds the worst case: 1,500 alternating
        // lines are past it, a short region is not.
        let (old, new) = alternating_lines();
        assert_eq!(line_hunk_diff(&old, &new, DiffBudget::UnderLock), None);
        assert!(line_hunk_diff("a\nb\nc\n", "a\nB\nc\n", DiffBudget::UnderLock).is_some());

        // And a region of 70,000 lines is past it at any edit distance.
        let old: String = (0..35_000).map(|i| format!("{i}\n")).collect();
        let new = format!("{}35000\n", &old[2..]);
        assert_eq!(line_hunk_diff(&old, &new, DiffBudget::UnderLock), None);
        assert!(line_hunk_diff(&old, &new, DiffBudget::OffLock).is_some());
    }

    /// A scalar diff is held to the budget's item count whatever its sides
    /// hold, though each of these is a short edit script: under the lock an
    /// empty side against 70,000 scalars is past it, and so are 2^16 + 1
    /// scalars with one changed, while 2^16 are not.
    #[test]
    fn scalar_diff_gives_up_past_its_item_count() {
        let many = "x".repeat(70_000);
        assert!(!scalar_diff_fits("", &many, DiffBudget::UnderLock));
        assert!(!scalar_diff_fits(&many, "", DiffBudget::UnderLock));
        assert!(scalar_diff_fits("", &many, DiffBudget::OffLock));

        let old = "y".repeat(1 << 15);
        let new = format!("{}z", &old[1..]);
        assert!(scalar_diff_fits(&old, &new, DiffBudget::UnderLock));
        let longer = format!("{new}y");
        assert!(!scalar_diff_fits(&old, &longer, DiffBudget::UnderLock));
        assert!(scalar_diff_fits(&old, &longer, DiffBudget::OffLock));
        assert!(scalar_diff_fits("abc", "abd", DiffBudget::UnderLock));
    }

    /// One pair of the mapping fixture whose carry the mapping test pins by
    /// name.
    #[derive(Serialize)]
    struct HandCase<'a> {
        name: &'a str,
        old: &'a str,
        new: &'a str,
        changes: ChangeSetJson,
    }

    /// One generated pair of the mapping fixture: its texts, the change set
    /// the session logs for it, and its hunks as its blocks give them, which
    /// the mapping test reads instead of the change set's own spans.
    #[derive(Serialize)]
    struct MappingCase<'a> {
        old: &'a str,
        new: &'a str,
        changes: ChangeSetJson,
        hunks: &'a [OracleHunk],
    }

    /// The change set the session logs when the disk turns `old` into `new`.
    fn logged(old: &str, new: &str) -> ChangeSetJson {
        synthetic_changes(old, new, DISK_CLIENT, DiffBudget::OffLock)
    }

    /// The pairs and change sets the workspace app's mapping test reads
    /// (`src/state/docSync.lineHunks.test.ts`): 120 pairs of short lines, 60
    /// of prose-length ones and 40 texts edited in place, each with the
    /// change set the session logs, so a one-span fallback taken where the
    /// hunks should be fails the mapping test. LF only: a CodeMirror document
    /// reads a `\r` as a line break, and a page stops its live session on a
    /// text that holds one.
    fn mapping_fixture() -> String {
        let hand: Vec<String> = HAND_CASES
            .iter()
            .map(|(name, old, new, _)| {
                let case = HandCase {
                    name,
                    old,
                    new,
                    changes: logged(old, new),
                };
                serde_json::to_string(&case).expect("a case serializes")
            })
            .collect();
        let mut rng = Rng(0xf1c5_0000_1e57_cafe);
        let kinds = std::iter::repeat_n(Some(SHORT), 120)
            .chain(std::iter::repeat_n(Some(LONG), 60))
            .chain(std::iter::repeat_n(None, 40));
        let cases: Vec<String> = kinds
            .map(|widths| {
                let pair = match widths {
                    Some(widths) => unique_pair(&mut rng, false, widths),
                    None => edited_lines(&mut rng, false),
                };
                let case = MappingCase {
                    old: &pair.old,
                    new: &pair.new,
                    changes: logged(&pair.old, &pair.new),
                    hunks: &pair.hunks,
                };
                serde_json::to_string(&case).expect("a case serializes")
            })
            .collect();
        format!(
            "{{\n  \"hand\": [\n    {}\n  ],\n  \"cases\": [\n    {}\n  ]\n}}\n",
            hand.join(",\n    "),
            cases.join(",\n    ")
        )
    }

    /// Compare the fixture at `path` with `expected`, or, when `record`,
    /// write `expected` there. Nothing is written otherwise, so a stale
    /// fixture fails the check and leaves the tree as it was.
    fn check_fixture(path: &std::path::Path, expected: &str, record: bool) -> Result<(), String> {
        if record {
            let dir = path.parent().expect("the fixture has a directory");
            std::fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
            return std::fs::write(path, expected)
                .map_err(|e| format!("write {}: {e}", path.display()));
        }
        match std::fs::read_to_string(path) {
            Ok(text) if text == expected => Ok(()),
            Ok(_) => Err(format!(
                "{} is stale: record it with CHAN_RECORD_LINE_HUNKS=1, review it and commit it",
                path.display()
            )),
            Err(e) => Err(format!("read {}: {e}", path.display())),
        }
    }

    /// The fixture is what the session logs, so a change to the hunks or to
    /// the rules that pick the one span reaches the mapping test only
    /// through a fixture someone recorded and reviewed. With
    /// `CHAN_RECORD_LINE_HUNKS=1` this records it instead.
    #[test]
    fn line_hunk_mapping_fixture_is_current() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/line-hunks/mapping.json");
        let record = std::env::var("CHAN_RECORD_LINE_HUNKS").as_deref() == Ok("1");
        if let Err(error) = check_fixture(&path, &mapping_fixture(), record) {
            panic!("{error}");
        }
    }

    #[test]
    fn line_hunk_mapping_fixture_check_writes_only_when_recording() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("mapping.json");
        std::fs::write(&path, "stale").unwrap();
        assert!(check_fixture(&path, "fresh", false).is_err());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "stale",
            "a check that is not recording wrote the fixture"
        );
        check_fixture(&path, "fresh", true).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "fresh");
        check_fixture(&path, "fresh", false).unwrap();
    }
}
