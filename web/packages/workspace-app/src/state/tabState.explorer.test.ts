// @vitest-environment jsdom
//
// A schedule explorer for one document tab's text and base.
//
// The page keeps a tab's text and the base that text descends from, and more
// than one channel writes them: the editor, the document socket, the answers
// of the files and resolve routes, and the watcher's frames. This file drives
// the real editor component and the real tab and session state through
// bounded interleavings of those channels, in Hybrid Nav and out of it,
// against a model of chan-server that judges as chan-server does, and checks
// after every step that:
//
//   kept       no text the person typed is gone without a question the
//              person answered or a kept copy: it is in the tab, in a file,
//              or in the server's document at the tab's path;
//   overwrite  no write of the page's lands over text another writer put in
//              the file, or brings back text another writer removed, with no
//              question, and no resolution of the page's takes out of a
//              server's document the page has heard text another writer put
//              there that the page had not shown when it asked;
//   doubled    no text is in the server's document or the file twice by the
//              page's hand;
//   saved      a tab that reads saved, once every channel has gone quiet,
//              shows text the file has held, and its file is there;
//   avail      a tab missing its file, once every channel has gone quiet,
//              can write its text by Save here unless a push it sent got no
//              answer, and hearing that the file went is no reason to stop
//              listening for one;
//   missing    a tab says its file is gone only at a path that has been
//              without a file since the tab took it, and never comes to say
//              so of a file that a move the page asked for took, while that
//              move is on its way.
//
// The model server delivers nothing by itself. Its socket frames, its HTTP
// answers and its watcher frames each wait in a queue of their own, and a
// schedule says which queue moves next, so an HTTP answer and the socket
// frames of the same change arrive in either order. A request reaches the
// server and is judged at once, or the schedule holds it: late on the wire,
// so it reaches the server and is judged after the frames, attaches and
// writes that came between, or stalled at the server, which has it from the
// moment it was sent and judges it later. The page can also give up on a
// resolution's or a move's request, as the transport does at its deadline,
// while the server still takes it.
//
// A schedule is a list of event names (`EVENTS`). An event that cannot
// happen in the state it meets is skipped, so every list is a schedule and a
// failing one is minimised by dropping events.
//
// Every run replays the named schedules (`SCHEDULES`). The random walks and
// the guided search, which find new ones, run only in vitest's `explore` mode
// (`EXPLORE`, at the end of the file).
//
// The events: the person types at the document's end, above its last line
// and inside it, switches between the source and the rendered editor, which
// mounts the editor again, opens the file a second time beside the tab,
// moves the tab to another pane, saves, reloads, answers each question each
// way, enters Hybrid Nav, splits and swaps panes in its draft and leaves it
// by Escape and by Enter, renames the file, closes the tab and moves it to
// another window; a layout from another
// window arrives; the person types in a second tab of the file; the server
// takes a dial, reads a push (before or after it forwards what it queued for
// that socket), flushes, drops a clean session, closes its sessions; the
// socket is lost; an HTTP answer, a socket frame (a stale answer ahead of the
// update it names too) and a watcher frame are each delivered; the page
// gives up on a request; time passes; and
// other writers act: a peer's line, a peer's edit inside a line, another
// program's edit, its revert to an earlier text, its removal of the file and
// its recreation.
//
// The model: one document of lines, where the person appends a line, puts
// one above the last or adds to the last, a peer and another program prepend
// one, a peer puts text inside the last line, and chan-server turns a text it
// learned whole
// into whole changed lines. Text a peer puts inside a line the person typed
// takes that line's own text apart, so a write of the page's that puts the
// line back as it was undoes the peer's edit, and the overwrite rule says so. One session object per path with its log,
// its file time, its disk conflict, its removed state and its attach fence,
// which reads when a request reached the server;
// the files route's preconditions in chan-server's order (create only, the base text, the
// object and version, the file time), a write that names nothing of the file
// creating only, its 409 and 428 bodies, the resolve
// route, which takes its side only over the object and version a request
// names, the delete that asks for an empty file, and the move in its two
// steps: it writes the source's session, refuses while it cannot, and marks
// that session as leaving, so a push read from there on is refused; then it
// renames, and the session lets its file go and says so before the move is
// answered, or, where the rename fails, is as it was.
//
// Outside the model: a server of another release but for its move, which
// one event makes and only a named schedule asks for, a session that holds no
// file time, a write error, a write that is still on its way when its
// request fails, a read that gets no answer, a folder's move, drawings,
// drafts and their promotion, a recovery copy
// offered on a later page, whitespace as text, a dirty session's clean
// merge of another program's write (the model always holds the conflict),
// and the close of a session that holds text it cannot write, which
// chan-server keeps in the session's record and builds the session from
// again (the model closes no session in conflict with the disk).

import { ChangeSet, Text } from "@codemirror/state";
import { EditorView } from "@codemirror/view";
import { mount, tick, unmount } from "svelte";
import { afterAll, afterEach, beforeAll, describe, expect, test, vi } from "vitest";

import Harness from "../__tests__/TabStatePaneHarness.svelte";
import { fileTab, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { ApiError, UncertainOutcomeError } from "../api/errors";
import { setSocketFactory } from "../api/transport";
import { installDemoWorkspace, uninstallDemoWorkspace } from "../demo/install";
import { confirmState, resolveConfirm } from "./confirm.svelte";
import { resetDocSyncForTests } from "./docSync.svelte";
import { bufferKey, readEditorBuffer } from "./editorBuffer";
import {
  activeLayout, allPaneTabs, cancelMissingFileCheck, cancelPaneMode, chooseFirstAttachForTab, clearMovedTabMissing, clearRecentlyClosedTabsForTest, forgetFileChecksForTests,
  closeFileTabAfterMove, closeTab, commitPaneMode, conflictDialog, dismissConflict, enterPaneMode, flagExternalChange, forceReloadFromDisk, isDirty,
  isDocSavePaused, layout, moveTab, openInPane, overwriteConflictedTab, overwriteDiskConflict, ownMoveIsOut, paneMode, paneModeSplit,
  paneModeSwapWith, reconcileLayout,
  rekeyTabsForRename, reloadChangedOnDisk, reloadConflictedTab, saveMissingTabHere, saveTab, scheduleMissingFileCheck, setMode, splitPane,
  tabsForPath, type FileTab, type LeafNode,
} from "./tabs.svelte";

class TestResizeObserver { observe() {} unobserve() {} disconnect() {} }
globalThis.ResizeObserver = TestResizeObserver as unknown as typeof ResizeObserver;
Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);
Object.defineProperty(window, "matchMedia", { configurable: true, value: (query: string) => ({ matches: false, media: query,
  onchange: null, addEventListener() {}, removeEventListener() {}, addListener() {}, removeListener() {}, dispatchEvent() { return false; } }) });

const INITIAL = "hello";
const PATH_A = "notes/a.md";
const PATH_B = "notes/b.md";
const PANE = "pane-test";

type Frame = Record<string, unknown>;
type Update = { clientID: string; changes: unknown };
type Violation = { rule: "kept" | "overwrite" | "doubled" | "saved" | "avail" | "missing" | "threw"; detail: string };

const ns = (n: number) => `${n}000000000`;
const lf = (s: string) => s.replace(/\r\n?/g, "\n");
const tokensOf = (s: string | null | undefined): string[] => (s ?? "").match(/\[[A-Z]\d+\]/g) ?? [];

/// The change chan-server makes of a text it learned whole (a file another
/// program wrote, a write over the files route): the changed lines replaced
/// by whole lines, as one span.
function replace(from: string, to: string): unknown {
  const a = from.split("\n");
  const b = to.split("\n");
  let head = 0;
  while (head < a.length && head < b.length && a[head] === b[head]) head += 1;
  let tail = 0;
  while (tail < a.length - head && tail < b.length - head && a[a.length - 1 - tail] === b[b.length - 1 - tail]) tail += 1;
  const offset = (lines: string[], count: number) => lines.slice(0, count).reduce((n, line) => n + line.length + 1, 0);
  if (tail > 0) {
    // The changed lines, each with the newline after it.
    return ChangeSet.of({ from: offset(a, head), to: offset(a, a.length - tail),
      insert: b.slice(head, b.length - tail).map((line) => `${line}\n`).join("") }, from.length).toJSON();
  }
  // The changed lines reach the end: each goes with the newline before it.
  const start = head > 0 ? offset(a, head) - 1 : 0;
  const added = b.slice(head);
  const insert = added.length === 0 ? "" : (head > 0 ? "\n" : "") + added.join("\n");
  return ChangeSet.of({ from: Math.min(start, from.length), to: from.length, insert }, from.length).toJSON();
}

// ---- the model server -------------------------------------------------------

/// A document socket. Each direction is a queue: what the page sent waits
/// for the server to read it, and what the server sent waits to be
/// delivered. The page's own close leaves what it sent readable.
class Sock {
  readyState = 0;
  onopen: (() => void) | null = null;
  onmessage: ((event: { data: string }) => void) | null = null;
  onclose: (() => void) | null = null;
  onerror: (() => void) | null = null;
  inbound: Frame[] = [];
  outbound: Frame[] = [];
  /// The pushes the page sent on this socket, and the answers to a push the
  /// page heard on it.
  pushes = 0;
  answers = 0;
  /// The session object and version whose text the page last heard on this
  /// socket, from a snapshot or an `updates` frame.
  heard: { epoch: string; version: number } | null = null;
  constructor(readonly url: string) { w.socks.push(this); }
  param(name: string): string | null { return new URL(this.url, "http://localhost").searchParams.get(name); }
  get path(): string { return this.param("path") ?? ""; }
  send(data: string) {
    if (this.readyState !== 1) return;
    const frame = JSON.parse(data) as Frame;
    if (frame.type === "push") this.pushes += 1;
    this.outbound.push(frame);
  }
  /// The page closes its socket. Closed in the step that told it the file
  /// went, with a push unanswered, the page can no longer hear that push's
  /// answer, which the server sends next.
  close() {
    if (this.readyState === 1 && this.pushes > this.answers && w.removedHeard?.sock === this && w.removedHeard.step === w.step) {
      w.leftAtRemoved = true;
    }
    this.readyState = 3;
  }
}

/// One document session object of the server.
class Sess {
  readonly epoch: string;
  version = 0;
  log: Update[] = [];
  socks = new Set<Sock>();
  /// Holds text the file lacks.
  dirty = false;
  /// The disk holds another writer's bytes the session did not merge.
  conflicted = false;
  /// The disk's time the conflict retains, or null for a removal.
  diskToken: string | null = null;
  /// The name of the disk side the conflict retains, which moves with that
  /// side's bytes or its time (`sideName`).
  diskSide: string | null = null;
  /// The file went and the session let go of it; it keeps its text.
  removed = false;
  /// A move wrote this session and marked it: until that move's rename has
  /// ended it takes no push, and the reconciler waits for it.
  leaving = false;
  /// When the session last answered an attach with a snapshot (`World.ticks`).
  snapshotAt = 0;
  /// The text at each version the session has held whole (not those inside
  /// one push of several updates).
  texts = new Map<number, string>();
  constructor(readonly path: string, public text: string, public token: string | null) {
    this.epoch = `object-${(w.objects += 1)}`;
    w.byEpoch.set(this.epoch, this);
    this.noteText();
  }
  /// The session moved to a new version: its text there.
  noteText(): void {
    this.texts.set(this.version, this.text);
  }
}

/// Everything one schedule runs in: the server's files and sessions, the
/// three queues, and what the checks remember.
class World {
  clock = 1;
  objects = 0;
  files = new Map<string, { text: string; mtime: number }>([[PATH_A, { text: INITIAL, mtime: 1 }]]);
  /// The text each path's file last held, kept past its removal.
  lastText = new Map<string, string>();
  /// The texts the file held, oldest first, for a revert to take.
  history: string[] = [INITIAL];
  sessions = new Map<string, Sess>();
  socks: Sock[] = [];
  /// The requests the page has sent and not heard the answer to. The server
  /// judges one when it has it whole, and the answer waits to be delivered.
  http: Request[] = [];
  /// How the next request the page sends is held: late on the wire, so the
  /// server has it only at a later step (`srvHttp`), or stalled at the
  /// server, which has it at once and judges it at a later step.
  slow: false | "late" | "stalled" = false;
  /// The order things happen in at the server: a request's first byte, an
  /// attach's snapshot.
  ticks = 0;
  watch: { kind: "Modified" | "Created" | "Removed"; path: string }[] = [];
  counts = { T: 0, P: 0, X: 0 };
  /// What the person typed, and of it: what a file has held, and what the
  /// person gave up by an answer.
  typed: string[] = [];
  landed = new Set<string>();
  released = new Set<string>();
  /// What another writer last did with a piece of text, and the pieces a
  /// question the person answered was about.
  ext = new Map<string, Map<string, "added" | "removed">>();
  decided = new Set<string>();
  /// The pieces of the server's text as the page had heard it when the
  /// person answered such a question: what the answer decided over, which
  /// the server may have changed since unheard (`decided`).
  decidedShown = new Set<string>();
  /// Every session object, by id.
  byEpoch = new Map<string, Sess>();
  /// What the person typed that the page has been told the server took: it
  /// has been in the tab's saved text.
  told = new Set<string>();
  /// Every piece of text that has been in one of the page's tabs or editors,
  /// and the server's session objects whose frames the page has heard.
  shown = new Set<string>();
  heard = new Set<string>();
  /// The schedule used an editor Hybrid Nav hides: text entered into it, or
  /// its banner's Reload pressed. The mode takes every key and hides the
  /// editors, so only input that passes both (an input method, a paste from
  /// a menu, dictation) reaches one.
  hiddenUi = false;
  /// The event being asked about is one the walks leave out, which a replay
  /// lets through (`replay`).
  unheld = false;
  /// The steps taken: an event, a frame or an answer the quiesce delivers, a
  /// stretch of time.
  step = 0;
  /// The socket the page last heard `removed` on with nothing heard on it
  /// since, and the step it was heard in.
  removedHeard: { sock: Sock; step: number } | null = null;
  /// The page closed a socket in the step that told it the file went, with a
  /// push it had sent on it unanswered.
  leftAtRemoved = false;
  /// The paths a move the page asked for is taking away, each with the
  /// number of such moves: from the request until the page has followed its
  /// answer, or heard that it was refused, failed or got no answer. And of
  /// those, the paths whose file such a move has renamed away.
  moves = new Map<string, number>();
  took = new Set<string>();
  /// The path each tab is at, whether that path has been without a file
  /// since the tab took it, and whether the tab said its file was gone at the
  /// last step.
  at = new Map<string, { path: string; without: boolean; missing: boolean }>();
  violation: Violation | null = null;
  /// The schedule has ended, and the page was told of every move still out.
  over = false;
  /// The reasons of the refusals the page heard (`error` frames).
  refusals: string[] = [];
  /// The Overwrites the server refused as naming a disk side its conflict
  /// does not hold.
  staleSides = 0;
  constructor(readonly tabId: string) {}
}

/// A request the page sent: what the server does with it, a step at a time,
/// and the answer's way back. `moving` is a move's source and destination
/// once the move has written and marked its session, until it has renamed.
type Request = { label: string; judged: boolean; delivered: boolean; abandoned: boolean; judge: () => void; deliver: () => void;
  abandon: () => void; moving: { from: string; to: string } | null };

/// What a request's step answers when the server has more to do before it
/// can answer (`held`).
const MORE = Symbol("more");

let w: World;
let runs = 0;

function violate(rule: Violation["rule"], detail: string): void {
  w.violation ??= { rule, detail };
}

/// Another writer changed `path`'s text from `before` to `after`.
function noteExternal(path: string, before: string, after: string): void {
  const had = new Set(tokensOf(before));
  const has = new Set(tokensOf(after));
  const did = w.ext.get(path) ?? new Map<string, "added" | "removed">();
  w.ext.set(path, did);
  for (const x of has) if (!had.has(x)) did.set(x, "added");
  for (const x of had) if (!has.has(x)) did.set(x, "removed");
}

/// A write of the page's turned `path`'s text from `before` into `after`,
/// with no question answered for it: it must not undo what another writer
/// did there. A write that creates a file where none is undoes nothing: the
/// tab then holds the only copy of its text.
///
/// One case is not this rule's. A push whose answer the page never heard is
/// judged at the next attach by text alone, and where another program has
/// since put the push's base text back, the page reads the push as not
/// landed and sends the edit again: the person's own text returns over that
/// program's removal of it. The page cannot tell that from a push that never
/// arrived, so text of the person's that the page was never told had landed
/// is not counted as brought back.
///
/// The other side of the same judgment: an answer decides over the server's
/// text as the page had heard it (`decidedShown`), which the server may have
/// changed since, unheard. Where another program then puts that text back,
/// the page reads its own edit, built over that text, as not landed, and
/// sends it on the text it was built over, so it takes out what the person
/// chose to take out. Text the page had shown when the person answered is
/// not counted as put there by another writer after the answer.
function guard(path: string, before: string | null, after: string | null, how: string): void {
  if (before === null) return;
  const had = new Set(tokensOf(before));
  const has = new Set(tokensOf(after));
  for (const [x, did] of w.ext.get(path) ?? []) {
    if (w.decided.has(x)) continue;
    if (did === "removed" && w.typed.includes(x) && !w.told.has(x)) continue;
    if (did === "removed" && !had.has(x) && has.has(x)) {
      violate("overwrite", `${how} brought back ${x}, which another writer removed: ${JSON.stringify(before)} -> ${JSON.stringify(after)}`);
    }
    if (did === "added" && had.has(x) && !has.has(x) && !w.decidedShown.has(x)) {
      violate("overwrite", `${how} removed ${x}, which another writer put there: ${JSON.stringify(before)} -> ${JSON.stringify(after)}`);
    }
  }
}

function fan(s: Sess, frame: Frame): void {
  for (const sock of s.socks) sock.inbound.push(frame);
}

function setFile(path: string, text: string): string {
  w.clock += 1;
  w.files.set(path, { text, mtime: w.clock });
  w.lastText.set(path, text);
  for (const x of tokensOf(text)) w.landed.add(x);
  if (w.history.at(-1) !== text) w.history.push(text);
  return ns(w.clock);
}

function applyUpdate(s: Sess, clientID: string, to: string): void {
  const changes = replace(s.text, to);
  s.log.push({ clientID, changes });
  fan(s, { type: "updates", version: s.version, epoch: s.epoch, updates: [{ clientID, changes }] });
  s.version += 1;
  s.text = to;
  s.noteText();
}

/// The flusher's write: the session's text into the file, said to every
/// attachment. A session in disk conflict writes nothing.
function flush(s: Sess): void {
  if (!s.dirty || s.conflicted) return;
  s.token = setFile(s.path, s.text);
  s.dirty = false;
  s.removed = false;
  fan(s, { type: "flush", dirty: false, mtime_ns: s.token, size: s.text.length });
}

function detach(s: Sess, sock: Sock): void {
  s.socks.delete(sock);
  // The last attachment's leaving writes the document at once.
  if (s.socks.size === 0) flush(s);
}

/// The server notices the sockets the page closed, once it has read what
/// they carried.
function sweep(): void {
  for (const s of w.sessions.values()) {
    for (const sock of [...s.socks]) if (sock.readyState === 3 && sock.outbound.length === 0) detach(s, sock);
  }
}

function liveSession(path: string): Sess | undefined {
  const s = w.sessions.get(path);
  return s && !s.removed && !s.leaving ? s : undefined;
}

/// A move that has written its session and not renamed yet holds the locks of
/// its two paths, so what asks for one of them waits for the rename: the
/// model lets the move finish first.
function settleMovesAt(path: string): void {
  for (const request of [...w.http]) {
    if (!request.judged && request.moving !== null && (request.moving.from === path || request.moving.to === path)) request.judge();
  }
}

function snapshot(s: Sess): Frame {
  return { type: "snapshot", path: s.path, version: s.version, epoch: s.epoch, doc: s.text, dirty: s.dirty || s.conflicted,
    conflicted: s.conflicted, ...(s.conflicted ? { conflict_disk_mtime_ns: s.diskToken, conflict_disk_side: s.diskSide } : {}), mtime_ns: s.token,
    size: s.text.length, cursors: [] };
}

/// The server takes a dial: the hello, then the attach's answer. A resume
/// that names this object inside its log is answered incrementally, any
/// other attach with a snapshot; a session whose file went says so again,
/// unless a file is back at its path, which it folds in before it answers.
function attach(sock: Sock): void {
  sweep();
  settleMovesAt(sock.path);
  sock.readyState = 1;
  sock.onopen?.();
  sock.inbound.push({ type: "hello" });
  let s = w.sessions.get(sock.path);
  if (s?.removed && w.files.has(s.path)) reconcileRemoved(s);
  if (!s) {
    const file = w.files.get(sock.path);
    if (!file) {
      sock.inbound.push({ type: "error", reason: "attach-failed", message: `not found: ${sock.path}` }, { type: "__close" });
      return;
    }
    s = new Sess(sock.path, lf(file.text), ns(file.mtime));
    w.sessions.set(sock.path, s);
  }
  const version = sock.param("version");
  const logBase = s.version - s.log.length;
  const resumes = version !== null && sock.param("epoch") === s.epoch && Number(version) >= logBase && Number(version) <= s.version;
  if (resumes) {
    sock.inbound.push(
      { type: "updates", version: Number(version), epoch: s.epoch, updates: s.log.slice(Number(version) - logBase) },
      { type: "conflict", active: s.conflicted, ...(s.conflicted && s.diskToken !== null ? { disk_mtime_ns: s.diskToken } : {}),
        ...(s.conflicted ? { disk_side: s.diskSide } : {}) },
      { type: "flush", dirty: s.dirty || s.conflicted, ...(s.token !== null ? { mtime_ns: s.token, size: s.text.length } : {}) },
    );
  } else {
    sock.inbound.push(snapshot(s));
    s.snapshotAt = (w.ticks += 1);
  }
  if (s.removed) sock.inbound.push({ type: "removed" });
  s.socks.add(sock);
}

/// The server reads the next frame a socket carried.
function readFrame(sock: Sock): void {
  const frame = sock.outbound.shift()!;
  sweepAfter(() => {
    if (frame.type !== "push") return;
    const s = [...w.sessions.values()].find((x) => x.socks.has(sock));
    if (!s) return;
    const push = frame as unknown as { version: number; epoch?: string; updates: Update[] };
    if (push.epoch !== undefined && push.epoch !== s.epoch) {
      sock.inbound.push({ type: "error", reason: "wrong-epoch", message: "the push names another session object" }, { type: "__close" });
      s.socks.delete(sock);
      return;
    }
    // A session a move has written and is taking the file from takes no
    // push until the move's rename has ended, whatever version it names, and
    // says so as chan-server does (`moving`, checked first).
    if (s.leaving) {
      sock.inbound.push({ type: "error", reason: "moving",
        message: "the file is being moved; the edit was not applied and is sent again later" }, { type: "__close" });
      s.socks.delete(sock);
      return;
    }
    // A session that let its file go takes no push, whatever version it
    // names.
    if (s.removed) {
      sock.inbound.push({ type: "error", reason: "removed",
        message: "the file is gone; the edit was not applied, and none is until the file is back" }, { type: "__close" });
      s.socks.delete(sock);
      return;
    }
    if (push.version !== s.version) {
      sock.inbound.push({ type: "push-stale", version: s.version, epoch: s.epoch });
      return;
    }
    let next = Text.of(s.text.split("\n"));
    for (const update of push.updates) next = ChangeSet.fromJSON(update.changes).apply(next);
    if (push.updates.length > 0) {
      guard(s.path, s.text, next.toString(), "a push");
      s.log.push(...push.updates);
      fan(s, { type: "updates", version: s.version, epoch: s.epoch, updates: push.updates });
      s.version += push.updates.length;
      s.text = next.toString();
      s.noteText();
      s.dirty = true;
    }
    sock.inbound.push({ type: "push-ok", version: s.version, epoch: s.epoch });
  });
}

function sweepAfter(work: () => void): void {
  work();
  sweep();
}

/// Whether the server refuses the push `sock` carries next, and closes the
/// socket after saying so.
function refusesNext(sock: Sock): boolean {
  const frame = sock.outbound[0] as { type?: string; epoch?: string } | undefined;
  const s = [...w.sessions.values()].find((x) => x.socks.has(sock));
  if (frame?.type !== "push" || s === undefined) return false;
  return s.removed || s.leaving || (frame.epoch !== undefined && frame.epoch !== s.epoch);
}

/// The name chan-server gives the disk side `path`'s file is now: it moves
/// with the file's bytes or its time, and a gone file has one of its own.
function sideName(path: string): string {
  const file = w.files.get(path);
  return file ? `${file.mtime}:${lf(file.text)}` : "gone";
}

/// The reconciler meets a change another program made to `path`'s file. A
/// clean session folds the file's text in as one `$disk` update, or says
/// the file is gone; one that holds unwritten text holds the conflict. A
/// conflict takes in each change of its file, and every change of the side
/// it holds is told to its pages with the side's time and name. A session
/// that let its file go is reconciled later (`reconcileRemoved`).
function reconcile(path: string): void {
  const s = w.sessions.get(path);
  if (!s || s.removed || s.leaving) return;
  const file = w.files.get(path);
  if (!file) {
    if (s.dirty || s.conflicted) {
      s.conflicted = true;
      s.diskToken = null;
      s.diskSide = sideName(path);
      fan(s, { type: "conflict", active: true, disk_side: s.diskSide });
    } else {
      s.removed = true;
      s.token = null;
      fan(s, { type: "removed" });
    }
    return;
  }
  if (s.conflicted) {
    s.diskToken = ns(file.mtime);
    s.diskSide = sideName(path);
    fan(s, { type: "conflict", active: true, disk_mtime_ns: s.diskToken, disk_side: s.diskSide });
    return;
  }
  if (s.dirty && lf(file.text) !== s.text) {
    s.conflicted = true;
    s.diskToken = ns(file.mtime);
    s.diskSide = sideName(path);
    fan(s, { type: "conflict", active: true, disk_mtime_ns: s.diskToken, disk_side: s.diskSide });
    return;
  }
  if (lf(file.text) !== s.text) applyUpdate(s, "$disk", lf(file.text));
  s.token = ns(file.mtime);
  s.dirty = false;
}

/// The reconciler meets a file at the path of a session that had let its
/// file go.
function reconcileRemoved(s: Sess): void {
  const file = w.files.get(s.path)!;
  if (lf(file.text) !== s.text) applyUpdate(s, "$disk", lf(file.text));
  s.removed = false;
  s.dirty = false;
  s.token = ns(file.mtime);
}

function refusal(status: 409 | 428, s: Sess | undefined, file: { mtime: number } | undefined): ApiError {
  const token = s ? (s.conflicted ? s.diskToken : s.token) : file ? ns(file.mtime) : null;
  return new ApiError(status, status === 409 ? "file changed on disk since it was read" : "a changed write must echo the authority version it last read", {
    code: "write_conflict",
    current_mtime: token === null ? null : Number(token) / 1e9,
    ...(token === null ? {} : { current_mtime_ns: token }),
    ...(s ? { current_authority_version: s.version, current_authority_epoch: s.epoch } : {}),
    disk_conflicted: s?.conflicted ?? false,
    // A session that refuses the write because it holds a conflict names
    // the disk side that conflict holds.
    ...(s?.conflicted ? { conflict_disk_mtime_ns: s.diskToken, conflict_disk_side: s.diskSide } : {}),
  });
}

/// PUT /api/fs: a session that has not let its file go takes the write, and
/// the route writes the file itself otherwise. Each judges in chan-server's
/// order (`check_write_preconditions_based`, `judge_changed_write`).
function put(path: string, content: string, mtimeNs: string | null, mtime: number | null, version: number | null,
    loaded: string | null, epoch: string | null, ifAbsent: boolean, arrivedAt: number) {
  sweep();
  settleMovesAt(path);
  const s = liveSession(path);
  const timeDiffers = (token: string | null) => mtimeNs !== null ? mtimeNs !== token
    : mtime !== null ? token === null || Math.floor(Number(token) / 1e9) !== mtime : false;
  if (s) {
    if (s.conflicted) throw refusal(409, s, undefined);
    if (content !== s.text) {
      // The attach fence: a changed write that reached the server before the
      // session last answered an attach with a snapshot is refused, whatever
      // it names. It was sent before a page judged that snapshot, which may
      // hold the same edit as unsent text.
      if (arrivedAt <= s.snapshotAt) throw refusal(409, s, undefined);
      if (ifAbsent) throw refusal(409, s, undefined);
      if (loaded !== null) {
        if (version === null) throw refusal(428, s, undefined);
        if (lf(loaded) !== s.text) throw refusal(409, s, undefined);
      } else {
        if (epoch !== null && epoch !== s.epoch) throw refusal(409, s, undefined);
        if (version === null) throw refusal(428, s, undefined);
        if (version !== s.version) throw refusal(409, s, undefined);
        const versionDecides = s.token === null && epoch === s.epoch;
        if (mtimeNs === null && mtime === null && !versionDecides) throw refusal(428, s, undefined);
        if (timeDiffers(s.token)) throw refusal(409, s, undefined);
      }
      guard(path, s.text, content, "a write over the files route");
      applyUpdate(s, "$http", content);
      s.dirty = true;
    }
    flush(s);
    return { mtime: s.token === null ? null : Number(s.token) / 1e9, ...(s.token === null ? {} : { mtime_ns: s.token }),
      authority_version: s.version, authority_epoch: s.epoch, disk_conflicted: false };
  }
  const file = w.files.get(path);
  if (!file || content !== file.text) {
    // Create only, as chan-server judges it with no session
    // (`creates_only_without_a_session`): a write asked to create only, and
    // one that names a session's version or object but no file time and no
    // base text, which says nothing of the file it would replace. A write
    // that names nothing at all overwrites.
    const createsOnly = ifAbsent || ((version !== null || epoch !== null) && mtimeNs === null && mtime === null && loaded === null);
    if (createsOnly && file) throw refusal(409, undefined, file);
    if (loaded !== null) {
      if (!file || lf(file.text) !== lf(loaded)) throw refusal(409, undefined, file);
    } else if (timeDiffers(file ? ns(file.mtime) : null)) {
      throw refusal(409, undefined, file);
    }
    guard(path, file?.text ?? null, content, "a write over the files route");
    setFile(path, content);
  }
  const now = w.files.get(path)!;
  return { mtime: now.mtime, mtime_ns: ns(now.mtime), authority_version: null, disk_conflicted: false };
}

/// GET /api/fs: a session that has not let its file go answers with its own
/// text, and the route reads the file otherwise.
function get(path: string) {
  sweep();
  const s = liveSession(path);
  if (s) {
    return { path, content: s.text, mtime: s.token === null ? null : Number(s.token) / 1e9,
      ...(s.token === null ? {} : { mtime_ns: s.token }), authority_version: s.version, authority_epoch: s.epoch,
      disk_conflicted: s.conflicted, ...(s.conflicted ? { conflict_disk_mtime_ns: s.diskToken, conflict_disk_side: s.diskSide } : {}),
      writable: true };
  }
  const file = w.files.get(path);
  if (!file) throw new ApiError(404, `not found: ${path}`);
  return { path, content: file.text, mtime: file.mtime, mtime_ns: ns(file.mtime), authority_version: null,
    disk_conflicted: false, writable: true };
}

/// What the page had shown when it sent a request: the text that had been in
/// its tabs and editors, and the session objects it had heard.
type Seen = { shown: Set<string>; heard: Set<string> };

/// The object and version a resolution names, as the page showed them, and
/// an Overwrite's disk side by its name.
type Over = { version: number | null; epoch: string | null; diskSide?: string };

/// A resolution of the page's let `s`'s text go for `after`. It must not take
/// out text another writer put in that document after the page last showed
/// it: the person did not choose over that text. Only for a document whose
/// frames the page had heard; a page that heard nothing of it names nothing
/// it showed. A session that had let its file go holds text no file holds:
/// the program that removed the file took it, and a Reload takes nothing more.
function checkLetGo(s: Sess, after: string, seen: Seen): void {
  if (!seen.heard.has(s.epoch) || s.removed) return;
  const kept = new Set(tokensOf(after));
  for (const x of tokensOf(s.text)) {
    if (kept.has(x) || seen.shown.has(x) || w.decided.has(x) || w.ext.get(s.path)?.get(x) !== "added") continue;
    violate("overwrite", `a Reload took out ${x}, which another writer put in the server's document after the page last showed it: ${JSON.stringify(s.text)} -> ${JSON.stringify(after)}`);
  }
}

/// POST /api/session-conflicts/resolve. A resolution that names another
/// object than the session's, or a version the session has moved from, takes
/// nothing (409 `stale_resolution`); one that names neither is judged without
/// them. An Overwrite that names a disk side other than the one the session's
/// conflict holds, or where it holds none, takes nothing alike; one that
/// names none is not judged by it. Its frames are queued before the answer
/// is built, and the two travel apart.
function resolve(path: string, action: "reload" | "overwrite", over: Over | null, seen: Seen) {
  sweep();
  settleMovesAt(path);
  const s = w.sessions.get(path);
  if (!s) throw new ApiError(404, "path has no live document or scene session");
  if (over !== null && ((over.epoch !== null && over.epoch !== s.epoch) || (over.version !== null && over.version !== s.version))) {
    const error = "the document changed since this choice was asked; nothing was resolved";
    throw new ApiError(409, error, { error, code: "stale_resolution" });
  }
  const file = w.files.get(path);
  if (action === "reload") {
    checkLetGo(s, file ? lf(file.text) : "", seen);
    const was = s.conflicted;
    s.conflicted = false;
    s.dirty = false;
    if (!file) {
      if (was) fan(s, { type: "conflict", active: false });
      s.removed = true;
      s.token = null;
      fan(s, { type: "removed" });
      throw new ApiError(404, `not found: ${path}`);
    }
    s.removed = false;
    s.token = ns(file.mtime);
    if (lf(file.text) !== s.text) {
      applyUpdate(s, "$disk", lf(file.text));
      if (was) fan(s, { type: "conflict", active: false, disk_mtime_ns: s.token });
      fan(s, { type: "flush", dirty: false, mtime_ns: s.token, size: s.text.length });
    } else {
      if (was) fan(s, { type: "conflict", active: false });
      fan(s, snapshot(s));
    }
    return get(path);
  }
  if (over?.diskSide !== undefined && (!s.conflicted || over.diskSide !== s.diskSide)) {
    w.staleSides += 1;
    const error = "the document changed since this choice was asked; nothing was resolved";
    throw new ApiError(409, error, { error, code: "stale_resolution" });
  }
  if (!s.conflicted) throw new ApiError(409, "document session conflict could not be resolved");
  s.conflicted = false;
  fan(s, { type: "conflict", active: false, ...(s.diskToken !== null ? { disk_mtime_ns: s.diskToken } : {}) });
  s.dirty = true;
  flush(s);
  fan(s, snapshot(s));
  return get(path);
}

/// DELETE /api/fs. With `if_empty` the route removes only a file of size 0
/// that no session holds text for.
function remove(path: string, ifEmpty: boolean): void {
  sweep();
  settleMovesAt(path);
  const s = liveSession(path);
  const file = w.files.get(path);
  if (ifEmpty) {
    if (s && s.text !== "") throw new ApiError(409, "the file is not empty, so it was kept", { code: "file_not_empty" });
    if (!file) throw new ApiError(404, `not found: ${path}`);
    if (file.text !== "") throw new ApiError(409, "the file is not empty, so it was kept", { code: "file_not_empty" });
  } else if (!file) {
    throw new ApiError(404, `not found: ${path}`);
  }
  guard(path, file.text, null, "a delete");
  w.files.delete(path);
  reconcile(path);
}

/// POST /api/fs/move, its first step: chan-server writes the session at the
/// source, and refuses the move while that session still holds text it cannot
/// write (a conflict with the disk), before it looks at either path: nothing
/// moves then, and the refusal names the source. A session it wrote is marked
/// as leaving, and takes no push from here. Answers that session.
function moveBegins(from: string, to: string): Sess | null {
  sweep();
  settleMovesAt(from);
  settleMovesAt(to);
  const held = liveSession(from);
  if (!held) return null;
  flush(held);
  if (held.dirty || held.conflicted) {
    const error = `nothing was moved: ${from} holds edits not yet written to its file; move again once they are saved or its conflict is resolved`;
    throw new ApiError(409, error, { error, code: "unwritten_edits", paths: [from] });
  }
  held.leaving = true;
  return held;
}

/// The move's second step, the rename. Done, the session the move marked
/// lets its file go and says `removed` to every attachment, before the move
/// is answered. A rename that fails (no file at the source any more, one at
/// the destination) leaves that session as it was and says nothing, and the
/// reconciler then meets whatever another program did to the file meanwhile.
function moveEnds(from: string, to: string, marked: Sess | null): void {
  const fails = !w.files.has(from) ? new ApiError(404, `not found: ${from}`)
    : w.files.has(to) ? new ApiError(409, `destination exists: ${to}`) : null;
  if (marked) marked.leaving = false;
  if (fails) {
    reconcile(from);
    throw fails;
  }
  const file = w.files.get(from)!;
  w.files.delete(from);
  w.files.set(to, file);
  w.lastText.set(to, file.text);
  // What other writers did to the file goes where the file goes.
  const did = w.ext.get(from);
  w.ext.delete(from);
  if (did) w.ext.set(to, did);
  if (marked) {
    marked.removed = true;
    marked.token = null;
    fan(marked, { type: "removed" });
  } else {
    reconcile(from);
  }
  // The watcher's word of the rename, for the path the file left.
  w.watch.push({ kind: "Removed", path: from });
  if (leaving(from)) w.took.add(from);
  // A session that held a conflict over the destination's missing file
  // holds it over the file that arrived.
  if (w.sessions.get(to)?.conflicted) reconcile(to);
}

/// A move as a request's steps (`held`): both at once, or, for a request
/// that is held, the rename at a later step, so a push, an attach and
/// another program's write can each come between the two.
function moving(from: string, to: string): (arrivedAt: number, splits: boolean, request: Request) => void | typeof MORE {
  let marked: Sess | null | undefined;
  return (_arrivedAt, splits, request) => {
    if (marked === undefined) {
      marked = moveBegins(from, to);
      if (splits) {
        request.moving = { from, to };
        return MORE;
      }
    }
    request.moving = null;
    moveEnds(from, to, marked);
  };
}

/// The move a server of the previous release makes: it touches no session,
/// so the file goes without text its session holds unwritten, and the
/// reconciler meets the vacated path as a removal.
function moveUnwritten(from: string, to: string): void {
  sweep();
  if (!w.files.has(from)) throw new ApiError(404, `not found: ${from}`);
  if (w.files.has(to)) throw new ApiError(409, `destination exists: ${to}`);
  moveEnds(from, to, null);
}

/// A request the page sent, and the server's steps with it. One that is not
/// held reaches the server and is judged at once. One late on the wire
/// reaches the server only at a later step (`srvHttp`), after whatever
/// frames, attaches and other writers' changes came between, and is judged
/// then. One stalled at the server reached it when it was sent, which is the
/// time the attach fence reads, and is judged at a later step; a move so
/// stalled has taken its first step. A step that answers `MORE` leaves the
/// request for another. The answer then waits to be delivered, unless the
/// page gave up on the request first, as the transport does at its deadline:
/// the server takes the request all the same, and its answer reaches nobody.
function held<T>(label: string, step: (arrivedAt: number, splits: boolean, request: Request) => T | typeof MORE,
    opts: { signal?: AbortSignal; early?: boolean } = {}): Promise<T> {
  const how = w.slow;
  w.slow = false;
  let arrivedAt: number | null = how === "late" ? null : (w.ticks += 1);
  let outcome: { ok: true; value: T } | { ok: false; error: unknown } | undefined;
  return new Promise<T>((resolveAnswer, reject) => {
    const request: Request = { label, judged: false, delivered: false, abandoned: false, moving: null, judge: () => {
      if (request.judged) return;
      arrivedAt ??= (w.ticks += 1);
      try {
        const value = step(arrivedAt, how !== false, request);
        if (value === MORE) return;
        outcome = { ok: true, value: value as T };
      } catch (error) {
        outcome = { ok: false, error };
      }
      request.judged = true;
    }, deliver: () => {
      while (!request.judged) request.judge();
      request.delivered = true;
      if (request.abandoned) return;
      if (opts.signal?.aborted) reject(new DOMException("The operation was aborted.", "AbortError"));
      else if (outcome!.ok) resolveAnswer(outcome!.value);
      else reject(outcome!.error);
    }, abandon: () => {
      request.abandoned = true;
      const [method] = label.split(" ");
      // A mutation's deadline says the change may have been made; a Reload's,
      // which only reads the disk, is a plain timeout.
      reject(method === "RELOAD"
        ? new ApiError(0, `request timed out after 10000 ms: ${label}`)
        : new UncertainOutcomeError(method!, label, 10_000));
    } };
    if (how === false || (how === "stalled" && opts.early === true)) request.judge();
    w.http.push(request);
  });
}

/// The first request the server has not judged, and the first answer ready
/// to be delivered. Answers come back in no order of their own.
const arriving = () => w.http.find((h) => !h.judged);
function deliverHttp(): void {
  const at = w.http.findIndex((h) => h.judged);
  w.http.splice(at, 1)[0]!.deliver();
}
/// The first request the page still waits on that the transport gives up on
/// at its deadline: a resolution's or a move's. A write has no deadline, and
/// a read that gets no answer is outside the model.
const awaited = () => w.http.find((h) => !h.abandoned && !h.delivered && /^(RELOAD|OVERWRITE|MOVE) /.test(h.label));

// ---- the page ---------------------------------------------------------------

let app: Record<string, unknown> | null = null;
let target: HTMLElement | null = null;

const live = (): FileTab | undefined => readTab(w.tabId);
/// The panes of a layout, and the file tabs each holds.
const leaves = (of: { nodes: Record<string, { kind: string }> }): LeafNode[] =>
  Object.values(of.nodes).filter((node): node is LeafNode => node.kind === "leaf");
/// Every file tab the layout holds: the tab under test, and a sibling on its
/// path once one is open.
const fileTabs = (): FileTab[] => leaves(layout).flatMap((pane) => allPaneTabs(pane).filter((t): t is FileTab => t.kind === "file"));
/// The pane of a layout that holds the tab under test.
const paneOf = (of: { nodes: Record<string, { kind: string }> } = layout): string | undefined =>
  leaves(of).find((pane) => allPaneTabs(pane).some((t) => t.id === w.tabId))?.id;
/// The second tab of the file, once one is open, and its editor.
const sibling = (): FileTab | undefined => fileTabs().find((t) => t.id !== w.tabId);
function last<T>(items: readonly T[], test: (item: T) => boolean): T | undefined {
  for (let i = items.length - 1; i >= 0; i -= 1) if (test(items[i]!)) return items[i];
  return undefined;
}
function viewOf(tabId: string): EditorView | null {
  const content = target?.querySelector<HTMLElement>(`[data-tab="${tabId}"] .cm-content`);
  return content ? EditorView.findFromDOM(content) : null;
}
const view = (): EditorView | null => viewOf(w.tabId);
/// The server-side path of the document: where its file is, or last was.
const docPath = (): string => live()?.path ?? (w.files.has(PATH_B) ? PATH_B : PATH_A);
/// A tab has one open socket at most, and a sibling has its own: the first
/// open socket, the first one with a frame for the page, the first dial the
/// server has not taken.
const openSock = (): Sock | undefined => w.socks.find((s) => s.readyState === 1);
const speaking = (): Sock | undefined => w.socks.find((s) => s.readyState === 1 && s.inbound.length > 0);
const pendingDial = (): Sock | undefined => w.socks.find((s) => s.readyState === 0);
const unread = (): Sock | undefined => w.socks.find((s) => s.outbound.length > 0);

async function settle(turns = 3): Promise<void> {
  for (let i = 0; i < turns; i += 1) {
    await tick();
    await vi.advanceTimersByTimeAsync(0);
  }
}

/// Every piece of text a tab holds, in its editor and in the tab: the tab
/// under test's, and a sibling's on the same file.
function tabTokens(): Set<string> {
  return new Set(fileTabs().flatMap((t) => [...tokensOf(viewOf(t.id)?.state.doc.toString()), ...tokensOf(t.content)]));
}
/// The person gave up the tab's text by an answer: they chose the server's
/// text or the file's. That licenses no later write of the text given up.
function released(): void {
  for (const x of tabTokens()) w.released.add(x);
}
/// The person chose to write the tab's text, or the server's, over the
/// other texts in play, by an answer to a question about them.
function decided(): void {
  for (const x of tabTokens()) w.decided.add(x);
  for (const s of w.sessions.values()) for (const x of tokensOf(s.text)) w.decided.add(x);
  for (const f of w.files.values()) for (const x of tokensOf(f.text)) w.decided.add(x);
  for (const text of w.lastText.values()) for (const x of tokensOf(text)) w.decided.add(x);
  for (const sock of w.socks) {
    if (sock.readyState !== 1 || sock.heard === null) continue;
    for (const x of tokensOf(w.byEpoch.get(sock.heard.epoch)?.texts.get(sock.heard.version))) w.decidedShown.add(x);
  }
}

function deliverWatch(): void {
  const note = w.watch.shift()!;
  // The page drops the watcher's frames for a path it is moving, as the file
  // browser does until its move has ended.
  if (leaving(note.path)) return;
  for (const { tabId } of tabsForPath(note.path)) {
    if (note.kind === "Removed") {
      scheduleMissingFileCheck(tabId, note.path);
      continue;
    }
    cancelMissingFileCheck(tabId);
    flagExternalChange(tabId);
  }
}

function deliverFrame(sock: Sock): void {
  const frame = sock.inbound.shift()!;
  if (sock.readyState !== 1) return;
  if (frame.type === "push-ok" || frame.type === "push-stale" || frame.type === "error") sock.answers += 1;
  if (frame.type === "error") w.refusals.push(String(frame.reason));
  if (typeof frame.epoch === "string") w.heard.add(frame.epoch);
  if (frame.type === "snapshot") sock.heard = { epoch: frame.epoch as string, version: frame.version as number };
  if (frame.type === "updates") {
    sock.heard = { epoch: frame.epoch as string, version: (frame.version as number) + (frame.updates as unknown[]).length };
  }
  w.removedHeard = frame.type === "removed" ? { sock, step: w.step } : w.removedHeard?.sock === sock ? null : w.removedHeard;
  if (frame.type === "__close") {
    sock.readyState = 3;
    sock.onclose?.();
    return;
  }
  sock.onmessage?.({ data: JSON.stringify(frame) });
}

const quiet = (p: Promise<unknown>): void => { p.catch(() => {}); };

/// What the page does at a move's answer, as the file browser's move does:
/// its tabs follow the file, and a word that the file went, heard from the
/// path it left before the answer came, ends there.
function followMove(from: string, to: string): void {
  rekeyTabsForRename(from, to);
  for (const { tabId } of tabsForPath(to)) clearMovedTabMissing(tabId);
}

/// A move the page asks for, as the file browser makes one: the source is
/// leaving by the page's own move from the request until its tabs have
/// followed the answer, or its refusal or failure is heard, and the page's
/// state is told so at both ends.
function ownMove(from: string, to: string, request: Promise<unknown>): void {
  const world = w;
  world.moves.set(from, (world.moves.get(from) ?? 0) + 1);
  ownMoveIsOut([from], true);
  quiet(request.then(() => followMove(from, to)).finally(() => {
    const left = (world.moves.get(from) ?? 1) - 1;
    if (left > 0) world.moves.set(from, left);
    else world.moves.delete(from);
    if (left <= 0) world.took.delete(from);
    // A schedule that has ended told the page so already (`end`).
    if (world === w && !world.over) ownMoveIsOut([from], false);
  }));
}

/// Whether `path` is one a move the page asked for is taking away.
const leaving = (path: string): boolean => [...w.moves.keys()].some((source) => path === source || path.startsWith(`${source}/`));

/// A line of its own at the end of an editor's document, typed by the person.
function typeLine(v: EditorView): void {
  const token = `[T${(w.counts.T += 1)}]`;
  w.typed.push(token);
  if (paneMode.active) w.hiddenUi = true;
  const end = v.state.doc.length;
  v.dispatch({ changes: { from: end, insert: `\n${token}` }, selection: { anchor: end + token.length + 1 }, userEvent: "input.type" });
}

type Event = { on: () => boolean; act: () => void | Promise<void>; weight?: number };

const EVENTS: Record<string, Event> = {
  // -- the person --
  type: { weight: 3, on: () => { const v = view(); return v !== null && !v.state.readOnly && live() !== undefined; }, act: () => typeLine(view()!) },
  // The same in the second tab of the file, whose session is its own.
  siblingType: { on: () => { const t = sibling(); const v = t ? viewOf(t.id) : null; return v !== null && !v.state.readOnly; },
    act: () => typeLine(viewOf(sibling()!.id)!) },
  // A line of its own above the document's last line. Text typed between
  // two lines is what a change built from two texts has to place: a line the
  // person typed begins with the same characters as the line under it.
  typeAbove: { on: () => { const v = view(); return v !== null && !v.state.readOnly && live() !== undefined; }, act: () => {
    const v = view()!;
    const token = `[T${(w.counts.T += 1)}]`;
    w.typed.push(token);
    if (paneMode.active) w.hiddenUi = true;
    const at = v.state.doc.line(v.state.doc.lines).from;
    v.dispatch({ changes: { from: at, insert: `${token}\n` }, selection: { anchor: at + token.length }, userEvent: "input.type" });
  } },
  // Text at the end of the document's last line: a line the person changes
  // in place, which a change built from two texts sends whole.
  typeInLine: { on: () => { const v = view(); return v !== null && !v.state.readOnly && live() !== undefined; }, act: () => {
    const v = view()!;
    const token = `[T${(w.counts.T += 1)}]`;
    w.typed.push(token);
    if (paneMode.active) w.hiddenUi = true;
    const end = v.state.doc.length;
    v.dispatch({ changes: { from: end, insert: token }, selection: { anchor: end + token.length }, userEvent: "input.type" });
  } },
  // The switch between the source and the rendered editor, which mounts the
  // tab's editor again over its text. Hybrid Nav takes the chord and hides
  // the button, so the switch is made outside it.
  remount: { on: () => !paneMode.active && live() !== undefined && view() !== null, act: () => {
    const t = live()!;
    setMode(t, t.mode === "source" ? "wysiwyg" : "source");
  } },
  save: { on: () => live() !== undefined, act: () => quiet(saveTab(live()!)) },
  reload: { on: () => live() !== undefined, act: () => quiet(forceReloadFromDisk(w.tabId)) },
  bannerReload: { on: () => live()?.externalChange === true, act: () => {
    if (paneMode.active) w.hiddenUi = true;
    released();
    quiet(reloadChangedOnDisk(w.tabId));
  } },
  enter: { weight: 2, on: () => !paneMode.active && live() !== undefined, act: () => enterPaneMode() },
  escape: { weight: 2, on: () => paneMode.active, act: () => cancelPaneMode() },
  commit: { weight: 2, on: () => paneMode.active, act: () => commitPaneMode() },
  // A close names the pane that draws the tab, which in Hybrid Nav is a pane
  // of the draft.
  close: { on: () => live() !== undefined, act: () => quiet(closeTab(paneOf(activeLayout()) ?? paneOf() ?? PANE, w.tabId)) },
  moveOut: { on: () => live() !== undefined, act: () => quiet(closeFileTabAfterMove(paneOf(activeLayout()) ?? paneOf() ?? PANE, w.tabId)) },
  // The same file opened beside the tab, in a pane of its own: a sibling
  // tab, with its own editor and its own session on the path.
  sibling: { on: () => { const t = live(); return !paneMode.active && t !== undefined && fileTabs().length < 2 && w.files.has(t.path); }, act: () => {
    const beside = splitPane(paneOf()!, "row", "after", false);
    if (beside) quiet(openInPane(beside, live()!.path));
  } },
  // The tab moved to another pane of the layout, which puts a copy of it
  // there and mounts its editor again; during Hybrid Nav the draft is handed
  // that copy.
  layoutMove: { on: () => live() !== undefined, act: () => {
    const from = paneOf()!;
    const to = leaves(layout).find((pane) => pane.id !== from)?.id ?? splitPane(from, "row", "after", false);
    if (to) moveTab(from, w.tabId, to);
  } },
  // Hybrid Nav's own edits of the draft: a split, which adds a pane only the
  // draft has, and a swap of the tab's pane with another, which draws the tab
  // there and mounts its editor again.
  splitDraft: { on: () => paneMode.active && !paneMode.stale && paneMode.draft !== null && leaves(paneMode.draft).length < 3,
    act: () => paneModeSplit("row") },
  swap: { on: () => {
    const draft = paneMode.active && !paneMode.stale ? paneMode.draft : null;
    return draft !== null && paneOf(draft) !== undefined && leaves(draft).length > 1;
  }, act: () => {
    const draft = paneMode.draft!;
    const from = paneOf(draft)!;
    paneModeSwapWith(from, leaves(draft).find((pane) => pane.id !== from)!.id);
  } },
  // A confirm's yes is the choice its title names: Overwrite disk writes the
  // server's text over the file's; a Reload or a close gives the tab's up.
  yes: { on: () => confirmState.open, act: () => {
    if (confirmState.title.startsWith("Choose the live document")) decided();
    else released();
    resolveConfirm(true);
  } },
  no: { on: () => confirmState.open, act: () => resolveConfirm(false) },
  dlgReload: { on: () => conflictDialog.open, act: () => { released(); quiet(reloadConflictedTab()); } },
  dlgOverwrite: { on: () => conflictDialog.open, act: () => { decided(); quiet(overwriteConflictedTab()); } },
  dlgDismiss: { on: () => conflictDialog.open, act: () => dismissConflict() },
  useServer: { on: () => live()?.doc?.firstAttachChoice === true, act: () => { released(); chooseFirstAttachForTab(w.tabId, "reload"); } },
  overwriteServer: { on: () => live()?.doc?.firstAttachChoice === true, act: () => { decided(); chooseFirstAttachForTab(w.tabId, "overwrite"); } },
  overwriteDisk: { on: () => live()?.diskConflicted === true && !confirmState.open, act: () => quiet(overwriteDiskConflict(w.tabId)) },
  saveHere: { on: () => Boolean(live()?.fileMissing), act: () => { decided(); quiet(saveMissingTabHere(w.tabId)); } },
  // The tab follows the file only where the server made the move: a refused
  // or failed move rekeys nothing. The tree a rename is asked from can be
  // behind the disk, so one is asked for a file that is gone too.
  rename: { on: () => live() !== undefined, act: () => {
    const from = live()!.path;
    const to = from === PATH_A ? PATH_B : PATH_A;
    ownMove(from, to, held(`MOVE ${from}`, moving(from, to), { early: true }));
  } },
  // The rename as a server of the previous release makes it: the file moves
  // without the text its session holds unwritten, and the tab goes with it.
  // The walks stay with this release's server, so only a replay asks for it.
  renameUnflushed: { on: () => {
    const t = live();
    return w.unheld && t !== undefined && w.files.has(t.path);
  }, act: () => {
    const from = live()!.path;
    const to = from === PATH_A ? PATH_B : PATH_A;
    ownMove(from, to, held(`MOVE ${from}`, () => moveUnwritten(from, to)));
  } },
  reconcileLayout: { on: () => live() !== undefined, act: () => { reconcileLayout({ k: "l", t: [] } as Parameters<typeof reconcileLayout>[0]); } },
  // -- the channels --
  dial: { weight: 3, on: () => pendingDial() !== undefined, act: () => attach(pendingDial()!) },
  ws: { weight: 2, on: () => speaking() !== undefined, act: () => deliverFrame(speaking()!) },
  // A stale answer delivered ahead of the frames the server queued before
  // it: the update it was answered for is still on its way.
  wsAnswerFirst: { on: () => (speaking()?.inbound.findIndex((f) => f.type === "push-stale") ?? -1) > 0, act: () => {
    const sock = speaking()!;
    const [answer] = sock.inbound.splice(sock.inbound.findIndex((f) => f.type === "push-stale"), 1);
    sock.inbound.unshift(answer!);
    deliverFrame(sock);
  } },
  wsAll: { weight: 3, on: () => speaking() !== undefined, act: async () => {
    for (let sock = speaking(), n = 0; sock !== undefined && n < 500; sock = speaking(), n += 1) {
      deliverFrame(sock);
      await settle(1);
    }
  } },
  srvRead: { weight: 3, on: () => unread() !== undefined, act: () => readFrame(unread()!) },
  // The server reads a socket's push before it forwards what it had queued
  // for that socket, as it does where both are ready. Where it refuses the
  // push, its close leaves those frames unsent: the refusal is all the page
  // hears on that socket.
  srvReadFirst: { on: () => { const sock = unread(); return sock !== undefined && sock.inbound.length > 0 && refusesNext(sock); }, act: () => {
    const sock = unread()!;
    sock.inbound.length = 0;
    readFrame(sock);
  } },
  drop: { on: () => openSock() !== undefined, act: () => {
    const sock = openSock()!;
    sock.inbound.length = 0;
    sock.outbound.length = 0;
    for (const s of w.sessions.values()) if (s.socks.has(sock)) detach(s, sock);
    sock.readyState = 3;
    sock.onclose?.();
  } },
  http: { weight: 3, on: () => w.http.some((h) => h.judged), act: () => deliverHttp() },
  // The next request the page sends is late on the wire: the server has it
  // only at `srvHttp`, and judges it after what happens meanwhile.
  slow: { on: () => w.slow === false, act: () => { w.slow = "late"; } },
  // The next request the page sends reaches the server at once and waits
  // there, for its body or for a lock: the server has it from then, which is
  // the time the attach fence reads, and judges it at `srvHttp`. A move so
  // held has written its session and not renamed.
  stalled: { on: () => w.slow === false, act: () => { w.slow = "stalled"; } },
  srvHttp: { weight: 2, on: () => arriving() !== undefined, act: () => arriving()!.judge() },
  // The page gives up on a request it still waits on, as the transport does
  // at its deadline. The server takes the request all the same.
  timeout: { on: () => awaited() !== undefined, act: () => awaited()!.abandon() },
  watch: { weight: 2, on: () => w.watch.length > 0, act: () => deliverWatch() },
  t1: { weight: 2, on: () => true, act: async () => { await vi.advanceTimersByTimeAsync(1000); } },
  t35: { on: () => true, act: async () => { await vi.advanceTimersByTimeAsync(35_000); } },
  // -- the server and the other writers --
  flush: { on: () => [...w.sessions.values()].some((s) => s.dirty && !s.conflicted), act: () => {
    sweep();
    for (const s of w.sessions.values()) flush(s);
  } },
  reap: { on: () => { sweep(); return [...w.sessions.values()].some((s) => s.socks.size === 0 && !s.dirty && !s.conflicted && !s.leaving); }, act: () => {
    for (const [path, s] of w.sessions) if (s.socks.size === 0 && !s.dirty && !s.conflicted && !s.leaving) w.sessions.delete(path);
  } },
  // The server closes its sessions, as at a storage reset. One in conflict
  // with the disk stays as it is: chan-server writes such a session's text to
  // its record before it closes it, says so on its sockets, and builds the
  // session again from the record, none of which the model follows.
  srvClosed: { on: () => { sweep(); return [...w.sessions.values()].some((s) => s.socks.size > 0 && !s.conflicted && !s.leaving); }, act: () => {
    for (const [path, s] of w.sessions) {
      if (s.socks.size === 0 || s.conflicted || s.leaving) continue;
      flush(s);
      fan(s, { type: "closed", reason: "reset" });
      fan(s, { type: "__close" });
      w.sessions.delete(path);
    }
  } },
  reconcileRemoved: { on: () => [...w.sessions.values()].some((s) => s.removed && w.files.has(s.path)), act: () => {
    for (const s of w.sessions.values()) if (s.removed && w.files.has(s.path)) reconcileRemoved(s);
  } },
  peer: { weight: 2, on: () => { const path = docPath(); const s = w.sessions.get(path); return w.files.has(path) && s?.removed !== true && s?.leaving !== true; }, act: () => {
    sweep();
    const path = docPath();
    let s = w.sessions.get(path);
    if (!s) {
      const file = w.files.get(path)!;
      s = new Sess(path, lf(file.text), ns(file.mtime));
      w.sessions.set(path, s);
    }
    // A line of its own at the document's start, as the edit it is.
    const line = `[P${(w.counts.P += 1)}]\n`;
    const to = line + s.text;
    noteExternal(path, s.text, to);
    const changes = ChangeSet.of({ from: 0, insert: line }, s.text.length).toJSON();
    s.log.push({ clientID: "peer", changes });
    fan(s, { type: "updates", version: s.version, epoch: s.epoch, updates: [{ clientID: "peer", changes }] });
    s.version += 1;
    s.text = to;
    s.noteText();
    s.dirty = true;
    // The peer leaves again, and the last attachment's leaving writes.
    if (s.socks.size === 0) flush(s);
  } },
  // A peer's edit inside a line: its text goes after the first character of
  // the document's last line, the line the person types above. A change of
  // the page's that reads that line's first characters as the start of a
  // line typed above it puts the peer's text in the typed line.
  peerInLine: { on: () => { const path = docPath(); const s = w.sessions.get(path); return w.files.has(path) && s?.removed !== true && s?.leaving !== true; }, act: () => {
    sweep();
    const path = docPath();
    let s = w.sessions.get(path);
    if (!s) {
      const file = w.files.get(path)!;
      s = new Sess(path, lf(file.text), ns(file.mtime));
      w.sessions.set(path, s);
    }
    const token = `[P${(w.counts.P += 1)}]`;
    const at = Math.min(s.text.lastIndexOf("\n") + 2, s.text.length);
    const to = s.text.slice(0, at) + token + s.text.slice(at);
    noteExternal(path, s.text, to);
    const changes = ChangeSet.of({ from: at, insert: token }, s.text.length).toJSON();
    s.log.push({ clientID: "peer", changes });
    fan(s, { type: "updates", version: s.version, epoch: s.epoch, updates: [{ clientID: "peer", changes }] });
    s.version += 1;
    s.text = to;
    s.noteText();
    s.dirty = true;
    // The peer leaves again, and the last attachment's leaving writes.
    if (s.socks.size === 0) flush(s);
  } },
  revert: { weight: 2, on: () => { const f = w.files.get(docPath()); return f !== undefined && w.history.some((h) => h !== f.text); }, act: () => {
    sweep();
    const path = docPath();
    const before = w.files.get(path)!.text;
    const to = last(w.history, (h) => h !== before)!;
    noteExternal(path, before, to);
    setFile(path, to);
    w.watch.push({ kind: "Modified", path });
    reconcile(path);
  } },
  extEdit: { on: () => w.files.has(docPath()), act: () => {
    sweep();
    const path = docPath();
    const before = w.files.get(path)!.text;
    const to = `[X${(w.counts.X += 1)}]\n${before}`;
    noteExternal(path, before, to);
    setFile(path, to);
    w.watch.push({ kind: "Modified", path });
    reconcile(path);
  } },
  remove: { on: () => w.files.has(docPath()), act: () => {
    sweep();
    const path = docPath();
    w.files.delete(path);
    w.watch.push({ kind: "Removed", path });
    reconcile(path);
  } },
  recreate: { on: () => !w.files.has(docPath()), act: () => {
    sweep();
    const path = docPath();
    const to = `[X${(w.counts.X += 1)}]\n${INITIAL}`;
    noteExternal(path, w.lastText.get(path) ?? "", to);
    setFile(path, to);
    w.watch.push({ kind: "Created", path });
    reconcile(path);
  } },
};

const NAMES = Object.keys(EVENTS);

// ---- the checks -------------------------------------------------------------

function checkStep(): void {
  const t = live();
  for (const x of tokensOf(t?.saved)) w.told.add(x);
  // Text a file has held was written. Text only the server's document holds
  // is taken and not written: it is kept while that document is the one at
  // the tab's path, which the tab shows and its session answers for, or
  // while no tab is open. A document at a path the tab has left is not one
  // the person can reach, and the file that went with the tab may never
  // hold its text.
  // Text another writer took out of a document, or took apart by an edit
  // inside it, is gone by that writer's hand.
  for (const f of w.files.values()) for (const x of tokensOf(f.text)) w.landed.add(x);
  const taken = new Set<string>();
  for (const s of w.sessions.values()) {
    if (t === undefined || s.path === t.path) for (const x of tokensOf(s.text)) taken.add(x);
  }
  const removed = (x: string) => [...w.ext.values()].some((did) => did.get(x) === "removed");
  const held = tabTokens();
  for (const x of held) w.shown.add(x);
  for (const path of [PATH_A, PATH_B]) for (const x of tokensOf(readEditorBuffer(path)?.content)) held.add(x);
  for (const x of w.typed) {
    if (held.has(x) || w.landed.has(x) || taken.has(x) || w.released.has(x) || removed(x)) continue;
    violate("kept", `${x} is in no editor, tab, file or recovery copy, nor in the server's document at the tab's path, and no answer gave it up`);
  }
  // The word that a file went is of the path it went from: a tab is missing
  // its file only at a path that has had none since the tab took it.
  for (const tab of fileTabs()) {
    const was = w.at.get(tab.id);
    const here = was?.path === tab.path ? was : { path: tab.path, without: false, missing: false };
    // A session a move has written and marked answers as one whose file is
    // gone from then on, before the rename: a page told so believes it.
    if (!w.files.has(tab.path) || w.sessions.get(tab.path)?.leaving === true) here.without = true;
    w.at.set(tab.id, here);
    const missing = Boolean(tab.fileMissing);
    if (missing && !here.without) {
      violate("missing", `the tab at ${tab.path} says its file is gone, and a file has been there since the tab took that path`);
    }
    // The server says `removed` on the path a move vacates before it answers
    // the move, and a read of that path finds nothing there: the page that
    // asked for the move takes neither as its file gone.
    if (missing && !here.missing && leaving(tab.path) && w.took.has(tab.path)) {
      violate("missing", `the tab at ${tab.path} came to say its file is gone, which the page's own move took, while that move was on its way`);
    }
    here.missing = missing;
  }
  // Text another writer put in as well is in twice by two writers' hands,
  // which no mapping of one edit over another collapses.
  const texts: [string, string][] = [...[...w.sessions.values()].map((s): [string, string] => [s.path, s.text]),
    ...[...w.files].map(([path, f]): [string, string] => [path, f.text])];
  for (const [path, text] of texts) {
    const seen = new Set<string>();
    for (const x of tokensOf(text)) {
      if (seen.has(x) && w.ext.get(path)?.get(x) !== "added") violate("doubled", `${x} is twice in ${JSON.stringify(text)}`);
      seen.add(x);
    }
  }
}

/// Let every channel go quiet: deliver what is queued, let the server read
/// and write, and let the page's timers run.
async function quiesce(): Promise<void> {
  const pump = async (): Promise<void> => {
    for (let i = 0; i < 200 && w.violation === null; i += 1) {
      sweep();
      const dial = pendingDial();
      const sock = speaking();
      const removed = [...w.sessions.values()].find((s) => s.removed && w.files.has(s.path));
      if (dial) attach(dial);
      else if (sock) deliverFrame(sock);
      else if (unread()) readFrame(unread()!);
      else if (arriving()) arriving()!.judge();
      else if (w.http.length > 0) deliverHttp();
      else if (w.watch.length > 0) deliverWatch();
      else if (removed) reconcileRemoved(removed);
      else if ([...w.sessions.values()].some((s) => s.dirty && !s.conflicted)) for (const s of w.sessions.values()) flush(s);
      else return;
      await settle(1);
      checkStep();
      w.step += 1;
    }
  };
  const pass = async (ms: number): Promise<void> => {
    w.step += 1;
    await vi.advanceTimersByTimeAsync(ms);
  };
  for (let round = 0; round < 3 && w.violation === null; round += 1) {
    await pump();
    await pass(1000);
    await pump();
    await pass(35_000);
    await pump();
  }
  await settle();
}

/// A tab that reads saved shows text the file has held, its editor shows
/// that text, and its file is there: a tab whose file is gone says so. So
/// does a sibling on the same file.
function checkSaved(): void {
  if (paneMode.active) return;
  for (const t of fileTabs()) checkTabSaved(t);
}

function checkTabSaved(t: FileTab): void {
  const readsSaved = !isDirty(t) && !t.loading && !t.error && !t.saveError && !t.fileMissing && !t.externalChange &&
    !t.diskConflicted && t.unresolvedLivePush !== true && t.doc?.firstAttachChoice !== true &&
    !(conflictDialog.open && conflictDialog.tabId === t.id) && !confirmState.open;
  if (!readsSaved) return;
  // A tab with no session hears of no write chan-server makes itself, so it
  // can read saved over a file another window's save has moved on, and its
  // next save meets that file as the write conflict. What it must not do is
  // read saved over text the file never held.
  const editor = viewOf(t.id)?.state.doc.toString();
  if (!w.files.has(t.path)) {
    return violate("saved", `the tab reads saved holding ${JSON.stringify(t.content)} over a file that is gone`);
  }
  if (!w.history.some((text) => lf(text) === lf(t.content))) {
    return violate("saved", `the tab reads saved holding ${JSON.stringify(t.content)}, which the file never held; the file holds ${JSON.stringify(w.files.get(t.path)?.text ?? null)}`);
  }
  if (editor !== undefined && editor !== lf(t.content)) {
    violate("saved", `the tab reads saved holding ${JSON.stringify(t.content)} while its editor shows ${JSON.stringify(editor)}`);
  }
}

/// A tab missing its file whose Save here is held, with the file still gone,
/// holds it for a push in doubt. That is so only where a push the page sent
/// got no answer the page could hear, and not where the page itself stopped
/// listening on hearing the file went.
function checkAvail(): void {
  const t = live();
  if (!t || paneMode.active || !t.fileMissing || w.files.has(t.path) || t.loading) return;
  if (confirmState.open || (conflictDialog.open && conflictDialog.tabId === t.id)) return;
  if (!isDocSavePaused(t)) return;
  if (!w.socks.some((s) => s.pushes > s.answers)) {
    return violate("avail", "the tab is missing its file and Save here is held, though every push the page sent was answered");
  }
  if (w.leftAtRemoved) {
    violate("avail", "the tab is missing its file and Save here is held: the page closed its socket on hearing the file went, with a push it had sent unanswered");
  }
}

// ---- running a schedule -----------------------------------------------------

type Outcome = { schedule: string[]; violation: Violation | null; hiddenUi: boolean };

/// What every schedule shares: the fake clock, the model server behind the
/// page's requests and sockets, and a fixed `Math.random`, which the page's
/// reconnect backoff reads. Each reaches the world of the schedule that is
/// running.
function install(): void {
  vi.useFakeTimers();
  vi.spyOn(Math, "random").mockReturnValue(0.5);
  localStorage.setItem("chan.docsync", "1");
  installDemoWorkspace({ metadata: { workspaceRoot: "demo", label: "demo", generatedAt: 1_700_000_000_000, fileCount: 1, textCount: 1 },
    files: [{ path: PATH_A, kind: "document", size: INITIAL.length, mtime: 1, content: INITIAL }] });
  setSocketFactory((url) => new Sock(url) as unknown as WebSocket);
  vi.spyOn(console, "warn").mockImplementation(() => {});
  vi.spyOn(console, "error").mockImplementation(() => {});
  vi.spyOn(api, "write").mockImplementation((path, content, mtimeNs, mtime, version, loaded, epoch, ifAbsent) =>
    held(`PUT ${path}`, (arrivedAt) => put(path, content, mtimeNs ?? null, mtime ?? null, version ?? null, loaded ?? null, epoch ?? null, ifAbsent === true, arrivedAt)) as ReturnType<typeof api.write>);
  vi.spyOn(api, "read").mockImplementation((path) => held(`GET ${path}`, () => get(path)) as ReturnType<typeof api.read>);
  vi.spyOn(api, "readStream").mockImplementation((path, opts) =>
    held(`GET ${path}`, () => get(path), { signal: opts?.signal }) as ReturnType<typeof api.readStream>);
  vi.spyOn(api, "resolveSessionConflict").mockImplementation((path, action, over) => {
    const seen = { shown: new Set([...w.shown, ...tabTokens()]), heard: new Set(w.heard) };
    return held(`${action === "overwrite" ? "OVERWRITE" : "RELOAD"} ${path}`, () => resolve(path, action, over ?? null, seen)) as ReturnType<typeof api.resolveSessionConflict>;
  });
  vi.spyOn(api, "remove").mockImplementation((path, opts) => held(`DELETE ${path}`, () => remove(path, opts?.ifEmpty === true)) as ReturnType<typeof api.remove>);
  vi.spyOn(api, "move").mockImplementation((from, to) => held(`MOVE ${from}`, moving(from, to), { early: true }) as unknown as ReturnType<typeof api.move>);
  vi.spyOn(api, "search").mockResolvedValue([]);
}

function uninstall(): void {
  setSocketFactory(null);
  uninstallDemoWorkspace();
  localStorage.clear();
  vi.restoreAllMocks();
  vi.useRealTimers();
}

async function begin(): Promise<void> {
  w = new World(`t${(runs += 1)}`);
  for (const path of [PATH_A, PATH_B]) localStorage.removeItem(bufferKey(path));
  resetLayout([fileTab({ id: w.tabId, path: PATH_A, mode: "source", content: INITIAL, saved: INITIAL, savedMtime: 1, savedMtimeNs: ns(1) })]);
  target = document.body.appendChild(document.createElement("div"));
  app = mount(Harness, { target });
  await settle();
}

async function end(): Promise<void> {
  if (app) unmount(app);
  app = null;
  target?.remove();
  target = null;
  cancelPaneMode();
  // A schedule that stops at a broken rule leaves its requests unanswered:
  // the page is told that every move still out has ended, so nothing of this
  // schedule's is left in the page's state for the next.
  w.over = true;
  for (const [from, count] of w.moves) for (let i = 0; i < count; i += 1) ownMoveIsOut([from], false);
  w.moves.clear();
  resetDocSyncForTests();
  if (confirmState.open) resolveConfirm(false);
  dismissConflict();
  clearRecentlyClosedTabsForTest();
  forgetFileChecksForTests();
  vi.clearAllTimers();
  dropEditorStyles();
}

/// CodeMirror keeps one style sheet per document and adds each editor's
/// theme to it, and jsdom parses the whole sheet again at every addition, so
/// a file that mounts thousands of editors would spend its time there. The
/// sheet goes with the editor it was for.
function dropEditorStyles(): void {
  const root = document as unknown as Record<symbol, { styleTag?: HTMLStyleElement } | undefined>;
  for (const key of Object.getOwnPropertySymbols(root)) {
    if (key.description !== "styleSet") continue;
    root[key]?.styleTag?.remove();
    delete root[key];
  }
}

/// Run a schedule: `next` names each step's event from those that can
/// happen, or null to stop. Then every channel goes quiet and the end is
/// checked.
async function run(next: (enabled: string[], step: number) => string | null | undefined, steps: number): Promise<Outcome> {
  const schedule: string[] = [];
  await begin();
  try {
    for (let step = 0; step < steps && w.violation === null; step += 1) {
      const name = next(NAMES.filter((n) => EVENTS[n]!.on()), step);
      if (name === null) break;
      if (name === undefined) continue;
      schedule.push(name);
      w.step += 1;
      await EVENTS[name]!.act();
      await settle();
      checkStep();
    }
    if (w.violation === null) {
      await quiesce();
      checkStep();
      if (w.violation === null) checkSaved();
      if (w.violation === null) checkAvail();
    }
  } catch (e) {
    violate("threw", (e as Error).stack ?? String(e));
  }
  const outcome = { schedule, violation: w.violation, hiddenUi: w.hiddenUi };
  await end();
  return outcome;
}

/// Run a list of events, skipping those that cannot happen where they fall.
/// An event written with a leading "!" is let through where the walks hold
/// it back (`renameUnflushed`, in `EVENTS`).
function replay(events: readonly string[]): Promise<Outcome> {
  return run((enabled, step) => {
    if (step >= events.length) return null;
    const name = events[step]!;
    if (name.startsWith("!")) {
      w.unheld = true;
      const can = EVENTS[name.slice(1)]!.on();
      w.unheld = false;
      return can ? name.slice(1) : undefined;
    }
    return enabled.includes(name) ? name : undefined;
  }, events.length + 1);
}

function mulberry(seed: number): () => number {
  let a = seed >>> 0;
  return () => {
    a = (a + 0x6d2b79f5) >>> 0;
    let t = a;
    t = Math.imul(t ^ (t >>> 15), t | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

/// Where a walk starts: the tab attached and in step with the server, or
/// before its first dial, each in Hybrid Nav or out of it.
const STARTS: readonly (readonly string[])[] = [
  ["dial", "wsAll"],
  ["dial", "wsAll", "enter"],
  ["dial", "wsAll", "type", "srvRead", "wsAll"],
  ["dial", "wsAll", "enter", "peer", "wsAll"],
  ["dial", "wsAll", "srvClosed", "wsAll"],
  ["dial", "wsAll", "srvClosed", "wsAll", "enter"],
  [],
  ["enter"],
  // The socket lost over text the server has not taken, in the mode and out.
  ["dial", "wsAll", "drop", "type"],
  ["dial", "wsAll", "enter", "peer", "wsAll", "drop"],
  // The file gone under an attached tab, and under one with no session.
  ["dial", "wsAll", "remove", "wsAll"],
  ["dial", "wsAll", "srvClosed", "wsAll", "remove", "watch", "t1", "http"],
  // Text the server holds unwritten, met by another program's write.
  ["dial", "wsAll", "type", "srvRead", "wsAll", "revert", "wsAll"],
];

/// A random walk of `steps` events from one of the starts.
function walk(seed: number, steps: number): Promise<Outcome> {
  const random = mulberry(seed);
  const start = STARTS[seed % STARTS.length]!;
  return run((enabled, step) => {
    if (step < start.length) return enabled.includes(start[step]!) ? start[step] : undefined;
    const total = enabled.reduce((sum, n) => sum + (EVENTS[n]!.weight ?? 1), 0);
    let pick = random() * total;
    for (const n of enabled) {
      pick -= EVENTS[n]!.weight ?? 1;
      if (pick < 0) return n;
    }
    return enabled.at(-1);
  }, start.length + steps);
}

/// A schedule this one shrinks to that still breaks the same rule: runs of
/// events are dropped, from half the schedule down to single events, until
/// no single event can go.
async function minimise(failing: Outcome): Promise<Outcome> {
  let best = failing;
  for (let size = Math.max(1, best.schedule.length >> 1); size >= 1; size >>= 1) {
    for (let again = true; again;) {
      again = false;
      for (let from = best.schedule.length - size; from >= 0; from -= size) {
        const trial = await replay(best.schedule.filter((_, at) => at < from || at >= from + size));
        if (trial.violation?.rule === best.violation!.rule && trial.schedule.length < best.schedule.length) {
          best = trial;
          again = size === 1;
        }
      }
    }
  }
  return best;
}

/// Whether `inner`'s events occur in `outer` in order.
function within(inner: readonly string[], outer: readonly string[]): boolean {
  let at = 0;
  for (const name of outer) if (at < inner.length && name === inner[at]) at += 1;
  return at === inner.length;
}

const render = (o: Outcome): string =>
  `${o.violation!.rule}${o.hiddenUi ? " (hidden editor)" : ""}: ${o.schedule.join(" ")} :: ${o.violation!.detail.split("\n")[0]}`;

/// What a schedule's state looks like to the search: enough of the tab, the
/// server and the queues to tell states apart, and nothing of the texts but
/// how they relate.
function signature(): string {
  const t = live();
  const path = docPath();
  const file = w.files.get(path);
  const session = w.sessions.get(path);
  const sock = openSock();
  const other = sibling();
  return JSON.stringify([
    paneMode.active,
    t === undefined ? null : [t.path, t.doc?.state ?? null, t.doc?.firstAttachChoice === true, t.loading, Boolean(t.fileMissing),
      t.externalChange === true, t.diskConflicted === true, t.unresolvedLivePush === true, t.unresolvedLiveSave === true,
      Boolean(t.saveError), t.createOnly === true, t.authorityVersion != null, t.savedMtimeNs != null, t.content === t.saved,
      file !== undefined && lf(t.saved) === file.text, file !== undefined && lf(t.content) === file.text,
      view()?.state.doc.toString() === lf(t.content)],
    session === undefined ? null : [session.dirty, session.conflicted, session.removed, session.leaving, session.socks.size > 0,
      session.text === file?.text, session.text === lf(t?.content ?? "")],
    other === undefined ? null : [other.path, other.doc?.state ?? null, other.content === other.saved, other.content === t?.content],
    file !== undefined, w.http.map((h) => `${h.label}${h.judged ? "" : "?"}${h.abandoned ? "!" : ""}`), w.slow, w.watch.map((n) => n.kind),
    sock?.inbound.map((f) => f.type) ?? null,
    unread() !== undefined, pendingDial() !== undefined, confirmState.open ? confirmState.title : null,
    conflictDialog.open ? conflictDialog.kind : null,
  ]);
}

/// A search guided by the states it reaches: it keeps each schedule that
/// ended in a state no kept schedule had reached, and extends kept schedules
/// by a few random events. Returns the schedules that broke a rule.
async function search(seed: number, rounds: number, stride: number): Promise<{ failing: Outcome[]; states: number }> {
  const random = mulberry(seed);
  const corpus: string[][] = STARTS.map((start) => [...start]);
  const seen = new Set<string>();
  const failing: Outcome[] = [];
  for (let round = 0; round < rounds; round += 1) {
    const prefix = corpus[Math.floor(random() * corpus.length)]!;
    const reached: { at: number; sig: string }[] = [];
    const o = await run((enabled, step) => {
      if (step > prefix.length) reached.push({ at: step, sig: signature() });
      if (step >= prefix.length + stride) return null;
      if (step < prefix.length) return enabled.includes(prefix[step]!) ? prefix[step] : undefined;
      const total = enabled.reduce((sum, n) => sum + (EVENTS[n]!.weight ?? 1), 0);
      let pick = random() * total;
      for (const n of enabled) {
        pick -= EVENTS[n]!.weight ?? 1;
        if (pick < 0) return n;
      }
      return enabled.at(-1);
    }, prefix.length + stride + 1);
    if (o.violation !== null) {
      failing.push(o);
      continue;
    }
    // The schedule holds only the events that ran, so a state reached at
    // step `at` is the state after the first `ran` of them.
    const skipped = prefix.length + stride - o.schedule.length;
    for (const { at, sig } of reached) {
      if (seen.has(sig)) continue;
      seen.add(sig);
      if (at - skipped <= DEPTH) corpus.push(o.schedule.slice(0, Math.max(0, at - skipped)));
    }
  }
  return { failing, states: seen.size };
}

/// The bounds. A walk is `STEPS` random events from a start; a search runs
/// `ROUNDS` schedules, each a kept schedule of at most `DEPTH` events and
/// `STRIDE` more. Of the schedules that break a rule, up to `MINIMISED` of
/// each run are minimised, shortest first, skipping one that holds a
/// minimised schedule's events in order; the rest are counted.
const WALKS = 600;
const STEPS = 14;
const ROUNDS = 2500;
const STRIDE = 4;
const DEPTH = 24;
const MINIMISED = 16;
const SEEDS = [1, 2];

async function report(failing: Outcome[]): Promise<{ failing: number; counts: Record<string, number>; minimal: string[] }> {
  failing.sort((a, b) => a.schedule.length - b.schedule.length);
  const minimal: Outcome[] = [];
  for (const o of failing) {
    if (minimal.length >= MINIMISED) break;
    if (minimal.some((m) => m.violation!.rule === o.violation!.rule && within(m.schedule, o.schedule))) continue;
    const m = await minimise(o);
    if (!minimal.some((seen) => seen.schedule.join(" ") === m.schedule.join(" "))) minimal.push(m);
  }
  const counts: Record<string, number> = {};
  for (const o of failing) counts[o.violation!.rule] = (counts[o.violation!.rule] ?? 0) + 1;
  return { failing: failing.length, counts, minimal: minimal.map(render) };
}

beforeAll(install);
afterEach(async () => {
  if (app) await end();
});
afterAll(uninstall);

describe("the explorer runs what it is given", () => {
  test("the same schedule runs the same way twice", async () => {
    const events = ["dial", "wsAll", "type", "srvRead", "wsAll", "enter", "peer", "wsAll", "commit", "flush", "wsAll"];
    const first = await replay(events);
    const second = await replay(events);
    expect(second).toEqual(first);
    expect(first).toEqual({ schedule: events, violation: null, hiddenUi: false });
  });

  test("the model server's change of a text it learned whole turns one text into the other, by whole lines", () => {
    const texts = ["", "hello", "hello\n[T1]", "[P1]\nhello", "[P1]\nhello\n[T1]", "[X1]\n[P1]\nhello", "hello\n[T1]\n[T2]", "a\nb\nc", "a\nx\nc", "a\nc", "\n"];
    for (const from of texts) {
      for (const to of texts) {
        const changes = ChangeSet.fromJSON(replace(from, to));
        expect(changes.apply(Text.of(from.split("\n"))).toString()).toBe(to);
        // Nothing but whole lines is replaced: what stays is a run of lines.
        changes.iterChangedRanges((fromA, toA) => {
          const before = from.slice(0, fromA);
          const after = from.slice(toA);
          expect(before === "" || before.endsWith("\n") || after === "" || after.startsWith("\n")).toBe(true);
        });
      }
    }
  });

  // As chan-server judges a write no session takes
  // (`creates_only_without_a_session`): create only where asked, and where
  // the write names a session's version or object but no file time and no
  // base text; a write that names nothing at all overwrites.
  test("the model's files route creates only where chan-server does, and a bare write overwrites", async () => {
    await begin();
    const refusedBy = (write: () => unknown): unknown => { try { write(); return null; } catch (e) { return e; } };
    const tick = () => (w.ticks += 1);
    const asked = refusedBy(() => put(PATH_A, "asked", null, null, null, null, null, true, tick()));
    const versioned = refusedBy(() => put(PATH_A, "versioned", null, null, 3, null, null, false, tick()));
    const bare = refusedBy(() => put(PATH_A, "bare", null, null, null, null, null, false, tick()));
    const file = w.files.get(PATH_A)?.text;
    w.files.delete(PATH_A);
    const created = put(PATH_A, "created", null, null, 3, null, null, false, tick());
    await end();

    expect({ asked, versioned, bare, file, created: created.authority_version, after: w.files.get(PATH_A)?.text }).toEqual({
      asked: expect.objectContaining({ status: 409 }), versioned: expect.objectContaining({ status: 409 }), bare: null,
      file: "bare", created: null, after: "created",
    });
  });

  test("the model's move refuses over unwritten edits before it looks for a file, naming the whole path, and marks nothing", async () => {
    await begin();
    // A session that holds text over a file another program removed.
    const s = new Sess(PATH_A, "hello\n[T1]", null);
    s.dirty = true;
    s.conflicted = true;
    w.sessions.set(PATH_A, s);
    w.files.delete(PATH_A);
    let refused: unknown;
    try { moveBegins(PATH_A, PATH_B); } catch (e) { refused = e; }
    await end();

    expect(refused).toMatchObject({ status: 409, data: { code: "unwritten_edits", paths: [PATH_A] } });
    expect({ names: (refused as Error).message.includes(PATH_A), leaving: s.leaving, removed: s.removed }).toEqual({
      names: true, leaving: false, removed: false,
    });
  });

  // The fence reads when a write reached the server, not when the page sent
  // it: the same write is refused where it waited at the server from before
  // the snapshot, and judged by the text it names where it arrived after.
  test.each([
    ["stalled at the server from before a session's snapshot is refused by the attach fence", "stalled", INITIAL],
    ["late on the wire, reaching the server after that snapshot, is judged by the text it names and taken", "slow", `${INITIAL}\n[T1]`],
  ])("a write %s", async (_what, how, file) => {
    const o = await replay(`dial wsAll srvClosed wsAll sibling http http ${how} type save dial srvHttp`.split(" "));
    expect({ violation: o.violation, ran: o.schedule.includes(how), file: w.files.get(PATH_A)?.text }).toEqual({ violation: null, ran: true, file });
  });

  // As chan-server does, the model refuses a push into a session a move has
  // written and not yet renamed as `moving`, and the page sends the edit
  // again where the move leaves it.
  test("the model refuses a push in a move's mark as moving, and the edit lands once", async () => {
    const o = await replay("dial wsAll stalled rename type srvRead wsAll srvHttp wsAll http dial wsAll srvRead wsAll".split(" "));
    expect({ violation: o.violation, refusals: w.refusals, moved: w.files.get(PATH_B)?.text }).toEqual({
      violation: null, refusals: ["moving"], moved: "hello\n[T1]",
    });
  });

  // As chan-server does, the model refuses an Overwrite that names a disk
  // side its conflict no longer holds: one chosen before another program's
  // write that the conflict took in, whose frame has not reached the page.
  // The page reads, asks again over the side that read names, and that yes
  // writes the session's text.
  test("the model refuses an Overwrite chosen before its conflict took in another side, and the page asks again over the read's", async () => {
    const o = await replay("dial wsAll type srvRead wsAll extEdit wsAll overwriteDisk slow yes extEdit srvHttp http http yes http wsAll".split(" "));
    expect({ violation: o.violation, staleSides: w.staleSides, file: w.files.get(PATH_A)?.text, conflicted: w.sessions.get(PATH_A)?.conflicted })
      .toEqual({ violation: null, staleSides: 1, file: "hello\n[T1]", conflicted: false });
  });

  test("an edit typed, taken and written leaves the tab saved over the file's text", async () => {
    const o = await replay(["dial", "wsAll", "type", "srvRead", "wsAll", "flush", "wsAll"]);
    expect(o.violation).toBeNull();
  });
});

/// Schedules that each break no rule, by what they put the tab through.
const SCHEDULES: Record<string, readonly string[]> = {
  "text that reaches an editor Hybrid Nav hides is the tab's at either end of the mode": [
    "dial srvClosed wsAll enter type escape",
    "rename dial wsAll enter type escape",
    "rename save http enter type escape",
    "type rename close http enter type escape",
    "dial drop rename http enter type escape",
    "enter dial drop commit enter type escape",
    "remove dial wsAll enter type escape",
    "enter reload http http type escape",
    "enter extEdit t35 watch bannerReload http type escape",
    "rename enter reload type recreate",
    "dial wsAll enter peer wsAll drop type revert watch reload yes http commit save http",
  ],
  "a tab moved to another pane, swapped in Hybrid Nav's draft or opened a second time is one text": [
    // A move in the layout during the mode, then text in the hidden editor.
    "dial wsAll enter layoutMove type escape",
    "dial wsAll enter layoutMove type commit",
    "enter layoutMove type escape type",
    "dial wsAll enter type layoutMove type escape srvRead wsAll",
    // A move outside the mode mounts the editor again, with a push waiting.
    "dial wsAll type layoutMove srvRead wsAll",
    "dial wsAll type layoutMove typeAbove srvRead wsAll srvRead wsAll",
    "dial wsAll layoutMove type srvRead wsAll enter layoutMove type commit srvRead wsAll",
    // A swap in the draft draws the tab in a pane only the draft has.
    "dial wsAll enter splitDraft swap type escape",
    "dial wsAll enter splitDraft swap type commit srvRead wsAll",
    "dial wsAll type enter splitDraft swap srvRead wsAll escape",
    "dial wsAll enter splitDraft swap type swap type escape",
    "dial wsAll enter splitDraft swap close escape",
    // The file open twice: the sibling takes what the server takes.
    "dial wsAll sibling http http dial wsAll type srvRead wsAll flush wsAll",
    "sibling http http type save http",
    "dial wsAll sibling http http dial wsAll enter swap type escape",
    "dial wsAll sibling http http dial wsAll enter swap type commit srvRead wsAll",
    "dial wsAll sibling http http dial wsAll type drop typeAbove t1 dial wsAll",
  ],
  "text typed while a Reload's request is still on its way to the server is not taken by that Reload": [
    "slow reload type",
    "type reload slow yes type",
    "type reload slow yes typeAbove",
    "dial peer wsAll reload slow yes type",
    "dial wsAll slow reload type srvRead wsAll srvHttp http wsAll",
    "dial wsAll slow reload type srvHttp http wsAll srvRead wsAll",
    // The tab renamed away and back while the request is out: the session
    // that takes it at the path again is another object.
    "type reload slow yes rename http rename typeInLine http",
  ],
  "a Reload answered after a rename took the tab from its path reads nothing of the path the tab left": [
    // No session holds the path the request names, so the page falls back to
    // a load: of a path with no file, and of one another program put a file
    // at, while the tab's session at its new path holds text it has taken.
    "slow reload rename http srvHttp http",
    "slow reload rename recreate http dial wsAll type srvRead wsAll extEdit srvHttp http http type dial wsAll overwriteServer",
    // The missing-file check's read of the path the tab left.
    "dial wsAll srvClosed wsAll type remove watch slow t1 recreate rename http srvHttp http",
  ],
  "a second tab of the file typed in while a resolution's request is out keeps what was typed": [
    // The dialog's Use disk text, asked from a tab whose session had ended.
    "dial wsAll srvClosed wsAll sibling http http dial wsAll peer extEdit wsAll type save http slow dlgReload siblingType srvRead wsAll srvHttp wsAll http",
    "dial wsAll srvClosed wsAll sibling http http dial wsAll peer extEdit wsAll type save http stalled dlgReload siblingType srvRead wsAll srvHttp wsAll http",
    "dial wsAll srvClosed wsAll sibling http http dial wsAll peer extEdit wsAll type save http slow dlgOverwrite siblingType srvRead wsAll srvHttp wsAll http",
    // Reload from disk and Overwrite disk, asked from one of two attached tabs.
    "dial wsAll sibling http http dial wsAll slow reload siblingType srvRead wsAll srvHttp http wsAll",
    "dial wsAll sibling http http dial wsAll type srvRead wsAll slow reload yes siblingType srvRead wsAll srvHttp http wsAll",
    "dial wsAll sibling http http dial wsAll type srvRead wsAll extEdit wsAll slow overwriteDisk yes siblingType srvRead wsAll srvHttp wsAll http",
    "dial wsAll sibling http http dial wsAll siblingType srvRead wsAll flush wsAll",
  ],
  "a resolution's request the page gave up on is still the server's to take, and takes nothing typed since": [
    "dial wsAll type srvRead wsAll slow reload yes timeout type srvRead wsAll srvHttp wsAll",
    "dial wsAll type srvRead wsAll slow reload yes timeout srvHttp wsAll type srvRead wsAll",
    "dial wsAll slow reload timeout type srvHttp srvRead wsAll",
    "dial wsAll type srvRead wsAll extEdit wsAll slow overwriteDisk yes timeout type srvRead wsAll srvHttp wsAll",
    "dial wsAll type srvRead wsAll extEdit wsAll stalled overwriteDisk yes timeout srvHttp wsAll",
    "dial wsAll srvClosed wsAll extEdit type save http slow dlgReload timeout type srvHttp",
    // A tab whose session has not heard the server names no version and has
    // shown none of the session's text: its Reload is not sent, so no request
    // the page gave up on reaches the server after what is typed.
    "slow reload type timeout",
    "stalled reload timeout type",
    "t35 type reload slow yes timeout t35 typeInLine",
    // The same while Reload from disk asks over a missing file's text, and a
    // session takes the file another save put back, and a peer edits it.
    "dial remove wsAll save reload http dial peer yes",
    "dial remove wsAll save http dial peer reload",
    "dial remove wsAll save slow http reload dial peer",
  ],
  "a move's own removed, heard before the move is answered, marks nothing, and what is typed meanwhile goes with the tab": [
    // The removed first, then the answer.
    "dial wsAll rename wsAll http dial wsAll",
    "dial wsAll type srvRead wsAll rename wsAll http dial wsAll",
    "dial wsAll rename wsAll type http dial wsAll srvRead wsAll",
    "dial wsAll rename wsAll t35 http dial wsAll",
    // A push the server reads after the rename, in the session that let its
    // file go.
    "dial wsAll rename type srvRead wsAll http dial wsAll srvRead wsAll",
    "dial wsAll rename type srvReadFirst wsAll http dial wsAll srvRead wsAll",
    // A push the server reads after the move's write and before its rename.
    "dial wsAll type stalled rename srvRead wsAll srvHttp http dial wsAll srvRead wsAll",
    "dial wsAll stalled rename type srvRead wsAll srvHttp wsAll http dial wsAll srvRead wsAll",
    "dial wsAll stalled rename type srvRead srvHttp http wsAll dial wsAll srvRead wsAll",
    "dial wsAll slow rename type srvHttp srvRead wsAll srvHttp http dial wsAll srvRead wsAll",
    // Two tabs of the file, each with its session at the path the file left.
    "dial wsAll sibling http http dial wsAll stalled rename type siblingType srvRead srvRead wsAll srvHttp wsAll http dial dial wsAll srvRead srvRead wsAll",
    // Hybrid Nav up while the move is on its way.
    "dial wsAll enter stalled rename type srvRead wsAll srvHttp http commit dial wsAll srvRead wsAll",
  ],
  "a move that fails after its write, or that another program's change meets before its rename, leaves the tab with its text": [
    // The file removed before the rename: the move fails, and the session it
    // had marked meets the removal.
    "dial wsAll stalled rename remove srvHttp http wsAll watch",
    "dial wsAll stalled rename type srvRead wsAll remove srvHttp http wsAll",
    "dial wsAll type srvRead wsAll stalled rename remove srvHttp wsAll http",
    // Another program's write before the rename goes with the file.
    "dial wsAll stalled rename extEdit srvHttp http dial wsAll",
    "dial wsAll stalled rename type srvRead wsAll extEdit srvHttp http dial wsAll srvRead wsAll",
    // A file at the destination: the rename fails and the session is as it was.
    "dial wsAll rename http rename http",
    "rename http stalled rename recreate type srvHttp http",
    // A move of a file that is gone: refused over the text its session holds
    // unwritten, or not found.
    "dial wsAll type srvRead wsAll remove wsAll rename http",
    "dial wsAll remove wsAll rename http",
    "remove rename http",
  ],
  "a read that finds nothing at a path the page's own move took the file from marks no tab missing the file it went with": [
    // A classic save refused for a file that is gone, whose check of the path
    // is answered after the move's answer took the tab on.
    "rename save",
    "type rename close",
    "type rename moveOut",
    "save rename",
    // A second tab's first load, which reaches the server after the rename.
    "stalled sibling rename",
    "slow sibling rename",
    "dial wsAll slow sibling rename http srvHttp http http",
    // A load of a file that was gone before the move was asked for.
    "remove watch t35 rename",
    "extEdit remove t35 watch bannerReload rename",
    // A check of the path asked before another move of the page's renamed
    // the file away, and answered while that move is on its way.
    "dial srvClosed wsAll remove save http rename recreate rename",
    "dial wsAll slow srvClosed rename stalled ws timeout remove rename recreate",
    // A check asked before the tab followed a rename away and one back, and
    // answered after: it read a path the tab has left and come back to.
    "dial srvClosed wsAll typeInLine rename close slow http rename http",
  ],
  "a move's answer ends a word that the file went, and a tab whose load failed still reads as failed": [
    // A second tab's first load got no answer and failed, holding no text,
    // before the page's own move of the file was answered.
    "t35 sibling t35 dial drop rename",
  ],
  "a move whose answer the page gave up on leaves the tab at its path, told whether its file is there": [
    // The move still waits at the server, its session written and marked,
    // when the page gives up: a push is refused as into a file that is gone.
    "dial type stalled rename timeout",
    "dial stalled rename type timeout",
    "dial wsAll rename wsAll timeout t1 dial wsAll",
    "dial wsAll rename timeout wsAll",
    "dial wsAll stalled rename timeout srvHttp wsAll",
    "dial wsAll stalled rename type srvRead wsAll timeout srvHttp t1 dial wsAll",
    "dial wsAll rename type srvRead wsAll timeout t1 dial wsAll",
    // A tab with no session hears of its move only from the files route.
    "dial wsAll srvClosed wsAll rename watch timeout http",
    "dial wsAll srvClosed wsAll stalled rename timeout srvHttp watch t1 http",
    "rename watch timeout http",
  ],
  "a stale answer heard before the update it names sends nothing until that update is heard": [
    // The update touches none of the lines the tab's edit replaces.
    "type dial ws ws peer srvRead wsAnswerFirst wsAll srvRead wsAll",
    "type dial ws ws peerInLine srvRead wsAnswerFirst wsAll srvRead wsAll",
    "type dial ws ws extEdit srvRead wsAnswerFirst wsAll srvRead wsAll",
    "dial wsAll type remount typeAbove srvRead wsAll peer srvRead wsAnswerFirst wsAll srvRead wsAll",
    // The update is to a line the tab's edit replaces.
    "typeInLine dial ws ws peerInLine srvRead wsAnswerFirst wsAll",
    "typeInLine dial ws ws peerInLine srvRead wsAnswerFirst wsAll overwriteServer srvRead wsAll",
    "typeInLine dial ws ws peerInLine srvRead wsAnswerFirst wsAll useServer",
    "type dial ws ws revert srvRead wsAnswerFirst wsAll",
    // The same typing carried by collab.
    "dial wsAll type peer srvRead wsAnswerFirst wsAll srvRead wsAll",
  ],
  "a request the server judges after what came while it was on its way": [
    "slow reload extEdit srvHttp http",
    "slow reload type srvHttp extEdit http",
    "dial wsAll srvClosed wsAll slow type save extEdit srvHttp http",
    "dial wsAll srvClosed wsAll slow type save extEdit srvHttp http dlgOverwrite http",
    "dial wsAll slow rename type srvRead wsAll srvHttp http dial wsAll",
    "dial wsAll type srvRead wsAll extEdit wsAll slow overwriteDisk yes extEdit srvHttp wsAll http",
    // The attach fence: a sibling's session attaches while the tab's write
    // waits at the server, and the write is refused as one that reached the
    // server before that snapshot.
    "dial wsAll srvClosed wsAll sibling http http stalled type save dial srvHttp http",
    "dial wsAll srvClosed wsAll sibling http http stalled type save dial srvHttp wsAll http dlgOverwrite http wsAll",
    "dial wsAll srvClosed wsAll sibling http http type save dial http wsAll",
    // The same write late on the wire: it reaches the server after the
    // snapshot, and is judged by the text it names.
    "dial wsAll srvClosed wsAll sibling http http slow type save dial srvHttp http",
    "dial wsAll srvClosed wsAll sibling http http slow type save dial srvHttp wsAll http wsAll",
    "dial wsAll srvClosed wsAll sibling http http slow type save dial wsAll siblingType srvRead wsAll srvHttp wsAll http",
  ],
  "a tab closed or moved to another window during Hybrid Nav takes its text with it, and Enter does not put it back": [
    "enter type close escape",
    "enter type moveOut escape",
    "dial wsAll type enter type srvRead wsAll moveOut escape",
    "dial wsAll enter type moveOut commit",
    "dial wsAll enter type srvRead moveOut commit revert",
    "dial srvClosed wsAll type moveOut enter http commit revert",
    "dial type wsAll enter srvRead wsAll moveOut revert commit",
    "extEdit save rename http reload enter yes revert",
  ],
  "text typed while a Reload's request is out is kept": [
    "reload type http",
    "reload t35 type",
    "t35 reload type",
    "reload peer type",
    "peer reload type",
    "extEdit reload type",
    "reload extEdit type",
    "remove reload type recreate",
    "remove recreate reload type",
    "dial reload drop type",
    "dial reload type srvClosed",
    "dial srvClosed reload type",
    "dial wsAll drop reload type",
    "dial wsAll reload type rename type",
    "dial wsAll type reload yes rename type",
    "dial wsAll remove reload type type",
    "dial wsAll type srvRead wsAll srvClosed ws reload type",
  ],
  "a resolution that reaches the server after another writer's edit takes nothing, and the page asks again over what its editor shows": [
    // The read the page asks again from names the peer's edit, whose frame
    // the editor has not taken: the yes names what the editor shows, which
    // the server refuses, and the page asks again; once the editor has taken
    // the edit, a yes decides over it.
    "dial wsAll type reload peer yes http http yes",
    "dial wsAll type reload peer yes http http yes http http wsAll yes",
    "dial wsAll type reload peer yes http http wsAll yes",
    "dial wsAll slow reload peer srvHttp http wsAll",
    "dial wsAll slow reload peer srvHttp http wsAll http yes http wsAll",
    "dial wsAll slow reload peer srvHttp http wsAll http no",
    "dial wsAll type srvRead wsAll slow reload yes peer srvHttp http wsAll http yes http wsAll",
    "dial wsAll type srvRead wsAll extEdit wsAll slow reload yes peer srvHttp http wsAll http yes http wsAll",
    "dial wsAll type srvRead wsAll extEdit wsAll slow overwriteDisk yes peer srvHttp http wsAll http yes http wsAll",
    "dial wsAll type srvRead wsAll extEdit wsAll slow overwriteDisk yes peerInLine srvHttp http revert http wsAll",
    // A tab whose text a choice holds names no version of its own and has
    // shown none of its session's text: its Reload is not sent.
    "peerInLine typeInLine reload dial wsAll peer yes",
    "peerInLine typeInLine reload dial wsAll peer yes http yes http wsAll",
    "type dial peer wsAll reload peer yes http",
    "peerInLine dial type wsAll peerInLine ws reload yes",
    // The file removed under a session that held nothing unwritten: the
    // Reload finds it gone, and takes nothing the removal had not.
    "peerInLine typeInLine reload dial remove ws ws yes",
  ],
  "a Reload's answer older than the session's frames changes nothing the session has said since": [
    "dial reload peer extEdit",
    "dial reload peer remove",
    "dial extEdit reload peer revert",
    "dial remove wsAll save http reload peer dial peer revert",
    "dial wsAll drop reload peer t1 dial peer revert",
  ],
  "Overwrite disk's answer older than the session's frames ends no conflict the session has said since": [
    "dial wsAll type srvRead type extEdit wsAll overwriteDisk yes srvRead revert",
    "dial wsAll type srvRead type extEdit wsAll overwriteDisk yes srvRead revert wsAll http",
    "dial wsAll type srvRead type extEdit wsAll overwriteDisk yes srvRead revert http wsAll",
    // The answer is of a session object the server has since dropped: the
    // tab's session is on the next one, which holds a conflict of its own.
    "dial wsAll type srvRead extEdit wsAll overwriteDisk yes drop reap t1 dial wsAll type srvRead extEdit",
    "dial wsAll type srvRead extEdit wsAll overwriteDisk yes drop reap t1 dial wsAll type srvRead extEdit wsAll http",
    // The answer is of the tab's own session at the version it still holds,
    // and another program wrote the file again before the answer came.
    "dial wsAll type srvRead wsAll extEdit wsAll overwriteDisk yes wsAll extEdit wsAll http",
  ],
  "a close or a move to another window whose save waited while a load began keeps the text": [
    "reload extEdit type close",
    "reload extEdit type moveOut",
    "dial wsAll drop remove reload type close",
    "reload reload http t35 type moveOut",
  ],
  "a push in doubt across a rename away and back lands once": [
    "dial wsAll type srvRead type !rename wsAll http dial ws ws rename http",
    "dial wsAll type srvRead type !rename wsAll http dial ws ws rename http dial wsAll overwriteServer",
    "dial wsAll type rename http extEdit dial wsAll rename http",
    "dial wsAll type rename http dial wsAll rename http",
  ],
  "a push refused by a session that let its file go stays in the tab, unsaved, and Save here writes it once": [
    "dial wsAll type remove srvRead wsAll saveHere http http",
    "dial wsAll type remove srvReadFirst wsAll saveHere http http",
    "dial wsAll type remove ws srvRead wsAll saveHere http http",
    "dial wsAll drop type remove t1 dial ws ws srvRead wsAll saveHere http http",
    "dial wsAll drop type remove t1 dial ws ws srvReadFirst wsAll saveHere http http",
    "dial wsAll type remove srvRead wsAll recreate watch",
    "dial wsAll type rename http srvRead dial revert revert",
    // Left missing its file: Save here is not held for a push the server
    // refused, whichever of its two words the page heard first.
    "dial wsAll type remove srvRead wsAll",
    "dial wsAll type remove srvReadFirst wsAll",
    "dial wsAll type remove ws srvRead ws ws",
    "dial wsAll drop type remove t1 dial ws ws srvRead wsAll",
    // A push the page never heard answered holds it, as a lost socket does.
    "dial wsAll type remove srvRead drop",
    "dial wsAll type remove ws drop",
  ],
  "a rename over text the server holds unwritten carries that text with the file, or is refused and moves nothing": [
    "dial wsAll type srvRead wsAll rename http dial wsAll",
    "dial wsAll type srvRead wsAll rename http t35 dial wsAll type srvRead wsAll",
    "dial wsAll type srvRead wsAll enter rename http commit dial wsAll",
    "dial peer wsAll rename http dial wsAll",
    "dial peer wsAll rename http remove watch",
    "dial wsAll type srvRead type rename wsAll http dial wsAll",
    // The session holds a conflict with the disk: the move is refused, and
    // the tab stays at its path with its session and its conflict.
    "dial wsAll type srvRead wsAll extEdit wsAll rename http",
    "dial wsAll type srvRead wsAll extEdit rename wsAll http type",
    "dial wsAll type srvRead wsAll extEdit wsAll rename http overwriteDisk yes wsAll http rename http dial wsAll",
    "dial wsAll type srvRead wsAll flush wsAll rename http dial wsAll",
  ],
  "a rename by a server that moves the file without its session's unwritten text leaves the tab that text, and its session at the new path asks": [
    "dial wsAll type srvRead wsAll !renameUnflushed http dial wsAll",
    "dial wsAll type srvRead wsAll !renameUnflushed http dial wsAll overwriteServer srvRead wsAll flush wsAll",
    "dial wsAll type srvRead wsAll !renameUnflushed http dial wsAll useServer",
    "dial wsAll type srvRead wsAll !renameUnflushed http t35 dial wsAll",
    "dial wsAll type srvRead wsAll enter !renameUnflushed http commit dial wsAll",
    "dial peer wsAll !renameUnflushed http dial wsAll",
    "dial peer wsAll !renameUnflushed http remove watch",
    // The same with the text written before the rename: nothing is asked.
    "dial wsAll type srvRead wsAll flush wsAll !renameUnflushed http dial wsAll",
  ],
  "a file that goes while the page cannot hear the session that holds its tab leaves the tab missing it": [
    "dial wsAll srvClosed remove drop",
    "dial wsAll srvClosed remove watch drop",
    "dial wsAll srvClosed remove watch wsAll",
    "dial wsAll srvClosed remove wsAll watch",
    "dial wsAll type srvRead wsAll flush wsAll srvClosed remove drop",
    "dial wsAll drop remove watch t1 dial wsAll",
    "dial wsAll drop remove t1 dial wsAll watch",
    "dial wsAll drop reap remove watch t1 dial wsAll",
    "dial wsAll remove watch wsAll",
    "dial wsAll remove wsAll watch",
    // The file renamed and then removed at its new path before the tab's
    // session there attached: the attach is refused, and the tab is missing
    // its file.
    "dial wsAll rename http remove watch",
    "dial peer wsAll !renameUnflushed http remove watch",
  ],
  "a line typed above another while a push waited, sent as the difference of two texts, is kept whole where another writer changes the line beside it": [
    "dial wsAll type remount typeAbove srvRead wsAll flush revert srvRead wsAll",
    "dial wsAll type remount typeAbove srvRead wsAll flush wsAll revert srvRead wsAll srvRead wsAll",
    "dial wsAll type srvRead drop reap typeAbove t1 dial wsAll revert srvRead wsAll",
    "dial wsAll type srvRead drop reap typeAbove t1 dial wsAll revert srvRead wsAll srvRead wsAll",
    "dial wsAll type srvRead drop reap remount typeAbove t1 dial wsAll revert srvRead wsAll",
    "dial wsAll type remount typeAbove srvRead wsAll",
    "dial wsAll remount type typeAbove srvRead wsAll remount typeAbove",
    // A peer's edit inside the line the person typed above, taken by the
    // server before it reads the page's edit.
    "dial wsAll type srvRead drop reap typeAbove t1 dial wsAll peerInLine srvRead wsAll srvRead wsAll",
    "dial wsAll type remount typeAbove srvRead wsAll peerInLine srvRead wsAll srvRead wsAll",
    "dial wsAll type drop typeAbove t1 dial ws ws peerInLine wsAll",
    "dial wsAll type drop typeAbove t1 dial ws ws peerInLine wsAll srvRead wsAll srvRead wsAll",
    // The same typing carried by collab, met by the same edits.
    "dial wsAll type srvRead wsAll typeAbove peerInLine srvRead wsAll srvRead wsAll",
    "dial wsAll type srvRead wsAll typeAbove flush revert srvRead wsAll srvRead wsAll",
  ],
  "a line changed in place while a push waited, sent as the difference of two texts, is not written over a peer's edit inside that line": [
    "dial wsAll type srvRead drop reap typeInLine t1 dial wsAll peerInLine srvRead wsAll srvRead wsAll",
    "dial wsAll type remount typeInLine srvRead wsAll peerInLine srvRead wsAll srvRead wsAll",
    "type typeInLine dial ws ws peerInLine srvRead wsAll srvRead wsAll",
    // The same typing carried by collab.
    "dial wsAll type srvRead wsAll typeInLine peerInLine srvRead wsAll srvRead wsAll",
  ],
  "Overwrite server text met by another writer's change keeps the person's text whole": [
    "extEdit type peer type dial wsAll overwriteServer revert",
    "extEdit type peer type dial wsAll overwriteServer peer",
    "extEdit type peer type dial wsAll overwriteServer extEdit",
    "extEdit type peer type dial wsAll overwriteServer revert srvRead wsAll revert",
    "extEdit type dial peer ws ws overwriteServer wsAll",
  ],
  "Overwrite server text asks before it takes out text another tab of the page shows, and keeps that text unless the person says yes": [
    // A second tab typed into while its first load reads, and so holding
    // text over no base, meets the first tab's typed line in the session.
    "dial wsAll type sibling srvRead siblingType http dial wsAll dlgOverwrite",
    "dial wsAll type sibling srvRead siblingType http dial wsAll dlgOverwrite yes",
    "dial wsAll type sibling srvRead siblingType http dial wsAll dlgOverwrite no",
    "dial wsAll type sibling srvRead siblingType http dial wsAll dlgOverwrite no dlgReload",
    // The same with the second tab typed into after its load, before it
    // attaches.
    "dial wsAll sibling http http siblingType type srvRead dial wsAll dlgOverwrite",
    "dial wsAll sibling http http siblingType type srvRead dial wsAll dlgOverwrite yes",
    "dial wsAll sibling http http siblingType type srvRead dial wsAll dlgOverwrite no",
    // A yes over texts that moved while it was asked asks again.
    "dial wsAll sibling http http siblingType type srvRead dial wsAll dlgOverwrite siblingType yes",
    "dial wsAll sibling http http siblingType peer dial wsAll dlgOverwrite",
  ],
  "a removal whose check of the files route got no answer is asked about again, and the tab ends missing its file": [
    // Heard under a session that then drops before its first frame.
    "remove dial watch drop t35",
    "t35 remove watch t35 dial drop",
    // Heard with no session.
    "dial drop remove watch t1 t35",
    "dial drop t1 remove watch t35",
    // The file back meanwhile: the check asked again finds it.
    "dial drop remove watch t1 t35 recreate watch",
    "remove dial watch drop t35 recreate t1 t35",
  ],
  "an Overwrite chosen over text another program changed unheard and then put back takes out what the person chose over, and asks over any other text": [
    "reload peer type dial ws ws revert overwriteServer revert",
    "peer type dial ws ws revert overwriteServer revert drop t1 dial wsAll",
    "peer type dial ws ws revert overwriteServer revert drop reap t1 dial wsAll",
    "peer type dial ws ws revert overwriteServer drop revert reap t1 dial wsAll",
    "peer type dial ws ws revert overwriteServer revert wsAll srvClosed wsAll save http",
    // Another text put there after the answer is asked about.
    "peer type dial ws ws revert overwriteServer extEdit drop t1 dial wsAll",
    "peer type dial ws ws revert overwriteServer extEdit drop reap t1 dial wsAll",
  ],
};

/// Schedules that break a rule, each pinned as the open defect it is. An
/// event written with a leading "!" is let through where the walks would
/// hold it back.
const OPEN: Record<string, string> = {};

describe("Overwrite server text's question over another tab's text", () => {
  // The second tab is asked, then the first tab's line reaches the server and
  // the second tab hears it: the yes was given over the texts as they were,
  // so the overwrite is not sent and the question is asked again, over the
  // first tab's new line too.
  test("a yes over texts that moved while it was asked sends nothing and asks again", async () => {
    const events = "dial wsAll sibling http http siblingType type srvRead dial wsAll dlgOverwrite type srvRead wsAll".split(" ");
    const seen: unknown[] = [];
    await run((enabled, step) => {
      if (step === 11) seen.push({ asked: confirmState.open && confirmState.title });
      if (step < events.length) return enabled.includes(events[step]!) ? events[step] : undefined;
      if (step === events.length) return "yes";
      seen.push({ askedAgain: confirmState.open && confirmState.title, server: w.sessions.get(PATH_A)?.text,
        pushed: w.socks.some((s) => s.outbound.some((f) => f.type === "push")) });
      return null;
    }, events.length + 2);
    expect(seen).toEqual([
      { asked: "Overwrite server text?" },
      { askedAgain: "Overwrite server text?", server: "hello\n[T2]\n[T3]", pushed: false },
    ]);
  });
});

describe.each(Object.entries(SCHEDULES))("%s", (_what, schedules) => {
  test.each(schedules)("%s", async (events) => {
    const o = await replay(events.split(" "));
    expect(o.violation).toBeNull();
  });
});

// A suite with no test in it is an error, so the suite is there only while
// a schedule is pinned.
if (Object.keys(OPEN).length > 0) {
  describe("open: schedules that break a rule", () => {
    test.fails.each(Object.entries(OPEN))("%s: %s", async (_what, events) => {
      const o = await replay(events.split(" "));
      expect(o.violation).toBeNull();
    });
  });
}

/// The walks and the search take minutes, so they run only where a run asks
/// for them, by vitest's mode: `vitest run --mode explore` on this file. The
/// named schedules above run in every run, and say what the exploration has
/// found. A run in any other mode reports these four as skipped.
const EXPLORE = (import.meta as { env?: { MODE?: string } }).env?.MODE === "explore";

describe.runIf(EXPLORE)("bounded exploration breaks no rule", () => {
  test.each(SEEDS)("random walks, seed %i", async (seed) => {
    const failing: Outcome[] = [];
    for (let i = 0; i < WALKS; i += 1) {
      const o = await walk(seed * 100_000 + i, STEPS);
      if (o.violation !== null) failing.push(o);
    }
    expect(await report(failing)).toEqual({ failing: 0, counts: {}, minimal: [] });
  }, 1_200_000);

  test.each(SEEDS)("a search guided by the states reached, seed %i", async (seed) => {
    const { failing, states } = await search(seed, ROUNDS, STRIDE);
    expect(states).toBeGreaterThan(1000);
    expect(await report(failing)).toEqual({ failing: 0, counts: {}, minimal: [] });
  }, 1_200_000);
});
