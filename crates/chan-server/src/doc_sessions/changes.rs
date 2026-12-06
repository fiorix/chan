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
/// exactly.
pub fn replace_diff(old: &str, new: &str) -> ChangeSetJson {
    let mut sections = Vec::new();
    push_trimmed_replace(&mut sections, old, new);
    ChangeSetJson { sections }
}

/// Work budget for the line diff behind [`line_hunk_diff`], in steps of
/// Myers' algorithm: the lines of the changed region times its edit
/// distance. A whole-text replacement is diffed under its session's state
/// lock, and a 2 MiB text can hold a million lines, over which the
/// diff's worst case is quadratic.
const LINE_DIFF_BUDGET: usize = 1 << 22;

/// Express `old -> new` as one replaced span per changed line hunk.
///
/// The hunks are those of `diffy`'s line diff (the diff the three-way
/// merge uses) over the lines from the first that differs to the last,
/// where a line ends after its `\n`, so a `\r` is line content. Each hunk
/// is replaced whole, trimmed only by the common prefix and suffix of
/// its old and new text at char boundaries, and the text between hunks
/// is retained: a client's unconfirmed edit there maps exactly, and one
/// inside a hunk is consumed by it. A hunk is never interleaved by
/// character, which would map a client's pending deletion onto scattered
/// characters of the new text. A changed region that would cost more
/// than [`LINE_DIFF_BUDGET`] to diff is [`replace_diff`]'s one span.
/// `apply(old, ..)` of the result yields `new` exactly.
pub fn line_hunk_diff(old: &str, new: &str) -> ChangeSetJson {
    let old_lines: Vec<&str> = old.split_inclusive('\n').collect();
    let new_lines: Vec<&str> = new.split_inclusive('\n').collect();
    let head = old_lines
        .iter()
        .zip(&new_lines)
        .take_while(|(a, b)| a == b)
        .count();
    let tail = old_lines[head..]
        .iter()
        .rev()
        .zip(new_lines[head..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let old_region = &old_lines[head..old_lines.len() - tail];
    let new_region = &new_lines[head..new_lines.len() - tail];
    if !line_diff_within_budget(old_region, new_region) {
        return replace_diff(old, new);
    }

    let start = old_lines[..head].iter().map(|line| line.len()).sum();
    let old_starts = line_starts(start, old_region);
    let new_starts = line_starts(start, new_region);
    let patch = diffy::DiffOptions::new().set_context_len(0).create_patch(
        &old[start..old_starts[old_region.len()]],
        &new[start..new_starts[new_region.len()]],
    );

    let mut sections = Vec::new();
    let mut retained_from = 0;
    for hunk in patch.hunks() {
        let old_hunk = hunk_lines(hunk.old_range());
        let new_hunk = hunk_lines(hunk.new_range());
        let (old_from, old_to) = (old_starts[old_hunk.start], old_starts[old_hunk.end]);
        let (new_from, new_to) = (new_starts[new_hunk.start], new_starts[new_hunk.end]);
        push_retain(&mut sections, utf16_len(&old[retained_from..old_from]));
        push_trimmed_replace(
            &mut sections,
            &old[old_from..old_to],
            &new[new_from..new_to],
        );
        retained_from = old_to;
    }
    push_retain(&mut sections, utf16_len(&old[retained_from..]));
    ChangeSetJson { sections }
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

/// Append `old -> new` as retain / edit / retain: the byte-level common
/// prefix and suffix, backed off to char boundaries, are retained and
/// the rest is one replaced span.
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
        let lines = if mid_new.is_empty() {
            Vec::new()
        } else {
            mid_new.split('\n').map(str::to_owned).collect()
        };
        sections.push(Section::Edit {
            del: utf16_len(mid_old),
            lines,
        });
    }
    push_retain(sections, utf16_len(&old[old.len() - suffix..]));
}

/// The byte offset of each of `lines` in a text where the first starts
/// at `start`, then the offset one past the last.
fn line_starts(start: usize, lines: &[&str]) -> Vec<usize> {
    let mut starts = Vec::with_capacity(lines.len() + 1);
    let mut at = start;
    starts.push(at);
    for line in lines {
        at += line.len();
        starts.push(at);
    }
    starts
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

/// Whether diffing `old` against `new` by line stays within
/// [`LINE_DIFF_BUDGET`]. The cost is their line count times their edit
/// distance, which is at most that count, so a small region is diffed
/// whatever it holds and a larger one only once its edit distance is
/// measured within the budget.
fn line_diff_within_budget(old: &[&str], new: &[&str]) -> bool {
    let lines = old.len() + new.len();
    if old.is_empty() || new.is_empty() || lines.saturating_mul(lines) <= LINE_DIFF_BUDGET {
        return true;
    }
    let mut ids = HashMap::new();
    let old = line_ids(&mut ids, old);
    let new = line_ids(&mut ids, new);
    edit_distance_at_most(&old, &new, LINE_DIFF_BUDGET / lines)
}

/// Each line's id, equal for equal lines, so the measure compares numbers.
fn line_ids<'a>(ids: &mut HashMap<&'a str, usize>, lines: &[&'a str]) -> Vec<usize> {
    lines
        .iter()
        .map(|line| {
            let next = ids.len();
            *ids.entry(*line).or_insert(next)
        })
        .collect()
}

/// Whether the shortest script of deletions and insertions that turns `a`
/// into `b` has at most `max_d` of them: the forward pass of Myers'
/// greedy algorithm ("An O(ND) Difference Algorithm and Its Variations",
/// 1986) stopped after `max_d` steps, at a cost of `(N + M) * max_d`.
fn edit_distance_at_most<T: PartialEq>(a: &[T], b: &[T], max_d: usize) -> bool {
    let (n, m) = (a.len(), b.len());
    // The furthest x reached on each diagonal k = x - y, at k + offset.
    let offset = max_d as isize + 1;
    let mut furthest = vec![0usize; 2 * max_d + 3];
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
            while x < n && y < m && a[x] == b[y] {
                x += 1;
                y += 1;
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

    fn random_line_text(rng: &mut Rng, max_chars: usize, cr: bool) -> String {
        let len = rng.below(max_chars + 1);
        (0..len)
            .map(|_| {
                if cr && rng.below(8) == 0 {
                    '\r'
                } else {
                    LINE_POOL[rng.below(LINE_POOL.len())]
                }
            })
            .collect()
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

    #[test]
    fn line_hunk_diff_applies_to_the_new_text() {
        let mut rng = Rng(0x5eed_1e57_0bad_f00d);
        let mut pool = POOL.to_vec();
        pool.push('\r');
        let text = |rng: &mut Rng| -> String {
            let len = rng.below(41);
            (0..len).map(|_| pool[rng.below(pool.len())]).collect()
        };
        for round in 0..3000 {
            let (old, new) = match round % 3 {
                0 => {
                    let pair = structured_pair(&mut rng, true);
                    (pair.old, pair.new)
                }
                1 => line_edit_pair(&mut rng, true),
                _ => (text(&mut rng), text(&mut rng)),
            };
            let cs = line_hunk_diff(&old, &new);
            let applied = apply(&old, utf16_len(&old), &cs)
                .unwrap_or_else(|e| panic!("{old:?} -> {new:?}: {e}"));
            assert_eq!(applied.text, new, "{old:?} -> {new:?}: {cs:?}");
            assert_eq!(applied.len16, utf16_len(&new));
            assert!(is_canonical(&cs), "{cs:?}");
            let json = serde_json::to_string(&cs).unwrap();
            assert_eq!(serde_json::from_str::<ChangeSetJson>(&json).unwrap(), cs);
        }
    }

    #[test]
    fn line_hunk_diff_retains_every_unchanged_line() {
        let mut rng = Rng(0x7a11_c0de_d00d_b0a7);
        let mut checked = 0;
        for _ in 0..2000 {
            let pair = structured_pair(&mut rng, true);
            let cs = line_hunk_diff(&pair.old, &pair.new);
            // Each retain as (old start, new start, length), in UTF-16.
            let mut retains = Vec::new();
            let (mut old16, mut new16) = (0, 0);
            for section in &cs.sections {
                match section {
                    Section::Retain(n) => {
                        retains.push((old16, new16, *n));
                        old16 += n;
                        new16 += n;
                    }
                    Section::Edit { del, lines } => {
                        old16 += del;
                        new16 += utf16_len(&lines.join("\n"));
                    }
                }
            }
            for line in &pair.kept {
                checked += 1;
                assert!(
                    retains.iter().any(|&(old16, new16, len)| {
                        old16 <= line.old16
                            && line.old16 + line.len16 <= old16 + len
                            && line.new16 + old16 == new16 + line.old16
                    }),
                    "{:?} -> {:?}: kept line {line:?} is not retained in {cs:?}",
                    pair.old,
                    pair.new
                );
            }
        }
        assert!(checked > 2000, "only {checked} kept lines were checked");
    }

    #[test]
    fn line_hunk_diff_changes_one_line_in_one_span_inside_it() {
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

            // The span the line alone gives: its common prefix by char
            // first, then the common suffix of what is left.
            let old_line: Vec<char> = lines[at].chars().collect();
            let new_line: Vec<char> = new_lines[at].chars().collect();
            let prefix = old_line
                .iter()
                .zip(&new_line)
                .take_while(|(a, b)| a == b)
                .count();
            let suffix = old_line[prefix..]
                .iter()
                .rev()
                .zip(new_line[prefix..].iter().rev())
                .take_while(|(a, b)| a == b)
                .count();
            let deleted: String = old_line[prefix..old_line.len() - suffix].iter().collect();
            let inserted: String = new_line[prefix..new_line.len() - suffix].iter().collect();
            let kept_prefix: String = old_line[..prefix].iter().collect();
            let head = utf16_len(&lines[..at].concat()) + utf16_len(&kept_prefix);
            let tail = utf16_len(&old) - head - utf16_len(&deleted);
            let mut expected = Vec::new();
            if head > 0 {
                expected.push(Section::Retain(head));
            }
            expected.push(Section::Edit {
                del: utf16_len(&deleted),
                lines: if inserted.is_empty() {
                    Vec::new()
                } else {
                    vec![inserted]
                },
            });
            if tail > 0 {
                expected.push(Section::Retain(tail));
            }
            assert_eq!(
                line_hunk_diff(&old, &new).sections,
                expected,
                "{old:?} -> {new:?}"
            );
        }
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
            let cs = line_hunk_diff(&old, &new);
            let units: Vec<u16> = old.encode_utf16().collect();
            let newline = u16::from(b'\n');
            // Between two edits, the retained text holds a whole line: one
            // from its start through its newline.
            let mut at = 0usize;
            let mut previous_edit_end = None;
            for section in &cs.sections {
                match section {
                    Section::Retain(n) => at += *n as usize,
                    Section::Edit { del, .. } => {
                        if let Some(from) = previous_edit_end {
                            let line_start =
                                (from..at).find(|&i| i == 0 || units[i - 1] == newline);
                            let whole =
                                line_start.is_some_and(|start| units[start..at].contains(&newline));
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
                    edit_distance_at_most(&a, &b, max_d),
                    distance <= max_d,
                    "{a:?} -> {b:?} within {max_d} (distance {distance})"
                );
            }
        }
    }

    #[test]
    fn line_hunk_diff_is_one_span_past_the_work_budget() {
        // Every odd line of 1,500 changes: a region of 2,998 lines, whose
        // edit distance (1,500) is past the 1,399 the budget allows it.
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
        let cs = line_hunk_diff(&old, &new);
        assert_eq!(cs, replace_diff(&old, &new));
        assert_eq!(apply(&old, utf16_len(&old), &cs).unwrap().text, new);
    }

    #[test]
    fn line_hunk_diff_splits_a_long_text_within_the_work_budget() {
        // Two lines change 59,998 lines apart: a region far past the size
        // diffed unconditionally, whose edit distance (4) is within budget.
        let old: String = (0..60_000).map(|i| format!("line {i}\n")).collect();
        let new =
            old.replacen("line 1\n", "line one\n", 1)
                .replacen("line 59999\n", "line last\n", 1);
        let cs = line_hunk_diff(&old, &new);
        let edits = cs
            .sections
            .iter()
            .filter(|section| matches!(section, Section::Edit { .. }))
            .count();
        assert_eq!(edits, 2, "{:?}", cs.sections);
        assert_eq!(apply(&old, utf16_len(&old), &cs).unwrap().text, new);
    }

    /// One pair of the mapping fixture, in field order.
    #[derive(Serialize)]
    struct MappingCase<'a> {
        old: &'a str,
        new: &'a str,
        changes: &'a ChangeSetJson,
        kept: Vec<[u64; 3]>,
    }

    /// The pairs and change sets the workspace app's mapping test reads
    /// (`src/state/lineHunkMapping.test.ts`), with each kept line as its
    /// old offset, new offset and length in UTF-16 units. LF only: a
    /// CodeMirror document reads a `\r` as a line break, and a page stops
    /// its live session on a text that holds one.
    fn mapping_fixture() -> String {
        let mut rng = Rng(0xf1c5_0000_1e57_cafe);
        let mut cases = Vec::new();
        for round in 0..120 {
            let pair = if round % 3 < 2 {
                structured_pair(&mut rng, false)
            } else {
                let (old, new) = line_edit_pair(&mut rng, false);
                Pair {
                    old,
                    new,
                    kept: Vec::new(),
                }
            };
            let changes = line_hunk_diff(&pair.old, &pair.new);
            let case = MappingCase {
                old: &pair.old,
                new: &pair.new,
                changes: &changes,
                kept: pair
                    .kept
                    .iter()
                    .map(|line| [line.old16, line.new16, line.len16])
                    .collect(),
            };
            cases.push(serde_json::to_string(&case).expect("a case serializes"));
        }
        format!(
            "{{\n  \"cases\": [\n    {}\n  ]\n}}\n",
            cases.join(",\n    ")
        )
    }

    /// The fixture is what this crate's `line_hunk_diff` writes today. A
    /// stale one is rewritten and the test fails, so a change to the hunks
    /// reaches the mapping test only through a reviewed fixture.
    #[test]
    fn line_hunk_mapping_fixture_is_current() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/line-hunks/mapping.json");
        let expected = mapping_fixture();
        if std::fs::read_to_string(&path).ok().as_deref() == Some(expected.as_str()) {
            return;
        }
        std::fs::create_dir_all(path.parent().expect("the fixture has a directory"))
            .expect("create the fixture directory");
        std::fs::write(&path, &expected).expect("write the fixture");
        panic!(
            "{} was stale and is rewritten: review it, commit it and run again",
            path.display()
        );
    }
}
