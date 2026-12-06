// The server logs a whole-text replacement (an HTTP save, a change on disk)
// as one change set of line hunks: `line_hunk_diff` in
// crates/chan-server/src/doc_sessions/changes.rs. A tab's unconfirmed edits
// are carried over it by @codemirror/collab's `receiveUpdates`. This holds
// that carry to what the hunks promise, over the pairs and change sets the
// Rust test `line_hunk_mapping_fixture_is_current` writes to
// fixtures/line-hunks/mapping.json:
//   - an edit inside a line no writer touched (a `kept` line of the fixture,
//     known from how the pair was built and not from the change set) lands
//     exactly where it was;
//   - a deletion removes exactly its part outside every hunk and keeps each
//     hunk's new text whole: the part of it inside a hunk is consumed;
//   - an insertion inside a hunk or at its edge is kept whole beside the
//     hunk's new text, never inside it.

import { readFileSync } from "node:fs";
import { ChangeSet, EditorState } from "@codemirror/state";
import { collab, receiveUpdates, sendableUpdates } from "@codemirror/collab";
import { describe, expect, test } from "vitest";

type Case = { old: string; new: string; changes: unknown; kept: [number, number, number][] };
type Edit = { from: number; to: number; insert: string };
type Hunk = { from: number; to: number; text: string };

const FIXTURE = "../../../fixtures/line-hunks/mapping.json";
const cases = (JSON.parse(readFileSync(FIXTURE, "utf8")) as { cases: Case[] }).cases;

/// Deterministic, so a red names the same edit on every run.
function rng(seed: number): (n: number) => number {
  let s = seed >>> 0;
  return (n) => {
    s = (s + 0x6d2b79f5) >>> 0;
    let t = s;
    t = Math.imul(t ^ (t >>> 15), t | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) % n;
  };
}

/// UTF-16 offsets that do not split a surrogate pair, as an edit's ends are.
function boundaries(text: string): number[] {
  const out: number[] = [];
  for (let i = 0; i <= text.length; i++) {
    const low = i < text.length && (text.charCodeAt(i) & 0xfc00) === 0xdc00;
    const high = i > 0 && (text.charCodeAt(i - 1) & 0xfc00) === 0xd800;
    if (!(low && high)) out.push(i);
  }
  return out;
}

/// The change set's replaced ranges of the old text, each with its new text.
function hunks(changes: ChangeSet): Hunk[] {
  const out: Hunk[] = [];
  changes.iterChanges((fromA, toA, _fromB, _toB, inserted) => {
    out.push({ from: fromA, to: toA, text: inserted.toString() });
  });
  return out;
}

/// The tab's text once the server's change arrives over its unconfirmed
/// `local` edit, as the page receives it.
function carry(c: Case, local: Edit): string {
  let state = EditorState.create({ doc: c.old, extensions: [collab({ startVersion: 0, clientID: "tab" })] });
  state = state.update({ changes: local }).state;
  expect(sendableUpdates(state)).toHaveLength(1);
  const changes = ChangeSet.fromJSON(c.changes);
  return receiveUpdates(state, [{ clientID: "$disk", changes }]).state.doc.toString();
}

/// The new text with the old range [from, to) deleted where it is retained:
/// retained text is the old text's own, and each hunk's new text stays whole.
function deletedOutsideHunks(c: Case, all: Hunk[], from: number, to: number): string {
  const retained = (start: number, end: number) =>
    c.old.slice(start, Math.max(start, Math.min(end, from))) + c.old.slice(Math.min(end, Math.max(start, to)), end);
  let out = "";
  let at = 0;
  for (const hunk of all) {
    out += retained(at, hunk.from) + hunk.text;
    at = hunk.to;
  }
  return out + retained(at, c.old.length);
}

/// Where an old offset lands in the new text, counting only the hunks that
/// end before it.
function mapBefore(all: Hunk[], pos: number): number {
  let shift = 0;
  for (const hunk of all) {
    if (hunk.to < pos) shift += hunk.text.length - (hunk.to - hunk.from);
  }
  return pos + shift;
}

function randomText(next: (n: number) => number): string {
  const pool = ["x", "Y", " ", "é", "漢", "😀", "\n"];
  let out = "";
  for (let i = 1 + next(3); i > 0; i--) out += pool[next(pool.length)];
  return out;
}

/// An offset of `ends`, half the time near a hunk of `all` (within four
/// units of either edge), so edits inside, across and over hunks all occur.
function pick(next: (n: number) => number, ends: number[], all: Hunk[]): number {
  if (all.length === 0 || next(2) === 0) return ends[next(ends.length)];
  const hunk = all[next(all.length)];
  const near = ends.filter((i) => i >= hunk.from - 4 && i <= hunk.to + 4);
  return near[next(near.length)];
}

describe("a server line-hunk change carried over a tab's unconfirmed edit", () => {
  test("the fixture's change sets turn each old text into its new text", () => {
    expect(cases.length).toBeGreaterThanOrEqual(100);
    for (const c of cases) {
      expect(c.old.includes("\r") || c.new.includes("\r")).toBe(false);
      const changes = ChangeSet.fromJSON(c.changes);
      expect(changes.length).toBe(c.old.length);
      expect(changes.apply(EditorState.create({ doc: c.old }).doc).toString()).toBe(c.new);
    }
  });

  test("an edit inside a line no writer touched lands exactly", () => {
    const next = rng(0x5eed);
    let deletions = 0;
    let insertions = 0;
    for (const c of cases) {
      for (const [old16, new16, len16] of c.kept) {
        const ends = boundaries(c.old).filter((i) => i >= old16 && i <= old16 + len16);
        const inside = ends.filter((i) => i > old16 && i < old16 + len16);
        for (let round = 0; round < 4; round++) {
          const a = ends[next(ends.length)];
          const b = ends[next(ends.length)];
          const [from, to] = a < b ? [a, b] : [b, a];
          if (from < to) {
            const at = new16 + (from - old16);
            const expected = c.new.slice(0, at) + c.new.slice(at + (to - from));
            expect(carry(c, { from, to, insert: "" }), JSON.stringify({ c, from, to })).toBe(expected);
            deletions++;
          }
          if (inside.length > 0) {
            const pos = inside[next(inside.length)];
            const text = randomText(next);
            const at = new16 + (pos - old16);
            const expected = c.new.slice(0, at) + text + c.new.slice(at);
            expect(carry(c, { from: pos, to: pos, insert: text }), JSON.stringify({ c, pos, text })).toBe(expected);
            insertions++;
          }
        }
      }
    }
    expect(deletions).toBeGreaterThan(300);
    expect(insertions).toBeGreaterThan(300);
  });

  test("a deletion removes its part outside every hunk and keeps each hunk's new text whole", () => {
    const next = rng(0xde1e7e);
    let insideHunk = 0;
    let acrossEdge = 0;
    let overWholeHunk = 0;
    for (const c of cases) {
      const all = hunks(ChangeSet.fromJSON(c.changes));
      const ends = boundaries(c.old);
      for (let round = 0; round < 40; round++) {
        const a = pick(next, ends, all);
        const b = pick(next, ends, all);
        if (a === b) continue;
        const [from, to] = a < b ? [a, b] : [b, a];
        const result = carry(c, { from, to, insert: "" });
        expect(result, JSON.stringify({ c, from, to })).toBe(deletedOutsideHunks(c, all, from, to));
        for (const hunk of all) {
          if (hunk.from === hunk.to) continue;
          if (from >= hunk.from && to <= hunk.to) {
            expect(result, JSON.stringify({ c, from, to })).toBe(c.new);
            insideHunk++;
          } else if (from < hunk.from && to > hunk.to) {
            overWholeHunk++;
          } else if (from < hunk.to && to > hunk.from) {
            acrossEdge++;
          }
        }
      }
    }
    expect(insideHunk).toBeGreaterThan(100);
    expect(acrossEdge).toBeGreaterThan(100);
    expect(overWholeHunk).toBeGreaterThan(100);
  });

  test("an insertion inside a hunk or at its edge stays whole beside the hunk's new text", () => {
    const next = rng(0x1225e7);
    let atHunk = 0;
    let outside = 0;
    for (const c of cases) {
      const all = hunks(ChangeSet.fromJSON(c.changes));
      const ends = boundaries(c.old);
      for (let round = 0; round < 40; round++) {
        const pos = pick(next, ends, all);
        const text = randomText(next);
        const result = carry(c, { from: pos, to: pos, insert: text });
        const hit = all.find((hunk) => pos >= hunk.from && pos <= hunk.to);
        if (hit === undefined) {
          const at = mapBefore(all, pos);
          expect(result, JSON.stringify({ c, pos, text })).toBe(c.new.slice(0, at) + text + c.new.slice(at));
          outside++;
          continue;
        }
        const start = mapBefore(all, hit.from);
        const before = c.new.slice(0, start);
        const after = c.new.slice(start + hit.text.length);
        expect([before + hit.text + text + after, before + text + hit.text + after], JSON.stringify({ c, pos, text })).toContain(result);
        atHunk++;
      }
    }
    expect(atHunk).toBeGreaterThan(300);
    expect(outside).toBeGreaterThan(300);
  });
});
