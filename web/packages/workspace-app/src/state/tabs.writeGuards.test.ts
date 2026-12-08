// @vitest-environment jsdom
//
// The two guards a workspace window's classic write names, over the real
// request layer. Save here on a missing file creates only (`if_absent=1`)
// where the file is gone, and where its read finds a file the tab holds no
// token for it writes nothing and asks; any other classic write that holds
// no token (a close's save, Cmd+S, autosave, Overwrite of a refusal that
// names no file time), missing or not, creates only too. The tab stays
// create-only through a held or failed Save here, through Hybrid Nav,
// through a rename (and a rename back) and through any answer that names no
// file time, until the tab takes a token for the file (a write of it taken,
// a load, a resolution's adoption), a session's 503 write_unflushed names the
// version it holds the tab's text at, or the person chooses Overwrite of a
// refusal that names one. Every other write that holds a file token names
// the hash of the text it is based on (`base_sha256`, the saved text with
// its line ends as LF), so another program's write in the same tick of the
// file's time is refused, not replaced, and so does a write that holds a
// live session's version and no file time, which does not create only. A
// save's answer is the tab's only while the tab is at the path the save
// wrote. A resolution of a session's disk conflict the server refuses asks
// again with what a fresh read of the path names.
//
// The fetch answers as the files route's disk path judges a write: a body
// equal to the file is taken; then create-only refuses a file that is there,
// and a write that names a session's version or object and nothing of the
// file (no time, no base hash) is create-only there, since no session takes
// it; then a named base hash decides alone; then the file time. `older` is a
// server one release behind, which reads neither of the two fields and
// judges by the time alone.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import { api } from "../api/client";
import { ApiError } from "../api/errors";
import {
  beginMissingFileReopen,
  cancelPaneMode,
  clearMovedTabMissing,
  clearRecentlyClosedTabsForTest,
  closeTab,
  commitPaneMode,
  conflictDialog,
  dismissConflict,
  enterPaneMode,
  isDirty,
  openInPane,
  overwriteConflictedTab,
  paneMode,
  reloadConflictedTab,
  rekeyTabsForRename,
  reloadTabFromDisk,
  reopenClosedTab,
  saveMissingTabHere,
  saveTab,
  saveTabEdits,
  scheduleMissingFileCheck,
  type FileTab,
  type LeafNode,
  forceReloadFromDisk,
} from "./tabs.svelte";
import { setNotifyHandler } from "./notify.svelte";
import { confirmState, resolveConfirm } from "./confirm.svelte";
import { fileTab, readTab, resetLayout } from "../__tests__/tabs";

// Node's WebCrypto and hash, typed here: the package declares no types for
// Node's modules.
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
/// The path of every write, in order.
let paths: string[] = [];
/// Run once after the next read is answered: another program acting between
/// a read and the write that follows it.
let afterRead: (() => void) | null = null;
/// Run once after the next write is judged: another program acting between
/// a write's refusal and the read that follows it.
let afterPut: (() => void) | null = null;
/// The next write fails at the network, as a dropped connection does.
let failNextPut = false;
/// The server's live session on the path holds a disk conflict, which its
/// refusals say.
let conflictedOnServer = false;
/// Reads and taken writes answer with no file time, so the tab gets no
/// token to name the file by.
let tokenless = false;
/// A live session holds the path at this version of this object, and the
/// file time it holds (null where it holds none: one an edit took after its
/// file was removed, or one built again from a record, never written since).
/// Its reads and refusals name the version and that time, and it judges a
/// write as chan-server's session path does. `file` stands for its text,
/// with its line ends LF as every text enters a session, unless `text`
/// holds text it took and could not write to the file.
/// `conflict` is a file the session holds as a disk conflict: its reads say
/// so, and it refuses every write, naming that file's time.
let session: { version: number; epoch: string; token: string | null; text?: string; conflict?: ServedFile } | null = null;
/// A regular file another program put at the path of a session that holds
/// no file time, which the watcher has not folded into the session yet
/// (`fold`): the session's text is still `file`'s.
let unfolded: ServedFile | null = null;
/// The next resolution is refused with this status, as chan-server answers
/// one while the workspace's editors are frozen (503).
let resolveRefusal: number | null = null;
/// Every request, in order: `read`, `write`, `resolve <action>`.
let requests: string[] = [];
/// The live session takes the next write it lets through and cannot write
/// the file: it holds the write's text at the next version and answers 503
/// `write_unflushed` naming that version and its object, and the file keeps
/// its text.
let unflushedNextPut = false;
/// The authority version every write names, in order (null where none).
let versions: (string | null)[] = [];
/// The session object every write names, in order (null where none).
let epochs: (string | null)[] = [];
/// What every delete asks of the file (`if_empty`), in order (null where it
/// asks nothing).
let deletes: (string | null)[] = [];
/// Another program writes `fill` into the empty file the next delete has
/// moved aside, and puts `taker` at its name meanwhile.
let whileAside: { fill: string; taker: ServedFile } | null = null;
/// The file a delete kept beside its name, at `BESIDE`, where it kept one.
let beside: ServedFile | null = null;
/// A close of the workspace's editors is under way (a removal's or a
/// turn-off's hold, a reset, an import, a stop).
let frozen = false;
const BESIDE = "notes/a copy.md";

function json(status: number, body: unknown): Response {
  return new Response(JSON.stringify(body), { status, headers: { "content-type": "application/json" } });
}

function refusal(): Response {
  return json(409, {
    error: "file changed on disk since it was read",
    code: "write_conflict",
    current_mtime: file === null ? null : 1,
    current_mtime_ns: file?.token ?? null,
    disk_conflicted: conflictedOnServer,
  });
}

/// The text the live session holds: what it took and could not write, or
/// the file's text with its line ends LF.
function heldText(held: NonNullable<typeof session>): string | null {
  return held.text ?? (file === null ? null : lf(file.text));
}

function read(stream: boolean): Response {
  if (file === null) return json(404, { error: `not found: ${PATH}` });
  const mtimeNs = tokenless ? null : session !== null ? session.token : file.token;
  const mtime = mtimeNs === null ? null : 1;
  const authority = session === null ? {} : { authority_version: session.version, authority_epoch: session.epoch };
  const content = session === null ? file.text : heldText(session) ?? file.text;
  // A live session in conflict with the disk says so on its reads.
  const conflicted = conflictedOnServer || session?.conflict !== undefined;
  const fields = { mtime, mtime_ns: mtimeNs, writable: true, disk_conflicted: conflicted, ...authority };
  if (!stream) return json(200, { path: PATH, content, ...fields });
  const frames = [
    { type: "meta", path: PATH, size: content.length, ...fields },
    { type: "chunk", content, bytes: content.length },
    { type: "done" },
  ];
  return new Response(frames.map((f) => JSON.stringify(f) + "\n").join(""), { status: 200 });
}

/// A write the live session takes, in chan-server's order. The body enters
/// with its line ends LF, as every text enters a session, so a body that
/// spells the session's lines with CRLF is its text, and one taken is
/// written with LF line ends. A body equal to its text is taken;
/// create-only is the conflict, since a session holds the path; a named
/// base hash needs a version and then decides; another object's id is the
/// conflict; a write that names no version misses its precondition, and
/// one that names another version is the conflict. Then
/// the file time: a session that holds one asks a write for it, and a
/// session that holds none has none for a write to name, so a write that
/// names a time is the conflict, one that names this object is judged by its
/// version alone, and one that names no object misses its precondition, as
/// its version could be another object's. A write that names no file time
/// and passes all of that, to a session that holds none, is held against
/// what the route found at the path, under the path's lock, whatever else it
/// names (its version alone, a base hash, the session's own text): a regular
/// file another program put there that the session has not met yet
/// (`unfolded`) refuses it as the disk's conflict, naming that file's time
/// and the session's version and object, and the session takes nothing. A
/// write taken is flushed, so the answer names the file's new time, which
/// the session holds from then on; one whose flush fails (`unflushedNextPut`)
/// is held at the next version and answered 503 `write_unflushed`. A session
/// in conflict with the disk refuses every write first, an equal one too.
function sessionWrite(put: Put, version: string | null, epoch: string | null): Response {
  const held = session!;
  const answer = () => json(200, {
    mtime: held.token === null ? null : 1,
    mtime_ns: held.token,
    authority_version: held.version,
    authority_epoch: held.epoch,
  });
  const diskConflict = (on: ServedFile) => json(409, {
    error: "file changed on disk since it was read",
    code: "write_conflict",
    current_mtime: 1,
    current_mtime_ns: on.token,
    current_authority_version: held.version,
    current_authority_epoch: held.epoch,
    disk_conflicted: true,
  });
  if (held.conflict !== undefined) return diskConflict(held.conflict);
  const text = heldText(held);
  const body = lf(put.body);
  // The file the route found at the path for a write that names no file
  // time, where the session holds none: a write the session's own checks
  // let through is refused over it.
  const unmet = held.token === null && put.token === null ? unfolded : null;
  // Where the session holds a file time or the write names one, chan-server
  // takes an equal or a base-hash write over such a file and its flush then
  // meets the file: not modeled here, so a test that sends one fails loudly
  // instead of meeting a made-up answer.
  if (unfolded !== null && unmet === null && put.ifAbsent === null && (put.base !== null || body === text || held.token !== null)) {
    throw new Error("the fake does not model this write over a file the session has not met");
  }
  if (text !== null && body === text) return unmet === null ? answer() : diskConflict(unmet);
  const refuse = (status = 409) => json(status, {
    error: "file changed on disk since it was read",
    code: "write_conflict",
    current_mtime: held.token === null ? null : 1,
    current_mtime_ns: held.token,
    current_authority_version: held.version,
    current_authority_epoch: held.epoch,
    disk_conflicted: false,
  });
  if (put.ifAbsent !== null) return refuse();
  if (put.base !== null) {
    if (version === null) return refuse(428);
    if (text === null || sha256(lf(text)) !== put.base) return refuse();
  } else {
    if (epoch !== null && epoch !== held.epoch) return refuse();
    if (version === null) return refuse(428);
    if (Number(version) !== held.version) return refuse();
    if (held.token === null) {
      if (put.token !== null) return refuse();
      if (epoch === null) return refuse(428);
    } else {
      if (put.token === null) return refuse(428);
      if (put.token !== held.token) return refuse();
    }
  }
  if (unmet !== null) return diskConflict(unmet);
  held.version += 1;
  if (unflushedNextPut) {
    unflushedNextPut = false;
    held.text = body;
    return json(503, {
      error: "doc session accepted the write but the disk flush failed; retry",
      code: "write_unflushed",
      authority_version: held.version,
      authority_epoch: held.epoch,
    });
  }
  file = { text: body, token: String(Number(file?.token ?? "0") + 1) };
  held.token = file.token;
  delete held.text;
  return answer();
}

/// A write no live session takes. `version` and `epoch` are the session's
/// version and object it names, and `timed` whether it names a file time.
/// One that names a version or an object and nothing of the file (no time,
/// no base hash) creates only, as chan-server judges it: nothing it names
/// says which file it would replace, so a file there refuses it with that
/// file's time and no session's version, and with no file it is written.
function write(put: Put, version: string | null = null, epoch: string | null = null, timed = put.token !== null): Response {
  if (file !== null && put.body === file.text) return json(200, { mtime: 1, mtime_ns: file.token });
  if (server === "durable") {
    const namesOnlyASession = (version !== null || epoch !== null) && !timed && put.base === null;
    if (file !== null && (put.ifAbsent !== null || namesOnlyASession)) return refusal();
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
  return tokenless ? json(200, { mtime: null, mtime_ns: null }) : json(200, { mtime: 1, mtime_ns: file.token });
}

/// The resolve route of a live session's disk conflict, as chan-server
/// answers it. No session holds the path: 404. Refused while the editors are
/// frozen (`resolveRefusal`). Overwrite resolves only a conflict the session
/// holds, and is otherwise refused (409), as it is for a file the session has
/// not met yet; it writes the session's text over that file. Reload is not
/// modeled. The answer is the session's read after it.
function resolve(action: string): Response {
  const held = session;
  if (held === null) return json(404, { error: "path has no live document or scene session" });
  if (resolveRefusal !== null) {
    const status = resolveRefusal;
    resolveRefusal = null;
    return json(status, { error: "the workspace is closing or being reset, so the resolution was not applied; retry once it is open" });
  }
  if (action !== "overwrite") throw new Error(`the fake does not model a resolution's ${action}`);
  if (held.conflict === undefined) return json(409, { error: "document session conflict could not be resolved" });
  const text = heldText(held) ?? "";
  file = { text, token: String(Number(held.conflict.token) + 1) };
  held.token = file.token;
  delete held.conflict;
  delete held.text;
  return read(false);
}

/// The watcher tells the session of the file another program put at its
/// path: the session holds it as a disk conflict, since its text differs.
function fold(): void {
  session!.conflict = unfolded!;
  unfolded = null;
}

function serve(): void {
  vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
    const url = new URL(String(input), window.location.origin);
    if (url.pathname === "/api/session-conflicts/resolve") {
      const { action } = JSON.parse(String(init?.body ?? "{}")) as { action: string };
      requests.push(`resolve ${action}`);
      return resolve(action);
    }
    if (!url.pathname.startsWith("/api/fs/")) return json(200, {});
    requests.push((init?.method ?? "GET") === "GET" ? "read" : init?.method === "DELETE" ? "delete" : "write");
    if ((init?.method ?? "GET") === "GET") {
      const answer = read(url.searchParams.get("stream") === "1");
      const then = afterRead;
      afterRead = null;
      then?.();
      return answer;
    }
    if (init?.method === "DELETE") {
      // The files route's delete. One that asks for an empty file removes a
      // regular file of size 0 only, keeps any other (409 file_not_empty),
      // and finds a missing one gone (404). It judges the file after moving
      // it aside, so one filled meanwhile goes back to its name, or, where
      // another file took the name, is kept beside it under the first free
      // `<stem> copy<ext>` name, which the refusal names (`kept_as`). A
      // live session that holds empty text writes it first, so the file is
      // judged by the text the session writes; one that holds text keeps
      // the file. While the editors are frozen it removes nothing and
      // answers 503 with Retry-After, the file kept. A server one release
      // behind reads no such ask and deletes the file whatever it holds.
      const ifEmpty = url.searchParams.get("if_empty");
      deletes.push(ifEmpty);
      if (ifEmpty !== null && server !== "older" && session !== null) {
        if (session.text === "") {
          file = { text: "", token: String(Number(file?.token ?? "0") + 1) };
          session.token = file.token;
          delete session.text;
        }
        if ((session.text ?? file?.text ?? "") !== "") {
          return json(409, { error: "the file is not empty, so it was kept", code: "file_not_empty" });
        }
      }
      if (ifEmpty !== null && server !== "older" && frozen) {
        return new Response(JSON.stringify({
          error: "the workspace is closing or being reset, so the delete was not applied; retry once it is open",
        }), { status: 503, headers: { "content-type": "application/json", "retry-after": "1" } });
      }
      if (file === null) return json(404, { error: `io error: not found: ${PATH}` });
      if (ifEmpty !== null && server !== "older" && file.text !== "") {
        return json(409, { error: "the file is not empty, so it was kept", code: "file_not_empty" });
      }
      if (ifEmpty !== null && server !== "older" && whileAside !== null) {
        beside = { text: whileAside.fill, token: String(Number(file.token) + 1) };
        file = whileAside.taker;
        whileAside = null;
        return json(409, {
          error: `the file is not empty, so it was kept, as ${BESIDE}: another file took its name`,
          code: "file_not_empty",
          kept_as: BESIDE,
        });
      }
      file = null;
      return new Response(null, { status: 204 });
    }
    const put = {
      token: url.searchParams.get("expected_mtime_ns"),
      base: url.searchParams.get("base_sha256"),
      ifAbsent: url.searchParams.get("if_absent"),
      body: String(init?.body ?? ""),
    };
    puts.push(put);
    paths.push(url.pathname);
    versions.push(url.searchParams.get("authority_version"));
    epochs.push(url.searchParams.get("authority_epoch"));
    if (failNextPut) {
      failNextPut = false;
      throw new TypeError("network error");
    }
    const version = url.searchParams.get("authority_version");
    const epoch = url.searchParams.get("authority_epoch");
    const timed = put.token !== null || url.searchParams.get("expected_mtime") !== null;
    const answer = session !== null ? sessionWrite(put, version, epoch) : write(put, version, epoch, timed);
    const then = afterPut;
    afterPut = null;
    then?.();
    return answer;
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

/// The question open for the tab, with what it names of a session.
function question() {
  return { ...prompt(), version: conflictDialog.currentAuthorityVersion, epoch: conflictDialog.currentAuthorityEpoch,
    disk: conflictDialog.diskConflicted };
}

beforeEach(() => {
  file = null;
  server = "durable";
  puts = [];
  paths = [];
  afterRead = null;
  afterPut = null;
  failNextPut = false;
  conflictedOnServer = false;
  tokenless = false;
  session = null;
  unflushedNextPut = false;
  unfolded = null;
  resolveRefusal = null;
  requests = [];
  versions = [];
  epochs = [];
  deletes = [];
  whileAside = null;
  beside = null;
  frozen = false;
  window.history.replaceState(null, "", "/?t=token&w=w-ws");
  vi.stubGlobal("crypto", webcrypto);
  serve();
});

afterEach(() => {
  cancelPaneMode();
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

  test("over a file that is back at its read where the tab holds no token, it writes nothing and meets that file as the write conflict, from the read's answer", async () => {
    file = { text: "theirs", token: "300" };
    resetLayout([missingTab({ savedMtime: null, savedMtimeNs: null })]);
    await saveMissingTabHere(TAB);

    expect({ file: file?.text, prompt: prompt(), content: readTab(TAB)!.content, missing: readTab(TAB)!.fileMissing, puts }).toEqual({
      file: "theirs",
      prompt: { open: true, tab: TAB, current: "300" },
      content: TYPED,
      missing: null,
      puts: [],
    });
  });

  test("against a server one release behind too, a file Save here's read finds where the tab holds no token is met as the write conflict, not replaced", async () => {
    server = "older";
    file = { text: "theirs", token: "300" };
    resetLayout([missingTab({ savedMtime: null, savedMtimeNs: null })]);
    await saveMissingTabHere(TAB);

    expect({ file: file?.text, prompt: prompt(), puts }).toEqual({
      file: "theirs",
      prompt: { open: true, tab: TAB, current: "300" },
      puts: [],
    });
  });

  test("over a file that is back at its read where the tab holds a token, it saves as any save does, naming the token and the base, and a file that holds the tab's base text takes it", async () => {
    file = { text: "old", token: "300" };
    resetLayout([missingTab()]);
    await saveMissingTabHere(TAB);

    expect({ file: file?.text, prompt: conflictDialog.open, missing: readTab(TAB)!.fileMissing, puts }).toEqual({
      file: TYPED,
      prompt: false,
      missing: null,
      puts: [{ token: "100", base: sha256("old"), ifAbsent: null, body: TYPED }],
    });
  });

  test("a Save here the gate holds keeps the tab create-only: once its saves go through, a file that took the name meanwhile is met as the write conflict, not replaced", async () => {
    resetLayout([missingTab({ savedMtime: null, savedMtimeNs: null, unresolvedLivePush: true })]);
    await saveMissingTabHere(TAB);
    const held = { puts: puts.length, missing: readTab(TAB)!.fileMissing !== null };
    // The push the gate held the save for is answered, and another program
    // puts a file at the path.
    readTab(TAB)!.unresolvedLivePush = false;
    file = { text: "theirs", token: "300" };
    await saveTab(readTab(TAB)!);

    expect({ held, file: file?.text, prompt: prompt(), put: puts.at(-1) }).toEqual({
      held: { puts: 0, missing: true },
      file: "theirs",
      prompt: { open: true, tab: TAB, current: "300" },
      put: { token: null, base: null, ifAbsent: "1", body: TYPED },
    });
  });

  // A guard: the gate keeps the version a held Save here's tab names, and the
  // write it holds still creates only, as a tab that names no version does.
  test.each([
    ["the file still gone: the write creates it", null, { file: TYPED, missing: false, prompt: { open: false, tab: null, current: null } }],
    ["a file that took the name meanwhile: it is met as the write conflict, not replaced", { text: "theirs", token: "300" },
      { file: "theirs", missing: false, prompt: { open: true, tab: TAB, current: "300" } }],
  ] as const)("a Save here the gate holds over a tab that names a live session's version and no file time, once its saves go through, creates only, with %s", async (_with, then, met) => {
    resetLayout([missingTab({ savedMtime: null, savedMtimeNs: null, authorityVersion: 3, authorityEpoch: "object-1",
      unresolvedLivePush: true })]);
    await saveMissingTabHere(TAB);
    const held = { puts: puts.length, missing: readTab(TAB)!.fileMissing !== null, version: readTab(TAB)!.authorityVersion };
    readTab(TAB)!.unresolvedLivePush = false;
    file = then === null ? null : { ...then };
    await saveTab(readTab(TAB)!);
    const t = readTab(TAB)!;

    expect({ held, put: puts.at(-1), file: file?.text ?? null, missing: t.fileMissing !== null, prompt: prompt() }).toEqual({
      held: { puts: 0, missing: true, version: 3 },
      put: { token: null, base: null, ifAbsent: "1", body: TYPED },
      ...met,
    });
  });

  // A guard: a write whose outcome is not known leaves create-only standing.
  test("a Save here whose write fails at the network keeps the tab create-only", async () => {
    resetLayout([missingTab()]);
    failNextPut = true;
    await saveMissingTabHere(TAB);
    file = { text: "theirs", token: "300" };
    await saveTab(readTab(TAB)!);

    expect({ file: file?.text, prompt: prompt(), puts }).toEqual({
      file: "theirs",
      prompt: { open: true, tab: TAB, current: "300" },
      puts: [
        { token: null, base: null, ifAbsent: "1", body: TYPED },
        { token: null, base: null, ifAbsent: "1", body: TYPED },
      ],
    });
  });

  // The renamed file is the one the tab still holds no token for, so the
  // rename carries create-only with the tab.
  test.each([
    ["away", [[PATH, "notes/theirs.md"]], "notes/theirs.md"],
    ["away and back", [[PATH, "notes/b.md"], ["notes/b.md", PATH]], PATH],
  ] as const)("a rename %s of the file met as the write conflict carries create-only: the tab's next save meets that file as the write conflict, not replaced", async (_how, renames, to) => {
    resetLayout([missingTab()]);
    afterRead = () => (file = { text: "theirs", token: "300" });
    await saveMissingTabHere(TAB);
    dismissConflict();
    for (const [from, next] of renames) rekeyTabsForRename(from, next);
    const t = readTab(TAB)!;
    t.content = `${TYPED} and more`;
    await saveTab(t);

    expect({ path: readTab(TAB)!.path, put: puts.at(-1), file: file?.text, prompt: prompt() }).toEqual({
      path: to,
      put: { token: null, base: null, ifAbsent: "1", body: `${TYPED} and more` },
      file: "theirs",
      prompt: { open: true, tab: TAB, current: "300" },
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

  test("Overwrite ends create-only at the click: its write meets yet another program's write, and the tab's next save names the token it chose, not create-only", async () => {
    resetLayout([missingTab()]);
    afterRead = () => (file = { text: "theirs", token: "300" });
    await saveMissingTabHere(TAB);
    file = { text: "theirs again", token: "301" };
    await overwriteConflictedTab();
    const met = { put: puts.at(-1), prompt: prompt() };
    dismissConflict();
    await saveTab(readTab(TAB)!);

    expect({ met, next: puts.at(-1), file: file?.text }).toEqual({
      met: { put: { token: "300", base: null, ifAbsent: null, body: TYPED }, prompt: { open: true, tab: TAB, current: "301" } },
      next: { token: "300", base: sha256("old"), ifAbsent: null, body: TYPED },
      file: "theirs again",
    });
  });

  test("a resolution's Reload after a refusal the server's disk conflict answered takes the file's text and token, and the next save names them, not create-only", async () => {
    resetLayout([missingTab()]);
    conflictedOnServer = true;
    afterRead = () => (file = { text: "theirs", token: "300" });
    await saveMissingTabHere(TAB);
    const asked = { ...prompt(), disk: conflictDialog.diskConflicted };
    conflictedOnServer = false;
    vi.spyOn(api, "resolveSessionConflict").mockResolvedValue({ path: PATH, content: "theirs", mtime: 1, mtime_ns: "300",
      disk_conflicted: false, writable: true });
    await reloadConflictedTab();
    const t = readTab(TAB)!;
    t.content = "theirs and mine";
    await saveTab(t);

    expect({ asked, put: puts.at(-1), file: file?.text }).toEqual({
      asked: { open: true, tab: TAB, current: "300", disk: true },
      put: { token: "300", base: sha256("theirs"), ifAbsent: null, body: "theirs and mine" },
      file: "theirs and mine",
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

  test("a rename away and back keeps create-only: the tab's next save meets the file as the write conflict, not replaced", async () => {
    resetLayout([missingTab()]);
    failNextPut = true;
    await saveMissingTabHere(TAB);
    // The write landed; only its answer was lost.
    file = { text: TYPED, token: "1" };
    rekeyTabsForRename(PATH, "notes/b.md");
    rekeyTabsForRename("notes/b.md", PATH);
    const t = readTab(TAB)!;
    t.content = `${TYPED}!`;
    await saveTab(t);

    expect({ put: puts.at(-1), prompt: prompt(), file: file?.text }).toEqual({
      put: { token: null, base: null, ifAbsent: "1", body: `${TYPED}!` },
      prompt: { open: true, tab: TAB, current: "1" },
      file: TYPED,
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

describe("create-only ends only where the tab takes a token for the file", () => {
  test("a resolution's Reload whose answer names no file time (the file went) leaves the tab create-only: a file that then takes the name is met as the write conflict, not replaced", async () => {
    resetLayout([missingTab()]);
    conflictedOnServer = true;
    afterRead = () => (file = { text: "theirs", token: "300" });
    await saveMissingTabHere(TAB);
    conflictedOnServer = false;
    vi.spyOn(api, "resolveSessionConflict").mockResolvedValue({ path: PATH, content: "server unflushed", mtime: null,
      mtime_ns: null, disk_conflicted: false, writable: true });
    await reloadConflictedTab();
    file = { text: "brand new external file", token: "500" };
    const t = readTab(TAB)!;
    t.content = "server unflushed and mine";
    await saveTab(t);

    expect({ put: puts.at(-1), file: file?.text, prompt: prompt() }).toEqual({
      put: { token: null, base: null, ifAbsent: "1", body: "server unflushed and mine" },
      file: "brand new external file",
      prompt: { open: true, tab: TAB, current: "500" },
    });
  });

  test("a load whose read names no file time leaves the tab create-only", async () => {
    resetLayout([missingTab()]);
    failNextPut = true;
    await saveMissingTabHere(TAB);
    file = { text: "theirs", token: "300" };
    tokenless = true;
    // Reload from disk, which asks first since the tab's text may be its
    // only copy, answered yes.
    const reloading = forceReloadFromDisk(TAB);
    await vi.waitFor(() => expect(confirmState.open).toBe(true));
    resolveConfirm(true);
    await reloading;
    tokenless = false;
    const loaded = { content: readTab(TAB)!.content, token: readTab(TAB)!.savedMtimeNs ?? null };
    file = { text: "theirs again", token: "301" };
    const t = readTab(TAB)!;
    t.content = "theirs and mine";
    await saveTab(t);

    expect({ loaded, put: puts.at(-1), file: file?.text, prompt: prompt() }).toEqual({
      loaded: { content: "theirs", token: null },
      put: { token: null, base: null, ifAbsent: "1", body: "theirs and mine" },
      file: "theirs again",
      prompt: { open: true, tab: TAB, current: "301" },
    });
  });

  test("a Save here whose taken write answers with no file time leaves the tab create-only", async () => {
    resetLayout([missingTab()]);
    tokenless = true;
    await saveMissingTabHere(TAB);
    tokenless = false;
    file = { text: "theirs", token: "300" };
    const t = readTab(TAB)!;
    t.content = `${TYPED} and more`;
    await saveTab(t);

    expect({ put: puts.at(-1), file: file?.text, prompt: prompt() }).toEqual({
      put: { token: null, base: null, ifAbsent: "1", body: `${TYPED} and more` },
      file: "theirs",
      prompt: { open: true, tab: TAB, current: "300" },
    });
  });

  test("Overwrite of a refusal that names no file time creates only and leaves the tab create-only: neither the file there at the click nor one that then takes the name is replaced", async () => {
    file = { text: "theirs", token: "300" };
    tokenless = true;
    resetLayout([missingTab({ savedMtime: null, savedMtimeNs: null })]);
    await saveMissingTabHere(TAB);
    const asked = prompt();
    await overwriteConflictedTab();
    tokenless = false;
    file = { text: "brand new external file", token: "500" };
    const t = readTab(TAB)!;
    t.content = `${TYPED}!`;
    await saveTab(t);

    expect({ asked, puts, file: file?.text, prompt: prompt() }).toEqual({
      asked: { open: true, tab: TAB, current: null },
      puts: [
        { token: null, base: null, ifAbsent: "1", body: TYPED },
        { token: null, base: null, ifAbsent: "1", body: `${TYPED}!` },
      ],
      file: "brand new external file",
      prompt: { open: true, tab: TAB, current: "500" },
    });
  });

  test("a re-open by a pick whose read names no file time leaves the tab create-only on the picked file", async () => {
    resetLayout([missingTab({ saved: TYPED, savedMtime: null, savedMtimeNs: null, createOnly: true })]);
    file = { text: "picked", token: "300" };
    tokenless = true;
    beginMissingFileReopen(TAB, "open", true);
    await openInPane("pane-test", "moved/a.md");
    tokenless = false;
    file = { text: "picked, changed since", token: "301" };
    const t = readTab(TAB)!;
    const reopened = { path: t.path, content: t.content, token: t.savedMtimeNs ?? null };
    t.content = "picked and mine";
    await saveTab(t);

    expect({ reopened, put: puts.at(-1), file: file?.text, prompt: prompt() }).toEqual({
      reopened: { path: "moved/a.md", content: "picked", token: null },
      put: { token: null, base: null, ifAbsent: "1", body: "picked and mine" },
      file: "picked, changed since",
      prompt: { open: true, tab: TAB, current: "301" },
    });
  });
});

describe("a tab that holds a token for its file beside create-only", () => {
  test("its save names the token and the base, as any save does, and no create only: the file that holds its base text takes the write, and create-only ends with the token that write gives", async () => {
    file = { text: "loaded", token: "100" };
    resetLayout([fileTab({ id: TAB, path: PATH, mode: "source", content: "loaded and mine", saved: "loaded", savedMtime: 1,
      savedMtimeNs: "100", createOnly: true })]);
    await saveTab(readTab(TAB)!);

    const t = readTab(TAB)!;
    expect({ puts, file: file?.text, prompt: conflictDialog.open, unsaved: isDirty(t), createOnly: t.createOnly === true,
      token: t.savedMtimeNs ?? null }).toEqual({
      puts: [{ token: "100", base: sha256("loaded"), ifAbsent: null, body: "loaded and mine" }],
      file: "loaded and mine",
      prompt: false,
      unsaved: false,
      createOnly: false,
      token: "101",
    });
  });

  // How a tab comes to hold both: a Save here the gate holds keeps the tokens
  // a later session judges the held push by.
  test.each([
    ["a file back at the path that holds the tab's base text takes the write", { text: "old", token: "300" },
      { file: TYPED, missing: false, prompt: { open: false, tab: null, current: null } }],
    ["another program's file at the path is met as the write conflict, not replaced", { text: "theirs", token: "300" },
      { file: "theirs", prompt: { open: true, tab: TAB, current: "300" } }],
    ["the file still gone leaves the tab missing it, with its text and nothing asked", null,
      { file: null, missing: true, prompt: { open: false, tab: null, current: null } }],
  ] as const)("a Save here the gate holds over a tab that holds a file token, once its saves go through, names the token and the base and no create only: %s", async (_how, then, met) => {
    resetLayout([missingTab({ unresolvedLivePush: true })]);
    await saveMissingTabHere(TAB);
    const held = { puts: puts.length, token: readTab(TAB)!.savedMtimeNs ?? null, createOnly: readTab(TAB)!.createOnly === true };
    readTab(TAB)!.unresolvedLivePush = false;
    file = then === null ? null : { ...then };
    await saveTab(readTab(TAB)!);
    const t = readTab(TAB)!;

    expect({ held, put: puts.at(-1), file: file?.text ?? null, missing: t.fileMissing !== null, prompt: prompt(),
      content: t.content }).toMatchObject({
      held: { puts: 0, token: "100", createOnly: true },
      put: { token: "100", base: sha256("old"), ifAbsent: null, body: TYPED },
      ...met,
      content: TYPED,
    });
  });

  test("the file still gone, then Save here again, which the gate holds no more: its write names nothing of a file, creates only, and creates it", async () => {
    resetLayout([missingTab({ unresolvedLivePush: true })]);
    await saveMissingTabHere(TAB);
    readTab(TAB)!.unresolvedLivePush = false;
    await saveTab(readTab(TAB)!);
    await saveMissingTabHere(TAB);

    expect({ puts, file: file?.text ?? null, missing: readTab(TAB)!.fileMissing !== null, prompt: conflictDialog.open }).toEqual({
      puts: [
        { token: "100", base: sha256("old"), ifAbsent: null, body: TYPED },
        { token: null, base: null, ifAbsent: "1", body: TYPED },
      ],
      file: TYPED,
      missing: false,
      prompt: false,
    });
  });
});

describe("Overwrite of a refusal for a file that was gone creates only", () => {
  /// A tab that read the file, whose save is refused while the file is gone;
  /// another program puts a file at the path before the page reads it to
  /// confirm the file is gone, so the prompt asks over a refusal that names
  /// no time, of a file the tab has never read.
  async function refusedWhileGone(): Promise<{ open: boolean; tab: string | null; current: string | null }> {
    file = { text: "old", token: "100" };
    resetLayout([fileTab({ id: TAB, path: PATH, mode: "source", content: TYPED, saved: "old", savedMtime: 1, savedMtimeNs: "100" })]);
    file = null;
    afterPut = () => (file = { text: "theirs", token: "300" });
    await saveTab(readTab(TAB)!);
    return prompt();
  }

  test("the file another program put there is met as a new conflict, not replaced, and Overwrite of that one writes over it", async () => {
    const asked = await refusedWhileGone();
    await overwriteConflictedTab();
    const met = { put: puts.at(-1), file: file?.text, prompt: prompt() };
    await overwriteConflictedTab();

    expect({ asked, met, chosen: puts.at(-1), file: file?.text }).toEqual({
      asked: { open: true, tab: TAB, current: null },
      met: { put: { token: null, base: null, ifAbsent: "1", body: TYPED }, file: "theirs", prompt: { open: true, tab: TAB,
        current: "300" } },
      chosen: { token: "300", base: null, ifAbsent: null, body: TYPED },
      file: TYPED,
    });
  });

  test("where the file is gone again at the click, the write creates it", async () => {
    const asked = await refusedWhileGone();
    file = null;
    await overwriteConflictedTab();

    expect({ asked, put: puts.at(-1), file: (file as ServedFile | null)?.text, prompt: prompt() }).toEqual({
      asked: { open: true, tab: TAB, current: null },
      put: { token: null, base: null, ifAbsent: "1", body: TYPED },
      file: TYPED,
      prompt: { open: false, tab: null, current: null },
    });
  });
});

describe("a write of a missing tab that holds no token creates only, whatever asks for it", () => {
  test("a close's save before it asks meets a file that came back as the write conflict, not replaced, and the tab stays", async () => {
    file = { text: "theirs", token: "300" };
    resetLayout([missingTab({ savedMtime: null, savedMtimeNs: null })]);
    await closeTab("pane-test", TAB);

    expect({ puts, file: file?.text, prompt: prompt(), content: readTab(TAB)?.content ?? null }).toEqual({
      puts: [{ token: null, base: null, ifAbsent: "1", body: TYPED }],
      file: "theirs",
      prompt: { open: true, tab: TAB, current: "300" },
      content: TYPED,
    });
  });

  test("Cmd+S meets a file that came back as the write conflict, and the tab's later saves stay create-only", async () => {
    file = { text: "theirs", token: "300" };
    resetLayout([missingTab({ savedMtime: null, savedMtimeNs: null })]);
    const saved = await saveTabEdits(readTab(TAB)!);
    dismissConflict();
    const t = readTab(TAB)!;
    t.content = `${TYPED}!`;
    await saveTab(t);

    expect({ saved, puts, file: file?.text, prompt: prompt() }).toEqual({
      saved: false,
      puts: [
        { token: null, base: null, ifAbsent: "1", body: TYPED },
        { token: null, base: null, ifAbsent: "1", body: `${TYPED}!` },
      ],
      file: "theirs",
      prompt: { open: true, tab: TAB, current: "300" },
    });
  });

  // A guard: where the file is still gone, the close's save creates it and
  // the tab closes.
  test("a close's save where the file is still gone creates it, create-only, and the tab closes", async () => {
    resetLayout([missingTab({ savedMtime: null, savedMtimeNs: null })]);
    await closeTab("pane-test", TAB);

    expect({ puts, file: file?.text, open: readTab(TAB) !== undefined }).toEqual({
      puts: [{ token: null, base: null, ifAbsent: "1", body: TYPED }],
      file: TYPED,
      open: false,
    });
  });
});

// Each path below leaves a tab that is no longer missing, holds no token for
// the file and was never set create-only. Its next write never read the file
// it would replace, so it creates only, and another program's file is met as
// the write conflict.
describe("a classic write that holds no token creates only, missing or not", () => {
  /// Another tab on the file, clean, that lost its token with the file.
  function missingSibling(): FileTab {
    return fileTab({ id: SIBLING, path: PATH, mode: "source", content: "old", saved: "old", savedMtime: null,
      savedMtimeNs: null, fileMissing: { path: PATH, fragment: null } });
  }

  test.each([
    ["Save here", () => saveMissingTabHere(TAB)],
    ["a close's save", () => closeTab("pane-test", TAB)],
  ] as const)("a missing sibling of the file the tab's %s writes keeps its own text, unsaved: its next save meets the file another program wrote as the write conflict, not replaced", async (_how, save) => {
    resetLayout([missingTab({ savedMtime: null, savedMtimeNs: null }), missingSibling()]);
    await save();
    const sibling = readTab(SIBLING)!;
    const mirrored = { content: sibling.content, missing: sibling.fileMissing, token: sibling.savedMtimeNs ?? null,
      unsaved: sibling.unresolvedLiveSave === true };
    file = { text: "theirs", token: "300" };
    sibling.content = `${TYPED}, and the sibling's`;
    await saveTab(sibling);

    expect({ mirrored, put: puts.at(-1), file: file?.text, prompt: prompt() }).toEqual({
      mirrored: { content: "old", missing: null, token: null, unsaved: true },
      put: { token: null, base: null, ifAbsent: "1", body: `${TYPED}, and the sibling's` },
      file: "theirs",
      prompt: { open: true, tab: SIBLING, current: "300" },
    });
  });

  test("a tab never set create-only whose write created the file and was answered with no file time, then a read of a live session's text with its version and no file time: the write marked the tab create-only, so its next save creates only still, which that session refuses, and the tab asks", async () => {
    resetLayout([fileTab({ id: TAB, path: PATH, mode: "source", content: TYPED, saved: "", savedMtime: null, savedMtimeNs: null })]);
    tokenless = true;
    await saveTab(readTab(TAB)!);
    tokenless = false;
    const created = { put: puts.at(-1), file: file?.text ?? null, createOnly: readTab(TAB)!.createOnly === true };
    // A live session holds the path with no file time, and the tab reads it.
    session = { version: 3, epoch: "object-1", token: null };
    await reloadTabFromDisk(TAB);
    const t = readTab(TAB)!;
    const read = { version: t.authorityVersion ?? null, token: t.savedMtimeNs ?? null };
    t.content = `${TYPED}!`;
    await saveTab(t);

    expect({ created, read, put: puts.at(-1), prompt: conflictDialog.open, file: file?.text }).toEqual({
      created: { put: { token: null, base: null, ifAbsent: "1", body: TYPED }, file: TYPED, createOnly: true },
      read: { version: 3, token: null },
      put: { token: null, base: null, ifAbsent: "1", body: `${TYPED}!` },
      prompt: true,
      file: TYPED,
    });
  });

  test("a missing tab a move takes out of its missing state (the rename, then the clear of that state): its save meets the file at the new path as the write conflict, not replaced", async () => {
    resetLayout([missingTab({ savedMtime: null, savedMtimeNs: null })]);
    rekeyTabsForRename(PATH, "notes/b.md");
    clearMovedTabMissing(TAB);
    const t = readTab(TAB)!;
    const moved = { path: t.path, missing: t.fileMissing, token: t.savedMtimeNs ?? null };
    file = { text: "theirs", token: "300" };
    await saveTab(t);

    expect({ moved, path: paths.at(-1), put: puts.at(-1), file: file?.text, prompt: prompt() }).toEqual({
      moved: { path: "notes/b.md", missing: null, token: null },
      path: "/api/fs/notes/b.md",
      put: { token: null, base: null, ifAbsent: "1", body: TYPED },
      file: "theirs",
      prompt: { open: true, tab: TAB, current: "300" },
    });
  });

  test("a dirty missing tab whose missing check finds the file back: its save meets that file as the write conflict, not replaced", async () => {
    file = { text: "theirs", token: "300" };
    resetLayout([missingTab({ savedMtime: null, savedMtimeNs: null })]);
    scheduleMissingFileCheck(TAB, PATH);
    await vi.waitFor(() => expect(readTab(TAB)!.fileMissing).toBeNull());
    await saveTab(readTab(TAB)!);

    expect({ put: puts.at(-1), file: file?.text, prompt: prompt() }).toEqual({
      put: { token: null, base: null, ifAbsent: "1", body: TYPED },
      file: "theirs",
      prompt: { open: true, tab: TAB, current: "300" },
    });
  });

  test("a tab that held a token, after a resolution's Reload whose answer names no file time (the file went): a file that then takes the name is met as the write conflict, not replaced", async () => {
    file = { text: "loaded", token: "100" };
    const t = await loadedTab();
    conflictedOnServer = true;
    file = { text: "theirs", token: "150" };
    t.content = "loaded and mine";
    await saveTab(t);
    const asked = { ...prompt(), disk: conflictDialog.diskConflicted };
    conflictedOnServer = false;
    file = null;
    vi.spyOn(api, "resolveSessionConflict").mockResolvedValue({ path: PATH, content: "server unflushed", mtime: null,
      mtime_ns: null, disk_conflicted: false, writable: true });
    await reloadConflictedTab();
    // The answer met no file: the tab keeps its own text, token and base,
    // missing its file and unsaved, and takes nothing of the answer's.
    const after = readTab(TAB)!;
    const reloaded = { content: after.content, token: after.savedMtimeNs ?? null, missing: after.fileMissing !== null,
      unsaved: isDirty(after) };
    file = { text: "brand new external file", token: "500" };
    after.content = "loaded and mine, again";
    await saveTab(after);

    expect({ asked, reloaded, put: puts.at(-1), file: file?.text, prompt: prompt() }).toEqual({
      asked: { open: true, tab: TAB, current: "150", disk: true },
      reloaded: { content: "loaded and mine", token: "100", missing: true, unsaved: true },
      put: { token: "100", base: sha256("loaded"), ifAbsent: null, body: "loaded and mine, again" },
      file: "brand new external file",
      prompt: { open: true, tab: TAB, current: "500" },
    });
  });

  test("a tab that held a token, after an Overwrite whose taken write answers with no file time: a later write of another program is met as the write conflict, not replaced", async () => {
    file = { text: "loaded", token: "100" };
    const t = await loadedTab();
    file = { text: "theirs", token: "150" };
    t.content = "loaded and mine";
    await saveTab(t);
    tokenless = true;
    await overwriteConflictedTab();
    tokenless = false;
    const overwritten = { file: file?.text, token: readTab(TAB)!.savedMtimeNs ?? null };
    file = { text: "brand new external file", token: "500" };
    const after = readTab(TAB)!;
    after.content = "loaded and mine, again";
    await saveTab(after);

    expect({ overwritten, put: puts.at(-1), file: file?.text, prompt: prompt() }).toEqual({
      overwritten: { file: "loaded and mine", token: null },
      put: { token: null, base: null, ifAbsent: "1", body: "loaded and mine, again" },
      file: "brand new external file",
      prompt: { open: true, tab: TAB, current: "500" },
    });
  });

  test("a clean missing tab, not create-only, re-opened by a pick whose read names no file time: its save meets the picked file's later text as the write conflict, not replaced", async () => {
    resetLayout([missingTab({ saved: TYPED, savedMtime: null, savedMtimeNs: null })]);
    file = { text: "picked", token: "300" };
    tokenless = true;
    beginMissingFileReopen(TAB, "open", true);
    await openInPane("pane-test", "moved/a.md");
    tokenless = false;
    file = { text: "picked, changed since", token: "301" };
    const t = readTab(TAB)!;
    const reopened = { path: t.path, content: t.content, token: t.savedMtimeNs ?? null };
    t.content = "picked and mine";
    await saveTab(t);

    expect({ reopened, put: puts.at(-1), file: file?.text, prompt: prompt() }).toEqual({
      reopened: { path: "moved/a.md", content: "picked", token: null },
      put: { token: null, base: null, ifAbsent: "1", body: "picked and mine" },
      file: "picked, changed since",
      prompt: { open: true, tab: TAB, current: "301" },
    });
  });
});

describe("create-only through Hybrid Nav goes with the base the committed tab names", () => {
  function shownCopy(): FileTab {
    const node = paneMode.draft!.nodes["pane-test"] as LeafNode;
    return node.tabs.find((t) => t.id === TAB) as FileTab;
  }

  test("text typed in the mode, then a Reload: the Reload gives the tab the file's text and token, so the committed tab names that token, not create-only, and its save writes the file's text with nothing asked", async () => {
    file = { text: "theirs", token: "300" };
    resetLayout([missingTab({ savedMtime: null, savedMtimeNs: null })]);
    await saveMissingTabHere(TAB);
    dismissConflict();
    enterPaneMode();
    shownCopy().content = `${TYPED} and typed in nav`;
    await reloadTabFromDisk(TAB);
    commitPaneMode();
    const t = readTab(TAB)!;
    const committed = { content: t.content, token: t.savedMtimeNs ?? null };
    await saveTab(t);

    expect({ committed, put: puts.at(-1), file: file?.text, prompt: prompt() }).toEqual({
      committed: { content: "theirs", token: "300" },
      put: { token: "300", base: sha256("theirs"), ifAbsent: null, body: "theirs" },
      file: "theirs",
      prompt: { open: false, tab: null, current: null },
    });
  });

  // A classic write runs during the mode as it does outside it: the save
  // creates the file, create only, and the tab takes that write's token, which
  // ends create-only on the tab the commit keeps.
  test("a save of the tab asked for during the mode writes then, create only, and creates the file: the committed tab names the token that write gave it, and its next write names that token", async () => {
    resetLayout([missingTab()]);
    failNextPut = true;
    await saveMissingTabHere(TAB);
    enterPaneMode();
    const before = puts.length;
    await saveTab(readTab(TAB)!);
    const during = puts.length - before;
    const created = puts.at(-1);
    commitPaneMode();
    const t = readTab(TAB)!;
    t.content = `${TYPED}!`;
    await saveTab(t);

    expect({ during, created, put: puts.at(-1), prompt: conflictDialog.open, file: file?.text }).toEqual({
      during: 1,
      created: { token: null, base: null, ifAbsent: "1", body: TYPED },
      put: { token: "1", base: sha256(TYPED), ifAbsent: null, body: `${TYPED}!` },
      prompt: false,
      file: `${TYPED}!`,
    });
  });

  // Guards: the committed tab is the tab a load or a rename wrote during the
  // mode. Where a load gave it a token, create-only ended with it; where a
  // rename moved it, it is on the new path, create-only still.
  test("a load during the mode gives the tab the file's text and token, nothing typed: the committed tab names its token, not create-only", async () => {
    file = { text: "theirs", token: "300" };
    resetLayout([missingTab({ savedMtime: null, savedMtimeNs: null })]);
    await saveMissingTabHere(TAB);
    dismissConflict();
    enterPaneMode();
    await reloadTabFromDisk(TAB);
    commitPaneMode();
    const t = readTab(TAB)!;
    t.content = "theirs and mine";
    await saveTab(t);

    expect({ put: puts.at(-1), prompt: conflictDialog.open, file: file?.text }).toEqual({
      put: { token: "300", base: sha256("theirs"), ifAbsent: null, body: "theirs and mine" },
      prompt: false,
      file: "theirs and mine",
    });
  });

  test("a rename during the mode: the committed tab is on the file's new path, create-only, and its save meets that file as the write conflict", async () => {
    resetLayout([missingTab()]);
    afterRead = () => (file = { text: "theirs", token: "300" });
    await saveMissingTabHere(TAB);
    dismissConflict();
    enterPaneMode();
    rekeyTabsForRename(PATH, "notes/b.md");
    commitPaneMode();
    const t = readTab(TAB)!;
    const committed = { path: t.path, token: t.savedMtimeNs ?? null };
    t.content = `${TYPED}!`;
    await saveTab(t);

    expect({ committed, path: paths.at(-1), put: puts.at(-1), file: file?.text, prompt: prompt() }).toEqual({
      committed: { path: "notes/b.md", token: null },
      path: "/api/fs/notes/b.md",
      put: { token: null, base: null, ifAbsent: "1", body: `${TYPED}!` },
      file: "theirs",
      prompt: { open: true, tab: TAB, current: "300" },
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

  test("a tab that holds no file token names no hash, and creates only", async () => {
    resetLayout([fileTab({ id: TAB, path: PATH, mode: "source", content: "new", saved: "", savedMtime: null })]);
    await saveTab(readTab(TAB)!);
    expect(puts).toEqual([{ token: null, base: null, ifAbsent: "1", body: "new" }]);
    expect(file?.text).toBe("new");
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

describe("a save's answer for the path its tab left while it saved", () => {
  const MOVED = "notes/b.md";
  /// The server's files by path, which a rename moves.
  const disk = new Map<string, ServedFile>();
  let notes: string[] = [];
  /// Where the next write waits: before the server judges it, or once the
  /// server took it, before its answer reaches the page.
  let hold: { at: "judge" | "answer"; arrived: () => void; released: Promise<void> } | null = null;
  /// A live session at the path takes the next write and cannot write the
  /// file: the answer is 503 `write_unflushed`, and the file keeps its text.
  let unflushed = false;

  /// Hold the next write at `at`. Resolves once it waits there, with the
  /// function that lets it go on.
  function holdNextWrite(at: "judge" | "answer"): Promise<() => void> {
    return new Promise((waiting) => {
      let release = (): void => {};
      const released = new Promise<void>((resolve) => (release = resolve));
      hold = { at, arrived: () => waiting(release), released };
    });
  }

  /// Files moves `from` to `to`: the server's rename, then the page's.
  function rename(from: string, to: string): void {
    disk.set(to, disk.get(from)!);
    disk.delete(from);
    rekeyTabsForRename(from, to);
  }

  beforeEach(() => {
    disk.clear();
    disk.set(PATH, { text: "loaded", token: "100" });
    notes = [];
    hold = null;
    unflushed = false;
    setNotifyHandler((msg) => notes.push(msg));
    // A write is judged as `write` judges one, against the file at its own
    // path.
    vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
      const url = new URL(String(input), window.location.origin);
      if (!url.pathname.startsWith("/api/fs/")) return json(200, {});
      const path = decodeURIComponent(url.pathname.slice("/api/fs/".length));
      file = disk.get(path) ?? null;
      if ((init?.method ?? "GET") === "GET") return read(url.searchParams.get("stream") === "1");
      const put = {
        token: url.searchParams.get("expected_mtime_ns"),
        base: url.searchParams.get("base_sha256"),
        ifAbsent: url.searchParams.get("if_absent"),
        body: String(init?.body ?? ""),
      };
      puts.push(put);
      paths.push(url.pathname);
      const waiting = hold;
      hold = null;
      if (waiting?.at === "judge") {
        waiting.arrived();
        await waiting.released;
      }
      file = disk.get(path) ?? null;
      const answer = unflushed
        ? json(503, { error: "doc session accepted the write but the disk flush failed; retry", code: "write_unflushed",
          authority_version: 9, authority_epoch: "object-1" })
        : write(put, url.searchParams.get("authority_version"), url.searchParams.get("authority_epoch"),
          put.token !== null || url.searchParams.get("expected_mtime") !== null);
      unflushed = false;
      if (file !== null) disk.set(path, file);
      if (waiting?.at === "answer") {
        waiting.arrived();
        await waiting.released;
      }
      return answer;
    });
  });

  afterEach(() => {
    setNotifyHandler(() => {});
  });

  test.each([
    ["the server judges it after the rename, over the tab's base text another program put at the old path", "judge"],
    ["the server took it before the rename, and its answer arrives after", "answer"],
  ] as const)("a rename while a save is on the wire, where %s: the tab keeps its text and mark, reads unsaved and says where the save went, and its next save writes the text at its new path", async (_when, at) => {
    resetLayout([fileTab({ id: TAB, path: PATH, mode: "source", content: "loaded and mine", saved: "loaded", savedMtime: 1,
      savedMtimeNs: "100", unresolvedLiveSave: true })]);
    const waiting = holdNextWrite(at);
    const saving = saveTab(readTab(TAB)!);
    const release = await waiting;
    rename(PATH, MOVED);
    if (at === "judge") disk.set(PATH, { text: "loaded", token: "700" });
    release();
    await saving;
    const t = readTab(TAB)!;
    const answered = { path: t.path, content: t.content, saved: t.saved, token: t.savedMtimeNs ?? null,
      mark: t.unresolvedLiveSave === true, unsaved: isDirty(t) };
    await saveTab(t);

    expect({ answered, notes, paths, moved: disk.get(MOVED)?.text, after: isDirty(readTab(TAB)!) }).toEqual({
      answered: { path: MOVED, content: "loaded and mine", saved: "loaded", token: "100", mark: true, unsaved: true },
      notes: [`The save went to ${PATH}, which the tab left for ${MOVED} while it saved. The tab keeps its text, unsaved at ${MOVED}.`],
      paths: [`/api/fs/${PATH}`, `/api/fs/${MOVED}`],
      moved: "loaded and mine",
      after: false,
    });
  });

  test.each([
    ["the server took it before the rename", false],
    ["a live session at the old path took it before the rename and could not write the file (503 write_unflushed)", true],
  ] as const)("an Overwrite's write answered after a rename moved its tab, where %s: the choice ends with the answer, so the tab's next save names its base at its new path, and the file there is met as the write conflict, not replaced", async (_when, unflushedAtOldPath) => {
    resetLayout([fileTab({ id: TAB, path: PATH, mode: "source", content: "loaded and mine", saved: "loaded", savedMtime: 1,
      savedMtimeNs: "100" })]);
    disk.set(PATH, { text: "theirs", token: "150" });
    await saveTab(readTab(TAB)!);
    const asked = prompt();
    unflushed = unflushedAtOldPath;
    const waiting = holdNextWrite("answer");
    const choosing = overwriteConflictedTab();
    const release = await waiting;
    rename(PATH, MOVED);
    release();
    await choosing;
    const t = readTab(TAB)!;
    const answered = { path: t.path, saved: t.saved, token: t.savedMtimeNs ?? null };
    t.content = "loaded and mine, again";
    await saveTab(t);

    expect({ asked, answered, put: puts.at(-1), path: paths.at(-1), prompt: prompt(), moved: disk.get(MOVED)?.text })
      .toEqual({
        asked: { open: true, tab: TAB, current: "150" },
        answered: { path: MOVED, saved: "loaded", token: "150" },
        put: { token: "150", base: sha256("loaded"), ifAbsent: null, body: "loaded and mine, again" },
        path: `/api/fs/${MOVED}`,
        prompt: { open: true, tab: TAB, current: unflushedAtOldPath ? "150" : "151" },
        moved: unflushedAtOldPath ? "theirs" : "loaded and mine",
      });
  });
});

describe("an Overwrite whose write a live session took and could not write to the file", () => {
  /// A tab that read the file through a live session that holds its time,
  /// whose save another writer's text refused, and whose Overwrite the
  /// session took at the next version and could not write (503
  /// `write_unflushed`): the file keeps the other writer's text.
  async function overwriteUnflushed() {
    file = { text: "loaded", token: "100" };
    session = { version: 3, epoch: "object-1", token: "100" };
    await loadedTab();
    file = { text: "theirs", token: "150" };
    session = { version: 4, epoch: "object-1", token: "150" };
    readTab(TAB)!.content = "mine";
    await saveTab(readTab(TAB)!);
    const asked = prompt();
    unflushedNextPut = true;
    await overwriteConflictedTab();
    const t = readTab(TAB)!;
    return { asked, unflushed: { put: puts.at(-1), saved: t.saved, version: t.authorityVersion, unsaved: isDirty(t),
      file: file.text } };
  }
  const UNFLUSHED = {
    asked: { open: true, tab: TAB, current: "150" },
    unflushed: { put: { token: "150", base: null, ifAbsent: null, body: "mine" }, saved: "mine", version: 5, unsaved: true,
      file: "theirs" },
  };

  test("the session gone since, another program's write in the same tick of the file's time is met as the write conflict, not replaced: the choice ends with the answer, and the next save names the hash of the text the session took, with its version", async () => {
    const { asked, unflushed } = await overwriteUnflushed();
    session = null;
    file = { text: "same-tick-theirs", token: "150" };
    readTab(TAB)!.content = "mine2";
    await saveTab(readTab(TAB)!);

    expect({ asked, unflushed, put: puts.at(-1), version: versions.at(-1), file: file.text, prompt: prompt() }).toEqual({
      ...UNFLUSHED,
      put: { token: "150", base: sha256("mine"), ifAbsent: null, body: "mine2" },
      version: "5",
      file: "same-tick-theirs",
      prompt: { open: true, tab: TAB, current: "150" },
    });
  });

  test("the session still holding that text, the next save names it as its base and lands", async () => {
    const { asked, unflushed } = await overwriteUnflushed();
    readTab(TAB)!.content = "mine2";
    await saveTab(readTab(TAB)!);

    expect({ asked, unflushed, put: puts.at(-1), file: file?.text, prompt: prompt(), unsaved: isDirty(readTab(TAB)!) })
      .toEqual({
        ...UNFLUSHED,
        put: { token: "150", base: sha256("mine"), ifAbsent: null, body: "mine2" },
        file: "mine2",
        prompt: { open: false, tab: null, current: null },
        unsaved: false,
      });
  });
});

describe("Overwrite of a refusal by a live session that names its version and no file time", () => {
  const CLOSED = { open: false, tab: null, current: null };

  /// A tab that never read the file, holding typed text, saves into a live
  /// session that holds the path with no file time: the save creates only,
  /// and the session refuses it, naming its version and object.
  async function refusedBySession() {
    file = { text: "server", token: "100" };
    session = { version: 3, epoch: "object-1", token: null };
    resetLayout([fileTab({ id: TAB, path: PATH, mode: "source", content: TYPED, saved: "", savedMtime: null })]);
    await saveTab(readTab(TAB)!);
    return { ...prompt(), version: conflictDialog.currentAuthorityVersion };
  }

  test("a tab that holds no token saves into a session that holds the path with no file time: the refusal's Overwrite names that version and object, creates only no longer, and lands, and the next save lands with the time it took", async () => {
    const refused = await refusedBySession();
    await overwriteConflictedTab();
    const t = readTab(TAB)!;
    const landed = { after: prompt(), file: file?.text, saved: t.saved, token: t.savedMtimeNs, dirty: isDirty(t) };
    t.content = `${TYPED}!`;
    await saveTab(t);
    expect({ refused, landed, ifAbsent: puts.map((p) => p.ifAbsent), versions, epochs, next: prompt(),
      file: file?.text, dirty: isDirty(readTab(TAB)!) }).toEqual({
      refused: { open: true, tab: TAB, current: null, version: 3 },
      landed: { after: CLOSED, file: TYPED, saved: TYPED, token: "101", dirty: false },
      ifAbsent: ["1", null, null], versions: [null, "3", "4"], epochs: [null, "object-1", "object-1"],
      next: CLOSED, file: `${TYPED}!`, dirty: false,
    });
  });

  test("the session gone before the Overwrite's write lands, and another program's file at the path: that write, naming the session's version and object and nothing of the file, is refused as the write conflict with that file's time, so the file is kept and the tab asks again with its text", async () => {
    const refused = await refusedBySession();
    session = null;
    file = { text: "theirs", token: "300" };
    await overwriteConflictedTab();
    const t = readTab(TAB)!;

    expect({ refused, ifAbsent: puts.map((p) => p.ifAbsent), versions, epochs, sent: { token: puts.at(-1)!.token,
      base: puts.at(-1)!.base }, asked: { ...prompt(), version: conflictDialog.currentAuthorityVersion,
      epoch: conflictDialog.currentAuthorityEpoch, disk: conflictDialog.diskConflicted }, file: file.text,
      content: t.content, unsaved: isDirty(t) }).toEqual({
      refused: { open: true, tab: TAB, current: null, version: 3 },
      ifAbsent: ["1", null], versions: [null, "3"], epochs: [null, "object-1"], sent: { token: null, base: null },
      asked: { open: true, tab: TAB, current: "300", version: null, epoch: null, disk: false },
      file: "theirs", content: TYPED, unsaved: true,
    });
  });

  test("the session gone before the Overwrite's write lands, and no file at the path: that write is written, as the session's own flush would have written it", async () => {
    await refusedBySession();
    session = null;
    file = null;
    await overwriteConflictedTab();
    const t = readTab(TAB)!;

    expect({ put: puts.at(-1), version: versions.at(-1), file: (file as ServedFile | null)?.text, asked: prompt(),
      saved: t.saved, unsaved: isDirty(t) }).toEqual({
      put: { token: null, base: null, ifAbsent: null, body: TYPED }, version: "3", file: TYPED, asked: CLOSED,
      saved: TYPED, unsaved: false,
    });
  });

  test("the session took the Overwrite's write and could not write the file (503 write_unflushed): the next save names the hash of that text with the version the answer named, not create-only, and the session that holds it takes it", async () => {
    await refusedBySession();
    unflushedNextPut = true;
    await overwriteConflictedTab();
    const t = readTab(TAB)!;
    const unflushed = { saved: t.saved, version: t.authorityVersion, unsaved: isDirty(t), file: file?.text };
    t.content = `${TYPED}!`;
    await saveTab(t);

    expect({ unflushed, put: puts.at(-1), version: versions.at(-1), asked: prompt(), file: file?.text,
      unsaved: isDirty(readTab(TAB)!) }).toEqual({
      unflushed: { saved: TYPED, version: 4, unsaved: true, file: "server" },
      put: { token: null, base: sha256(TYPED), ifAbsent: null, body: `${TYPED}!` },
      version: "4", asked: CLOSED, file: `${TYPED}!`, unsaved: false,
    });
  });
});

describe("a tab that read a live session's text with its version and no file time", () => {
  test.each([
    ["the session still holds that text: it takes the write, with nothing asked", () => {},
      { file: TYPED, asked: { open: false, tab: null, current: null }, missing: false, unsaved: false }],
    ["the session is gone, and the file holds that text, which the session wrote: the write is taken, with nothing asked",
      () => { session = null; file = { text: "server", token: "200" }; },
      { file: TYPED, asked: { open: false, tab: null, current: null }, missing: false, unsaved: false }],
    ["the session is gone, and another program's text is in the file: the write is the conflict, and the file is kept",
      () => { session = null; file = { text: "theirs", token: "300" }; },
      { file: "theirs", asked: { open: true, tab: TAB, current: "300" }, missing: false, unsaved: true }],
    ["the session is gone, and no file is there: no file holds the base the write names, so the tab is missing its file and keeps its text",
      () => { session = null; file = null; },
      { file: null, asked: { open: false, tab: null, current: null }, missing: true, unsaved: true }],
  ] as const)("its save names the hash of that text with the version and object, and does not create only, where %s", async (_where, then, met) => {
    file = { text: "server", token: "100" };
    session = { version: 3, epoch: "object-1", token: null };
    const t = await loadedTab();
    const read = { token: t.savedMtimeNs ?? null, version: t.authorityVersion };
    t.content = TYPED;
    then();
    await saveTab(readTab(TAB)!);
    const after = readTab(TAB)!;

    expect({ read, put: puts.at(-1), version: versions.at(-1), epoch: epochs.at(-1), file: file?.text ?? null,
      asked: prompt(), missing: after.fileMissing !== null, unsaved: isDirty(after) }).toEqual({
      read: { token: null, version: 3 },
      put: { token: null, base: sha256("server"), ifAbsent: null, body: TYPED },
      version: "3", epoch: "object-1", ...met,
    });
  });
});

describe("a resolution of a session's disk conflict that fails", () => {
  /// A tab that read the file and holds an edit, whose save a live session in
  /// disk conflict refused: the conflict dialog is open for it.
  async function refusedInConflict(): Promise<void> {
    file = { text: "loaded", token: "100" };
    await loadedTab();
    readTab(TAB)!.content = "mine";
    // Another program wrote the file, and the live session holds that as a
    // disk conflict, which its refusal says.
    conflictedOnServer = true;
    file = { text: "on disk", token: "150" };
    await saveTab(readTab(TAB)!);
    expect({ open: conflictDialog.open, disk: conflictDialog.diskConflicted }).toEqual({ open: true, disk: true });
  }

  test.each([
    [409, "Reload", reloadConflictedTab],
    [503, "Reload", reloadConflictedTab],
    [409, "Overwrite", overwriteConflictedTab],
    [503, "Overwrite", overwriteConflictedTab],
  ] as const)("answered %i to %s: the question is asked again, and the tab keeps its text", async (status, _choice, choose) => {
    await refusedInConflict();
    vi.spyOn(api, "resolveSessionConflict").mockRejectedValue(new ApiError(status, "document session conflict could not be resolved"));
    await choose();
    expect({ open: conflictDialog.open, tab: conflictDialog.tabId, disk: conflictDialog.diskConflicted, text: readTab(TAB)!.content })
      .toEqual({ open: true, tab: TAB, disk: true, text: "mine" });
  });

  test.each([
    ["Reload", reloadConflictedTab],
    ["Overwrite", overwriteConflictedTab],
  ] as const)("answered 503 to %s, and the read that would ask again fails: nothing is asked, the status line says so, and the tab keeps its text", async (_choice, choose) => {
    const notes: string[] = [];
    setNotifyHandler((msg) => notes.push(msg));
    try {
      await refusedInConflict();
      vi.spyOn(api, "resolveSessionConflict").mockRejectedValue(new ApiError(503, "the workspace is closing"));
      file = null;
      await choose();
      expect({ open: conflictDialog.open, text: readTab(TAB)!.content, said: notes.at(-1)?.startsWith(`${PATH} could not be read to ask again:`) })
        .toEqual({ open: false, text: "mine", said: true });
    } finally {
      setNotifyHandler(() => {});
    }
  });

  test("Reload answered 404, as where no session holds the path: the tab reads the file", async () => {
    await refusedInConflict();
    vi.spyOn(api, "resolveSessionConflict").mockRejectedValue(new ApiError(404, `not found: ${PATH}`));
    conflictedOnServer = false;
    await reloadConflictedTab();
    const t = readTab(TAB)!;
    expect({ open: conflictDialog.open, text: t.content, saved: t.saved, token: t.savedMtimeNs })
      .toEqual({ open: false, text: "on disk", saved: "on disk", token: "150" });
  });
});

describe("a write a session that holds no file time judges by its version, over a file another program put at the path", () => {
  const CLOSED = { open: false, tab: null, current: null };

  /// A tab that never read the file saves into a live session that holds the
  /// path with no file time, which refuses the create-only write naming its
  /// version; another program then puts a file at the path, which the watcher
  /// has not folded into the session, and the tab's Overwrite names that
  /// version and object and nothing of the file.
  async function refusedOverAnotherFile() {
    file = { text: "server", token: "100" };
    session = { version: 3, epoch: "object-1", token: null };
    resetLayout([fileTab({ id: TAB, path: PATH, mode: "source", content: TYPED, saved: "", savedMtime: null })]);
    await saveTab(readTab(TAB)!);
    unfolded = { text: "theirs", token: "300" };
    await overwriteConflictedTab();
    const t = readTab(TAB)!;
    return { ...question(), content: t.content, unsaved: isDirty(t), session: { text: file.text, version: session.version },
      file: unfolded.text };
  }
  const REFUSED = {
    open: true, tab: TAB, current: "300", version: 3, epoch: "object-1", disk: true,
    content: TYPED, unsaved: true, session: { text: "server", version: 3 }, file: "theirs",
  };

  test("the write is refused as the disk's conflict and the tab keeps its text and asks; Overwrite through the resolve route, refused until the session meets that file, reads the path once and asks with what it names, sending nothing again unasked, and once the session holds the file as its conflict the question's answers resolve it", async () => {
    const refused = await refusedOverAnotherFile();
    requests = [];
    await overwriteConflictedTab();
    const asked = { ...question(), content: readTab(TAB)!.content, unsaved: isDirty(readTab(TAB)!), requests: [...requests] };
    // The watcher tells the session of the file: it holds it as a disk
    // conflict, and the person answers the question the read asked.
    fold();
    requests = [];
    await overwriteConflictedTab();
    const met = { ...question(), requests: [...requests] };
    requests = [];
    await overwriteConflictedTab();
    const t = readTab(TAB)!;

    expect({ refused, asked, met, resolved: { ...prompt(), requests, file: file?.text, conflicted: t.diskConflicted === true,
      content: t.content, unsaved: isDirty(t) } }).toEqual({
      refused: REFUSED,
      asked: { open: true, tab: TAB, current: null, version: 3, epoch: "object-1", disk: false, content: TYPED, unsaved: true,
        requests: ["read", "resolve overwrite", "read"] },
      met: { open: true, tab: TAB, current: "300", version: 3, epoch: "object-1", disk: true, requests: ["write"] },
      resolved: { ...CLOSED, requests: ["read", "resolve overwrite"], file: "server", conflicted: false, content: TYPED,
        unsaved: true },
    });
  });

  test("Reload through the resolve route, refused while the editors are frozen (503): it reads the path once and asks with what that read names, and the tab keeps its text", async () => {
    const refused = await refusedOverAnotherFile();
    requests = [];
    resolveRefusal = 503;
    await reloadConflictedTab();

    expect({ refused, asked: { ...question(), requests, content: readTab(TAB)!.content, unsaved: isDirty(readTab(TAB)!) } })
      .toEqual({
        refused: REFUSED,
        asked: { open: true, tab: TAB, current: null, version: 3, epoch: "object-1", disk: false, requests: ["resolve reload", "read"],
          content: TYPED, unsaved: true },
      });
  });
});

describe("a save of a tab that read the text of a session that holds no file time, over a file another program put at the path", () => {
  const CLOSED = { open: false, tab: null, current: null };
  const ASKED = { open: true, tab: TAB, current: "300", version: 3, epoch: "object-1", disk: true };

  /// A tab that read the text of a live session that holds the path with no
  /// file time, and with it the session's version and object. Another
  /// program then puts a file at the path, which the watcher has not folded
  /// into the session.
  async function readBeforeAnotherFile(): Promise<void> {
    file = { text: "server", token: "100" };
    session = { version: 3, epoch: "object-1", token: null };
    await loadedTab();
    unfolded = { text: "theirs", token: "300" };
  }

  /// What the tab and the session hold, and the text of the file at the
  /// path: the other program's until a resolution writes over it.
  function held() {
    const t = readTab(TAB)!;
    return {
      tab: { content: t.content, saved: t.saved, token: t.savedMtimeNs ?? null, version: t.authorityVersion ?? null,
        unsaved: isDirty(t) },
      session: { text: file?.text, version: session?.version },
      file: (unfolded ?? session?.conflict ?? file)?.text,
    };
  }

  test("a changed save, naming the hash of that text with the version and object and no file time, is refused as the disk's conflict: the file and the session keep their text, and the tab keeps its text and its base and asks, naming that file's time; after Decide later the next save names the same and is asked the same; once the session holds the file as its conflict and Overwrite resolves it, the next save names that base still, and lands", async () => {
    await readBeforeAnotherFile();
    readTab(TAB)!.content = TYPED;
    await saveTab(readTab(TAB)!);
    const refused = { asked: question(), ...held() };
    dismissConflict();
    await saveTab(readTab(TAB)!);
    const again = { asked: question(), ...held() };
    // The watcher tells the session of the file: it holds it as a disk
    // conflict, and the person answers the open question.
    fold();
    requests = [];
    await overwriteConflictedTab();
    const resolved = { asked: prompt(), requests: [...requests], ...held() };
    await saveTab(readTab(TAB)!);

    const KEPT = {
      asked: ASKED,
      tab: { content: TYPED, saved: "server", token: null, version: 3, unsaved: true },
      session: { text: "server", version: 3 },
      file: "theirs",
    };
    const BASED = { token: null, base: sha256("server"), ifAbsent: null, body: TYPED };
    expect({ refused, again, resolved, landed: { asked: prompt(), ...held() }, puts, versions, epochs }).toEqual({
      refused: KEPT,
      again: KEPT,
      resolved: { ...KEPT, asked: CLOSED, requests: ["read", "resolve overwrite"], file: "server" },
      landed: {
        asked: CLOSED,
        tab: { content: TYPED, saved: TYPED, token: "302", version: 4, unsaved: false },
        session: { text: TYPED, version: 4 },
        file: TYPED,
      },
      puts: [BASED, BASED, BASED],
      versions: ["3", "3", "3"],
      epochs: ["object-1", "object-1", "object-1"],
    });
  });

  test("an unchanged save, whose body is the session's text, is refused the same and not answered as taken, and the tab asks; Overwrite through the resolve route, refused until the session meets that file, asks again from one read of the path, and its write of that text, naming the version and object alone, is refused as the disk's conflict too; once the session holds the file as its conflict, Overwrite resolves it, and the next save names the file time the answer named", async () => {
    await readBeforeAnotherFile();
    await saveTab(readTab(TAB)!);
    const refused = { asked: question(), ...held() };
    requests = [];
    await overwriteConflictedTab();
    const asked = { asked: question(), requests: [...requests], ...held() };
    requests = [];
    await overwriteConflictedTab();
    const again = { asked: question(), requests: [...requests], ...held() };
    // The watcher tells the session of the file: it holds it as a disk
    // conflict, and the person answers the open question.
    fold();
    requests = [];
    await overwriteConflictedTab();
    const resolved = { asked: prompt(), requests: [...requests], ...held() };
    await saveTab(readTab(TAB)!);

    const KEPT = {
      asked: ASKED,
      tab: { content: "server", saved: "server", token: null, version: 3, unsaved: false },
      session: { text: "server", version: 3 },
      file: "theirs",
    };
    const TAKEN = {
      asked: CLOSED,
      tab: { content: "server", saved: "server", token: "301", version: 3, unsaved: false },
      session: { text: "server", version: 3 },
      file: "server",
    };
    expect({ refused, asked, again, resolved, saved: { asked: prompt(), ...held() }, puts, versions, epochs }).toEqual({
      refused: KEPT,
      asked: { ...KEPT, asked: { ...ASKED, current: null, disk: false }, requests: ["read", "resolve overwrite", "read"] },
      again: { ...KEPT, requests: ["write"] },
      resolved: { ...TAKEN, requests: ["read", "resolve overwrite"] },
      saved: TAKEN,
      puts: [
        { token: null, base: sha256("server"), ifAbsent: null, body: "server" },
        { token: null, base: null, ifAbsent: null, body: "server" },
        { token: "301", base: sha256("server"), ifAbsent: null, body: "server" },
      ],
      versions: ["3", "3", "3"],
      epochs: ["object-1", "object-1", "object-1"],
    });
  });
});

describe("a tab whose text has CRLF line ends saves into a live session", () => {
  test("read from a CRLF file before a session held the path: its unchanged save is the session's text, taken at its version; a changed save lands with LF line ends; an unchanged save again is taken at that version; and the next changed save names a base the session takes; nothing is asked and no text is lost", async () => {
    file = { text: "a\r\nb\r\n", token: "100" };
    const t = await loadedTab();
    const read = { content: t.content, token: t.savedMtimeNs ?? null, version: t.authorityVersion ?? null };
    // Another window's session takes the path: the file's text with its line
    // ends LF, at the file's time.
    session = { version: 0, epoch: "object-1", token: "100" };
    const saves: { file: string | null; version: number | null; asked: boolean; unsaved: boolean }[] = [];
    for (const typed of [null, "a\r\nb\r\nc\r\n", null, "a\r\nb\r\nc\r\nd\r\n"]) {
      if (typed !== null) readTab(TAB)!.content = typed;
      await saveTab(readTab(TAB)!);
      const now = readTab(TAB)!;
      saves.push({ file: file?.text ?? null, version: now.authorityVersion ?? null, asked: conflictDialog.open,
        unsaved: isDirty(now) });
    }

    expect({ read, saves, sent: puts.map((p) => ({ token: p.token, base: p.base })), versions, epochs,
      session: session?.version ?? null, tab: readTab(TAB)!.content }).toEqual({
      read: { content: "a\r\nb\r\n", token: "100", version: null },
      saves: [
        { file: "a\r\nb\r\n", version: 0, asked: false, unsaved: false },
        { file: "a\nb\nc\n", version: 1, asked: false, unsaved: false },
        { file: "a\nb\nc\n", version: 1, asked: false, unsaved: false },
        { file: "a\nb\nc\nd\n", version: 2, asked: false, unsaved: false },
      ],
      sent: [
        { token: "100", base: sha256("a\nb\n") },
        { token: "100", base: sha256("a\nb\n") },
        { token: "101", base: sha256("a\nb\nc\n") },
        { token: "101", base: sha256("a\nb\nc\n") },
      ],
      versions: [null, "0", "1", "1"],
      epochs: [null, "object-1", "object-1", "object-1"],
      session: 2,
      tab: "a\r\nb\r\nc\r\nd\r\n",
    });
  });
});

describe("the close's discard of an empty file", () => {
  let notes: string[] = [];
  beforeEach(() => {
    notes = [];
    setNotifyHandler((msg) => notes.push(msg));
  });
  afterEach(() => setNotifyHandler(() => {}));

  test("a tab that read an empty file another program has filled since is closed: the delete asks for an empty file, so the filled file is kept, the tab closes and the status line says so", async () => {
    file = { text: "", token: "100" };
    await loadedTab();
    file = { text: "theirs", token: "101" };
    await closeTab("pane-test", TAB);
    expect({ deletes, file: file?.text ?? null, open: readTab(TAB) !== undefined, notes })
      .toEqual({ deletes: ["1"], file: "theirs", open: false, notes: ["Closed a.md without deleting the file: it is not empty"] });
  });

  test("a tab that read an empty file is closed while another program fills the file the delete moved aside and puts another file at its name: the filled file is kept beside that name, the tab closes and the status line names the path it is kept at", async () => {
    file = { text: "", token: "100" };
    await loadedTab();
    whileAside = { fill: "theirs", taker: { text: "another", token: "200" } };
    await closeTab("pane-test", TAB);
    expect({ deletes, file: file?.text ?? null, beside: beside?.text ?? null, open: readTab(TAB) !== undefined, notes })
      .toEqual({
        deletes: ["1"], file: "another", beside: "theirs", open: false,
        notes: [`Closed a.md without deleting the file: it is not empty, and another file took its name, so it is kept as ${BESIDE}`],
      });
  });

  test("a tab that read a live session's empty text, which the session has not written over the file's text yet, is closed: the session writes it first, so the delete removes the file, and the tab closes as discarded, with nothing to reopen", async () => {
    clearRecentlyClosedTabsForTest();
    file = { text: "hello", token: "100" };
    session = { version: 4, epoch: "object-1", token: "100", text: "" };
    const t = await loadedTab();
    const read = { content: t.content, version: t.authorityVersion ?? null };
    await closeTab("pane-test", TAB);
    expect({ read, deletes, file: file?.text ?? null, open: readTab(TAB) !== undefined, notes, reopened: reopenClosedTab() })
      .toEqual({
        read: { content: "", version: 4 }, deletes: ["1"], file: null, open: false, notes: ["Discarded empty file a.md"],
        reopened: false,
      });
  });

  test("a tab that read an empty file is closed while the workspace's editors are frozen: the delete is refused (503), so the file is kept and the delete is not sent again, the tab closes and the status line says so", async () => {
    file = { text: "", token: "100" };
    await loadedTab();
    frozen = true;
    await closeTab("pane-test", TAB);
    expect({ deletes, file: file?.text ?? null, open: readTab(TAB) !== undefined, notes })
      .toEqual({
        deletes: ["1"], file: "", open: false,
        notes: ["Closed a.md without deleting the file: the workspace is closing or being reset"],
      });
  });

  test("a tab that read an empty file still empty is closed: the delete asks for an empty file and removes it", async () => {
    file = { text: "", token: "100" };
    await loadedTab();
    await closeTab("pane-test", TAB);
    expect({ deletes, file, open: readTab(TAB) !== undefined, notes })
      .toEqual({ deletes: ["1"], file: null, open: false, notes: ["Discarded empty file a.md"] });
  });

  // A tab that held text and was emptied is dirty: its close saves the
  // empty text, as any dirty tab's close saves its text, and deletes nothing.
  test("a tab the person emptied is closed: the close saves the empty text, deletes nothing and closes the tab", async () => {
    file = { text: "read", token: "100" };
    await loadedTab();
    readTab(TAB)!.content = "";
    await closeTab("pane-test", TAB);
    expect({ deletes, file: file?.text ?? null, puts: puts.length, open: readTab(TAB) !== undefined, notes })
      .toEqual({ deletes: [], file: "", puts: 1, open: false, notes: [] });
  });

  test("a tab the person emptied over a file another program changed since is closed: the save meets the conflict, nothing is deleted and the tab stays open", async () => {
    file = { text: "read", token: "100" };
    await loadedTab();
    readTab(TAB)!.content = "";
    file = { text: "theirs", token: "101" };
    await closeTab("pane-test", TAB);
    expect({ deletes, file: file?.text ?? null, open: readTab(TAB) !== undefined, prompt: conflictDialog.open })
      .toEqual({ deletes: [], file: "theirs", open: true, prompt: true });
  });

  // Whitespace is text: a tab that holds only spaces or line ends is never
  // discarded as empty, and one that holds them typed is dirty.
  const WHITESPACE = [["spaces", "  "], ["a lone newline", "\n"], ["CRLF", "\r\n"]] as const;

  test.each(WHITESPACE)("a tab that read an empty file and holds typed %s is closed: the close saves it, as any dirty tab's close does, and deletes nothing", async (_what, typed) => {
    file = { text: "", token: "100" };
    await loadedTab();
    readTab(TAB)!.content = typed;
    await closeTab("pane-test", TAB);
    expect({ deletes, file: file?.text ?? null, open: readTab(TAB) !== undefined }).toEqual({ deletes: [], file: typed, open: false });
  });

  test.each(WHITESPACE)("a tab that read a file of %s, unedited, is closed: nothing is deleted and the tab closes", async (_what, text) => {
    file = { text, token: "100" };
    await loadedTab();
    await closeTab("pane-test", TAB);
    expect({ deletes, file: file?.text ?? null, open: readTab(TAB) !== undefined, notes })
      .toEqual({ deletes: [], file: text, open: false, notes: [] });
  });

  test.each(WHITESPACE)("a tab that read an empty file, typed %s and saved them, is closed: it holds text, so nothing is deleted", async (_what, typed) => {
    file = { text: "", token: "100" };
    await loadedTab();
    readTab(TAB)!.content = typed;
    await saveTab(readTab(TAB)!);
    await closeTab("pane-test", TAB);
    expect({ deletes, file: file?.text ?? null, open: readTab(TAB) !== undefined }).toEqual({ deletes: [], file: typed, open: false });
  });

  test("against a server one release behind, which reads no ask for an empty file, a tab that read a file of a lone newline, unedited, is closed: no delete is sent, so the file is kept", async () => {
    server = "older";
    file = { text: "\n", token: "100" };
    await loadedTab();
    await closeTab("pane-test", TAB);
    expect({ deletes, file: file?.text ?? null, open: readTab(TAB) !== undefined }).toEqual({ deletes: [], file: "\n", open: false });
  });

  test("a tab that read a lone newline, emptied it and saved, is closed: it held text, so nothing is deleted", async () => {
    file = { text: "\n", token: "100" };
    await loadedTab();
    readTab(TAB)!.content = "";
    await saveTab(readTab(TAB)!);
    const saved = { file: file?.text ?? null, clean: readTab(TAB)!.saved === "" };
    await closeTab("pane-test", TAB);
    expect({ saved, deletes, file: file?.text ?? null, open: readTab(TAB) !== undefined })
      .toEqual({ saved: { file: "", clean: true }, deletes: [], file: "", open: false });
  });

  test("a tab that read an empty file another program deleted since is closed: the file is gone already, and the tab closes", async () => {
    file = { text: "", token: "100" };
    await loadedTab();
    file = null;
    await closeTab("pane-test", TAB);
    expect({ deletes, file, open: readTab(TAB) !== undefined, notes })
      .toEqual({ deletes: ["1"], file: null, open: false, notes: ["Discarded empty file a.md"] });
  });
});
