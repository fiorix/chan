// @vitest-environment jsdom
//
// The id of the server's document session object (`epoch` on the wire): what
// a page that holds one sends, what it waits for, and what it concludes from
// an answer that names another object.
//
// The server here is a model of one session object as chan-server builds it:
// every versioned frame names the object, a resume that names another object
// is answered with a snapshot, a resume that names this one opens with an
// `updates` frame, and a push that names another object is refused. The same
// answers are read from a real server by `scripts/e2e/doc-epoch-ws.mjs`.
//
// A server that sends no id is the model of `docSync.judgment.test.ts`,
// whose frames carry none; that suite is the page's behaviour against the
// previous release.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import { ChangeSet, EditorState, Text } from "@codemirror/state";
import { EditorView } from "@codemirror/view";
import { history } from "@codemirror/commands";
import { api } from "../api/client";
import { confirmState, resolveConfirm } from "./confirm.svelte";
import { setSocketFactory } from "../api/transport";
import { fileTab, readTab, resetLayout } from "../__tests__/tabs";
import {
  acquireDocSession, DOC_SNAPSHOT_TIMEOUT_MS, releaseDocSession, resetDocSyncForTests,
  versionLineage, type DocSession,
} from "./docSync.svelte";
import {
  activeLayout, cancelPaneMode, conflictDialog, DOC_SAVE_SENTENCES, isDirty, liveFileTabById,
  overwriteConflictedTab, rekeyTabsForRename, reloadConflictedTab, saveTab, type FileTab,
} from "./tabs.svelte";

Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

type Update = { clientID: string; changes: unknown };
type Push = { type: "push"; version: number; epoch?: string; updates: Update[] };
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
  query(name: string): string | null { return new URL(this.url).searchParams.get(name); }
}

let objects = 0;

/// One document session object of the server.
class Authority {
  /// The id this object answers with. A counter spells it here; the page
  /// compares it for equality and reads nothing else from it.
  readonly epoch = `object-${(objects += 1)}`;
  text: Text;
  disk: string;
  log: Update[] = [];
  attachments = new Set<Socket>();
  accepted: Push[] = [];
  refused: Push[] = [];
  closed = false;
  dirty = false;
  /// `named: false` is an object of the previous release's server: it puts
  /// no id on a frame and reads none from a request.
  constructor(initial = "hello", public version = 0, readonly named = true) {
    this.text = Text.of([initial]);
    this.disk = initial;
  }
  /// Another session object takes the path: this one stops answering, its
  /// sockets drop, and the new one starts with an empty log.
  replacedBy(initial: string, version = 0, named = true): Authority {
    this.closed = true;
    for (const socket of this.attachments) socket.drop();
    return new Authority(initial, version, named);
  }
  private unflushed() { return this.dirty || this.disk !== this.text.toString(); }
  /// A versioned frame, naming this object where the server names objects.
  private versioned(frame: Frame): Frame {
    return this.named ? { ...frame, epoch: this.epoch } : frame;
  }
  snapshot(): Frame {
    return this.versioned({ type: "snapshot", path: "notes/a.md", version: this.version,
      doc: this.text.toString(), dirty: this.unflushed(),
      mtime_ns: "1000000000", size: this.disk.length, cursors: [] });
  }
  /// The upgrade and its hello, which the server sends before it attaches.
  open(socket: Socket) {
    socket.open();
    socket.inbound.push({ type: "hello" });
  }
  /// The attach's answer. A resume is incremental only inside the log and,
  /// from a server that names its objects, only when it names this one: a
  /// resume that names another object or none is answered with a snapshot.
  /// One that names this object opens with an `updates` frame, empty when
  /// the page is current. A server that names no object reads none a resume
  /// names, and answers by number.
  answer(socket: Socket) {
    const raw = socket.query("version");
    const named = this.named ? socket.query("epoch") : null;
    const version = raw === null ? null : Number(raw);
    const logBase = this.version - this.log.length;
    const incremental = version !== null && (!this.named || named === this.epoch) &&
      version >= logBase && version <= this.version;
    if (!incremental) {
      socket.inbound.push(this.snapshot());
    } else {
      if (version < this.version || named !== null) {
        socket.inbound.push(this.versioned({ type: "updates", version, updates: this.log.slice(version - logBase) }));
      }
      socket.inbound.push({ type: "conflict", active: false },
        { type: "flush", dirty: this.unflushed(), mtime_ns: "1000000000" });
    }
    this.attachments.add(socket);
  }
  attach(socket: Socket) {
    this.open(socket);
    this.answer(socket);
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
      socket.inbound.push({ type: "error", reason: "session-closed", message: "session closed" });
      return;
    }
    if (this.named && push.epoch !== undefined && push.epoch !== this.epoch) {
      this.refused.push(push);
      socket.inbound.push({ type: "error", reason: "wrong-epoch", message: "the push names another session object" });
      return;
    }
    if (push.version !== this.version) {
      this.refused.push(push);
      socket.inbound.push(this.versioned({ type: "push-stale", version: this.version }));
      return;
    }
    let next = this.text;
    // Validate/apply the entire batch before changing the authority or log.
    for (const update of push.updates) next = ChangeSet.fromJSON(update.changes).apply(next);
    this.accepted.push(push);
    this.dirty ||= push.updates.length > 0;
    this.text = next;
    this.log.push(...push.updates);
    this.broadcast(this.versioned({ type: "updates", version: this.version, updates: push.updates }));
    this.version += push.updates.length;
    socket.inbound.push(this.versioned({ type: "push-ok", version: this.version }));
  }
  /// A classic write the session takes: the server makes one `$http` update
  /// by comparing texts, logs it and fans it to every attachment.
  httpWrite(content: string) {
    const from = this.text.toString();
    let start = 0;
    while (start < from.length && start < content.length && from[start] === content[start]) start++;
    let endA = from.length, endB = content.length;
    while (endA > start && endB > start && from[endA - 1] === content[endB - 1]) { endA--; endB--; }
    const update = { clientID: "$http",
      changes: ChangeSet.of([{ from: start, to: endA, insert: content.slice(start, endB) }], from.length).toJSON() };
    this.text = Text.of(content.split("\n"));
    this.dirty = true;
    this.log.push(update);
    this.broadcast(this.versioned({ type: "updates", version: this.version, updates: [update] }));
    this.version += 1;
  }
  flush() {
    if (!this.unflushed()) return;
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
const writer = () => readTab("writer")!;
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
  const authority = new Authority(initial, version);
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
/// The writer's socket drops and the page dials again after its first backoff.
async function drop(socket: Socket) {
  const count = sockets.length;
  socket.drop();
  await vi.advanceTimersByTimeAsync(500);
  expect(sockets).toHaveLength(count + 1);
  return last();
}
/// `count` typed characters sent as one push that nothing has answered, then
/// `tail` typed behind it and not sent.
async function pending(f: Fixture, count = 1, tail = "B") {
  for (let i = 0; i < count; i++) append(f.view, String.fromCharCode(65 + i));
  await micro();
  expect(f.socket.pushes()[0]?.updates).toHaveLength(count);
  if (tail) { append(f.view, tail); await micro(); }
}
function held(f: Fixture, expected: string) {
  expect(text(f.view)).toBe(expected);
  expect(writer().content).toBe(expected);
  expect(isDirty(writer())).toBe(true);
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
/// Another session object takes the path while both tabs are attached, and
/// both dial again. `destroyed` releases the writer's session first, so the
/// tab alone carries what was sent to its next session.
async function replaceObject(f: Fixture, document: string, version = 0, destroyed = false) {
  if (destroyed) {
    f.view.destroy(); editors.splice(editors.indexOf(f.view), 1);
    releaseDocSession(f.tab.id, { immediate: true });
  }
  const count = sockets.length;
  const old = f.authority;
  const oldSocket = f.socket;
  f.authority = old.replacedBy(document, version);
  if (destroyed) {
    f.session = acquireDocSession(f.tab)!;
    f.view = mount(f.tab, f.session);
    await micro();
  }
  await vi.advanceTimersByTimeAsync(500);
  expect(sockets).toHaveLength(count + 2);
  f.socket = sockets[count]!;
  f.observerSocket = sockets[count + 1]!;
  // A request still queued for the old object is answered by that object:
  // it cannot land in the one that replaced it.
  while (oldSocket.outbound.length) old.process(oldSocket);
  expect(old.accepted).toHaveLength(0);
}
async function attachBoth(f: Fixture) {
  for (const socket of [f.socket, f.observerSocket]) { f.authority.attach(socket); await socket.drain(); }
}
/// The writer holds its text behind a choice after a redial to the same
/// object: its sent batch is unanswered and its editor was replaced.
async function holdAfterRemount(f: Fixture) {
  await pending(f);
  let replacement = await drop(f.socket);
  await remountView(f);
  f.authority.attach(replacement); await replacement.drain();
  if (last() !== replacement) {
    replacement = last();
    f.authority.attach(replacement); await replacement.drain();
  }
  expect(f.session.firstAttachChoicePending()).toBe(true);
  expect(conflictDialog.open).toBe(true);
  held(f, "helloAB");
  return replacement;
}

/// A session that holds the object's id with a choice open: the tab's text,
/// its saved base and the server's text all differ.
async function divergent() {
  resetLayout([fileTab({ id: "writer", mode: "source", content: "local", saved: "base" })]);
  const authority = new Authority("server");
  const tab = readTab("writer")!;
  const session = acquireDocSession(tab)!;
  const socket = last();
  const view = mount(tab, session);
  await micro();
  authority.attach(socket); await socket.drain();
  expect({ choice: session.firstAttachChoicePending(), dialog: conflictDialog.open, saveError: writer().saveError })
    .toEqual({ choice: true, dialog: true, saveError: DOC_SAVE_SENTENCES.choosing });
  return { authority, session, socket, view };
}
const cursors = (socket: Socket) => socket.sent.filter(frame => frame.type === "cursor");

beforeEach(() => {
  vi.useFakeTimers();
  sockets.length = 0;
  objects = 0;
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

describe("the one comparison of two versions' objects", () => {
  test.each([
    ["a", "a", "same"],
    ["a", "b", "other"],
    ["a", null, "other"],
    [null, "b", "other"],
    [undefined, "b", "other"],
    ["a", undefined, "other"],
    [null, null, "unknown"],
    [undefined, null, "unknown"],
  ] as const)("held %s, answered %s: %s", (held, answered, lineage) => {
    expect(versionLineage(held, answered)).toBe(lineage);
  });
});

describe("what a page that holds the object's id sends", () => {
  test("the tab keeps the id beside its version, a push names it and a resume names it", async () => {
    const f = await setup();
    expect({ version: writer().authorityVersion, epoch: writer().authorityEpoch })
      .toEqual({ version: 0, epoch: f.authority.epoch });
    append(f.view, "A"); await micro();
    expect(f.socket.pushes()[0]).toMatchObject({ version: 0, epoch: f.authority.epoch });
    await f.authority.settle();
    expect({ version: writer().authorityVersion, epoch: writer().authorityEpoch })
      .toEqual({ version: 1, epoch: f.authority.epoch });
    const replacement = await drop(f.socket);
    expect([replacement.query("version"), replacement.query("epoch")]).toEqual(["1", f.authority.epoch]);
  });

  test("a dial that asks for a snapshot names neither a version nor an object", async () => {
    const f = await setup();
    // A gap in the stream: the page asks again from nothing.
    f.socket.inbound.push({ type: "updates", version: 9, epoch: f.authority.epoch, updates: [] });
    await f.socket.drain();
    const fresh = last();
    expect(fresh).not.toBe(f.observerSocket);
    expect([fresh.query("version"), fresh.query("epoch")]).toEqual([null, null]);
  });

  test("the file gone on disk clears the id with the version", async () => {
    const f = await setup();
    expect(writer().authorityEpoch).toBe(f.authority.epoch);
    f.socket.inbound.push({ type: "removed" });
    await f.socket.drain();
    expect({ version: writer().authorityVersion ?? null, epoch: writer().authorityEpoch ?? null })
      .toEqual({ version: null, epoch: null });
  });
});

describe("a socket counts as up when the server has answered the attach", () => {
  test("a tab with an unsent edit meets another object at its own version: nothing is pushed before the answer, and the answer, whose text is not the shadow's, asks", async () => {
    const f = await setup();
    // Same number, same length, other text: a push at the held version would apply.
    await replaceObject(f, "jello", 0);
    // Typed with no socket open: unsent.
    append(f.view, "Z"); await micro();
    expect(sockets.flatMap(socket => socket.pushes())).toHaveLength(0);
    f.authority.open(f.socket); await micro();
    expect(f.socket.pushes()).toHaveLength(0);
    await f.socket.drain();
    expect({ pushes: f.socket.pushes().length, state: writer().doc?.state }).toEqual({ pushes: 0, state: "reconnecting" });
    f.authority.answer(f.socket);
    expect(f.socket.inbound.map(frame => frame.type)).toEqual(["snapshot"]);
    await f.socket.drain();
    // The other object's text is not the shadow's: the typed character is not
    // mapped over the change, the tab keeps it and the session asks.
    expect({ pushes: f.socket.pushes().length, editor: f.view.state.doc.toString(), choice: f.session.firstAttachChoicePending(),
      dialog: conflictDialog.open }).toEqual({ pushes: 0, editor: "helloZ", choice: true, dialog: true });
  });

  test("the same object: an edit typed while the socket is down waits for the opening frame and is sent once", async () => {
    const f = await setup();
    f.socket.drop();
    append(f.view, "Z"); await micro();
    await vi.advanceTimersByTimeAsync(500);
    const replacement = last();
    expect(replacement).not.toBe(f.observerSocket);
    f.authority.open(replacement); await replacement.drain();
    expect({ pushes: replacement.pushes().length, state: writer().doc?.state }).toEqual({ pushes: 0, state: "reconnecting" });
    f.authority.answer(replacement);
    expect(replacement.inbound.map(frame => frame.type)).toEqual(["updates", "conflict", "flush"]);
    replacement.deliver(); await micro();
    expect({ pushes: replacement.pushes().length, state: writer().doc?.state }).toEqual({ pushes: 1, state: "attached" });
    await f.authority.settle();
    converged(f, "helloZ");
    expect(f.authority.accepted).toHaveLength(1);
  });

  test("a socket that opens and is never answered resets neither the backoff nor the grace", async () => {
    const f = await setup();
    f.socket.drop();
    await vi.advanceTimersByTimeAsync(500);
    const first = last();
    expect(first.query("epoch")).toBe(f.authority.epoch);
    f.authority.open(first); await first.drain();
    expect(writer().doc?.state).toBe("reconnecting");
    first.drop();
    let count = sockets.length;
    await vi.advanceTimersByTimeAsync(999);
    expect(sockets).toHaveLength(count);
    await vi.advanceTimersByTimeAsync(1);
    expect(sockets).toHaveLength(count + 1);
    const second = last();
    f.authority.open(second); await second.drain();
    second.drop();
    // The third loss in a row is past the grace: the outage is said.
    expect(writer().doc?.state).toBe("degraded");
    count = sockets.length;
    await vi.advanceTimersByTimeAsync(1999);
    expect(sockets).toHaveLength(count);
    await vi.advanceTimersByTimeAsync(1);
    expect(sockets).toHaveLength(count + 1);
    // The answer is what counts the channel as up and starts the backoff over.
    const third = last();
    f.authority.open(third); await third.drain();
    expect(writer().doc?.state).toBe("degraded");
    f.authority.answer(third); await third.drain();
    expect(writer().doc?.state).toBe("attached");
    third.drop();
    count = sockets.length;
    await vi.advanceTimersByTimeAsync(500);
    expect(sockets).toHaveLength(count + 1);
  });

  test("a save while the answer is awaited past the grace writes nothing over HTTP", async () => {
    const f = await setup();
    f.socket.drop();
    await vi.advanceTimersByTimeAsync(500);
    last().drop();
    await vi.advanceTimersByTimeAsync(1000);
    last().drop();
    await vi.advanceTimersByTimeAsync(2000);
    const open = last();
    f.authority.open(open); await open.drain();
    expect(writer().doc?.state).toBe("degraded");
    append(f.view, "X"); await micro();
    const saving = saveTab(writer());
    await vi.advanceTimersByTimeAsync(4001); await saving;
    expect(api.write).not.toHaveBeenCalled();
    expect(open.pushes()).toHaveLength(0);
    f.authority.answer(open); await open.drain();
    await f.authority.settle();
    converged(f, "helloX");
    expect(isDirty(writer())).toBe(false);
  });

  test("the snapshot bound closes a socket that asked for a snapshot and got none, and hands nothing to the classic save", async () => {
    const f = await setup();
    // A gap in the stream: the page asks for a snapshot on a new socket.
    f.socket.inbound.push({ type: "updates", version: 9, epoch: f.authority.epoch, updates: [] });
    await f.socket.drain();
    const fresh = last();
    f.authority.open(fresh); await fresh.drain();
    append(f.view, "X"); await micro();
    const saving = saveTab(writer());
    await vi.advanceTimersByTimeAsync(4001); await saving;
    expect(api.write).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(DOC_SNAPSHOT_TIMEOUT_MS - 4001);
    expect({ socket: fresh.readyState, state: writer().doc?.state, pushes: fresh.pushes().length }).toEqual({ socket: 3, state: "degraded", pushes: 0 });
    await saveTab(writer());
    expect(api.write).not.toHaveBeenCalled();
    expect(text(f.view)).toBe("helloX");
    // The dial after it is answered, and the edit goes once, live.
    await vi.advanceTimersByTimeAsync(500);
    const next = last();
    expect(next).not.toBe(fresh);
    f.authority.attach(next); await next.drain();
    await f.authority.settle();
    converged(f, "helloX");
  });

  test("a resume unanswered at the snapshot bound is closed: its late answer is not read, and the snapshot of the next dial counts the socket as up", async () => {
    const f = await setup();
    const replacement = await drop(f.socket);
    f.authority.open(replacement); await replacement.drain();
    await vi.advanceTimersByTimeAsync(DOC_SNAPSHOT_TIMEOUT_MS);
    // A socket that can still deliver the answer it waited for is not left
    // open beside a classic save: it is closed, and the outage goes on.
    expect({ socket: replacement.readyState, state: writer().doc?.state }).toEqual({ socket: 3, state: "degraded" });
    append(f.view, "L"); await micro();
    f.authority.answer(replacement); await replacement.drain();
    expect({ state: writer().doc?.state, pushes: sockets.flatMap(socket => socket.pushes()).length }).toEqual({ state: "degraded", pushes: 0 });
    f.authority.attachments.delete(replacement);
    // The second loss in a row waits out the doubled backoff.
    const count = sockets.length;
    await vi.advanceTimersByTimeAsync(999);
    expect(sockets).toHaveLength(count);
    await vi.advanceTimersByTimeAsync(1);
    expect(sockets).toHaveLength(count + 1);
    const fresh = last();
    expect([fresh.query("version"), fresh.query("epoch")]).toEqual([null, null]);
    f.authority.attach(fresh); await fresh.drain();
    expect({ state: writer().doc?.state, pushes: fresh.pushes().length }).toEqual({ state: "attached", pushes: 1 });
    await f.authority.settle();
    converged(f, "helloL");
  });

  test("a resume unanswered at the snapshot bound lets no classic save out while its socket can still deliver the answer", async () => {
    const f = await setup();
    const resumed = await drop(f.socket);
    expect([resumed.query("version"), resumed.query("epoch")]).toEqual(["0", f.authority.epoch]);
    // The hello gets through; the rest of the answer is held by a stalled
    // transport, ahead of whatever the server sends the socket next.
    f.authority.attach(resumed);
    expect(resumed.inbound.map(frame => frame.type)).toEqual(["hello", "updates", "conflict", "flush"]);
    resumed.deliver(); await micro();
    // A classic write that reaches the session is another writer's update
    // there, fanned to every attachment; its answer waits for the flush.
    let answerWrite: () => void = () => {};
    vi.mocked(api.write).mockImplementation(async (_path, content) => {
      f.authority.httpWrite(content);
      await new Promise<void>(resolve => { answerWrite = resolve; });
      return { mtime: 2, mtime_ns: "2000000000", authority_version: f.authority.version, authority_epoch: f.authority.epoch };
    });
    await vi.advanceTimersByTimeAsync(DOC_SNAPSHOT_TIMEOUT_MS);
    append(f.view, "X"); await micro();
    const saving = saveTab(writer());
    await micro();
    // Whatever the resumed socket can still deliver arrives now.
    await resumed.drain();
    await f.authority.settle();
    answerWrite();
    await saving;
    expect({ puts: vi.mocked(api.write).mock.calls.map(call => [call[1], call[4], call[6]]), resumed: resumed.readyState,
      writer: text(f.view), authority: f.authority.text.toString() })
      .toEqual({ puts: [], resumed: 3, writer: "helloX", authority: "hello" });
    // The session dials for a snapshot, and the edit is sent once.
    const count = sockets.length;
    await vi.advanceTimersByTimeAsync(1000);
    expect(sockets).toHaveLength(count + 1);
    const fresh = last();
    expect([fresh.query("version"), fresh.query("epoch")]).toEqual([null, null]);
    f.authority.attach(fresh); await fresh.drain();
    await f.authority.settle();
    converged(f, "helloX");
    expect(f.authority.accepted).toHaveLength(1);
  });

  test("a dial for a snapshot past the bound is closed too, and the next dial's snapshot counts the socket as up", async () => {
    const f = await setup();
    // A gap in the stream: the page asks for a snapshot on a new socket.
    f.socket.inbound.push({ type: "updates", version: 9, epoch: f.authority.epoch, updates: [] });
    await f.socket.drain();
    const fresh = last();
    f.authority.open(fresh); await fresh.drain();
    const count = sockets.length;
    await vi.advanceTimersByTimeAsync(DOC_SNAPSHOT_TIMEOUT_MS);
    // No socket stays open past the bound beside the tab's held save.
    expect({ socket: fresh.readyState, state: writer().doc?.state }).toEqual({ socket: 3, state: "degraded" });
    f.view.dispatch({ selection: { anchor: 2 } });
    await vi.advanceTimersByTimeAsync(100);
    expect(cursors(fresh)).toEqual([]);
    await vi.advanceTimersByTimeAsync(400);
    expect(sockets).toHaveLength(count + 1);
    const next = last();
    expect([next.query("version"), next.query("epoch")]).toEqual([null, null]);
    f.authority.attach(next); await next.drain();
    expect(writer().doc?.state).toBe("attached");
    f.view.dispatch({ selection: { anchor: 3 } });
    await vi.advanceTimersByTimeAsync(100);
    expect({ closed: cursors(fresh), next: cursors(next) }).toEqual({ closed: [], next: [{ type: "cursor", anchor: 3, head: 3 }] });
  });

  test("the bound passed on one dial for a snapshot closes it, and the next dial's unanswered socket lets no classic save out either", async () => {
    const f = await setup();
    f.socket.inbound.push({ type: "updates", version: 9, epoch: f.authority.epoch, updates: [] });
    await f.socket.drain();
    const first = last();
    f.authority.open(first); await first.drain();
    const count = sockets.length;
    await vi.advanceTimersByTimeAsync(DOC_SNAPSHOT_TIMEOUT_MS);
    expect({ socket: first.readyState, state: writer().doc?.state }).toEqual({ socket: 3, state: "degraded" });
    await vi.advanceTimersByTimeAsync(500);
    expect(sockets).toHaveLength(count + 1);
    const second = last();
    expect([second.query("version"), second.query("epoch")]).toEqual([null, null]);
    f.authority.open(second); await second.drain();
    append(f.view, "X"); await micro();
    await saveTab(writer());
    expect(api.write).not.toHaveBeenCalled();
    f.authority.answer(second); await second.drain();
    await f.authority.settle();
    converged(f, "helloX");
  });

  test("an editor that mounts while a resume is unanswered attaches at the answer", async () => {
    resetLayout(["writer", "observer"].map(id => fileTab({ id, mode: "source", content: "hello", saved: "hello" })));
    const authority = new Authority("hello");
    const tab = readTab("writer")!;
    const session = acquireDocSession(tab)!;
    const socket = last();
    const observerTab = readTab("observer")!;
    const observerSession = acquireDocSession(observerTab)!;
    const observerSocket = last();
    const observer = mount(observerTab, observerSession);
    await micro();
    // The writer's first snapshot arrives with no editor mounted for it.
    for (const s of [socket, observerSocket]) { authority.attach(s); await s.drain(); }
    socket.drop();
    await vi.advanceTimersByTimeAsync(500);
    const resumed = last();
    expect([resumed.query("version"), resumed.query("epoch")]).toEqual(["0", authority.epoch]);
    authority.open(resumed); await resumed.drain();
    // The editor mounts before the answer, and another writer edits.
    const view = mount(tab, session); await micro();
    observer.dispatch({ changes: { from: 0, insert: "P" } }); await micro();
    authority.process(observerSocket); await observerSocket.drain();
    authority.answer(resumed);
    expect(resumed.inbound.map(frame => frame.type)).toEqual(["updates", "conflict", "flush"]);
    await resumed.drain();
    expect({ text: text(view), saved: writer().saved, state: writer().doc?.state })
      .toEqual({ text: "Phello", saved: "Phello", state: "attached" });
    append(view, "A"); await micro();
    expect(resumed.pushes()).toHaveLength(1);
    await authority.settle();
    expect([text(view), text(observer), authority.text.toString(), authority.disk]).toEqual(Array(4).fill("PhelloA"));
    expect(api.write).not.toHaveBeenCalled();
  });

  test("an empty opening frame answers the resume and leaves the tab clean", async () => {
    const f = await setup();
    const replacement = await drop(f.socket);
    f.authority.open(replacement); await replacement.drain();
    expect(writer().doc?.state).toBe("reconnecting");
    f.authority.answer(replacement);
    expect(replacement.inbound[0]).toEqual({ type: "updates", version: 0, epoch: f.authority.epoch, updates: [] });
    replacement.deliver(); await micro();
    expect({ state: writer().doc?.state, unflushed: f.session.hasUnflushedState() }).toEqual({ state: "attached", unflushed: false });
    await replacement.drain();
    expect({ dirty: isDirty(writer()), saveError: writer().saveError ?? null, state: writer().doc?.state, unflushed: f.session.hasUnflushedState() })
      .toEqual({ dirty: false, saveError: null, state: "attached", unflushed: false });
    expect(api.write).not.toHaveBeenCalled();
  });

  test("an updates frame that carries no update is not read as unflushed text on the server", async () => {
    const f = await setup();
    f.socket.inbound.push({ type: "updates", version: 0, epoch: f.authority.epoch, updates: [] });
    await f.socket.drain();
    expect(f.session.hasUnflushedState()).toBe(false);
    expect(last()).toBe(f.observerSocket);
  });

  test("a choice open: Overwrite is not taken on a socket the server has not answered, and its sentence changes at the answer", async () => {
    const OFFLINE = DOC_SAVE_SENTENCES.overwriteOffline;
    const CHOICE = DOC_SAVE_SENTENCES.choosing;
    const f = await divergent();
    f.socket.drop();
    await overwriteConflictedTab(); await micro();
    expect(writer().saveError).toBe(OFFLINE);
    await vi.advanceTimersByTimeAsync(500);
    const unanswered = last();
    expect(unanswered).not.toBe(f.socket);
    expect([unanswered.query("version"), unanswered.query("epoch")]).toEqual(["0", f.authority.epoch]);
    // The socket opens and the server says hello: the attach is not answered.
    f.authority.open(unanswered); await unanswered.drain();
    const seen: Record<string, unknown> = { atOpen: writer().saveError };
    await overwriteConflictedTab(); await micro();
    seen.afterOverwrite = { choice: f.session.firstAttachChoicePending(), dialog: conflictDialog.open,
      saveError: writer().saveError, pushes: unanswered.pushes().length };
    unanswered.drop();
    await saveTab(writer());
    seen.afterDropAndSave = { saveError: writer().saveError, text: text(f.view) };
    expect(seen).toEqual({
      atOpen: OFFLINE,
      afterOverwrite: { choice: true, dialog: true, saveError: OFFLINE, pushes: 0 },
      afterDropAndSave: { saveError: CHOICE, text: "local" },
    });
    // The next socket is answered by the same object, and the sentence
    // changes at its opening frame.
    await overwriteConflictedTab(); await micro();
    expect(writer().saveError).toBe(OFFLINE);
    await vi.advanceTimersByTimeAsync(1000);
    const answered = last();
    expect(answered).not.toBe(unanswered);
    f.authority.open(answered); await answered.drain();
    expect(writer().saveError).toBe(OFFLINE);
    f.authority.answer(answered);
    expect(answered.inbound.map(frame => frame.type)).toEqual(["updates", "conflict", "flush"]);
    answered.deliver(); await micro();
    expect({ choice: f.session.firstAttachChoicePending(), saveError: writer().saveError }).toEqual({ choice: true, saveError: CHOICE });
    await answered.drain();
    await overwriteConflictedTab(); await micro();
    expect(f.session.firstAttachChoicePending()).toBe(false);
    expect(answered.pushes()).toHaveLength(1);
    expect(answered.pushes()[0]).toMatchObject({ version: 0, epoch: f.authority.epoch });
    await f.authority.settle();
    expect({ text: text(f.view), authority: f.authority.text.toString(), dirty: isDirty(writer()), saveError: writer().saveError ?? null })
      .toEqual({ text: "local", authority: "local", dirty: false, saveError: null });
    expect(api.write).not.toHaveBeenCalled();
  });

  test("a choice open, and the unanswered socket is another object's: the click before its answer chose nothing", async () => {
    const OFFLINE = DOC_SAVE_SENTENCES.overwriteOffline;
    const f = await divergent();
    f.authority = f.authority.replacedBy("other", 0);
    await vi.advanceTimersByTimeAsync(500);
    const next = last();
    expect(next).not.toBe(f.socket);
    await overwriteConflictedTab(); await micro();
    expect(writer().saveError).toBe(OFFLINE);
    f.authority.open(next); await next.drain();
    await overwriteConflictedTab(); await micro();
    expect({ choice: f.session.firstAttachChoicePending(), dialog: conflictDialog.open, saveError: writer().saveError, pushes: next.pushes().length })
      .toEqual({ choice: true, dialog: true, saveError: OFFLINE, pushes: 0 });
    f.authority.answer(next);
    expect(next.inbound.map(frame => frame.type)).toEqual(["snapshot"]);
    await next.drain();
    // The choice is now between this tab's text and the other object's.
    expect({ choice: f.session.firstAttachChoicePending(), dialog: conflictDialog.open, saveError: writer().saveError, pushes: next.pushes().length, text: text(f.view) })
      .toEqual({ choice: true, dialog: true, saveError: DOC_SAVE_SENTENCES.choosing, pushes: 0, text: "local" });
    await overwriteConflictedTab(); await micro();
    expect(next.pushes()).toHaveLength(1);
    expect(next.pushes()[0]).toMatchObject({ version: 0, epoch: f.authority.epoch });
    await f.authority.settle();
    expect({ text: text(f.view), authority: f.authority.text.toString(), epoch: writer().authorityEpoch, dirty: isDirty(writer()) })
      .toEqual({ text: "local", authority: "local", epoch: f.authority.epoch, dirty: false });
    expect(api.write).not.toHaveBeenCalled();
  });

  test("a caret moved on a socket the server has not answered is not relayed", async () => {
    const f = await setup();
    const replacement = await drop(f.socket);
    f.authority.open(replacement); await replacement.drain();
    f.view.dispatch({ selection: { anchor: 2 } });
    await vi.advanceTimersByTimeAsync(100);
    expect(cursors(replacement)).toEqual([]);
    f.authority.answer(replacement); await replacement.drain();
    expect(writer().doc?.state).toBe("attached");
    f.view.dispatch({ selection: { anchor: 3 } });
    await vi.advanceTimersByTimeAsync(100);
    expect(cursors(replacement)).toEqual([{ type: "cursor", anchor: 3, head: 3 }]);
  });
});

/// Overwrite server text takes out a line the observer, a second tab of the
/// file in this page, shows: the question that asks first is answered yes.
async function yesOverObserver(): Promise<void> {
  expect({ asked: confirmState.open, title: confirmState.title }).toEqual({ asked: true, title: "Overwrite server text?" });
  resolveConfirm(true);
  await micro();
}

describe("another object at a number the page holds", () => {
  test("a clean tab at its own version gets a snapshot and takes the other text", async () => {
    const f = await setup();
    const held = f.authority.epoch;
    await replaceObject(f, "jello", 0);
    expect([f.socket.query("version"), f.socket.query("epoch")]).toEqual(["0", held]);
    f.authority.attach(f.socket);
    expect(f.socket.inbound.map(frame => frame.type)).toEqual(["hello", "snapshot"]);
    await f.socket.drain();
    f.authority.attach(f.observerSocket); await f.observerSocket.drain();
    expect({ writer: text(f.view), saved: writer().saved, dirty: isDirty(writer()), state: writer().doc?.state,
      epoch: writer().authorityEpoch, pushes: f.socket.pushes().length })
      .toEqual({ writer: "jello", saved: "jello", dirty: false, state: "attached", epoch: f.authority.epoch, pushes: 0 });
    expect(api.write).not.toHaveBeenCalled();
  });

  test.each([false, true].flatMap(destroyed => [0, 2].flatMap(version =>
    ["local", "sent-tail", "sent-no-tail", "base", "divergent"].map(row => ({ destroyed, version, row })),
  )))("an unanswered push at $version, destroyed=$destroyed, the other object holds $row: judged by text alone", async ({ destroyed, version, row }) => {
    const f = await setup("hello", version);
    await pending(f, 1, row === "sent-no-tail" ? "" : "B");
    const sent = f.socket.pushes()[0]!;
    const local = text(f.view);
    const document = row === "local" ? local : row.startsWith("sent") ? "helloA" : row === "base" ? "hello" : "peer";
    await replaceObject(f, document, version, destroyed);
    await attachBoth(f);
    // No number of the old object is waited on, whatever the text says.
    expect(f.session.isHoldingDiscardedBatch()).toBe(false);
    if (row === "divergent") {
      // Neither the sent text nor its base: not known, the text is kept and a choice is asked.
      expect(conflictDialog.open).toBe(true);
      held(f, local);
      expect(writer().saveError).toBe(DOC_SAVE_SENTENCES.choosing);
      expect(f.socket.pushes()).toHaveLength(0);
      expect([text(f.observer), f.authority.text.toString()]).toEqual(["peer", "peer"]);
      // The choice is taken at once: there is no version of this object to wait for.
      await overwriteConflictedTab(); await micro();
      await yesOverObserver();
      await f.authority.settle();
      converged(f, local);
      expect({ dialog: conflictDialog.open, choice: f.session.firstAttachChoicePending(), saveError: writer().saveError ?? null })
        .toEqual({ dialog: false, choice: false, saveError: null });
      return;
    }
    expect({ dialog: conflictDialog.open, choice: f.session.firstAttachChoicePending() }).toEqual({ dialog: false, choice: false });
    expect(f.socket.pushes()).toHaveLength(document === local ? 0 : 1);
    if (document !== local) {
      // The sent text there means the batch landed: only what was typed
      // since is new. Its base there means it did not and no longer can: the
      // whole edit is new, as an edit of this object. Either goes as the
      // whole line it changed, which replaces the line the object holds,
      // from the editor that sent the batch and from one mounted since.
      const push = f.socket.pushes()[0]!;
      expect(push).toMatchObject({ version, epoch: f.authority.epoch });
      expect(push.updates).toHaveLength(1);
      expect(push.updates[0]!.changes).toEqual([[document.length, local]]);
      expect(push.updates[0]!.clientID).not.toBe(sent.updates[0]!.clientID);
    }
    await f.authority.settle();
    converged(f, local);
    expect(isDirty(writer())).toBe(false);
    append(f.view, "C"); await micro();
    await f.authority.settle();
    converged(f, local + "C");
  });

  test("a remounted editor, an equal number and an equal base text: not judged as the same object", async () => {
    const f = await setup();
    await pending(f);
    const sent = f.socket.pushes()[0]!;
    await remountView(f);
    await replaceObject(f, "hello", 0);
    expect(f.socket.query("version")).toBeNull();
    await attachBoth(f);
    expect({ choice: f.session.firstAttachChoicePending(), dialog: conflictDialog.open, guard: f.session.isHoldingDiscardedBatch() })
      .toEqual({ choice: false, dialog: false, guard: false });
    expect(f.socket.pushes()).toHaveLength(1);
    expect(f.socket.pushes()[0]!.updates.map(u => u.changes)).toEqual([[[5, "helloAB"]]]);
    expect(f.socket.pushes()[0]!.updates[0]!.clientID).not.toBe(sent.updates[0]!.clientID);
    await f.authority.settle();
    converged(f, "helloAB");
    expect(isDirty(writer())).toBe(false);
  });

  test("a held wait on a discarded batch ends at the other object's snapshot", async () => {
    const f = await setup();
    await holdAfterRemount(f);
    await reloadConflictedTab(); await micro();
    expect({ guard: f.session.isHoldingDiscardedBatch(), saveError: writer().saveError }).toEqual({ guard: true, saveError: DOC_SAVE_SENTENCES.discardedWaiting });
    f.socket = last();
    const count = sockets.length;
    f.authority = f.authority.replacedBy("hello", 0);
    await vi.advanceTimersByTimeAsync(500);
    expect(sockets).toHaveLength(count + 2);
    f.observerSocket = sockets[count]!;
    f.socket = sockets[count + 1]!;
    await attachBoth(f);
    await f.authority.settle();
    expect({ guard: f.session.isHoldingDiscardedBatch(), saveError: writer().saveError ?? null, dirty: isDirty(writer()), livePush: writer().unresolvedLivePush === true })
      .toEqual({ guard: false, saveError: null, dirty: false, livePush: false });
    converged(f, "hello");
  });

  test("a tab marked with an unanswered push whose sent text it no longer holds meets another object: it holds and waits on no version", async () => {
    const f = await setup();
    await holdAfterRemount(f);
    // Use server text over the held batch: the mark stays, its sent text goes.
    await reloadConflictedTab(); await micro();
    expect({ livePush: writer().unresolvedLivePush === true, sent: writer().lastLivePushText ?? null, guard: f.session.isHoldingDiscardedBatch() })
      .toEqual({ livePush: true, sent: null, guard: true });
    await replaceObject(f, "hello", 0, true);
    await attachBoth(f);
    // Nothing to judge the mark by: the tab asks, with no version to wait on.
    expect({ choice: f.session.firstAttachChoicePending(), dialog: conflictDialog.open, guard: f.session.isHoldingDiscardedBatch(),
      saveError: writer().saveError, pushes: f.socket.pushes().length, writer: text(f.view) })
      .toEqual({ choice: true, dialog: true, guard: false, saveError: DOC_SAVE_SENTENCES.choosing, pushes: 0, writer: "hello" });
    expect(api.write).not.toHaveBeenCalled();
  });

  test("another object at the shadow's own version and text: the editor attaches again and its edit goes under a new client id", async () => {
    const f = await setup();
    append(f.view, "A"); await micro();
    const first = f.socket.pushes()[0]!;
    await f.authority.settle();
    // The socket is lost, and Z is typed with no channel to send it on.
    const count = sockets.length;
    f.socket.drop();
    append(f.view, "Z"); await micro();
    expect(f.socket.pushes()).toHaveLength(1);
    f.authority = f.authority.replacedBy("helloA", 1);
    await vi.advanceTimersByTimeAsync(500);
    expect(sockets).toHaveLength(count + 2);
    f.socket = sockets[count]!;
    f.observerSocket = sockets[count + 1]!;
    expect([f.socket.query("version"), f.socket.query("epoch")]).toEqual(["1", first.epoch]);
    await attachBoth(f);
    expect(f.socket.pushes()).toHaveLength(1);
    const push = f.socket.pushes()[0]!;
    expect(push).toMatchObject({ version: 1, epoch: f.authority.epoch });
    expect(push.updates.map(u => u.changes)).toEqual([[6, [0, "Z"]]]);
    // A collab instance counts in the object it was installed for.
    expect(push.updates[0]!.clientID).not.toBe(first.updates[0]!.clientID);
    await f.authority.settle();
    converged(f, "helloAZ");
  });
});

describe("the same object after a reconnect", () => {
  test("retained updates prove the exact batch once, and the tail follows it", async () => {
    const f = await setup();
    await pending(f);
    const original = f.socket.pushes()[0]!;
    f.authority.process(f.socket);
    await f.observerSocket.drain();
    const replacement = await drop(f.socket);
    expect([replacement.query("version"), replacement.query("epoch")]).toEqual(["0", f.authority.epoch]);
    f.authority.attach(replacement);
    expect(replacement.inbound.map(frame => frame.type)).toEqual(["hello", "updates", "conflict", "flush"]);
    expect(replacement.inbound[1]).toMatchObject({ version: 0, epoch: f.authority.epoch, updates: original.updates });
    await replacement.drain();
    expect(conflictDialog.open).toBe(false);
    expect(replacement.pushes()).toHaveLength(1);
    expect(replacement.pushes()[0]!.updates.map(u => u.changes)).toEqual([[6, [0, "B"]]]);
    await f.authority.settle();
    converged(f, "helloAB");
    expect(f.authority.accepted.filter(push => push.version === 0)).toEqual([original]);
  });

  test("an empty catch-up at the batch's version proves nothing: the batch is sent again exactly, then a later edit", async () => {
    const f = await setup();
    await pending(f);
    const original = f.socket.pushes()[0]!;
    const replacement = await drop(f.socket);
    f.authority.attach(replacement);
    expect(replacement.inbound.map(frame => frame.type)).toEqual(["hello", "updates", "conflict", "flush"]);
    expect(replacement.inbound[1]).toMatchObject({ version: 0, epoch: f.authority.epoch, updates: [] });
    await replacement.drain();
    held(f, "helloAB");
    expect(replacement.pushes()).toHaveLength(0);
    // Not known: a snapshot is asked for, and the same object answers it.
    const fresh = last();
    expect(fresh).not.toBe(replacement);
    expect([fresh.query("version"), fresh.query("epoch")]).toEqual([null, null]);
    f.authority.attach(fresh); await fresh.drain();
    expect(conflictDialog.open).toBe(false);
    expect(fresh.pushes()).toEqual([original]);
    // The first packet arrives late and is the one that lands; the copy is stale.
    f.authority.process(f.socket);
    await f.authority.settle();
    converged(f, "helloAB");
    expect(f.authority.accepted.filter(push => push.version === 0)).toEqual([original]);
    append(f.view, "C"); await micro();
    await f.authority.settle();
    converged(f, "helloABC");
    expect(isDirty(writer())).toBe(false);
  });

  test("a changed version with the lineage kept: the refused edit is sent again without a choice", async () => {
    const f = await setup();
    f.observer.dispatch({ changes: { from: 0, insert: "P" } }); await micro();
    append(f.view, "A"); await micro();
    f.authority.process(f.observerSocket);
    f.socket.deliver(); await micro();
    expect(text(f.view)).toBe("PhelloA");
    f.authority.process(f.socket);
    expect(f.authority.refused).toHaveLength(1);
    const replacement = await drop(f.socket);
    expect([replacement.query("version"), replacement.query("epoch")]).toEqual(["1", f.authority.epoch]);
    f.authority.attach(replacement); await replacement.drain();
    expect({ dialog: conflictDialog.open, choice: f.session.firstAttachChoicePending() }).toEqual({ dialog: false, choice: false });
    await f.authority.settle();
    converged(f, "PhelloA");
  });

  test("a changed version, the stale answer lost with the socket: nothing proves the batch and the tab asks", async () => {
    const f = await setup();
    f.observer.dispatch({ changes: { from: 0, insert: "P" } }); await micro();
    append(f.view, "A"); await micro();
    f.authority.process(f.observerSocket);
    f.authority.process(f.socket);
    expect(f.authority.refused).toHaveLength(1);
    const replacement = await drop(f.socket);
    expect([replacement.query("version"), replacement.query("epoch")]).toEqual(["0", f.authority.epoch]);
    f.authority.attach(replacement);
    // The opening frame carries the other writer's update and not the batch.
    expect(replacement.inbound.map(frame => frame.type)).toEqual(["hello", "updates", "conflict", "flush"]);
    await replacement.drain();
    const fresh = last();
    expect(fresh).not.toBe(replacement);
    f.authority.attach(fresh); await fresh.drain();
    await f.authority.settle();
    // One object's judgment is what it is without ids: the text is kept and a choice is asked.
    held(f, "helloA");
    expect({ dialog: conflictDialog.open, choice: f.session.firstAttachChoicePending(), saveError: writer().saveError })
      .toEqual({ dialog: true, choice: true, saveError: DOC_SAVE_SENTENCES.choosing });
    expect([text(f.observer), f.authority.text.toString()]).toEqual(["Phello", "Phello"]);
    expect(sockets.slice(2).flatMap(s => s.pushes())).toHaveLength(0);
  });

  test("an evicted log: the snapshot of the same object shows the sent text, and what was typed since goes once, as its whole line", async () => {
    const f = await setup();
    await pending(f);
    f.authority.process(f.socket);
    await f.observerSocket.drain();
    // The log no longer reaches back to the page's version.
    f.authority.log = [];
    const replacement = await drop(f.socket);
    expect([replacement.query("version"), replacement.query("epoch")]).toEqual(["0", f.authority.epoch]);
    f.authority.attach(replacement);
    expect(replacement.inbound.map(frame => frame.type)).toEqual(["hello", "snapshot"]);
    expect(replacement.inbound[1]).toMatchObject({ version: 1, epoch: f.authority.epoch, doc: "helloA" });
    await replacement.drain();
    expect(conflictDialog.open).toBe(false);
    expect(replacement.pushes().map(push => push.updates.map(u => u.changes))).toEqual([[[[6, "helloAB"]]]]);
    await f.authority.settle();
    converged(f, "helloAB");
  });

  test.each([
    ["an updates frame naming another object", { type: "updates", version: 0, epoch: "another-object", updates: [] }],
    ["an updates frame naming none", { type: "updates", version: 0, updates: [] }],
    ["a push-ok naming another object", { type: "push-ok", version: 1, epoch: "another-object" }],
    ["a push-stale naming another object", { type: "push-stale", version: 1, epoch: "another-object" }],
    ["a later snapshot naming another object", { type: "snapshot", path: "notes/a.md", version: 0, epoch: "another-object",
      doc: "hello", dirty: false, mtime_ns: null, cursors: [] }],
  ])("%s than its socket's first answer named is a protocol error", async (_row, frame) => {
    const f = await setup();
    const count = sockets.length;
    f.socket.inbound.push(frame);
    await f.socket.drain();
    expect(sockets).toHaveLength(count + 1);
    expect([f.socket.readyState, last().query("version"), last().query("epoch")]).toEqual([3, null, null]);
  });
});

describe("one release apart", () => {
  /// The writer's object replaced by one of a server of the previous release,
  /// which names no object, and both tabs dialing again.
  async function replacedByThePreviousRelease(f: Fixture) {
    const count = sockets.length;
    f.authority = f.authority.replacedBy("hello", 0, false);
    await vi.advanceTimersByTimeAsync(500);
    f.socket = sockets[count]!;
    f.observerSocket = sockets[count + 1]!;
  }
  /// The dial the writer made once the answer to its resume was not this
  /// object's, the newest one: it names neither a version nor an object, and
  /// the snapshot that answers it is attached.
  async function snapshotAsked(f: Fixture) {
    const fresh = last();
    expect({ closed: f.socket.readyState, another: fresh !== f.socket, query: [fresh.query("version"), fresh.query("epoch")] })
      .toEqual({ closed: 3, another: true, query: [null, null] });
    f.authority.attach(fresh); await fresh.drain();
    f.socket = fresh;
  }
  /// The other tab's resume answered by that server. It held an id too, so
  /// the answer sends it for a snapshot, whose dial is attached.
  async function attachObserver(f: Fixture) {
    f.authority.attach(f.observerSocket); await f.observerSocket.drain();
    const fresh = last();
    if (fresh !== f.observerSocket && fresh !== f.socket) {
      f.authority.attach(fresh); await fresh.drain();
      f.observerSocket = fresh;
    }
  }

  test("a page that holds an id meets a server that names none: the conflict-and-flush pair answers no attach of this object, so the page takes a snapshot of the other one, which leaves it holding no id", async () => {
    const f = await setup();
    const held = f.authority.epoch;
    await replacedByThePreviousRelease(f);
    expect([f.socket.query("version"), f.socket.query("epoch")]).toEqual(["0", held]);
    f.authority.open(f.socket); await f.socket.drain();
    expect(writer().doc?.state).toBe("reconnecting");
    f.authority.answer(f.socket);
    // The previous release's whole answer to a current resume.
    expect(f.socket.inbound).toEqual([{ type: "conflict", active: false }, { type: "flush", dirty: false, mtime_ns: "1000000000" }]);
    await f.socket.drain();
    expect({ closed: f.socket.readyState, state: writer().doc?.state }).toEqual({ closed: 3, state: "reconnecting" });
    await snapshotAsked(f);
    expect({ state: writer().doc?.state, version: writer().authorityVersion, epoch: writer().authorityEpoch ?? null })
      .toEqual({ state: "attached", version: 0, epoch: null });
    await attachObserver(f);
    append(f.view, "A"); await micro();
    expect(f.socket.pushes()).toHaveLength(1);
    expect(f.socket.pushes()[0]).not.toHaveProperty("epoch");
    await f.authority.settle();
    converged(f, "helloA");
    expect({ version: writer().authorityVersion, epoch: writer().authorityEpoch ?? null }).toEqual({ version: 1, epoch: null });
    const next = await drop(f.socket);
    expect([next.query("version"), next.query("epoch")]).toEqual(["1", null]);
    // And dials as it does against that release: up at open.
    next.open(); await micro();
    expect(writer().doc?.state).toBe("attached");
  });

  test("a page that holds an id meets a server that names none and has no file time to name: the pair's flush carries no time, and the page takes a snapshot all the same", async () => {
    const f = await setup();
    await replacedByThePreviousRelease(f);
    f.authority.open(f.socket); await f.socket.drain();
    f.authority.answer(f.socket);
    // chan-server leaves the time out of a flush frame where it holds none.
    f.socket.inbound = f.socket.inbound.map(frame => frame.type === "flush" ? { type: "flush", dirty: false } : frame);
    expect(f.socket.inbound).toEqual([{ type: "conflict", active: false }, { type: "flush", dirty: false }]);
    await f.socket.drain();
    await snapshotAsked(f);
    expect({ state: writer().doc?.state, version: writer().authorityVersion, epoch: writer().authorityEpoch ?? null })
      .toEqual({ state: "attached", version: 0, epoch: null });
  });

  test("a page that holds an id and is behind meets a server that names none: the updates frame that answers names no object, so the page takes a snapshot, which leaves it holding no id", async () => {
    const f = await setup();
    const held = f.authority.epoch;
    await replacedByThePreviousRelease(f);
    // The other tab attaches first and writes, so this one resumes behind.
    await attachObserver(f);
    f.observer.dispatch({ changes: { from: 0, insert: "P" } }); await micro();
    f.authority.process(f.observerSocket); await f.observerSocket.drain();
    expect([f.socket.query("version"), f.socket.query("epoch")]).toEqual(["0", held]);
    f.authority.attach(f.socket);
    expect(f.socket.inbound.slice(1)).toMatchObject([{ type: "updates", version: 0 }, { type: "conflict" }, { type: "flush" }]);
    expect(f.socket.inbound[1]).not.toHaveProperty("epoch");
    await f.socket.drain();
    await snapshotAsked(f);
    expect({ text: text(f.view), state: writer().doc?.state, version: writer().authorityVersion, epoch: writer().authorityEpoch ?? null })
      .toEqual({ text: "Phello", state: "attached", version: 1, epoch: null });
    append(f.view, "A"); await micro();
    expect(f.socket.pushes()).toHaveLength(1);
    expect(f.socket.pushes()[0]).not.toHaveProperty("epoch");
    await f.authority.settle();
    converged(f, "PhelloA");
  });

  test("the snapshot alone drops the id: with nothing typed, the next resume names none, is up at open and pushes there", async () => {
    const f = await setup();
    await replacedByThePreviousRelease(f);
    f.authority.attach(f.socket);
    expect(f.socket.inbound.map(frame => frame.type)).toEqual(["hello", "conflict", "flush"]);
    await f.socket.drain();
    await snapshotAsked(f);
    await attachObserver(f);
    const seen: Record<string, unknown> = { afterAnswer: writer().authorityEpoch ?? null };
    const next = await drop(f.socket);
    seen.nextQuery = [next.query("version"), next.query("epoch")];
    next.open(); await micro();
    seen.stateAtOpen = writer().doc?.state;
    append(f.view, "A"); await micro();
    seen.pushesAtOpen = next.pushes().map(push => [push.version, push.epoch ?? null]);
    expect(seen).toEqual({ afterAnswer: null, nextQuery: ["0", null], stateAtOpen: "attached", pushesAtOpen: [[0, null]] });
    next.inbound.push({ type: "hello" });
    f.authority.answer(next);
    await f.authority.settle();
    converged(f, "helloA");
  });

  test("a write over HTTP after such an answer has the previous release's shape", async () => {
    const f = await setup();
    await replacedByThePreviousRelease(f);
    f.authority.attach(f.socket); await f.socket.drain();
    await snapshotAsked(f);
    // The server closes the session: the tab's saves are the files route's.
    f.socket.inbound.push({ type: "closed", reason: "reset" }); await f.socket.drain();
    append(f.view, "B"); await micro();
    expect(f.socket.pushes()).toHaveLength(0);
    await saveTab(writer());
    // No object is named: the call ends at the base text the write names.
    expect(vi.mocked(api.write).mock.calls.map(call => [call[1], call[4], call[5], call.length])).toEqual([["helloB", 0, "hello", 6]]);
  });

  test("a versioned frame that names an object after such an answer is a protocol error", async () => {
    const f = await setup();
    await replacedByThePreviousRelease(f);
    f.authority.attach(f.socket); await f.socket.drain();
    await snapshotAsked(f);
    expect(writer().doc?.state).toBe("attached");
    const before = sockets.length;
    f.socket.inbound.push({ type: "updates", version: 0, epoch: "another-object", updates: [] });
    await f.socket.drain();
    expect(sockets).toHaveLength(before + 1);
    expect([f.socket.readyState, last().query("version"), last().query("epoch")]).toEqual([3, null, null]);
  });

  test("a choice open across such an answer: the snapshot of the other object leaves the tab's pair whole, Overwrite's push names no object and the tab holds none after it", async () => {
    const f = await divergent();
    const held = f.authority.epoch;
    // The version and id read with the tab's saved text, which the choice holds.
    writer().authorityVersion = 2;
    writer().authorityEpoch = "saved-object";
    const count = sockets.length;
    f.authority = f.authority.replacedBy("server", 0, false);
    await vi.advanceTimersByTimeAsync(500);
    const next = sockets[count]!;
    expect([next.query("version"), next.query("epoch")]).toEqual(["0", held]);
    f.authority.attach(next);
    expect(next.inbound.map(frame => frame.type)).toEqual(["hello", "conflict", "flush"]);
    await next.drain();
    expect(sockets).toHaveLength(count + 2);
    const fresh = last();
    expect([fresh.query("version"), fresh.query("epoch")]).toEqual([null, null]);
    f.authority.attach(fresh); await fresh.drain();
    // The snapshot leaves that pair whole: the choice replaces both.
    expect({ choice: f.session.firstAttachChoicePending(), saveError: writer().saveError, pushes: fresh.pushes().length,
      version: writer().authorityVersion, epoch: writer().authorityEpoch })
      .toEqual({ choice: true, saveError: DOC_SAVE_SENTENCES.choosing, pushes: 0, version: 2, epoch: "saved-object" });
    await overwriteConflictedTab(); await micro();
    expect(fresh.pushes()).toHaveLength(1);
    expect(fresh.pushes()[0]).not.toHaveProperty("epoch");
    await f.authority.settle();
    expect({ text: text(f.view), authority: f.authority.text.toString(), version: writer().authorityVersion,
      epoch: writer().authorityEpoch ?? null, dirty: isDirty(writer()) })
      .toEqual({ text: "local", authority: "local", version: f.authority.version, epoch: null, dirty: false });
    expect(api.write).not.toHaveBeenCalled();
  });

  test("such an answer gives no version to a tab whose file is gone", async () => {
    const f = await setup();
    const held = f.authority.epoch;
    f.socket.inbound.push({ type: "removed" });
    await f.socket.drain();
    await replacedByThePreviousRelease(f);
    expect([f.socket.query("version"), f.socket.query("epoch")]).toEqual(["0", held]);
    f.authority.attach(f.socket);
    expect(f.socket.inbound.map(frame => frame.type)).toEqual(["hello", "conflict", "flush"]);
    await f.socket.drain();
    await snapshotAsked(f);
    expect({ version: writer().authorityVersion ?? null, epoch: writer().authorityEpoch ?? null })
      .toEqual({ version: null, epoch: null });
  });

  test("a page that holds no id, with a choice open, resumes on a server that names its object: the answer is a snapshot of another object, the choice stays, and Use server text names that object", async () => {
    resetLayout([fileTab({ id: "writer", mode: "source", content: "local", saved: "base" })]);
    let authority = new Authority("123456789", 0, false);
    const session = acquireDocSession(writer())!;
    const socket = last();
    const view = mount(writer(), session);
    await micro();
    authority.attach(socket); await socket.drain();
    expect({ choice: session.firstAttachChoicePending(), dialog: conflictDialog.open }).toEqual({ choice: true, dialog: true });
    // A server that names its object takes the path with a shorter text
    // that another writer has changed once.
    authority = authority.replacedBy("abcd", 0);
    authority.text = Text.of(["abcd!"]);
    authority.version = 1;
    authority.log = [{ clientID: "peer", changes: [4, [0, "!"]] }];
    await vi.advanceTimersByTimeAsync(500);
    const resumed = last();
    expect([resumed.query("version"), resumed.query("epoch")]).toEqual(["0", null]);
    authority.attach(resumed);
    expect(resumed.inbound.map(frame => frame.type)).toEqual(["hello", "snapshot"]);
    await resumed.drain();
    expect(session.firstAttachChoicePending()).toBe(true);
    await reloadConflictedTab(); await micro();
    expect({ text: text(view), saved: writer().saved, version: writer().authorityVersion, epoch: writer().authorityEpoch })
      .toEqual({ text: "abcd!", saved: "abcd!", version: 1, epoch: authority.epoch });
    expect(api.write).not.toHaveBeenCalled();
  });

  test("an updates frame from a server that names no object, met by a page that holds an id while a batch waits, drops no id: the next object is still another", async () => {
    const f = await setup();
    await pending(f);
    const held = f.authority.epoch;
    const count = sockets.length;
    // A server that names no object takes the path, and the other tab
    // writes there before this one's resume is answered.
    f.authority = f.authority.replacedBy("hello", 0, false);
    await vi.advanceTimersByTimeAsync(500);
    const resumed = sockets[count]!;
    f.observerSocket = sockets[count + 1]!;
    expect([resumed.query("version"), resumed.query("epoch")]).toEqual(["0", held]);
    await attachObserver(f);
    f.observer.dispatch({ changes: { from: 0, insert: "P" } }); await micro();
    f.authority.process(f.observerSocket); await f.observerSocket.drain();
    f.authority.attach(resumed);
    expect(resumed.inbound.slice(1)).toMatchObject([{ type: "updates", version: 0 }, { type: "conflict" }, { type: "flush" }]);
    expect(resumed.inbound[1]).not.toHaveProperty("epoch");
    await resumed.drain();
    // The frame is another object's: a snapshot is asked for.
    const fresh = last();
    expect(fresh).not.toBe(resumed);
    expect([fresh.query("version"), fresh.query("epoch")]).toEqual([null, null]);
    await remountView(f);
    // A server that names its object answers, with the batch's base text at its base version.
    f.authority = f.authority.replacedBy("hello", 0);
    f.authority.attach(fresh); await fresh.drain();
    expect({ choice: f.session.firstAttachChoicePending(), dialog: conflictDialog.open, pushes: fresh.pushes().length })
      .toEqual({ choice: false, dialog: false, pushes: 1 });
    expect(fresh.pushes()[0]).toMatchObject({ version: 0, epoch: f.authority.epoch });
    await f.authority.settle();
    expect({ text: text(f.view), authority: f.authority.text.toString(), accepted: f.authority.accepted.length, dirty: isDirty(writer()) })
      .toEqual({ text: "helloAB", authority: "helloAB", accepted: 1, dirty: false });
    expect(api.write).not.toHaveBeenCalled();
  });

  test("a page that holds none meets a server that names its object: answered by a snapshot of another object, and the id is learned from it", async () => {
    resetLayout(["writer", "observer"].map(id => fileTab({ id, mode: "source", content: "hello", saved: "hello" })));
    let authority = new Authority("hello", 0, false);
    const tab = readTab("writer")!;
    const session = acquireDocSession(tab)!;
    const socket = last();
    const view = mount(tab, session);
    await micro();
    authority.attach(socket); await socket.drain();
    expect(writer().authorityEpoch ?? null).toBeNull();
    authority = authority.replacedBy("hello", 0);
    await vi.advanceTimersByTimeAsync(500);
    const next = last();
    expect([next.query("version"), next.query("epoch")]).toEqual(["0", null]);
    // A page with no id is up at open, as against the previous release.
    next.open(); await micro();
    expect(writer().doc?.state).toBe("attached");
    next.inbound.push({ type: "hello" });
    authority.answer(next);
    // A resume that names no object gets a snapshot.
    expect(next.inbound.map(frame => frame.type)).toEqual(["hello", "snapshot"]);
    await next.drain();
    append(view, "A"); await micro();
    expect(next.pushes()[0]).toMatchObject({ version: 0, epoch: authority.epoch });
    await authority.settle();
    expect({ text: text(view), authority: authority.text.toString(), version: writer().authorityVersion, epoch: writer().authorityEpoch })
      .toEqual({ text: "helloA", authority: "helloA", version: 1, epoch: authority.epoch });
    const again = await drop(next);
    expect([again.query("version"), again.query("epoch")]).toEqual(["1", authority.epoch]);
  });

  test.each(["updates", "push-ok", "push-stale"])("a %s frame that names an object over a shadow no object named, on a socket whose answer was the pair alone, as a server that answered every resume by number sent it: nothing is applied or learned from it, and the page takes a snapshot, which names the object", async type => {
    resetLayout(["writer", "observer"].map(id => fileTab({ id, mode: "source", content: "hello", saved: "hello" })));
    let authority = new Authority("hello", 0, false);
    const session = acquireDocSession(writer())!;
    const socket = last();
    const view = mount(writer(), session);
    await micro();
    authority.attach(socket); await socket.drain();
    authority = authority.replacedBy("hello", 0);
    await vi.advanceTimersByTimeAsync(500);
    const next = last();
    expect([next.query("version"), next.query("epoch")]).toEqual(["0", null]);
    authority.open(next);
    next.inbound.push({ type: "conflict", active: false }, { type: "flush", dirty: false, mtime_ns: "1000000000" },
      type === "updates" ? { type, version: 0, epoch: authority.epoch, updates: [] } : { type, version: 0, epoch: authority.epoch });
    const before = sockets.length;
    await next.drain();
    const fresh = last();
    expect({ dialed: sockets.length - before, query: [fresh.query("version"), fresh.query("epoch")], epoch: writer().authorityEpoch ?? null })
      .toEqual({ dialed: 1, query: [null, null], epoch: null });
    authority.attach(fresh); await fresh.drain();
    append(view, "A"); await micro();
    expect(fresh.pushes()[0]).toMatchObject({ version: 0, epoch: authority.epoch });
    await authority.settle();
    expect({ text: text(view), authority: authority.text.toString(), version: writer().authorityVersion, epoch: writer().authorityEpoch })
      .toEqual({ text: "helloA", authority: "helloA", version: 1, epoch: authority.epoch });
  });
});

describe("a server of the other release is another object", () => {
  // A guard: only a version held beside an id, or held where the answer
  // names one, can be another object's.
  test("a tab whose file's removal took its version and id, with a push still in doubt, meets a first snapshot at the push's base text: holding no version it compares none, so the push may still land and the tab asks, sending nothing", async () => {
    const f = await setup();
    append(f.view, "A"); await micro();
    expect(f.socket.pushes()).toHaveLength(1);
    // The push is on the wire when the file goes: the removal takes the
    // version and the id, and the session ends with the push unanswered.
    f.socket.inbound.push({ type: "removed" });
    await f.socket.drain();
    releaseDocSession("writer", { immediate: true });
    const ended = { push: writer().unresolvedLivePush === true, version: writer().authorityVersion ?? null,
      epoch: writer().authorityEpoch ?? null };
    // The file is back, and a session takes the tab again.
    writer().fileMissing = null;
    f.view.destroy(); editors.splice(editors.indexOf(f.view), 1);
    f.session = acquireDocSession(writer())!;
    f.socket = last();
    f.view = mount(writer(), f.session); await micro();
    f.authority.attach(f.socket); await f.socket.drain();
    expect({ ended, choice: f.session.firstAttachChoicePending(), pushes: f.socket.pushes().length, editor: text(f.view) })
      .toEqual({ ended: { push: true, version: null, epoch: null }, choice: true, pushes: 0, editor: "helloA" });
  });

  test("a page that holds an id over text the server could not write resumes on a server that names none, at its own version, whose file another writer changed: the answer is no catch-up of this object, so the page takes a snapshot, keeps its text and asks, and nothing it types reaches the other text", async () => {
    const f = await setup();
    append(f.view, "!"); await micro();
    f.authority.process(f.socket); await f.socket.drain(); await f.observerSocket.drain();
    // The server took "!" and could not write it.
    f.socket.inbound.push({ type: "flush", dirty: true, error: "No space left on device" });
    await f.socket.drain();
    const held = f.authority.epoch;
    const count = sockets.length;
    // A server one release behind takes the path at the same version, from a
    // file another writer left at hello?.
    f.authority = f.authority.replacedBy("hello?", 1, false);
    await vi.advanceTimersByTimeAsync(500);
    f.socket = sockets[count]!;
    const query = [f.socket.query("version"), f.socket.query("epoch")];
    f.authority.attach(f.socket);
    const answer = f.socket.inbound.map(frame => frame.type);
    await f.socket.drain();
    const atAnswer = { dials: sockets.length - count, unsaved: isDirty(writer()), mark: writer().unresolvedLiveSave === true };
    if (sockets.length > count + 2) {
      f.socket = last();
      f.authority.attach(f.socket); await f.socket.drain();
    }
    const judged = { choice: f.session.firstAttachChoicePending(), line: writer().saveError ?? null };
    append(f.view, "A"); await micro();
    await f.authority.settle();
    expect({ query, answer, atAnswer, judged, editor: text(f.view), unsaved: isDirty(writer()),
      server: f.authority.text.toString(), disk: f.authority.disk }).toEqual({
      query: ["1", held], answer: ["hello", "conflict", "flush"],
      atAnswer: { dials: 3, unsaved: true, mark: true },
      judged: { choice: true, line: DOC_SAVE_SENTENCES.choosing },
      editor: "hello!A", unsaved: true, server: "hello?", disk: "hello?",
    });
    expect(api.write).not.toHaveBeenCalled();
  });

  test("a clean page that holds an id resumes on a server that names none, at its own version, whose text is in conflict with the disk: the answer's carets, conflict and flush are that other object's, so the page takes its snapshot and asks nothing", async () => {
    const f = await setup();
    append(f.view, "!"); await micro();
    await f.authority.settle();
    const clean = { dirty: isDirty(writer()), version: writer().authorityVersion, conflicted: writer().diskConflicted === true };
    const held = f.authority.epoch;
    const count = sockets.length;
    // A server one release behind takes the path at the same version, from a
    // file another writer left at hello?, which its session holds in conflict
    // with the disk and has not written.
    f.authority = f.authority.replacedBy("hello?", 1, false);
    f.authority.dirty = true;
    await vi.advanceTimersByTimeAsync(500);
    f.socket = sockets[count]!;
    const query = [f.socket.query("version"), f.socket.query("epoch")];
    f.authority.attach(f.socket);
    // That release answers a resume at its own version with the carets, then
    // its conflict and its flush, and names no object on any of them.
    f.socket.inbound = f.socket.inbound.flatMap(frame =>
      frame.type === "conflict"
        ? [{ type: "cursor", id: 7, w: "w-peer", anchor: 0, head: 0, version: 1 },
          { type: "conflict", active: true, disk_mtime_ns: "1500000000" }]
        : frame.type === "flush" ? [{ type: "flush", dirty: true, mtime_ns: "1000000000" }] : [frame]);
    const answer = f.socket.inbound.map(frame => frame.type);
    await f.socket.drain();
    const atAnswer = { dials: sockets.length - count, peers: f.session.peers(), conflicted: writer().diskConflicted === true };
    // The page asks for a snapshot, which says the same conflict.
    f.socket = last();
    f.authority.attach(f.socket);
    f.socket.inbound = f.socket.inbound.map(frame => frame.type === "snapshot" ? { ...frame, conflicted: true } : frame);
    await f.socket.drain();
    expect({ clean, query, answer, atAnswer, choice: f.session.firstAttachChoicePending(), dialog: conflictDialog.open,
      editor: text(f.view), tab: writer().content, conflicted: writer().diskConflicted === true }).toEqual({
      clean: { dirty: false, version: 1, conflicted: false }, query: ["1", held],
      answer: ["hello", "cursor", "conflict", "flush"],
      atAnswer: { dials: 3, peers: 0, conflicted: false },
      choice: false, dialog: false, editor: "hello?", tab: "hello?", conflicted: true,
    });
    expect(api.write).not.toHaveBeenCalled();
  });

  test("a page that holds no id over text the server could not write meets a server that names its object, built again from the file without that text: the snapshot is another object's, so the tab keeps its text and asks", async () => {
    resetLayout(["writer", "observer"].map(id => fileTab({ id, mode: "source", content: "hello", saved: "hello" })));
    let authority = new Authority("hello", 0, false);
    const session = acquireDocSession(writer())!;
    const socket = last();
    const view = mount(writer(), session);
    await micro();
    authority.attach(socket); await socket.drain();
    append(view, "A"); await micro();
    authority.process(socket); await socket.drain();
    socket.inbound.push({ type: "flush", dirty: true, error: "No space left on device" });
    await socket.drain();
    const count = sockets.length;
    // The server is upgraded and builds the session again from the file,
    // which never took A.
    authority = authority.replacedBy("hello", 0);
    await vi.advanceTimersByTimeAsync(500);
    const next = sockets[count]!;
    const query = [next.query("version"), next.query("epoch")];
    authority.attach(next);
    const answer = next.inbound.map(frame => frame.type);
    await next.drain();
    expect({ query, answer, choice: session.firstAttachChoicePending(), editor: text(view), tab: writer().content,
      unsaved: isDirty(writer()), line: writer().saveError ?? null }).toEqual({
      query: ["1", null], answer: ["hello", "snapshot"], choice: true, editor: "helloA", tab: "helloA",
      unsaved: true, line: DOC_SAVE_SENTENCES.choosing,
    });
    expect(api.write).not.toHaveBeenCalled();
  });
});

const WAIT = "Overwrite waits for the server's document to change: the last sent edits may still arrive. Those edits or another writer's edit end the wait; this tab's typing does not. With no other writer it may never end: choose Use server text to go on.";
const DISCARDED = "Saving resumes when the server's document changes: your next edit, another writer's edit or the last sent edits arriving ends the wait.";

describe("waits on a version of one object say what ends them", () => {
  test("the sentences name their evidence", () => {
    expect({ wait: DOC_SAVE_SENTENCES.overwriteWaiting, discarded: DOC_SAVE_SENTENCES.discardedWaiting, choice: DOC_SAVE_SENTENCES.choosing })
      .toEqual({ wait: WAIT, discarded: DISCARDED, choice: "Saving paused: choose which text to keep." });
  });

  test("an unanswered push whose peer never writes: Overwrite waits with no end of its own, Use server text ends at the next edit", async () => {
    const f = await setup();
    const replacement = await holdAfterRemount(f);
    // The packet died with its socket and no other writer exists.
    f.socket.outbound.length = 0;
    await overwriteConflictedTab(); await micro();
    await vi.advanceTimersByTimeAsync(120_000);
    await f.authority.settle();
    expect({ choice: f.session.firstAttachChoicePending(), dialog: conflictDialog.open, saveError: writer().saveError, pushes: replacement.pushes().length })
      .toEqual({ choice: true, dialog: true, saveError: WAIT, pushes: 0 });
    held(f, "helloAB");
    // The manual choice the wait leaves open.
    await reloadConflictedTab(); await micro();
    const saving = saveTab(writer()); await vi.advanceTimersByTimeAsync(6001); await saving;
    await vi.advanceTimersByTimeAsync(120_000);
    await f.authority.settle();
    expect({ writer: text(f.view), guard: f.session.isHoldingDiscardedBatch(), saveError: writer().saveError, dirty: isDirty(writer()), pushes: replacement.pushes().length })
      .toEqual({ writer: "hello", guard: true, saveError: DISCARDED, dirty: true, pushes: 0 });
    expect(api.write).not.toHaveBeenCalled();
    // The next edit of this tab moves the document's version and ends the wait.
    append(f.view, "C"); await micro();
    await f.authority.settle();
    converged(f, "helloC");
    expect({ guard: f.session.isHoldingDiscardedBatch(), saveError: writer().saveError ?? null, dirty: isDirty(writer()) })
      .toEqual({ guard: false, saveError: null, dirty: false });
  });

  test("another writer's edit ends the Overwrite wait", async () => {
    const f = await setup();
    const replacement = await holdAfterRemount(f);
    f.socket.outbound.length = 0;
    await overwriteConflictedTab(); await micro();
    expect(writer().saveError).toBe(WAIT);
    f.observer.dispatch({ changes: { from: 0, insert: "P" } }); await micro();
    f.authority.process(f.observerSocket);
    await replacement.drain(); await f.observerSocket.drain();
    expect(writer().saveError).toBe(DOC_SAVE_SENTENCES.choosing);
    await overwriteConflictedTab(); await micro();
    await yesOverObserver();
    await f.authority.settle();
    converged(f, "helloAB");
  });
});

describe("a push the server refuses", () => {
  test.each(["wrong-epoch", "bad-changeset", "reserved-client-id", "doc-too-large"])("%s leaves no unanswered mark and the tab can save", async reason => {
    const f = await setup();
    append(f.view, "A"); await micro();
    expect(f.socket.pushes()).toHaveLength(1);
    f.socket.inbound.push({ type: "error", reason, message: "the push was refused" });
    await f.socket.drain();
    // The server closes the socket after its error frame.
    const count = sockets.length;
    f.socket.drop();
    expect({ livePush: writer().unresolvedLivePush === true, sent: writer().lastLivePushText ?? null, writer: text(f.view), dirty: isDirty(writer()) })
      .toEqual({ livePush: false, sent: null, writer: "helloA", dirty: true });
    if (reason !== "doc-too-large") {
      await vi.advanceTimersByTimeAsync(500);
      expect(sockets).toHaveLength(count + 1);
      const next = last();
      // What the page sent was refused: it asks for the server's text before it sends again.
      expect([next.query("version"), next.query("epoch")]).toEqual([null, null]);
      // The path cannot be attached again, so the session stops for good.
      f.authority.open(next);
      next.inbound.push({ type: "error", reason: "attach-failed", message: "not found" });
      await next.drain();
      next.drop();
    }
    expect(writer().doc?.state).toBe("degraded");
    await saveTab(writer());
    expect(vi.mocked(api.write).mock.calls.map(call => call[1])).toEqual(["helloA"]);
    expect({ dirty: isDirty(writer()), saveError: writer().saveError ?? null, livePush: writer().unresolvedLivePush === true })
      .toEqual({ dirty: false, saveError: null, livePush: false });
  });

  // A refusal answers the push: what it carried is unsent text, which the tab
  // reads as unsaved by its content, and no push is left unanswered. It says
  // nothing of the tab's text, so a save held while the push was out keeps
  // the unsaved mark until the text is written: by the redial's flush, or by
  // the files route's save once the session has stopped.
  const refusedPushState = () => ({ livePush: writer().unresolvedLivePush === true, liveSave: writer().unresolvedLiveSave === true,
    saveError: writer().saveError ?? null, dirty: isDirty(writer()), writer: writer().content });

  test.each(["wrong-epoch", "bad-changeset", "reserved-client-id", "doc-too-large"])("%s after a save held for a resume's answer leaves no push unanswered, and the save stays marked until the text is written", async reason => {
    const f = await setup();
    const resumed = await drop(f.socket);
    f.authority.open(resumed); await resumed.drain();
    append(f.view, "A"); await micro();
    const saving = saveTab(writer());
    await vi.advanceTimersByTimeAsync(4001); await saving;
    expect({ liveSave: writer().unresolvedLiveSave === true, saveError: writer().saveError })
      .toEqual({ liveSave: true, saveError: DOC_SAVE_SENTENCES.disconnected });
    f.authority.answer(resumed); await resumed.drain();
    expect(resumed.pushes()).toHaveLength(1);
    resumed.inbound.push({ type: "error", reason, message: "the push was refused" });
    await resumed.drain();
    // The server applied none of it and reads nothing more from that socket.
    resumed.outbound.length = 0;
    f.authority.attachments.delete(resumed);
    const stopped = reason === "doc-too-large";
    expect(refusedPushState()).toEqual({ livePush: false, liveSave: true, dirty: true, writer: "helloA",
      saveError: stopped ? DOC_SAVE_SENTENCES.stoppedUnsent : DOC_SAVE_SENTENCES.disconnected });
    if (stopped) {
      await saveTab(writer());
      expect(vi.mocked(api.write).mock.calls.map(call => call[1])).toEqual(["helloA"]);
    } else {
      await vi.advanceTimersByTimeAsync(500);
      const next = last();
      f.authority.attach(next); await next.drain();
      await f.authority.settle();
      converged(f, "helloA");
    }
    expect(refusedPushState()).toEqual({ livePush: false, liveSave: false, saveError: null, dirty: false, writer: "helloA" });
  });

  test.each(["wrong-epoch", "bad-changeset", "reserved-client-id", "doc-too-large"])("%s after a save held past its quiet window with the push in flight: the silent socket was closed, so the refusal reaches nobody and the push stays unanswered", async reason => {
    const f = await setup();
    append(f.view, "A"); await micro();
    expect(f.socket.pushes()).toHaveLength(1);
    // The flush's quiet window passes with no frame while the push is owed
    // an answer: the channel is dead, and the session closes it.
    const saving = saveTab(writer());
    await vi.advanceTimersByTimeAsync(4001); await saving;
    const held = { livePush: true, liveSave: true, saveError: DOC_SAVE_SENTENCES.timedOut };
    expect({ socket: f.socket.readyState, livePush: writer().unresolvedLivePush === true,
      liveSave: writer().unresolvedLiveSave === true, saveError: writer().saveError }).toEqual({ socket: 3, ...held });
    f.socket.inbound.push({ type: "error", reason, message: "the push was refused" });
    await f.socket.drain();
    expect({ livePush: writer().unresolvedLivePush === true, liveSave: writer().unresolvedLiveSave === true,
      saveError: writer().saveError }).toEqual(held);
    expect(api.write).not.toHaveBeenCalled();
  });

  test("a push refused for good while a discarded batch can still land keeps the hold of that batch", async () => {
    const f = await setup();
    const replacement = await holdAfterRemount(f);
    await reloadConflictedTab(); await micro();
    append(f.view, "C"); await micro();
    expect(replacement.pushes()).toHaveLength(1);
    // The session stops, the server object does not: the discarded packet
    // can still land there, so no classic save goes out beside it. A stopped
    // session sees no version move, so the line does not say one ends the
    // wait.
    replacement.inbound.push({ type: "error", reason: "doc-too-large", message: "the push was refused" });
    await replacement.drain();
    expect({ livePush: writer().unresolvedLivePush === true, liveSave: writer().unresolvedLiveSave === true,
      guard: f.session.isHoldingDiscardedBatch(), saveError: writer().saveError })
      .toEqual({ livePush: true, liveSave: true, guard: true, saveError: DOC_SAVE_SENTENCES.stopped });
    await saveTab(writer());
    expect(api.write).not.toHaveBeenCalled();
  });

  test("a push refused for the object it names: the snapshot that follows takes the edit once", async () => {
    const f = await setup();
    append(f.view, "A"); await micro();
    f.authority.process(f.socket);
    f.socket.inbound.length = 0;
    f.authority.accepted.length = 0;
    // The model above applied it; a server that refuses applies nothing.
    f.authority.text = Text.of(["hello"]); f.authority.version = 0; f.authority.log = []; f.authority.dirty = false;
    f.observerSocket.inbound.length = 0;
    f.socket.inbound.push({ type: "error", reason: "wrong-epoch", message: "the push names another session object" });
    await f.socket.drain();
    f.socket.drop();
    await vi.advanceTimersByTimeAsync(500);
    const next = last();
    expect([next.query("version"), next.query("epoch")]).toEqual([null, null]);
    f.authority.attach(next); await next.drain();
    expect(next.pushes()).toHaveLength(1);
    await f.authority.settle();
    converged(f, "helloA");
    expect(f.authority.accepted).toHaveLength(1);
    expect({ dialog: conflictDialog.open, dirty: isDirty(writer()), state: writer().doc?.state }).toEqual({ dialog: false, dirty: false, state: "attached" });
  });

  // The server refuses a push whole while editors are held for a storage
  // reset ("resetting"), or while a move holds the session it wrote for the
  // rename ("moving"), and closes the socket; the hold passes, so the page
  // asks for the server's text and sends the edit again. A refusal while a
  // move is out says nothing of the file: the redial's attach meets what the
  // move left, and the tab is not marked missing.
  test.each([
    ["resetting", "", false],
    ["resetting", ", the editor remounted before the redial", true],
    ["moving", "", false],
    ["moving", ", the editor remounted before the redial", true],
  ] as const)("%s, which the server sends while it takes no edit for a moment, answers the push%s: none is left in doubt, and the snapshot that follows asks nothing and takes the edit once", async (reason, _how, remounted) => {
    const f = await setup();
    append(f.view, "A"); await micro();
    expect(f.socket.pushes()).toHaveLength(1);
    // The server read the push and applied none of it.
    f.socket.outbound.length = 0;
    f.socket.inbound.push({ type: "error", reason, message: reason === "moving"
      ? "the file is being moved; the edit was not applied and is sent again later"
      : "the edit was not applied and is sent again later" });
    await f.socket.drain();
    f.authority.attachments.delete(f.socket);
    f.socket.drop();
    const refused = { livePush: writer().unresolvedLivePush === true, sent: writer().lastLivePushText ?? null,
      writer: text(f.view), dirty: isDirty(writer()), missing: writer().fileMissing !== null };
    if (remounted) await remountView(f);
    await vi.advanceTimersByTimeAsync(500);
    let next = last();
    const dialed = [next.query("version"), next.query("epoch")];
    f.authority.attach(next); await next.drain();
    // A dial the answer sent back for a snapshot is attached too.
    if (last() !== next) {
      next = last();
      f.authority.attach(next); await next.drain();
    }
    const answered = { choice: f.session.firstAttachChoicePending(), reason: writer().doc?.choiceReason ?? null,
      saveError: writer().saveError ?? null };
    await f.authority.settle();
    expect({ refused, dialed, answered, accepted: f.authority.accepted.length, server: f.authority.text.toString(),
      dialog: conflictDialog.open, dirty: isDirty(writer()), livePush: writer().unresolvedLivePush === true,
      state: writer().doc?.state }).toEqual({
      refused: { livePush: false, sent: null, writer: "helloA", dirty: true, missing: false },
      dialed: [null, null],
      answered: { choice: false, reason: null, saveError: null },
      accepted: 1, server: "helloA", dialog: false, dirty: false, livePush: false, state: "attached",
    });
    converged(f, "helloA");
  });

  test("an error frame that answers no push in flight settles nothing", async () => {
    const f = await setup();
    await pending(f);
    const replacement = await drop(f.socket);
    f.authority.open(replacement);
    // The push went out on the socket that dropped: this frame is not its answer.
    replacement.inbound.push({ type: "error", reason: "bad-changeset", message: "not this socket's push" });
    await replacement.drain();
    replacement.drop();
    expect({ livePush: writer().unresolvedLivePush === true, sent: writer().lastLivePushText ?? null })
      .toEqual({ livePush: true, sent: "helloA" });
    held(f, "helloAB");
  });

  test("the authority closes over an unanswered batch: nothing writes the whole text", async () => {
    const f = await setup();
    await pending(f);
    const replacement = await drop(f.socket);
    f.authority.open(replacement);
    replacement.inbound.push({ type: "closed", reason: "shutdown" });
    await replacement.drain();
    const saving = saveTab(writer());
    await vi.advanceTimersByTimeAsync(10_000); await saving;
    expect(api.write).not.toHaveBeenCalled();
    expect({ saveError: writer().saveError, livePush: writer().unresolvedLivePush === true, state: writer().doc?.state, writer: text(f.view) })
      .toEqual({ saveError: DOC_SAVE_SENTENCES.stopped, livePush: true, state: "off", writer: "helloAB" });
  });
});

// A rename takes the tab to a path whose session is another server object,
// while the object its push went to stays at the path it left and can still
// take that push. What the session at the new path hears says nothing of the
// first object, so the doubt stands for the path the push was sent on: a
// rename back meets that object again, and the tab must not send the edit a
// second time beside a push that can still land.
describe("a push in doubt at the path a rename took the tab from", () => {
  const A = "notes/a.md";
  const B = "notes/b.md";

  /// The writer's tab follows its file from one path to the other and a
  /// session takes it there, as its host does: the session at the path it
  /// left is released with whatever it had on the wire.
  async function renamed(f: Fixture, from: string, to: string): Promise<Socket> {
    f.view.destroy(); editors.splice(editors.indexOf(f.view), 1);
    rekeyTabsForRename(from, to);
    f.session = acquireDocSession(writer())!;
    f.view = mount(writer(), f.session);
    await micro();
    return last();
  }

  /// The writer types "A", which goes out and is not read, and its file is
  /// renamed: the tab leaves the path with that push on the wire, and at the
  /// new path meets the object there, which holds `there`.
  async function away(there: string) {
    const f = await setup();
    append(f.view, "A"); await micro();
    expect(f.socket.pushes(), "fixture: the edit is on the wire, unread").toHaveLength(1);
    const first = f.authority;
    const elsewhere = new Authority(there);
    const socket = await renamed(f, A, B);
    elsewhere.attach(socket); await socket.drain();
    return { f, first, elsewhere, socket };
  }

  /// Back at the first path, attached to the object the push went to.
  async function back(f: Fixture, first: Authority) {
    const socket = await renamed(f, B, A);
    first.attach(socket); await socket.drain();
    return socket;
  }

  test("renamed away and back with its text held for a choice: it asks at the object the push can still land in, sends nothing, and the edit lands once", async () => {
    // Another program changed the file after the move, so the tab asks there.
    const { f, first } = await away("theirs");
    const there = { choice: f.session.firstAttachChoicePending(), livePush: writer().unresolvedLivePush === true, writer: text(f.view) };
    const socket = await back(f, first);
    const met = { choice: f.session.firstAttachChoicePending(), fenced: f.session.isHoldingDiscardedBatch(),
      sent: socket.pushes().length, reason: writer().doc?.choiceReason ?? null, writer: text(f.view) };
    // The first push is read at last, and whatever the page sent since.
    await first.settle();

    expect({ there, met, accepted: first.accepted.length, server: first.text.toString(), writer: text(f.view),
      fenced: f.session.isHoldingDiscardedBatch() }).toEqual({
      there: { choice: true, livePush: false, writer: "helloA" },
      met: { choice: true, fenced: true, sent: 0, reason: "unconfirmed", writer: "helloA" },
      accepted: 1, server: "helloA", writer: "helloA", fenced: false,
    });
  });

  test("renamed away, attached there with the edit sent again, and renamed back: the first push is still in doubt where it was sent", async () => {
    // The file moved with the text the push was based on: the edit is sent
    // once to the object there, and that push is unread too at the rename back.
    const { f, first, socket: thereSocket } = await away("hello");
    expect({ choice: f.session.firstAttachChoicePending(), sent: thereSocket.pushes().length })
      .toEqual({ choice: false, sent: 1 });
    const socket = await back(f, first);
    const met = { choice: f.session.firstAttachChoicePending(), fenced: f.session.isHoldingDiscardedBatch(), sent: socket.pushes().length };
    await first.settle();

    expect({ met, accepted: first.accepted.length, server: first.text.toString(), writer: text(f.view) }).toEqual({
      met: { choice: true, fenced: true, sent: 0 }, accepted: 1, server: "helloA", writer: "helloA",
    });
  });

  // The record is of a push in doubt. Once that doubt ends, the record ends
  // with it: left on the tab, it would be read again by a later session at
  // the path, and against a server that names no object it would match a
  // session built again at that number.
  test.each([
    ["the push landing and the object moving past its version", async (_f: Fixture, first: Authority) => { await first.settle(); }],
    ["the server's closed frame", async (f: Fixture, first: Authority) => {
      first.closed = true;
      f.socket.inbound.push({ type: "closed", reason: "reset" });
      await f.socket.drain();
    }],
    ["a snapshot of another object, after the socket is lost", async (f: Fixture, first: Authority) => {
      const rebuilt = first.replacedBy("hello");
      const next = await drop(f.socket);
      rebuilt.attach(next); await next.drain();
    }],
  ] as const)("a push left at the path and still in doubt at the rename back, then %s: the record of it ends with the doubt", async (_how, settle) => {
    const { f, first } = await away("theirs");
    const socket = await back(f, first);
    f.socket = socket;
    const met = { fenced: f.session.isHoldingDiscardedBatch(), left: writer().pushesLeftBehind ?? null };
    await settle(f, first);

    expect({ met, fenced: f.session.isHoldingDiscardedBatch(), left: writer().pushesLeftBehind ?? null }).toEqual({
      met: { fenced: true, left: [{ path: A, epoch: first.epoch, version: 0, sent: "helloA" }] }, fenced: false, left: null,
    });
  });

  // A guard: an answered push asks nothing. The object has moved past the
  // version the push could land at, so the text decides as for any tab.
  test("renamed away and back after the push landed: the object has moved on, and nothing is asked", async () => {
    const { f, first } = await away("theirs");
    while (f.socket.outbound.length) first.process(f.socket);
    expect(first.text.toString()).toBe("helloA");
    const socket = await back(f, first);
    const met = { choice: f.session.firstAttachChoicePending(), fenced: f.session.isHoldingDiscardedBatch(), sent: socket.pushes().length };
    await first.settle();

    expect({ met, accepted: first.accepted.length, server: first.text.toString(), writer: text(f.view), dirty: isDirty(writer()) }).toEqual({
      met: { choice: false, fenced: false, sent: 0 }, accepted: 1, server: "helloA", writer: "helloA", dirty: false,
    });
  });

  // A guard: the record is of one version of one object. Past it, the push is
  // answered: the record ends, and a tab whose text is not the server's asks
  // as a tab that carries the unsaved mark does, with no wait on that push.
  test("renamed away and back after the push landed and another writer edited: the record ends, and no wait on the push is kept", async () => {
    const { f, first } = await away("theirs");
    const recorded = writer().pushesLeftBehind ?? null;
    while (f.socket.outbound.length) first.process(f.socket);
    first.httpWrite("helloA!");
    const socket = await back(f, first);

    expect({ recorded, choice: f.session.firstAttachChoicePending(), fenced: f.session.isHoldingDiscardedBatch(),
      sent: socket.pushes().length, left: writer().pushesLeftBehind ?? null, writer: text(f.view),
      server: first.text.toString() }).toEqual({
      recorded: [{ path: A, epoch: first.epoch, version: 0, sent: "helloA" }],
      choice: true, fenced: false, sent: 0, left: null, writer: "helloA", server: "helloA!",
    });
  });

  // A guard: a tab that gave its edit up holds nothing of the push's to send.
  // It takes the server's text as a clean tab does, and the push, when it
  // lands, reaches it as the server's text.
  test("renamed away, the edit given up there for the server's text, and renamed back: nothing is asked, and the push that lands reaches the tab as the server's text", async () => {
    const { f, first } = await away("theirs");
    expect(f.session.chooseFirstAttach("reload")).toBe(true);
    await micro();
    const gaveUp = { writer: text(f.view), dirty: isDirty(writer()) };
    const socket = await back(f, first);
    const met = { choice: f.session.firstAttachChoicePending(), fenced: f.session.isHoldingDiscardedBatch(),
      sent: socket.pushes().length, left: writer().pushesLeftBehind ?? null, writer: text(f.view) };
    await first.settle();

    expect({ gaveUp, met, accepted: first.accepted.length, server: first.text.toString(), writer: text(f.view) }).toEqual({
      gaveUp: { writer: "theirs", dirty: false },
      met: { choice: false, fenced: false, sent: 0, left: null, writer: "hello" },
      accepted: 1, server: "helloA", writer: "helloA",
    });
  });

  // A guard: another object at the path means the first is gone, whatever
  // number it counts: the push cannot land, and the edit is sent once.
  test("renamed away and back to another object at the same number: the push cannot land there, and the edit is sent once", async () => {
    const { f, first } = await away("theirs");
    const rebuilt = first.replacedBy("hello");
    const socket = await back(f, rebuilt);
    const met = { choice: f.session.firstAttachChoicePending(), fenced: f.session.isHoldingDiscardedBatch(),
      sent: socket.pushes().length, left: writer().pushesLeftBehind ?? null };
    while (f.socket.outbound.length) first.process(f.socket);
    await rebuilt.settle();

    expect({ met, old: first.accepted.length, accepted: rebuilt.accepted.length, server: rebuilt.text.toString(), writer: text(f.view) }).toEqual({
      met: { choice: false, fenced: false, sent: 1, left: null }, old: 0, accepted: 1, server: "helloA", writer: "helloA",
    });
  });
});

