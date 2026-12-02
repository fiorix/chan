// @vitest-environment jsdom

// Real FileEditorTab remounts through its memoized docExtensions while
// document snapshots or sent edits are awaiting an answer.

import { ChangeSet, Text } from "@codemirror/state";
import { EditorView } from "@codemirror/view";
import { mount, tick, unmount } from "svelte";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import FileEditorTab from "./FileEditorTab.svelte";
import { setSocketFactory } from "../api/transport";
import { installDemoWorkspace, uninstallDemoWorkspace } from "../demo/install";
import { trackTimers, type TimerTrack } from "../demo/timers";
import { docSessionFor, resetDocSyncForTests } from "../state/docSync.svelte";
import { refreshWorkspace } from "../state/store.svelte";
import { layout, setMode, type FileTab, type LeafNode } from "../state/tabs.svelte";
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

  frame(f: unknown): void {
    this.onmessage?.({ data: JSON.stringify(f) });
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
    styleToolbarOpen: false,
    syntaxHighlight: true,
    highlightTrailingWhitespace: false,
    codeBlocksCollapsed: false,
  };
}

async function mountAttachedTab(mode: "source" | "wysiwyg" = "source") {
  const seed = makeTab(mode);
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
  s0.frame(snap("hello", 0));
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
  resetDocSyncForTests();
  setSocketFactory(null);
  uninstallDemoWorkspace();
  timers.release();
  localStorage.clear();
  vi.restoreAllMocks();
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

  test("toggling source -> wysiwyg during the hold after typing preserves both remote snapshot and local edit", async () => {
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

    replacement.frame(snap("Phello", 7));
    await settle();
    expect(replacement.frames("push")).toHaveLength(1);
    await ackLastPush(replacement, 7);

    expect(editorView(target).state.doc.toString()).toBe("PhelloX");
    expect(tab.saved).toBe("PhelloX");
  });

  test("typing after toggling source -> wysiwyg during the hold preserves both remote snapshot and local edit", async () => {
    const { tab, target, s0 } = await mountAttachedTab("source");
    const replacement = triggerHardResync(s0);

    setMode(tab, "wysiwyg");
    await settle();

    replacement.open();
    replacement.frame({ type: "hello" });
    typeAtEnd(editorView(target), "X");
    await settle();
    expect(replacement.frames("push")).toHaveLength(0);

    replacement.frame(snap("Phello", 7));
    await settle();
    expect(replacement.frames("push")).toHaveLength(1);
    await ackLastPush(replacement, 7);

    expect(editorView(target).state.doc.toString()).toBe("PhelloX");
    expect(tab.saved).toBe("PhelloX");
  });

  test("moving FileEditorTab to another pane within release linger during the hold preserves remote snapshot and local edit", async () => {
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

    replacement.frame(snap("Phello", 7));
    await settle();
    expect(replacement.frames("push")).toHaveLength(1);
    await ackLastPush(replacement, 7);

    expect(editorView(targetB).state.doc.toString()).toBe("PhelloX");
    expect(movedTab.saved).toBe("PhelloX");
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
