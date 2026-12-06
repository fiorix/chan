// @vitest-environment jsdom
//
// A file tab's save on the standalone Files surface, over the real request
// layer: the PUT carries the hash of the tab's saved text, which is what its
// last load or accepted save left it or what the accepted save of another
// tab on the same file mirrored into it, so a write over bytes the tab did
// not load is refused though the file's token did not move, and a write
// under Overwrite's choice carries none, from the click until that choice
// ends.
// The fetch below answers as the standalone routes do: a read streams the
// file's text under its token, and a write whose token differs, or whose hash
// differs from the file's text, gets the route's conflict. A write the test
// fails is recorded and then meets a network error or a server error, so it
// is neither accepted nor refused. No test here waits on a timer: a read or
// a write held on the wire is released by the test.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import {
  clearRecentlyClosedTabsForTest,
  closeTab,
  conflictDialog,
  dismissConflict,
  layout,
  liveFileTabById,
  moveTab,
  overwriteConflictedTab,
  reloadTabFromDisk,
  reopenClosedTab,
  saveTab,
  type FileTab,
} from "./tabs.svelte";
import { fileTab, readTab, resetLayout } from "../__tests__/tabs";

// Node's WebCrypto and hash, typed here: the package declares no types for
// Node's modules, and jsdom's `crypto` has no `subtle`.
const { createHash, webcrypto } = await vi.importActual<{
  createHash(algorithm: string): { update(text: string, encoding: string): { digest(encoding: string): string } };
  webcrypto: Crypto;
}>("node:crypto");

const TAB = "hash-tab";
const PATH = "notes/a.md";
const OTHER_TAB = "other-tab";
const SIBLING_TAB = "sibling-tab";
const OTHER_PATH = "notes/other.md";

function sha256(text: string): string {
  return createHash("sha256").update(text, "utf8").digest("hex");
}

/// SHA-256 of "loaded", as the server's own vectors have it.
const SHA_LOADED = "2cab953f2b3607b36259abeb3703329d6b301b31277402ebf9f2b3b93e31dd53";

type Put = { token: string | null; sha: string | null; body: string };

type ServedFile = { text: string; token: string };

/// The file under test, served at `PATH` unless a case serves it elsewhere.
const file: ServedFile = { text: "loaded", token: "100" };
/// Every file the fetch serves, by path. A path nobody served is an empty
/// file of its own.
const files = new Map<string, ServedFile>();
let puts: Put[] = [];
type Gate = { arrived: () => void; released: Promise<void> };
/// Set by `holdNextWrite`: the next write waits on it once it is recorded.
let gate: Gate | null = null;
/// Set by `holdNextRead`: the next read waits on it before it is answered,
/// so what it reads and whether it fails are decided at its release.
let readGate: Gate | null = null;
let failNextRead = false;
/// How the next write ends without an answer to its precondition.
let failNextWrite: "network" | "server" | null = null;

function served(path: string): ServedFile {
  let found = files.get(path);
  if (!found) {
    found = { text: "", token: "1" };
    files.set(path, found);
  }
  return found;
}

function json(status: number, body: unknown): Response {
  return new Response(JSON.stringify(body), { status, headers: { "content-type": "application/json" } });
}

function serveFile(): void {
  vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
    const url = new URL(String(input), window.location.origin);
    if (!url.pathname.startsWith("/api/fs/")) return json(200, {});
    const path = decodeURIComponent(url.pathname.slice("/api/fs/".length));
    const at = served(path);
    if ((init?.method ?? "GET") === "GET") {
      if (readGate) {
        const held = readGate;
        readGate = null;
        held.arrived();
        await held.released;
      }
      if (failNextRead) {
        failNextRead = false;
        return json(500, { error: "read failed" });
      }
      const frames = [
        { type: "meta", path, size: at.text.length, mtime: 1, mtime_ns: at.token, writable: true },
        { type: "chunk", content: at.text, bytes: at.text.length },
        { type: "done" },
      ];
      return new Response(frames.map((frame) => JSON.stringify(frame) + "\n").join(""), { status: 200 });
    }
    const put = {
      token: url.searchParams.get("expected_mtime_ns"),
      sha: url.searchParams.get("expected_sha256"),
      body: String(init?.body ?? ""),
    };
    puts.push(put);
    if (gate) {
      const held = gate;
      gate = null;
      held.arrived();
      await held.released;
    }
    if (failNextWrite !== null) {
      const how = failNextWrite;
      failNextWrite = null;
      if (how === "network") throw new TypeError("Failed to fetch");
      return json(503, { error: "the server is not answering" });
    }
    const stale = put.token !== null && put.token !== at.token;
    if (stale || (put.sha !== null && put.sha !== sha256(at.text))) {
      return json(409, {
        error: "file changed on disk since it was read",
        code: "write_conflict",
        current_mtime: 1,
        current_mtime_ns: at.token,
        disk_conflicted: false,
      });
    }
    at.text = put.body;
    at.token = String(Number(at.token) + 1);
    return json(200, { mtime: 1, mtime_ns: at.token });
  });
}

/// A gate handed to `set`. Resolves once a request has arrived at it, with
/// the function that lets that request be answered.
function holdNext(set: (held: Gate) => void): Promise<() => void> {
  return new Promise((onTheWire) => {
    let release = (): void => {};
    const released = new Promise<void>((resolve) => (release = resolve));
    set({ arrived: () => onTheWire(release), released });
  });
}

/// Hold the next write on the wire. Resolves once that write is recorded,
/// with the function that lets it be answered.
function holdNextWrite(): Promise<() => void> {
  return holdNext((held) => (gate = held));
}

/// Hold the next read on the wire. Resolves once that read has arrived, with
/// the function that lets it be answered.
function holdNextRead(): Promise<() => void> {
  return holdNext((held) => (readGate = held));
}

function standaloneWindow(on: boolean): void {
  document.head.querySelector('meta[name="chan-files"]')?.remove();
  if (!on) {
    window.history.replaceState(null, "", "/?t=token&w=w-ws");
    return;
  }
  const meta = document.createElement("meta");
  meta.setAttribute("name", "chan-files");
  meta.setAttribute("content", "1");
  document.head.appendChild(meta);
  window.history.replaceState(null, "", "/?t=token&w=w-files&kind=terminal");
}

/// A tab in the layout that has read the file through the stream reader,
/// beside a second tab so a move leaves its side of the pane with one.
async function loadedTab(path = PATH): Promise<FileTab> {
  files.set(path, file);
  const tab = fileTab({ id: TAB, path, content: "", saved: "", savedMtime: null, mode: "source" });
  resetLayout([tab, fileTab({ id: OTHER_TAB, path: OTHER_PATH })]);
  await reloadTabFromDisk(tab.id);
  return readTab(tab.id)!;
}

function held(t: FileTab): { content: string; saved: string; token: string | null } {
  return { content: t.content, saved: t.saved, token: t.savedMtimeNs ?? null };
}

beforeEach(() => {
  Object.assign(file, { text: "loaded", token: "100" });
  files.clear();
  files.set(PATH, file);
  puts = [];
  gate = null;
  readGate = null;
  failNextRead = false;
  failNextWrite = null;
  standaloneWindow(true);
  vi.stubGlobal("crypto", webcrypto);
  serveFile();
});

afterEach(() => {
  dismissConflict();
  clearRecentlyClosedTabsForTest();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
  document.head.querySelector('meta[name="chan-files"]')?.remove();
  window.history.replaceState(null, "", "/");
  window.sessionStorage.clear();
});

describe("a standalone tab's save carries the hash of the text it loaded", () => {
  test("a save over bytes the tab did not load is refused though the token did not move", async () => {
    const t = await loadedTab();
    expect(held(t)).toEqual({ content: "loaded", saved: "loaded", token: "100" });
    // Another writer replaces the file's text and its token stays.
    file.text = "theirs";
    t.content = "loaded and mine";
    await saveTab(t);

    expect(puts).toEqual([{ token: "100", sha: SHA_LOADED, body: "loaded and mine" }]);
    expect({ prompt: conflictDialog.open, promptTab: conflictDialog.tabId, file: file.text, ...held(t) }).toEqual({
      prompt: true,
      promptTab: TAB,
      file: "theirs",
      content: "loaded and mine",
      saved: "loaded",
      token: "100",
    });
  });

  test("Overwrite's write carries the conflict's token and no hash, and the save after it the hash of what it wrote", async () => {
    const t = await loadedTab();
    Object.assign(file, { text: "theirs", token: "150" });
    t.content = "loaded and mine";
    await saveTab(t);
    expect({ prompt: conflictDialog.open, current: conflictDialog.currentMtimeNs }).toEqual({
      prompt: true,
      current: "150",
    });
    await overwriteConflictedTab();
    expect({ prompt: conflictDialog.open, file: file.text, ...held(t) }).toEqual({
      prompt: false,
      file: "loaded and mine",
      content: "loaded and mine",
      saved: "loaded and mine",
      token: "151",
    });
    t.content = "loaded and mine, again";
    await saveTab(t);

    expect(puts).toEqual([
      { token: "100", sha: SHA_LOADED, body: "loaded and mine" },
      { token: "150", sha: null, body: "loaded and mine" },
      { token: "151", sha: sha256("loaded and mine"), body: "loaded and mine, again" },
    ]);
    expect(file.text).toBe("loaded and mine, again");
  });

  test("the write that follows a save on the wire at Overwrite's click carries no hash", async () => {
    const t = await loadedTab();
    file.text = "theirs";
    t.content = "loaded and mine";
    await saveTab(t);
    expect(conflictDialog.open, "the first save is refused").toBe(true);

    const onTheWire = holdNextWrite();
    const second = saveTab(t);
    const release = await onTheWire;
    const overwrite = overwriteConflictedTab();
    release();
    await Promise.all([second, overwrite]);

    // The save on the wire carried the hash and is refused as the first one
    // was, which opens no prompt while the choice stands; the write that
    // follows it is Overwrite's and is accepted.
    expect(puts.slice(1)).toEqual([
      { token: "100", sha: SHA_LOADED, body: "loaded and mine" },
      { token: "100", sha: null, body: "loaded and mine" },
    ]);
    expect({ prompt: conflictDialog.open, promptTab: conflictDialog.tabId, file: file.text, ...held(t) }).toEqual({
      prompt: false,
      promptTab: null,
      file: "loaded and mine",
      content: "loaded and mine",
      saved: "loaded and mine",
      token: "101",
    });
  });

  test("a move between Overwrite's click and its write changes nothing of that write", async () => {
    const t = await loadedTab();
    Object.assign(file, { text: "theirs", token: "150" });
    t.content = "loaded and mine";
    await saveTab(t);
    expect(conflictDialog.open, "the first save is refused").toBe(true);

    const onTheWire = holdNextWrite();
    const second = saveTab(t);
    const release = await onTheWire;
    const overwrite = overwriteConflictedTab();
    moveTab(layout.activePaneId, TAB, layout.activePaneId, 0, { fromSide: "a", toSide: "b" });
    release();
    await Promise.all([second, overwrite]);

    const pane = layout.nodes[layout.activePaneId];
    if (pane?.kind !== "leaf") throw new Error("expected a leaf pane");
    const moved = liveFileTabById(TAB)!;
    expect({ a: pane.tabs.map((tab) => tab.id), b: (pane.bTabs ?? []).map((tab) => tab.id) }).toEqual({
      a: [OTHER_TAB],
      b: [TAB],
    });
    expect(puts.slice(1)).toEqual([
      { token: "100", sha: SHA_LOADED, body: "loaded and mine" },
      { token: "150", sha: null, body: "loaded and mine" },
    ]);
    expect({ prompt: conflictDialog.open, promptTab: conflictDialog.tabId, file: file.text, ...held(moved) }).toEqual({
      prompt: false,
      promptTab: null,
      file: "loaded and mine",
      content: "loaded and mine",
      saved: "loaded and mine",
      token: "151",
    });

    moved.content = "loaded and mine, again";
    await saveTab(moved);
    expect(puts.at(-1)).toEqual({ token: "151", sha: sha256("loaded and mine"), body: "loaded and mine, again" });
  });

  test("the write that follows Overwrite's in the same run carries the hash of what Overwrite wrote", async () => {
    const t = await loadedTab();
    Object.assign(file, { text: "theirs", token: "150" });
    t.content = "loaded and mine";
    await saveTab(t);
    expect(conflictDialog.open, "the first save is refused").toBe(true);

    const onTheWire = holdNextWrite();
    const overwrite = overwriteConflictedTab();
    const release = await onTheWire;
    // Typed and saved while Overwrite's write is on the wire.
    t.content = "loaded and mine, more";
    const again = saveTab(t);
    release();
    await Promise.all([overwrite, again]);

    expect(puts.slice(1)).toEqual([
      { token: "150", sha: null, body: "loaded and mine" },
      { token: "151", sha: sha256("loaded and mine"), body: "loaded and mine, more" },
    ]);
    expect({ file: file.text, ...held(t) }).toEqual({
      file: "loaded and mine, more",
      content: "loaded and mine, more",
      saved: "loaded and mine, more",
      token: "152",
    });
  });

  test("a save on the wire at Overwrite's click that is accepted ends the choice with no write sent under it", async () => {
    const t = await loadedTab();
    file.text = "theirs";
    t.content = "loaded and mine";
    await saveTab(t);
    expect(conflictDialog.open, "the first save is refused").toBe(true);

    // The other writer puts the loaded text back, so the save on the wire at
    // the click is accepted and leaves the tab nothing to write.
    file.text = "loaded";
    const onTheWire = holdNextWrite();
    const second = saveTab(t);
    const release = await onTheWire;
    const overwrite = overwriteConflictedTab();
    release();
    await Promise.all([second, overwrite]);
    expect({ file: file.text, ...held(t) }).toEqual({
      file: "loaded and mine",
      content: "loaded and mine",
      saved: "loaded and mine",
      token: "101",
    });

    // A later change that keeps the token is refused as any other.
    file.text = "theirs again";
    t.content = "loaded and mine, more";
    await saveTab(t);
    expect(puts.slice(1)).toEqual([
      { token: "100", sha: SHA_LOADED, body: "loaded and mine" },
      { token: "101", sha: sha256("loaded and mine"), body: "loaded and mine, more" },
    ]);
    expect({ prompt: conflictDialog.open, file: file.text, ...held(t) }).toEqual({
      prompt: true,
      file: "theirs again",
      content: "loaded and mine, more",
      saved: "loaded and mine",
      token: "101",
    });
  });

  test("an accepted save of a tab closes the prompt that names it", async () => {
    const t = await loadedTab();
    file.text = "theirs";
    t.content = "loaded and mine";
    await saveTab(t);
    expect({ prompt: conflictDialog.open, promptTab: conflictDialog.tabId }).toEqual({ prompt: true, promptTab: TAB });

    // The prompt is left unanswered and the other writer puts the loaded
    // text back, so the tab's next save is accepted.
    file.text = "loaded";
    await saveTab(t);
    expect(puts.slice(1)).toEqual([{ token: "100", sha: SHA_LOADED, body: "loaded and mine" }]);
    expect({ prompt: conflictDialog.open, promptTab: conflictDialog.tabId, file: file.text, ...held(t) }).toEqual({
      prompt: false,
      promptTab: null,
      file: "loaded and mine",
      content: "loaded and mine",
      saved: "loaded and mine",
      token: "101",
    });
  });

  test("an accepted save of another tab leaves a tab's prompt open", async () => {
    const t = await loadedTab();
    file.text = "theirs";
    t.content = "loaded and mine";
    await saveTab(t);
    expect(conflictDialog.open, "the first save is refused").toBe(true);

    files.set(OTHER_PATH, { text: "saved", token: "7" });
    const other = readTab(OTHER_TAB)!;
    other.content = "saved and mine";
    await saveTab(other);
    expect(puts.at(-1)).toEqual({ token: null, sha: sha256("saved"), body: "saved and mine" });
    expect({
      prompt: conflictDialog.open,
      promptTab: conflictDialog.tabId,
      other: files.get(OTHER_PATH)!.text,
      otherSaved: other.saved,
    }).toEqual({ prompt: true, promptTab: TAB, other: "saved and mine", otherSaved: "saved and mine" });
  });

  test.each([
    ["the network fails", "network", "Failed to fetch"],
    ["the server fails", "server", "the server is not answering"],
  ] as const)("an Overwrite whose write meets no answer because %s says so on the tab and keeps its buffer", async (_why, how, said) => {
    const t = await loadedTab();
    Object.assign(file, { text: "theirs", token: "150" });
    t.content = "loaded and mine";
    await saveTab(t);
    expect(conflictDialog.open, "the first save is refused").toBe(true);

    failNextWrite = how;
    const ended = await overwriteConflictedTab().then(
      () => "settled",
      () => "rejected",
    );
    expect({ ended, said: t.saveError ?? null, prompt: conflictDialog.open, file: file.text, ...held(t) }).toEqual({
      ended: "settled",
      said: `the save request failed (${said})`,
      prompt: false,
      file: "theirs",
      content: "loaded and mine",
      saved: "loaded",
      token: "150",
    });
  });

  // A guard: the mirror writes a sibling's text and not its token.
  test("a tab another tab's accepted save mirrored into names the mirrored text under its own token", async () => {
    const blank = (id: string): FileTab =>
      fileTab({ id, path: PATH, content: "", saved: "", savedMtime: null, mode: "source" });
    resetLayout([blank(TAB), blank(SIBLING_TAB)]);
    await reloadTabFromDisk(TAB);
    await reloadTabFromDisk(SIBLING_TAB);
    const t = readTab(TAB)!;
    const sibling = readTab(SIBLING_TAB)!;
    expect(held(sibling)).toEqual({ content: "loaded", saved: "loaded", token: "100" });

    t.content = "loaded and mine";
    await saveTab(t);
    expect({ file: file.text, fileToken: file.token, ...held(t) }).toEqual({
      file: "loaded and mine",
      fileToken: "101",
      content: "loaded and mine",
      saved: "loaded and mine",
      token: "101",
    });
    expect(held(sibling)).toEqual({ content: "loaded and mine", saved: "loaded and mine", token: "100" });

    // The sibling's save names the text the other tab wrote, which is the
    // file's, and is still refused by the token it loaded under.
    sibling.content = "loaded and mine, and the sibling's";
    await saveTab(sibling);
    expect(puts.slice(1)).toEqual([
      { token: "100", sha: sha256("loaded and mine"), body: "loaded and mine, and the sibling's" },
    ]);
    expect({
      prompt: conflictDialog.open,
      promptTab: conflictDialog.tabId,
      current: conflictDialog.currentMtimeNs,
      file: file.text,
      ...held(sibling),
    }).toEqual({
      prompt: true,
      promptTab: SIBLING_TAB,
      current: "101",
      file: "loaded and mine",
      content: "loaded and mine, and the sibling's",
      saved: "loaded and mine",
      token: "100",
    });
  });

  // Guards: each holds with or without the hash.
  test("a tab whose load failed holds no token and sends no hash", async () => {
    failNextRead = true;
    const t = await loadedTab();
    expect({ failed: t.error !== null, token: t.savedMtimeNs ?? null }).toEqual({ failed: true, token: null });
    t.content = "typed over a failed load";
    await saveTab(t);
    expect(puts).toEqual([{ token: null, sha: null, body: "typed over a failed load" }]);
  });

  test("a tab that never loaded a file holds no token and sends no hash", async () => {
    const tab = fileTab({ id: TAB, path: PATH, content: "new", saved: "", savedMtime: null, mode: "source" });
    resetLayout([tab]);
    await saveTab(readTab(tab.id)!);
    expect(puts).toEqual([{ token: null, sha: null, body: "new" }]);
  });

  test("a workspace window's save sends no hash", async () => {
    const t = await loadedTab();
    standaloneWindow(false);
    t.content = "loaded and mine";
    await saveTab(t);
    expect(puts).toEqual([{ token: "100", sha: null, body: "loaded and mine" }]);
  });
});

describe("Overwrite's choice lasts until a write of its tab is answered or the tab loads", () => {
  /// A loaded tab whose save is refused: another writer left the file at
  /// "theirs" under token 150, and the prompt is open with that token.
  async function refusedTab(): Promise<FileTab> {
    const t = await loadedTab();
    Object.assign(file, { text: "theirs", token: "150" });
    t.content = "loaded and mine";
    await saveTab(t);
    expect({ prompt: conflictDialog.open, current: conflictDialog.currentMtimeNs }).toEqual({
      prompt: true,
      current: "150",
    });
    return t;
  }

  test.each([
    ["the network fails", "network"],
    ["the server fails", "server"],
  ] as const)("the save after an Overwrite write that met no answer because %s names no hash and is accepted", async (_why, how) => {
    const t = await refusedTab();
    failNextWrite = how;
    await overwriteConflictedTab();
    await saveTab(t);

    expect(puts.slice(1)).toEqual([
      { token: "150", sha: null, body: "loaded and mine" },
      { token: "150", sha: null, body: "loaded and mine" },
    ]);
    expect({ prompt: conflictDialog.open, said: t.saveError ?? null, file: file.text, ...held(t) }).toEqual({
      prompt: false,
      said: null,
      file: "loaded and mine",
      content: "loaded and mine",
      saved: "loaded and mine",
      token: "151",
    });
  });

  test("the save after an Overwrite that built no write, its drawing not parsing, names no hash and is accepted", async () => {
    const scene = (label: string): string => JSON.stringify({ type: "excalidraw", elements: [], label });
    file.text = scene("loaded");
    const t = await loadedTab("boards/a.excalidraw");
    Object.assign(file, { text: scene("theirs"), token: "150" });
    t.content = scene("mine");
    await saveTab(t);
    expect(conflictDialog.open, "the first save is refused").toBe(true);

    // The text stops parsing before the click, so the click's save is
    // refused before it builds a write.
    t.content = '{"type":"excalidraw",';
    await overwriteConflictedTab();
    expect({ writes: puts.length, unwritten: t.refusedUnwritten ?? false, file: file.text }).toEqual({
      writes: 1,
      unwritten: true,
      file: scene("theirs"),
    });

    t.content = scene("mine");
    await saveTab(t);
    expect(puts.at(-1)).toEqual({ token: "150", sha: null, body: scene("mine") });
    expect({ prompt: conflictDialog.open, file: file.text, ...held(t) }).toEqual({
      prompt: false,
      file: scene("mine"),
      content: scene("mine"),
      saved: scene("mine"),
      token: "151",
    });
  });

  test("a tab closed with the choice unanswered and reopened as it closed still writes under it", async () => {
    await refusedTab();
    failNextWrite = "network";
    await overwriteConflictedTab();
    // A forced close saves nothing, and the reopen replays the tab's buffer,
    // its saved text and the token the click adopted.
    await closeTab(layout.activePaneId, TAB, { force: true });
    expect(readTab(TAB), "the tab is closed").toBeUndefined();
    expect(reopenClosedTab()).toBe(true);
    const t = liveFileTabById(TAB)!;
    expect(held(t)).toEqual({ content: "loaded and mine", saved: "loaded", token: "150" });

    await saveTab(t);
    expect(puts.at(-1)).toEqual({ token: "150", sha: null, body: "loaded and mine" });
    expect({ writes: puts.length, prompt: conflictDialog.open, file: file.text, ...held(t) }).toEqual({
      writes: 3,
      prompt: false,
      file: "loaded and mine",
      content: "loaded and mine",
      saved: "loaded and mine",
      token: "151",
    });
  });

  test("a conflict answered to Overwrite's write ends the choice", async () => {
    const t = await refusedTab();
    // A third writer moves the file on before the click.
    Object.assign(file, { text: "theirs again", token: "160" });
    await overwriteConflictedTab();
    expect({ prompt: conflictDialog.open, current: conflictDialog.currentMtimeNs }).toEqual({
      prompt: true,
      current: "160",
    });

    // The prompt is left unanswered, so the tab keeps the token of the click
    // and its next save names the text it loaded again.
    dismissConflict();
    await saveTab(t);
    expect(puts.slice(1)).toEqual([
      { token: "150", sha: null, body: "loaded and mine" },
      { token: "150", sha: SHA_LOADED, body: "loaded and mine" },
    ]);
    expect({ prompt: conflictDialog.open, file: file.text, ...held(t) }).toEqual({
      prompt: true,
      file: "theirs again",
      content: "loaded and mine",
      saved: "loaded",
      token: "150",
    });
  });

  /// A refused tab with a save on the wire at Overwrite's click, and the
  /// write that follows that save held as well. Answers with how each of the
  /// two promises ends and with the two releases, the second of which
  /// resolves once the write that follows is on the wire.
  async function clickedOverAWireSave(t: FileTab): Promise<{
    ended: Promise<string[]>;
    releaseWireSave: () => void;
    followingWrite: Promise<() => void>;
  }> {
    const how = (run: Promise<void>): Promise<string> =>
      run.then(
        () => "settled",
        (e: Error) => `rejected: ${e.message}`,
      );
    const first = holdNextWrite();
    const wireSave = how(saveTab(t));
    const releaseWireSave = await first;
    const followingWrite = holdNextWrite();
    const click = how(overwriteConflictedTab());
    return { ended: Promise.all([wireSave, click]), releaseWireSave, followingWrite };
  }

  test("the refusal of a save on the wire at the click opens no prompt, nor does Overwrite's write when it meets no answer", async () => {
    const t = await refusedTab();
    const { ended, releaseWireSave, followingWrite } = await clickedOverAWireSave(t);
    releaseWireSave();
    const releaseFollowing = await followingWrite;
    failNextWrite = "network";
    releaseFollowing();

    // The failure reaches the caller of the save that was on the wire and
    // the click, whose save joined it: the click says it on the save line,
    // as it says a failure of its own write.
    expect(await ended).toEqual(["rejected: Failed to fetch", "settled"]);
    expect(puts.slice(1)).toEqual([
      { token: "100", sha: SHA_LOADED, body: "loaded and mine" },
      { token: "150", sha: null, body: "loaded and mine" },
    ]);
    expect({
      prompt: conflictDialog.open,
      promptTab: conflictDialog.tabId,
      said: t.saveError ?? null,
      file: file.text,
      ...held(t),
    }).toEqual({
      prompt: false,
      promptTab: null,
      said: "the save request failed (Failed to fetch)",
      file: "theirs",
      content: "loaded and mine",
      saved: "loaded",
      token: "150",
    });

    // The choice stands, so the save after it names no hash and is accepted.
    await saveTab(t);
    expect(puts.slice(3)).toEqual([{ token: "150", sha: null, body: "loaded and mine" }]);
    expect({ prompt: conflictDialog.open, file: file.text, ...held(t) }).toEqual({
      prompt: false,
      file: "loaded and mine",
      content: "loaded and mine",
      saved: "loaded and mine",
      token: "151",
    });
  });

  test("a conflict answered to the write that follows a save on the wire at the click opens the prompt and ends the choice", async () => {
    const t = await refusedTab();
    const { ended, releaseWireSave, followingWrite } = await clickedOverAWireSave(t);
    releaseWireSave();
    const releaseFollowing = await followingWrite;
    // A third writer moves the file on while Overwrite's write is on the wire.
    Object.assign(file, { text: "theirs again", token: "160" });
    releaseFollowing();

    expect(await ended).toEqual(["settled", "settled"]);
    expect(puts.slice(1)).toEqual([
      { token: "100", sha: SHA_LOADED, body: "loaded and mine" },
      { token: "150", sha: null, body: "loaded and mine" },
    ]);
    expect({
      prompt: conflictDialog.open,
      promptTab: conflictDialog.tabId,
      current: conflictDialog.currentMtimeNs,
      file: file.text,
      ...held(t),
    }).toEqual({
      prompt: true,
      promptTab: TAB,
      current: "160",
      file: "theirs again",
      content: "loaded and mine",
      saved: "loaded",
      token: "150",
    });

    // The prompt is left unanswered, so the next save names the text the tab
    // loaded again.
    dismissConflict();
    await saveTab(t);
    expect(puts.slice(3)).toEqual([{ token: "150", sha: SHA_LOADED, body: "loaded and mine" }]);
    expect({ prompt: conflictDialog.open, current: conflictDialog.currentMtimeNs, file: file.text }).toEqual({
      prompt: true,
      current: "160",
      file: "theirs again",
    });
  });

  test("a load ends the choice an unanswered Overwrite write left", async () => {
    await refusedTab();
    failNextWrite = "network";
    await overwriteConflictedTab();
    await reloadTabFromDisk(TAB);
    const t = readTab(TAB)!;
    expect(held(t)).toEqual({ content: "theirs", saved: "theirs", token: "150" });

    // Another writer replaces the text again and the token stays.
    file.text = "theirs again";
    t.content = "theirs and mine";
    await saveTab(t);
    expect(puts.at(-1)).toEqual({ token: "150", sha: sha256("theirs"), body: "theirs and mine" });
    expect({ prompt: conflictDialog.open, file: file.text, ...held(t) }).toEqual({
      prompt: true,
      file: "theirs again",
      content: "theirs and mine",
      saved: "theirs",
      token: "150",
    });
  });

  /// A refused tab that reloads with its prompt still open, and Overwrite
  /// clicked while the read is on the wire. Answers with the load and the
  /// function that lets the read be answered.
  async function clickedWhileLoading(): Promise<{ load: Promise<void>; release: () => void }> {
    await refusedTab();
    const onTheWire = holdNextRead();
    const load = reloadTabFromDisk(TAB);
    const release = await onTheWire;
    await overwriteConflictedTab();
    expect({ prompt: conflictDialog.open, loading: readTab(TAB)!.loading, writes: puts.length }).toEqual({
      prompt: false,
      loading: true,
      writes: 1,
    });
    return { load, release };
  }

  test("a load ends the choice of an Overwrite clicked while it ran", async () => {
    const { load, release } = await clickedWhileLoading();
    release();
    await load;
    const t = readTab(TAB)!;
    expect({ loading: t.loading, said: t.error, ...held(t) }).toEqual({
      loading: false,
      said: null,
      content: "theirs",
      saved: "theirs",
      token: "150",
    });

    // Another writer replaces the text again and the token stays.
    file.text = "theirs again";
    t.content = "theirs and mine";
    await saveTab(t);
    expect(puts.slice(1)).toEqual([{ token: "150", sha: sha256("theirs"), body: "theirs and mine" }]);
    expect({ prompt: conflictDialog.open, promptTab: conflictDialog.tabId, file: file.text, ...held(t) }).toEqual({
      prompt: true,
      promptTab: TAB,
      file: "theirs again",
      content: "theirs and mine",
      saved: "theirs",
      token: "150",
    });
  });

  test("a load that fails ends the choice of an Overwrite clicked while it ran", async () => {
    const { load, release } = await clickedWhileLoading();
    failNextRead = true;
    release();
    await load;
    const t = readTab(TAB)!;
    // The read installed nothing, so the tab keeps its text, the text it
    // loaded as its saved text and the token the click adopted; its editor
    // stays, and the status line says the reload failed.
    expect({ loading: t.loading, failed: t.error !== null, ...held(t) }).toEqual({
      loading: false,
      failed: false,
      content: "loaded and mine",
      saved: "loaded",
      token: "150",
    });

    // The choice ended with the load, so the save names the text the tab
    // loaded and is refused over the other writer's.
    t.content = "loaded and mine, typed after a failed load";
    await saveTab(t);
    expect(puts.slice(1)).toEqual([
      { token: "150", sha: SHA_LOADED, body: "loaded and mine, typed after a failed load" },
    ]);
    expect({ prompt: conflictDialog.open, promptTab: conflictDialog.tabId, file: file.text, ...held(t) }).toEqual({
      prompt: true,
      promptTab: TAB,
      file: "theirs",
      content: "loaded and mine, typed after a failed load",
      saved: "loaded",
      token: "150",
    });
  });
});
