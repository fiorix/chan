// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import { ChangeSet, EditorState, StateEffect, Text, type TransactionSpec } from "@codemirror/state";
import { EditorView } from "@codemirror/view";
import { getSyncedVersion } from "@codemirror/collab";
import { history, undo, redo } from "@codemirror/commands";
import { api } from "../api/client";
import { confirmState, resolveConfirm } from "./confirm.svelte";
import { setSocketFactory } from "../api/transport";
import { fileTab, readTab, resetLayout } from "../__tests__/tabs";
import {
  acquireDocSession, DOC_RELEASE_LINGER_MS, DOC_SNAPSHOT_TIMEOUT_MS,
  releaseDocSession, resetDocSyncForTests, type DocSession,
} from "./docSync.svelte";
import {
  activeLayout, cancelPaneMode, commitPaneMode, conflictDialog, DOC_SAVE_SENTENCES, enterPaneMode,
  isDirty, liveFileTabById, overwriteConflictedTab, rekeyTabsForRename,
  reloadConflictedTab, reorderTab, saveTab, type FileTab,
} from "./tabs.svelte";

Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

type Update = { clientID: string; changes: unknown };
type Push = { type: "push"; version: number; updates: Update[] };
type Frame = { type: string; [key: string]: unknown };

// Each direction has its own FIFO. Closing the browser's socket neither
// retracts its queued request nor removes the authority's attachment.
class Socket {
  readyState = 0;
  onopen: (() => void) | null = null;
  onmessage: ((event: { data: string }) => void) | null = null;
  onclose: (() => void) | null = null;
  onerror: (() => void) | null = null;
  inbound: Frame[] = [];
  outbound: Frame[] = [];
  sent: Frame[] = [];
  constructor(readonly url: string) { sockets.push(this); }
  send(data: string) {
    const frame = JSON.parse(data) as Frame;
    this.sent.push(frame);
    this.outbound.push(frame);
  }
  close() { this.readyState = 3; }
  drop() { this.readyState = 3; this.onclose?.(); }
  open() { this.readyState = 1; this.onopen?.(); }
  deliver() {
    const frame = this.inbound.shift();
    if (!frame) throw new Error("empty server queue");
    if (this.readyState === 1) this.onmessage?.({ data: JSON.stringify(frame) });
  }
  async drain() {
    while (this.inbound.length) { this.deliver(); await micro(); }
  }
  pushes(): Push[] { return this.sent.filter(f => f.type === "push") as unknown as Push[]; }
}

class Authority {
  text = Text.of(["hello"]);
  disk = "hello";
  version = 0;
  log: Update[] = [];
  attachments = new Set<Socket>();
  accepted: Push[] = [];
  refused: Push[] = [];
  closed = false;
  dirty = false;
  constructor(initial = "hello") { this.text = Text.of([initial]); this.disk = initial; }
  restart(initial: string, version = 0) {
    this.closed = true;
    for (const socket of this.attachments) socket.drop();
    const next = new Authority(initial);
    next.version = version;
    return next;
  }
  snapshot() {
    return { type: "snapshot", path: "notes/a.md", version: this.version,
      doc: this.text.toString(), dirty: this.dirty || this.disk !== this.text.toString(),
      mtime_ns: "1000000000", size: this.disk.length, cursors: [] };
  }
  attach(socket: Socket, snapshot = false) {
    socket.open();
    socket.inbound.push({ type: "hello" });
    const raw = new URL(socket.url).searchParams.get("version");
    const version = raw === null ? undefined : Number(raw);
    const logBase = this.version - this.log.length;
    if (snapshot || version === undefined || version > this.version || version < logBase) {
      socket.inbound.push(this.snapshot());
    } else {
      if (version < this.version) {
        socket.inbound.push({ type: "updates", version, updates: this.log.slice(version - logBase) });
      }
      socket.inbound.push({ type: "conflict", active: false },
        { type: "flush", dirty: this.dirty || this.disk !== this.text.toString(), mtime_ns: "1000000000" });
    }
    this.attachments.add(socket);
  }
  broadcast(frame: Frame) {
    for (const socket of this.attachments) socket.inbound.push(frame);
  }
  process(socket: Socket) {
    const frame = socket.outbound.shift();
    if (!frame) throw new Error("empty client queue");
    if (frame.type !== "push") return;
    const push = frame as unknown as Push;
    if (this.closed) {
      this.refused.push(push);
      socket.inbound.push({ type: "error", reason: "closed", message: "document session closed" });
      return;
    }
    if (push.version !== this.version) {
      this.refused.push(push);
      socket.inbound.push({ type: "push-stale", version: this.version });
      return;
    }
    let next = this.text;
    // Validate/apply the entire batch before changing the authority or log.
    for (const update of push.updates) next = ChangeSet.fromJSON(update.changes).apply(next);
    this.accepted.push(push);
    this.dirty ||= push.updates.length > 0;
    this.text = next;
    this.log.push(...push.updates);
    this.broadcast({ type: "updates", version: this.version, updates: push.updates });
    this.version += push.updates.length;
    socket.inbound.push({ type: "push-ok", version: this.version });
  }
  flush() {
    if (!this.dirty && this.disk === this.text.toString()) return;
    this.dirty = false;
    this.disk = this.text.toString();
    this.broadcast({ type: "flush", dirty: false, mtime_ns: "2000000000", size: this.disk.length });
  }
  async settle() {
    for (let i = 0; i < 30; i++) {
      for (const socket of this.attachments) {
        while (socket.outbound.length) this.process(socket);
        await socket.drain();
      }
      if ([...this.attachments].every(s => !s.outbound.length && !s.inbound.length)) {
        this.flush();
        for (const socket of this.attachments) await socket.drain();
        return;
      }
    }
    throw new Error("authority failed to quiesce");
  }
}

const sockets: Socket[] = [];
const editors: EditorView[] = [];
const last = () => sockets.at(-1)!;
const text = (view: EditorView) => view.state.doc.toString();
async function micro() { for (let i = 0; i < 10; i++) await Promise.resolve(); }
function append(view: EditorView, insert: string) {
  view.dispatch({ changes: { from: view.state.doc.length, insert } });
}
function mount(tab: FileTab, session: DocSession) {
  const view = new EditorView({ parent: document.body.appendChild(document.createElement("div")),
    state: EditorState.create({ doc: tab.content, extensions: [history(), session.extension(),
      EditorView.updateListener.of(u => {
        if (!u.docChanged) return;
        const node = Object.values(activeLayout().nodes).find(n => n.kind === "leaf" && n.tabs.some(t => t.id === tab.id));
        const shown = node?.kind === "leaf" ? node.tabs.find(t => t.id === tab.id) : undefined;
        (shown?.kind === "file" ? shown : liveFileTabById(tab.id) ?? tab).content = u.state.doc.toString();
      })] }) });
  editors.push(view);
  return view;
}
async function setup(initial = "hello", version = 0) {
  resetLayout(["writer", "observer"].map(id => fileTab({ id, mode: "source", content: initial, saved: initial })));
  const authority = new Authority(initial);
  authority.version = version;
  const tab = readTab("writer")!;
  const session = acquireDocSession(tab)!;
  const socket = last();
  const view = mount(tab, session);
  const observerTab = readTab("observer")!;
  const observerSession = acquireDocSession(observerTab)!;
  const observerSocket = last();
  const observer = mount(observerTab, observerSession);
  await micro();
  for (const s of [socket, observerSocket]) { authority.attach(s); await s.drain(); }
  return { authority, tab, session, socket, view, observer, observerSocket };
}
type Fixture = Awaited<ReturnType<typeof setup>>;
async function drop(socket: Socket) {
  const count = sockets.length;
  socket.drop();
  await vi.advanceTimersByTimeAsync(500);
  expect(sockets.length).toBe(count + 1);
  return last();
}
async function pending(f: Fixture, count = 1, tail = "B") {
  for (let i = 0; i < count; i++) append(f.view, String.fromCharCode(65 + i));
  await micro();
  expect(f.socket.pushes()[0]?.updates).toHaveLength(count);
  if (tail) { append(f.view, tail); await micro(); }
}
function held(f: Fixture, expected: string) {
  expect(text(f.view)).toBe(expected);
  expect((readTab(f.tab.id) ?? f.tab).content).toBe(expected);
  expect(isDirty(readTab(f.tab.id) ?? f.tab)).toBe(true);
  expect(api.write).not.toHaveBeenCalled();
}
function converged(f: Fixture, expected: string) {
  expect([text(f.view), text(f.observer), f.authority.text.toString(), f.authority.disk]).toEqual(Array(4).fill(expected));
  expect(api.write).not.toHaveBeenCalled();
}

async function remountView(f: Fixture) {
  f.view.destroy(); editors.splice(editors.indexOf(f.view), 1);
  f.view = mount(f.tab, f.session); await micro();
}
function documents(f: Fixture) {
  return { writer: text(f.view), observer: text(f.observer), authority: f.authority.text.toString() };
}
async function holdAfterRemount(f: Fixture) {
  await pending(f);
  const replacement = await drop(f.socket);
  await remountView(f);
  f.authority.attach(replacement, true); await replacement.drain();
  expect(f.session.firstAttachChoicePending()).toBe(true);
  expect(conflictDialog.open).toBe(true);
  held(f, "helloAB");
  return replacement;
}

async function restartSockets(f: Fixture, document: string, version = 0, destroyed = false) {
  const count = sockets.length;
  f.authority = f.authority.restart(document, version);
  if (destroyed) {
    f.session = acquireDocSession(f.tab)!;
    f.view = mount(f.tab, f.session);
    await micro();
  }
  await vi.advanceTimersByTimeAsync(500);
  expect(sockets).toHaveLength(count + 2);
  f.socket = sockets[count]!;
  f.observerSocket = sockets[count + 1]!;
}

async function restart(f: Fixture, document: string, version: number, destroyed: boolean) {
  const old = f.authority;
  const oldText = old.text.toString();
  const oldVersion = old.version;
  const oldSocket = f.socket;
  const sent = oldSocket.pushes()[0]!;
  if (destroyed) {
    f.view.destroy(); editors.splice(editors.indexOf(f.view), 1);
    releaseDocSession(f.tab.id, { immediate: true });
  }
  await restartSockets(f, document, version, destroyed);
  old.process(oldSocket);
  expect(old.refused).toEqual([sent]);
  expect(oldSocket.inbound.at(-1)).toMatchObject({ type: "error", reason: "closed" });
  expect(old.text.toString()).toBe(oldText);
  expect(old.version).toBe(oldVersion);
  expect(f.authority.text.toString()).toBe(document);
  expect(f.authority.version).toBe(version);
  for (const socket of [f.socket, f.observerSocket]) {
    f.authority.attach(socket, true);
    await socket.drain();
  }
  return sent;
}

beforeEach(() => {
  vi.useFakeTimers();
  sockets.length = 0;
  localStorage.setItem("chan.docsync", "1");
  setSocketFactory(url => new Socket(url) as unknown as WebSocket);
  vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2000000000" });
  vi.spyOn(console, "warn").mockImplementation(() => {});
});
afterEach(() => {
  for (const view of editors.splice(0)) view.destroy();
  resetDocSyncForTests();
  cancelPaneMode();
  setSocketFactory(null);
  conflictDialog.open = false;
  document.body.replaceChildren();
  localStorage.clear();
  vi.restoreAllMocks();
  vi.useRealTimers();
});

describe("snapshots from a restarted authority", () => {
  test.each([false, true].flatMap(destroyed => [0, 1].flatMap(version =>
    ["local", "sent-tail", "sent-no-tail", "base", "divergent"].map(row => ({ destroyed, version, row })),
  )))("lower version $version, destroyed=$destroyed, R=$row", async ({ destroyed, version, row }) => {
    const f = await setup("hello", 2);
    await pending(f, 1, row === "sent-no-tail" ? "" : "B");
    const local = text(f.view);
    const document = row === "local" ? local : row.startsWith("sent") ? "helloA" : row === "base" ? "hello" : "peer";
    const sent = await restart(f, document, version, destroyed);
    expect(conflictDialog.open).toBe(row === "divergent");
    if (row === "divergent") {
      await f.authority.settle();
      held(f, local);
      expect(f.socket.pushes()).toHaveLength(0);
      expect([text(f.observer), f.authority.text.toString(), f.authority.disk]).toEqual(["peer", "peer", "peer"]);
      return;
    }
    expect(f.socket.pushes()).toHaveLength(document === local ? 0 : 1);
    if (document !== local) {
      const push = f.socket.pushes()[0]!;
      expect(push.version).toBe(version);
      expect(push.updates).toHaveLength(1);
      // What the object lacks goes as the whole line it changed, from the
      // editor that sent the batch and from one mounted since.
      expect(push.updates[0]!.changes).toEqual(ChangeSet.of({ from: 0, to: document.length, insert: local }, document.length).toJSON());
    }
    await f.authority.settle();
    converged(f, local);
    expect(conflictDialog.open).toBe(false);
    expect(isDirty(f.tab)).toBe(false);
    append(f.view, "C"); await micro();
    expect(f.socket.pushes().at(-1)!.updates[0]!.clientID).not.toBe(sent.updates[0]!.clientID);
    await f.authority.settle();
    converged(f, local + "C");
  });
});

/// Overwrite server text takes out a line the observer, a second tab of the
/// file in this page, shows: the question that asks first is answered yes.
async function yesOverObserver(): Promise<void> {
  expect({ asked: confirmState.open, title: confirmState.title }).toEqual({ asked: true, title: "Overwrite server text?" });
  resolveConfirm(true);
  await micro();
}

describe("equal-version snapshots", () => {
  test.each([false, true].flatMap(destroyed => [0, 2].flatMap(version =>
    ["local", "sent-tail", "sent-no-tail", "base", "divergent"].map(row => ({ destroyed, version, row })),
  )))("restart at $version, destroyed=$destroyed, R=$row", async ({ destroyed, version, row }) => {
    const f = await setup("hello", version);
    await pending(f, 1, row === "sent-no-tail" ? "" : "B");
    const local = text(f.view);
    const document = row === "local" ? local : row.startsWith("sent") ? "helloA" : row === "base" ? "hello" : "peer";
    const sent = await restart(f, document, version, destroyed);
    expect(conflictDialog.open).toBe(destroyed || row === "divergent");
    if (destroyed || row === "divergent") {
      await f.authority.settle();
      held(f, local);
      expect(f.socket.pushes()).toHaveLength(0);
      expect([text(f.observer), f.authority.text.toString(), f.authority.disk]).toEqual([document, document, document]);
      if (!destroyed) {
        expect(f.session.chooseFirstAttach("overwrite")).toBe(true);
        await micro();
        await yesOverObserver();
        await f.authority.settle();
        converged(f, local);
      }
      return;
    }
    if (row === "base") {
      expect(f.socket.pushes()).toEqual([sent]);
    } else {
      expect(f.socket.pushes()).toHaveLength(document === local ? 0 : 1);
      if (document !== local) {
        const push = f.socket.pushes()[0]!;
        expect(push.version).toBe(version);
        expect(push.updates).toHaveLength(1);
        // What was typed since goes as the whole line it changed.
        expect(push.updates[0]!.changes).toEqual([[document.length, local]]);
        expect(push.updates[0]!.clientID).not.toBe(sent.updates[0]!.clientID);
      }
    }
    await f.authority.settle();
    converged(f, local);
    expect(isDirty(f.tab)).toBe(false);
    append(f.view, "C"); await micro();
    if (row !== "base") expect(f.socket.pushes().at(-1)!.updates[0]!.clientID).not.toBe(sent.updates[0]!.clientID);
    await f.authority.settle();
    converged(f, local + "C");
  });

  test.each([0, 2])("same incarnation at %s retries exactly before the late old push", async version => {
    const f = await setup("hello", version); await pending(f, 2, "C");
    const original = f.socket.pushes()[0]!;
    const replacement = await drop(f.socket);
    f.authority.attach(replacement, true); await replacement.drain();
    expect(conflictDialog.open).toBe(false);
    expect(replacement.pushes()).toEqual([original]);
    f.authority.process(replacement); await replacement.drain();
    expect(f.authority.text.toString()).toBe("helloAB");
    expect(text(f.view)).toBe("helloABC");
    f.authority.process(f.socket);
    expect(f.authority.refused).toEqual([original]);
    expect(f.socket.inbound.at(-1)).toMatchObject({ type: "push-stale", version: version + 2 });
    await f.authority.settle();
    converged(f, "helloABC");
    expect(f.authority.accepted.filter(p => p.version === version)).toEqual([original]);
    expect(replacement.pushes()[1]!.updates[0]!.changes).toEqual([7, [0, "C"]]);
    expect(api.write).not.toHaveBeenCalled();
  });
});

describe("native transaction wire spelling", () => {
  const effect = StateEffect.define<string>();
  // Rust changes.rs pins these section forms in its grammar/applier tests.
  // Disjoint sections and a long insert exercise the same typed serializer.
  const long = "x".repeat(4096);
  test.each([
    { name: "multi-line", doc: "", changes: { from: 0, insert: "l1\nl2\nl3" }, wire: [[0, "l1", "l2", "l3"]] },
    { name: "lone newline", doc: "ab", changes: { from: 1, insert: "\n" }, wire: [1, [0, "", ""], 1] },
    { name: "delete", doc: "abc", changes: { from: 0, to: 3 }, wire: [[3]] },
    { name: "replace", doc: "ab", changes: { from: 1, to: 2, insert: "X" }, wire: [1, [1, "X"]] },
    { name: "multi-section", doc: "abcdef", changes: [{ from: 1, to: 2, insert: "X" }, { from: 4, insert: "Z" }], wire: [1, [1, "X"], 2, [0, "Z"], 2] },
    { name: "emoji", doc: "a\u{1f600}b", changes: { from: 1, to: 3, insert: "X" }, wire: [1, [2, "X"], 1] },
    { name: "empty insert", doc: "", changes: { from: 0, insert: "" }, wire: [] },
    { name: "long run", doc: "", changes: { from: 0, insert: long }, wire: [[0, long]] },
    { name: "effects", doc: "", changes: { from: 0, insert: "hi" }, wire: [[0, "hi"]] },
  ])("$name agrees with the server's typed wire form", ({ doc, changes, wire, name }) => {
    const state = EditorState.create({ doc });
    const transaction = state.update({ changes, effects: name === "effects" ? effect.of("opaque") : [] });
    expect(JSON.stringify(transaction.changes.toJSON())).toBe(JSON.stringify(wire));
    expect(transaction.changes.apply(state.doc).toString()).toBe(transaction.state.doc.toString());
    expect(transaction.effects).toHaveLength(name === "effects" ? 1 : 0);
  });
});

describe("judging a disconnected batch", () => {
  test.each(["history", "snapshot", "foreign"] as const)("two editors with lost echo, peer edit and tail: %s", async mode => {
    const f = await setup();
    await pending(f);
    f.authority.process(f.socket);
    await f.observerSocket.drain();
    f.observer.dispatch({ changes: { from: 0, insert: "P" } });
    await micro();
    f.authority.process(f.observerSocket);
    await f.observerSocket.drain();
    const replacement = await drop(f.socket);
    f.authority.attach(replacement, mode === "snapshot");
    if (mode === "foreign") {
      const updates = replacement.inbound.find(frame => frame.type === "updates");
      if (updates) updates.updates = f.authority.log.map(u => ({ ...u, clientID: "foreign" }));
    }
    // No tentative frame may overwrite or publish the still-local tail.
    while (replacement.inbound.length > 1) {
      replacement.deliver(); await micro();
      held(f, "helloAB");
      expect(replacement.pushes()).toHaveLength(0);
    }
    await replacement.drain();
    if (mode === "history") {
      await f.authority.settle();
      converged(f, "PhelloAB");
      expect(replacement.pushes()).toHaveLength(1);
      expect(replacement.pushes()[0]?.updates).toHaveLength(1);
    } else {
      if (last() !== replacement) { f.authority.attach(last(), true); await last().drain(); }
      held(f, "helloAB");
      expect(f.session.firstAttachChoicePending()).toBe(true);
      expect([text(f.observer), f.authority.text.toString()]).toEqual(["PhelloA", "PhelloA"]);
      expect(sockets.slice(2).flatMap(s => s.pushes())).toHaveLength(0);
    }
  });

  test.each(["empty", "cursor", "alias", "partial", "wrong-base", "own-later", "wrong-changes", "malformed", "cursor-first", "$http", "window", "flush-only"])(
    "%s cannot authorize replay or consume the local prefix", async kind => {
      const f = await setup();
      await pending(f, 2, "C");
      const batch = f.socket.pushes()[0]!;
      const replacement = await drop(f.socket);
      replacement.open();
      const updates = structuredClone(batch.updates);
      let frames: Frame[] = [];
      if (kind === "cursor") frames = [{ type: "cursor", id: 9, w: "peer", anchor: 0, head: 0, version: 0 }];
      if (kind === "partial") frames = [{ type: "updates", version: 0, updates: updates.slice(0, 1) }];
      if (kind === "malformed") frames = [{ type: "updates", version: 0, updates: [{ clientID: updates[0]!.clientID, changes: "invalid" }] }];
      if (kind === "cursor-first") frames = [{ type: "cursor", id: 9, w: "peer", anchor: 0, head: 0, version: 0 }, { type: "updates", version: 0, updates }];
      if (kind === "wrong-base") frames = [{ type: "updates", version: 1, updates }];
      if (kind === "wrong-changes") {
        updates[0]!.changes = ChangeSet.of({ from: 5, insert: "Z" }, 5).toJSON();
        frames = [{ type: "updates", version: 0, updates }];
      }
      if (["alias", "own-later", "$http", "window"].includes(kind)) {
        updates[0]!.clientID = kind === "$http" ? "$http" : kind === "window" ? new URL(replacement.url).searchParams.get("w")! : "peer";
        frames = [{ type: "updates", version: 0, updates }];
      }
      replacement.inbound.push({ type: "hello" }, ...frames);
      if (kind !== "flush-only") replacement.inbound.push({ type: "conflict", active: false });
      replacement.inbound.push({ type: "flush", dirty: false });
      await replacement.drain();
      held(f, "helloABC");
      expect(sockets.slice(2).flatMap(s => s.pushes())).toHaveLength(0);
      expect(f.authority.text.toString()).toBe("hello");
      expect(text(f.observer)).toBe("hello");
      if (kind !== "flush-only") expect(last()).not.toBe(replacement);
    },
  );

  test.each([0, 1, 2, 3, 4])("a second drop after catch-up frame %i retains the undecided editor", async boundary => {
    const f = await setup();
    await pending(f);
    f.authority.process(f.socket);
    await f.observerSocket.drain();
    const replacement = await drop(f.socket);
    f.authority.attach(replacement);
    for (let i = 0; i < boundary; i++) { replacement.deliver(); await micro(); }
    held(f, "helloAB");
    replacement.drop();
    await vi.advanceTimersByTimeAsync(1000);
    const retry = last();
    expect(retry).not.toBe(replacement);
    f.authority.attach(retry);
    await retry.drain();
    if (last() !== retry) { f.authority.attach(last(), true); await last().drain(); }
    await f.authority.settle();
    converged(f, "helloAB");
  });

  test("a complete echo before a lost ack confirms only the original batch", async () => {
    const f = await setup();
    await pending(f);
    f.authority.process(f.socket);
    f.socket.deliver();
    await micro();
    const replacement = await drop(f.socket);
    expect(new URL(replacement.url).searchParams.get("version")).toBe("1");
    f.authority.attach(replacement);
    await replacement.drain();
    await f.authority.settle();
    converged(f, "helloAB");
  });

  test("saving during judgment withholds PUT past four seconds and resumes after the verdict", async () => {
    const f = await setup(); await pending(f);
    f.authority.process(f.socket);
    const replacement = await drop(f.socket);
    f.authority.attach(replacement);
    replacement.deliver(); await micro();
    const saving = saveTab(f.tab);
    await vi.advanceTimersByTimeAsync(4001); await saving;
    held(f, "helloAB");
    expect(replacement.pushes()).toHaveLength(0);
    await replacement.drain();
    await f.authority.settle();
    await saveTab(readTab(f.tab.id)!);
    converged(f, "helloAB");
    expect(isDirty(readTab(f.tab.id)!)).toBe(false);
  });

  test("accepted history with a disk conflict stays unflushed without replay", async () => {
    const f = await setup();
    await pending(f, 1, "");
    f.authority.process(f.socket);
    const replacement = await drop(f.socket);
    f.authority.attach(replacement);
    replacement.inbound.find(frame => frame.type === "conflict")!.active = true;
    await replacement.drain();
    await f.observerSocket.drain();
    expect([text(f.view), text(f.observer), f.authority.text.toString()]).toEqual(Array(3).fill("helloA"));
    expect(f.authority.disk).toBe("hello");
    expect(f.tab.diskConflicted).toBe(true);
    expect(isDirty(f.tab)).toBe(true);
    expect(replacement.pushes()).toHaveLength(0);
    expect(api.write).not.toHaveBeenCalled();
  });
});

describe("late pushes from retired attachments", () => {
  for (const timing of ["before-answer", "before-retry", "after-retry"] as const) {
    test.each(["tail", "multiple", "undo", "net-zero", "independent"] as const)(`${timing}: %s keeps exact update identity`, async shape => {
      const f = await setup();
      if (shape === "net-zero") {
        append(f.view, "A"); expect(undo(f.view)).toBe(true); await micro();
        expect(f.socket.pushes()[0]!.updates).toHaveLength(2);
        append(f.view, "C"); await micro();
      } else await pending(f, shape === "multiple" ? 2 : 1, shape === "undo" ? "" : "C");
      if (shape === "undo") { expect(undo(f.view)).toBe(true); await micro(); }
      const expected = text(f.view);
      const original = f.socket.pushes()[0]!;
      let replacement = await drop(f.socket);
      if (timing === "before-answer") f.authority.process(f.socket);
      f.authority.attach(replacement);
      await replacement.drain();
      if (timing !== "before-answer") {
        // An empty catch-up is unknown, so ask for a fresh snapshot.
        expect(last()).not.toBe(replacement);
        replacement = last();
        f.authority.attach(replacement, true);
        await replacement.drain();
        if (timing === "before-retry") f.authority.process(f.socket);
        else f.authority.process(replacement);
        await replacement.drain();
        expect(text(f.view)).toBe(expected);
        if (timing === "before-retry") f.authority.process(replacement);
        else f.authority.process(f.socket);
      }
      await f.authority.settle();
      converged(f, expected);
      if (timing !== "before-answer") expect(replacement.pushes()[0]).toEqual(original);
      expect(f.authority.accepted.filter(p => p.version === 0)).toHaveLength(1);
      if (shape === "independent") {
        append(f.observer, "P"); await micro();
        const peer = f.observerSocket.pushes().at(-1)!;
        expect(peer.updates[0]!.clientID).not.toBe(original.updates[0]!.clientID);
        await f.authority.settle();
        converged(f, expected + "P");
        expect(undo(f.view)).toBe(true); await micro();
        await f.authority.settle(); converged(f, "helloP");
        expect(redo(f.view)).toBe(true); await micro();
        await f.authority.settle(); converged(f, expected + "P");
      }
      if (shape === "undo") {
        expect(redo(f.view)).toBe(true); await micro();
        await f.authority.settle();
        converged(f, "helloA");
      }
    });
  }
});

describe("snapshot decisions", () => {
  test.each([false, true])("destroyed lineage with a newer accepted snapshot progresses without a choice, tail=%s", async tail => {
    const f = await setup(); await pending(f, 1, tail ? "B" : "");
    f.authority.process(f.socket);
    f.view.destroy(); editors.splice(editors.indexOf(f.view), 1);
    releaseDocSession(f.tab.id, { immediate: true });
    const session = acquireDocSession(f.tab)!;
    const replacement = last();
    f.view = mount(f.tab, session); await micro();
    f.authority.attach(replacement, true); await replacement.drain();
    expect(session.firstAttachChoicePending()).toBe(false);
    expect(replacement.pushes()).toHaveLength(tail ? 1 : 0);
    await f.authority.settle(); converged(f, tail ? "helloAB" : "helloA");
  });

  test.each(["version", "sent text"])("destroyed lineage without its %s is held rather than guessed", async missing => {
    const f = await setup(); await pending(f);
    f.authority.process(f.socket);
    f.view.destroy(); editors.splice(editors.indexOf(f.view), 1);
    releaseDocSession(f.tab.id, { immediate: true });
    if (missing === "version") f.tab.authorityVersion = null;
    else f.tab.lastLivePushText = undefined;
    const session = acquireDocSession(f.tab)!;
    const replacement = last();
    f.view = mount(f.tab, session); await micro();
    f.authority.attach(replacement, true); await replacement.drain();
    held(f, "helloAB");
    expect(session.firstAttachChoicePending()).toBe(true);
    expect(replacement.pushes()).toHaveLength(0);
  });

  test("independent replacements retain the order of the sent prefix before the tail", async () => {
    const f = await setup("abc");
    f.view.dispatch({ changes: { from: 0, to: 1, insert: "A" } });
    f.view.dispatch({ changes: { from: 1, to: 2, insert: "B" } });
    await micro();
    expect(f.socket.pushes()[0]!.updates).toHaveLength(2);
    f.view.dispatch({ changes: { from: 2, to: 3, insert: "C" } }); await micro();
    const replacement = await drop(f.socket);
    f.authority.attach(replacement, true); await replacement.drain();
    f.authority.process(f.socket);
    await replacement.drain();
    await f.authority.settle();
    converged(f, "ABC");
  });

  test.each(["judge", "fresh", "choice"] as const)("remount during %s cannot compose an unresolved prefix", async stage => {
    const f = await setup(); await pending(f, 2, "C");
    let replacement = await drop(f.socket);
    if (stage !== "judge") {
      replacement.open();
      replacement.inbound.push({ type: "hello" }, { type: "conflict", active: false }, { type: "flush", dirty: false });
      await replacement.drain();
      replacement = last();
    }
    if (stage === "choice") {
      f.authority.version = 3;
      f.authority.text = Text.of(["peer"]);
      f.authority.attach(replacement, true); await replacement.drain();
    }
    f.view.destroy(); editors.splice(editors.indexOf(f.view), 1);
    f.view = mount(f.tab, f.session); await micro();
    if (stage !== "choice") { f.authority.attach(replacement, true); await replacement.drain(); }
    held(f, "helloABC");
    expect(sockets.slice(2).flatMap(s => s.pushes())).toHaveLength(0);
    expect(f.session.firstAttachChoicePending()).toBe(true);
  });

  test.each(["rename", "offline", "read-only", "CRLF"] as const)("%s preserves an unresolved local buffer without PUT", async kind => {
    const f = await setup(); await pending(f);
    let replacement = await drop(f.socket);
    if (kind === "rename") {
      rekeyTabsForRename("notes/a.md", "notes/b.md");
      f.tab = readTab(f.tab.id)!;
      const session = acquireDocSession(f.tab)!;
      replacement = last();
      f.view.destroy(); editors.splice(editors.indexOf(f.view), 1);
      f.view = mount(f.tab, session); await micro();
    }
    if (kind === "read-only") f.tab.readMode = true;
    if (kind === "offline") {
      replacement.drop(); await vi.advanceTimersByTimeAsync(1000);
      last().drop(); await vi.advanceTimersByTimeAsync(2000);
      last().drop();
    } else {
      replacement.open();
      replacement.inbound.push({ type: "hello" }, { ...f.authority.snapshot(), doc: kind === "CRLF" ? "hello\r\n" : "hello" });
      await replacement.drain();
    }
    const saving = saveTab(f.tab);
    await vi.advanceTimersByTimeAsync(6001); await saving;
    held(f, "helloAB");
    expect(sockets.slice(2).flatMap(s => s.pushes())).toHaveLength(0);
  });

  test("reseed after an accepted-text snapshot preserves the original undo action", async () => {
    const f = await setup(); await pending(f);
    f.authority.process(f.socket);
    await f.observerSocket.drain();
    const replacement = await drop(f.socket);
    f.authority.attach(replacement, true); await replacement.drain();
    expect(replacement.pushes()[0]!.updates[0]!.clientID).not.toBe(f.socket.pushes()[0]!.updates[0]!.clientID);
    await f.authority.settle();
    converged(f, "helloAB");
    expect(undo(f.view)).toBe(true); await micro();
    await f.authority.settle();
    converged(f, "hello");
    expect(redo(f.view)).toBe(true); await micro();
    await f.authority.settle(); converged(f, "helloAB");
  });

  test("a newer snapshot at the base text rebuilds with a fresh id and sends the complete local text", async () => {
    const f = await setup(); await pending(f);
    const replacement = await drop(f.socket);
    f.authority.version = 2;
    f.authority.attach(replacement, true); await replacement.drain();
    const retry = replacement.pushes()[0]!;
    expect(retry.updates[0]!.clientID).not.toBe(f.socket.pushes()[0]!.updates[0]!.clientID);
    await f.authority.settle();
    expect([text(f.view), f.authority.text.toString(), f.authority.disk]).toEqual(Array(3).fill("helloAB"));
  });

  test("discarding a held batch keeps its classic-save guard until a version advance", async () => {
    const f = await setup(); await pending(f);
    const replacement = await drop(f.socket);
    f.view.destroy(); editors.splice(editors.indexOf(f.view), 1);
    f.view = mount(f.tab, f.session); await micro();
    f.authority.attach(replacement, true); await replacement.drain();
    expect(f.session.firstAttachChoicePending()).toBe(true);
    expect(f.session.chooseFirstAttach("reload")).toBe(true);
    expect(text(f.view)).toBe("hello");
    const saving = saveTab(f.tab);
    await vi.advanceTimersByTimeAsync(4001); await saving;
    expect(api.write).not.toHaveBeenCalled();
    append(f.view, "B"); await micro();
    f.authority.process(f.socket);
    await replacement.drain();
    await f.authority.settle();
    converged(f, "helloAB");
  });

  test("a same-version snapshot preserves undo history through a pending retry", async () => {
    const f = await setup(); await pending(f, 1, "");
    const replacement = await drop(f.socket);
    f.authority.attach(replacement, true); await replacement.drain();
    await f.authority.settle(); converged(f, "helloA");
    expect(undo(f.view)).toBe(true); await micro();
    await f.authority.settle(); converged(f, "hello");
    expect(redo(f.view)).toBe(true); await micro();
    await f.authority.settle(); converged(f, "helloA");
  });

  test.each(["local", "base", "sent", "divergent", "remount"] as const)("snapshot matching %s preserves the local text", async kind => {
    const f = await setup();
    await pending(f);
    const replacement = await drop(f.socket);
    const value = kind === "local" ? "helloAB" : kind === "sent" ? "helloA" : kind === "divergent" ? "PhelloA" : "hello";
    const version = value === "hello" ? 0 : 3;
    f.authority.text = Text.of([value]);
    f.authority.version = version;
    if (kind === "remount") {
      f.view.destroy(); editors.splice(editors.indexOf(f.view), 1);
      f.view = mount(f.tab, f.session); await micro();
    }
    replacement.open();
    replacement.inbound.push({ type: "hello" }, f.authority.snapshot());
    await replacement.drain();
    expect(text(f.view)).toBe("helloAB");
    expect(api.write).not.toHaveBeenCalled();
    if (kind === "divergent" || kind === "remount") {
      held(f, "helloAB");
      expect(f.session.firstAttachChoicePending()).toBe(true);
      expect(replacement.pushes()).toHaveLength(0);
      append(f.view, "D"); await micro();
      await saveTab(f.tab);
      held(f, "helloABD");
      expect(replacement.pushes()).toHaveLength(0);
    } else if (kind === "local") expect(replacement.pushes()).toHaveLength(0);
    else {
      const push = replacement.pushes()[0]!;
      expect(push.updates).toHaveLength(1);
      let result = Text.of([value]);
      for (const u of push.updates) result = ChangeSet.fromJSON(u.changes).apply(result);
      expect(result.toString()).toBe(kind === "base" ? "helloA" : "helloAB");
      if (kind === "base") expect(push).toEqual(f.socket.pushes()[0]);
      else expect(push.updates[0]!.clientID).not.toBe(f.socket.pushes()[0]!.updates[0]!.clientID);
    }
  });

  test.each(["judge", "snapshot", "choice"] as const)("pane settlement during %s preserves the current tab and tail", async state => {
    const f = await setup();
    enterPaneMode();
    await pending(f);
    f.authority.process(f.socket);
    const replacement = await drop(f.socket);
    f.authority.attach(replacement, state !== "judge");
    if (state === "choice") replacement.inbound.find(frame => frame.type === "snapshot")!.doc = "PhelloA";
    if (state !== "judge") await replacement.drain();
    commitPaneMode();
    await micro();
    expect(readTab(f.tab.id)!.content).toBe("helloAB");
    if (state === "judge") { await replacement.drain(); await f.authority.settle(); converged(f, "helloAB"); }
    else expect(api.write).not.toHaveBeenCalled();
  });

  test("a snapshot after pane settlement uses the session's sent text", async () => {
    const f = await setup();
    enterPaneMode();
    await pending(f);
    f.authority.process(f.socket);
    const replacement = await drop(f.socket);
    f.authority.attach(replacement, true);
    commitPaneMode(); await micro();
    await replacement.drain();
    await f.authority.settle();
    converged(f, "helloAB");
    expect(readTab(f.tab.id)!.content).toBe("helloAB");
  });

  test("linger expiry with a queued push holds a reopened editor at the unchanged base", async () => {
    const f = await setup();
    await pending(f);
    f.view.destroy(); editors.splice(editors.indexOf(f.view), 1);
    releaseDocSession(f.tab.id);
    await vi.advanceTimersByTimeAsync(DOC_RELEASE_LINGER_MS);
    const session = acquireDocSession(f.tab)!;
    const replacement = last();
    f.view = mount(f.tab, session); await micro();
    f.authority.attach(replacement, true); await replacement.drain();
    held(f, "helloAB");
    expect(session.firstAttachChoicePending()).toBe(true);
    expect(replacement.pushes()).toHaveLength(0);
  });
});

describe("initial answer deadline", () => {
  test.each(["hello-close", "constructor", "timeout"])("a required snapshot still recovers the tail after %s", async interruption => {
    const f = await setup(); await pending(f);
    if (interruption === "constructor") {
      let failed = false;
      setSocketFactory(url => {
        if (!failed) { failed = true; throw new Error("dial failed"); }
        return new Socket(url) as unknown as WebSocket;
      });
    }
    f.socket.inbound.push({ type: "updates", version: 9, updates: [] }); await f.socket.drain();
    if (interruption === "constructor") await vi.advanceTimersByTimeAsync(500);
    else {
      const attempt = last();
      attempt.open(); attempt.inbound.push({ type: "hello" }); await attempt.drain();
      if (interruption === "timeout") await vi.advanceTimersByTimeAsync(DOC_SNAPSHOT_TIMEOUT_MS);
      else attempt.drop();
      await vi.advanceTimersByTimeAsync(500);
    }
    const replacement = last();
    f.authority.attach(replacement); await replacement.drain();
    await f.authority.settle(); converged(f, "helloAB");
  });

  test("a retired acknowledgment cannot settle the replacement's pending tail", async () => {
    const f = await setup(); await pending(f);
    const stale = f.socket.onmessage!;
    f.authority.process(f.socket);
    const replacement = await drop(f.socket);
    f.authority.attach(replacement); await replacement.drain();
    expect(replacement.pushes()).toHaveLength(1);
    stale({ data: JSON.stringify({ type: "push-ok", version: 1 }) });
    await micro();
    expect(replacement.pushes()).toHaveLength(1);
    held(f, "helloAB");
    await f.authority.settle(); converged(f, "helloAB");
  });

  test("a retired close cannot retire the recovered socket", async () => {
    const f = await setup();
    const staleClose = f.socket.onclose!;
    const replacement = await drop(f.socket);
    f.authority.attach(replacement); await replacement.drain();
    await f.authority.settle(); converged(f, "hello");
    staleClose();
    append(f.view, "C"); await micro();
    await f.authority.settle(); converged(f, "helloC");
    expect(replacement.readyState).toBe(1);
  });

  test("a complete snapshot cancels its answer deadline", async () => {
    const f = await setup(); await pending(f);
    const replacement = await drop(f.socket);
    replacement.open(); replacement.inbound.push({ type: "hello" }); await replacement.drain();
    await vi.advanceTimersByTimeAsync(DOC_SNAPSHOT_TIMEOUT_MS - 1);
    f.authority.attachments.add(replacement);
    replacement.inbound.push(f.authority.snapshot()); await replacement.drain();
    await f.authority.settle(); converged(f, "helloAB");
    const count = sockets.length;
    await vi.advanceTimersByTimeAsync(1001);
    expect(replacement.readyState).toBe(1);
    expect(sockets).toHaveLength(count);
    append(f.view, "C"); await micro();
    await f.authority.settle(); converged(f, "helloABC");
  });

  test("without an unresolved batch the snapshot bound closes the socket too, and the save stays the session's", async () => {
    const f = await setup();
    f.socket.inbound.push({ type: "updates", version: 9, updates: [] }); await f.socket.drain();
    const replacement = last();
    replacement.open(); replacement.inbound.push({ type: "hello" }); await replacement.drain();
    append(f.view, "X"); await micro();
    const saving = saveTab(f.tab);
    await vi.advanceTimersByTimeAsync(4001); await saving;
    expect(api.write).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(DOC_SNAPSHOT_TIMEOUT_MS - 4001);
    expect(replacement.readyState).toBe(3);
    await saveTab(f.tab);
    held(f, "helloX");
    expect(readTab(f.tab.id)!.doc?.answerTimedOut).toBe(true);
    await vi.advanceTimersByTimeAsync(500);
    const next = last();
    expect(next).not.toBe(replacement);
    f.authority.attach(next, true); await next.drain();
    await f.authority.settle(); converged(f, "helloX");
    expect(readTab(f.tab.id)!.doc?.answerTimedOut).toBeFalsy();
  });

  test("hello-only attempts close at the bound and back off until a complete answer", async () => {
    const f = await setup();
    await pending(f);
    let replacement = await drop(f.socket);
    for (const delay of [1000, 2000, 4000, 8000, 8000]) {
      replacement.open();
      replacement.inbound.push({ type: "hello" }); await replacement.drain();
      const stale = replacement.onmessage!;
      await vi.advanceTimersByTimeAsync(DOC_SNAPSHOT_TIMEOUT_MS - 1);
      expect(replacement.readyState).toBe(1);
      await vi.advanceTimersByTimeAsync(1);
      expect(replacement.readyState).toBe(3);
      held(f, "helloAB");
      expect(f.tab.doc?.state).toBe("degraded");
      await saveTab(f.tab);
      expect(api.write).not.toHaveBeenCalled();
      const count = sockets.length;
      await vi.advanceTimersByTimeAsync(delay - 1);
      expect(sockets).toHaveLength(count);
      await vi.advanceTimersByTimeAsync(1);
      expect(sockets).toHaveLength(count + 1);
      replacement = last();
      expect(new URL(replacement.url).searchParams.has("version")).toBe(false);
      stale({ data: JSON.stringify({ ...f.authority.snapshot(), doc: "late" }) });
      held(f, "helloAB");
    }
    f.authority.attach(replacement, true); await replacement.drain();
    await f.authority.settle();
    converged(f, "helloAB");
    await drop(replacement);
  });

  test("presence and an incomplete end marker do not cancel the answer deadline", async () => {
    const f = await setup(); await pending(f);
    const replacement = await drop(f.socket);
    replacement.open(); replacement.inbound.push({ type: "hello" }); await replacement.drain();
    for (let i = 0; i < 5; i++) {
      await vi.advanceTimersByTimeAsync(5000);
      replacement.inbound.push({ type: "cursor", id: 8, w: "peer", anchor: 0, head: 0, version: 0 });
      await replacement.drain();
    }
    replacement.inbound.push({ type: "conflict", active: false }); await replacement.drain();
    await vi.advanceTimersByTimeAsync(5000);
    expect(replacement.readyState).toBe(3);
    held(f, "helloAB");
  });

  test("a required snapshot survives constructor failure, close, hello and timeout", async () => {
    const f = await setup();
    append(f.view, "A"); await micro();
    let failed = false;
    setSocketFactory(url => {
      if (!failed) { failed = true; throw new Error("dial failed"); }
      return new Socket(url) as unknown as WebSocket;
    });
    f.socket.inbound.push({ type: "updates", version: 9, updates: [] });
    await f.socket.drain();
    await vi.advanceTimersByTimeAsync(500);
    let replacement = last();
    expect(new URL(replacement.url).searchParams.has("version")).toBe(false);
    replacement.drop(); await vi.advanceTimersByTimeAsync(1000);
    replacement = last();
    expect(new URL(replacement.url).searchParams.has("version")).toBe(false);
    replacement.open(); replacement.inbound.push({ type: "hello" }); await replacement.drain();
    append(f.view, "X"); await micro();
    const saving = saveTab(f.tab);
    await vi.advanceTimersByTimeAsync(4001); await saving;
    held(f, "helloAX");
    await vi.advanceTimersByTimeAsync(DOC_SNAPSHOT_TIMEOUT_MS - 4001 + 2000);
    replacement = last();
    expect(new URL(replacement.url).searchParams.has("version")).toBe(false);
    f.authority.attach(replacement, true); await replacement.drain();
    await f.authority.settle(); converged(f, "helloAX");
  });
});

describe("settlement recovery", () => {
  test("remount with a push in flight: after its echo and ack the new editor shows a peer's edit", async () => {
    const f = await setup();
    append(f.view, "A"); await micro();
    expect(f.socket.pushes()).toHaveLength(1);
    await remountView(f);
    f.authority.process(f.socket);
    await f.socket.drain(); await f.observerSocket.drain();
    expect(documents(f)).toEqual({ writer: "helloA", observer: "helloA", authority: "helloA" });
    f.observer.dispatch({ changes: { from: 0, insert: "P" } }); await micro();
    await f.authority.settle();
    expect({ ...documents(f), dirty: isDirty(readTab(f.tab.id)!), state: readTab(f.tab.id)!.doc?.state })
      .toEqual({ writer: "PhelloA", observer: "PhelloA", authority: "PhelloA", dirty: false, state: "attached" });
  });

  test("remount with a push in flight: the next local keystroke keeps the peer's edit", async () => {
    const f = await setup();
    append(f.view, "A"); await micro();
    await remountView(f);
    f.authority.process(f.socket);
    await f.socket.drain(); await f.observerSocket.drain();
    f.observer.dispatch({ changes: { from: 0, insert: "P" } }); await micro();
    await f.authority.settle();
    expect(f.authority.text.toString()).toBe("PhelloA");
    append(f.view, "B"); await micro();
    await f.authority.settle();
    expect({ ...documents(f), disk: f.authority.disk, dialog: conflictDialog.open })
      .toEqual({ writer: "PhelloAB", observer: "PhelloAB", authority: "PhelloAB", disk: "PhelloAB", dialog: false });
  });

  test("remount with a push in flight that a peer's edit made stale: the remounted text is not mapped over the peer's edit, so the session asks which text to keep and the next keystroke sends nothing", async () => {
    const f = await setup();
    f.observer.dispatch({ changes: { from: 0, insert: "P" } }); await micro();
    append(f.view, "A"); await micro();
    await remountView(f);
    f.authority.process(f.observerSocket);
    f.authority.process(f.socket);
    await f.socket.drain(); await f.observerSocket.drain();
    expect(f.authority.text.toString()).toBe("Phello");
    append(f.view, "B"); await micro();
    await f.authority.settle();
    expect({ ...documents(f), disk: f.authority.disk, dialog: conflictDialog.open, choice: f.session.firstAttachChoicePending(),
      pushes: f.socket.pushes().length }).toEqual({ writer: "helloAB", observer: "Phello", authority: "Phello", disk: "Phello",
      dialog: true, choice: true, pushes: 1 });
  });

  test("remount with a push in flight, no peer: a save after the answer needs no classic PUT", async () => {
    const f = await setup();
    append(f.view, "A"); await micro();
    await remountView(f);
    append(f.view, "B"); await micro();
    f.authority.process(f.socket);
    await f.socket.drain(); await f.observerSocket.drain();
    expect(f.socket.pushes()).toHaveLength(2);
    const saving = saveTab(readTab(f.tab.id)!);
    await micro();
    await f.authority.settle();
    await vi.advanceTimersByTimeAsync(2001); await saving;
    expect({ ...documents(f), puts: vi.mocked(api.write).mock.calls.length, pushes: f.socket.pushes().length })
      .toEqual({ writer: "helloAB", observer: "helloAB", authority: "helloAB", puts: 0, pushes: 2 });
  });

  test("a push refused behind a peer's edit, its stale answer lost with the socket: no choice is asked", async () => {
    const f = await setup();
    f.observer.dispatch({ changes: { from: 0, insert: "P" } }); await micro();
    append(f.view, "A"); await micro();
    f.authority.process(f.observerSocket);
    f.socket.deliver(); await micro();
    expect(text(f.view)).toBe("PhelloA");
    f.authority.process(f.socket);
    expect(f.authority.refused).toHaveLength(1);
    const replacement = await drop(f.socket);
    f.authority.attach(replacement); await replacement.drain();
    if (last() !== replacement) { f.authority.attach(last(), true); await last().drain(); }
    const asked = { dialog: conflictDialog.open, choice: f.session.firstAttachChoicePending(), url: new URL(replacement.url).searchParams.get("version") };
    await f.authority.settle();
    expect({ ...asked, ...documents(f) })
      .toEqual({ dialog: false, choice: false, url: "1", writer: "PhelloA", observer: "PhelloA", authority: "PhelloA" });
  });

  test("Overwrite completes after a late push settles a missing-lineage hold", async () => {
    const f = await setup();
    const replacement = await holdAfterRemount(f);
    f.authority.process(f.socket);
    await replacement.drain(); await f.observerSocket.drain();
    expect(f.authority.text.toString()).toBe("helloA");
    await overwriteConflictedTab();
    await micro();
    await f.authority.settle();
    const tab = readTab(f.tab.id)!;
    const after = { choice: f.session.firstAttachChoicePending(), dialog: conflictDialog.open, pushes: replacement.pushes().length, ...documents(f) };
    const saving = saveTab(tab); await vi.advanceTimersByTimeAsync(6001); await saving;
    append(f.view, "C"); await micro(); await f.authority.settle();
    expect({ ...after, saveError: tab.saveError, afterTyping: documents(f), pushesAfterTyping: replacement.pushes().length, puts: vi.mocked(api.write).mock.calls.length })
      .toEqual({ choice: false, dialog: false, pushes: 1, writer: "helloAB", observer: "helloAB", authority: "helloAB",
        saveError: null, afterTyping: { writer: "helloABC", observer: "helloABC", authority: "helloABC" }, pushesAfterTyping: 2, puts: 0 });
  });

  test("Overwrite completes after a peer edit refuses the held batch", async () => {
    const f = await setup();
    const replacement = await holdAfterRemount(f);
    f.socket.outbound.length = 0;
    f.observer.dispatch({ changes: { from: 0, insert: "P" } }); await micro();
    f.authority.process(f.observerSocket);
    await replacement.drain(); await f.observerSocket.drain();
    expect(f.authority.text.toString()).toBe("Phello");
    await overwriteConflictedTab();
    await micro();
    await yesOverObserver();
    await f.authority.settle();
    const tab = readTab(f.tab.id)!;
    const after = { choice: f.session.firstAttachChoicePending(), dialog: conflictDialog.open, pushes: replacement.pushes().length, ...documents(f) };
    const saving = saveTab(tab); await vi.advanceTimersByTimeAsync(6001); await saving;
    append(f.view, "C"); await micro(); await f.authority.settle();
    expect({ ...after, saveError: tab.saveError, afterTyping: documents(f), pushesAfterTyping: replacement.pushes().length })
      .toEqual({ choice: false, dialog: false, pushes: 1, writer: "helloAB", observer: "helloAB", authority: "helloAB",
        saveError: null, afterTyping: { writer: "helloABC", observer: "helloABC", authority: "helloABC" }, pushesAfterTyping: 2 });
  });

  test("missing-lineage hold with the old socket dead: Overwrite through the modal", async () => {
    const f = await setup();
    const replacement = await holdAfterRemount(f);
    f.socket.outbound.length = 0;
    await overwriteConflictedTab();
    await micro();
    await f.authority.settle();
    const tab = readTab(f.tab.id)!;
    expect({ choice: f.session.firstAttachChoicePending(), dialog: conflictDialog.open, saveError: tab.saveError,
      pushes: replacement.pushes().length, ...documents(f) })
      .toEqual({ choice: true, dialog: true, saveError: "Overwrite waits for the server's document to change: the last sent edits may still arrive. Those edits or another writer's edit end the wait; this tab's typing does not. With no other writer it may never end: choose Use server text to go on.", pushes: 0, writer: "helloAB", observer: "hello", authority: "hello" });
    expect(api.write).not.toHaveBeenCalled();
  });

  test("destroyed-lineage hold with the old socket dead: Overwrite through the modal", async () => {
    const f = await setup(); await pending(f);
    f.view.destroy(); editors.splice(editors.indexOf(f.view), 1);
    releaseDocSession(f.tab.id, { immediate: true });
    f.socket.outbound.length = 0;
    const session = acquireDocSession(f.tab)!;
    const replacement = last();
    f.view = mount(f.tab, session); await micro();
    f.authority.attach(replacement, true); await replacement.drain();
    expect(session.firstAttachChoicePending()).toBe(true);
    await overwriteConflictedTab();
    await micro();
    await f.authority.settle();
    const tab = readTab(f.tab.id)!;
    expect({ choice: session.firstAttachChoicePending(), dialog: conflictDialog.open, saveError: tab.saveError,
      pushes: replacement.pushes().length, ...documents(f) })
      .toEqual({ choice: true, dialog: true, saveError: "Overwrite waits for the server's document to change: the last sent edits may still arrive. Those edits or another writer's edit end the wait; this tab's typing does not. With no other writer it may never end: choose Use server text to go on.", pushes: 0, writer: "helloAB", observer: "hello", authority: "hello" });
    expect(api.write).not.toHaveBeenCalled();
  });

  test("Use server text with the old socket dead explains the unsaved guard", async () => {
    const f = await setup();
    const replacement = await holdAfterRemount(f);
    f.socket.outbound.length = 0;
    await reloadConflictedTab();
    await micro();
    await f.authority.settle();
    const tab = readTab(f.tab.id)!;
    const first = { dirty: isDirty(tab), saveError: tab.saveError, unresolved: tab.unresolvedLivePush === true };
    const saving = saveTab(tab); await vi.advanceTimersByTimeAsync(6001); await saving;
    await vi.advanceTimersByTimeAsync(120_000);
    await f.authority.settle();
    expect({ first, later: { dirty: isDirty(tab), saveError: tab.saveError, unresolved: tab.unresolvedLivePush === true },
      ...documents(f), pushes: replacement.pushes().length, puts: vi.mocked(api.write).mock.calls.length })
      .toEqual({ first: { dirty: true, saveError: "Saving resumes when the server's document changes: your next edit, another writer's edit or the last sent edits arriving ends the wait.", unresolved: true }, later: { dirty: true, saveError: "Saving resumes when the server's document changes: your next edit, another writer's edit or the last sent edits arriving ends the wait.", unresolved: true },
        writer: "hello", observer: "hello", authority: "hello", pushes: 0, puts: 0 });
  });
});

describe("settlement recovery controls", () => {
  test("a remount with nothing in flight keeps the editor live for a peer's edit", async () => {
    const f = await setup();
    append(f.view, "A"); await micro();
    await f.authority.settle();
    await remountView(f);
    f.observer.dispatch({ changes: { from: 0, insert: "P" } }); await micro();
    await f.authority.settle();
    append(f.view, "B"); await micro();
    await f.authority.settle();
    expect(documents(f)).toEqual({ writer: "PhelloAB", observer: "PhelloAB", authority: "PhelloAB" });
  });

  test("a stale answer delivered before the socket drops leaves no choice", async () => {
    const f = await setup();
    f.observer.dispatch({ changes: { from: 0, insert: "P" } }); await micro();
    append(f.view, "A"); await micro();
    f.authority.process(f.observerSocket);
    f.socket.deliver(); await micro();
    f.authority.process(f.socket);
    f.socket.deliver(); await micro();
    const replacement = await drop(f.socket);
    f.authority.attach(replacement); await replacement.drain();
    if (last() !== replacement) { f.authority.attach(last(), true); await last().drain(); }
    const asked = { dialog: conflictDialog.open, choice: f.session.firstAttachChoicePending() };
    await f.authority.settle();
    expect({ ...asked, ...documents(f) })
      .toEqual({ dialog: false, choice: false, writer: "PhelloA", observer: "PhelloA", authority: "PhelloA" });
  });

  test("an accepted push learned from a bare snapshot (no flush frame follows one): the tab reads saved", async () => {
    const f = await setup(); await pending(f, 1, "");
    f.authority.process(f.socket);
    f.authority.flush();
    const replacement = await drop(f.socket);
    f.authority.attach(replacement, true);
    // The server's snapshot answer is the snapshot alone.
    replacement.inbound = replacement.inbound.filter(frame => frame.type === "hello" || frame.type === "snapshot");
    await replacement.drain(); await f.observerSocket.drain();
    await vi.advanceTimersByTimeAsync(60_000);
    const tab = readTab(f.tab.id)!;
    expect({ ...documents(f), disk: f.authority.disk, dirty: isDirty(tab), saveError: tab.saveError, pushes: replacement.pushes().length, state: tab.doc?.state })
      .toEqual({ writer: "helloA", observer: "helloA", authority: "helloA", disk: "helloA", dirty: false, saveError: null, pushes: 0, state: "attached" });
  });

  test("a remote update the editor fails to take: the fresh snapshot repairs the editor", async () => {
    const f = await setup();
    const dispatch = f.view.dispatch.bind(f.view);
    let fail = true;
    (f.view as unknown as { dispatch: (...specs: unknown[]) => void }).dispatch = (...specs: unknown[]) => {
      const tr = specs[0] as { docChanged?: boolean; annotation?: unknown };
      if (fail && tr && tr.docChanged === true && typeof tr.annotation === "function") {
        fail = false;
        throw new Error("editor refused the remote transaction");
      }
      return (dispatch as (...a: unknown[]) => void)(...specs);
    };
    f.observer.dispatch({ changes: { from: 0, insert: "P" } }); await micro();
    f.authority.process(f.observerSocket);
    await f.socket.drain(); await f.observerSocket.drain();
    expect(fail).toBe(false);
    const replacement = last();
    expect(replacement).not.toBe(f.socket);
    f.authority.attach(replacement, true); await replacement.drain();
    const afterSnapshot = text(f.view);
    const before = sockets.length;
    f.observer.dispatch({ changes: { from: 0, insert: "Q" } }); await micro();
    f.authority.process(f.observerSocket);
    await replacement.drain(); await f.observerSocket.drain();
    for (let i = 0; i < 3 && last() !== replacement && last().readyState === 0; i++) { f.authority.attach(last(), true); await last().drain(); }
    expect({ afterSnapshot, ...documents(f), redials: sockets.length - before })
      .toEqual({ afterSnapshot: "Phello", writer: "QPhello", observer: "QPhello", authority: "QPhello", redials: 0 });
  });
});

describe("settlement recovery boundaries", () => {
  test.each([undefined, -1, 0.5, Number.MAX_SAFE_INTEGER + 1])("invalid snapshot version %s retries through the backoff", async version => {
    const f = await setup(); await pending(f);
    const replacement = await drop(f.socket);
    replacement.open();
    replacement.inbound.push({ type: "hello" }, { ...f.authority.snapshot(), version });
    const count = sockets.length;
    await replacement.drain();
    expect(replacement.readyState).toBe(3);
    expect(sockets).toHaveLength(count);
    held(f, "helloAB");
    await vi.advanceTimersByTimeAsync(999);
    expect(sockets).toHaveLength(count);
    await vi.advanceTimersByTimeAsync(1);
    expect(sockets).toHaveLength(count + 1);
    expect(new URL(last().url).searchParams.has("version")).toBe(false);
    expect(last().pushes()).toHaveLength(0);
  });

  test("a throwing history mapping holds the original editor before reseeding", async () => {
    const f = await setup();
    // A gap in the stream: the page asks again from nothing, and what is
    // typed meanwhile is held until that snapshot.
    f.socket.inbound.push({ type: "updates", version: 9, updates: [] }); await f.socket.drain();
    const replacement = last();
    append(f.view, "A"); await micro();
    const before = f.view.state;
    const update = EditorState.prototype.update;
    let threw = false;
    vi.spyOn(EditorState.prototype, "update").mockImplementation(function (this: EditorState, ...specs: TransactionSpec[]) {
      if (this === before && specs.some(spec => spec.changes instanceof ChangeSet)) {
        threw = true;
        throw new Error("history mapping refused");
      }
      return update.apply(this, specs);
    });
    replacement.open();
    // The snapshot holds the shadow's text at a later version, so the edit
    // goes over it as the change set it is and the history mapping is what
    // fails; a snapshot with other text would ask before any mapping.
    replacement.inbound.push({ type: "hello" }, { ...f.authority.snapshot(), doc: "hello", version: 1 });
    await expect(replacement.drain()).resolves.toBeUndefined();
    expect(threw).toBe(true);
    expect(f.session.firstAttachChoicePending()).toBe(true);
    held(f, "helloA");
    expect(sockets.flatMap(s => s.pushes())).toHaveLength(0);
  });

  test.each(["updates", "snapshot", "closed"] as const)("a discarded batch stays guarded until %s fences it", async ending => {
    const f = await setup();
    const replacement = await holdAfterRemount(f);
    await reloadConflictedTab(); await micro();
    expect(f.session.isHoldingDiscardedBatch()).toBe(true);
    expect(readTab(f.tab.id)!.unresolvedLivePush).toBe(true);
    const flushing = f.session.flush(1);
    await vi.advanceTimersByTimeAsync(1);
    expect(await flushing).toBe("syncing");
    expect(isDirty(readTab(f.tab.id)!)).toBe(true);
    expect(api.write).not.toHaveBeenCalled();
    if (ending === "closed") {
      replacement.inbound.push({ type: "closed" });
    } else {
      f.authority.process(f.socket);
      if (ending === "snapshot") {
        const next = await drop(replacement);
        f.authority.attach(next, true); await next.drain();
      }
    }
    await replacement.drain(); await f.observerSocket.drain();
    expect(f.session.isHoldingDiscardedBatch()).toBe(false);
    expect(readTab(f.tab.id)!.unresolvedLivePush).toBe(false);
    if (ending !== "closed") {
      await f.authority.settle();
      converged(f, "helloA");
    }
    expect(readTab(f.tab.id)!.unresolvedLiveSave).toBe(false);
    expect(readTab(f.tab.id)!.saveError).toBeNull();
  });
});

describe("judgment proof boundaries", () => {
  test.each(["missing-conflict", "early-flush", "own-after-prefix"] as const)("%s cannot complete a catch-up verdict", async shape => {
    const f = await setup(); await pending(f);
    const sent = structuredClone(f.socket.pushes()[0]!.updates);
    const replacement = await drop(f.socket);
    replacement.open();
    const count = sockets.length;
    const updates = shape === "own-after-prefix"
      ? [...sent, { clientID: sent[0]!.clientID, changes: ChangeSet.of({ from: 6, insert: "B" }, 6).toJSON() }]
      : sent;
    replacement.inbound.push({ type: "hello" }, { type: "updates", version: 0, updates });
    if (shape !== "own-after-prefix") replacement.inbound.push({ type: "flush", dirty: false });
    if (shape !== "missing-conflict") replacement.inbound.push({ type: "conflict", active: false }, { type: "flush", dirty: false });
    await replacement.drain();
    held(f, "helloAB");
    expect(replacement.pushes()).toHaveLength(0);
    if (shape === "missing-conflict") {
      expect(sockets).toHaveLength(count);
      // The verdict is still awaited: the socket has not counted as up.
      expect(readTab(f.tab.id)!.doc?.state).toBe("reconnecting");
    } else {
      expect(sockets).toHaveLength(count + 1);
      expect(new URL(last().url).searchParams.has("version")).toBe(false);
    }
  });

  test("an accepted catch-up with no tail clears the unsaved mark and the next edit can push", async () => {
    const f = await setup(); await pending(f, 1, "");
    f.authority.process(f.socket); f.authority.flush();
    const replacement = await drop(f.socket);
    f.authority.attach(replacement); await replacement.drain(); await f.observerSocket.drain();
    converged(f, "helloA");
    expect(isDirty(readTab(f.tab.id)!)).toBe(false);
    expect(readTab(f.tab.id)!.unresolvedLivePush).toBe(false);
    append(f.view, "B"); await micro(); await f.authority.settle();
    converged(f, "helloAB");
  });

  test("a same-text snapshot at a different version reseeds before the next push", async () => {
    const f = await setup();
    const replacement = await drop(f.socket);
    f.authority.version = 2;
    f.authority.attach(replacement, true); await replacement.drain();
    append(f.view, "A"); await micro();
    expect(replacement.pushes()[0]?.version).toBe(2);
    f.authority.process(replacement); await replacement.drain();
    f.authority.flush(); await replacement.drain();
    expect(text(f.view)).toBe("helloA");
    expect(f.authority.disk).toBe("helloA");
    expect(isDirty(readTab(f.tab.id)!)).toBe(false);
  });
});

describe("remount settlement boundaries", () => {
  test("a remount before redial requests a snapshot without attempting a lineage judgment", async () => {
    const f = await setup(); await pending(f);
    await remountView(f);
    const replacement = await drop(f.socket);
    expect(new URL(replacement.url).searchParams.has("version")).toBe(false);
    f.authority.attach(replacement, true); await replacement.drain();
    expect(f.session.firstAttachChoicePending()).toBe(true);
    held(f, "helloAB");
    expect(replacement.pushes()).toHaveLength(0);
  });

  test("an echoed batch settles during redial, and a waiting remount's tail met by another writer's update is held and asked about", async () => {
    const f = await setup(); await pending(f);
    f.authority.process(f.socket);
    f.socket.deliver(); await micro();
    expect(f.socket.inbound[0]?.type).toBe("push-ok");
    await remountView(f);
    const replacement = await drop(f.socket);
    await f.observerSocket.drain();
    f.observer.dispatch({ changes: { from: 0, insert: "P" } }); await micro();
    f.authority.process(f.observerSocket); await f.observerSocket.drain();
    f.authority.attach(replacement); await replacement.drain();
    await f.authority.settle();
    // The tail attached as the difference of two texts, which is not mapped
    // under the other writer's update: the tab keeps its text and asks.
    expect(f.session.firstAttachChoicePending()).toBe(true);
    held(f, "helloAB");
    expect([text(f.observer), f.authority.text.toString()]).toEqual(["PhelloA", "PhelloA"]);
    // The tail went out once as the socket came up, before the catch-up was
    // heard. The server answered it stale, and it is not sent again.
    expect(replacement.pushes().map(push => push.version)).toEqual([1]);
  });

  test("a remount whose push the server took with nothing between attaches its tail as typed, mapping nothing, and sends it once", async () => {
    const f = await setup(); await pending(f);
    await remountView(f);
    f.authority.process(f.socket);
    const map = vi.spyOn(ChangeSet.prototype, "map");
    await f.socket.drain(); await f.observerSocket.drain();
    const mapped = map.mock.calls.length;
    map.mockRestore();
    await f.authority.settle();
    expect({ choice: f.session.firstAttachChoicePending(), mapped, pushes: f.socket.pushes().length }).toEqual({
      choice: false, mapped: 0, pushes: 2 });
    converged(f, "helloAB");
  });
});

describe("discarded save ownership", () => {
  test("the wait reason follows the tab replaced while a save is pending", async () => {
    const f = await setup(); await holdAfterRemount(f);
    await reloadConflictedTab(); await micro();
    const prior = readTab(f.tab.id)!;
    const saving = saveTab(prior);
    await micro();
    // A move puts a copy in the tab's place in the layout.
    reorderTab("pane-test", f.tab.id, 1); await micro();
    expect(readTab(f.tab.id)).not.toBe(prior);
    await vi.advanceTimersByTimeAsync(4001); await saving;
    expect(readTab(f.tab.id)!.saveError).toBe("Saving resumes when the server's document changes: your next edit, another writer's edit or the last sent edits arriving ends the wait.");
    expect(isDirty(readTab(f.tab.id)!)).toBe(true);
    expect(api.write).not.toHaveBeenCalled();
  });
});

describe("remount after an already applied peer update", () => {
  test.each(["stale", "dial"] as const)("%s preserves a peer edit received before the old editor unmounted", async answer => {
    const f = await setup();
    f.observer.dispatch({ changes: { from: 0, insert: "P" } }); await micro();
    await pending(f);
    f.authority.process(f.observerSocket);
    f.socket.deliver(); await micro();
    expect(text(f.view)).toBe("PhelloAB");
    await remountView(f);
    f.authority.process(f.socket);
    if (answer === "dial") {
      const replacement = await drop(f.socket);
      f.authority.attach(replacement); await replacement.drain();
    } else {
      await f.socket.drain();
    }
    await f.authority.settle();
    converged(f, "PhelloAB");
    expect(f.session.firstAttachChoicePending()).toBe(false);
  });
});

describe("unreadable remount base", () => {
  test("an unreadable collab field during teardown holds the already-rebased local text", async () => {
    const f = await setup();
    f.observer.dispatch({ changes: { from: 0, insert: "P" } }); await micro();
    await pending(f);
    f.authority.process(f.observerSocket);
    f.socket.deliver(); await micro();
    expect(text(f.view)).toBe("PhelloAB");
    const state = f.view.state;
    const read = state.field.bind(state);
    const fieldRead = vi.spyOn(state, "field");
    expect(getSyncedVersion(state)).toBe(1);
    const collabField = fieldRead.mock.calls.at(-1)![0];
    fieldRead.mockImplementation((field, require) => {
      if (field === collabField) throw new Error("collab field unavailable during teardown");
      return require === false ? read(field, false) : read(field);
    });
    await remountView(f);
    fieldRead.mockRestore();
    f.authority.process(f.socket);
    await f.socket.drain(); await f.observerSocket.drain();
    expect(f.session.firstAttachChoicePending()).toBe(true);
    held(f, "PhelloAB");
    expect(f.socket.pushes()).toHaveLength(1);
    expect(f.authority.text.toString()).toBe("Phello");
  });
});

describe("judgment transaction construction", () => {
  test("a throwing editor transaction during the dry run leaves snapshot recovery able to confirm the prefix", async () => {
    const f = await setup(); await pending(f);
    let armed = false;
    let throws = 0;
    f.view.dispatch({ effects: StateEffect.appendConfig.of(EditorState.transactionExtender.of(() => {
      if (armed) { armed = false; throws++; throw new Error("editor rejected the catch-up transaction"); }
      return null;
    })) });
    f.authority.process(f.socket); f.authority.flush();
    const replacement = await drop(f.socket);
    f.authority.attach(replacement);
    armed = true;
    await replacement.drain();
    expect(throws).toBe(1);
    expect(last()).not.toBe(replacement);
    expect(new URL(last().url).searchParams.has("version")).toBe(false);
    held(f, "helloAB");
    f.authority.attach(last(), true); await last().drain();
    await f.authority.settle();
    converged(f, "helloAB");
    expect(f.session.firstAttachChoicePending()).toBe(false);
  });
});

describe("recovered authority answers", () => {
  test("an equal recovered version answers incrementally without a snapshot", async () => {
    const f = await setup("hello", 2);
    const replacement = await drop(f.socket);
    f.authority.attach(replacement);
    expect(replacement.inbound.map(frame => frame.type)).toEqual(["hello", "conflict", "flush"]);
    await replacement.drain();
    append(f.view, "A"); await micro(); await f.authority.settle();
    converged(f, "helloA");
  });
});

const WAIT = "Overwrite waits for the server's document to change: the last sent edits may still arrive. Those edits or another writer's edit end the wait; this tab's typing does not. With no other writer it may never end: choose Use server text to go on.";
const DISCARDED = "Saving resumes when the server's document changes: your next edit, another writer's edit or the last sent edits arriving ends the wait.";
const CHOICE = "Saving paused: choose which text to keep.";
function settlementState(f: Fixture, session: DocSession = f.session) {
  const tab = readTab(f.tab.id)!;
  return { writer: text(f.view), observer: text(f.observer), authority: f.authority.text.toString(), disk: f.authority.disk,
    dialog: conflictDialog.open, choice: session.firstAttachChoicePending(), dirty: isDirty(tab), saveError: tab.saveError ?? null, state: tab.doc?.state };
}
const cleanSettlement = (doc: string) => ({ writer: doc, observer: doc, authority: doc, disk: doc, dialog: false, choice: false, dirty: false, saveError: null, state: "attached" });
const peerInsert = (f: Fixture, insert = "P") => f.observer.dispatch({ changes: { from: 0, insert } });
function saveState(f: Fixture) {
  const tab = readTab(f.tab.id)!;
  return { saveError: tab.saveError ?? null, dirty: isDirty(tab), state: tab.doc?.state ?? null, livePush: tab.unresolvedLivePush === true, liveSave: tab.unresolvedLiveSave === true };
}

describe("document refusal and choice settlement", () => {
  test("two remounts, refusal, a peer edit taken before the first unmount, typing in both later mounts", async () => {
    const f = await setup();
    peerInsert(f); await micro();
    await pending(f);
    f.authority.process(f.observerSocket);
    f.socket.deliver(); await micro();
    expect(text(f.view)).toBe("PhelloAB");
    await remountView(f);
    append(f.view, "C"); await micro();
    await remountView(f);
    append(f.view, "D"); await micro();
    f.authority.process(f.socket);
    await f.socket.drain(); await f.observerSocket.drain();
    await f.authority.settle();
    expect(settlementState(f)).toEqual(cleanSettlement("PhelloABCD"));
  });

  test("a push refused behind a peer's edit, the socket drops before the broadcast and the stale answer: ask which text to keep", async () => {
    const f = await setup();
    peerInsert(f); await micro();
    append(f.view, "A"); await micro();
    f.authority.process(f.observerSocket);
    f.authority.process(f.socket);
    expect(f.authority.refused).toHaveLength(1);
    const replacement = await drop(f.socket);
    f.authority.attach(replacement); await replacement.drain();
    if (last() !== replacement) { f.authority.attach(last(), true); await last().drain(); }
    const asked = { dialog: conflictDialog.open, choice: f.session.firstAttachChoicePending() };
    await f.authority.settle();
    expect({ asked, ...settlementState(f) }).toEqual({ asked: { dialog: true, choice: true },
      ...cleanSettlement("Phello"), writer: "helloA", dialog: true, choice: true, dirty: true, saveError: CHOICE, state: "reconnecting" });
    expect(sockets.slice(2).flatMap(s => s.pushes())).toHaveLength(0);
  });

  test("the new editor binds before the old one unbinds, the old one had taken a peer's edit", async () => {
    const f = await setup();
    peerInsert(f); await micro();
    await pending(f);
    f.authority.process(f.observerSocket);
    f.socket.deliver(); await micro();
    expect(text(f.view)).toBe("PhelloAB");
    const old = f.view;
    f.view = mount(f.tab, f.session); await micro();
    old.destroy(); editors.splice(editors.indexOf(old), 1);
    f.authority.process(f.socket);
    await f.socket.drain(); await f.observerSocket.drain();
    await f.authority.settle();
    expect(settlementState(f)).toEqual(cleanSettlement("PhelloAB"));
  });

  test("Use server text, a new edit, then a drop before the late push is seen: ask again", async () => {
    const f = await setup();
    const replacement = await holdAfterRemount(f);
    await reloadConflictedTab(); await micro();
    expect(text(f.view)).toBe("hello");
    append(f.view, "B"); await micro();
    f.authority.process(f.socket);
    const next = await drop(replacement);
    f.authority.attach(next); await next.drain();
    if (last() !== next) { f.authority.attach(last(), true); await last().drain(); }
    const asked = conflictDialog.open;
    await f.authority.settle();
    expect({ asked, ...documents(f) }).toEqual({ asked: true, writer: "helloB", observer: "helloA", authority: "helloA" });
    held(f, "helloB");
    expect(f.session.firstAttachChoicePending()).toBe(true);
    expect(sockets.slice(sockets.indexOf(next)).flatMap(s => s.pushes())).toHaveLength(0);
  });

  test.each(["updates", "snapshot"])("a peer %s ends the Overwrite wait and restores the choice sentence", async (answer) => {
    const f = await setup();
    const replacement = await holdAfterRemount(f);
    f.socket.outbound.length = 0;
    await overwriteConflictedTab(); await micro();
    const waiting = { saveError: readTab(f.tab.id)!.saveError, dialog: conflictDialog.open };
    peerInsert(f); await micro();
    f.authority.process(f.observerSocket);
    if (answer === "updates") await replacement.drain();
    else replacement.inbound.length = 0;
    await f.observerSocket.drain();
    if (answer === "snapshot") {
      replacement.inbound.push(f.authority.snapshot()); await replacement.drain();
    }
    const moved = { saveError: readTab(f.tab.id)!.saveError, dialog: conflictDialog.open, choice: f.session.firstAttachChoicePending() };
    await overwriteConflictedTab(); await micro();
    await yesOverObserver();
    await f.authority.settle();
    expect({ waiting, moved, ...settlementState(f) }).toEqual({ waiting: { saveError: WAIT, dialog: true }, moved: { saveError: CHOICE, dialog: true, choice: true }, ...cleanSettlement("helloAB") });
  });

  test("Overwrite waits (destroyed lineage), the authority closes: the text can be saved", async () => {
    const f = await setup(); await pending(f);
    f.view.destroy(); editors.splice(editors.indexOf(f.view), 1);
    releaseDocSession(f.tab.id, { immediate: true });
    f.socket.outbound.length = 0;
    const session = acquireDocSession(f.tab)!;
    const replacement = last();
    f.view = mount(f.tab, session); await micro();
    f.authority.attach(replacement, true); await replacement.drain();
    await overwriteConflictedTab(); await micro();
    const waiting = readTab(f.tab.id)!.saveError;
    replacement.inbound.push({ type: "closed" }); await replacement.drain();
    const afterClosed = { choice: session.firstAttachChoicePending(), dialog: conflictDialog.open, ...saveState(f) };
    const saving = saveTab(readTab(f.tab.id)!);
    await vi.advanceTimersByTimeAsync(7000); await saving;
    const puts = vi.mocked(api.write).mock.calls.map(call => call[1]);
    // The closed frame ends the wait on the given-up batch, which cannot land
    // in a session that is gone, and not the unsaved mark: the tab's text is
    // not known written until the classic save writes it, and the server took
    // none of the edits it holds past the text it names.
    expect({ waiting, afterClosed, puts, writer: text(f.view), after: saveState(f) }).toEqual({ waiting: WAIT,
      afterClosed: { choice: false, dialog: false, saveError: DOC_SAVE_SENTENCES.stoppedUnpushed, dirty: true, state: "off",
        livePush: false, liveSave: true },
      puts: ["helloAB"], writer: "helloAB", after: { saveError: null, dirty: false, state: "off", livePush: false, liveSave: false } });
  });

  test("Use server text after a divergent restart snapshot on a clean authority: the tab reads saved", async () => {
    const f = await setup("hello", 2); await pending(f);
    await restart(f, "peer", 0, false);
    expect(conflictDialog.open).toBe(true);
    await reloadConflictedTab(); await micro();
    await f.authority.settle();
    await vi.advanceTimersByTimeAsync(60_000);
    expect({ writer: text(f.view), authority: f.authority.text.toString(), choice: f.session.firstAttachChoicePending(), ...saveState(f) })
      .toEqual({ writer: "peer", authority: "peer", choice: false, saveError: null, dirty: false, state: "attached", livePush: false, liveSave: false });
  });

  test("Use server text after the held batch was refused and the authority flushed: the tab reads saved", async () => {
    const f = await setup();
    const replacement = await holdAfterRemount(f);
    f.socket.outbound.length = 0;
    peerInsert(f); await micro();
    f.authority.process(f.observerSocket);
    await replacement.drain(); await f.observerSocket.drain();
    f.authority.flush(); await replacement.drain(); await f.observerSocket.drain();
    await reloadConflictedTab(); await micro();
    await f.authority.settle();
    await vi.advanceTimersByTimeAsync(60_000);
    expect({ writer: text(f.view), authority: f.authority.text.toString(), choice: f.session.firstAttachChoicePending(), ...saveState(f) })
      .toEqual({ writer: "Phello", authority: "Phello", choice: false, saveError: null, dirty: false, state: "attached", livePush: false, liveSave: false });
  });

  test("a settling snapshot from a dirty authority keeps the unsaved mark until its flush", async () => {
    const f = await setup(); await pending(f, 1, "");
    f.authority.process(f.socket);
    f.socket.drop();
    expect(readTab(f.tab.id)!.saveError).toBe("Save unconfirmed: reconnecting. Your text is still in this tab.");
    await vi.advanceTimersByTimeAsync(500);
    const replacement = last();
    const dropped = saveState(f);
    f.authority.attach(replacement, true); await replacement.drain();
    const snapshot = saveState(f);
    f.authority.flush(); await replacement.drain(); await f.observerSocket.drain();
    expect({ dropped, snapshot, flushed: saveState(f), writer: text(f.view) }).toEqual({
      dropped: { saveError: "Save unconfirmed: checking whether the last sent edits reached the server.", dirty: true, state: "reconnecting", livePush: true, liveSave: true },
      snapshot: { saveError: "Save unconfirmed: waiting for the server to write the document to disk.", dirty: true, state: "attached", livePush: false, liveSave: true },
      flushed: { saveError: null, dirty: false, state: "attached", livePush: false, liveSave: false }, writer: "helloA" });
  });

  test.each(["initial", "redial"])("a conflict transition after the %s snapshot cannot promote a session held behind a choice", async (answer) => {
    // A choice opened by a snapshot leaves the session's status where the
    // dial found it. The conflict and flush frames that end a resume's
    // answer promote a session; the same two frames later in a socket's
    // life answer no resume and promote nothing.
    let socket: Socket;
    let state: string;
    if (answer === "initial") {
      resetLayout([fileTab({ id: "writer", mode: "source", content: "local text", saved: "saved text" })]);
      const tab = readTab("writer")!;
      const session = acquireDocSession(tab)!;
      socket = last();
      mount(tab, session); await micro();
      socket.open();
      socket.inbound.push({ type: "hello" }, { type: "snapshot", path: "notes/a.md", version: 3, doc: "server text", dirty: false, mtime_ns: "1000000000", size: 11, cursors: [] });
      await socket.drain();
      expect(session.firstAttachChoicePending()).toBe(true);
      state = "connecting";
    } else {
      // A sent batch unanswered, the socket lost past the reconnect grace,
      // and the editor replaced: the redial's snapshot cannot place the batch.
      const f = await setup(); await pending(f);
      f.socket.drop();
      await vi.advanceTimersByTimeAsync(500); last().drop();
      await vi.advanceTimersByTimeAsync(1000); last().drop();
      await remountView(f);
      await vi.advanceTimersByTimeAsync(2000);
      socket = last();
      f.authority.attach(socket, true); await socket.drain();
      expect(f.session.firstAttachChoicePending()).toBe(true);
      state = "degraded";
    }
    expect(readTab("writer")!.doc?.state).toBe(state);
    socket.inbound.push({ type: "conflict", active: false }); await socket.drain();
    socket.inbound.push({ type: "flush", dirty: false }); await socket.drain();
    expect({ state: readTab("writer")!.doc?.state, pushes: socket.pushes().length }).toEqual({ state, pushes: 0 });
  });

  test("a socket loss keeps the discard sentence on the save line", async () => {
    const f = await setup();
    const replacement = await holdAfterRemount(f);
    await reloadConflictedTab(); await micro();
    await drop(replacement);
    expect(readTab(f.tab.id)!.saveError ?? null).toEqual(DISCARDED);
  });

  test("a save while a discarded batch waits and a fresh snapshot is pending says the discard sentence", async () => {
    const f = await setup();
    const replacement = await holdAfterRemount(f);
    await reloadConflictedTab(); await micro();
    replacement.inbound.push({ type: "updates", version: 9, updates: [] }); await replacement.drain();
    const next = last();
    expect(next).not.toBe(replacement);
    next.open(); next.inbound.push({ type: "hello" }); await next.drain();
    const saving = saveTab(readTab(f.tab.id)!); await vi.advanceTimersByTimeAsync(4001); await saving;
    expect({ saveError: readTab(f.tab.id)!.saveError ?? null, puts: vi.mocked(api.write).mock.calls.length }).toEqual({ saveError: DISCARDED, puts: 0 });
  });

  test("Use server text, a new edit, the session destroyed, the edit lands, the session acquired again: no stale reason while typing", async () => {
    const f = await setup();
    const replacement = await holdAfterRemount(f);
    f.socket.outbound.length = 0;
    await reloadConflictedTab(); await micro();
    append(f.view, "C"); await micro();
    expect(replacement.pushes()).toHaveLength(1);
    f.view.destroy(); editors.splice(editors.indexOf(f.view), 1);
    releaseDocSession(f.tab.id, { immediate: true });
    f.authority.process(replacement);
    const session = acquireDocSession(f.tab)!;
    const next = last();
    f.view = mount(f.tab, session); await micro();
    f.authority.attach(next, true); await next.drain();
    await f.authority.settle();
    const settled = { ...saveState(f), choice: session.firstAttachChoicePending() };
    append(f.view, "D"); await micro();
    const typing = saveState(f);
    await f.authority.settle();
    expect({ settled, typing, end: saveState(f), writer: text(f.view), authority: f.authority.text.toString() }).toEqual({
      settled: { saveError: null, dirty: false, state: "attached", livePush: false, liveSave: false, choice: false },
      typing: { saveError: null, dirty: true, state: "attached", livePush: false, liveSave: false },
      end: { saveError: null, dirty: false, state: "attached", livePush: false, liveSave: false }, writer: "helloCD", authority: "helloCD" });
  });
});


describe("document answer notices", () => {
  test.each(["snapshot", "choice", "closed"])("the silence notice lasts across retries and ends on %s", async answer => {
    const f = await setup(); await pending(f);
    const replacement = await drop(f.socket);
    replacement.open(); replacement.inbound.push({ type: "hello" }); await replacement.drain();
    expect(readTab(f.tab.id)!.doc?.answerTimedOut).toBeFalsy();
    await vi.advanceTimersByTimeAsync(DOC_SNAPSHOT_TIMEOUT_MS);
    expect(readTab(f.tab.id)!.doc?.answerTimedOut).toBe(true);
    expect(readTab(f.tab.id)!.saveError).toBe("Save unconfirmed: reconnecting after the server did not answer.");
    await vi.advanceTimersByTimeAsync(1000);
    const next = last();
    next.open(); next.inbound.push({ type: "hello" }); await next.drain();
    expect(readTab(f.tab.id)!.doc?.answerTimedOut).toBe(true);
    if (answer === "closed") {
      next.inbound.push({ type: "closed" }); await next.drain();
      expect(readTab(f.tab.id)!.saveError).toBe("Save unconfirmed: live editing stopped before the server confirmed the last sent edits. Your text is still in this tab.");
    } else {
      f.authority.attach(next, true);
      if (answer === "choice") next.inbound[next.inbound.length - 1] = { ...f.authority.snapshot(), doc: "peer", version: 1 };
      await next.drain();
      expect(f.session.firstAttachChoicePending()).toBe(answer === "choice");
    }
    expect(readTab(f.tab.id)!.doc?.answerTimedOut).toBeFalsy();
    held(f, "helloAB");
  });
});


describe("incremental answers from a reseeded authority", () => {
  test.each([
    { name: "unchanged length", initial: "hello", changes: [{ from: 0, to: 1 }, { from: 5, insert: "X" }], local: "elloX", peer: { from: 0, insert: "P" }, remote: "PelloX", choice: true },
    { name: "checkbox toggle", initial: "- [ ] a", changes: { from: 3, to: 4, insert: "x" }, local: "- [x] a", peer: { from: 3, to: 4, insert: " " }, remote: "- [ ] a", choice: false },
    { name: "changed length", initial: "hello", changes: { from: 5, insert: "A" }, local: "helloA", peer: { from: 0, insert: "P" }, remote: "PhelloA", choice: true },
  ])("an accepted $name push is not inferred refused from a new log", async ({ initial, changes, local, peer, remote, choice }) => {
    const f = await setup(initial);
    f.view.dispatch({ changes }); await micro();
    expect(f.socket.pushes()).toHaveLength(1);
    f.authority.process(f.socket);
    await f.observerSocket.drain();
    f.authority.flush();
    const count = sockets.length;
    await restartSockets(f, local);
    expect(new URL(f.socket.url).searchParams.get("version")).toBe("0");
    f.authority.attach(f.observerSocket); await f.observerSocket.drain();
    f.observer.dispatch({ changes: peer }); await micro();
    f.authority.process(f.observerSocket); await f.observerSocket.drain();
    f.authority.attach(f.socket);
    expect(f.socket.inbound.map(frame => frame.type)).toEqual(["hello", "updates", "conflict", "flush"]);
    await f.socket.drain();
    held(f, local);
    expect(sockets.slice(count).flatMap(s => s.pushes())).toHaveLength(1); // The peer's edit only.
    const fresh = last();
    expect(fresh).not.toBe(f.observerSocket);
    expect(new URL(fresh.url).searchParams.has("version")).toBe(false);
    expect(f.authority.text.toString()).toBe(remote);
    f.authority.attach(fresh); await fresh.drain();
    await f.authority.settle();
    expect(f.session.firstAttachChoicePending()).toBe(choice);
    expect(conflictDialog.open).toBe(choice);
    if (choice) {
      held(f, local);
      expect(fresh.pushes()).toHaveLength(0);
      expect([text(f.observer), f.authority.text.toString(), f.authority.disk]).toEqual([remote, remote, remote]);
    } else {
      // A fresh snapshot equal to the original base can send the whole toggle safely.
      converged(f, local);
      expect(fresh.pushes()).toHaveLength(1);
    }
  });
});

describe("unproved catch-up boundaries", () => {
  test.each(["$disk", "$http", "peer"])("a %s update at the batch base cannot prove refusal", async clientID => {
    const f = await setup(); await pending(f);
    const changes = ChangeSet.of({ from: 0, insert: "D" }, f.authority.text.length);
    const update = { clientID, changes: changes.toJSON() };
    f.authority.broadcast({ type: "updates", version: 0, updates: [update] });
    f.authority.text = changes.apply(f.authority.text);
    f.authority.log.push(update); f.authority.version += 1; f.authority.dirty = true;
    f.authority.process(f.socket);
    expect(f.authority.refused).toHaveLength(1);
    const replacement = await drop(f.socket);
    f.authority.attach(replacement); await replacement.drain();
    const fresh = last();
    expect(fresh).not.toBe(replacement);
    f.authority.attach(fresh); await fresh.drain(); await f.authority.settle();
    held(f, "helloAB");
    expect(f.session.firstAttachChoicePending()).toBe(true);
    expect(conflictDialog.open).toBe(true);
    expect([text(f.observer), f.authority.text.toString(), f.authority.disk]).toEqual(["Dhello", "Dhello", "Dhello"]);
    expect(sockets.slice(2).flatMap(s => s.pushes())).toHaveLength(0);
  });

  test("a peer's edit identical to only the first of two sent updates leaves the whole batch unproved", async () => {
    const f = await setup();
    append(f.observer, "A"); await micro();
    await pending(f, 2, "C");
    f.authority.process(f.observerSocket); f.authority.process(f.socket);
    const replacement = await drop(f.socket);
    f.authority.attach(replacement); await replacement.drain();
    const fresh = last();
    expect(fresh).not.toBe(replacement);
    f.authority.attach(fresh); await fresh.drain(); await f.authority.settle();
    held(f, "helloABC");
    expect(f.session.firstAttachChoicePending()).toBe(true);
    expect(conflictDialog.open).toBe(true);
    expect([text(f.observer), f.authority.text.toString(), f.authority.disk]).toEqual(["helloA", "helloA", "helloA"]);
    expect(sockets.slice(2).flatMap(s => s.pushes())).toHaveLength(0);
  });

  test("a same-version snapshot keeps the discarded batch's save guard", async () => {
    const f = await setup();
    const replacement = await holdAfterRemount(f);
    await reloadConflictedTab(); await micro();
    const next = await drop(replacement);
    f.authority.attach(next, true); await next.drain();
    expect({ guard: f.session.isHoldingDiscardedBatch(), ...saveState(f) }).toEqual({ guard: true, saveError: DISCARDED, dirty: true, state: "attached", livePush: true, liveSave: true });
  });
});


describe("document save sentences follow their state", () => {
  test("a session destroyed with an unanswered push, the tab kept and not attached again: what the save line says", async () => {
    const f = await setup(); await pending(f);
    f.view.destroy(); editors.splice(editors.indexOf(f.view), 1);
    releaseDocSession(f.tab.id, { immediate: true });
    const tab = readTab(f.tab.id)!;
    expect({ saveError: tab.saveError ?? null, doc: tab.doc ?? null, livePush: tab.unresolvedLivePush === true })
      .toEqual({ saveError: DOC_SAVE_SENTENCES.stopped, doc: null, livePush: true });
  });

  test("a save while a fresh snapshot is awaited and nothing was sent: what the save line says", async () => {
    const f = await setup();
    f.socket.inbound.push({ type: "updates", version: 9, updates: [] }); await f.socket.drain();
    const next = last();
    expect(next).not.toBe(f.observerSocket);
    next.open(); next.inbound.push({ type: "hello" }); await next.drain();
    append(f.view, "A"); await micro();
    const saving = saveTab(readTab(f.tab.id)!); await vi.advanceTimersByTimeAsync(4001); await saving;
    expect({ saveError: readTab(f.tab.id)!.saveError ?? null, sent: sockets.flatMap(s => s.pushes()).length, puts: vi.mocked(api.write).mock.calls.length })
      .toEqual({ saveError: DOC_SAVE_SENTENCES.disconnected, sent: 0, puts: 0 });
  });

  test("thirty seconds without an answer, then the server refuses the attach for good: the notice that says Reconnecting", async () => {
    const f = await setup(); await pending(f);
    const replacement = await drop(f.socket);
    replacement.open(); replacement.inbound.push({ type: "hello" }); await replacement.drain();
    await vi.advanceTimersByTimeAsync(DOC_SNAPSHOT_TIMEOUT_MS);
    const atTimeout = readTab(f.tab.id)!.doc?.answerTimedOut === true;
    await vi.advanceTimersByTimeAsync(1000);
    const next = last();
    expect(next).not.toBe(replacement);
    next.open(); next.inbound.push({ type: "hello" }, { type: "error", reason: "attach-failed", message: "not found" }); await next.drain();
    next.drop();
    const count = sockets.length;
    await vi.advanceTimersByTimeAsync(120_000);
    const tab = readTab(f.tab.id)!;
    expect({ atTimeout, noticeStillSaysReconnecting: tab.doc?.answerTimedOut === true, state: tab.doc?.state, saveError: tab.saveError ?? null, laterDials: sockets.length - count })
      .toEqual({ atTimeout: true, noticeStillSaysReconnecting: false, state: "degraded", saveError: DOC_SAVE_SENTENCES.stopped, laterDials: 0 });
  });

  test("Overwrite while offline on a first-attach hold, then the socket returns with an incremental answer: the save line", async () => {
    resetLayout([fileTab({ id: "late", mode: "source", content: "local text", saved: "saved text" })]);
    const tab = readTab("late")!;
    const session = acquireDocSession(tab)!;
    const socket = last();
    mount(tab, session); await micro();
    socket.open(); socket.inbound.push({ type: "hello" }, { type: "snapshot", path: "notes/a.md", version: 3, doc: "server text", dirty: false, mtime_ns: "1000000000", size: 11, cursors: [] });
    await socket.drain();
    expect(session.firstAttachChoicePending()).toBe(true);
    socket.drop();
    await overwriteConflictedTab(); await micro();
    const offline = readTab("late")!.saveError ?? null;
    await vi.advanceTimersByTimeAsync(500);
    const next = last();
    expect(next).not.toBe(socket);
    const url = new URL(next.url).searchParams.get("version");
    next.open(); next.inbound.push({ type: "hello" }, { type: "conflict", active: false }, { type: "flush", dirty: false }); await next.drain();
    expect({ offline, url, back: readTab("late")!.saveError ?? null, choice: session.firstAttachChoicePending() })
      .toEqual({ offline: "Saving paused: reconnect before overwriting the server text.", url: "3", back: "Saving paused: choose which text to keep.", choice: true });
  });
});
