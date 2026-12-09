// @vitest-environment jsdom
//
// The server logs a whole-text replacement (an HTTP save, a change on disk, a
// reload from disk) as one change set of line hunks: `synthetic_changes` in
// crates/chan-server/src/doc_sessions/mod.rs replaces each changed hunk's
// whole lines and retains the lines between hunks, or, where it falls back,
// replaces every changed line whole as one span. This drives the change sets
// it logs, as `updates` frames from fixtures/line-hunks/mapping.json, into a
// live docSync session whose tab holds one unconfirmed edit, and reads the
// editor:
//   - named pairs, whose results are pinned here;
//   - generated pairs of short lines and of prose-length ones, whose lines are
//     each unique within their text, so their hunks are known from how the
//     pair was built (the fixture's `hunks`), not from the change set under
//     test. A deletion removes the old text's own characters outside every
//     hunk and leaves each hunk's new lines whole; the text of an insertion
//     or a replacement lands whole where it was typed or, typed at a hunk,
//     beside that hunk's new lines.
// The Rust test `line_hunk_mapping_fixture_is_current` fails while the fixture
// is not what the server sends; CHAN_RECORD_LINE_HUNKS=1 makes it record it.
//
// The page builds a change of whole lines too, wherever it knows a change only
// as two texts and sends it: Overwrite server text is the difference from the
// server's text to the tab's. The same fixture's pairs, taken as the server's
// text and the tab's, pin that it replaces whole changed lines and keeps
// whole lines, so another writer's change that lands before the server takes
// it removes nothing from a line the tab's text changed.
//
// So is the text of an editor no collab carried while a push waited for its
// answer, which the session sends as an edit on the text that push made: a
// line typed between two lines is sent as that line.
//
// An edit built from two texts is not what the person typed, so the session
// maps it under another writer's update only where the two do not touch:
// whole lines replaced and an edit strictly inside other lines are the same
// two changes in either order. Where an update taken before the edit's own
// echo overlaps or abuts the lines the edit replaces, the tab keeps its text
// and the session asks which text to keep, unless the update made the
// server's text the tab's. The last sections pin that for each way such an
// edit is built, with the same typing carried by collab as the control.

import { readFileSync } from "node:fs";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import { ChangeSet, EditorState } from "@codemirror/state";
import { EditorView } from "@codemirror/view";
import { setSocketFactory } from "../api/transport";
import { acquireDocSession, resetDocSyncForTests } from "./docSync.svelte";
import { fileTab } from "../__tests__/tabs";

type Edit = { from: number; to: number; insert: string };
/// A hunk as its pair was built: the old text's range it replaces and the
/// new lines that replace it.
type Hunk = [from: number, to: number, text: string];
type HandCase = { name: string; old: string; new: string; changes: unknown };
type Case = { old: string; new: string; changes: unknown; hunks: Hunk[] };

// Relative to the package directory vitest runs from.
const FIXTURE = "../../../fixtures/line-hunks/mapping.json";
const fixture = JSON.parse(readFileSync(FIXTURE, "utf8")) as { hand: HandCase[]; cases: Case[] };

class FakeSocket {
  readyState = 0;
  sent: Record<string, unknown>[] = [];
  onopen: (() => void) | null = null;
  onmessage: ((e: { data: string }) => void) | null = null;
  onclose: (() => void) | null = null;
  onerror: (() => void) | null = null;
  constructor(readonly url: string) {
    sockets.push(this);
  }
  send(data: string): void {
    this.sent.push(JSON.parse(data) as Record<string, unknown>);
  }
  close(): void {
    this.readyState = 3;
  }
  open(): void {
    this.readyState = 1;
    this.onopen?.();
  }
  frame(f: unknown): void {
    this.onmessage?.({ data: JSON.stringify(f) });
  }
  pushes(): Record<string, unknown>[] {
    return this.sent.filter((f) => f.type === "push");
  }
}

/// The bound of each property test below. Each opens a session per edit,
/// 1,320 or 2,640 of them over the fixture's 220 cases: 3 to 6 s alone, and
/// 20 to over 30 s inside the whole suite in a gate guest of 4 CPUs and
/// 8 GiB, where vitest sizes its pool by the host's cores. The default 30 s
/// is a hang check, not a product bound.
const PROPERTY_MS = 120_000;

const sockets: FakeSocket[] = [];
let tabs = 0;

async function micro(): Promise<void> {
  for (let i = 0; i < 8; i++) await Promise.resolve();
}

/// The tab's text once `changes` arrives from the disk over its one
/// unconfirmed edit `local`: the session is attached at `old`, the edit is
/// typed and pushed, and the `updates` frame lands before the push is echoed.
async function carry(old: string, changes: unknown, local: Edit): Promise<string> {
  tabs += 1;
  const tab = fileTab({ id: `line-hunks-${tabs}`, content: old, saved: old, savedMtimeNs: "1000000000", mode: "source" });
  const session = acquireDocSession(tab);
  expect(session).not.toBeNull();
  const sock = sockets[sockets.length - 1]!;
  const parent = document.createElement("div");
  document.body.append(parent);
  const view = new EditorView({
    parent,
    state: EditorState.create({
      doc: old,
      extensions: [
        session!.extension(),
        EditorView.updateListener.of((u) => {
          if (u.docChanged) tab.content = u.state.doc.toString();
        }),
      ],
    }),
  });
  await micro();
  sock.open();
  sock.frame({ type: "snapshot", path: tab.path, version: 0, doc: old, dirty: false, mtime_ns: "1000000000", cursors: [] });
  await micro();
  view.dispatch({ changes: local });
  await micro();
  expect(sock.pushes(), "the edit is pushed and unconfirmed").toHaveLength(1);
  sock.frame({ type: "updates", version: 0, updates: [{ clientID: "$disk", changes }] });
  await micro();
  const text = view.state.doc.toString();
  view.destroy();
  parent.remove();
  resetDocSyncForTests();
  return text;
}

function hand(name: string): HandCase {
  const found = fixture.hand.find((c) => c.name === name);
  if (!found) throw new Error(`no hand case named ${name}`);
  return found;
}

/// The old text in [start, end) less what `local` deletes there.
function keptBetween(old: string, start: number, end: number, local: Edit): string {
  const cutFrom = Math.min(Math.max(local.from, start), end);
  const cutTo = Math.min(Math.max(local.to, start), end);
  return old.slice(start, cutFrom) + old.slice(cutTo, end);
}

/// The texts the tab may hold once a writer's `hunks` arrive over `local`:
/// the old text's own characters outside every hunk less what `local`
/// deletes there, each hunk's new lines whole, and the text `local` types
/// whole where it was typed or, typed at a hunk (at its edges included), on
/// either side of that hunk's new lines.
function expected(old: string, hunks: Hunk[], local: Edit): string[] {
  const at = hunks.findIndex(([from, to]) => local.from >= from && local.from <= to);
  const segment = (start: number, end: number) =>
    at === -1 && local.from >= start && local.from <= end
      ? keptBetween(old, start, local.from, local) + local.insert + keptBetween(old, local.from, end, local)
      : keptBetween(old, start, end, local);
  const build = (before: boolean) => {
    let out = "";
    let pos = 0;
    hunks.forEach(([from, to, text], i) => {
      out += segment(pos, from);
      if (i !== at) out += text;
      else out += before ? local.insert + text : text + local.insert;
      pos = to;
    });
    return out + segment(pos, old.length);
  };
  return [...new Set([build(true), build(false)])];
}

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

/// An offset of `ends`, half the time within four units of an edge of one of
/// `hunks`, so edits inside, across and over hunks all occur.
function pick(next: (n: number) => number, ends: number[], hunks: Hunk[]): number {
  if (hunks.length === 0 || next(2) === 0) return ends[next(ends.length)]!;
  const [from, to] = hunks[next(hunks.length)]!;
  const near = ends.filter((i) => i >= from - 4 && i <= to + 4);
  return near[next(near.length)]!;
}

function randomText(next: (n: number) => number): string {
  const pool = ["x", "Y", " ", "é", "漢", "😀", "\n"];
  let out = "";
  for (let i = 1 + next(3); i > 0; i--) out += pool[next(pool.length)];
  return out;
}

/// How `local` meets `hunks`, for the counts that keep a property from
/// passing on edits that never reach a hunk.
function meets(hunks: Hunk[], local: Edit): "inside" | "across" | "over" | "outside" {
  for (const [from, to] of hunks) {
    if (from === to) continue;
    if (local.from >= from && local.to <= to) return "inside";
    if (local.from < from && local.to > to) return "over";
    if (local.from < to && local.to > from) return "across";
  }
  return "outside";
}

beforeEach(() => {
  localStorage.setItem("chan.docsync", "1");
  sockets.length = 0;
  setSocketFactory((url) => new FakeSocket(url) as unknown as WebSocket);
});

afterEach(() => {
  resetDocSyncForTests();
  setSocketFactory(null);
  document.body.replaceChildren();
  localStorage.clear();
});

describe("a disk change of line hunks carried over a tab's unconfirmed edit", () => {
  test("the fixture's change sets turn each old text into its new text", () => {
    expect(fixture.cases.length).toBeGreaterThanOrEqual(100);
    for (const c of [...fixture.hand, ...fixture.cases]) {
      expect(c.old.includes("\r") || c.new.includes("\r")).toBe(false);
      const changes = ChangeSet.fromJSON(c.changes);
      expect(changes.length).toBe(c.old.length);
      expect(changes.apply(EditorState.create({ doc: c.old }).doc).toString()).toBe(c.new);
    }
  });

  test.each([
    // Deleting a line the writer changed: the writer's line stays whole and
    // no two lines are joined.
    { name: "one changed line", local: { from: 2, to: 4, insert: "" }, result: "a\nB\nc\n" },
    { name: "two changed copies of a line", local: { from: 2, to: 4, insert: "" }, result: "a\nB\na\nB\n" },
    { name: "two lines changed at their end", local: { from: 2, to: 6, insert: "" }, result: "a\nbaz\nx\nbaz\nc\n" },
    { name: "a word inserted inside a line", local: { from: 2, to: 16, insert: "" }, result: "a\nthe quick brown fox\nnext\n" },
    // Deleting inside a line the writer dropped leaves the line the writer kept.
    { name: "a dropped first line", local: { from: 1, to: 3, insert: "" }, result: "foo2\n" },
    // A deletion inside the writer's changed line comes back, and an
    // insertion there moves to the line's edge: no text is lost.
    { name: "a changed line between kept ones", local: { from: 5, to: 6, insert: "" }, result: "one\ntwo!\nthree\n" },
    { name: "a changed line between kept ones", local: { from: 5, to: 5, insert: "X" }, result: "one\ntwo!\nXthree\n" },
    // Edits outside every hunk land exactly.
    { name: "a changed line between kept ones", local: { from: 0, to: 2, insert: "" }, result: "e\ntwo!\nthree\n" },
    { name: "a changed line between kept ones", local: { from: 10, to: 10, insert: "Y" }, result: "one\ntwo!\nthYree\n" },
    // A replacement across the hunk's end: the part inside is consumed, the
    // kept line loses what was deleted of it, the typed text lands beside the
    // writer's line.
    { name: "a changed line between kept ones", local: { from: 6, to: 9, insert: "Z" }, result: "one\ntwo!\nZhree\n" },
    { name: "a last line with no newline", local: { from: 2, to: 3, insert: "" }, result: "a\nc" },
    { name: "an added line", local: { from: 0, to: 1, insert: "A" }, result: "A\nb\n" },
    // An edit on the line kept between two hunks lands exactly.
    { name: "two changed copies of a line", local: { from: 4, to: 5, insert: "" }, result: "a\nB\n\nB\n" },
    // A long line edited in place is replaced whole, never trimmed to the
    // writer's word: deleting the old line takes nothing of the new one.
    {
      name: "a long line edited in place",
      local: { from: 2, to: 35, insert: "" },
      result: "a\nthe quick brown fox jumps over the dog\nnext\n",
    },
    // Two long lines changed at their inner ends keep the short line between
    // them retained, so a deletion there lands.
    {
      name: "two long lines changed around a short one",
      local: { from: 66, to: 71, insert: "" },
      result:
        "A line of prose that runs on for about sixty characters, OK.\nkeep line\nSo does this one, which the writer edits at its very start.\n",
    },
    // A last line with no newline is kept when a line is added after it or
    // removed from after it, so an edit inside it lands exactly.
    { name: "a line added after a last line with no newline", local: { from: 4, to: 4, insert: "X" }, result: "a\nboXb\nc" },
    { name: "a line added after a last line with no newline", local: { from: 3, to: 4, insert: "" }, result: "a\nbb\nc" },
    { name: "the line after a last one removed, leaving no newline", local: { from: 4, to: 4, insert: "X" }, result: "a\nboXb" },
    { name: "the line after a last one removed, leaving no newline", local: { from: 3, to: 4, insert: "" }, result: "a\nbb" },
    {
      name: "a line changed and one added after a last line with no newline",
      local: { from: 4, to: 4, insert: "X" },
      result: "a\nboXb\nc",
    },
    { name: "a line changed and a newline added after the last line", local: { from: 4, to: 4, insert: "X" }, result: "a\nboXb\n" },
  ])("$name, from $local.from to $local.to typing $local.insert", async ({ name, local, result }) => {
    const c = hand(name);
    expect(await carry(c.old, c.changes, local)).toBe(result);
  });

  test("a deletion keeps every new line whole and deletes only the old text's own characters", async () => {
    const next = rng(0xde1e7e);
    const counts = { inside: 0, across: 0, over: 0, outside: 0 };
    for (const c of fixture.cases) {
      const ends = boundaries(c.old);
      for (let round = 0; round < 12; round++) {
        const a = pick(next, ends, c.hunks);
        const b = pick(next, ends, c.hunks);
        if (a === b) continue;
        const local = { from: Math.min(a, b), to: Math.max(a, b), insert: "" };
        expect(expected(c.old, c.hunks, local), JSON.stringify({ c, local })).toContain(await carry(c.old, c.changes, local));
        counts[meets(c.hunks, local)] += 1;
      }
    }
    expect(counts.inside).toBeGreaterThan(30);
    expect(counts.across).toBeGreaterThan(100);
    expect(counts.over).toBeGreaterThan(50);
    expect(counts.outside).toBeGreaterThan(100);
  }, PROPERTY_MS);

  test("an insertion lands whole where it was typed, or beside a hunk's new lines when typed at it", async () => {
    const next = rng(0x1225e7);
    let atHunk = 0;
    let outside = 0;
    for (const c of fixture.cases) {
      const ends = boundaries(c.old);
      for (let round = 0; round < 6; round++) {
        const pos = pick(next, ends, c.hunks);
        const local = { from: pos, to: pos, insert: randomText(next) };
        expect(expected(c.old, c.hunks, local), JSON.stringify({ c, local })).toContain(await carry(c.old, c.changes, local));
        if (c.hunks.some(([from, to]) => pos >= from && pos <= to)) atHunk += 1;
        else outside += 1;
      }
    }
    expect(atHunk).toBeGreaterThan(150);
    expect(outside).toBeGreaterThan(150);
  }, PROPERTY_MS);

  test("a replacement deletes as a deletion does and lands its text as an insertion does", async () => {
    const next = rng(0x5e7ace);
    const counts = { inside: 0, across: 0, over: 0, outside: 0 };
    for (const c of fixture.cases) {
      const ends = boundaries(c.old);
      for (let round = 0; round < 6; round++) {
        const a = pick(next, ends, c.hunks);
        const b = pick(next, ends, c.hunks);
        if (a === b) continue;
        const local = { from: Math.min(a, b), to: Math.max(a, b), insert: randomText(next) };
        expect(expected(c.old, c.hunks, local), JSON.stringify({ c, local })).toContain(await carry(c.old, c.changes, local));
        counts[meets(c.hunks, local)] += 1;
      }
    }
    expect(counts.inside).toBeGreaterThan(30);
    expect(counts.across).toBeGreaterThan(80);
    expect(counts.outside).toBeGreaterThan(80);
  }, PROPERTY_MS);
});

type Push = { version: number; updates: { clientID: string; changes: unknown }[] };

/// A tab that holds `mine` over the saved text `base` meets a server that
/// holds `server`, neither of them the base: it asks which text to keep, and
/// the person chooses Overwrite server text. With `bound: "after"` no editor
/// is bound when the person chooses, and one binds afterwards. `choiceMs` is
/// how long the choice took.
async function overwrite(server: string, mine: string, base: string, bound: "before" | "after" = "before"):
    Promise<{ sock: FakeSocket; view: EditorView; session: NonNullable<ReturnType<typeof acquireDocSession>>; end: () => void; choiceMs: number }> {
  tabs += 1;
  const tab = fileTab({ id: `line-hunks-${tabs}`, content: mine, saved: base, savedMtimeNs: "1000000000", mode: "source" });
  const session = acquireDocSession(tab);
  expect(session).not.toBeNull();
  const sock = sockets[sockets.length - 1]!;
  const parent = document.createElement("div");
  document.body.append(parent);
  const bind = () => new EditorView({
    parent,
    state: EditorState.create({
      doc: mine,
      extensions: [
        session!.extension(),
        EditorView.updateListener.of((u) => {
          if (u.docChanged) tab.content = u.state.doc.toString();
        }),
      ],
    }),
  });
  let view = bound === "before" ? bind() : null;
  await micro();
  sock.open();
  sock.frame({ type: "snapshot", path: tab.path, version: 3, doc: server, dirty: false, mtime_ns: "2000000000", cursors: [] });
  await micro();
  expect(session!.firstAttachChoicePending(), "fixture: the tab asks which text to keep").toBe(true);
  const choosing = performance.now();
  const chose = session!.chooseFirstAttach("overwrite");
  const choiceMs = performance.now() - choosing;
  expect(chose).toBe(true);
  await micro();
  if (view === null) {
    expect(sock.pushes(), "fixture: nothing is sent before an editor binds").toHaveLength(0);
    view = bind();
    await micro();
  }
  const shown = view;
  return { sock, view: shown, session: session!, end: () => { shown.destroy(); parent.remove(); resetDocSyncForTests(); }, choiceMs };
}

/// The updates of a push as one change of `over`.
function pushed(push: Push, over: string): ChangeSet {
  let all = ChangeSet.empty(over.length);
  for (const u of push.updates) all = all.compose(ChangeSet.fromJSON(u.changes));
  return all;
}

const applied = (text: string, changes: ChangeSet): string => changes.apply(EditorState.create({ doc: text }).doc).toString();

/// The parts of `old` that `changes` keeps which are not runs of whole lines:
/// a kept part begins where a line begins, and ends where a line ends, with
/// that line's newline or before it.
function keptPartLines(old: string, changes: ChangeSet): string[] {
  const broken: string[] = [];
  let from = 0;
  const kept = (to: number) => {
    if (to > from) {
      const begins = from === 0 || old[from - 1] === "\n";
      const ends = to === old.length || old[to - 1] === "\n" || old[to] === "\n";
      if (!begins || !ends) broken.push(old.slice(from, to));
    }
  };
  changes.iterChangedRanges((fromA, toA) => {
    kept(fromA);
    from = toA;
  });
  kept(old.length);
  return broken;
}

describe("a change the page builds from two texts to send", () => {
  // The overwrite is the difference of two texts too, so it is not mapped
  // under another writer's update either: met by one before the server takes
  // it, the tab keeps the person's text and the session asks again.
  test("Overwrite server text met by another writer's change before the server takes it keeps the tab's text and asks again", async () => {
    const server = "[P1]\n[X1]\nhello";
    const mine = "hello\n[T1]\n[T2]";
    const { sock, view, end, session } = await overwrite(server, mine, "hello");
    const first = sock.pushes() as unknown as Push[];
    expect(first.map((p) => p.version), "the overwrite is pushed over the server's text").toEqual([3]);
    expect(applied(server, pushed(first[0]!, server))).toBe(mine);

    // Another program takes its first line out again, and the server takes
    // that before it reads the push, which it then answers stale.
    sock.frame({ type: "updates", version: 3, updates: [{ clientID: "$disk",
      changes: ChangeSet.of({ from: 0, to: 5 }, server.length).toJSON() }] });
    sock.frame({ type: "push-stale", version: 4 });
    await micro();
    const met = { shown: view.state.doc.toString(), pushes: sock.pushes().length, asks: session.firstAttachChoicePending() };
    // The person chooses again, over the text the server holds now.
    expect(session.chooseFirstAttach("overwrite")).toBe(true);
    await micro();
    const theirs = "[X1]\nhello";
    const again = (sock.pushes() as unknown as Push[])[1];
    const chosen = again === undefined ? null : { version: again.version, text: applied(theirs, pushed(again, theirs)) };
    end();

    expect({ met, chosen }).toEqual({ met: { shown: mine, pushes: 1, asks: true }, chosen: { version: 4, text: mine } });
  });

  test.each(["before", "after"] as const)("Overwrite server text replaces whole changed lines and keeps whole lines, an editor bound %s the choice", async (bound) => {
    const pairs: [string, string][] = [
      ["[P1]\n[X1]\nhello", "hello\n[T1]\n[T2]"],
      ["hello", "hello\n[T1]"],
      ["hello\n[T1]", "hello"],
      ["a\n\nb", "x\n\ny"],
      ["one\ntwo\nthree\n", "one\n2\nthree\n"],
      ["", "typed"],
      ["typed", ""],
      ["same end\n", "same end"],
      ...[...fixture.hand, ...fixture.cases].map((c): [string, string] => [c.old, c.new]),
    ];
    let checked = 0;
    for (const [server, mine] of pairs) {
      if (server === mine) continue;
      // A base that is neither text, so the tab asks.
      const base = `${server}\nneither\n${mine}`;
      const { sock, end } = await overwrite(server, mine, base, bound);
      const [push] = sock.pushes() as unknown as Push[];
      end();
      expect(push, JSON.stringify({ server, mine })).toBeDefined();
      const changes = pushed(push!, server);
      expect(applied(server, changes), JSON.stringify({ server, mine })).toBe(mine);
      expect(keptPartLines(server, changes), JSON.stringify({ server, mine })).toEqual([]);
      checked += 1;
    }
    expect(checked).toBeGreaterThan(100);
  });

  // A guard: a line both texts hold alike is kept, not sent again. Another
  // writer's edit strictly inside it, taken before the overwrite, touches no
  // line the overwrite replaces: it is not written over and nothing is asked,
  // and the overwrite is sent again on the text that holds it.
  test("Overwrite server text does not send a line both texts hold, and another writer's edit inside it is kept, not written over, with nothing asked", async () => {
    const server = "a\nkeep\nb";
    const mine = "x\nkeep\ny";
    const { sock, view, session, end } = await overwrite(server, mine, "neither");
    const [push] = sock.pushes() as unknown as Push[];
    const replaced: string[] = [];
    pushed(push!, server).iterChangedRanges((fromA, toA) => replaced.push(server.slice(fromA, toA)));
    sock.frame({ type: "updates", version: 3, updates: [{ clientID: "peer",
      changes: ChangeSet.of({ from: 4, insert: "!" }, server.length).toJSON() }] });
    sock.frame({ type: "push-stale", version: 4 });
    await micro();
    const theirs = "a\nke!ep\nb";
    const again = (sock.pushes() as unknown as Push[]).at(-1)!;
    const met = { shown: view.state.doc.toString(), pushes: sock.pushes().length, asks: session.firstAttachChoicePending(),
      resent: again.version, makes: applied(theirs, pushed(again, theirs)), parts: keptPartLines(theirs, pushed(again, theirs)) };
    end();

    expect({ replaced, met }).toEqual({ replaced: ["a\n", "\nb"],
      met: { shown: "x\nke!ep\ny", pushes: 2, asks: false, resent: 4, makes: "x\nke!ep\ny", parts: [] } });
  });

  // The same edit at an end of a line the overwrite replaces abuts it: which
  // side it belongs on is not the page's to say.
  test.each([
    ["at the start of the line after a replaced line", 2],
    ["at the end of the line before a replaced line", 6],
    ["inside a replaced line", 1],
  ])("Overwrite server text met by another writer's edit %s is not sent again: the session asks", async (_where, at) => {
    const server = "a\nkeep\nb";
    const mine = "x\nkeep\ny";
    const { sock, view, session, end } = await overwrite(server, mine, "neither");
    sock.frame({ type: "updates", version: 3, updates: [{ clientID: "peer",
      changes: ChangeSet.of({ from: at, insert: "!" }, server.length).toJSON() }] });
    sock.frame({ type: "push-stale", version: 4 });
    await micro();
    const met = { shown: view.state.doc.toString(), pushes: sock.pushes().length, asks: session.firstAttachChoicePending() };
    end();

    expect(met).toEqual({ shown: mine, pushes: 1, asks: true });
  });

  test("Overwrite server text over more distinct lines than a line diff tells apart replaces the one run of changed lines", async () => {
    const lines = Array.from({ length: 64_000 }, (_, i) => `line ${i}`);
    const server = lines.join("\n");
    const changed = [...lines];
    changed[10] = "mine, early";
    changed[63_990] = "mine, late";
    const mine = changed.join("\n");
    const { sock, end } = await overwrite(server, mine, "neither");
    const [push] = sock.pushes() as unknown as Push[];
    end();
    const changes = pushed(push!, server);
    const runs: string[] = [];
    changes.iterChangedRanges((fromA, toA) => runs.push(`${server.slice(fromA, fromA + 8)} .. ${server.slice(toA - 10, toA)}`));

    expect({ whole: applied(server, changes) === mine, parts: keptPartLines(server, changes), runs }).toEqual({
      whole: true, parts: [], runs: ["line 10\n .. ine 63990\n"],
    });
  });

  // Overwrite server text looks through each run of lines it replaces for
  // the lines it takes out, to ask first where another tab shows one, and a
  // run can span nearly all of a large text. Looked for one by one through
  // every line of the run's replacement, that costs the product of the two
  // counts, tens of seconds over 64,000 lines with the page frozen; looked
  // for together it is a pass over each. The bound is many times what the
  // choice costs, for a slow runner.
  test.each([
    ["with two lines changed", (line: string, i: number) => (i === 10 || i === 63_990 ? `mine ${i}` : line)],
    ["with a mark added to every line", (line: string) => `${line}!`],
    ["with every line replaced", (_line: string, i: number) => `row ${i}`],
  ])("Overwrite server text over 64,000 lines %s is chosen within 5 s", async (_shape, edit) => {
    const lines = Array.from({ length: 64_000 }, (_, i) => `line ${i}`);
    const server = lines.join("\n");
    const mine = lines.map(edit).join("\n");
    const { sock, end, choiceMs } = await overwrite(server, mine, "neither");
    const pushes = sock.pushes() as unknown as Push[];
    end();

    expect({ pushes: pushes.length, makes: applied(server, pushed(pushes[0]!, server)) === mine }).toEqual({ pushes: 1, makes: true });
    expect(choiceMs).toBeLessThan(5_000);
  });
});

/// How a push that waits is answered while the editor shows text no collab
/// carried over it:
///   - "answer": the editor is remounted before the push's own echo and
///     answer arrive, and the session attaches the new editor's text over the
///     text the push made;
///   - "redial": the socket is lost first, and the next socket's snapshot
///     holds the text the push made, under the editor that sent the push;
///   - "remount, redial": the same under an editor mounted since.
type Answered = "answer" | "redial" | "remount, redial";

type Remounted = { sock: FakeSocket; view: EditorView; tab: ReturnType<typeof fileTab>; session: NonNullable<ReturnType<typeof acquireDocSession>>; end: () => void };

/// A tab attached to a server whose text becomes `base` by the tab's one
/// push, and whose editor shows `mine` before that push is answered: `base`
/// with what the person typed since. Returns the socket the push's answer
/// came on, where the session sends that typing as an edit on `base`, at
/// version 1.
async function remounted(base: string, mine: string, how: Answered): Promise<Remounted> {
  tabs += 1;
  // The push takes a mark off the end, so its text is `base`.
  const start = `${base}!`;
  const tab = fileTab({ id: `line-hunks-${tabs}`, content: start, saved: start, savedMtimeNs: "1000000000", mode: "source" });
  const session = acquireDocSession(tab);
  expect(session).not.toBeNull();
  const first = sockets[sockets.length - 1]!;
  const parent = document.createElement("div");
  document.body.append(parent);
  const bind = (doc: string) => new EditorView({
    parent,
    state: EditorState.create({
      doc,
      extensions: [
        session!.extension(),
        EditorView.updateListener.of((u) => {
          if (u.docChanged) tab.content = u.state.doc.toString();
        }),
      ],
    }),
  });
  let view = bind(start);
  await micro();
  first.open();
  first.frame({ type: "snapshot", path: tab.path, version: 0, doc: start, dirty: false, mtime_ns: "1000000000", cursors: [] });
  await micro();
  view.dispatch({ changes: { from: base.length, to: start.length } });
  await micro();
  const [push] = first.pushes() as unknown as Push[];
  expect(push, "fixture: the first edit is pushed").toBeDefined();
  expect(applied(start, pushed(push!, start)), "fixture: the push makes the base").toBe(base);
  if (how !== "redial") {
    view.destroy();
    view = bind(base);
    await micro();
  }
  view.dispatch({ changes: { from: 0, to: base.length, insert: mine } });
  await micro();
  expect(first.pushes(), "fixture: nothing more is sent while the push waits").toHaveLength(1);
  let sock = first;
  if (how === "answer") {
    first.frame({ type: "updates", version: 0, updates: push!.updates });
    first.frame({ type: "push-ok", version: 1 });
  } else {
    first.readyState = 3;
    first.onclose?.();
    await vi.advanceTimersByTimeAsync(5_000);
    sock = sockets[sockets.length - 1]!;
    expect(sock, "fixture: the session dials again").not.toBe(first);
    sock.open();
    sock.frame({ type: "snapshot", path: tab.path, version: 1, doc: base, dirty: true, mtime_ns: "1000000000", cursors: [] });
  }
  await micro();
  const shown = view;
  return { sock, view: shown, tab, session: session!, end: () => { shown.destroy(); parent.remove(); resetDocSyncForTests(); } };
}

/// What a tab that holds its text and asks reads as.
function held(r: Remounted, sentBefore: number) {
  return { shown: r.view.state.doc.toString(), asks: r.session.firstAttachChoicePending(), reason: r.tab.doc?.choiceReason ?? null,
    sent: r.sock.pushes().length - sentBefore, saved: r.tab.saved, version: r.tab.authorityVersion ?? null };
}

describe("the text of an editor no collab carried while a push waited, sent as an edit", () => {
  beforeEach(() => { vi.useFakeTimers(); });
  afterEach(() => { vi.useRealTimers(); });

  const HOW: Answered[] = ["answer", "redial", "remount, redial"];

  // A line typed between two lines, and the change another writer makes to
  // the line beside it before the server reads the edit, which the server
  // then answers stale. `theirs` is that change as chan-server builds one of a
  // text it learned whole.
  const TYPED: { base: string; mine: string; typed: string; theirs: { from: number; to: number; insert: string }; what: string }[] = [
    { base: "[T1]\n[T3]", mine: "[T1]\n[T2]\n[T3]", typed: "[T2]", theirs: { from: 4, to: 9, insert: "" }, what: "takes the last line out" },
    { base: "alpha\nbeta\ngamma", mine: "alpha\nbeta two\nbeta\ngamma", typed: "beta two",
      theirs: { from: 6, to: 11, insert: "BETA\n" }, what: "rewrites the line after it" },
    { base: "one\ntwo\nthree", mine: "one\ntwo\ntwo and a half\nthree", typed: "two and a half",
      theirs: { from: 7, to: 13, insert: "\nTHREE" }, what: "rewrites the last line" },
    // A line the tab changed in place, and another writer's change inside it.
    { base: "the quick brown fox", mine: "the quick brown dog", typed: "the quick brown dog",
      theirs: { from: 4, to: 4, insert: "very " }, what: "puts a word in that line" },
    { base: "the quick brown fox", mine: "the quick brown dog", typed: "the quick brown dog",
      theirs: { from: 4, to: 10, insert: "" }, what: "takes a word out of that line" },
  ];

  describe.each(HOW)("the push answered by: %s", (how) => {
    test.each(TYPED.slice(0, 3))("$typed typed between two lines of $base is sent as that line", async ({ base, mine, typed }) => {
      const { sock, end } = await remounted(base, mine, how);
      const push = (sock.pushes() as unknown as Push[]).at(-1);
      end();
      expect(push?.version, "the typing is sent on the text the push made").toBe(1);
      const changes = pushed(push!, base);
      const inserted: string[] = [];
      changes.iterChanges((_fromA, _toA, _fromB, _toB, text) => inserted.push(text.toString()));
      expect({ makes: applied(base, changes), parts: keptPartLines(base, changes), inserted }).toEqual({
        makes: mine, parts: [], inserted: [`${typed}\n`],
      });
    });

    // The edit is the difference of two texts, not what the person typed, so
    // it is not mapped under another writer's update: the editor keeps the
    // person's text, the tab names the text the edit was built from, the
    // session asks which text to keep, and nothing is sent again.
    test.each(TYPED)("$typed in $base is held, and not sent again, where another writer $what first", async ({ base, mine, theirs }) => {
      const r = await remounted(base, mine, how);
      const before = r.sock.pushes().length;
      r.sock.frame({ type: "updates", version: 1, updates: [{ clientID: "$disk", changes: ChangeSet.of(theirs, base.length).toJSON() }] });
      await micro();
      const atUpdate = held(r, before);
      r.sock.frame({ type: "push-stale", version: 2 });
      await micro();
      const atAnswer = held(r, before);
      r.end();

      const asked = { shown: mine, asks: true, reason: "combine", sent: 0, saved: base, version: 1 };
      expect({ atUpdate, atAnswer }).toEqual({ atUpdate: asked, atAnswer: asked });
    });

    // The answer says another writer's update is on its way and not what it
    // changes: nothing is sent, and the update decides when it comes.
    test("a stale answer heard before the update it names sends nothing, and the update that touches the edit's lines holds the editor's text", async () => {
      const [{ base, mine, theirs }] = TYPED as [typeof TYPED[number]];
      const r = await remounted(base, mine, how);
      const before = r.sock.pushes().length;
      r.sock.frame({ type: "push-stale", version: 2 });
      await micro();
      const atAnswer = held(r, before);
      r.sock.frame({ type: "updates", version: 1, updates: [{ clientID: "$disk", changes: ChangeSet.of(theirs, base.length).toJSON() }] });
      await micro();
      const atUpdate = held(r, before);
      r.end();

      expect({ atAnswer, atUpdate }).toEqual({
        atAnswer: { shown: mine, asks: false, reason: null, sent: 0, saved: base, version: 1 },
        atUpdate: { shown: mine, asks: true, reason: "combine", sent: 0, saved: base, version: 1 },
      });
    });

    test("a stale answer heard before an update that touches none of the edit's lines: the edit is sent again on the text that holds both", async () => {
      const base = "one\ntwo\nthree\nfour";
      const mine = "one\ntwo and a half\ntwo\nthree\nfour";
      const r = await remounted(base, mine, how);
      const before = r.sock.pushes().length;
      r.sock.frame({ type: "push-stale", version: 2 });
      await micro();
      const atAnswer = held(r, before);
      r.sock.frame({ type: "updates", version: 1, updates: [{ clientID: "peer",
        changes: ChangeSet.of({ from: base.length, insert: "!" }, base.length).toJSON() }] });
      await micro();
      const theirs = `${base}!`;
      const again = (r.sock.pushes() as unknown as Push[]).at(-1)!;
      const atUpdate = { ...held(r, before), resent: again.version, makes: applied(theirs, pushed(again, theirs)) };
      r.end();

      expect({ atAnswer, atUpdate }).toEqual({
        atAnswer: { shown: mine, asks: false, reason: null, sent: 0, saved: base, version: 1 },
        atUpdate: { shown: `${mine}!`, asks: false, reason: null, sent: 1, saved: theirs, version: 2, resent: 2, makes: `${mine}!` },
      });
    });

    // The mark is the unconfirmed edit's, and ends with it: once the server
    // has taken the edit, what the person types next is carried as the change
    // it is, over another writer's update too.
    test("once the server has taken the edit, what is typed next is carried over another writer's update", async () => {
      const [{ base, mine }] = TYPED as [typeof TYPED[number]];
      const r = await remounted(base, mine, how);
      const [edit] = (r.sock.pushes() as unknown as Push[]).slice(-1);
      r.sock.frame({ type: "updates", version: 1, updates: edit!.updates });
      r.sock.frame({ type: "push-ok", version: 2 });
      await micro();
      r.view.dispatch({ changes: { from: r.view.state.doc.length, insert: "\nlast" } });
      await micro();
      // Another writer puts a line first, before the server reads that push.
      r.sock.frame({ type: "updates", version: 2, updates: [{ clientID: "peer", changes: ChangeSet.of({ from: 0, insert: "first\n" }, mine.length).toJSON() }] });
      r.sock.frame({ type: "push-stale", version: 3 });
      await micro();
      const reading = { shown: r.view.state.doc.toString(), asks: r.session.firstAttachChoicePending(),
        resent: (r.sock.pushes() as unknown as Push[]).at(-1)?.version };
      r.end();

      expect(reading).toEqual({ shown: `first\n${mine}\nlast`, asks: false, resent: 3 });
    });

    // The edit keeps its mark where a snapshot of the same text has the
    // session attach the editor's unconfirmed edits again: they still begin
    // with the difference of two texts.
    test("attached again over a snapshot of the same text, the edit is still held where another writer's update is taken first", async () => {
      const [{ base, mine, theirs }] = TYPED as [typeof TYPED[number]];
      const r = await remounted(base, mine, how);
      r.sock.frame({ type: "snapshot", path: r.tab.path, version: 7, doc: base, dirty: true, mtime_ns: "1000000000", cursors: [] });
      r.sock.frame({ type: "push-stale", version: 7 });
      await micro();
      const again = (r.sock.pushes() as unknown as Push[]).at(-1)!;
      expect({ version: again.version, makes: applied(base, pushed(again, base)), asks: r.session.firstAttachChoicePending() },
        "fixture: the edit is attached again and sent on the snapshot").toEqual({ version: 7, makes: mine, asks: false });
      const before = r.sock.pushes().length;
      r.sock.frame({ type: "updates", version: 7, updates: [{ clientID: "$disk", changes: ChangeSet.of(theirs, base.length).toJSON() }] });
      r.sock.frame({ type: "push-stale", version: 8 });
      await micro();
      const reading = held(r, before);
      r.end();

      expect(reading).toEqual({ shown: mine, asks: true, reason: "combine", sent: 0, saved: base, version: 7 });
    });

    test("every pair of the fixture is sent as whole changed lines", async () => {
      let checked = 0;
      for (const c of [...fixture.hand, ...fixture.cases]) {
        if (c.old === c.new) continue;
        const { sock, end } = await remounted(c.old, c.new, how);
        const push = (sock.pushes() as unknown as Push[]).at(-1);
        end();
        expect(push?.version, JSON.stringify(c)).toBe(1);
        const changes = pushed(push!, c.old);
        expect(applied(c.old, changes), JSON.stringify(c)).toBe(c.new);
        expect(keptPartLines(c.old, changes), JSON.stringify(c)).toEqual([]);
        checked += 1;
      }
      expect(checked).toBeGreaterThan(100);
    });
  });
});

/// A line typed above a line that begins with the same characters, and a
/// peer's edit inside the old line that the server takes before it reads the
/// page's edit. The page's first push put "!" at the end. With `carried` the
/// typed line is an edit collab carries (the push was answered first); without
/// it the socket was lost before that answer, and the redial's snapshot shows
/// the push landed, so the session sends the typed line as the difference of
/// two texts.
async function aboveALineAlike(carried: boolean) {
  tabs += 1;
  const start = "alpha\nbeta\ngamma";
  const tab = fileTab({ id: `line-hunks-${tabs}`, content: start, saved: start, savedMtimeNs: "1000000000", mode: "source" });
  const session = acquireDocSession(tab)!;
  let sock = sockets[sockets.length - 1]!;
  const parent = document.createElement("div");
  document.body.append(parent);
  const view = new EditorView({ parent, state: EditorState.create({ doc: start, extensions: [session.extension(),
    EditorView.updateListener.of((u) => { if (u.docChanged) tab.content = u.state.doc.toString(); })] }) });
  await micro();
  sock.open();
  sock.frame({ type: "snapshot", path: tab.path, version: 0, doc: start, dirty: false, mtime_ns: "1000000000", cursors: [] });
  await micro();
  view.dispatch({ changes: { from: start.length, insert: "!" } });
  await micro();
  const [first] = sock.pushes() as unknown as Push[];
  if (carried) {
    sock.frame({ type: "updates", version: 0, updates: first!.updates });
    sock.frame({ type: "push-ok", version: 1 });
    await micro();
  } else {
    sock.readyState = 3;
    sock.onclose?.();
  }
  view.dispatch({ changes: { from: 6, insert: "beta two\n" } });
  await micro();
  if (!carried) {
    await vi.advanceTimersByTimeAsync(5_000);
    sock = sockets[sockets.length - 1]!;
    sock.open();
    sock.frame({ type: "snapshot", path: tab.path, version: 1, doc: `${start}!`, dirty: true, mtime_ns: "1000000000", cursors: [] });
    await micro();
  }
  const edit = (sock.pushes() as unknown as Push[]).at(-1)!;
  const sentBefore = sock.pushes().length;
  // The peer turns the old line's "b" into "B", and the server takes that
  // before it reads the page's edit, which it answers stale.
  sock.frame({ type: "updates", version: 1, updates: [{ clientID: "peer",
    changes: ChangeSet.of({ from: 6, to: 7, insert: "B" }, `${start}!`.length).toJSON() }] });
  sock.frame({ type: "push-stale", version: 2 });
  await micro();
  return { tab, session, sock, view, edit, sentBefore, end: () => { view.destroy(); parent.remove(); resetDocSyncForTests(); } };
}

describe("a line typed above a line that begins with the same characters, met by a peer's edit inside the old line", () => {
  beforeEach(() => { vi.useFakeTimers(); });
  afterEach(() => { vi.useRealTimers(); });

  test("carried by collab, the typed line and the peer's edit each stay on their own line", async () => {
    const r = await aboveALineAlike(true);
    const again = (r.sock.pushes() as unknown as Push[]).at(-1)!;
    const reading = { shown: r.view.state.doc.toString(), asks: r.session.firstAttachChoicePending(), resent: again.version,
      makes: applied("alpha\nBeta\ngamma!", pushed(again, "alpha\nBeta\ngamma!")) };
    r.end();

    expect(reading).toEqual({ shown: "alpha\nbeta two\nBeta\ngamma!", asks: false, resent: 2, makes: "alpha\nbeta two\nBeta\ngamma!" });
  });

  test("sent as the difference of two texts, it goes as the typed line, and the peer's edit changes neither writer's line: the session holds the tab's text and asks", async () => {
    const r = await aboveALineAlike(false);
    const reading = { edit: r.edit.updates.map((u) => u.changes), version: r.edit.version, shown: r.view.state.doc.toString(),
      asks: r.session.firstAttachChoicePending(), reason: r.tab.doc?.choiceReason ?? null, sent: r.sock.pushes().length - r.sentBefore,
      saved: r.tab.saved };
    // Use server text: the peer's edit is on the line it was made on.
    const chose = r.session.chooseFirstAttach("reload");
    await micro();
    const taken = r.view.state.doc.toString();
    r.end();

    expect(reading).toEqual({
      edit: [[6, [0, "beta two", ""], 11]], version: 1, shown: "alpha\nbeta two\nbeta\ngamma!", asks: true, reason: "combine", sent: 0,
      saved: "alpha\nbeta\ngamma!",
    });
    expect({ chose, taken }).toEqual({ chose: true, taken: "alpha\nBeta\ngamma!" });
  });

  test("Overwrite server text then sends the tab's lines over the server's, as the person chose", async () => {
    const r = await aboveALineAlike(false);
    expect(r.session.chooseFirstAttach("overwrite")).toBe(true);
    await micro();
    const push = (r.sock.pushes() as unknown as Push[]).at(-1)!;
    const reading = { version: push.version, makes: applied("alpha\nBeta\ngamma!", pushed(push, "alpha\nBeta\ngamma!")),
      parts: keptPartLines("alpha\nBeta\ngamma!", pushed(push, "alpha\nBeta\ngamma!")), asks: r.session.firstAttachChoicePending() };
    r.end();

    expect(reading).toEqual({ version: 2, makes: "alpha\nbeta two\nbeta\ngamma!", parts: [], asks: false });
  });
});

describe("text typed before the session's first snapshot, attached as the difference from the server's text", () => {
  /// A tab that holds `mine` over the saved text `base` meets a server that
  /// still holds `base`: the session attaches the tab's text as an edit on it.
  async function typedBeforeAttach(base: string, mine: string) {
    tabs += 1;
    const tab = fileTab({ id: `line-hunks-${tabs}`, content: mine, saved: base, savedMtimeNs: "1000000000", mode: "source" });
    const session = acquireDocSession(tab)!;
    const sock = sockets[sockets.length - 1]!;
    const parent = document.createElement("div");
    document.body.append(parent);
    const view = new EditorView({ parent, state: EditorState.create({ doc: mine, extensions: [session.extension(),
      EditorView.updateListener.of((u) => { if (u.docChanged) tab.content = u.state.doc.toString(); })] }) });
    await micro();
    sock.open();
    sock.frame({ type: "snapshot", path: tab.path, version: 0, doc: base, dirty: false, mtime_ns: "1000000000", cursors: [] });
    await micro();
    const [push] = sock.pushes() as unknown as Push[];
    expect(push === undefined ? null : applied(base, pushed(push, base)), "fixture: the tab's text is sent as an edit on the server's").toBe(mine);
    return { tab, session, sock, view, push: push!, end: () => { view.destroy(); parent.remove(); resetDocSyncForTests(); } };
  }

  const base = "alpha\nbeta\ngamma";
  const mine = "alpha\nbeta two\nbeta\ngamma";

  test("it is built of whole changed lines, over every pair of the fixture", async () => {
    const pairs: [string, string][] = [[base, mine], ["a\nb\nc\n", "a\nB\nc\n"], ["hello", "hello world"],
      ...[...fixture.hand, ...fixture.cases].map((c): [string, string] => [c.old, c.new])];
    let checked = 0;
    for (const [from, to] of pairs) {
      if (from === to) continue;
      const r = await typedBeforeAttach(from, to);
      r.end();
      expect(keptPartLines(from, pushed(r.push, from)), JSON.stringify({ from, to })).toEqual([]);
      checked += 1;
    }
    expect(checked).toBeGreaterThan(100);
  });

  test("another writer's update taken first is not mapped under it: the tab keeps its text and the session asks", async () => {
    const r = await typedBeforeAttach(base, mine);
    r.sock.frame({ type: "updates", version: 0, updates: [{ clientID: "peer",
      changes: ChangeSet.of({ from: 6, to: 7, insert: "B" }, base.length).toJSON() }] });
    r.sock.frame({ type: "push-stale", version: 1 });
    await micro();
    const reading = { shown: r.view.state.doc.toString(), asks: r.session.firstAttachChoicePending(), reason: r.tab.doc?.choiceReason ?? null,
      pushes: r.sock.pushes().length, saved: r.tab.saved, version: r.tab.authorityVersion ?? null };
    r.end();

    expect(reading).toEqual({ shown: mine, asks: true, reason: "combine", pushes: 1, saved: base, version: 0 });
  });

  test("once the server has taken it, what is typed next is carried over another writer's update", async () => {
    const r = await typedBeforeAttach(base, mine);
    r.sock.frame({ type: "updates", version: 0, updates: r.push.updates });
    r.sock.frame({ type: "push-ok", version: r.push.updates.length });
    await micro();
    r.view.dispatch({ changes: { from: mine.length, insert: "\nlast" } });
    await micro();
    const version = r.push.updates.length;
    r.sock.frame({ type: "updates", version, updates: [{ clientID: "peer",
      changes: ChangeSet.of({ from: 15, to: 16, insert: "B" }, mine.length).toJSON() }] });
    r.sock.frame({ type: "push-stale", version: version + 1 });
    await micro();
    const reading = { shown: r.view.state.doc.toString(), asks: r.session.firstAttachChoicePending(),
      resent: (r.sock.pushes() as unknown as Push[]).at(-1)?.version };
    r.end();

    expect(reading).toEqual({ shown: "alpha\nbeta two\nBeta\ngamma\nlast", asks: false, resent: version + 1 });
  });
});

describe("an edit built from two texts, met by another writer's update before the server takes it", () => {
  /// A tab that holds `mine` over the saved text `base` meets a server that
  /// still holds `base`: the session attaches the tab's text as an edit on
  /// it, built of whole changed lines, and sends it at version 0.
  async function builtAtAttach(base: string, mine: string) {
    tabs += 1;
    const tab = fileTab({ id: `line-hunks-${tabs}`, content: mine, saved: base, savedMtimeNs: "1000000000", mode: "source" });
    const session = acquireDocSession(tab)!;
    const sock = sockets[sockets.length - 1]!;
    const parent = document.createElement("div");
    document.body.append(parent);
    const view = new EditorView({ parent, state: EditorState.create({ doc: mine, extensions: [session.extension(),
      EditorView.updateListener.of((u) => { if (u.docChanged) tab.content = u.state.doc.toString(); })] }) });
    await micro();
    sock.open();
    sock.frame({ type: "snapshot", path: tab.path, version: 0, doc: base, dirty: false, mtime_ns: "1000000000", cursors: [] });
    await micro();
    const [push] = sock.pushes() as unknown as Push[];
    expect(push === undefined ? null : applied(base, pushed(push, base)), "fixture: the tab's text is sent as an edit on the server's").toBe(mine);
    /// Another writer's edits, taken by the server before it reads the push,
    /// which it then answers stale.
    const taken = async (...edits: { from: number; to?: number; insert?: string }[]) => {
      let text = base;
      const updates = edits.map((edit) => {
        const changes = ChangeSet.of(edit, text.length);
        text = applied(text, changes);
        return { clientID: "peer", changes: changes.toJSON() };
      });
      sock.frame({ type: "updates", version: 0, updates });
      sock.frame({ type: "push-stale", version: edits.length });
      await micro();
      return text;
    };
    const reads = () => ({ shown: view.state.doc.toString(), asks: session.firstAttachChoicePending(), reason: tab.doc?.choiceReason ?? null,
      pushes: sock.pushes().length, saved: tab.saved, version: tab.authorityVersion ?? null });
    return { tab, session, sock, view, push: push!, taken, reads, end: () => { view.destroy(); parent.remove(); resetDocSyncForTests(); } };
  }

  const base = "one\ntwo\nthree\nfour\nfive";
  const mine = `typed\n${base}`;

  test("a line typed before the first snapshot and a peer's edit five lines below are both kept, with nothing asked, and the edit is sent again on the text that holds the peer's", async () => {
    const r = await builtAtAttach(base, mine);
    const theirs = await r.taken({ from: base.length, insert: "!" });
    const again = (r.sock.pushes() as unknown as Push[]).at(-1)!;
    const reading = { ...r.reads(), resent: again.version, makes: applied(theirs, pushed(again, theirs)), parts: keptPartLines(theirs, pushed(again, theirs)) };
    // The server takes it, and what is typed next is carried as any edit is.
    r.sock.frame({ type: "updates", version: 1, updates: again.updates });
    r.sock.frame({ type: "push-ok", version: 1 + again.updates.length });
    await micro();
    const settled = r.reads();
    r.end();

    expect({ theirs, reading, settled }).toEqual({
      theirs: `${base}!`,
      reading: { shown: `${mine}!`, asks: false, reason: null, pushes: 2, saved: `${base}!`, version: 1, resent: 1, makes: `${mine}!`, parts: [] },
      settled: { shown: `${mine}!`, asks: false, reason: null, pushes: 2, saved: `${mine}!`, version: 2 },
    });
  });

  // A control: the same line typed after the attach is an edit collab carries.
  test("the same line typed after the attach is carried over the peer's edit, with nothing asked", async () => {
    const r = await builtAtAttach(base, `${base}\n`);
    r.sock.frame({ type: "updates", version: 0, updates: r.push.updates });
    r.sock.frame({ type: "push-ok", version: r.push.updates.length });
    await micro();
    const attached = `${base}\n`;
    r.view.dispatch({ changes: { from: 0, insert: "typed\n" } });
    await micro();
    const version = r.push.updates.length;
    r.sock.frame({ type: "updates", version, updates: [{ clientID: "peer",
      changes: ChangeSet.of({ from: base.length, insert: "!" }, attached.length).toJSON() }] });
    r.sock.frame({ type: "push-stale", version: version + 1 });
    await micro();
    const reading = { shown: r.view.state.doc.toString(), asks: r.session.firstAttachChoicePending() };
    r.end();

    expect(reading).toEqual({ shown: `typed\n${base}!\n`, asks: false });
  });

  test("several edits of other writers in one frame, none touching the edit's lines, are all kept", async () => {
    const r = await builtAtAttach(base, mine);
    // "!" at the end, then "two" made "TWO", then a line put before the last.
    const theirs = await r.taken({ from: base.length, insert: "!" }, { from: 4, to: 7, insert: "TWO" }, { from: 19, insert: "more\n" });
    const again = (r.sock.pushes() as unknown as Push[]).at(-1)!;
    const reading = { ...r.reads(), resent: again.version, makes: applied(theirs, pushed(again, theirs)) };
    r.end();

    expect({ theirs, reading }).toEqual({
      theirs: "one\nTWO\nthree\nfour\nmore\nfive!",
      reading: { shown: `typed\n${"one\nTWO\nthree\nfour\nmore\nfive!"}`, asks: false, reason: null, pushes: 2,
        saved: "one\nTWO\nthree\nfour\nmore\nfive!", version: 3, resent: 3, makes: `typed\n${"one\nTWO\nthree\nfour\nmore\nfive!"}` },
    });
  });

  test("several edits of other writers in one frame, the last of them at the edit's lines, are taken by the editor in no part: the session asks", async () => {
    const r = await builtAtAttach(base, mine);
    // "!" at the end, then a line put first, where the tab's line was typed.
    await r.taken({ from: base.length, insert: "!" }, { from: 0, insert: "theirs\n" });
    const reading = r.reads();
    r.end();

    expect(reading).toEqual({ shown: mine, asks: true, reason: "combine", pushes: 1, saved: base, version: 0 });
  });

  test("a second update that touches the edit's lines, after one that did not, holds the text the first left in the editor", async () => {
    const r = await builtAtAttach(base, mine);
    r.sock.frame({ type: "updates", version: 0, updates: [{ clientID: "peer",
      changes: ChangeSet.of({ from: base.length, insert: "!" }, base.length).toJSON() }] });
    await micro();
    const first = r.reads();
    // A line put first in the server's text, where the tab's line was typed.
    r.sock.frame({ type: "updates", version: 1, updates: [{ clientID: "peer",
      changes: ChangeSet.of({ from: 0, insert: "theirs\n" }, base.length + 1).toJSON() }] });
    r.sock.frame({ type: "push-stale", version: 2 });
    await micro();
    const second = r.reads();
    r.end();

    expect({ first, second }).toEqual({
      first: { shown: `${mine}!`, asks: false, reason: null, pushes: 1, saved: `${base}!`, version: 1 },
      second: { shown: `${mine}!`, asks: true, reason: "combine", pushes: 1, saved: `${base}!`, version: 1 },
    });
  });

  test.each([
    ["puts a line where the tab's line was typed", { from: 0, insert: "theirs\n" }],
    ["changes the line the tab's line was typed above, at its start", { from: 0, to: 1, insert: "O" }],
  ])("another writer who %s touches the edit: the tab keeps its text and the session asks, and what is typed while it asks is in the Overwrite", async (_what, edit) => {
    const r = await builtAtAttach(base, mine);
    const theirs = await r.taken(edit);
    const asked = r.reads();
    r.view.dispatch({ changes: { from: r.view.state.doc.length, insert: "\nlater" } });
    await micro();
    expect(r.session.chooseFirstAttach("overwrite")).toBe(true);
    await micro();
    const again = (r.sock.pushes() as unknown as Push[]).at(-1)!;
    const chosen = { version: again.version, makes: applied(theirs, pushed(again, theirs)), asks: r.session.firstAttachChoicePending() };
    r.end();

    expect({ asked, chosen }).toEqual({
      asked: { shown: mine, asks: true, reason: "combine", pushes: 1, saved: base, version: 0 },
      chosen: { version: 1, makes: `${mine}\nlater`, asks: false },
    });
  });

  // The tab's own write of the same text over the files route, sent before
  // the session's first snapshot and taken by the server after it: the server
  // logs it as its own update of whole lines, which the page hears before the
  // answer to its edit.
  test.each([
    ["a changed line", "hello", "helloY", { from: 0, to: 5, insert: "helloY" }],
    ["a line added at the end", "hello", "hello\nY", { from: 5, insert: "\nY" }],
    ["a line added first", "hello\n", "Y\nhello\n", { from: 0, insert: "Y\n" }],
  ])("an update that makes the server's text the tab's (%s) asks nothing and leaves nothing to send", async (_what, was, now, theirs) => {
    const r = await builtAtAttach(was, now);
    r.sock.frame({ type: "updates", version: 0, updates: [{ clientID: "$http", changes: ChangeSet.of(theirs, was.length).toJSON() }] });
    await micro();
    const atUpdate = r.reads();
    r.sock.frame({ type: "push-stale", version: 1 });
    r.sock.frame({ type: "flush", dirty: false, mtime_ns: "2000000000", size: now.length });
    await micro();
    const atAnswer = r.reads();
    // What is typed next is an edit of the tab's, sent on that text.
    r.view.dispatch({ changes: { from: r.view.state.doc.length, insert: "!" } });
    await micro();
    const next = (r.sock.pushes() as unknown as Push[]).at(-1)!;
    const typed = { pushes: r.sock.pushes().length, version: next.version, makes: applied(now, pushed(next, now)) };
    r.end();

    const settled = { shown: now, asks: false, reason: null, pushes: 1, saved: now, version: 1 };
    expect({ atUpdate, atAnswer, typed }).toEqual({ atUpdate: settled, atAnswer: settled, typed: { pushes: 2, version: 1, makes: `${now}!` } });
  });
});

describe("an editor's own unconfirmed edits, attached again over a snapshot of the same text", () => {
  // The edits are the change sets the person made, not a difference of two
  // texts, so they are carried over another writer's update as any edit is.
  test("are carried over another writer's update, with nothing asked", async () => {
    tabs += 1;
    const tab = fileTab({ id: `line-hunks-${tabs}`, content: "hello", saved: "hello", savedMtimeNs: "1000000000", mode: "source" });
    const session = acquireDocSession(tab)!;
    const sock = sockets[sockets.length - 1]!;
    const parent = document.createElement("div");
    document.body.append(parent);
    const view = new EditorView({ parent, state: EditorState.create({ doc: "hello", extensions: [session.extension(),
      EditorView.updateListener.of((u) => { if (u.docChanged) tab.content = u.state.doc.toString(); })] }) });
    await micro();
    sock.open();
    sock.frame({ type: "snapshot", path: tab.path, version: 0, doc: "hello", dirty: false, mtime_ns: "1000000000", cursors: [] });
    await micro();
    view.dispatch({ changes: { from: 5, insert: "A" } });
    await micro();
    expect(sock.pushes(), "fixture: the edit is pushed").toHaveLength(1);
    // The server's object counts the same text at another version, and says
    // so on the push's own socket, then answers the push stale.
    sock.frame({ type: "snapshot", path: tab.path, version: 3, doc: "hello", dirty: false, mtime_ns: "1000000000", cursors: [] });
    sock.frame({ type: "push-stale", version: 3 });
    await micro();
    const again = (sock.pushes() as unknown as Push[]).at(-1)!;
    expect({ pushes: sock.pushes().length, version: again.version, makes: applied("hello", pushed(again, "hello")) },
      "fixture: the edit is attached again and sent on the snapshot").toEqual({ pushes: 2, version: 3, makes: "helloA" });
    sock.frame({ type: "updates", version: 3, updates: [{ clientID: "peer", changes: ChangeSet.of({ from: 0, insert: "P" }, 5).toJSON() }] });
    sock.frame({ type: "push-stale", version: 4 });
    await micro();
    const reading = { shown: view.state.doc.toString(), asks: session.firstAttachChoicePending(),
      resent: (sock.pushes() as unknown as Push[]).at(-1)?.version };
    view.destroy();
    parent.remove();
    resetDocSyncForTests();

    expect(reading).toEqual({ shown: "PhelloA", asks: false, resent: 4 });
  });
});
