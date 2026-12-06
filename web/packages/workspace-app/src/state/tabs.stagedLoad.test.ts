// @vitest-environment jsdom
//
// A load reads the file into a buffer of its own and installs the text, the
// saved text and the file's tokens in one step, only once the read is whole.
// A read that fails, ends early or is cut off below the page installs
// nothing: the tab keeps the text it showed, its saved text, its unsaved mark
// and its tokens, and the status line says the reload failed. A first open,
// which has no text to keep, shows its progress and then the error, never a
// part of the file.
//
// The fetch below answers as the files route does, over the real stream
// reader: a read streams its meta, its chunks and `done` as NDJSON, and a
// write is judged by the time it names. A read a test holds is answered line
// by line by the test.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import {
  attemptInPlaceReopen,
  cancelPaneMode,
  clearRecentlyClosedTabsForTest,
  commitPaneMode,
  conflictDialog,
  dismissConflict,
  enterPaneMode,
  layout,
  openInPane,
  paneMode,
  reloadTabFromDisk,
  saveTab,
  type FileTab,
  type LeafNode,
} from "./tabs.svelte";
import { setNotifyHandler } from "./notify.svelte";
import { fileTab, readTab, resetLayout } from "../__tests__/tabs";

const TAB = "staged-tab";
const PATH = "notes/a.md";
const LINE = "Not saved: the server has not confirmed writing the document";

type ServedFile = { text: string; token: string };

/// The file the server holds, or null where it has none.
let file: ServedFile | null = null;
let notes: string[] = [];
let writes: { token: string | null; body: string }[] = [];
/// The read a test holds open, line by line.
let held: HeldRead | null = null;
/// How the next read is answered when no test holds it.
let nextRead: "serve" | "hold" | { status: number; error: string } = "serve";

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
    if (!url.pathname.startsWith("/api/fs/")) return json(200, {});
    if ((init?.method ?? "GET") === "GET") {
      const how = nextRead;
      nextRead = "serve";
      if (how === "hold") {
        held = new HeldRead();
        return held.response;
      }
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
    const body = String(init?.body ?? "");
    writes.push({ token, body });
    if (token !== null && token !== (file?.token ?? null)) {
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
  held = null;
  nextRead = "serve";
  window.history.replaceState(null, "", "/?t=token&w=w-ws");
  setNotifyHandler((msg) => notes.push(msg));
  serve();
});

afterEach(() => {
  held?.close();
  cancelPaneMode();
  dismissConflict();
  clearRecentlyClosedTabsForTest();
  setNotifyHandler(() => {});
  vi.restoreAllMocks();
  window.history.replaceState(null, "", "/");
});

describe("a Reload whose read does not complete leaves the tab as it was", () => {
  /// How a held read ends after its meta and one chunk.
  const ENDS = [
    ["the server reports an error in the stream", (r: HeldRead) => r.send({ type: "error", error: "read failed" })],
    ["the stream ends with no done", (r: HeldRead) => r.close()],
    ["the connection drops", (r: HeldRead) => r.drop()],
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
});
