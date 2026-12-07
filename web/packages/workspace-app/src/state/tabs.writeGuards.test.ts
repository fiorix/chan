// @vitest-environment jsdom
//
// The two guards a workspace window's classic write names, over the real
// request layer. Save here on a missing file creates only (`if_absent=1`),
// and the tab stays create-only until a write of it is taken, the person
// chooses Overwrite, or a load gives it the file's text. Every other write
// that holds a file token names the hash of the text it is based on
// (`base_sha256`, the saved text with its line ends as LF), so another
// program's write in the same tick of the file's time is refused, not
// replaced.
//
// The fetch answers as the files route's disk path judges a write: a body
// equal to the file is taken; then create-only refuses a file that is there;
// then a named base hash decides alone; then the file time. `older` is a
// server one release behind, which reads neither of the two fields and
// judges by the time alone.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import {
  conflictDialog,
  dismissConflict,
  overwriteConflictedTab,
  reloadConflictedTab,
  reloadTabFromDisk,
  saveMissingTabHere,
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

const TAB = "guard-tab";
const SIBLING = "guard-sibling";
const PATH = "notes/a.md";
const TYPED = "the edits only this tab holds";

function sha256(text: string): string {
  return createHash("sha256").update(text, "utf8").digest("hex");
}

/// The text a base hash names, as the server normalizes it.
function lf(text: string): string {
  return text.replaceAll("\r\n", "\n").replaceAll("\r", "\n");
}

type ServedFile = { text: string; token: string };
type Put = { token: string | null; base: string | null; ifAbsent: string | null; body: string };

let file: ServedFile | null = null;
let server: "durable" | "older" = "durable";
let puts: Put[] = [];
/// Run once after the next read is answered: another program acting between
/// a read and the write that follows it.
let afterRead: (() => void) | null = null;

function json(status: number, body: unknown): Response {
  return new Response(JSON.stringify(body), { status, headers: { "content-type": "application/json" } });
}

function refusal(): Response {
  return json(409, {
    error: "file changed on disk since it was read",
    code: "write_conflict",
    current_mtime: file === null ? null : 1,
    current_mtime_ns: file?.token ?? null,
    disk_conflicted: false,
  });
}

function read(stream: boolean): Response {
  if (file === null) return json(404, { error: `not found: ${PATH}` });
  if (!stream) return json(200, { path: PATH, content: file.text, mtime: 1, mtime_ns: file.token, writable: true });
  const frames = [
    { type: "meta", path: PATH, size: file.text.length, mtime: 1, mtime_ns: file.token, writable: true },
    { type: "chunk", content: file.text, bytes: file.text.length },
    { type: "done" },
  ];
  return new Response(frames.map((f) => JSON.stringify(f) + "\n").join(""), { status: 200 });
}

function write(put: Put): Response {
  if (file !== null && put.body === file.text) return json(200, { mtime: 1, mtime_ns: file.token });
  if (server === "durable") {
    if (file !== null && put.ifAbsent !== null) return refusal();
    if (put.base !== null) {
      if (file === null || sha256(lf(file.text)) !== put.base) return refusal();
      return take(put);
    }
  }
  if (put.token !== null && put.token !== (file?.token ?? null)) return refusal();
  return take(put);
}

function take(put: Put): Response {
  file = { text: put.body, token: String(Number(file?.token ?? "0") + 1) };
  return json(200, { mtime: 1, mtime_ns: file.token });
}

function serve(): void {
  vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
    const url = new URL(String(input), window.location.origin);
    if (!url.pathname.startsWith("/api/fs/")) return json(200, {});
    if ((init?.method ?? "GET") === "GET") {
      const answer = read(url.searchParams.get("stream") === "1");
      const then = afterRead;
      afterRead = null;
      then?.();
      return answer;
    }
    const put = {
      token: url.searchParams.get("expected_mtime_ns"),
      base: url.searchParams.get("base_sha256"),
      ifAbsent: url.searchParams.get("if_absent"),
      body: String(init?.body ?? ""),
    };
    puts.push(put);
    return write(put);
  });
}

/// A tab whose file was found gone, holding text the file never had.
function missingTab(over: Partial<FileTab> = {}): FileTab {
  return fileTab({
    id: TAB,
    path: PATH,
    mode: "source",
    content: TYPED,
    saved: "old",
    savedMtime: 1,
    savedMtimeNs: "100",
    fileMissing: { path: PATH, fragment: null },
    ...over,
  });
}

/// A tab in the layout that has read the file.
async function loadedTab(id = TAB, others: FileTab[] = []): Promise<FileTab> {
  resetLayout([fileTab({ id, path: PATH, mode: "source", content: "", saved: "", savedMtime: null }), ...others]);
  await reloadTabFromDisk(id);
  return readTab(id)!;
}

function prompt() {
  return { open: conflictDialog.open, tab: conflictDialog.tabId, current: conflictDialog.currentMtimeNs };
}

beforeEach(() => {
  file = null;
  server = "durable";
  puts = [];
  afterRead = null;
  window.history.replaceState(null, "", "/?t=token&w=w-ws");
  vi.stubGlobal("crypto", webcrypto);
  serve();
});

afterEach(() => {
  dismissConflict();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
  window.history.replaceState(null, "", "/");
});

describe("Save here on a missing file creates only", () => {
  test("it names if_absent and creates the file where none is", async () => {
    resetLayout([missingTab()]);
    await saveMissingTabHere(TAB);

    const t = readTab(TAB)!;
    expect(puts).toEqual([{ token: null, base: null, ifAbsent: "1", body: TYPED }]);
    expect({ file: file?.text, missing: t.fileMissing, saved: t.saved, prompt: conflictDialog.open }).toEqual({
      file: TYPED,
      missing: null,
      saved: TYPED,
      prompt: false,
    });
  });

  test("a file that took the name between its read and its write is met as the write conflict, not replaced", async () => {
    resetLayout([missingTab()]);
    afterRead = () => (file = { text: "theirs", token: "300" });
    await saveMissingTabHere(TAB);

    const t = readTab(TAB)!;
    expect({ file: file?.text, prompt: prompt(), content: t.content, missing: t.fileMissing, puts }).toEqual({
      file: "theirs",
      prompt: { open: true, tab: TAB, current: "300" },
      content: TYPED,
      missing: null,
      puts: [{ token: null, base: null, ifAbsent: "1", body: TYPED }],
    });
  });

  test("over a file that is back at its read, it is met as the write conflict where the tab holds no token", async () => {
    file = { text: "theirs", token: "300" };
    resetLayout([missingTab({ savedMtime: null, savedMtimeNs: null })]);
    await saveMissingTabHere(TAB);

    expect({ file: file?.text, prompt: prompt(), content: readTab(TAB)!.content, puts }).toEqual({
      file: "theirs",
      prompt: { open: true, tab: TAB, current: "300" },
      content: TYPED,
      puts: [{ token: null, base: null, ifAbsent: "1", body: TYPED }],
    });
  });

  test("the tab's later saves stay create-only until the person chooses, and Overwrite then writes over the file", async () => {
    resetLayout([missingTab()]);
    afterRead = () => (file = { text: "theirs", token: "300" });
    await saveMissingTabHere(TAB);
    dismissConflict();

    const t = readTab(TAB)!;
    t.content = `${TYPED}!`;
    await saveTab(t);
    expect({ put: puts.at(-1), file: file?.text, prompt: prompt() }).toEqual({
      put: { token: null, base: null, ifAbsent: "1", body: `${TYPED}!` },
      file: "theirs",
      prompt: { open: true, tab: TAB, current: "300" },
    });

    await overwriteConflictedTab();
    expect({ put: puts.at(-1), file: file?.text, prompt: conflictDialog.open }).toEqual({
      put: { token: "300", base: null, ifAbsent: null, body: `${TYPED}!` },
      file: `${TYPED}!`,
      prompt: false,
    });
  });

  // A guard: create-only ends where the tab takes the file's text.
  test("Reload after the refusal takes the file's text, and the next save names its token and base, not create-only", async () => {
    resetLayout([missingTab()]);
    afterRead = () => (file = { text: "theirs", token: "300" });
    await saveMissingTabHere(TAB);
    await reloadConflictedTab();

    const t = readTab(TAB)!;
    expect({ content: t.content, token: t.savedMtimeNs }).toEqual({ content: "theirs", token: "300" });
    t.content = "theirs and mine";
    await saveTab(t);
    expect({ put: puts.at(-1), file: file?.text }).toEqual({
      put: { token: "300", base: sha256("theirs"), ifAbsent: null, body: "theirs and mine" },
      file: "theirs and mine",
    });
  });

  // Guards: a server one release behind reads no `if_absent`, so Save here
  // does what it did before, the read before the write included.
  test.each([
    ["where no file is, the file is created", null, TYPED],
    ["a file that took the name between the read and the write is replaced", { text: "theirs", token: "300" }, TYPED],
  ] as const)("against a server one release behind, %s, as before", async (_what, appears, after) => {
    server = "older";
    resetLayout([missingTab()]);
    if (appears) afterRead = () => (file = { ...appears });
    await saveMissingTabHere(TAB);

    expect({ puts, file: file?.text }).toEqual({
      puts: [{ token: null, base: null, ifAbsent: "1", body: TYPED }],
      file: after,
    });
  });
});

describe("a workspace write names the hash of the text it is based on", () => {
  test("another program's write in the same tick of the file's time is refused, not replaced", async () => {
    file = { text: "loaded", token: "100" };
    const t = await loadedTab();
    file.text = "theirs";
    t.content = "loaded and mine";
    await saveTab(t);

    expect({ file: file.text, prompt: prompt(), content: readTab(TAB)!.content, puts }).toEqual({
      file: "theirs",
      prompt: { open: true, tab: TAB, current: "100" },
      content: "loaded and mine",
      puts: [{ token: "100", base: sha256("loaded"), ifAbsent: null, body: "loaded and mine" }],
    });
  });

  test.each([
    ["CRLF", "one\r\ntwo\r\n"],
    ["a lone CR", "one\rtwo\r"],
  ])("the hash is of the saved text with its line ends as LF, as the server hashes the file: %s", async (_ends, text) => {
    file = { text, token: "100" };
    const t = await loadedTab();
    t.content = `${text}three`;
    await saveTab(t);

    expect(puts).toEqual([{ token: "100", base: sha256("one\ntwo\n"), ifAbsent: null, body: `${text}three` }]);
    expect(file.text).toBe(`${text}three`);
  });

  test("a tab another tab's save mirrored into is taken under its older token, its saved text being the file's", async () => {
    file = { text: "loaded", token: "100" };
    resetLayout([
      fileTab({ id: TAB, path: PATH, mode: "source", content: "", saved: "", savedMtime: null }),
      fileTab({ id: SIBLING, path: PATH, mode: "source", content: "", saved: "", savedMtime: null }),
    ]);
    await reloadTabFromDisk(TAB);
    await reloadTabFromDisk(SIBLING);
    const t = readTab(TAB)!;
    t.content = "loaded and mine";
    await saveTab(t);
    const sibling = readTab(SIBLING)!;
    expect({ saved: sibling.saved, token: sibling.savedMtimeNs }).toEqual({ saved: "loaded and mine", token: "100" });

    sibling.content = "loaded and mine, and the sibling's";
    await saveTab(sibling);
    expect({ file: file.text, prompt: conflictDialog.open, put: puts.at(-1) }).toEqual({
      file: "loaded and mine, and the sibling's",
      prompt: false,
      put: { token: "100", base: sha256("loaded and mine"), ifAbsent: null, body: "loaded and mine, and the sibling's" },
    });
  });

  // Guards: each of these names no hash, with or without the change.
  test("Overwrite's write names the refusal's token and no hash", async () => {
    file = { text: "loaded", token: "100" };
    const t = await loadedTab();
    file = { text: "theirs", token: "150" };
    t.content = "loaded and mine";
    await saveTab(t);
    await overwriteConflictedTab();

    expect(puts.at(-1)).toEqual({ token: "150", base: null, ifAbsent: null, body: "loaded and mine" });
    expect(file.text).toBe("loaded and mine");
  });

  test("a tab that holds no file token names no hash", async () => {
    resetLayout([fileTab({ id: TAB, path: PATH, mode: "source", content: "new", saved: "", savedMtime: null })]);
    await saveTab(readTab(TAB)!);
    expect(puts).toEqual([{ token: null, base: null, ifAbsent: null, body: "new" }]);
  });

  test("a drawing names no hash", async () => {
    const scene = (label: string): string => JSON.stringify({ type: "excalidraw", elements: [], label });
    file = { text: scene("loaded"), token: "100" };
    resetLayout([fileTab({ id: TAB, path: "boards/a.excalidraw", fileKind: "text", mode: "source", content: "", saved: "", savedMtime: null })]);
    await reloadTabFromDisk(TAB);
    const t = readTab(TAB)!;
    t.content = scene("mine");
    await saveTab(t);
    expect(puts).toEqual([{ token: "100", base: null, ifAbsent: null, body: scene("mine") }]);
  });

  test("against a server one release behind, the write is judged by its file time, as before", async () => {
    server = "older";
    file = { text: "loaded", token: "100" };
    const t = await loadedTab();
    file.text = "theirs";
    t.content = "loaded and mine";
    await saveTab(t);

    expect(puts).toEqual([{ token: "100", base: sha256("loaded"), ifAbsent: null, body: "loaded and mine" }]);
    expect({ file: file.text, prompt: conflictDialog.open }).toEqual({ file: "loaded and mine", prompt: false });
  });
});
