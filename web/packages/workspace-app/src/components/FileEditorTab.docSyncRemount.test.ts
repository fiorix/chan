// @vitest-environment jsdom

// Real FileEditorTab remounts through its memoized docExtensions while
// document snapshots or sent edits are awaiting an answer.

import { ChangeSet, Text } from "@codemirror/state";
import { undo } from "@codemirror/commands";
import { EditorView } from "@codemirror/view";
import { flushSync, mount, tick, unmount } from "svelte";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import FileEditorTab from "./FileEditorTab.svelte";
import { api } from "../api/client";
import { ApiError } from "../api/errors";
import { setSocketFactory } from "../api/transport";
import { installDemoWorkspace, uninstallDemoWorkspace } from "../demo/install";
import { trackTimers, type TimerTrack } from "../demo/timers";
import { DOC_FLUSH_TIMEOUT_MS, docSessionFor, resetDocSyncForTests } from "../state/docSync.svelte";
import { refreshWorkspace } from "../state/store.svelte";
import {
  activeLayout, cancelPaneMode, commitPaneMode, enterPaneMode,
  clearRecentlyClosedTabsForTest, closeTab, conflictDialog, dismissConflict, DOC_SAVE_SENTENCES, forceReloadFromDisk, isDirty, layout,
  liveFileTabById, markTabFileMissing, overwriteDiskConflict, refreshTabFromDisk, rekeyTabsForRename, reopenClosedTab, saveTab,
  saveTabEdits, setMode, type FileTab, type LeafNode,
} from "../state/tabs.svelte";
import { confirmState, resolveConfirm } from "../state/confirm.svelte";
import { bufferKey, flushPendingBufferWrites, readEditorBuffer } from "../state/editorBuffer";

class TestResizeObserver {
  observe() {}
  unobserve() {}
  disconnect() {}
}
globalThis.ResizeObserver = TestResizeObserver as unknown as typeof ResizeObserver;
Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);
Object.defineProperty(window, "matchMedia", {
  configurable: true,
  value: (query: string) => ({
    matches: false,
    media: query,
    onchange: null,
    addEventListener() {},
    removeEventListener() {},
    addListener() {},
    removeListener() {},
    dispatchEvent() {
      return false;
    },
  }),
});

class FakeDocSocket {
  url: string;
  readyState = 0;
  sent: string[] = [];
  onopen: (() => void) | null = null;
  onmessage: ((e: { data: string }) => void) | null = null;
  onclose: (() => void) | null = null;
  onerror: (() => void) | null = null;

  constructor(url: string) {
    this.url = url;
    docSockets.push(this);
  }

  send(s: string): void {
    this.sent.push(s);
  }

  close(): void {
    this.readyState = 3;
  }

  open(): void {
    this.readyState = 1;
    this.onopen?.();
  }

  /// Deliver a frame as the server sends it. A session that holds text it
  /// has not written answers the file's removal with a disk conflict and
  /// sends no `removed` frame, so a test cannot send one then: the server is
  /// dirty from an update it fanned until a flush or a snapshot says it is
  /// clean.
  frame(f: unknown): void {
    const frame = f as { type?: string; dirty?: boolean; updates?: unknown[] };
    if (frame.type === "removed" && serverDirty) throw new Error("a session that holds unwritten text does not send removed");
    if (frame.type === "snapshot" || frame.type === "flush") serverDirty = frame.dirty === true;
    if (frame.type === "updates" && (frame.updates?.length ?? 0) > 0) serverDirty = true;
    this.onmessage?.({ data: JSON.stringify(f) });
  }

  /// What a reload that finds the file gone sends before the resolve route
  /// answers (`reload_locked` in doc_sessions/mod.rs): the session lets go of
  /// the text it held unwritten, so it holds none, and says the conflict
  /// ended and the file is removed.
  letGoOfFile(): void {
    serverDirty = false;
    this.frame({ type: "conflict", active: false });
    this.frame({ type: "removed" });
  }

  frames(type?: string): Record<string, unknown>[] {
    const all = this.sent.map((s) => JSON.parse(s) as Record<string, unknown>);
    return type === undefined ? all : all.filter((f) => f.type === type);
  }
}

const PATH = "notes/remount.md";
const PANE_A = "pane-a";
const PANE_B = "pane-b";
const docSockets: FakeDocSocket[] = [];
/// Whether the server holds text it has not written, from the frames sent.
let serverDirty = false;
const mounted: Array<Record<string, unknown>> = [];
let timers: TimerTrack;

function snap(doc: string, version = 0) {
  return {
    type: "snapshot",
    path: PATH,
    version,
    doc,
    dirty: false,
    mtime_ns: "1000000000",
    size: doc.length,
    conflicted: false,
    cursors: [],
  };
}

function editorView(target: HTMLElement): EditorView {
  const content = target.querySelector<HTMLElement>(".cm-content");
  if (!content) throw new Error("no .cm-content mounted");
  const view = EditorView.findFromDOM(content);
  if (!view) throw new Error("no EditorView found");
  return view;
}

function typeAtEnd(view: EditorView, text: string): void {
  const end = view.state.doc.length;
  view.dispatch({
    changes: { from: end, insert: text },
    selection: { anchor: end + text.length },
  });
}

async function settle(turns = 6): Promise<void> {
  for (let i = 0; i < turns; i += 1) {
    await tick();
    await new Promise((r) => setTimeout(r, 0));
  }
}

async function ackLastPush(sock: FakeDocSocket, baseVersion: number): Promise<void> {
  const last = sock.frames("push").at(-1)!;
  const updates = last.updates as unknown[];
  sock.frame({ type: "updates", version: baseVersion, updates });
  sock.frame({ type: "push-ok", version: baseVersion + updates.length });
  await settle(3);
}

function makeTab(mode: "source" | "wysiwyg" = "source"): FileTab {
  return {
    kind: "file",
    fileKind: "document",
    id: "remount-tab",
    path: PATH,
    content: "hello",
    saved: "hello",
    savedMtime: 1,
    savedMtimeNs: "1000000000",
    mode,
    loading: false,
    error: null,
    fileMissing: null,
    inspectorOpen: false,
    outlineOpen: false,
    readMode: false,
    fsWritable: true,
    // A load's install writes it, so every tab a load built carries it.
    refusedUnwritten: false,
    styleToolbarOpen: false,
    syntaxHighlight: true,
    highlightTrailingWhitespace: false,
    codeBlocksCollapsed: false,
  };
}

async function mountAttachedTab(mode: "source" | "wysiwyg" = "source", over: Partial<FileTab> = {}) {
  const seed = { ...makeTab(mode), ...over };
  layout.nodes = { [PANE_A]: { kind: "leaf", id: PANE_A, tabs: [seed], activeTabId: seed.id } };
  layout.rootId = PANE_A;
  layout.activePaneId = PANE_A;
  const tab = (layout.nodes[PANE_A] as LeafNode).tabs[0] as FileTab;
  const target = document.body.appendChild(document.createElement("div"));
  const app = mount(FileEditorTab, { target, props: { tab, active: true, focused: false } });
  mounted.push(app);
  await settle();

  expect(docSockets).toHaveLength(1);
  const s0 = docSockets[0]!;
  s0.open();
  s0.frame({ type: "hello" });
  s0.frame(snap(seed.content, 0));
  await settle();
  expect(tab.doc?.state).toBe("attached");
  return { tab, target, app, s0 };
}

function triggerHardResync(sock: FakeDocSocket): FakeDocSocket {
  const before = docSockets.length;
  sock.frame({
    type: "updates",
    version: 5,
    updates: [{ clientID: "peer-1", changes: ChangeSet.of({ from: 5, to: 5, insert: "!" }, 5).toJSON() }],
  });
  expect(docSockets).toHaveLength(before + 1);
  const replacement = docSockets.at(-1)!;
  expect(replacement.url).not.toContain("version=");
  return replacement;
}

beforeEach(async () => {
  docSockets.length = 0;
  serverDirty = false;
  localStorage.setItem("chan.docsync", "1");
  timers = trackTimers();
  installDemoWorkspace({
    metadata: { workspaceRoot: "demo", label: "demo", generatedAt: 1_700_000_000_000, fileCount: 1, textCount: 1 },
    files: [{ path: PATH, kind: "document", size: 5, mtime: 100, content: "hello" }],
  });
  setSocketFactory((url) => new FakeDocSocket(url) as unknown as WebSocket);
  await refreshWorkspace();
});

afterEach(async () => {
  for (const app of mounted.splice(0)) unmount(app);
  document.body.innerHTML = "";
  await settle(2);
  if (confirmState.open) resolveConfirm(false);
  dismissConflict();
  clearRecentlyClosedTabsForTest();
  resetDocSyncForTests();
  setSocketFactory(null);
  uninstallDemoWorkspace();
  timers.release();
  localStorage.clear();
  vi.restoreAllMocks();
});

describe("FileEditorTab with a read-only tab that holds text past its base", () => {
  /// The tab, read-only by `how`, with `content` over the saved text "hello",
  /// mounted and attached to a server that holds `held`.
  async function mountReadOnly(how: Partial<FileTab>, content: string, held: string) {
    const seed = { ...makeTab(), content, ...how };
    layout.nodes = { [PANE_A]: { kind: "leaf", id: PANE_A, tabs: [seed], activeTabId: seed.id } };
    layout.rootId = PANE_A;
    layout.activePaneId = PANE_A;
    const tab = (layout.nodes[PANE_A] as LeafNode).tabs[0] as FileTab;
    const target = document.body.appendChild(document.createElement("div"));
    mounted.push(mount(FileEditorTab, { target, props: { tab, active: true, focused: false } }));
    await settle();
    const s0 = docSockets[0]!;
    s0.open();
    s0.frame({ type: "hello" });
    s0.frame(snap(held, 0));
    await settle();
    return { tab, target, s0 };
  }
  const applied = (over: string, push: Record<string, unknown>): string => {
    let doc = Text.of(over.split("\n"));
    for (const u of push.updates as { changes: unknown }[]) doc = ChangeSet.fromJSON(u.changes).apply(doc);
    return doc.toString();
  };
  const overwriteButton = (target: HTMLElement): HTMLButtonElement => {
    const found = [...target.querySelectorAll<HTMLButtonElement>("button")].find((b) => b.textContent?.trim() === "Overwrite server text (revert others' edits)");
    if (!found) throw new Error("no Overwrite server text button");
    return found;
  };

  test.each([
    ["read mode is turned off", { readMode: true }, (t: FileTab) => { t.readMode = false; }],
    ["the file can be written again", { fsWritable: false }, (t: FileTab) => { t.fsWritable = true; }],
  ] as const)("nothing is sent while it is read-only, and the text is sent once %s", async (_how, how, writable) => {
    const { tab, s0 } = await mountReadOnly(how, "helloZ", "hello");
    const readOnly = { pushes: s0.frames("push").length, unsaved: isDirty(tab) };
    writable(tab);
    await settle();
    const pushes = s0.frames("push");

    expect({ readOnly, pushes: pushes.length, makes: pushes.length === 1 ? applied("hello", pushes[0]!) : null }).toEqual({
      readOnly: { pushes: 0, unsaved: true }, pushes: 1, makes: "helloZ",
    });
  });

  test("the choice's Overwrite server text is disabled while the tab is read-only and says why, and is enabled once it can be written", async () => {
    const { tab, target } = await mountReadOnly({ readMode: true }, "mine", "theirs");
    expect(tab.doc?.firstAttachChoice, "fixture: the tab asks which text to keep").toBe(true);
    const readOnly = { disabled: overwriteButton(target).disabled, title: overwriteButton(target).title };
    tab.readMode = false;
    await settle();

    expect({ readOnly, writable: { disabled: overwriteButton(target).disabled, title: overwriteButton(target).title } }).toEqual({
      readOnly: { disabled: true, title: "This tab is read-only: its text cannot be sent over the server's." },
      writable: { disabled: false, title: "" },
    });
  });
});

describe("FileEditorTab remount during a fresh-dial snapshot hold", () => {
  test("same-page recovery: a clean same-path tab preserves the ordinary recovery entry", async () => {
    const { tab, target } = await mountAttachedTab();
    typeAtEnd(editorView(target), "A"); await settle();
    typeAtEnd(editorView(target), "B"); await settle();
    flushPendingBufferWrites();
    expect(readEditorBuffer(PATH)?.content).toBe("helloAB");
    localStorage.setItem("chan.docsync", "0");
    const sibling = makeTab();
    sibling.id = "clean-sibling";
    const next = document.body.appendChild(document.createElement("div"));
    mounted.push(mount(FileEditorTab, { target: next, props: { tab: sibling, active: true, focused: false } }));
    await settle();
    expect(editorView(target).state.doc.toString()).toBe("helloAB");
    expect(tab.content).toBe("helloAB");
    expect(readEditorBuffer(PATH)?.content).toBe("helloAB");
  });

  test.each(["divergent", "missing-lineage", "rebase-error"])("same-page recovery: %s hold survives a clean sibling and offers its buffer on a later page", async kind => {
    const { tab, target, s0 } = await mountAttachedTab();
    const early = kind === "rebase-error" ? triggerHardResync(s0) : null;
    typeAtEnd(editorView(target), "A");
    await settle();
    typeAtEnd(editorView(target), "B");
    await settle();
    const replacement = early ?? triggerHardResync(s0);
    if (kind === "missing-lineage") {
      setMode(tab, "wysiwyg");
      await settle();
    }
    if (kind === "rebase-error") {
      vi.spyOn(ChangeSet.prototype, "map").mockImplementationOnce(() => { throw new Error("mapping failed"); });
    }
    replacement.open();
    replacement.frame({ type: "hello" });
    replacement.frame(snap(kind === "missing-lineage" ? "hello" : "PhelloA", kind === "missing-lineage" ? 0 : 7));
    await settle();
    expect(editorView(target).state.doc.toString()).toBe("helloAB");
    expect(tab.doc?.firstAttachChoice).toBe(true);
    expect(tab.doc?.choiceReason).toBe(kind === "rebase-error" ? "combine" : "unconfirmed");
    expect(target.textContent).toContain(kind === "rebase-error"
      ? "Automatic syncing could not combine these edits. Your text is still in this tab."
      : "Save confirmation is missing. Your text is still in this tab; automatic saving is paused.");
    expect(target.textContent).not.toContain("Your text differs from the server text.");
    expect(replacement.frames("push")).toHaveLength(0);
    flushPendingBufferWrites();
    const stored = readEditorBuffer(PATH);
    expect(stored?.content).toBe("helloAB");
    localStorage.setItem("chan.docsync", "0");
    const sibling = makeTab();
    sibling.id = "clean-sibling";
    const siblingTarget = document.body.appendChild(document.createElement("div"));
    mounted.push(mount(FileEditorTab, { target: siblingTarget, props: { tab: sibling, active: true, focused: false } }));
    await settle();
    expect(readEditorBuffer(PATH)?.content, "a clean sibling cannot clear held work").toBe("helloAB");

    // The persisted bytes are unchanged; only the page identity differs on
    // the next load, as in the ordinary editor recovery tests.
    for (const app of mounted.splice(0)) unmount(app);
    resetDocSyncForTests();
    localStorage.setItem(bufferKey(PATH), JSON.stringify({ ...stored, sessionId: "previous-page" }));
    localStorage.setItem("chan.docsync", "0");
    const fresh = makeTab();
    fresh.saved = "PhelloA";
    fresh.content = "PhelloA";
    layout.nodes = { [PANE_A]: { kind: "leaf", id: PANE_A, tabs: [fresh], activeTabId: fresh.id } };
    const current = (layout.nodes[PANE_A] as LeafNode).tabs[0] as FileTab;
    const next = document.body.appendChild(document.createElement("div"));
    mounted.push(mount(FileEditorTab, { target: next, props: { tab: current, active: true, focused: false } }));
    await settle();
    const restore = next.querySelector<HTMLButtonElement>(".recovery-banner-restore");
    expect(restore).not.toBeNull();
    restore!.click();
    await settle();
    expect(editorView(next).state.doc.toString()).toBe("helloAB");
  });

  test("toggling source -> wysiwyg -> source during the hold mints a fresh extension bundle per mode and preserves remote snapshot text with no push", async () => {
    const { tab, target, s0 } = await mountAttachedTab("source");
    const session = docSessionFor(tab.id)!;
    const extSpy = vi.spyOn(session, "extension");
    const replacement = triggerHardResync(s0);

    setMode(tab, "wysiwyg");
    await settle();
    expect(extSpy, "mode toggle must mint a fresh collab compartment bundle").toHaveBeenCalledTimes(1);
    setMode(tab, "source");
    await settle();
    expect(extSpy).toHaveBeenCalledTimes(2);

    replacement.open();
    replacement.frame({ type: "hello" });
    replacement.frame(snap("Phello", 7));
    await settle();

    expect(extSpy, "snapshot adoption must not mint extra extension bundles").toHaveBeenCalledTimes(2);
    expect(editorView(target).state.doc.toString()).toBe("Phello");
    expect(tab.saved).toBe("Phello");
    expect(replacement.frames("push")).toHaveLength(0);
  });

  test("toggling source -> wysiwyg during the hold after typing, then a snapshot with other text: the local edit is kept and the session asks", async () => {
    const { tab, target, s0 } = await mountAttachedTab("source");
    const replacement = triggerHardResync(s0);

    typeAtEnd(editorView(target), "X");
    await settle();
    setMode(tab, "wysiwyg");
    await settle();

    replacement.open();
    replacement.frame({ type: "hello" });
    await settle();
    expect(replacement.frames("push")).toHaveLength(0);

    // The snapshot's text is not the shadow's: X is not mapped over the
    // change, the tab keeps it and the session asks.
    replacement.frame(snap("Phello", 7));
    await settle();
    expect({ pushes: replacement.frames("push").length, editor: editorView(target).state.doc.toString(), saved: tab.saved,
      choice: tab.doc?.firstAttachChoice === true, reason: tab.doc?.choiceReason ?? null })
      .toEqual({ pushes: 0, editor: "helloX", saved: "hello", choice: true, reason: "combine" });
  });

  test("typing after toggling source -> wysiwyg during the hold, then a snapshot with other text: the local edit is kept and the session asks", async () => {
    const { tab, target, s0 } = await mountAttachedTab("source");
    const replacement = triggerHardResync(s0);

    setMode(tab, "wysiwyg");
    await settle();

    replacement.open();
    replacement.frame({ type: "hello" });
    typeAtEnd(editorView(target), "X");
    await settle();
    expect(replacement.frames("push")).toHaveLength(0);

    // The snapshot's text is not the shadow's: X is not mapped over the
    // change, the tab keeps it and the session asks.
    replacement.frame(snap("Phello", 7));
    await settle();
    expect({ pushes: replacement.frames("push").length, editor: editorView(target).state.doc.toString(), saved: tab.saved,
      choice: tab.doc?.firstAttachChoice === true, reason: tab.doc?.choiceReason ?? null })
      .toEqual({ pushes: 0, editor: "helloX", saved: "hello", choice: true, reason: "combine" });
  });

  test("moving FileEditorTab to another pane within release linger during the hold, then a snapshot with other text: the local edit is kept and the session asks", async () => {
    const { tab, target, app, s0 } = await mountAttachedTab("source");
    const replacement = triggerHardResync(s0);

    typeAtEnd(editorView(target), "X");
    await settle();

    // Unmount from pane A and mount the same tab in pane B inside the linger window.
    unmount(app);
    mounted.splice(mounted.indexOf(app), 1);
    target.remove();
    layout.nodes = { [PANE_B]: { kind: "leaf", id: PANE_B, tabs: [tab], activeTabId: tab.id } };
    layout.rootId = PANE_B;
    layout.activePaneId = PANE_B;
    const movedTab = (layout.nodes[PANE_B] as LeafNode).tabs[0] as FileTab;
    const targetB = document.body.appendChild(document.createElement("div"));
    mounted.push(mount(FileEditorTab, { target: targetB, props: { tab: movedTab, active: true, focused: false } }));
    await settle();

    replacement.open();
    replacement.frame({ type: "hello" });
    await settle();
    expect(replacement.frames("push")).toHaveLength(0);

    // The snapshot's text is not the shadow's: X is not mapped over the
    // change, the tab keeps it and the session asks.
    replacement.frame(snap("Phello", 7));
    await settle();
    expect({ pushes: replacement.frames("push").length, editor: editorView(targetB).state.doc.toString(), saved: movedTab.saved,
      choice: movedTab.doc?.firstAttachChoice === true, reason: movedTab.doc?.choiceReason ?? null })
      .toEqual({ pushes: 0, editor: "helloX", saved: "hello", choice: true, reason: "combine" });
  });
});

function applyPushes(base: string, pushes: Record<string, unknown>[]): string {
  let doc = Text.of(base.split("\n"));
  for (const push of pushes) {
    for (const u of push.updates as { changes: unknown }[]) doc = ChangeSet.fromJSON(u.changes).apply(doc);
  }
  return doc.toString();
}

describe("settlement recovery in FileEditorTab", () => {
  test("a source -> wysiwyg toggle with a push in flight: the answered push leaves the new editor live", async () => {
    const { tab, target, s0 } = await mountAttachedTab("source");
    typeAtEnd(editorView(target), "A");
    await settle();
    expect(s0.frames("push")).toHaveLength(1);
    setMode(tab, "wysiwyg");
    await settle();
    expect(docSockets).toHaveLength(1);
    await ackLastPush(s0, 0);
    // A peer prepends "P" at version 1; the authority is now "PhelloA".
    s0.frame({ type: "updates", version: 1, updates: [{ clientID: "peer-1", changes: ChangeSet.of({ from: 0, insert: "P" }, 6).toJSON() }] });
    await settle();
    const shown = editorView(target).state.doc.toString();
    const stateAfterPeer = tab.doc?.state;
    typeAtEnd(editorView(target), "B");
    await settle();
    const pushes = s0.frames("push");
    expect({ shown, stateAfterPeer, pushes: pushes.length, lastVersion: pushes.at(-1)!.version,
      authority: applyPushes("PhelloA", pushes.slice(1)), editor: editorView(target).state.doc.toString(), sockets: docSockets.length }).toEqual(
      { shown: "PhelloA", stateAfterPeer: "attached", pushes: 2, lastVersion: 2, authority: "PhelloAB", editor: "PhelloAB", sockets: 1 });
  });

  test("a switch to wysiwyg with nothing on the wire, and another writer's edit arriving before the new editor binds: the tab keeps naming the text that edit came after, and the session asks which text to keep, sending nothing", async () => {
    const { tab, target, s0 } = await mountAttachedTab("source");
    setMode(tab, "wysiwyg");
    flushSync();
    s0.frame({ type: "updates", version: 0,
      updates: [{ clientID: "peer-1", changes: ChangeSet.of({ from: 5, to: 5, insert: "!" }, 5).toJSON() }] });
    await settle();
    expect({ editor: editorView(target).state.doc.toString(), choice: tab.doc?.firstAttachChoice === true,
      reason: tab.doc?.choiceReason ?? null, pushes: s0.frames("push").length, saved: tab.saved,
      version: tab.authorityVersion ?? null }).toEqual({
      editor: "hello", choice: true, reason: "combine", pushes: 0, saved: "hello", version: 0,
    });
  });

  test("a source to wysiwyg toggle with nothing in flight keeps the editor live", async () => {
    const { tab, target, s0 } = await mountAttachedTab("source");
    typeAtEnd(editorView(target), "A");
    await settle();
    await ackLastPush(s0, 0);
    setMode(tab, "wysiwyg");
    await settle();
    s0.frame({ type: "updates", version: 1, updates: [{ clientID: "peer-1", changes: ChangeSet.of({ from: 0, insert: "P" }, 6).toJSON() }] });
    await settle();
    const shown = editorView(target).state.doc.toString();
    typeAtEnd(editorView(target), "B");
    await settle();
    const pushes = s0.frames("push");
    expect({ shown, pushes: pushes.length, lastVersion: pushes.at(-1)!.version, authority: applyPushes("PhelloA", pushes.slice(1)) }).toEqual(
      { shown: "PhelloA", pushes: 2, lastVersion: 2, authority: "PhelloAB" });
  });
});

describe("a mounted tab that stops being eligible for its session", () => {
  test("a switch to a mode with no live session while a save waits: the session is released at once and the save is written then, not after the remount linger", async () => {
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2000000000" });
    const { tab, target, s0 } = await mountAttachedTab("source", {
      path: "notes/data.json", fileKind: "text", content: '{"a":1}', saved: '{"a":1}',
    });
    typeAtEnd(editorView(target), " ");
    await settle();
    expect(s0.frames("push")).toHaveLength(1);
    // The server takes the edit and has not written it: the save waits.
    await ackLastPush(s0, 0);
    let done = false;
    const saving = saveTab(tab).then(() => { done = true; });
    await settle(2);
    const waiting = !done;

    setMode(tab, "pretty");
    await settle(2);
    expect({ waiting, done, session: docSessionFor(tab.id) !== undefined, mirror: tab.doc ?? null,
      writes: write.mock.calls.map((call) => call[1]) }).toEqual({
      waiting: true, done: true, session: false, mirror: null, writes: ['{"a":1} '],
    });
    await saving;
  });

  test("a switch to a mode with no live session over a save held for a write error: the tab stays unsaved with its reason and its recovery copy, and the close's save writes it", async () => {
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2000000000" });
    const { tab, target, s0 } = await mountAttachedTab("source", {
      path: "notes/data.json", fileKind: "text", content: '{"a":1}', saved: '{"a":1}',
    });
    typeAtEnd(editorView(target), " ");
    await settle();
    await ackLastPush(s0, 0);
    // The server took the edit and cannot write it.
    const saving = saveTab(tab);
    await settle(2);
    s0.frame({ type: "flush", dirty: true, error: "disk full" });
    await saving;
    await settle();
    const seen = () => {
      flushPendingBufferWrites();
      return { unsaved: isDirty(tab), toolbar: target.querySelector(".editor-toolbar .error")?.textContent?.trim() ?? null,
        recovery: readEditorBuffer("notes/data.json")?.content ?? null };
    };
    const held = { unsaved: true, toolbar: "Not saved to disk: the server could not write it (disk full)", recovery: '{"a":1} ' };
    expect(seen()).toEqual(held);

    setMode(tab, "pretty");
    await settle();
    expect({ session: docSessionFor(tab.id) !== undefined, writes: write.mock.calls.length, ...seen() }).toEqual({
      session: false, writes: 0, ...held,
    });

    await closeTab(PANE_A, tab.id);
    expect({ writes: write.mock.calls.map((call) => call[1]), open: (layout.nodes[PANE_A] as LeafNode).tabs.length }).toEqual({
      writes: ['{"a":1} '], open: 0,
    });
  });
});

describe("a tab that takes the disk's text through a conflict's resolution", () => {
  test("on an attached tab the answer replaces the editor's text without becoming an edit to send, and the session takes a snapshot again", async () => {
    const { tab, target, s0 } = await mountAttachedTab();
    vi.spyOn(api, "resolveSessionConflict").mockResolvedValue({
      path: PATH, content: "disk text", mtime: 3, mtime_ns: "3000000000", authority_version: 1, writable: true,
    });
    await forceReloadFromDisk(tab.id);
    await settle();
    expect({ editor: editorView(target).state.doc.toString(), sent: s0.frames("push").length, dials: docSockets.length }).toEqual({
      editor: "disk text", sent: 0, dials: 2,
    });
    const s1 = docSockets[1]!;
    expect(s1.url).not.toContain("version=");
    s1.open();
    s1.frame({ type: "hello" });
    // A peer edited the document before this snapshot was sent. The tab
    // holds nothing of its own, so it takes the server's text as it is.
    s1.frame(snap("disk text, and a peer's", 2));
    await settle();
    const taken = { editor: editorView(target).state.doc.toString(), saved: tab.saved, sent: s1.frames("push").length };
    typeAtEnd(editorView(target), "!");
    await settle();
    const pushes = s1.frames("push");
    expect({ state: tab.doc?.state, taken, old: s0.frames("push").length, pushes: pushes.length,
      server: applyPushes("disk text, and a peer's", pushes) }).toEqual({
      state: "attached", taken: { editor: "disk text, and a peer's", saved: "disk text, and a peer's", sent: 0 },
      old: 0, pushes: 1, server: "disk text, and a peer's!",
    });
  });

  test("on an attached tab an answer with a file another program put at the path, heard before the server's word that the session's file is gone: the tab takes the file, and its editor takes a session again at once, which attaches with nothing sent or asked", async () => {
    const { tab, target, s0 } = await mountAttachedTab();
    // Y is taken by the server and not written, and another program deletes
    // the file, which the server holds as a disk conflict.
    typeAtEnd(editorView(target), "Y");
    await settle();
    await ackLastPush(s0, 0);
    s0.frame({ type: "conflict", active: true });
    await settle();
    expect(tab.diskConflicted).toBe(true);
    // The reload finds the file gone and lets go of Y; the route then reads
    // the file another program put at the path since, which no session holds.
    vi.spyOn(api, "resolveSessionConflict").mockResolvedValue({
      path: PATH, content: "theirs", mtime: 3, mtime_ns: "3000000000", disk_conflicted: false, writable: true,
    });
    const reloading = forceReloadFromDisk(tab.id);
    await vi.waitFor(() => expect(confirmState.open).toBe(true));
    resolveConfirm(true);
    await reloading;
    // What the server said on the socket before its answer reaches the page
    // after it.
    s0.letGoOfFile();
    await settle();
    const took = { session: docSessionFor(tab.id) !== undefined, dials: docSockets.length,
      editor: editorView(target).state.doc.toString(), missing: tab.fileMissing !== null, mtime: tab.savedMtimeNs ?? null };
    const s1 = docSockets.at(-1)!;
    s1.open();
    s1.frame({ type: "hello" });
    s1.frame({ ...snap("theirs", 0), mtime_ns: "3000000000" });
    await settle();

    expect({ took, state: tab.doc?.state, choice: tab.doc?.firstAttachChoice === true,
      editor: editorView(target).state.doc.toString(), sent: s1.frames("push").length, unsaved: isDirty(tab) }).toEqual({
      took: { session: true, dials: 2, editor: "theirs", missing: false, mtime: "3000000000" },
      state: "attached", choice: false, editor: "theirs", sent: 0, unsaved: false,
    });
  });
});

describe("a tab that keeps the server's text through a disk conflict's resolution", () => {
  test("Overwrite disk leaves an attached editor's unconfirmed edit in place, and the edit reaches the server once", async () => {
    const { tab, target, s0 } = await mountAttachedTab();
    typeAtEnd(editorView(target), "Y");
    await settle();
    expect(s0.frames("push"), "Y is on its way and not answered").toHaveLength(1);
    s0.frame({ type: "conflict", active: true });
    await settle();
    expect(tab.diskConflicted).toBe(true);
    // The server writes its own text over the file, which lacks the edit
    // still on its way, and answers with that text.
    vi.spyOn(api, "resolveSessionConflict").mockResolvedValue({
      path: PATH, content: "hello", mtime: 2, mtime_ns: "2000000000", authority_version: 0, disk_conflicted: false, writable: true,
    });
    const overwriting = overwriteDiskConflict(tab.id);
    await vi.waitFor(() => expect(confirmState.open).toBe(true));
    resolveConfirm(true);
    await overwriting;
    // The server's frames for the overwrite: the conflict ends, the flush,
    // and a snapshot at its version, on the socket Y is still on its way on.
    s0.frame({ type: "conflict", active: false });
    s0.frame({ type: "flush", dirty: false, mtime_ns: "2000000000" });
    s0.frame({ ...snap("hello", 0), mtime_ns: "2000000000" });
    await settle();
    const during = { editor: editorView(target).state.doc.toString(), content: tab.content };
    await ackLastPush(s0, 0);
    await settle();

    const pushes = s0.frames("push");
    expect({ during, editor: editorView(target).state.doc.toString(), pushes: pushes.length,
      server: applyPushes("hello", pushes), conflicted: tab.diskConflicted }).toEqual({
      during: { editor: "helloY", content: "helloY" }, editor: "helloY", pushes: 1, server: "helloY", conflicted: false,
    });
  });
});

describe("a tab that carries the unsaved mark of a session that ended, taken by a new session", () => {
  const WRITE_ERROR = "the server could not write it (disk full)";
  const RENAMED = "notes/renamed.md";
  const DATA = { path: "notes/data.json", fileKind: "text", content: '{"a":1}', saved: '{"a":1}' } as const;

  function drop(sock: FakeDocSocket): void {
    sock.readyState = 3;
    sock.onclose?.();
  }

  /// `typed` taken by the server, which cannot write it, and a save held for
  /// that: the tab reads unsaved with its buffer equal to its saved text,
  /// and the file lacks the text.
  async function heldOnWriteError(over: Partial<FileTab> = {}, typed = "Y") {
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2000000000" });
    const m = await mountAttachedTab("source", over);
    typeAtEnd(editorView(m.target), typed);
    await settle();
    await ackLastPush(m.s0, 0);
    const saving = saveTab(m.tab);
    await settle(2);
    m.s0.frame({ type: "flush", dirty: true, error: "disk full" });
    await saving;
    await settle();
    expect({ unsaved: isDirty(m.tab), line: m.tab.saveError ?? null, equal: m.tab.saved === m.tab.content })
      .toEqual({ unsaved: true, line: WRITE_ERROR, equal: true });
    return { ...m, write };
  }

  /// `typed` taken by the server, then the channel lost past the reconnect
  /// grace, so a save is held at once and says it is reconnecting: the
  /// server holds the text unwritten as far as the page has heard.
  async function heldPastGrace(over: Partial<FileTab> = {}, typed = "Y") {
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2000000000" });
    const m = await mountAttachedTab("source", over);
    typeAtEnd(editorView(m.target), typed);
    await settle();
    await ackLastPush(m.s0, 0);
    drop(m.s0);
    await new Promise((r) => setTimeout(r, 600));
    drop(docSockets.at(-1)!);
    await new Promise((r) => setTimeout(r, 1100));
    drop(docSockets.at(-1)!);
    expect(m.tab.doc?.state).toBe("degraded");
    await saveTab(m.tab);
    expect({ unsaved: isDirty(m.tab), line: m.tab.saveError ?? null, equal: m.tab.saved === m.tab.content })
      .toEqual({ unsaved: true, line: DOC_SAVE_SENTENCES.disconnected, equal: true });
    return { ...m, write };
  }

  /// What the person has of the tab: the editor's text, whether the tab
  /// reads unsaved and by what, a choice and its wording, the recovery copy.
  function seen(tab: FileTab, target: HTMLElement) {
    flushPendingBufferWrites();
    return {
      editor: editorView(target).state.doc.toString(), unsaved: isDirty(tab), mark: tab.unresolvedLiveSave === true,
      choice: tab.doc?.firstAttachChoice === true, reason: tab.doc?.choiceReason ?? null,
      recovery: readEditorBuffer(tab.path)?.content ?? null,
    };
  }

  /// The new session's socket is upgraded, greeted and sent its snapshot.
  async function answer(sock: FakeDocSocket, doc: string, version = 0, dirty = false): Promise<void> {
    sock.open();
    sock.frame({ type: "hello" });
    sock.frame({ ...snap(doc, version), dirty });
    await settle();
  }

  test("a rename of the mounted tab: the new path's session meets the file without the held text and asks, keeping the tab's text, and Overwrite saves it", async () => {
    const { tab, target, write } = await heldOnWriteError();
    rekeyTabsForRename(PATH, RENAMED);
    await settle();
    expect({ path: tab.path, sockets: docSockets.length, mark: tab.unresolvedLiveSave }).toEqual({ path: RENAMED, sockets: 2, mark: true });
    const s1 = docSockets[1]!;
    // The move took the file as the disk held it, without Y.
    await answer(s1, "hello");
    expect(seen(tab, target)).toEqual({
      editor: "helloY", unsaved: true, mark: true, choice: true, reason: "unconfirmed", recovery: "helloY",
    });
    expect({ writes: write.mock.calls.length, pushes: s1.frames("push").length }).toEqual({ writes: 0, pushes: 0 });
    // The person keeps the tab's text: it reaches the server once, and the
    // server's flush saves it.
    expect(docSessionFor(tab.id)!.chooseFirstAttach("overwrite")).toBe(true);
    await settle();
    await ackLastPush(s1, 0);
    s1.frame({ type: "flush", dirty: false, mtime_ns: "3000000000" });
    await settle();
    expect({ server: applyPushes("hello", s1.frames("push")), writes: write.mock.calls.length, line: tab.saveError ?? null,
      ...seen(tab, target) }).toEqual({
      server: "helloY", writes: 0, line: null,
      editor: "helloY", unsaved: false, mark: false, choice: false, reason: null, recovery: null,
    });
  });

  test("a close without saving and a reopen: the reopened tab's session meets the file without the held text and asks", async () => {
    const { tab, target, app, s0, write } = await heldOnWriteError();
    const closing = closeTab(PANE_A, tab.id);
    await settle(2);
    // The close's save is held for the same reason, so the close asks.
    s0.frame({ type: "flush", dirty: true, error: "disk full" });
    await settle();
    expect(confirmState.open).toBe(true);
    resolveConfirm(true);
    await closing;
    unmount(app);
    mounted.splice(mounted.indexOf(app), 1);
    target.remove();
    await settle();
    expect(reopenClosedTab()).toBe(true);
    const reopened = liveFileTabById(tab.id)!;
    expect({ content: reopened.content, saved: reopened.saved, mark: reopened.unresolvedLiveSave }).toEqual({
      content: "helloY", saved: "helloY", mark: true,
    });
    const next = document.body.appendChild(document.createElement("div"));
    mounted.push(mount(FileEditorTab, { target: next, props: { tab: reopened, active: true, focused: false } }));
    await settle();
    const s1 = docSockets.at(-1)!;
    expect(s1).not.toBe(s0);
    // The server never wrote Y, and lost it since: it holds the file's text.
    await answer(s1, "hello");
    expect(seen(reopened, next)).toEqual({
      editor: "helloY", unsaved: true, mark: true, choice: true, reason: "unconfirmed", recovery: "helloY",
    });
    expect(write).not.toHaveBeenCalled();
  });

  test("a mode switch away and back: the new session meets the file without the held text and asks, and a switch away again leaves the mark with its sentence", async () => {
    const { tab, target, write } = await heldOnWriteError(DATA, " ");
    setMode(tab, "pretty");
    await settle();
    expect({ session: docSessionFor(tab.id) !== undefined, mark: tab.unresolvedLiveSave }).toEqual({ session: false, mark: true });
    setMode(tab, "source");
    await settle();
    // A server restarted from the disk holds the file's text.
    await answer(docSockets.at(-1)!, '{"a":1}');
    expect(seen(tab, target)).toEqual({
      editor: '{"a":1} ', unsaved: true, mark: true, choice: true, reason: "unconfirmed", recovery: '{"a":1} ',
    });
    // The person has not chosen when the session goes.
    setMode(tab, "pretty");
    await settle();
    flushPendingBufferWrites();
    expect({ session: docSessionFor(tab.id) !== undefined, unsaved: isDirty(tab), mark: tab.unresolvedLiveSave,
      line: tab.saveError ?? null, content: tab.content, recovery: readEditorBuffer(tab.path)?.content ?? null,
      writes: write.mock.calls.length }).toEqual({
      session: false, unsaved: true, mark: true, line: DOC_SAVE_SENTENCES.stoppedUnwritten, content: '{"a":1} ',
      recovery: '{"a":1} ', writes: 0,
    });
  });

  test.each([
    ["a write error", heldOnWriteError],
    ["a server it could not reach", heldPastGrace],
  ] as const)("a session that ends before it has judged leaves the mark as it found it: held for %s, a save held on the new session, then the attach refused for good, and the close's save writes the text", async (_why, held) => {
    const { tab, write } = await held(DATA, " ");
    setMode(tab, "pretty");
    await settle();
    setMode(tab, "source");
    await settle();
    const s1 = docSockets.at(-1)!;
    s1.open();
    s1.frame({ type: "hello" });
    // A save on the new session, held at its quiet window: its first
    // snapshot has not come.
    const saving = saveTab(tab);
    await new Promise((r) => setTimeout(r, DOC_FLUSH_TIMEOUT_MS + 100));
    await saving;
    expect({ unsaved: isDirty(tab), mark: tab.unresolvedLiveSave, writes: write.mock.calls.length }).toEqual({
      unsaved: true, mark: true, writes: 0,
    });
    s1.frame({ type: "error", reason: "attach-failed", message: "not found" });
    await settle();
    flushPendingBufferWrites();
    expect({ owns: docSessionFor(tab.id)?.ownsSaves() ?? false, unsaved: isDirty(tab), mark: tab.unresolvedLiveSave,
      line: tab.saveError ?? null, recovery: readEditorBuffer(tab.path)?.content ?? null }).toEqual({
      owns: false, unsaved: true, mark: true, line: DOC_SAVE_SENTENCES.stoppedUnwritten, recovery: '{"a":1} ',
    });
    await closeTab(PANE_A, tab.id);
    expect({ asked: confirmState.open, writes: write.mock.calls.map((call) => call[1]),
      open: (layout.nodes[PANE_A] as LeafNode).tabs.length }).toEqual({ asked: false, writes: ['{"a":1} '], open: 0 });
  });

  test("a session that stops for good with the question open leaves the mark with its sentence", async () => {
    const { tab, target } = await heldOnWriteError();
    rekeyTabsForRename(PATH, RENAMED);
    await settle();
    const s1 = docSockets[1]!;
    await answer(s1, "hello");
    expect(seen(tab, target).choice).toBe(true);
    s1.frame({ type: "closed", reason: "shutdown" });
    await settle();
    expect({ owns: docSessionFor(tab.id)?.ownsSaves() ?? false, choice: tab.doc?.firstAttachChoice === true,
      unsaved: isDirty(tab), mark: tab.unresolvedLiveSave, line: tab.saveError ?? null, content: tab.content }).toEqual({
      owns: false, choice: false, unsaved: true, mark: true, line: DOC_SAVE_SENTENCES.stoppedUnwritten, content: "helloY",
    });
  });

  test("a remount after the linger: the next session meets the file without the held text and asks", async () => {
    const { tab, target, app, write } = await heldOnWriteError();
    unmount(app);
    mounted.splice(mounted.indexOf(app), 1);
    target.remove();
    // Past the linger: the session ends, and the tab keeps the mark.
    await new Promise((r) => setTimeout(r, 400));
    expect({ session: docSessionFor(tab.id) !== undefined, mark: tab.unresolvedLiveSave }).toEqual({ session: false, mark: true });
    layout.nodes = { [PANE_B]: { kind: "leaf", id: PANE_B, tabs: [tab], activeTabId: tab.id } };
    layout.rootId = PANE_B;
    layout.activePaneId = PANE_B;
    const moved = (layout.nodes[PANE_B] as LeafNode).tabs[0] as FileTab;
    const targetB = document.body.appendChild(document.createElement("div"));
    mounted.push(mount(FileEditorTab, { target: targetB, props: { tab: moved, active: true, focused: false } }));
    await settle();
    await answer(docSockets.at(-1)!, "hello");
    expect(seen(moved, targetB)).toEqual({
      editor: "helloY", unsaved: true, mark: true, choice: true, reason: "unconfirmed", recovery: "helloY",
    });
    expect(write).not.toHaveBeenCalled();
  });

  test.each([
    ["has written it", false],
    ["still holds it unwritten", true],
  ] as const)("a rename over a server that %s: no question, the text is the server's, and the held save ends when the server says it is written", async (_how, dirty) => {
    const { tab, target, write } = await heldOnWriteError();
    rekeyTabsForRename(PATH, RENAMED);
    await settle();
    const s1 = docSockets[1]!;
    await answer(s1, "helloY", 1, dirty);
    const answered = { ...seen(tab, target), pushes: s1.frames("push").length };
    if (dirty) {
      // Nothing has said the text is written yet.
      expect(answered).toEqual({
        editor: "helloY", unsaved: true, mark: true, choice: false, reason: null, recovery: "helloY", pushes: 0,
      });
      s1.frame({ type: "flush", dirty: false, mtime_ns: "3000000000" });
      await settle();
    } else {
      expect(answered).toEqual({
        editor: "helloY", unsaved: false, mark: false, choice: false, reason: null, recovery: null, pushes: 0,
      });
    }
    expect({ ...seen(tab, target), line: tab.saveError ?? null, writes: write.mock.calls.length }).toEqual({
      editor: "helloY", unsaved: false, mark: false, choice: false, reason: null, recovery: null, line: null, writes: 0,
    });
    // The ended session's write error is not this server's: typing does not
    // bring it back to the save line.
    typeAtEnd(editorView(target), "!");
    await settle();
    expect({ unsaved: isDirty(tab), line: tab.saveError ?? null }).toEqual({ unsaved: true, line: null });
  });

  test("a mode switch away and back over a server that still holds the text: what was typed since is sent once, and the held save ends at the server's flush", async () => {
    const { tab, target, write } = await heldOnWriteError(DATA, " ");
    setMode(tab, "pretty");
    await settle();
    setMode(tab, "source");
    await settle();
    typeAtEnd(editorView(target), "Z");
    await settle();
    const s1 = docSockets.at(-1)!;
    await answer(s1, '{"a":1} ', 1, true);
    const pushes = s1.frames("push");
    expect({ ...seen(tab, target), pushes: pushes.length, server: applyPushes('{"a":1} ', pushes) }).toEqual({
      editor: '{"a":1} Z', unsaved: true, mark: true, choice: false, reason: null, recovery: '{"a":1} Z',
      pushes: 1, server: '{"a":1} Z',
    });
    await ackLastPush(s1, 1);
    expect({ unsaved: isDirty(tab), mark: tab.unresolvedLiveSave }).toEqual({ unsaved: true, mark: true });
    s1.frame({ type: "flush", dirty: false, mtime_ns: "3000000000" });
    await settle();
    expect({ ...seen(tab, target), line: tab.saveError ?? null, writes: write.mock.calls.length }).toEqual({
      editor: '{"a":1} Z', unsaved: false, mark: false, choice: false, reason: null, recovery: null, line: null, writes: 0,
    });
  });

  // A sentence about the live channel is never left on a tab with no session.
  test.each([
    ["a save whose text is not known written", "save"],
    ["a push that got no answer", "push"],
  ] as const)("a new session released before its first snapshot over the mark of %s leaves the sentence the mark is read by", async (_mark, kind) => {
    let tab: FileTab;
    let expected: string;
    if (kind === "save") {
      ({ tab } = await heldPastGrace(DATA, " "));
      expected = DOC_SAVE_SENTENCES.stoppedUnwritten;
    } else {
      vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2000000000" });
      const m = await mountAttachedTab("source", DATA);
      typeAtEnd(editorView(m.target), " ");
      await settle();
      // The push is on its way and gets no answer.
      expect(m.s0.frames("push")).toHaveLength(1);
      tab = m.tab;
      expected = DOC_SAVE_SENTENCES.stopped;
    }
    setMode(tab, "pretty");
    await settle();
    const ended = { line: tab.saveError ?? null, push: tab.unresolvedLivePush === true, save: tab.unresolvedLiveSave === true };
    setMode(tab, "source");
    await settle();
    const during = tab.saveError ?? null;
    setMode(tab, "pretty");
    await settle();
    expect({ ended, during, session: docSessionFor(tab.id) !== undefined, line: tab.saveError ?? null }).toEqual({
      ended: { line: expected, push: kind === "push", save: true }, during: DOC_SAVE_SENTENCES.disconnected,
      session: false, line: expected,
    });
  });
});

describe("a session that ends while its push is on the wire, or over a write the server reported it could not make", () => {
  const DATA = { path: "notes/data.json", fileKind: "text", content: '{"a":1}', saved: '{"a":1}' } as const;
  const marks = (tab: FileTab) => ({ push: tab.unresolvedLivePush === true, mark: tab.unresolvedLiveSave === true,
    line: tab.saveError ?? null, unsaved: isDirty(tab) });

  function drop(sock: FakeDocSocket): void {
    sock.readyState = 3;
    sock.onclose?.();
  }

  // The session still holds the tab's saves past the reconnect grace, and
  // the files route would serve its text: the Reload reads the disk through
  // the resolve route, which resets the session over the disk's text.
  test.each([
    ["landed, and the reload moved the server past it", 2, false],
    ["did not land, and the server is still at its base", 0, true],
  ] as const)("Reload from disk over a push lost past the reconnect grace, which %s: the tab takes the disk's text with no mark, the next session asks nothing, and the push stays in doubt only while it can still land", async (_how, version, inDoubt) => {
    const read = vi.spyOn(api, "readStream").mockResolvedValue({ path: PATH, content: "hello", mtime: 3, mtime_ns: "3000000000",
      writable: true } as Awaited<ReturnType<typeof api.readStream>>);
    const resolved = vi.spyOn(api, "resolveSessionConflict").mockResolvedValue({
      path: PATH, content: "hello", mtime: 3, mtime_ns: "3000000000", authority_version: version, writable: true,
    });
    const { tab, target, s0 } = await mountAttachedTab();
    typeAtEnd(editorView(target), "Y");
    await settle();
    expect(s0.frames("push")).toHaveLength(1);
    drop(s0);
    await new Promise((r) => setTimeout(r, 600));
    drop(docSockets.at(-1)!);
    await new Promise((r) => setTimeout(r, 1100));
    drop(docSockets.at(-1)!);
    expect(tab.doc?.state).toBe("degraded");
    const reloading = forceReloadFromDisk(tab.id);
    await settle(2);
    if (confirmState.open) resolveConfirm(true);
    await reloading;
    await settle();
    const reloaded = { content: tab.content, mark: tab.unresolvedLiveSave === true, unsaved: isDirty(tab),
      route: resolved.mock.calls.length, reads: read.mock.calls.length };
    const s1 = docSockets.at(-1)!;
    s1.open();
    s1.frame({ type: "hello" });
    s1.frame(snap("hello", version));
    await settle();
    expect({ reloaded, choice: tab.doc?.firstAttachChoice === true, state: tab.doc?.state, sent: s1.frames("push").length,
      push: tab.unresolvedLivePush === true }).toEqual({
      reloaded: { content: "hello", mark: false, unsaved: false, route: 1, reads: 0 },
      choice: false, state: "attached", sent: 0, push: inDoubt,
    });
  });

  test("a write error the server reports with no save asked for, then a switch to a mode with no live session: the tab stays unsaved, and only an accepted save in the new mode ends the mark", async () => {
    const write = vi.spyOn(api, "write")
      .mockRejectedValueOnce(new ApiError(503, "doc session accepted the write but the disk flush failed; retry"))
      .mockResolvedValue({ mtime: 2, mtime_ns: "2000000000" });
    const { tab, target, s0 } = await mountAttachedTab("source", DATA);
    typeAtEnd(editorView(target), " ");
    await settle();
    await ackLastPush(s0, 0);
    s0.frame({ type: "flush", dirty: true, error: "disk full" });
    await settle();
    const reported = marks(tab);
    setMode(tab, "pretty");
    await settle();
    const released = { session: docSessionFor(tab.id) !== undefined, ...marks(tab) };
    const failed = await saveTab(tab).then(() => null, (e: Error) => e.message);
    const afterFailed = { mark: tab.unresolvedLiveSave === true, unsaved: isDirty(tab) };
    await saveTab(tab);
    const WRITE_ERROR = "the server could not write it (disk full)";
    expect({ reported, released, failed, afterFailed, accepted: marks(tab), writes: write.mock.calls.map((call) => call[1]) }).toEqual({
      reported: { push: false, mark: true, line: WRITE_ERROR, unsaved: true },
      released: { session: false, push: false, mark: true, line: WRITE_ERROR, unsaved: true },
      failed: "doc session accepted the write but the disk flush failed; retry",
      afterFailed: { mark: true, unsaved: true },
      accepted: { push: false, mark: false, line: null, unsaved: false },
      writes: ['{"a":1} ', '{"a":1} '],
    });
  });
});

describe("a push on the wire when its session is released", () => {
  const DATA = { path: "notes/data.json", fileKind: "text", content: '{"a":1}', saved: '{"a":1}' } as const;
  const marks = (tab: FileTab) => ({ push: tab.unresolvedLivePush === true, mark: tab.unresolvedLiveSave === true,
    line: tab.saveError ?? null, unsaved: isDirty(tab) });

  /// The next session's socket is upgraded, greeted and sent its snapshot.
  async function answer(sock: FakeDocSocket, doc: string, version = 0, dirty = false): Promise<void> {
    sock.open();
    sock.frame({ type: "hello" });
    sock.frame({ ...snap(doc, version), dirty });
    await settle();
  }

  /// The space typed and on its way: the server has not answered the push.
  async function pushOnTheWire() {
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2000000000" });
    const m = await mountAttachedTab("source", DATA);
    typeAtEnd(editorView(m.target), " ");
    await settle();
    expect(m.s0.frames("push")).toHaveLength(1);
    return { ...m, write };
  }

  /// The server's end of the socket goes with no further frame.
  function lose(sock: FakeDocSocket): void {
    sock.readyState = 3;
    sock.onclose?.();
  }

  // A file found missing does not end the session at once while its push is
  // in doubt: the `removed` waits for the push's answer, which says whether
  // the push was taken (below). A socket lost before that answer leaves the
  // push unanswered, as the mode switch does.
  test.each([
    ["a switch to a mode with no live session", (tab: FileTab) => setMode(tab, "pretty")],
    ["a file found missing and the socket lost before the push is answered", (_tab: FileTab, s0: FakeDocSocket) => {
      s0.frame({ type: "removed" });
      lose(s0);
    }],
  ] as const)("%s: the socket closes at once and the push stays unanswered, so the tab reads unsaved, its save is held with the sentence that says so and writes nothing, and the push's late answer reaches nobody", async (_how, end) => {
    const { tab, s0, write } = await pushOnTheWire();
    end(tab, s0);
    await settle();
    const released = { session: docSessionFor(tab.id) !== undefined, socket: s0.readyState, ...marks(tab) };
    await ackLastPush(s0, 0);
    await saveTab(tab);
    flushPendingBufferWrites();
    expect({ released, saved: marks(tab), recovery: readEditorBuffer(tab.path)?.content ?? null,
      writes: write.mock.calls.length }).toEqual({
      released: { session: false, socket: 3, push: true, mark: true, line: DOC_SAVE_SENTENCES.stopped, unsaved: true },
      saved: { push: true, mark: true, line: DOC_SAVE_SENTENCES.stopped, unsaved: true },
      recovery: '{"a":1} ', writes: 0,
    });
  });

  /// What the missing-file state shows: its text, whitespace collapsed, and
  /// its buttons.
  function missingState(target: HTMLElement) {
    return {
      text: target.querySelector(".missing-file-state")?.textContent?.replace(/\s+/g, " ").trim() ?? null,
      buttons: [...target.querySelectorAll<HTMLButtonElement>(".missing-actions button")].map((b) => b.textContent?.trim() ?? ""),
    };
  }
  async function clickSaveHere(target: HTMLElement): Promise<void> {
    const button = [...target.querySelectorAll<HTMLButtonElement>(".missing-actions button")]
      .find((b) => b.textContent?.trim() === "Save here");
    if (!button) throw new Error("no Save here button");
    button.click();
    await settle();
  }

  const PUSH_HELD = "The unsaved edits are still in this tab. Save here cannot write them until the file is back at this " +
    `path and live editing has checked whether the last sent edits arrived. ${DOC_SAVE_SENTENCES.stopped}`;
  const HELD_STATE = `File moved or deleted ${DATA.path} ${PUSH_HELD} Save here Find Close`;

  const SAVE_HERE_STATE = `File moved or deleted ${DATA.path} The unsaved edits are still in this tab. Save here writes them to this path again. Save here Find Close`;

  test.each([
    ["removed, then the refusal", ["removed", "error"]],
    ["the refusal alone", ["error"]],
  ] as const)("a file found missing with a push on the wire that the server refuses as removed, %s: nothing is in doubt, the missing state offers Save here, and a click writes the tab's text once, as a file that is not there", async (_heard, frames) => {
    const { tab, target, s0, write } = await pushOnTheWire();
    vi.spyOn(api, "read").mockRejectedValue(new ApiError(404, "not found"));
    const dials = docSockets.length;
    let waiting: boolean | null = null;
    for (const type of frames) {
      if (type === "error") waiting = frames.length > 1 ? tab.fileMissing !== null : null;
      s0.frame(type === "removed" ? { type } : { type, reason: "removed",
        message: "the file is gone; the edit was not applied, and none is until the file is back" });
      await settle();
    }
    // The server closes the socket after its error frame.
    lose(s0);
    await settle();
    const refused = { session: docSessionFor(tab.id) !== undefined, dials: docSockets.length - dials,
      pushes: s0.frames("push").length, ...marks(tab) };
    const shown = missingState(target);
    await clickSaveHere(target);
    const call = write.mock.calls.at(-1);

    expect({ waiting, refused, shown, saved: { missing: tab.fileMissing !== null, body: call?.[1] ?? null, createOnly: call?.[7] ?? false,
      writes: write.mock.calls.length, ...marks(tab) } }).toEqual({
      waiting: frames.length > 1 ? false : null,
      refused: { session: false, dials: 0, pushes: 1, push: false, mark: false, line: null, unsaved: true },
      shown: { text: SAVE_HERE_STATE, buttons: ["Save here", "Find", "Close"] },
      saved: { missing: false, body: '{"a":1} ', createOnly: true, writes: 1, push: false, mark: false, line: null, unsaved: false },
    });
  });

  test("a file found missing with a push on the wire and the socket lost before its answer: the missing state says the edits are kept and why Save here cannot write them yet, and a click writes nothing and says it again", async () => {
    const { tab, target, s0, write } = await pushOnTheWire();
    vi.spyOn(api, "read").mockRejectedValue(new ApiError(404, "not found"));
    s0.frame({ type: "removed" });
    lose(s0);
    await settle();
    const shown = missingState(target);
    await clickSaveHere(target);
    expect({ shown, clicked: { ...missingState(target), writes: write.mock.calls.length, missing: tab.fileMissing !== null,
      ...marks(tab) } }).toEqual({
      shown: { text: HELD_STATE, buttons: ["Save here", "Find", "Close"] },
      clicked: { text: HELD_STATE, buttons: ["Save here", "Find", "Close"], writes: 0, missing: true, push: true, mark: true,
        line: DOC_SAVE_SENTENCES.stopped, unsaved: true },
    });
  });

  test("a push left unanswered by a switch to a mode with no live session, then the file found missing: Save here writes nothing and keeps what the push is judged by, so with the file back a switch to a live mode takes a server that holds the sent text with nothing asked", async () => {
    const { tab, target, s0, write } = await pushOnTheWire();
    const read = vi.spyOn(api, "read").mockRejectedValue(new ApiError(404, "not found"));
    setMode(tab, "pretty");
    await settle();
    // The watcher finds the file gone.
    markTabFileMissing(tab.id);
    await settle();
    const tokens = () => ({ version: tab.authorityVersion ?? null, mtimeNs: tab.savedMtimeNs ?? null });
    const before = tokens();
    await clickSaveHere(target);
    const clicked = { ...missingState(target), writes: write.mock.calls.length, ...tokens() };
    // Another program puts the file back, and Save here finds it there.
    read.mockResolvedValue({ path: DATA.path, content: DATA.content, mtime: 4, mtime_ns: "4000000000",
      writable: true } as Awaited<ReturnType<typeof api.read>>);
    await clickSaveHere(target);
    setMode(tab, "source");
    await settle();
    const s1 = docSockets.at(-1)!;
    expect(s1).not.toBe(s0);
    await answer(s1, '{"a":1} ', 1, true);
    expect({ before, clicked, judged: { missing: tab.fileMissing !== null, choice: tab.doc?.firstAttachChoice === true,
      editor: editorView(target).state.doc.toString(), pushes: s1.frames("push").length, push: tab.unresolvedLivePush === true,
      writes: write.mock.calls.length } }).toEqual({
      before: { version: 0, mtimeNs: "1000000000" },
      clicked: { text: HELD_STATE, buttons: ["Save here", "Find", "Close"], writes: 0, version: 0, mtimeNs: "1000000000" },
      judged: { missing: false, choice: false, editor: '{"a":1} ', pushes: 0, push: false, writes: 0 },
    });
  });

  test.each([
    ["a write error the server reported", (s0: FakeDocSocket) => s0.frame({ type: "flush", dirty: true, error: "disk full" }),
      "Not saved to disk: the server could not write it (disk full)", null],
    ["a disk conflict the server holds", (s0: FakeDocSocket) => s0.frame({ type: "conflict", active: true, disk_mtime_ns: "3000000000" }),
      DOC_SAVE_SENTENCES.diskConflict, DOC_SAVE_SENTENCES.diskConflict],
  ] as const)("%s, a push left unanswered by a switch to a mode with no live session, then the file found missing: the missing state says the push holds Save here until the file is back, with the standing reason under it", async (_how, standing, line, afterClick) => {
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2000000000" });
    vi.spyOn(api, "read").mockRejectedValue(new ApiError(404, "not found"));
    const { tab, target, s0 } = await mountAttachedTab("source", DATA);
    typeAtEnd(editorView(target), " ");
    await settle();
    await ackLastPush(s0, 0);
    standing(s0);
    await settle();
    typeAtEnd(editorView(target), " ");
    await settle();
    expect(s0.frames("push")).toHaveLength(2);
    setMode(tab, "pretty");
    await settle();
    // The watcher finds the file gone.
    markTabFileMissing(tab.id);
    await settle();
    const shown = missingState(target);
    await clickSaveHere(target);
    const reasons = (reason: string | null) => `File moved or deleted ${DATA.path} ${PUSH_HELD}${reason === null ? "" : ` ${reason}`} ` +
      "Save here Find Close";
    expect({ shown, clicked: { ...missingState(target), writes: write.mock.calls.length, push: tab.unresolvedLivePush === true } })
      .toEqual({
        shown: { text: reasons(line), buttons: ["Save here", "Find", "Close"] },
        clicked: { text: reasons(afterClick), buttons: ["Save here", "Find", "Close"], writes: 0, push: true },
      });
  });

  /// Y typed and on its way, the editor remounted by a switch to wysiwyg,
  /// and another writer's "!" heard ahead of Y: the remounted editor waits
  /// for Y's answer with text that descends from Y's base, and the tab, whose
  /// text no editor carries, goes on naming it.
  async function remountedThenOvertaken() {
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2000000000" });
    const m = await mountAttachedTab("source");
    typeAtEnd(editorView(m.target), "Y");
    await settle();
    expect(m.s0.frames("push")).toHaveLength(1);
    setMode(m.tab, "wysiwyg");
    await settle();
    m.s0.frame({ type: "updates", version: 0,
      updates: [{ clientID: "peer-1", changes: ChangeSet.of({ from: 5, to: 5, insert: "!" }, 5).toJSON() }] });
    await settle();
    expect({ editor: editorView(m.target).state.doc.toString(), saved: m.tab.saved, sockets: docSockets.length })
      .toEqual({ editor: "helloY", saved: "hello", sockets: 1 });
    return { ...m, write };
  }

  /// The files route of a server at `version` holding `text`, whose last
  /// write of the file left its time at `mtimeNs`, judged as chan-server
  /// judges a write. A live session (of server object `epoch`, where it names
  /// one) takes a write of the text it holds, and judges any other in order:
  /// refused for another object's id, as missing its precondition where it
  /// names no version, for another version, as missing its precondition where
  /// it names no file time, and for another file time; its answer names the
  /// version and the object. With no session the route writes the file
  /// itself, refused where the time it names is not the file's and taken
  /// where it names none.
  function serverAt(version: number, text: string, live: boolean, mtimeNs = "1000000000", epoch: string | null = null) {
    return async (_path: string, content: string, expectedNs?: string | null, expected?: number | null,
      named?: number | null, _loaded?: string | null, namedEpoch?: string | null) => {
      const refusal = (status = 409) => new ApiError(status, "the file changed", { code: "write_conflict", current_mtime: 2,
        current_mtime_ns: mtimeNs, current_authority_version: live ? version : null, current_authority_epoch: live ? epoch : null,
        disk_conflicted: false });
      const timeDiffers = expectedNs != null ? expectedNs !== mtimeNs
        : expected != null && expected !== Math.floor(Number(mtimeNs) / 1e9);
      const taken = !live || content !== text;
      if (live && content !== text) {
        if (epoch !== null && namedEpoch != null && namedEpoch !== epoch) throw refusal();
        if (named == null) throw refusal(428);
        if (named !== version) throw refusal();
        if (expectedNs == null && expected == null) throw refusal(428);
      }
      if (taken && timeDiffers) throw refusal();
      return { mtime: 3, mtime_ns: "3000000000",
        ...(live ? { authority_version: content === text ? version : version + 1, authority_epoch: epoch } : {}) };
    };
  }

  test("the files route as the mounted tab's model server judges a write, in chan-server's order", async () => {
    const status = async (write: ReturnType<typeof serverAt>, ...args: [string | null, number | null, number | null, string | null]) => {
      try { await write(PATH, "hello!Y", args[0], args[2], args[1], null, args[3]); return 200; } catch (e) {
        return e instanceof ApiError ? e.status : -1;
      }
    };
    const live = serverAt(1, "hello!", true, "2000000000", "object-1");
    const disk = serverAt(1, "hello!", false, "2000000000");
    expect({
      live: {
        equal: await live(PATH, "hello!", null, null, null, null, "object-9").then(() => 200, () => 409),
        otherObject: await status(live, null, null, null, "object-9"),
        noVersion: await status(live, "2000000000", null, null, "object-1"),
        otherVersion: await status(live, null, 0, null, "object-1"),
        noTime: await status(live, null, 1, null, "object-1"),
        otherTime: await status(live, "3000000000", 1, null, "object-1"),
        otherSeconds: await status(live, null, 1, 3, "object-1"),
        seconds: await status(live, null, 1, 2, "object-1"),
        time: await status(live, "2000000000", 1, null, null),
      },
      disk: {
        otherTime: await status(disk, "3000000000", null, null, null),
        otherSeconds: await status(disk, null, null, 3, null),
        seconds: await status(disk, null, null, 2, null),
        none: await status(disk, null, null, null, null),
        equalOtherTime: await disk(PATH, "hello!", "3000000000", null, null, null, null).then(() => 200, () => 409),
      },
    }).toEqual({
      live: { equal: 200, otherObject: 409, noVersion: 428, otherVersion: 409, noTime: 428, otherTime: 409, otherSeconds: 409,
        seconds: 200, time: 200 },
      disk: { otherTime: 409, otherSeconds: 409, seconds: 200, none: 200, equalOtherTime: 409 },
    });
    // A live session's answer names the version the write made and the object
    // that counts it.
    expect(await live(PATH, "hello!Y", "2000000000", null, 1, null, "object-1"))
      .toEqual({ mtime: 3, mtime_ns: "3000000000", authority_version: 2, authority_epoch: "object-1" });
  });

  test("the editor remounted and another writer's edit heard, then the push's stale answer on the live session: the session keeps the remounted editor's text and asks which text to keep, with the push's base named and nothing sent (the control for the end below)", async () => {
    const { tab, target, s0, write } = await remountedThenOvertaken();
    s0.frame({ type: "push-stale", version: 1 });
    await settle();
    expect({ editor: editorView(target).state.doc.toString(), choice: tab.doc?.firstAttachChoice === true,
      reason: tab.doc?.choiceReason ?? null, pushes: s0.frames("push").length, saved: tab.saved,
      version: tab.authorityVersion ?? null, writes: write.mock.calls.length })
      .toEqual({ editor: "helloY", choice: true, reason: "combine", pushes: 1, saved: "hello", version: 0, writes: 0 });
  });

  test("the editor remounted and another writer's edit heard, then a switch to a mode with no live session: the tab names the push's base as the text its own descends from, so the save names that version and meets the other writer's edit as a conflict, both texts kept", async () => {
    const { tab, s0, write } = await remountedThenOvertaken();
    write.mockImplementation(serverAt(1, "hello!", true));
    setMode(tab, "pretty");
    await settle();
    const released = { session: docSessionFor(tab.id) !== undefined, socket: s0.readyState, pushes: s0.frames("push").length,
      content: tab.content, saved: tab.saved, version: tab.authorityVersion ?? null, ...marks(tab) };
    await saveTab(tab);
    expect({ released, writes: write.mock.calls.map((call) => ({ content: call[1], version: call[4] })),
      dialog: conflictDialog.open, saved: marks(tab) }).toEqual({
      released: { session: false, socket: 3, pushes: 1, content: "helloY", saved: "hello", version: 0, push: false, mark: false,
        line: null, unsaved: true },
      writes: [{ content: "helloY", version: 0 }],
      dialog: true,
      saved: { push: false, mark: false, line: null, unsaved: true },
    });
  });

  /// "hello world": the tab deletes "lo w", its editor is remounted by a
  /// switch to wysiwyg, and another writer's delete of "o wo" is heard while
  /// the tab, whose text no editor carries, goes on naming the push's base.
  async function overlapped() {
    const write = vi.spyOn(api, "write").mockImplementation(serverAt(1, "hellrld", true));
    const m = await mountAttachedTab("source", { content: "hello world", saved: "hello world" });
    editorView(m.target).dispatch({ changes: { from: 3, to: 7 } });
    await settle();
    expect(m.s0.frames("push")).toHaveLength(1);
    setMode(m.tab, "wysiwyg");
    await settle();
    m.s0.frame({ type: "updates", version: 0,
      updates: [{ clientID: "peer-1", changes: ChangeSet.of({ from: 4, to: 8 }, 11).toJSON() }] });
    await settle();
    expect({ editor: editorView(m.target).state.doc.toString(), saved: m.tab.saved }).toEqual({ editor: "helorld", saved: "hello world" });
    return { ...m, write };
  }

  test("two deletes that overlap, the editor remounted between them, then a switch to a mode with no live session: the save names the push's base and meets the other writer's edit as a conflict, with the tab's text kept", async () => {
    const { tab, write } = await overlapped();
    setMode(tab, "pretty");
    await settle();
    await saveTab(tab);
    expect({ content: tab.content, writes: write.mock.calls.map((call) => ({ content: call[1], version: call[4] })),
      dialog: conflictDialog.open, unsaved: isDirty(tab) }).toEqual({
      content: "helorld", writes: [{ content: "helorld", version: 0 }], dialog: true, unsaved: true,
    });
  });

  test("two deletes that overlap, the editor remounted between them, then the push's stale answer on the live session: the session asks which text to keep and sends nothing", async () => {
    const { tab, target, s0, write } = await overlapped();
    s0.frame({ type: "push-stale", version: 1 });
    await settle();
    expect({ editor: editorView(target).state.doc.toString(), choice: tab.doc?.firstAttachChoice === true,
      pushes: s0.frames("push").length, writes: write.mock.calls.length })
      .toEqual({ editor: "helorld", choice: true, pushes: 1, writes: 0 });
  });

  test("a switch to wysiwyg with a push on the wire, and another writer's edit, the server's last write and its closed frame arriving before the new editor binds: nothing of the other writer's text enters the editor or its history, and the save meets the conflict", async () => {
    const write = vi.spyOn(api, "write").mockImplementation(serverAt(1, "hello!", false, "2000000000"));
    const { tab, target, s0 } = await mountAttachedTab("source");
    typeAtEnd(editorView(target), "Y");
    await settle();
    expect(s0.frames("push")).toHaveLength(1);
    setMode(tab, "wysiwyg");
    flushSync();
    s0.frame({ type: "updates", version: 0,
      updates: [{ clientID: "peer-1", changes: ChangeSet.of({ from: 5, to: 5, insert: "!" }, 5).toJSON() }] });
    s0.frame({ type: "flush", dirty: false, mtime_ns: "2000000000" });
    s0.frame({ type: "closed", reason: "shutdown" });
    await settle();
    const view = editorView(target);
    const shown = view.state.doc.toString();
    undo(view);
    const undone = view.state.doc.toString();
    await saveTab(tab);
    expect({ shown, undone, writes: write.mock.calls.map((call) => ({ content: call[1], version: call[4], token: call[2] })),
      dialog: conflictDialog.open }).toEqual({
      shown: "helloY", undone: "helloY", writes: [{ content: "helloY", version: 0, token: "1000000000" }], dialog: true,
    });
  });

  test("a switch to a mode with no live session after the server wrote the document unheard: the files route's save names the file time before that write and meets the conflict, with the tab's text kept", async () => {
    // The server holds Y at version 1 and wrote it at 2000000000, which the
    // page did not hear: its socket was lost first.
    const write = vi.spyOn(api, "write").mockImplementation(serverAt(1, "helloY", true, "2000000000"));
    const { tab, target, s0 } = await mountAttachedTab("source");
    typeAtEnd(editorView(target), "Y");
    await settle();
    await ackLastPush(s0, 0);
    s0.readyState = 3;
    s0.onclose?.();
    typeAtEnd(editorView(target), "Z");
    await settle();
    setMode(tab, "pretty");
    await settle();
    await saveTab(tab);
    expect({ writes: write.mock.calls.map((call) => ({ content: call[1], version: call[4], token: call[2] })),
      dialog: conflictDialog.open, content: tab.content, unsaved: isDirty(tab) }).toEqual({
      writes: [{ content: "helloYZ", version: 1, token: "1000000000" }], dialog: true, content: "helloYZ", unsaved: true,
    });
  });

  /// The space typed and on its way, and then a file found missing, after
  /// `heard` reached the page: the server's answer to that push, as it is
  /// when the session ends. The server writes what it holds before it finds
  /// the file gone, since a session that still held unwritten text would
  /// answer the removal with a disk conflict and send no `removed` frame.
  async function missingAfter(heard: (s0: FakeDocSocket, push: Record<string, unknown>) => void) {
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2000000000" });
    vi.spyOn(api, "read").mockRejectedValue(new ApiError(404, "not found"));
    const { tab, target, s0 } = await mountAttachedTab();
    const view = editorView(target);
    typeAtEnd(view, "Y");
    await settle();
    heard(s0, s0.frames("push").at(-1)!);
    await settle();
    const typed = view.state.doc.toString();
    s0.frame({ type: "flush", dirty: false, mtime_ns: "2000000000" });
    await settle();
    s0.frame({ type: "removed" });
    await settle();
    const ended = { missing: tab.fileMissing !== null, session: docSessionFor(tab.id) !== undefined, ...marks(tab) };
    return { tab, target, write, typed, ended };
  }

  test("another writer's edit heard before a file found missing: the push can no longer land, so nothing holds the save, and Save here writes the tab's text once", async () => {
    const { tab, target, write, typed, ended } = await missingAfter((s0) => s0.frame({ type: "updates", version: 0,
      updates: [{ clientID: "peer-1", changes: ChangeSet.of({ from: 5, to: 5, insert: "!" }, 5).toJSON() }] }));
    const shown = missingState(target);
    await clickSaveHere(target);
    expect({ typed, ended, shown, saved: { missing: tab.fileMissing !== null, writes: write.mock.calls.map((call) => call[1]),
      ...marks(tab) } }).toEqual({
      typed: "hello!Y",
      ended: { missing: true, session: false, push: false, mark: false, line: null, unsaved: true },
      shown: { text: `File moved or deleted ${PATH} The unsaved edits are still in this tab. Save here writes them to this path again. Save here Find Close`,
        buttons: ["Save here", "Find", "Close"] },
      saved: { missing: false, writes: ["hello!Y"], push: false, mark: false, line: null, unsaved: false },
    });
  });

  test("the push's own echo heard and its push-ok not before a file found missing: the push landed, so the tab holds nothing unsaved, as after a push the server answered", async () => {
    const { target, write, typed, ended } = await missingAfter((s0, push) => s0.frame({ type: "updates", version: 0,
      updates: push.updates }));
    const shown = missingState(target);
    // The tab reads saved over text its file no longer has here, so Save here
    // is offered, as for any tab whose file went that holds text; nothing
    // says it holds unsaved edits.
    expect({ typed, ended, unsavedSaid: (shown.text ?? "").includes("unsaved edits"),
      saveHere: shown.buttons.includes("Save here"), writes: write.mock.calls.length }).toEqual({
      typed: "helloY",
      ended: { missing: true, session: false, push: false, mark: false, line: null, unsaved: false },
      unsavedSaid: false, saveHere: true, writes: 0,
    });
  });

  test("a switch back to a live mode: the new session judges the unanswered push by its sent text, and a server that holds it is adopted with nothing sent or asked", async () => {
    const { tab, target, s0, write } = await pushOnTheWire();
    setMode(tab, "pretty");
    await settle();
    await ackLastPush(s0, 0);
    setMode(tab, "source");
    await settle();
    const s1 = docSockets.at(-1)!;
    await answer(s1, '{"a":1} ', 1, true);
    expect({ editor: editorView(target).state.doc.toString(), choice: tab.doc?.firstAttachChoice === true,
      pushes: s1.frames("push").length, push: tab.unresolvedLivePush === true, writes: write.mock.calls.length }).toEqual({
      editor: '{"a":1} ', choice: false, pushes: 0, push: false, writes: 0,
    });
    s1.frame({ type: "flush", dirty: false, mtime_ns: "3000000000" });
    await settle();
    expect(marks(tab)).toEqual({ push: false, mark: false, line: null, unsaved: false });
  });

  test("a stale classic save's failure on the line of a document tab ends with the mark when the next session finds the text written", async () => {
    const write = vi.spyOn(api, "write").mockRejectedValueOnce(new TypeError("Failed to fetch"))
      .mockResolvedValue({ mtime: 2, mtime_ns: "2000000000" });
    const { tab, target, s0 } = await mountAttachedTab("source", DATA);
    typeAtEnd(editorView(target), " ");
    await settle();
    await ackLastPush(s0, 0);
    // The server cannot write the space; the tab goes to a mode with no
    // live session, and the files route's save fails on the network.
    s0.frame({ type: "flush", dirty: true, error: "disk full" });
    await settle();
    setMode(tab, "pretty");
    await settle();
    await saveTabEdits(tab);
    const failed = { line: tab.saveError ?? null, mark: tab.unresolvedLiveSave === true, writes: write.mock.calls.length };
    // Back in a live mode, the server has written the text.
    setMode(tab, "source");
    await settle();
    const s1 = docSockets.at(-1)!;
    await answer(s1, '{"a":1} ', 1);
    const written = { line: tab.saveError ?? null, mark: tab.unresolvedLiveSave === true, unsaved: isDirty(tab) };
    typeAtEnd(editorView(target), "!");
    await settle();
    expect({ failed, written, toolbar: target.querySelector(".editor-toolbar .error")?.textContent?.trim() ?? null }).toEqual({
      failed: { line: "the save request failed (Failed to fetch)", mark: true, writes: 1 },
      written: { line: null, mark: false, unsaved: false },
      toolbar: null,
    });
  });

  test("a load that starts while a save waits on the session writes nothing: the load is the person's choice of the file's text", async () => {
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2000000000" });
    let finish!: (r: Awaited<ReturnType<typeof api.readStream>>) => void;
    vi.spyOn(api, "readStream").mockImplementation(() => new Promise((resolve) => { finish = resolve; }));
    const { tab, target, s0 } = await mountAttachedTab();
    typeAtEnd(editorView(target), "Y");
    await settle();
    // The server takes Y and has not written it: the save waits.
    await ackLastPush(s0, 0);
    let done = false;
    const saving = saveTab(tab).then(() => { done = true; });
    await settle(2);
    const waiting = !done;
    // The person replaces the file, which reloads the tab.
    const loading = refreshTabFromDisk(tab.id);
    await settle(2);
    const midLoad = { loading: tab.loading, writes: write.mock.calls.map((call) => call[1]) };
    finish({ path: PATH, content: "hello from the upload", mtime: 3, mtime_ns: "3000000000", writable: true } as Awaited<
      ReturnType<typeof api.readStream>>);
    await loading;
    await saving;
    await settle();
    expect({ waiting, midLoad, done, content: tab.content, writes: write.mock.calls.length }).toEqual({
      waiting: true, midLoad: { loading: true, writes: [] }, done: true, content: "hello from the upload", writes: 0,
    });
  });
});

describe("a resolution answered while Hybrid Nav is up", () => {
  test("text typed in the copy the mode shows, then Use disk text, Enter and a character typed: the editor shows the disk's text, and only that character goes out, so the reloaded document is not replaced", async () => {
    const seed = makeTab();
    layout.nodes = { [PANE_A]: { kind: "leaf", id: PANE_A, tabs: [seed], activeTabId: seed.id } };
    layout.rootId = PANE_A;
    layout.activePaneId = PANE_A;
    // The pane hands the editor the copy of its tab the app shows, the
    // draft's while Hybrid Nav is up, keyed by tab id.
    const shown = (): FileTab => {
      const node = activeLayout().nodes[PANE_A] as LeafNode;
      return node.tabs.find((t) => t.id === seed.id) as FileTab;
    };
    const target = document.body.appendChild(document.createElement("div"));
    mounted.push(mount(FileEditorTab, { target, props: { get tab() { return shown(); }, active: true, focused: false } }));
    await settle();
    const s0 = docSockets[0]!;
    s0.open();
    s0.frame({ type: "hello" });
    s0.frame(snap("hello", 0));
    await settle();
    try {
      enterPaneMode();
      await settle();
      typeAtEnd(editorView(target), " and draft");
      await settle();
      vi.spyOn(api, "resolveSessionConflict").mockResolvedValue({
        path: PATH, content: "completely new disk", mtime: 3, mtime_ns: "3000000000", authority_version: 1, writable: true,
      });
      const reloading = forceReloadFromDisk(seed.id);
      await settle(2);
      if (confirmState.open) resolveConfirm(true);
      await reloading;
      await settle();
      const reloaded = { editor: editorView(target).state.doc.toString(), shown: shown().content,
        layout: liveFileTabById(seed.id)!.content };
      commitPaneMode();
      await settle();
      const s1 = docSockets.at(-1)!;
      s1.open();
      s1.frame({ type: "hello" });
      s1.frame(snap("completely new disk", 1));
      await settle();
      typeAtEnd(editorView(target), "!");
      await settle();
      const pushes = s1.frames("push");
      const tab = liveFileTabById(seed.id)!;
      expect({ reloaded, choice: tab.doc?.firstAttachChoice === true, external: tab.externalChange === true,
        editor: editorView(target).state.doc.toString(), pushes: pushes.length,
        server: applyPushes("completely new disk", pushes) }).toEqual({
        reloaded: { editor: "completely new disk", shown: "completely new disk", layout: "completely new disk" },
        choice: false, external: false, editor: "completely new disk!", pushes: 1, server: "completely new disk!",
      });
    } finally {
      cancelPaneMode();
    }
  });
});
