// @vitest-environment jsdom
//
// A load reads the file into a buffer of its own and installs the text, the
// saved text and the file's tokens in one step, only once the read is whole.
// A read that fails, ends early, brings fewer bytes than its meta announced
// or is cut off below the page installs nothing: the tab keeps the text it
// showed, its saved text, its unsaved mark and its tokens, and the status
// line says the reload failed. One that brings more (a file appended to while
// it was read, a pseudo-file whose size reads 0) installs what arrived under
// the time its meta named. A first open, which has no text to keep, shows its
// progress and then the error, never a part of the file.
//
// The fetch below answers as the files route does, over the real stream
// reader: a read streams its meta, its chunks and `done` as NDJSON, and a
// write is judged by the time it names. The page has no WebCrypto here, so a
// write names no base hash, unless a test gives WebCrypto back: the fetch
// then judges the hash the write names. A read a test holds is answered line
// by line by the test.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import {
  attemptInPlaceReopen,
  beginMissingFileReopen,
  cancelPaneMode,
  clearRecentlyClosedTabsForTest,
  closeFileTabAfterMove,
  closeTab,
  commitPaneMode,
  conflictDialog,
  dismissConflict,
  draftCloseState,
  enterPaneMode,
  followPromotedDraft,
  forceReloadFromDisk,
  layout,
  openInPane,
  liveFileTabById,
  overwriteConflictedTab,
  paneMode,
  registerLiveSessionKind,
  registerPaneModeCarry,
  rekeyTabsForRename,
  reloadTabFromDisk,
  resolveDraftClose,
  saveTab,
  UNRESOLVED_LIVE_PUSH_REASON,
  withholdUnresolvedLiveSave,
  type FileTab,
  type LeafNode,
} from "./tabs.svelte";
import { setNotifyHandler } from "./notify.svelte";
import { confirmState, resolveConfirm } from "./confirm.svelte";
import { fileTab, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { draftClientPath } from "../api/fileIdentity";

// Node's WebCrypto and hash, typed here: the package declares no types for
// Node's modules.
const { createHash, webcrypto } = await vi.importActual<{
  createHash(algorithm: string): { update(text: string, encoding: string): { digest(encoding: string): string } };
  webcrypto: Crypto;
}>("node:crypto");

/// The hash a write names as its base, as the server hashes the file.
function sha256(text: string): string {
  return createHash("sha256").update(text.replaceAll("\r\n", "\n").replaceAll("\r", "\n"), "utf8").digest("hex");
}

const TAB = "staged-tab";
const PATH = "notes/a.md";
const LINE = "Not saved: the server has not confirmed writing the document";

type ServedFile = { text: string; token: string };

/// The file the server holds, or null where it has none.
let file: ServedFile | null = null;
let notes: string[] = [];
let writes: { token: string | null; body: string }[] = [];
/// The path of every write, in order.
let puts: string[] = [];
/// The path of every read, in order.
let reads: string[] = [];
/// The base hash every write names, in order (null where it names none).
let bases: (string | null)[] = [];
/// The path of every delete, in order.
let deletes: string[] = [];
/// What the resolve route answers, where a test gives it an answer.
let resolveAnswer: object | null = null;
/// The read a test holds open, line by line.
let held: HeldRead | null = null;
/// How the next read is answered when no test holds it. `silent` is a
/// server that never answers the request at all.
let nextRead: "serve" | "hold" | "silent" | { status: number; error: string } = "serve";
/// What a document session's release leaves on the tab the layout holds,
/// where a test gives the tab a session; otherwise a release does nothing. A
/// session writes its marks through the layout's tab, which during Hybrid Nav
/// is the live tree's and not the shown copy.
let onRelease: ((tabId: string) => void) | null = null;
registerLiveSessionKind({
  save: async () => "classic",
  release: (tabId) => onRelease?.(tabId),
  savePaused: () => false,
  unflushed: () => false,
  fallbackSaved: () => {},
  tookDisk: () => {},
  tookResolution: () => false,
});

function json(status: number, body: unknown): Response {
  return new Response(JSON.stringify(body), { status, headers: { "content-type": "application/json" } });
}

/// A streamed read the test answers one line at a time.
class HeldRead {
  private controller!: ReadableStreamDefaultController<Uint8Array>;
  private ended = false;
  readonly response: Response;
  constructor() {
    const stream = new ReadableStream<Uint8Array>({ start: (c) => { this.controller = c; } });
    this.response = new Response(stream, { status: 200 });
  }
  send(frame: object): void {
    this.controller.enqueue(new TextEncoder().encode(JSON.stringify(frame) + "\n"));
  }
  meta(f: ServedFile): void {
    this.send({ type: "meta", path: PATH, size: f.text.length, mtime: 1, mtime_ns: f.token, writable: true });
  }
  chunk(text: string, loaded: number): void {
    this.send({ type: "chunk", content: text, bytes: loaded });
  }
  /// The rest of `f`'s text after `sent` characters, and the end.
  finish(f: ServedFile, sent: number): void {
    this.chunk(f.text.slice(sent), f.text.length - sent);
    this.send({ type: "done" });
    this.close();
  }
  close(): void {
    if (this.ended) return;
    this.ended = true;
    this.controller.close();
  }
  drop(): void {
    if (this.ended) return;
    this.ended = true;
    this.controller.error(new TypeError("network error"));
  }
}

function serve(): void {
  vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
    const url = new URL(String(input), window.location.origin);
    if (url.pathname === "/api/session-conflicts/resolve" && resolveAnswer !== null) return json(200, resolveAnswer);
    if (!url.pathname.startsWith("/api/fs/")) return json(200, {});
    // A delete that asks for an empty file keeps one that holds text.
    if (init?.method === "DELETE") {
      deletes.push(url.pathname);
      if (file === null) return json(404, { error: `not found: ${PATH}` });
      if (url.searchParams.get("if_empty") !== null && file.text !== "") {
        return json(409, { error: "the file is not empty", code: "file_not_empty" });
      }
      file = null;
      return json(200, {});
    }
    if ((init?.method ?? "GET") === "GET") {
      reads.push(url.pathname);
      const how = nextRead;
      nextRead = "serve";
      if (how === "hold") {
        held = new HeldRead();
        return held.response;
      }
      if (how === "silent") return new Promise<Response>(() => {});
      if (how !== "serve") return json(how.status, { error: how.error });
      if (file === null) return json(404, { error: `not found: ${PATH}` });
      const frames = [
        { type: "meta", path: PATH, size: file.text.length, mtime: 1, mtime_ns: file.token, writable: true },
        { type: "chunk", content: file.text, bytes: file.text.length },
        { type: "done" },
      ];
      return new Response(frames.map((f) => JSON.stringify(f) + "\n").join(""), { status: 200 });
    }
    const token = url.searchParams.get("expected_mtime_ns");
    const base = url.searchParams.get("base_sha256");
    const body = String(init?.body ?? "");
    writes.push({ token, body });
    puts.push(url.pathname);
    bases.push(base);
    const refused = base !== null
      ? file === null || sha256(file.text) !== base
      : token !== null && token !== (file?.token ?? null);
    if (refused) {
      return json(409, {
        error: "file changed on disk since it was read",
        code: "write_conflict",
        current_mtime: file === null ? null : 1,
        current_mtime_ns: file?.token ?? null,
        disk_conflicted: false,
      });
    }
    file = { text: body, token: String(Number(file?.token ?? "0") + 1) };
    return json(200, { mtime: 1, mtime_ns: file.token });
  });
}

/// Let the stream reader take what the test sent.
async function settle(): Promise<void> {
  for (let i = 0; i < 20; i++) await new Promise((r) => setTimeout(r, 0));
}

/// A tab that holds unsaved text over the text it last loaded, with the mark
/// an ended session's held save left and the banner of an outside change.
function heldTab(over: Partial<FileTab> = {}): FileTab {
  return fileTab({
    id: TAB,
    path: PATH,
    mode: "source",
    content: "important",
    saved: "old",
    savedMtime: 1,
    savedMtimeNs: "100",
    unresolvedLiveSave: true,
    saveError: LINE,
    externalChange: true,
    ...over,
  });
}

function what(t: FileTab) {
  return {
    content: t.content,
    saved: t.saved,
    token: t.savedMtimeNs ?? null,
    mark: t.unresolvedLiveSave === true,
    line: t.saveError ?? null,
    loading: t.loading,
    error: t.error,
    missing: t.fileMissing?.path ?? null,
  };
}

/// What the tab held before the read, as it reads after a read that failed.
const KEPT = {
  content: "important",
  saved: "old",
  token: "100",
  mark: true,
  line: LINE,
  loading: false,
  error: null,
  missing: null,
};

beforeEach(() => {
  file = { text: "theirs to", token: "150" };
  notes = [];
  writes = [];
  puts = [];
  reads = [];
  bases = [];
  deletes = [];
  resolveAnswer = null;
  held = null;
  nextRead = "serve";
  onRelease = null;
  // No WebCrypto: a write names no base hash and is judged by its time. Ids
  // still draw on the page's random values.
  vi.stubGlobal("crypto", { getRandomValues: webcrypto.getRandomValues.bind(webcrypto) });
  window.history.replaceState(null, "", "/?t=token&w=w-ws");
  setNotifyHandler((msg) => notes.push(msg));
  serve();
});

afterEach(() => {
  held?.close();
  if (confirmState.open) resolveConfirm(false);
  vi.useRealTimers();
  cancelPaneMode();
  dismissConflict();
  clearRecentlyClosedTabsForTest();
  setNotifyHandler(() => {});
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
  window.history.replaceState(null, "", "/");
});

describe("a Reload whose read does not complete leaves the tab as it was", () => {
  /// How a held read ends after its meta and one chunk.
  const ENDS = [
    ["the server reports an error in the stream", (r: HeldRead) => r.send({ type: "error", error: "read failed" })],
    ["the stream ends with no done", (r: HeldRead) => r.close()],
    ["the connection drops", (r: HeldRead) => r.drop()],
    // The file shrank under the server's read after it said its size: a
    // `done` after fewer bytes is not a whole read.
    ["the stream says done short of the size its meta announced", (r: HeldRead) => r.send({ type: "done" })],
  ] as const;

  test.each(ENDS)("after a chunk, %s: the text, saved text, mark and tokens are kept, and the status says so", async (_why, end) => {
    resetLayout([heldTab()]);
    nextRead = "hold";
    const reloading = reloadTabFromDisk(TAB);
    await settle();
    held!.meta(file!);
    held!.chunk("par", 3);
    await settle();
    const during = { ...what(readTab(TAB)!), progress: readTab(TAB)!.loadProgress };
    end(held!);
    held!.close();
    await reloading;

    expect(during).toEqual({ ...KEPT, loading: true, progress: { loadedBytes: 3, totalBytes: 9 } });
    expect({ ...what(readTab(TAB)!), banner: readTab(TAB)!.externalChange }).toEqual({ ...KEPT, banner: true });
    expect(notes).toHaveLength(1);
    expect(notes[0]).toMatch(/^Reload of notes\/a\.md failed: .+\. The tab keeps the text it had\.$/);
  });

  test.each([
    ["the server answers 500", { status: 500, error: "read failed" }],
    ["a gateway times the request out", { status: 504, error: "the gateway timed out" }],
  ] as const)("before any byte, %s: the tab is kept, and the status says so", async (_why, answer) => {
    resetLayout([heldTab()]);
    nextRead = answer;
    await reloadTabFromDisk(TAB);

    expect(what(readTab(TAB)!)).toEqual(KEPT);
    expect(notes).toEqual([`Reload of notes/a.md failed: ${answer.error}. The tab keeps the text it had.`]);
  });

  test("a save after it sends the tab's text under the token it had, never the part that arrived", async () => {
    resetLayout([heldTab()]);
    nextRead = "hold";
    const reloading = reloadTabFromDisk(TAB);
    await settle();
    held!.meta(file!);
    held!.chunk("par", 3);
    await settle();
    held!.drop();
    await reloading;

    const t = readTab(TAB)!;
    t.content += "!";
    await saveTab(t);

    // The file moved on since the tab loaded it, so the tab's write is
    // refused and the person is asked; the file keeps its text.
    expect({ writes, file: file!.text, prompt: conflictDialog.open, content: readTab(TAB)!.content }).toEqual({
      writes: [{ token: "100", body: "important!" }],
      file: "theirs to",
      prompt: true,
      content: "important!",
    });
  });

  test("a read that finds the file gone keeps the text and shows the missing state", async () => {
    resetLayout([heldTab()]);
    file = null;
    await reloadTabFromDisk(TAB);

    const t = readTab(TAB)!;
    expect({ ...what(t), fragment: t.fileMissing?.fragment ?? null }).toEqual({
      ...KEPT,
      missing: PATH,
      fragment: "important",
    });
    expect(notes).toEqual([]);
  });

  test("a read that completes holds nothing of the file until its end, then installs the text, saved text and tokens", async () => {
    resetLayout([heldTab()]);
    nextRead = "hold";
    const reloading = reloadTabFromDisk(TAB);
    await settle();
    held!.meta(file!);
    held!.chunk("the", 3);
    await settle();
    const during = what(readTab(TAB)!);
    held!.finish(file!, 3);
    await reloading;

    expect(during).toEqual({ ...KEPT, loading: true });
    expect({ ...what(readTab(TAB)!), banner: readTab(TAB)!.externalChange }).toEqual({
      content: "theirs to",
      saved: "theirs to",
      token: "150",
      mark: false,
      line: null,
      loading: false,
      error: null,
      missing: null,
      banner: false,
    });
    expect(notes).toEqual([]);
  });
});

describe("a Reload whose read brings more bytes than its meta announced", () => {
  // The server opened the file at one size and read on to its end: what
  // arrived is text the file held, under the time the meta named.
  test.each([
    ["a file appended to while it was read", 3],
    ["a pseudo-file whose size reads 0", 0],
  ] as const)("%s: the install takes the text that arrived, and a save from it meets the file that moved on since as the write conflict", async (_what, size) => {
    resetLayout([heldTab()]);
    nextRead = "hold";
    const reloading = reloadTabFromDisk(TAB);
    await settle();
    held!.send({ type: "meta", path: PATH, size, mtime: 1, mtime_ns: file!.token, writable: true });
    held!.finish(file!, 0);
    await reloading;
    const t = readTab(TAB)!;
    const installed = what(t);
    file = { text: "theirs to, and more", token: "151" };
    t.content += "!";
    await saveTab(t);

    expect({ installed, notes, writes, file: file!.text, prompt: conflictDialog.open }).toEqual({
      installed: { content: "theirs to", saved: "theirs to", token: "150", mark: false, line: null, loading: false, error: null,
        missing: null },
      notes: [],
      writes: [{ token: "150", body: "theirs to!" }],
      file: "theirs to, and more",
      prompt: true,
    });
  });
});

describe("a first open whose read does not complete", () => {
  test("shows its progress with no part of the file in the tab", async () => {
    resetLayout([]);
    nextRead = "hold";
    const opening = openInPane(layout.activePaneId, PATH);
    await settle();
    held!.meta(file!);
    held!.chunk("the", 3);
    await settle();
    const t = (layout.nodes[layout.activePaneId] as LeafNode).tabs[0] as FileTab;
    const during = { content: t.content, saved: t.saved, loading: t.loading, progress: t.loadProgress };
    held!.finish(file!, 3);
    await opening;

    expect(during).toEqual({ content: "", saved: "", loading: true, progress: { loadedBytes: 3, totalBytes: 9 } });
    expect({ content: t.content, saved: t.saved, loading: t.loading }).toEqual({
      content: "theirs to",
      saved: "theirs to",
      loading: false,
    });
  });

  test("shows the error in place of the editor and holds nothing a save could send", async () => {
    resetLayout([]);
    nextRead = "hold";
    const opening = openInPane(layout.activePaneId, PATH);
    await settle();
    held!.meta(file!);
    held!.chunk("par", 3);
    await settle();
    held!.send({ type: "error", error: "read failed" });
    held!.close();
    await opening;

    const t = (layout.nodes[layout.activePaneId] as LeafNode).tabs[0] as FileTab;
    expect({
      content: t.content,
      saved: t.saved,
      token: t.savedMtimeNs ?? null,
      loading: t.loading,
      error: t.error,
    }).toEqual({ content: "", saved: "", token: null, loading: false, error: "read failed" });
    expect(notes).toEqual([]);
  });
});

describe("a missing file's re-open in place", () => {
  test("whose read fails for another reason keeps the missing state and the text, and says so", async () => {
    resetLayout([
      heldTab({
        content: "important",
        saved: "important",
        savedMtime: null,
        savedMtimeNs: null,
        unresolvedLiveSave: false,
        saveError: null,
        externalChange: false,
        fileMissing: { path: PATH, fragment: "important" },
      }),
    ]);
    nextRead = { status: 500, error: "read failed" };
    const stays = await attemptInPlaceReopen(TAB);

    const t = readTab(TAB)!;
    expect({ stays, content: t.content, saved: t.saved, missing: t.fileMissing?.path ?? null, error: t.error }).toEqual({
      stays: true,
      content: "important",
      saved: "important",
      missing: PATH,
      error: null,
    });
    expect(notes).toEqual(["Reload of notes/a.md failed: read failed. The tab keeps the text it had."]);
  });
});

describe("a Reload during Hybrid Nav", () => {
  function draftCopy(): FileTab {
    const node = paneMode.draft!.nodes["pane-test"] as LeafNode;
    return node.tabs.find((t) => t.id === TAB) as FileTab;
  }

  test.each([
    ["Enter", commitPaneMode],
    ["Esc", cancelPaneMode],
  ] as const)("whose read fails keeps the text on both copies, and %s keeps it", async (_key, settleMode) => {
    resetLayout([heldTab()]);
    enterPaneMode();
    nextRead = "hold";
    const reloading = reloadTabFromDisk(TAB);
    await settle();
    held!.meta(file!);
    held!.chunk("par", 3);
    await settle();
    held!.drop();
    await reloading;
    const copies = { live: readTab(TAB)!.content, shown: draftCopy().content };
    settleMode();

    expect(copies).toEqual({ live: "important", shown: "important" });
    expect(what(readTab(TAB)!)).toEqual(KEPT);
  });

  // A guard: the load writes `loading` alone on the live copy while it
  // reads, so the commit must take it from there whatever the buffer did.
  test("that started before the mode and ends during it over the same text leaves the committed tab out of loading", async () => {
    file = { text: "old", token: "100" };
    resetLayout([heldTab({ content: "old", unresolvedLiveSave: false, saveError: null, externalChange: false })]);
    nextRead = "hold";
    const reloading = reloadTabFromDisk(TAB);
    await settle();
    enterPaneMode();
    expect(draftCopy().loading).toBe(true);
    held!.meta(file);
    held!.finish(file, 0);
    await reloading;
    commitPaneMode();

    const t = readTab(TAB)!;
    expect({ loading: t.loading, progress: t.loadProgress, content: t.content, saved: t.saved }).toEqual({
      loading: false,
      progress: undefined,
      content: "old",
      saved: "old",
    });
  });

  // A guard: with nothing typed into the shown copy, the commit takes the
  // live buffer whole, and the marks the install ended with the buffer they
  // were about.
  test("over the marks of an unanswered push, with nothing typed into the shown copy: the commit takes the file's text without those marks, so its save goes out", async () => {
    resetLayout([heldTab({ unresolvedLivePush: true, lastLivePushText: "importantY" })]);
    enterPaneMode();
    await reloadTabFromDisk(TAB);
    commitPaneMode();
    const t = readTab(TAB)!;
    const committed = { content: t.content, saved: t.saved, token: t.savedMtimeNs ?? null, mark: t.unresolvedLiveSave === true,
      push: t.unresolvedLivePush === true, sent: t.lastLivePushText ?? null, line: t.saveError ?? null };
    t.content = "theirs to!";
    await saveTab(t);

    expect({ committed, writes }).toEqual({
      committed: { content: "theirs to", saved: "theirs to", token: "150", mark: false, push: false, sent: null, line: null },
      writes: [{ token: "150", body: "theirs to!" }],
    });
  });
});

describe("a read that stalls", () => {
  // The page's bound on a read that receives nothing.
  const STALL_MS = 30_000;

  test("after its meta and a chunk, nothing more for the bound: the read fails as a failed read, the tab keeps its text, and the status says why", async () => {
    vi.useFakeTimers();
    resetLayout([heldTab()]);
    nextRead = "hold";
    const reloading = reloadTabFromDisk(TAB);
    await vi.advanceTimersByTimeAsync(0);
    held!.meta(file!);
    held!.chunk("par", 3);
    await vi.advanceTimersByTimeAsync(0);
    await vi.advanceTimersByTimeAsync(STALL_MS - 1);
    const before = readTab(TAB)!.loading;
    await vi.advanceTimersByTimeAsync(1);
    const after = what(readTab(TAB)!);
    held!.close();
    await reloading;

    expect({ before, after, notes }).toEqual({
      before: true,
      after: KEPT,
      notes: ["Reload of notes/a.md failed: the server sent nothing for 30 s. The tab keeps the text it had."],
    });
  });

  test("from a server that never answers the request: the read fails at the bound and the tab keeps its text", async () => {
    vi.useFakeTimers();
    resetLayout([heldTab()]);
    nextRead = "silent";
    const reloading = reloadTabFromDisk(TAB);
    await vi.advanceTimersByTimeAsync(STALL_MS - 1);
    const before = readTab(TAB)!.loading;
    await vi.advanceTimersByTimeAsync(1);
    await reloading;

    expect({ before, after: what(readTab(TAB)!), notes }).toEqual({
      before: true,
      after: KEPT,
      notes: ["Reload of notes/a.md failed: the server sent nothing for 30 s. The tab keeps the text it had."],
    });
  });

  // A guard: each line that arrives starts the bound again, so a read that
  // takes longer than the bound in all is not cut off while it arrives.
  test("whose chunks arrive 20 s apart, past the bound in all: the read completes and installs", async () => {
    vi.useFakeTimers();
    resetLayout([heldTab()]);
    nextRead = "hold";
    const reloading = reloadTabFromDisk(TAB);
    await vi.advanceTimersByTimeAsync(0);
    held!.meta(file!);
    await vi.advanceTimersByTimeAsync(20_000);
    held!.chunk("the", 3);
    await vi.advanceTimersByTimeAsync(20_000);
    held!.chunk("irs", 3);
    await vi.advanceTimersByTimeAsync(20_000);
    held!.finish(file!, 6);
    await vi.advanceTimersByTimeAsync(0);
    await reloading;

    const t = readTab(TAB)!;
    expect({ content: t.content, token: t.savedMtimeNs, loading: t.loading, notes }).toEqual({
      content: "theirs to", token: "150", loading: false, notes: [],
    });
  });

  test("and then sends a line once it has failed: the tab's progress is not touched and no bound is started again", async () => {
    vi.useFakeTimers();
    resetLayout([heldTab()]);
    nextRead = "hold";
    const reloading = reloadTabFromDisk(TAB);
    await vi.advanceTimersByTimeAsync(0);
    held!.meta(file!);
    await vi.advanceTimersByTimeAsync(0);
    await vi.advanceTimersByTimeAsync(STALL_MS);
    await reloading;
    const timers = vi.getTimerCount();
    held!.meta(file!);
    held!.chunk("par", 3);
    await vi.advanceTimersByTimeAsync(0);

    const t = readTab(TAB)!;
    expect({ progress: t.loadProgress, loading: t.loading, started: vi.getTimerCount() - timers, kept: what(t) }).toEqual({
      progress: undefined, loading: false, started: 0, kept: KEPT,
    });
  });

  // A guard: a read a newer load superseded writes nothing on the tab.
  test("superseded by a newer Reload, whose lines then arrive: the newer load's progress is its own", async () => {
    vi.useFakeTimers();
    resetLayout([heldTab()]);
    nextRead = "hold";
    const first = reloadTabFromDisk(TAB);
    await vi.advanceTimersByTimeAsync(0);
    const older = held!;
    nextRead = "hold";
    const second = reloadTabFromDisk(TAB);
    await vi.advanceTimersByTimeAsync(0);
    held!.meta(file!);
    await vi.advanceTimersByTimeAsync(0);
    older.meta({ text: "older text", token: "120" });
    older.chunk("older", 5);
    await vi.advanceTimersByTimeAsync(0);
    const progress = readTab(TAB)!.loadProgress;
    older.close();
    held!.finish(file!, 0);
    await vi.advanceTimersByTimeAsync(0);
    await first;
    await second;

    expect({ progress, content: readTab(TAB)!.content }).toEqual({
      progress: { loadedBytes: 0, totalBytes: 9 }, content: "theirs to",
    });
  });
});

describe("a close while a load reads", () => {
  test("over a tab that holds unsaved text asks as it does for a dirty tab, and keeping the tab keeps its text", async () => {
    resetLayout([heldTab()]);
    nextRead = "hold";
    const reloading = reloadTabFromDisk(TAB);
    await settle();
    held!.meta(file!);
    await settle();
    const closing = closeTab("pane-test", TAB);
    await settle();
    const asked = { open: confirmState.open, title: confirmState.title, message: confirmState.message };
    if (confirmState.open) resolveConfirm(false);
    await closing;
    const stays = readTab(TAB) !== undefined;
    held!.drop();
    await reloading;

    expect({ asked, stays, content: readTab(TAB)?.content ?? null }).toEqual({
      asked: {
        open: true,
        title: "Close without saving?",
        message: "a.md was not saved because it is still loading from disk. Its changes will be lost.",
      },
      stays: true,
      content: "important",
    });
  });

  test.each([
    ["text past its base and no mark", { unresolvedLiveSave: false, saveError: null }],
    ["the unsaved mark over text equal to its base", { content: "old" }],
  ] as const)("over a tab that holds only %s asks too", async (_what, over) => {
    resetLayout([heldTab(over)]);
    nextRead = "hold";
    const reloading = reloadTabFromDisk(TAB);
    await settle();
    const closing = closeTab("pane-test", TAB);
    await settle();
    const asked = confirmState.open ? confirmState.title : null;
    if (confirmState.open) resolveConfirm(false);
    await closing;
    const stays = readTab(TAB) !== undefined;
    held!.close();
    await reloading;

    expect({ asked, stays }).toEqual({ asked: "Close without saving?", stays: true });
  });

  // A guard: a tab that holds nothing unsaved loses nothing at its close.
  test.each([
    ["a first open", { content: "", saved: "", savedMtime: null, savedMtimeNs: null, unresolvedLiveSave: false, saveError: null }],
    ["a clean tab", { content: "old", saved: "old", unresolvedLiveSave: false, saveError: null }],
  ] as const)("over %s closes with nothing asked", async (_what, over) => {
    resetLayout([heldTab(over)]);
    nextRead = "hold";
    const reloading = reloadTabFromDisk(TAB);
    await settle();
    await closeTab("pane-test", TAB);
    const asked = confirmState.open;
    held!.close();
    await reloading;

    expect({ asked, open: readTab(TAB) !== undefined }).toEqual({ asked: false, open: false });
  });
});

describe("a move to another window while a load reads", () => {
  test("over a tab that holds unsaved text keeps the tab in this window, says so, and the read that fails leaves the text", async () => {
    resetLayout([heldTab()]);
    nextRead = "hold";
    const reloading = reloadTabFromDisk(TAB);
    await settle();
    held!.meta(file!);
    await settle();
    await closeFileTabAfterMove("pane-test", TAB);
    const stays = readTab(TAB) !== undefined;
    held!.drop();
    await reloading;

    expect({ stays, kept: readTab(TAB) ? what(readTab(TAB)!) : null, said: notes[0] ?? null }).toEqual({
      stays: true,
      kept: KEPT,
      said: "a.md was not saved because it is still loading from disk. It stays in this window.",
    });
  });

  // A guard: a tab that holds nothing unsaved leaves this window.
  test("over a clean tab closes the tab here", async () => {
    resetLayout([heldTab({ content: "old", unresolvedLiveSave: false, saveError: null })]);
    nextRead = "hold";
    const reloading = reloadTabFromDisk(TAB);
    await settle();
    await closeFileTabAfterMove("pane-test", TAB);
    const stays = readTab(TAB) !== undefined;
    held!.close();
    await reloading;

    expect({ stays, notes }).toEqual({ stays: false, notes: [] });
  });
});

describe("a rename while a load reads", () => {
  test("over a tab that holds unsaved text ends the read: its answer installs nothing, and the tab keeps its text and base on the new path and says so", async () => {
    resetLayout([heldTab()]);
    nextRead = "hold";
    const reloading = reloadTabFromDisk(TAB);
    await settle();
    held!.meta(file!);
    held!.chunk("the", 3);
    await settle();
    rekeyTabsForRename(PATH, "notes/b.md");
    held!.finish(file!, 3);
    await reloading;
    await settle();

    const t = readTab(TAB)!;
    expect({ path: t.path, ...what(t), reads, notes }).toEqual({
      path: "notes/b.md",
      ...KEPT,
      reads: ["/api/fs/notes/a.md"],
      notes: ["Reload of notes/a.md ended: the file was renamed to notes/b.md. The tab keeps its text."],
    });
  });

  test("with a save asked for during the read: the save writes nothing, and its word that the file is still loading ends with the read", async () => {
    resetLayout([heldTab()]);
    nextRead = "hold";
    const reloading = reloadTabFromDisk(TAB);
    await settle();
    held!.meta(file!);
    await settle();
    await saveTab(readTab(TAB)!);
    const during = readTab(TAB)!.error;
    rekeyTabsForRename(PATH, "notes/b.md");
    held!.finish(file!, 0);
    await reloading;
    await settle();

    const t = readTab(TAB)!;
    expect({ during, path: t.path, ...what(t), writes }).toEqual({
      during: "file is still loading",
      path: "notes/b.md",
      ...KEPT,
      writes: [],
    });
  });

  // Guards: a tab whose buffer the file's text may replace is read again at
  // its new path, and the old path's answer installs nothing.
  test.each([
    ["a clean tab", { content: "old", unresolvedLiveSave: false, saveError: null, externalChange: false }],
    ["a first open", { content: "", saved: "", savedMtime: null, savedMtimeNs: null, unresolvedLiveSave: false,
      saveError: null, externalChange: false }],
  ] as const)("over %s ends the read and reads the file again at its new path", async (_what, over) => {
    resetLayout([heldTab(over)]);
    nextRead = "hold";
    const reloading = reloadTabFromDisk(TAB);
    await settle();
    const old = held!;
    file = { text: "the renamed file", token: "160" };
    rekeyTabsForRename(PATH, "notes/b.md");
    await settle();
    old.meta({ text: "theirs to", token: "150" });
    old.finish({ text: "theirs to", token: "150" }, 0);
    await reloading;
    await settle();

    const t = readTab(TAB)!;
    expect({ path: t.path, content: t.content, saved: t.saved, token: t.savedMtimeNs, loading: t.loading, reads, notes })
      .toEqual({
        path: "notes/b.md",
        content: "the renamed file",
        saved: "the renamed file",
        token: "160",
        loading: false,
        reads: ["/api/fs/notes/a.md", "/api/fs/notes/b.md"],
        notes: [],
      });
  });
});

describe("text typed into Hybrid Nav's shown copy while a load reads", () => {
  function shownCopy(): FileTab {
    const node = paneMode.draft!.nodes["pane-test"] as LeafNode;
    return node.tabs.find((t) => t.id === TAB) as FileTab;
  }
  const CLEAN = { content: "important", saved: "important", unresolvedLiveSave: false, saveError: null, externalChange: false };

  test("a released session keeps text typed while a Reload reads across Escape", async () => {
    resetLayout([heldTab(CLEAN)]);
    enterPaneMode();
    let released = false;
    onRelease = () => { released = true; };
    const releaseCarry = registerPaneModeCarry(() => released ? new Map([[TAB, null]]) : new Map());
    try {
      nextRead = "hold";
      const reloading = reloadTabFromDisk(TAB);
      await settle();
      shownCopy().content = "important plus mine";
      held!.meta(file!);
      held!.finish(file!, 0);
      await reloading;
      expect(released).toBe(true);
      cancelPaneMode();
      expect(readTab(TAB)!.content).toBe("important plus mine");
    } finally {
      releaseCarry();
    }
  });

  // A guard: text typed into the shown copy before the read began is the
  // text the Reload was asked over, so the install goes through.
  test("typed into the shown copy before a Reload whose read meets nothing typed while it runs: the install takes the file's text on the layout's copy and says nothing", async () => {
    resetLayout([heldTab(CLEAN)]);
    enterPaneMode();
    shownCopy().content = "important plus mine";
    nextRead = "hold";
    const reloading = reloadTabFromDisk(TAB);
    await settle();
    held!.meta(file!);
    held!.finish(file!, 0);
    await reloading;

    const t = readTab(TAB)!;
    expect({ content: t.content, saved: t.saved, token: t.savedMtimeNs, notes })
      .toEqual({ content: "theirs to", saved: "theirs to", token: "150", notes: [] });
  });

  test("committed before the read completes: the install keeps the typed text on the base it descends from, raises the changed-on-disk banner and says so", async () => {
    resetLayout([heldTab(CLEAN)]);
    enterPaneMode();
    nextRead = "hold";
    const reloading = reloadTabFromDisk(TAB);
    await settle();
    held!.meta(file!);
    held!.chunk("the", 3);
    await settle();
    shownCopy().content = "important plus mine";
    commitPaneMode();
    held!.finish(file!, 3);
    await reloading;

    const t = readTab(TAB)!;
    expect({ ...what(t), banner: t.externalChange, notes }).toEqual({
      content: "important plus mine",
      saved: "important",
      token: "100",
      mark: false,
      line: null,
      loading: false,
      error: null,
      missing: null,
      banner: true,
      notes: ["Reload of notes/a.md was not applied: the tab was edited while it read. The tab keeps its text."],
    });
  });

  // A guard: text typed back to the base holds nothing past it, so the
  // install goes through.
  test("typed back to the tab's base and committed before the read completes: the install takes the file's text", async () => {
    resetLayout([heldTab({ unresolvedLiveSave: false, saveError: null, externalChange: false })]);
    enterPaneMode();
    nextRead = "hold";
    const reloading = reloadTabFromDisk(TAB);
    await settle();
    held!.meta(file!);
    await settle();
    shownCopy().content = "old";
    commitPaneMode();
    held!.finish(file!, 0);
    await reloading;

    const t = readTab(TAB)!;
    expect({ content: t.content, saved: t.saved, token: t.savedMtimeNs, notes }).toEqual({
      content: "theirs to", saved: "theirs to", token: "150", notes: [],
    });
  });

  // A guard: the commit after the install keeps the typing the same way.
  test("committed after the read completes: the commit keeps the typed text on the base it descends from and raises the banner", async () => {
    resetLayout([heldTab(CLEAN)]);
    enterPaneMode();
    nextRead = "hold";
    const reloading = reloadTabFromDisk(TAB);
    await settle();
    shownCopy().content = "important plus mine";
    held!.meta(file!);
    held!.finish(file!, 0);
    await reloading;
    commitPaneMode();

    const t = readTab(TAB)!;
    expect({ content: t.content, saved: t.saved, token: t.savedMtimeNs ?? null, loading: t.loading, banner: t.externalChange }).toEqual({
      content: "important plus mine",
      saved: "important",
      token: "100",
      loading: false,
      banner: true,
    });
  });

  test("with a save asked for during the read: the save's word that the file is still loading ends where the load ends, edited", async () => {
    resetLayout([heldTab(CLEAN)]);
    enterPaneMode();
    nextRead = "hold";
    const reloading = reloadTabFromDisk(TAB);
    await settle();
    held!.meta(file!);
    await settle();
    await saveTab(readTab(TAB)!);
    const during = readTab(TAB)!.error;
    shownCopy().content = "important plus mine";
    commitPaneMode();
    held!.finish(file!, 0);
    await reloading;

    const t = readTab(TAB)!;
    expect({ during, error: t.error, loading: t.loading, content: t.content }).toEqual({
      during: "file is still loading",
      error: null,
      loading: false,
      content: "important plus mine",
    });
  });

  test("and the live tab took the file's text and was renamed during the mode: the commit moves the tab to the new path with the typed text over the base it descends from", async () => {
    resetLayout([heldTab(CLEAN)]);
    enterPaneMode();
    shownCopy().content = "important plus mine";
    await reloadTabFromDisk(TAB);
    rekeyTabsForRename(PATH, "notes/b.md");
    commitPaneMode();
    const t = readTab(TAB)!;
    const committed = { path: t.path, content: t.content, saved: t.saved, token: t.savedMtimeNs ?? null,
      banner: t.externalChange };
    await saveTab(t);

    expect({ committed, puts, writes, prompt: conflictDialog.open, file: file!.text }).toEqual({
      committed: { path: "notes/b.md", content: "important plus mine", saved: "important", token: "100", banner: true },
      puts: ["/api/fs/notes/b.md"],
      writes: [{ token: "100", body: "important plus mine" }],
      prompt: true,
      file: "theirs to",
    });
  });

  test("and the live tab took the file's text over the marks of an unanswered push: the commit keeps the copy's buffer with its marks, so its save is held and its close asks", async () => {
    resetLayout([heldTab({ content: "old", unresolvedLivePush: true, lastLivePushText: "old", externalChange: false })]);
    enterPaneMode();
    shownCopy().content = "old plus mine";
    await reloadTabFromDisk(TAB);
    commitPaneMode();
    const t = readTab(TAB)!;
    const committed = { content: t.content, saved: t.saved, token: t.savedMtimeNs ?? null, mark: t.unresolvedLiveSave === true,
      push: t.unresolvedLivePush === true, sent: t.lastLivePushText ?? null, line: t.saveError ?? null,
      banner: t.externalChange };
    await saveTab(t);
    const saved = [...writes];
    // Typed back to the base: the mark still holds text the file is not
    // known to have.
    readTab(TAB)!.content = "old";
    const closing = closeTab("pane-test", TAB);
    await settle();
    const asked = confirmState.open;
    if (confirmState.open) resolveConfirm(false);
    await closing;

    expect({ committed, saved, asked, open: readTab(TAB) !== undefined }).toEqual({
      committed: { content: "old plus mine", saved: "old", token: "100", mark: true, push: true, sent: "old", line: LINE,
        banner: true },
      saved: [],
      asked: true,
      open: true,
    });
  });

  test("and pushed through the tab's session, whose release by the load left that push in doubt: the commit keeps the push's marks on the copy's buffer, so its save is held and its close asks", async () => {
    resetLayout([heldTab(CLEAN)]);
    enterPaneMode();
    shownCopy().content = "important plus mine";
    // The shown copy's editor pushed its text through the tab's session,
    // which marks the tab the layout holds; the load's release ends the
    // session with that push unanswered, as a session's end does.
    onRelease = (id) => {
      const live = liveFileTabById(id)!;
      live.lastLivePushText = "important plus mine";
      withholdUnresolvedLiveSave(live);
    };
    await reloadTabFromDisk(TAB);
    onRelease = null;
    commitPaneMode();
    const t = readTab(TAB)!;
    const committed = { content: t.content, saved: t.saved, token: t.savedMtimeNs ?? null, mark: t.unresolvedLiveSave === true,
      push: t.unresolvedLivePush === true, sent: t.lastLivePushText ?? null, line: t.saveError ?? null };
    await saveTab(t);
    const saved = [...writes];
    // Typed back to the base: the marks still hold text the file is not
    // known to have.
    readTab(TAB)!.content = "important";
    const closing = closeTab("pane-test", TAB);
    await settle();
    const asked = confirmState.open;
    if (confirmState.open) resolveConfirm(false);
    await closing;

    expect({ committed, saved, asked, open: readTab(TAB) !== undefined }).toEqual({
      committed: { content: "important plus mine", saved: "important", token: "100", mark: true, push: true,
        sent: "important plus mine", line: UNRESOLVED_LIVE_PUSH_REASON },
      saved: [],
      asked: true,
      open: true,
    });
  });
});

// While Hybrid Nav is up the person types into the shown copy alone, so the
// layout's copy reads clean over text the person sees. Whatever starts,
// ends or installs a load or a resolution on the tab, removes it, or
// deletes its file judges the tab's text from both copies.
describe("text typed into Hybrid Nav's shown copy alone", () => {
  const CLEAN = { content: "important", saved: "important", unresolvedLiveSave: false, saveError: null, externalChange: false };
  const TYPED = "important plus mine";
  const DRAFT = draftClientPath({ path: "untitled/draft.md", draft_id: "v1:abc" });
  const HELD = "a.md was not saved because Hybrid Nav is up; it saves when Hybrid Nav ends.";
  const DRAFT_HELD = "draft.md was not saved because Hybrid Nav is up; it saves when Hybrid Nav ends.";
  function shownCopy(): FileTab {
    const node = paneMode.draft!.nodes["pane-test"] as LeafNode;
    return node.tabs.find((t) => t.id === TAB) as FileTab;
  }
  let endCarry: (() => void) | null = null;
  /// A document session held the tab during the mode or ended in it, as a
  /// load's release or a rename ends it: the cancel gives the layout's copy
  /// the shown copy's text where the layout's copy still holds the buffer the
  /// mode was entered with.
  function sessionDuringTheMode(): void {
    endCarry = registerPaneModeCarry(() => new Map([[TAB, null]]));
  }
  afterEach(() => {
    endCarry?.();
    endCarry = null;
  });

  test("a rename while a Reload reads ends the read and reads nothing over the typed text, and Escape keeps that text on the new path", async () => {
    resetLayout([heldTab(CLEAN)]);
    enterPaneMode();
    sessionDuringTheMode();
    nextRead = "hold";
    const reloading = reloadTabFromDisk(TAB);
    await settle();
    shownCopy().content = TYPED;
    rekeyTabsForRename(PATH, "notes/b.md");
    held!.meta(file!);
    held!.finish(file!, 0);
    await reloading;
    await settle();
    const live = readTab(TAB)!;
    const before = { content: live.content, saved: live.saved, loading: live.loading };
    cancelPaneMode();

    const t = readTab(TAB)!;
    expect({ before, path: t.path, content: t.content, saved: t.saved, token: t.savedMtimeNs ?? null, reads, notes }).toEqual({
      before: { content: "important", saved: "important", loading: false },
      path: "notes/b.md",
      content: TYPED,
      saved: "important",
      token: "100",
      reads: ["/api/fs/notes/a.md"],
      notes: ["Reload of notes/a.md ended: the file was renamed to notes/b.md. The tab keeps its text."],
    });
  });

  test("a rename while a Reload reads the file another program wrote, then Enter: the read ends and installs nothing, and the committed tab keeps the typed text on the new path over the base it descends from", async () => {
    resetLayout([heldTab(CLEAN)]);
    enterPaneMode();
    nextRead = "hold";
    const reloading = reloadTabFromDisk(TAB);
    await settle();
    shownCopy().content = TYPED;
    rekeyTabsForRename(PATH, "notes/b.md");
    held!.meta(file!);
    held!.finish(file!, 0);
    await reloading;
    await settle();
    const live = readTab(TAB)!;
    const ended = { liveContent: live.content, liveSaved: live.saved, loading: live.loading, notes: [...notes] };
    commitPaneMode();

    const t = readTab(TAB)!;
    expect({ ended, path: t.path, content: t.content, saved: t.saved, token: t.savedMtimeNs ?? null, reads }).toEqual({
      ended: { liveContent: "important", liveSaved: "important", loading: false,
        notes: ["Reload of notes/a.md ended: the file was renamed to notes/b.md. The tab keeps its text."] },
      path: "notes/b.md", content: TYPED, saved: "important", token: "100", reads: ["/api/fs/notes/a.md"],
    });
  });

  test("an empty draft, text typed into the shown copy, then its close: the draft is not discarded, and the close stops and says why", async () => {
    resetLayout([heldTab({ ...CLEAN, path: DRAFT, content: "", saved: "" })]);
    enterPaneMode();
    shownCopy().content = "mine";
    const discard = vi.spyOn(api, "discardDraft");
    await closeTab("pane-test", TAB);

    expect({ open: readTab(TAB) !== undefined, discards: discard.mock.calls.length, notes }).toEqual({
      open: true, discards: 0, notes: [DRAFT_HELD],
    });
  });

  test("a draft that holds text, more typed into the shown copy, then its close: the close opens no draft dialog, stops and says why", async () => {
    resetLayout([heldTab({ ...CLEAN, path: DRAFT })]);
    enterPaneMode();
    shownCopy().content = TYPED;
    const closing = closeTab("pane-test", TAB);
    await settle();
    const asked = draftCloseState.open;
    if (asked) resolveDraftClose("cancel");
    await closing;

    expect({ asked, open: readTab(TAB) !== undefined, notes }).toEqual({ asked: false, open: true, notes: [DRAFT_HELD] });
  });

  test("a draft whose first open failed, given text by another tab's save of it, more typed into the shown copy, then its close: the close stops, keeps the tab and says why", async () => {
    resetLayout([
      heldTab({ ...CLEAN, path: DRAFT, content: "", saved: "", savedMtime: null, savedMtimeNs: null }),
      fileTab({ id: "sibling", path: DRAFT, mode: "source", content: "important", saved: "" }),
    ]);
    nextRead = { status: 500, error: "read failed" };
    await reloadTabFromDisk(TAB);
    const failed = readTab(TAB)!.error;
    await saveTab(readTab("sibling")!);
    const given = { content: readTab(TAB)!.content, error: readTab(TAB)!.error };
    notes = [];
    enterPaneMode();
    shownCopy().content = TYPED;
    const closing = closeTab("pane-test", TAB);
    await settle();
    const asked = draftCloseState.open;
    if (asked) resolveDraftClose("cancel");
    await closing;

    expect({ failed, given, asked, open: readTab(TAB) !== undefined, notes }).toEqual({
      failed: "read failed", given: { content: "important", error: null }, asked: false, open: true, notes: [DRAFT_HELD],
    });
  });

  test("a draft saved to the workspace while the mode is up: the tab moves to the file with the typed text and reads nothing over it, and Enter keeps that text over the base it descends from", async () => {
    resetLayout([heldTab({ ...CLEAN, path: DRAFT })]);
    enterPaneMode();
    shownCopy().content = TYPED;
    followPromotedDraft(DRAFT, "notes/promoted.md");
    await settle();
    commitPaneMode();

    const t = readTab(TAB)!;
    expect({ path: t.path, content: t.content, saved: t.saved, token: t.savedMtimeNs ?? null, banner: t.externalChange ?? false,
      reads }).toEqual({
      path: "notes/promoted.md", content: TYPED, saved: "important", token: "100", banner: false, reads: [],
    });
  });

  test("a close while a Reload reads asks before it ends the read, and Keep editing keeps the typed text across Escape", async () => {
    resetLayout([heldTab(CLEAN)]);
    enterPaneMode();
    sessionDuringTheMode();
    nextRead = "hold";
    const reloading = reloadTabFromDisk(TAB);
    await settle();
    shownCopy().content = TYPED;
    const closing = closeTab("pane-test", TAB);
    await settle();
    const asked = confirmState.open ? confirmState.message : null;
    if (confirmState.open) resolveConfirm(false);
    await closing;
    held!.meta(file!);
    held!.finish(file!, 0);
    await reloading;
    cancelPaneMode();

    expect({ asked, open: readTab(TAB) !== undefined, content: readTab(TAB)?.content ?? null }).toEqual({
      asked: "a.md was not saved because it is still loading from disk. Its changes will be lost.",
      open: true,
      content: TYPED,
    });
  });

  test("a draft's close while a Reload reads asks before it ends the read", async () => {
    resetLayout([heldTab({ ...CLEAN, path: DRAFT })]);
    enterPaneMode();
    nextRead = "hold";
    const reloading = reloadTabFromDisk(TAB);
    await settle();
    shownCopy().content = TYPED;
    const closing = closeTab("pane-test", TAB);
    await settle();
    const asked = confirmState.open;
    if (confirmState.open) resolveConfirm(false);
    await closing;
    held!.meta(file!);
    held!.finish(file!, 0);
    await reloading;

    expect({ asked, open: readTab(TAB) !== undefined }).toEqual({ asked: true, open: true });
  });

  test("a move to another window while a Reload reads keeps the tab in this window and says so", async () => {
    resetLayout([heldTab(CLEAN)]);
    enterPaneMode();
    nextRead = "hold";
    const reloading = reloadTabFromDisk(TAB);
    await settle();
    shownCopy().content = TYPED;
    await closeFileTabAfterMove("pane-test", TAB);
    const open = readTab(TAB) !== undefined;
    held!.meta(file!);
    held!.finish(file!, 0);
    await reloading;

    expect({ open, said: notes[0] ?? null }).toEqual({
      open: true,
      said: "a.md was not saved because it is still loading from disk. It stays in this window.",
    });
  });

  test("another tab's resolution mirrors nothing into this tab's layout copy, and Escape keeps the typed text over the base it descends from", async () => {
    resetLayout([
      heldTab(CLEAN),
      fileTab({ id: "conflicted", path: PATH, mode: "source", content: "important", saved: "important", savedMtime: 1,
        savedMtimeNs: "100", diskConflicted: true }),
    ]);
    enterPaneMode();
    sessionDuringTheMode();
    shownCopy().content = TYPED;
    resolveAnswer = { path: PATH, content: "theirs to", mtime: 1, mtime_ns: "150", writable: true, authority_version: 2,
      authority_epoch: "e1", disk_conflicted: false };
    const reloading = forceReloadFromDisk("conflicted");
    await settle();
    if (confirmState.open) resolveConfirm(true);
    await reloading;
    const resolved = readTab("conflicted")!.content;
    cancelPaneMode();

    const t = readTab(TAB)!;
    expect({ resolved, content: t.content, saved: t.saved, token: t.savedMtimeNs ?? null }).toEqual({
      resolved: "theirs to", content: TYPED, saved: "important", token: "100",
    });
  });

  test("a close of a tab that is not loading stops, writes nothing and says why", async () => {
    resetLayout([heldTab(CLEAN)]);
    enterPaneMode();
    shownCopy().content = TYPED;
    await closeTab("pane-test", TAB);

    expect({ open: readTab(TAB) !== undefined, asked: confirmState.open, writes, notes }).toEqual({
      open: true, asked: false, writes: [], notes: [HELD],
    });
  });

  test("a move to another window of a tab that is not loading keeps it in this window and says why", async () => {
    resetLayout([heldTab(CLEAN)]);
    enterPaneMode();
    shownCopy().content = TYPED;
    await closeFileTabAfterMove("pane-test", TAB);

    expect({ open: readTab(TAB) !== undefined, writes, notes }).toEqual({
      open: true, writes: [], notes: [`${HELD} It stays in this window.`],
    });
  });

  test("a close of a tab that opened empty deletes nothing, stops and says why", async () => {
    file = { text: "", token: "100" };
    resetLayout([heldTab({ ...CLEAN, content: "", saved: "", openedEmpty: true })]);
    enterPaneMode();
    shownCopy().content = "mine";
    await closeTab("pane-test", TAB);

    expect({ open: readTab(TAB) !== undefined, deletes, file: file?.text ?? null, notes }).toEqual({
      open: true, deletes: [], file: "", notes: [HELD],
    });
  });
});

describe("a tab that holds any part of a buffer keeps it when its Reload fails", () => {
  const NOTHING = { content: "", saved: "", savedMtime: null, savedMtimeNs: null, unresolvedLiveSave: false, saveError: null,
    externalChange: false };
  test.each([
    ["text", { content: "typed" }],
    ["a saved text", { saved: "typed" }],
    ["a file time", { savedMtimeNs: "100" }],
    ["a file time in seconds", { savedMtime: 1 }],
    ["a version", { authorityVersion: 3 }],
    ["the unsaved mark", { unresolvedLiveSave: true }],
    ["a missing state", { fileMissing: { path: PATH, fragment: null } }],
    ["a load's text, empty", { openedEmpty: true }],
  ] as const)("holding only %s: the editor stays and the status says the reload failed", async (_what, over) => {
    resetLayout([heldTab({ ...NOTHING, ...over })]);
    nextRead = { status: 500, error: "read failed" };
    await reloadTabFromDisk(TAB);

    const t = readTab(TAB)!;
    expect({ error: t.error, loading: t.loading, notes }).toEqual({
      error: null,
      loading: false,
      notes: ["Reload of notes/a.md failed: read failed. The tab keeps the text it had."],
    });
  });
});

describe("a missing file's re-open by a pick", () => {
  const MOVED = "moved/a.md";
  function missing(): FileTab {
    return heldTab({
      content: "important",
      saved: "important",
      savedMtime: null,
      savedMtimeNs: null,
      unresolvedLiveSave: false,
      saveError: null,
      externalChange: false,
      fileMissing: { path: PATH, fragment: "important" },
    });
  }

  test.each([
    ["fails", { status: 500, error: "read failed" }, "read failed"],
    ["finds the picked file gone too", { status: 404, error: `not found: ${MOVED}` }, "not found"],
  ] as const)("whose read %s keeps the tab's text, path and missing state, and the status names the re-open", async (_what, answer, why) => {
    resetLayout([missing()]);
    beginMissingFileReopen(TAB, "open");
    nextRead = answer;
    await openInPane("pane-test", MOVED);

    const t = readTab(TAB)!;
    expect({ path: t.path, content: t.content, saved: t.saved, missing: t.fileMissing?.path ?? null, error: t.error,
      loading: t.loading, notes }).toEqual({
      path: PATH, content: "important", saved: "important", missing: PATH, error: null, loading: false,
      notes: [`Re-open of ${MOVED} failed: ${why}. The tab keeps the text it had.`],
    });
  });

  test("superseded by a Reload whose read fails: the tab stays on its own path and missing, with its text, and nothing is written to the picked file", async () => {
    resetLayout([missing()]);
    beginMissingFileReopen(TAB, "open");
    nextRead = "hold";
    const reopening = openInPane("pane-test", MOVED);
    await settle();
    const reading = { path: readTab(TAB)!.path, missing: readTab(TAB)!.fileMissing?.path ?? null };
    nextRead = { status: 500, error: "read failed" };
    await reloadTabFromDisk(TAB);
    held!.close();
    await reopening;
    const t = readTab(TAB)!;
    const after = { path: t.path, content: t.content, missing: t.fileMissing?.path ?? null, token: t.savedMtimeNs ?? null,
      loading: t.loading };
    t.content = "important plus mine";
    await saveTab(t);

    expect({ reading, after, picked: puts.filter((p) => p === `/api/fs/${MOVED}`), notes }).toEqual({
      reading: { path: PATH, missing: PATH },
      after: { path: PATH, content: "important", missing: PATH, token: null, loading: false },
      picked: [],
      notes: ["Reload of notes/a.md failed: read failed. The tab keeps the text it had."],
    });
  });

  // A guard: the Reload that supersedes reads the tab's own path, and a read
  // there that completes installs its text there.
  test("superseded by a Reload whose read completes: the tab takes its own file's text on its own path, and the pick's read installs nothing", async () => {
    resetLayout([missing()]);
    beginMissingFileReopen(TAB, "open");
    nextRead = "hold";
    const reopening = openInPane("pane-test", MOVED);
    await settle();
    const pick = held!;
    await reloadTabFromDisk(TAB);
    const picked = { text: "the picked file", token: "900" };
    pick.meta(picked);
    pick.finish(picked, 0);
    await reopening;

    const t = readTab(TAB)!;
    expect({ path: t.path, content: t.content, saved: t.saved, token: t.savedMtimeNs, missing: t.fileMissing }).toEqual({
      path: PATH, content: "theirs to", saved: "theirs to", token: "150", missing: null,
    });
  });

  test("while another tab on the picked file saves, and then the read fails: the tab keeps its own text", async () => {
    resetLayout([
      missing(),
      fileTab({ id: "picked-sibling", path: MOVED, mode: "source", content: "theirs to", saved: "theirs to", savedMtime: 1,
        savedMtimeNs: "150" }),
    ]);
    beginMissingFileReopen(TAB, "open");
    nextRead = "hold";
    const reopening = openInPane("pane-test", MOVED);
    await settle();
    const sibling = readTab("picked-sibling")!;
    sibling.content = "sibling edit";
    await saveTab(sibling);
    held!.drop();
    await reopening;

    const t = readTab(TAB)!;
    expect({ path: t.path, content: t.content, saved: t.saved, missing: t.fileMissing?.path ?? null }).toEqual({
      path: PATH, content: "important", saved: "important", missing: PATH,
    });
  });

  // A guard: a read that completes re-opens the tab on the picked file.
  test("whose read completes takes the picked file's path and text", async () => {
    resetLayout([missing()]);
    beginMissingFileReopen(TAB, "open");
    await openInPane("pane-test", MOVED);

    const t = readTab(TAB)!;
    expect({ path: t.path, content: t.content, saved: t.saved, missing: t.fileMissing, token: t.savedMtimeNs }).toEqual({
      path: MOVED, content: "theirs to", saved: "theirs to", missing: null, token: "150",
    });
  });

  test("whose read completes on a file of another kind takes that file's kind and mode with its path", async () => {
    resetLayout([{ ...missing(), mode: "wysiwyg" }]);
    beginMissingFileReopen(TAB, "open");
    await openInPane("pane-test", "moved/a.txt");

    const t = readTab(TAB)!;
    expect({ path: t.path, kind: t.fileKind, mode: t.mode, content: t.content }).toEqual({
      path: "moved/a.txt", kind: "text", mode: "source", content: "theirs to",
    });
  });

  test("with a save asked for during the read: the save's word that the file is still loading ends where the picked file is found gone", async () => {
    resetLayout([missing()]);
    beginMissingFileReopen(TAB, "open");
    nextRead = "hold";
    const reopening = openInPane("pane-test", MOVED);
    await settle();
    await saveTab(readTab(TAB)!);
    const during = readTab(TAB)!.error;
    held!.send({ type: "error", error: `not found: ${MOVED}` });
    held!.close();
    await reopening;

    const t = readTab(TAB)!;
    expect({ during, error: t.error, missing: t.fileMissing?.path ?? null, content: t.content, notes }).toEqual({
      during: "file is still loading",
      error: null,
      missing: PATH,
      content: "important",
      notes: [`Re-open of ${MOVED} failed: not found. The tab keeps the text it had.`],
    });
  });

  test("whose tab's own path a folder rename moves while it reads: the re-open ends and the status says so, and the tab is read at its new path", async () => {
    resetLayout([missing()]);
    beginMissingFileReopen(TAB, "open");
    nextRead = "hold";
    const reopening = openInPane("pane-test", MOVED);
    await settle();
    const pick = held!;
    file = null;
    rekeyTabsForRename("notes", "archive");
    await settle();
    const picked = { text: "the picked file", token: "900" };
    pick.meta(picked);
    pick.finish(picked, 0);
    await reopening;
    await settle();

    const t = readTab(TAB)!;
    expect({ path: t.path, content: t.content, missing: t.fileMissing?.path ?? null, loading: t.loading, reads, notes })
      .toEqual({
        path: "archive/a.md",
        content: "important",
        missing: "archive/a.md",
        loading: false,
        reads: [`/api/fs/${MOVED}`, "/api/fs/archive/a.md"],
        notes: [`Re-open of ${MOVED} ended: notes/a.md was renamed to archive/a.md.`],
      });
  });

  describe("and Hybrid Nav", () => {
    function shownCopy(): FileTab {
      const node = paneMode.draft!.nodes["pane-test"] as LeafNode;
      return node.tabs.find((t) => t.id === TAB) as FileTab;
    }

    // A guard: the read is of another file than the tab's, so it says
    // nothing of a change to the tab's own file.
    test("whose tab was edited while it read installs nothing and raises no changed-on-disk banner", async () => {
      resetLayout([missing()]);
      beginMissingFileReopen(TAB, "open");
      nextRead = "hold";
      const reopening = openInPane("pane-test", MOVED);
      await settle();
      enterPaneMode();
      shownCopy().content = "important plus mine";
      commitPaneMode();
      held!.meta(file!);
      held!.finish(file!, 0);
      await reopening;

      const t = readTab(TAB)!;
      expect({ path: t.path, content: t.content, missing: t.fileMissing?.path ?? null, banner: t.externalChange ?? false,
        notes }).toEqual({
        path: PATH,
        content: "important plus mine",
        missing: PATH,
        banner: false,
        notes: [`Re-open of ${MOVED} was not applied: the tab was edited while it read. The tab keeps its text.`],
      });
    });

    test("whose read installs on the live tree during the mode: the committed tab is on the picked file, with its kind, mode and text, and saves there", async () => {
      const PICKED = "moved/a.txt";
      resetLayout([{ ...missing(), mode: "wysiwyg" }]);
      beginMissingFileReopen(TAB, "open");
      nextRead = "hold";
      const reopening = openInPane("pane-test", PICKED);
      await settle();
      enterPaneMode();
      held!.meta(file!);
      held!.finish(file!, 0);
      await reopening;
      commitPaneMode();
      const t = readTab(TAB)!;
      const committed = { path: t.path, kind: t.fileKind, mode: t.mode, content: t.content, token: t.savedMtimeNs ?? null,
        missing: t.fileMissing };
      t.content = "theirs to, edited";
      await saveTab(t);

      expect({ committed, puts, writes }).toEqual({
        committed: { path: PICKED, kind: "text", mode: "source", content: "theirs to", token: "150", missing: null },
        puts: [`/api/fs/${PICKED}`],
        writes: [{ token: "150", body: "theirs to, edited" }],
      });
    });
  });
});

describe("a Reload's install over a push an ended session left in doubt", () => {
  // A guard: the install ends the push's mark with the buffer it replaces.
  test("ends the mark of the push, so the tab's next save is not held for it", async () => {
    resetLayout([heldTab({ unresolvedLivePush: true, lastLivePushText: "importantY" })]);
    await reloadTabFromDisk(TAB);
    const t = readTab(TAB)!;
    const installed = { push: t.unresolvedLivePush === true, sent: t.lastLivePushText ?? null };
    t.content = "theirs to!";
    await saveTab(t);

    expect({ installed, writes }).toEqual({
      installed: { push: false, sent: null },
      writes: [{ token: "150", body: "theirs to!" }],
    });
  });
});

describe("an Overwrite chosen while a Reload reads", () => {
  test("and a rename that ends that Reload: the next save names the base the text descends from and meets the file as the write conflict, not replaced", async () => {
    vi.stubGlobal("crypto", webcrypto);
    resetLayout([heldTab({ unresolvedLiveSave: false, saveError: null, externalChange: false })]);
    await saveTab(readTab(TAB)!);
    const asked = { open: conflictDialog.open, current: conflictDialog.currentMtimeNs };
    nextRead = "hold";
    const reloading = reloadTabFromDisk(TAB);
    await settle();
    // The click's save writes nothing over a load.
    await overwriteConflictedTab();
    rekeyTabsForRename(PATH, "notes/b.md");
    held!.meta(file!);
    held!.finish(file!, 0);
    await reloading;
    await settle();
    await saveTab(readTab(TAB)!);

    expect({ asked, writes, bases, puts, file: file!.text, prompt: conflictDialog.open, content: readTab(TAB)!.content })
      .toEqual({
        asked: { open: true, current: "150" },
        writes: [{ token: "100", body: "important" }, { token: "150", body: "important" }],
        bases: [sha256("old"), sha256("old")],
        puts: ["/api/fs/notes/a.md", "/api/fs/notes/b.md"],
        file: "theirs to",
        prompt: true,
        content: "important",
      });
  });
});

describe("another tab's save while a load reads", () => {
  test("mirrors nothing into the loading tab: a read that then fails leaves the tab as it was", async () => {
    const CLEAN = { content: "old", saved: "old", unresolvedLiveSave: false, saveError: null, externalChange: false };
    resetLayout([
      heldTab(CLEAN),
      fileTab({ id: "saving-sibling", path: PATH, mode: "source", content: "the sibling's", saved: "theirs to", savedMtime: 1,
        savedMtimeNs: "150" }),
    ]);
    nextRead = "hold";
    const reloading = reloadTabFromDisk(TAB);
    await settle();
    await saveTab(readTab("saving-sibling")!);
    const sibling = file!.text;
    held!.drop();
    await reloading;

    expect({ sibling, tab: what(readTab(TAB)!) }).toEqual({
      sibling: "the sibling's",
      tab: { ...KEPT, content: "old", mark: false, line: null },
    });
  });
});

describe("a read refused by a status that is not 404", () => {
  test("refused 500 in words that say not found: the tab keeps its file, its text and its tokens, and the status line says the reload failed", async () => {
    resetLayout([heldTab()]);
    nextRead = { status: 500, error: "permission denied: not found in access policy" };
    await reloadTabFromDisk(TAB);

    const t = readTab(TAB)!;
    expect({ ...what(t), notes }).toEqual({
      ...KEPT,
      notes: ["Reload of notes/a.md failed: permission denied: not found in access policy. The tab keeps the text it had."],
    });
  });
});
