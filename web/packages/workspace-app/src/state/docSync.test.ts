// @vitest-environment jsdom

// docSync behavior pins: the pump (push / own-echo confirm / stale
// rebase), the attach algorithm (pending-diff merge, hard-resync
// rebase-by-diff), degradation + capability probe, the save funnel
// (a tab with a live session never PUTs; a save the session cannot
// complete is held until the session stops for good), the
// dirty/saved consumer audit rows, presence plumbing, and two-editor
// convergence through a pure-TS authority. The wire shapes match the
// serde pins in crates/chan-server/src/routes/doc.rs (d117edb2).

import { afterEach, beforeEach, describe, expect, test, vi, type MockInstance } from "vitest";
import { ChangeSet, EditorState, Text } from "@codemirror/state";
import { EditorView } from "@codemirror/view";
import { history, redo, undo } from "@codemirror/commands";
import { api, sessionWindowId } from "../api/client";
import { ApiError } from "../api/errors";
import { setSocketFactory } from "../api/transport";
import { peersIn } from "../editor/collab/remoteCursors";
import {
  acquireDocSession,
  docSessionFor,
  DOC_ATTACH_TIMEOUT_MS,
  DOC_FLUSH_CAP_MS,
  DOC_FLUSH_TIMEOUT_MS,
  DOC_RELEASE_LINGER_MS,
  DOC_SNAPSHOT_TIMEOUT_MS,
  isDocSyncEligible,
  releaseDocSession,
  resetDocSyncForTests,
  type DocSession,
} from "./docSync.svelte";
import {
  cancelPaneMode,
  clearRecentlyClosedTabsForTest,
  closePane,
  closeTab,
  commitPaneMode,
  conflictDialog,
  dismissConflict,
  DOC_SAVE_SENTENCES,
  enterPaneMode,
  flagExternalChange,
  forceReloadFromDisk,
  isDocAttached,
  isClassicSaveRunning,
  isDocSavePaused,
  isDocUnflushed,
  isDirty,
  layout,
  overwriteDiskConflict,
  overwriteConflictedTab,
  registerPendingEditFlush,
  rekeyTabsForRename,
  reloadConflictedTab,
  reopenClosedTab,
  reorderTab,
  saveTab,
  scheduleAutosave,
  scheduleMissingFileCheck,
  type FileTab,
  type LeafNode,
} from "./tabs.svelte";
import { confirmState, resolveConfirm } from "./confirm.svelte";
import { draftPath } from "../__tests__/drafts";
import { fileTab as harnessFileTab, readTab, resetLayout } from "../__tests__/tabs";

// ---- fake socket ------------------------------------------------------------

class FakeSocket {
  url: string;
  readyState = 0; // CONNECTING
  sent: string[] = [];
  closedByClient = false;
  onopen: (() => void) | null = null;
  onmessage: ((e: { data: string }) => void) | null = null;
  onclose: (() => void) | null = null;
  onerror: (() => void) | null = null;
  constructor(url: string) {
    this.url = url;
    sockets.push(this);
  }
  send(s: string): void {
    this.sent.push(s);
  }
  close(): void {
    // Mirrors the browser: close() does not fire onclose synchronously;
    // tests drive the close event explicitly via drop().
    this.closedByClient = true;
    this.readyState = 3;
  }
  // -- server-side test controls --
  open(): void {
    this.readyState = 1;
    this.onopen?.();
  }
  frame(f: unknown): void {
    this.onmessage?.({ data: JSON.stringify(f) });
  }
  drop(): void {
    this.readyState = 3;
    this.onclose?.();
  }
  frames(type?: string): Record<string, unknown>[] {
    const all = this.sent.map((s) => JSON.parse(s) as Record<string, unknown>);
    return type === undefined ? all : all.filter((f) => f.type === type);
  }
}

const sockets: FakeSocket[] = [];
const lastSocket = (): FakeSocket => sockets[sockets.length - 1]!;

/// The first message of every accepted upgrade of the document socket, as
/// its bytes on the wire: the server sends it before it attaches the session.
const HELLO = '{"type":"hello"}';

function hello(sock: FakeSocket): void {
  sock.onmessage?.({ data: HELLO });
}

// ---- fixtures ---------------------------------------------------------------

let nextTabId = 0;

/// A clean source-mode tab with an id of its own, so the tabs of one test
/// never share one.
function fileTab(partial: Partial<FileTab> = {}): FileTab {
  nextTabId += 1;
  return harnessFileTab({
    id: `doc-tab-${nextTabId}`,
    content: "hello",
    saved: "hello",
    savedMtimeNs: "1000000000",
    mode: "source",
    ...partial,
  });
}

const MTIME = "1751234567890123456";

function snap(
  doc: string,
  version = 0,
  extra: Partial<{
    dirty: boolean;
    mtime_ns: string | null;
    cursors: unknown[];
  }> = {},
): Record<string, unknown> {
  return {
    type: "snapshot",
    path: "notes/a.md",
    version,
    doc,
    dirty: false,
    mtime_ns: MTIME,
    cursors: [],
    ...extra,
  };
}

/// Mount a minimal editor wired the way FileEditorTab wires the real
/// ones: doc seeded from tab.content, session extension installed, and
/// an updateListener mirroring doc changes back to tab.content (the
/// bind:value path).
function mountEditor(
  tab: FileTab,
  session: DocSession,
  opts: { doc?: string } = {},
): { view: EditorView; cleanup(): void } {
  const target = document.createElement("div");
  document.body.append(target);
  const state = EditorState.create({
    doc: opts.doc ?? tab.content,
    extensions: [
      history(),
      session.extension(),
      EditorView.updateListener.of((u) => {
        if (u.docChanged) tab.content = u.state.doc.toString();
      }),
    ],
  });
  const view = new EditorView({ state, parent: target });
  return {
    view,
    cleanup() {
      view.destroy();
      target.remove();
    },
  };
}

/// Flush the queueMicrotask chains (bindView, deferred attach/push).
async function flushMicro(): Promise<void> {
  for (let i = 0; i < 8; i++) await Promise.resolve();
}

/// Acquire + mount + snapshot: a fully attached session.
async function attached(
  tab: FileTab,
  doc = tab.content,
  version = 0,
): Promise<{ session: DocSession; view: EditorView; sock: FakeSocket; cleanup(): void }> {
  const session = acquireDocSession(tab);
  expect(session).not.toBeNull();
  const sock = lastSocket();
  const mounted = mountEditor(tab, session!);
  await flushMicro();
  sock.open();
  sock.frame(snap(doc, version));
  await flushMicro();
  return { session: session!, view: mounted.view, sock, cleanup: mounted.cleanup };
}

function type(view: EditorView, text: string, at?: number): void {
  const pos = at ?? view.state.doc.length;
  view.dispatch({
    changes: { from: pos, insert: text },
    selection: { anchor: pos + text.length },
  });
}

/// Serialized ChangeSet JSON for a peer edit, generated by CM itself
/// so the tests never drift from the real wire grammar.
function changesJSON(
  docLen: number,
  from: number,
  to: number,
  insert: string,
): unknown {
  return ChangeSet.of({ from, to, insert }, docLen).toJSON();
}

/// Echo the socket's LAST push back as the authority would: the
/// updates broadcast (own-clientID echo) followed by push-ok.
async function ackLastPush(sock: FakeSocket, baseVersion: number): Promise<void> {
  const pushes = sock.frames("push");
  const last = pushes[pushes.length - 1]!;
  const updates = last.updates as unknown[];
  sock.frame({ type: "updates", version: baseVersion, updates });
  sock.frame({ type: "push-ok", version: baseVersion + updates.length });
  await flushMicro();
}

function authorityAfterPushes(sock: FakeSocket, initial: string): string {
  let text = Text.of(initial.split("\n"));
  for (const frame of sock.frames("push")) {
    for (const update of frame.updates as { changes: unknown }[]) {
      text = ChangeSet.fromJSON(update.changes).apply(text);
    }
  }
  return text.toString();
}

beforeEach(() => {
  localStorage.setItem("chan.docsync", "1");
  sockets.length = 0;
  setSocketFactory((url) => new FakeSocket(url) as unknown as WebSocket);
});

afterEach(() => {
  resetDocSyncForTests();
  setSocketFactory(null);
  // Hybrid Nav is module state: a test that enters and does not commit
  // would leave the next one reading a draft instead of the layout.
  cancelPaneMode();
  vi.restoreAllMocks();
  vi.useRealTimers();
  localStorage.clear();
  conflictDialog.open = false;
  if (confirmState.open) resolveConfirm(false);
  clearRecentlyClosedTabsForTest();
});

// ---- eligibility ------------------------------------------------------------

describe("eligibility", () => {
  test("editable text in source/wysiwyg qualifies; other modes and kinds do not", () => {
    expect(isDocSyncEligible(fileTab())).toBe(true);
    expect(isDocSyncEligible(fileTab({ mode: "wysiwyg" }))).toBe(true);
    expect(isDocSyncEligible(fileTab({ mode: "pretty" }))).toBe(false);
    expect(isDocSyncEligible(fileTab({ mode: "table" }))).toBe(false);
    expect(isDocSyncEligible(fileTab({ loading: true }))).toBe(false);
    expect(
      isDocSyncEligible(fileTab({ fileMissing: { path: "notes/a.md", fragment: null } })),
    ).toBe(false);
    expect(isDocSyncEligible(fileTab({ path: "img/x.png" }))).toBe(false);
    expect(isDocSyncEligible(fileTab({ path: "b/scene.excalidraw" }))).toBe(false);
    // Read-only tabs still attach (read-only): not an eligibility input.
    expect(isDocSyncEligible(fileTab({ readMode: true }))).toBe(true);
  });

  test("a draft's document opens no session: it is read and written over the files route alone", () => {
    expect.soft(isDocSyncEligible(fileTab({ path: draftPath("untitled") }))).toBe(false);
    // A workspace folder named `.Drafts` holds ordinary documents.
    expect.soft(isDocSyncEligible(fileTab({ path: ".Drafts/untitled/draft.md" }))).toBe(true);
  });

  test("the flag defaults ON and localStorage '0' opts out", () => {
    localStorage.removeItem("chan.docsync");
    expect(isDocSyncEligible(fileTab())).toBe(true);
    localStorage.setItem("chan.docsync", "0");
    expect(isDocSyncEligible(fileTab())).toBe(false);
    expect(acquireDocSession(fileTab())).toBeNull();
    localStorage.setItem("chan.docsync", "off");
    expect(acquireDocSession(fileTab())).toBeNull();
  });

  test("oversized content refuses a session untracked", () => {
    const big = fileTab({ content: "x".repeat(2 * 1024 * 1024 + 1) });
    expect(acquireDocSession(big)).toBeNull();
  });
});

// ---- attach ----------------------------------------------------------------

describe("attach", () => {
  test("a changed first snapshot is judged without a mounted editor", async () => {
    const tab = fileTab({ content: "hello", saved: "hello" });
    acquireDocSession(tab);
    const sock = lastSocket();
    sock.open();
    sock.frame(snap("hello there"));
    await flushMicro();
    expect(sock.frames("push")).toHaveLength(0);
    expect(tab.content).toBe("hello there");
    expect(tab.saved).toBe("hello there");
  });

  test("a pending first attach without an editor refuses a save until collab can push", async () => {
    vi.useFakeTimers();
    const tab = fileTab({ content: "hello!", saved: "hello" });
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2000000000" });
    const session = acquireDocSession(tab)!;
    const sock = lastSocket();
    sock.open();
    sock.frame(snap("hello"));
    await saveTab(tab);
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + 1);
    expect(write).not.toHaveBeenCalled();
    expect(sock.frames("push")).toHaveLength(0);
    expect({ line: tab.saveError, mark: tab.unresolvedLiveSave }).toEqual({ line: DOC_SAVE_SENTENCES.waitingForEditor, mark: true });
    // The socket is lost past the reconnect grace: the refusal stands, held
    // as any save the session keeps, and its line follows the channel.
    sock.drop();
    await vi.advanceTimersByTimeAsync(500);
    lastSocket().drop();
    await vi.advanceTimersByTimeAsync(1000);
    lastSocket().drop();
    expect(tab.doc?.state).toBe("degraded");
    await saveTab(tab);
    expect(write).not.toHaveBeenCalled();
    expect({ line: tab.saveError, mark: tab.unresolvedLiveSave }).toEqual({ line: DOC_SAVE_SENTENCES.disconnected, mark: true });
    await vi.advanceTimersByTimeAsync(2000);
    const back = lastSocket();
    back.open();
    back.frame(snap("hello"));
    const { cleanup } = mountEditor(tab, session);
    await flushMicro();
    expect(back.frames("push")).toHaveLength(1);
    // The held save waits on the push now: its line says so, and the mark
    // stays until the server confirms the text and writes it.
    expect({ line: tab.saveError, mark: tab.unresolvedLiveSave }).toEqual({ line: DOC_SAVE_SENTENCES.checking, mark: true });
    cleanup();
  });

  test("a clean adoption follows a peer update before the editor binds", async () => {
    const tab = fileTab();
    const session = acquireDocSession(tab)!;
    const sock = lastSocket();
    sock.open();
    sock.frame(snap("hello there"));
    sock.frame({
      type: "updates",
      version: 0,
      updates: [{ clientID: "peer-1", changes: changesJSON(11, 11, 11, "!") }],
    });
    expect(tab.doc?.firstAttachChoice).toBe(false);
    expect(tab.content).toBe("hello there!");
    expect(tab.saved).toBe("hello there!");
    const { view, cleanup } = mountEditor(tab, session);
    await flushMicro();
    expect(sock.frames("push")).toHaveLength(0);
    expect(tab.doc?.firstAttachChoice).toBe(false);
    expect(tab.content).toBe("hello there!");
    expect(tab.saved).toBe("hello there!");
    expect(view.state.doc.toString()).toBe("hello there!");
    cleanup();
  });

  test("an unmounted Overwrite asks again if the authority advances before bind", async () => {
    const tab = fileTab({ content: "hello!", saved: "hello" });
    const session = acquireDocSession(tab)!;
    const sock = lastSocket();
    sock.open();
    sock.frame(snap("hello there"));
    expect(session.chooseFirstAttach("overwrite")).toBe(true);
    expect(tab.doc?.firstAttachChoice).toBe(false);
    sock.frame({
      type: "updates",
      version: 0,
      updates: [{ clientID: "peer-1", changes: changesJSON(11, 0, 0, "P") }],
    });
    const { view, cleanup } = mountEditor(tab, session);
    await flushMicro();
    expect(sock.frames("push")).toHaveLength(0);
    expect(tab.doc?.firstAttachChoice).toBe(true);
    expect(tab.content).toBe("hello!");
    // The overwrite never landed: the tab names the base it held before it.
    expect(tab.saved).toBe("hello");
    expect(view.state.doc.toString()).toBe("hello!");
    cleanup();
  });

  // The Overwrite's push is sent and its socket lost before the echo; the
  // redial's snapshot already holds the Overwrite, so the attach builds no
  // edit and nothing is left for an echo to confirm. The tab names the
  // server's text and version from there: it reads saved, a peer's edit and
  // its flush keep it so, and Reload from disk names that version, where it
  // would otherwise go on naming the base it held before the Overwrite.
  test("an Overwrite confirmed by the redial's snapshot, not its echo: the tab names the server's text and version, and a Reload names it", async () => {
    vi.useFakeTimers();
    const tab = fileTab({ content: "hello!", saved: "hello" });
    resetLayout([tab]);
    const live = readTab(tab.id)!;
    const { session, sock, cleanup } = await attached(live, "hello there");
    expect(session.chooseFirstAttach("overwrite")).toBe(true);
    await flushMicro();
    const pushed = sock.frames("push").length;
    sock.drop();
    await vi.advanceTimersByTimeAsync(500);
    const back = lastSocket();
    back.open();
    hello(back);
    back.frame(snap("hello!", 1));
    back.frame({ type: "flush", dirty: false, mtime_ns: MTIME });
    back.frame({ type: "updates", version: 1, updates: [{ clientID: "peer-1", changes: changesJSON(6, 6, 6, "?") }] });
    back.frame({ type: "flush", dirty: false, mtime_ns: MTIME });
    await flushMicro();
    const named = { content: live.content, saved: live.saved, version: live.authorityVersion ?? null, dirty: isDirty(live) };
    const resolve = vi.spyOn(api, "resolveSessionConflict").mockRejectedValue(new Error("offline"));
    const reloading = forceReloadFromDisk(live.id);
    await vi.advanceTimersByTimeAsync(0);
    if (confirmState.open) resolveConfirm(true);
    await reloading;

    expect({ pushed, named, sent: resolve.mock.calls.map((call) => call[2]) }).toEqual({
      pushed: 1,
      named: { content: "hello!?", saved: "hello!?", version: 2, dirty: false },
      sent: [expect.objectContaining({ version: 2 })],
    });
    cleanup();
  });

  test("a reload during release linger supplies the first snapshot's base", async () => {
    const tab = fileTab({ content: "hello", saved: "hello" });
    const session = acquireDocSession(tab);
    releaseDocSession(tab.id);
    tab.content = "reloaded";
    tab.saved = "reloaded";
    expect(acquireDocSession(tab)).toBe(session);
    const sock = lastSocket();
    sock.open();
    sock.frame(snap("reloaded elsewhere"));
    await flushMicro();
    expect(sock.frames("push")).toHaveLength(0);
    expect(tab.content).toBe("reloaded elsewhere");
    expect(tab.saved).toBe("reloaded elsewhere");
  });

  test("a clean first attach adopts a changed authority without overwriting it", async () => {
    const tab = fileTab({ content: "hello", saved: "hello" });
    const { sock, view, cleanup } = await attached(tab, "hello there");
    expect(authorityAfterPushes(sock, "hello there")).toBe("hello there");
    expect(sock.frames("push")).toHaveLength(0);
    expect(view.state.doc.toString()).toBe("hello there");
    expect(tab.content).toBe("hello there");
    expect(tab.saved).toBe("hello there");
    cleanup();
  });

  test("a dirty first attach asks before replacing a changed authority", async () => {
    const tab = fileTab({ content: "hello!", saved: "hello" });
    const { sock, view, cleanup } = await attached(tab, "hello there");
    expect(authorityAfterPushes(sock, "hello there")).toBe("hello there");
    expect(sock.frames("push")).toHaveLength(0);
    expect(conflictDialog.open).toBe(true);
    expect(conflictDialog.tabId).toBe(tab.id);
    expect(view.state.doc.toString()).toBe("hello!");
    expect(tab.content).toBe("hello!");
    expect(tab.saved).toBe("hello");
    cleanup();
  });

  test("Cancel stays dismissed across local and peer edits until an explicit save", async () => {
    const tab = fileTab({ content: "hello!", saved: "hello" });
    resetLayout([tab]);
    const live = readTab(tab.id)!;
    const { sock, view, cleanup } = await attached(live, "hello there");
    expect(conflictDialog.open).toBe(true);
    dismissConflict();
    type(view, "?");
    await flushMicro();
    expect(live.doc?.firstAttachChoice).toBe(true);
    expect(conflictDialog.open).toBe(false);
    sock.frame({
      type: "updates",
      version: 0,
      updates: [{ clientID: "peer-1", changes: changesJSON(11, 11, 11, ".") }],
    });
    await flushMicro();
    expect(conflictDialog.open).toBe(false);
    expect(sock.frames("push")).toHaveLength(0);
    await saveTab(live);
    expect(conflictDialog.open).toBe(true);
    expect(conflictDialog.tabId).toBe(live.id);
    cleanup();
  });

  test("a disk reload resets the first-attach base before a newer snapshot", async () => {
    const tab = fileTab({ content: "hello!", saved: "hello" });
    const session = acquireDocSession(tab)!;
    const first = lastSocket();
    first.open();
    first.frame(snap("hello there"));
    expect(tab.doc?.firstAttachChoice).toBe(true);
    expect(tab.doc?.choiceReason).toBe("first_attach");
    session.resetForDiskText();
    tab.content = "disk reload";
    tab.saved = "disk reload";
    await flushMicro();
    const second = lastSocket();
    expect(second).not.toBe(first);
    second.open();
    second.frame(snap("newer peer edit", 1));
    await flushMicro();
    expect(tab.doc?.firstAttachChoice).toBe(false);
    expect(tab.doc?.choiceReason).toBeUndefined();
    expect(tab.content).toBe("newer peer edit");
    expect(tab.saved).toBe("newer peer edit");
    expect(second.frames("push")).toHaveLength(0);
  });

  test("Reload discards local editor text even when its commit hook throws", async () => {
    const tab = fileTab({ content: "hello!", saved: "hello" });
    resetLayout([tab]);
    const live = readTab(tab.id)!;
    const { sock, view, cleanup } = await attached(live, "hello there");
    const unregister = registerPendingEditFlush(live.id, () => {
      throw new Error("editor commit failed");
    });
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    await reloadConflictedTab();
    await flushMicro();
    expect(live.doc?.firstAttachChoice).toBe(false);
    expect(conflictDialog.open).toBe(false);
    expect(view.state.doc.toString()).toBe("hello there");
    expect(live.content).toBe("hello there");
    expect(live.saved).toBe("hello there");
    expect(sock.frames("push")).toHaveLength(0);
    expect(warn).not.toHaveBeenCalled();
    unregister();
    cleanup();
  });

  test("a snapshot already equal to the dirty buffer attaches without a choice", async () => {
    const tab = fileTab({ content: "hello!", saved: "hello" });
    const { sock, view, cleanup } = await attached(tab, "hello!");
    expect(sock.frames("push")).toHaveLength(0);
    expect(conflictDialog.open).toBe(false);
    expect(tab.doc?.state).toBe("attached");
    expect(tab.saved).toBe("hello!");
    expect(view.state.doc.toString()).toBe("hello!");
    cleanup();
  });

  test("Reload takes the changed authority after a dirty first snapshot", async () => {
    const tab = fileTab({ content: "hello!", saved: "hello" });
    resetLayout([tab]);
    const live = readTab(tab.id)!;
    const { sock, view, cleanup } = await attached(live, "hello there");
    await reloadConflictedTab();
    await flushMicro();
    expect(sock.frames("push")).toHaveLength(0);
    expect(conflictDialog.open).toBe(false);
    expect(live.doc?.state).toBe("attached");
    expect(view.state.doc.toString()).toBe("hello there");
    expect(live.content).toBe("hello there");
    expect(live.saved).toBe("hello there");
    cleanup();
  });

  test("Overwrite sends the held buffer through the document socket", async () => {
    const tab = fileTab({ content: "hello!", saved: "hello" });
    resetLayout([tab]);
    const live = readTab(tab.id)!;
    const { sock, view, cleanup } = await attached(live, "hello there");
    await overwriteConflictedTab();
    await flushMicro();
    expect(sock.frames("push")).toHaveLength(1);
    expect(authorityAfterPushes(sock, "hello there")).toBe("hello!");
    expect(view.state.doc.toString()).toBe("hello!");
    // Until the server confirms the overwrite, the tab names the base it held
    // before it, and then the text the overwrite wrote.
    expect(live.saved).toBe("hello");
    await ackLastPush(sock, 0);
    expect(live.saved).toBe("hello!");
    expect(conflictDialog.open).toBe(false);
    cleanup();
  });

  // Updates are judged one by one against the overwrite's lines: two that
  // cancel out compose to nothing, though the first changed a line the
  // overwrite replaces, which the person did not choose over.
  test("two peer updates in one frame that cancel out, the first at the line Overwrite replaces: the tab keeps its text and asks again, sending nothing", async () => {
    const tab = fileTab({ content: "hello!", saved: "hello" });
    resetLayout([tab]);
    const live = readTab(tab.id)!;
    const { sock, view, cleanup } = await attached(live, "hello there");
    await overwriteConflictedTab();
    expect(sock.frames("push")).toHaveLength(1);
    sock.frame({ type: "push-stale", version: 2 });
    sock.frame({
      type: "updates",
      version: 0,
      updates: [
        { clientID: "peer-1", changes: changesJSON(11, 0, 0, "P") },
        { clientID: "peer-1", changes: changesJSON(12, 0, 1, "") },
      ],
    });
    await flushMicro();

    expect({ pushes: sock.frames("push").length, editor: view.state.doc.toString(), choice: live.doc?.firstAttachChoice,
      reason: live.doc?.choiceReason }).toEqual({ pushes: 1, editor: "hello!", choice: true, reason: "combine" });
    cleanup();
  });

  test("a peer edit taken before Overwrite's push is not written over: the tab keeps its text and asks again, and a later peer edit is carried", async () => {
    const tab = fileTab({ content: "hello!", saved: "hello" });
    resetLayout([tab]);
    const live = readTab(tab.id)!;
    const { sock, view, cleanup } = await attached(live, "hello there");
    await overwriteConflictedTab();
    expect(sock.frames("push")).toHaveLength(1);
    sock.frame({ type: "push-stale", version: 1 });
    sock.frame({
      type: "updates",
      version: 0,
      updates: [{ clientID: "peer-1", changes: changesJSON(11, 0, 0, "P") }],
    });
    await flushMicro();
    // The overwrite is the difference of two texts, so it is not mapped under
    // the peer's edit and sent again: the person is asked over the text the
    // server holds now.
    expect({ pushes: sock.frames("push").length, editor: view.state.doc.toString(), choice: live.doc?.firstAttachChoice,
      reason: live.doc?.choiceReason, saved: live.saved }).toEqual({
      pushes: 1, editor: "hello!", choice: true, reason: "combine", saved: "hello",
    });
    await overwriteConflictedTab();
    await flushMicro();
    const second = sock.frames("push")[1]!;
    expect(second.version).toBe(1);
    const applied = ChangeSet.fromJSON((second.updates as { changes: unknown }[])[0]!.changes)
      .apply(Text.of(["Phello there"])).toString();
    expect(applied).toBe("hello!");
    await ackLastPush(sock, 1);
    expect(view.state.doc.toString()).toBe("hello!");
    expect(live.saved).toBe("hello!");
    // The server has taken the overwrite: a peer's edit from here is carried.
    sock.frame({
      type: "updates",
      version: 2,
      updates: [{ clientID: "peer-2", changes: changesJSON(6, 6, 6, "?") }],
    });
    expect({ editor: view.state.doc.toString(), choice: live.doc?.firstAttachChoice }).toEqual({ editor: "hello!?", choice: false });
    cleanup();
  });

  test("a failed flush after Overwrite keeps the accepted authority and error", async () => {
    const tab = fileTab({ content: "hello!", saved: "hello" });
    resetLayout([tab]);
    const live = readTab(tab.id)!;
    const write = vi.spyOn(api, "write");
    const { sock, cleanup } = await attached(live, "hello there");
    await overwriteConflictedTab();
    await ackLastPush(sock, 0);
    sock.frame({ type: "flush", dirty: true, error: "disk full" });
    expect(live.doc?.firstAttachChoice).toBe(false);
    expect(live.content).toBe("hello!");
    expect(live.saved).toBe("hello!");
    expect(live.saveError).toContain("disk full");
    expect(write).not.toHaveBeenCalled();
    cleanup();
  });

  test("two dirty tabs remain held when only one owns the modal", async () => {
    const first = fileTab({ content: "hello!", saved: "hello" });
    const second = fileTab({ path: "notes/b.md", content: "hello?", saved: "hello" });
    resetLayout([first, second]);
    const a = readTab(first.id)!;
    const b = readTab(second.id)!;
    const one = await attached(a, "hello there");
    const two = await attached(b, "hello elsewhere");
    expect(conflictDialog.tabId).toBe(a.id);
    expect(b.doc?.firstAttachChoice).toBe(true);
    expect(b.saveError).toContain("choose which text to keep");
    dismissConflict();
    await saveTab(b);
    expect(conflictDialog.tabId).toBe(b.id);
    expect(one.sock.frames("push")).toHaveLength(0);
    expect(two.sock.frames("push")).toHaveLength(0);
    one.cleanup();
    two.cleanup();
  });

  test("a held tab refuses explicit and timed saves without either write channel", async () => {
    vi.useFakeTimers();
    const tab = fileTab({ content: "hello!", saved: "hello" });
    const pane = resetLayout([tab]);
    const live = readTab(tab.id)!;
    const write = vi.spyOn(api, "write");
    const { sock, cleanup } = await attached(live, "hello there");
    await saveTab(live);
    scheduleAutosave(pane.id, live.id);
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + DOC_SNAPSHOT_TIMEOUT_MS + 1);
    expect(write).not.toHaveBeenCalled();
    expect(sock.frames("push")).toHaveLength(0);
    expect(live.doc?.firstAttachChoice).toBe(true);
    expect(live.saveError).toContain("choose which text to keep");
    cleanup();
  });

  test("Overwrite while the socket is down keeps the buffer and asks again", async () => {
    const tab = fileTab({ content: "hello!", saved: "hello" });
    resetLayout([tab]);
    const live = readTab(tab.id)!;
    const { sock, cleanup } = await attached(live, "hello there");
    sock.drop();
    await overwriteConflictedTab();
    expect(sock.frames("push")).toHaveLength(0);
    expect(live.doc?.firstAttachChoice).toBe(true);
    expect(live.content).toBe("hello!");
    expect(live.saved).toBe("hello");
    expect(live.saveError).toBe("Saving paused: reconnect before overwriting the server text.");
    expect(conflictDialog.tabId).toBe(live.id);
    cleanup();
  });

  test("a classic save in flight postpones new document acquisition", async () => {
    const tab = fileTab({ content: "hello!", saved: "hello" });
    resetLayout([tab]);
    const live = readTab(tab.id)!;
    let finish!: (value: { mtime: number; mtime_ns: string }) => void;
    const response = new Promise<{ mtime: number; mtime_ns: string }>((resolve) => { finish = resolve; });
    vi.spyOn(api, "write").mockReturnValue(response);
    const save = saveTab(live);
    expect(isClassicSaveRunning(live.id)).toBe(true);
    expect(acquireDocSession(live)).toBeNull();
    expect(sockets).toHaveLength(0);
    finish({ mtime: 2, mtime_ns: "2000000000" });
    await save;
    expect(isClassicSaveRunning(live.id)).toBe(false);
    expect(acquireDocSession(live)).not.toBeNull();
    expect(sockets).toHaveLength(1);
  });

  test("a rename during a classic save cannot acquire the new document path early", async () => {
    const tab = fileTab({ content: "hello!", saved: "hello" });
    resetLayout([tab]);
    const live = readTab(tab.id)!;
    let finish!: (value: { mtime: number; mtime_ns: string }) => void;
    vi.spyOn(api, "write").mockReturnValue(new Promise<{ mtime: number; mtime_ns: string }>((resolve) => { finish = resolve; }));
    const save = saveTab(live);
    rekeyTabsForRename("notes/a.md", "notes/renamed.md");
    expect(live.path).toBe("notes/renamed.md");
    expect(isClassicSaveRunning(live.id)).toBe(true);
    expect(acquireDocSession(live)).toBeNull();
    expect(sockets).toHaveLength(0);
    finish({ mtime: 2, mtime_ns: "2000000000" });
    await save;
    expect(isClassicSaveRunning(live.id)).toBe(false);
    expect(acquireDocSession(live)?.path).toBe("notes/renamed.md");
    expect(sockets).toHaveLength(1);
  });

  test("a closed frame ends the held choice and the next classic refusal opens a classic prompt", async () => {
    const tab = fileTab({ content: "hello!", saved: "hello" });
    resetLayout([tab]);
    const live = readTab(tab.id)!;
    const write = vi.spyOn(api, "write").mockRejectedValue(
      new ApiError(428, "write conflict", { code: "write_conflict", current_mtime_ns: "3000000000" }),
    );
    const { sock, cleanup } = await attached(live, "hello there");
    sock.frame({ type: "closed", reason: "reset" });
    await saveTab(live);
    expect(live.doc?.firstAttachChoice).toBe(false);
    expect(live.content).toBe("hello!");
    expect(live.saved).toBe("hello");
    expect(live.savedMtimeNs).toBe("1000000000");
    expect(write).toHaveBeenCalledTimes(1);
    expect(conflictDialog.kind).toBe("classic");
    expect(conflictDialog.tabId).toBe(live.id);
    cleanup();
  });

  test("a closed held tab can autosave to a classic prompt without a key press", async () => {
    vi.useFakeTimers();
    const tab = fileTab({ content: "hello!", saved: "hello" });
    const pane = resetLayout([tab]);
    const live = readTab(tab.id)!;
    const write = vi.spyOn(api, "write").mockRejectedValue(
      new ApiError(428, "write conflict", { code: "write_conflict", current_mtime_ns: "3000000000" }),
    );
    const { sock, cleanup } = await attached(live, "hello there");
    sock.frame({ type: "closed", reason: "reset" });
    expect(isDocSavePaused(live)).toBe(false);
    scheduleAutosave(pane.id, live.id);
    await vi.advanceTimersByTimeAsync(801);
    expect(write).toHaveBeenCalledTimes(1);
    expect(conflictDialog.kind).toBe("classic");
    expect(conflictDialog.tabId).toBe(live.id);
    expect(live.content).toBe("hello!");
    cleanup();
  });

  test("a peer update before a delayed view bind reopens snapshot judgment", async () => {
    const tab = fileTab({ content: "hello!", saved: "hello" });
    const session = acquireDocSession(tab)!;
    const sock = lastSocket();
    sock.open();
    sock.frame(snap("hello"));
    sock.frame({
      type: "updates",
      version: 0,
      updates: [{ clientID: "peer-1", changes: changesJSON(5, 0, 0, "X") }],
    });
    expect(tab.doc?.firstAttachChoice).toBe(true);
    expect(tab.content).toBe("hello!");
    expect(tab.saved).toBe("hello");
    const { view, cleanup } = mountEditor(tab, session);
    await flushMicro();
    expect(sock.frames("push")).toHaveLength(0);
    expect(tab.doc?.firstAttachChoice).toBe(true);
    expect(view.state.doc.toString()).toBe("hello!");
    expect(tab.content).toBe("hello!");
    expect(tab.saved).toBe("hello");
    cleanup();
  });

  test("a throwing editor commit cannot send a first-snapshot push", async () => {
    const tab = fileTab({ content: "hello!", saved: "hello" });
    const unregister = registerPendingEditFlush(tab.id, () => {
      throw new Error("editor commit failed");
    });
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    const session = acquireDocSession(tab)!;
    const { cleanup } = mountEditor(tab, session);
    const sock = lastSocket();
    sock.open();
    sock.frame(snap("hello"));
    await flushMicro();
    expect(sock.frames("push")).toHaveLength(0);
    expect(tab.doc?.firstAttachChoice).toBe(true);
    expect(warn).toHaveBeenCalled();
    unregister();
    cleanup();
    expect(tab.doc?.choiceReason).toBe("commit");
  });

  test("clean tab attaches: shadow -> tab.saved, status attached, nothing pushed", async () => {
    const tab = fileTab();
    const { sock, view, cleanup } = await attached(tab, "hello");
    expect(tab.doc?.state).toBe("attached");
    expect(tab.saved).toBe("hello");
    expect(tab.savedMtimeNs).toBe(MTIME);
    expect(tab.authorityVersion).toBe(0);
    expect(view.state.doc.toString()).toBe("hello");
    expect(sock.frames("push")).toHaveLength(0);
    cleanup();
  });

  test("pre-attach local edits merge as a pending diff push, not a clobber", async () => {
    // The degraded-window shape: buffer is ahead of the authority.
    const tab = fileTab({ content: "hello world", saved: "hello" });
    const { sock, view, cleanup } = await attached(tab, "hello");
    expect(view.state.doc.toString()).toBe("hello world");
    // Dirty means unconfirmed: saved is the authority text until the
    // push confirms.
    expect(tab.saved).toBe("hello");
    const pushes = sock.frames("push");
    expect(pushes).toHaveLength(1);
    expect(pushes[0]!.version).toBe(0);
    await ackLastPush(sock, 0);
    expect(tab.saved).toBe("hello world");
    expect(tab.content).toBe("hello world");
    cleanup();
  });

  test("a not-yet-filled editor defers the attach instead of pushing a wipe", async () => {
    const tab = fileTab({ content: "hello" });
    const session = acquireDocSession(tab)!;
    // Editor mounted before the load fill: empty doc, non-empty buffer.
    const { view, cleanup } = mountEditor(tab, session, { doc: "" });
    await flushMicro();
    const sock = lastSocket();
    sock.open();
    sock.frame(snap("hello"));
    await flushMicro();
    expect(tab.doc?.state).toBe("connecting");
    expect(sock.frames("push")).toHaveLength(0);
    // The async fill lands; attach proceeds against the shadow.
    view.dispatch({ changes: { from: 0, insert: "hello" } });
    await flushMicro();
    expect(tab.doc?.state).toBe("attached");
    expect(sock.frames("push")).toHaveLength(0);
    expect(view.state.doc.toString()).toBe("hello");
    cleanup();
  });

  test("a CRLF document degrades to the classic path", async () => {
    const tab = fileTab({ content: "a\r\nb", saved: "a\r\nb" });
    const session = acquireDocSession(tab)!;
    const { cleanup } = mountEditor(tab, session, { doc: "a\nb" });
    await flushMicro();
    const sock = lastSocket();
    sock.open();
    sock.frame(snap("a\r\nb"));
    await flushMicro();
    expect(tab.doc?.state).toBe("degraded");
    expect(isDocAttached(tab)).toBe(false);
    cleanup();
  });
});

describe("unanswered earlier push", () => {
  async function retryAfterUnansweredPush(authority: string): Promise<{
    tab: FileTab;
    sock: FakeSocket;
    cleanup(): void;
  }> {
    const tab = fileTab();
    const old = await attached(tab, "hello");
    type(old.view, "!");
    await flushMicro();
    expect(old.sock.frames("push")).toHaveLength(1);
    releaseDocSession(tab.id, { immediate: true });
    old.cleanup();
    expect(tab.unresolvedLivePush).toBe(true);
    const session = acquireDocSession(tab)!;
    const mounted = mountEditor(tab, session);
    const sock = lastSocket();
    sock.open();
    sock.frame(snap(authority, authority === "hello" ? 0 : 1));
    await flushMicro();
    return { tab, sock, cleanup: mounted.cleanup };
  }

  test("a snapshot containing our push attaches without another push", async () => {
    const { tab, sock, cleanup } = await retryAfterUnansweredPush("hello!");
    expect(tab.doc?.firstAttachChoice).toBe(false);
    expect(tab.unresolvedLivePush).toBe(false);
    expect(tab.saved).toBe("hello!");
    expect(sock.frames("push")).toHaveLength(0);
    cleanup();
  });

  test("a snapshot at the old base holds when the exact pending lineage was destroyed", async () => {
    const { tab, sock, cleanup } = await retryAfterUnansweredPush("hello");
    expect(tab.doc?.firstAttachChoice).toBe(true);
    expect(tab.content).toBe("hello!");
    expect(isDirty(tab)).toBe(true);
    expect(sock.frames("push")).toHaveLength(0);
    cleanup();
  });

  test("a third version asks rather than treating the old push as authority", async () => {
    const { tab, sock, cleanup } = await retryAfterUnansweredPush("hello there");
    expect(tab.doc?.firstAttachChoice).toBe(true);
    expect(tab.unresolvedLivePush).toBe(false);
    expect(tab.content).toBe("hello!");
    expect(sock.frames("push")).toHaveLength(0);
    cleanup();
  });
});

// ---- pump -------------------------------------------------------------------

describe("pump", () => {
  test("local edits push once and confirm on the own-clientID echo", async () => {
    const tab = fileTab();
    const { sock, view, cleanup } = await attached(tab, "hello");
    type(view, "!");
    await flushMicro();
    const pushes = sock.frames("push");
    expect(pushes).toHaveLength(1);
    const update = (pushes[0]!.updates as { clientID: string }[])[0]!;
    expect(update.clientID.startsWith("$")).toBe(false);
    expect(tab.content).toBe("hello!");
    expect(tab.saved).toBe("hello"); // unconfirmed yet
    await ackLastPush(sock, 0);
    expect(tab.saved).toBe("hello!");
    // Nothing new to send: the echo confirmed rather than re-applied.
    expect(view.state.doc.toString()).toBe("hello!");
    expect(sock.frames("push")).toHaveLength(1);
    cleanup();
  });

  test("one push in flight: edits during flight batch into the next push", async () => {
    const tab = fileTab();
    const { sock, view, cleanup } = await attached(tab, "hello");
    type(view, "a");
    await flushMicro();
    type(view, "b");
    await flushMicro();
    expect(sock.frames("push")).toHaveLength(1);
    await ackLastPush(sock, 0);
    const pushes = sock.frames("push");
    expect(pushes).toHaveLength(2);
    expect(pushes[1]!.version).toBe(1);
    await ackLastPush(sock, 1);
    expect(tab.saved).toBe("helloab");
    cleanup();
  });

  test("push-stale latches, rebases over the in-flight broadcast, re-pushes", async () => {
    const tab = fileTab();
    const { sock, view, cleanup } = await attached(tab, "hello");
    type(view, "L"); // local -> "helloL"
    await flushMicro();
    expect(sock.frames("push")).toHaveLength(1);
    // A peer committed first: our push is stale against version 1.
    sock.frame({ type: "push-stale", version: 1 });
    await flushMicro();
    expect(sock.frames("push")).toHaveLength(1); // latched, no blind re-push
    // The missed broadcast arrives (peer prefixed "P").
    sock.frame({
      type: "updates",
      version: 0,
      updates: [{ clientID: "peer-1", changes: changesJSON(5, 0, 0, "P") }],
    });
    await flushMicro();
    const pushes = sock.frames("push");
    expect(pushes).toHaveLength(2);
    expect(pushes[1]!.version).toBe(1);
    await ackLastPush(sock, 1);
    expect(view.state.doc.toString()).toBe("PhelloL");
    expect(tab.saved).toBe("PhelloL");
    cleanup();
  });

  test("remote updates apply to the view and never enter local undo", async () => {
    const tab = fileTab();
    const { sock, view, cleanup } = await attached(tab, "hello");
    // Peer prepends "X".
    sock.frame({
      type: "updates",
      version: 0,
      updates: [{ clientID: "peer-1", changes: changesJSON(5, 0, 0, "X") }],
    });
    await flushMicro();
    expect(view.state.doc.toString()).toBe("Xhello");
    expect(tab.saved).toBe("Xhello");
    // Local edit, then undo: only the local edit rewinds.
    type(view, "!");
    expect(view.state.doc.toString()).toBe("Xhello!");
    undo(view);
    expect(view.state.doc.toString()).toBe("Xhello");
    // Exhaustive undo never rewinds the peer edit.
    undo(view);
    expect(view.state.doc.toString()).toBe("Xhello");
    redo(view);
    expect(view.state.doc.toString()).toBe("Xhello!");
    cleanup();
  });

  test("read-only attaches receive updates but never send", async () => {
    const tab = fileTab({ readMode: true });
    const { sock, view, cleanup } = await attached(tab, "hello");
    expect(tab.doc?.state).toBe("attached");
    sock.frame({
      type: "updates",
      version: 0,
      updates: [{ clientID: "peer-1", changes: changesJSON(5, 5, 5, "!") }],
    });
    await flushMicro();
    expect(view.state.doc.toString()).toBe("hello!");
    // A programmatic dispatch would be sendable; the pump suppresses it.
    type(view, "x");
    await flushMicro();
    expect(sock.frames("push")).toHaveLength(0);
    expect(sock.frames("cursor")).toHaveLength(0);
    cleanup();
  });
});

// ---- resync -----------------------------------------------------------------

describe("resync", () => {
  test("a fresh redial with an attached editor bounds its next snapshot, and is closed and dialed again past the bound", async () => {
    vi.useFakeTimers();
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    const tab = fileTab();
    const { sock, cleanup } = await attached(tab, "hello");
    sock.frame({
      type: "updates",
      version: 7,
      updates: [{ clientID: "peer-1", changes: changesJSON(5, 5, 5, "!") }],
    });
    await flushMicro();
    const redial = lastSocket();
    expect(redial.url).not.toContain("version=");
    redial.open();
    expect(tab.doc?.state).toBe("attached");
    hello(redial);
    await vi.advanceTimersByTimeAsync(DOC_SNAPSHOT_TIMEOUT_MS);
    const snapshotWarnings = warn.mock.calls.filter(([message]) => message === "[chan] doc session: no snapshot after the hello, redialing");
    expect({ state: tab.doc?.state, held: isDocSavePaused(tab), closed: redial.closedByClient, dials: sockets.length, warned: snapshotWarnings }).toEqual({
      state: "degraded",
      held: true,
      closed: true,
      dials: 2,
      warned: [["[chan] doc session: no snapshot after the hello, redialing", "notes/a.md"]],
    });
    await vi.advanceTimersByTimeAsync(500);
    expect(sockets.length).toBe(3);
    cleanup();
  });

  test("a version gap hard-resyncs via a fresh snapshot dial", async () => {
    const tab = fileTab();
    const { sock, cleanup } = await attached(tab, "hello");
    const before = sockets.length;
    sock.frame({
      type: "updates",
      version: 7, // expected 0: someone desynced us
      updates: [{ clientID: "peer-1", changes: changesJSON(5, 5, 5, "!") }],
    });
    await flushMicro();
    expect(sockets.length).toBe(before + 1);
    const redial = lastSocket();
    // Fresh snapshot dial: no version rides the query.
    expect(redial.url).not.toContain("version=");
    redial.open();
    redial.frame(snap("hello!", 8));
    await flushMicro();
    expect(tab.doc?.state).toBe("attached");
    expect(tab.saved).toBe("hello!");
    cleanup();
  });

  test("a snapshot mid-session with other text over an unconfirmed local edit: the edit is not mapped over the change, the session keeps it and asks, and the push's stale answer sends nothing", async () => {
    const tab = fileTab();
    const { session, sock, view, cleanup } = await attached(tab, "hello");
    type(view, "L"); // unconfirmed local append -> "helloL"
    await flushMicro();
    expect(sock.frames("push")).toHaveLength(1);
    // The push is still pending when the server fans a newer snapshot
    // on this socket. Its later refusal, not the snapshot, retires it.
    sock.frame(snap("Phello", 7));
    await flushMicro();
    expect({ editor: view.state.doc.toString(), saved: tab.saved, choice: session.firstAttachChoicePending(),
      reason: tab.doc?.choiceReason }).toEqual({ editor: "helloL", saved: "hello", choice: true, reason: "combine" });
    expect(sock.frames("push")).toHaveLength(1);
    sock.frame({ type: "push-stale", version: 7 });
    await flushMicro();
    expect({ pushes: sock.frames("push").length, editor: view.state.doc.toString(), choice: session.firstAttachChoicePending() })
      .toEqual({ pushes: 1, editor: "helloL", choice: true });
    cleanup();
  });

  test("a snapshot that already contains the unconfirmed edit does not duplicate it", async () => {
    const tab = fileTab();
    const { sock, view, cleanup } = await attached(tab, "hello");
    type(view, "L");
    await flushMicro();
    // The in-flight push COMMITTED server-side before the crash; the
    // resync snapshot already holds it.
    sock.frame(snap("helloL", 1));
    await flushMicro();
    expect(view.state.doc.toString()).toBe("helloL");
    expect(tab.saved).toBe("helloL");
    expect(sock.frames("push")).toHaveLength(1); // no re-push of applied text
    cleanup();
  });

  test("typing and flushing during a versioned catch-up holds pushes and preserves the original batch", async () => {
    vi.useFakeTimers();
    const tab = fileTab();
    const { session, sock, view, cleanup } = await attached(tab, "hello");

    // Push A on sock is never accepted before sock drops -> unresolved fresh dial.
    type(view, "A");
    await flushMicro();
    expect(sock.frames("push")).toHaveLength(1);

    sock.drop();
    await vi.advanceTimersByTimeAsync(500);
    const replacement = lastSocket();
    expect(replacement).not.toBe(sock);
    expect(replacement.url).toContain("version=0");

    // Replacement opens and sends hello, before its initial snapshot lands.
    replacement.open();
    hello(replacement);
    await flushMicro();

    // Typing B and calling flush() before the initial snapshot must send nothing.
    type(view, "B");
    const flushing = session.flush();
    await flushMicro();
    expect(
      replacement.frames("push"),
      "every pump entry point holds until the fresh socket's initial snapshot is adopted",
    ).toHaveLength(0);

    // The original batch confirms before the later tail can be sent.
    replacement.frame(snap("hello", 0));
    await flushMicro();
    expect(replacement.frames("push")).toHaveLength(1);
    await ackLastPush(replacement, 0);
    expect(replacement.frames("push")).toHaveLength(2);
    await ackLastPush(replacement, 1);
    replacement.frame({ type: "flush", dirty: false, mtime_ns: MTIME, size: 7 });
    await flushMicro();
    await expect(flushing).resolves.toBe("flushed");

    expect(view.state.doc.toString()).toBe("helloAB");
    expect(tab.saved).toBe("helloAB");
    cleanup();
  });

  test("typing after open on a version-gap hardResync holds pushes until the replacement snapshot arrives, which carries the other text: the typed edit is kept and the session asks", async () => {
    const tab = fileTab();
    const { session, sock, view, cleanup } = await attached(tab, "hello");

    sock.frame({
      type: "updates",
      version: 5,
      updates: [{ clientID: "peer-1", changes: changesJSON(5, 5, 5, "!") }],
    });
    await flushMicro();
    const replacement = lastSocket();
    expect(replacement).not.toBe(sock);
    expect(replacement.url).not.toContain("version=");

    replacement.open();
    expect(tab.doc?.state).toBe("attached");
    type(view, "Z");
    await flushMicro();
    expect(
      replacement.frames("push"),
      "hardResync holds pushes until its replacement snapshot is adopted",
    ).toHaveLength(0);

    hello(replacement);
    replacement.frame(snap("hello!", 6));
    await flushMicro();
    expect({ pushes: replacement.frames("push").length, editor: view.state.doc.toString(), choice: session.firstAttachChoicePending() })
      .toEqual({ pushes: 0, editor: "helloZ", choice: true });
    cleanup();
  });

  test("an incremental-resume socket's own in-flight push is not retired by a later snapshot on that socket", async () => {
    vi.useFakeTimers();
    const tab = fileTab();
    const { sock, view, cleanup } = await attached(tab, "hello");

    // Drop with no unresolved push -> incremental resume (?version=0).
    sock.drop();
    await vi.advanceTimersByTimeAsync(500);
    const replacement = lastSocket();
    expect(replacement).not.toBe(sock);
    expect(replacement.url).toContain("version=0");

    replacement.open();
    await flushMicro();
    type(view, "X");
    await flushMicro();
    expect(replacement.frames("push")).toHaveLength(1);

    // Server answers attach with a snapshot (version fell behind log base)
    // before refusing the client's v0 push with push-stale. The snapshot's
    // text is the shadow's, so the edit goes over it as the change set it is.
    hello(replacement);
    replacement.frame(snap("hello", 7));
    await flushMicro();
    expect(
      replacement.frames("push"),
      "snapshot on replacement must not retire replacement's own in-flight push",
    ).toHaveLength(1);

    replacement.frame({ type: "push-stale", version: 7 });
    await flushMicro();
    expect(replacement.frames("push")).toHaveLength(2);
    expect(replacement.frames("push")[1]!.version).toBe(7);
    await ackLastPush(replacement, 7);

    expect(view.state.doc.toString()).toBe("helloX");
    expect(tab.saved).toBe("helloX");
    cleanup();
  });

  test("flush() during a fresh redial waits for the replacement snapshot even with no local edits", async () => {
    const tab = fileTab();
    const { session, sock, cleanup } = await attached(tab, "hello");

    sock.frame({
      type: "updates",
      version: 5,
      updates: [{ clientID: "peer-1", changes: changesJSON(5, 5, 5, "!") }],
    });
    await flushMicro();
    const replacement = lastSocket();
    replacement.open();
    expect(tab.doc?.state).toBe("attached");

    let settled: string | undefined;
    const flushing = session.flush().then((outcome) => {
      settled = outcome;
      return outcome;
    });
    await flushMicro();
    expect(settled, "flush() must wait for the fresh dial's initial snapshot").toBeUndefined();

    hello(replacement);
    replacement.frame(snap("hello!", 6));
    await flushMicro();
    await expect(flushing).resolves.toBe("flushed");
    cleanup();
  });

  test("a versioned replacement without its own in-flight push ignores stray acknowledgments", async () => {
    vi.useFakeTimers();
    const tab = fileTab();
    const { sock, view, cleanup } = await attached(tab, "hello");

    type(view, "A");
    await flushMicro();
    expect(sock.frames("push")).toHaveLength(1);

    sock.drop();
    await vi.advanceTimersByTimeAsync(500);
    const replacement = lastSocket();
    expect(replacement.url).toContain("version=0");
    replacement.open();
    hello(replacement);
    await flushMicro();

    replacement.frame({ type: "push-ok", version: 9 });
    replacement.frame({ type: "push-stale", version: 9 });
    await flushMicro();

    expect(replacement.frames("push")).toHaveLength(0);
    expect(tab.unresolvedLivePush).toBe(true);
    expect(tab.authorityVersion).toBe(0);

    replacement.frame(snap("hello", 0));
    await flushMicro();
    expect(replacement.frames("push")).toHaveLength(1);
    await ackLastPush(replacement, 0);
    expect(view.state.doc.toString()).toBe("helloA");
    expect(tab.saved).toBe("helloA");

    // Once push-ok settles and clears pushSocket, a stray push-ok on the SAME
    // socket with no push in flight must also be ignored.
    expect(tab.authorityVersion).toBe(1);
    replacement.frame({ type: "push-ok", version: 99 });
    await flushMicro();
    expect(tab.authorityVersion).toBe(1);
    cleanup();
  });

  test("a stray push-stale during versioned catch-up leaves tab.unresolvedLivePush set", async () => {
    vi.useFakeTimers();
    const tab = fileTab();
    const { sock, view, cleanup } = await attached(tab, "hello");

    type(view, "A");
    await flushMicro();
    expect(sock.frames("push")).toHaveLength(1);

    sock.drop();
    expect(tab.unresolvedLivePush).toBe(true);
    await vi.advanceTimersByTimeAsync(500);
    const replacement = lastSocket();
    expect(replacement.url).toContain("version=0");
    replacement.open();
    hello(replacement);
    await flushMicro();

    replacement.frame({ type: "push-stale", version: 9 });
    await flushMicro();

    expect(tab.unresolvedLivePush).toBe(true);
    expect(replacement.frames("push")).toHaveLength(0);
    cleanup();
  });

  test("remounting during a fresh-dial hold with no local edits preserves remote snapshot text without pushing", async () => {
    const tab = fileTab();
    const { session, sock, cleanup } = await attached(tab, "hello");

    sock.frame({
      type: "updates",
      version: 5,
      updates: [{ clientID: "peer-1", changes: changesJSON(5, 5, 5, "!") }],
    });
    await flushMicro();
    const replacement = lastSocket();
    expect(replacement.url).not.toContain("version=");

    // Remount editor while awaiting the fresh snapshot.
    cleanup();
    const remounted = mountEditor(tab, session);
    await flushMicro();

    replacement.open();
    hello(replacement);
    replacement.frame(snap("Phello", 7));
    await flushMicro();

    expect(remounted.view.state.doc.toString()).toBe("Phello");
    expect(tab.saved).toBe("Phello");
    expect(replacement.frames("push")).toHaveLength(0);
    remounted.cleanup();
  });

  test("remounting during a fresh-dial hold after local edits, then a snapshot with other text: the local text is kept, not mapped over the change, and the session asks", async () => {
    const tab = fileTab();
    const { session, sock, view, cleanup } = await attached(tab, "hello");

    sock.frame({
      type: "updates",
      version: 5,
      updates: [{ clientID: "peer-1", changes: changesJSON(5, 5, 5, "!") }],
    });
    await flushMicro();
    const replacement = lastSocket();
    expect(replacement.url).not.toContain("version=");

    type(view, "X");
    await flushMicro();
    cleanup();
    const remounted = mountEditor(tab, session);
    await flushMicro();

    replacement.open();
    hello(replacement);
    await flushMicro();
    expect(replacement.frames("push")).toHaveLength(0);

    replacement.frame(snap("Phello", 7));
    await flushMicro();
    expect({ pushes: replacement.frames("push").length, editor: remounted.view.state.doc.toString(), saved: tab.saved,
      choice: session.firstAttachChoicePending() }).toEqual({ pushes: 0, editor: "helloX", saved: "hello", choice: true });
    remounted.cleanup();
  });

  test("typing after remounting during a fresh-dial hold, then a snapshot with other text: the local text is kept, not mapped over the change, and the session asks", async () => {
    const tab = fileTab();
    const { session, sock, cleanup } = await attached(tab, "hello");

    sock.frame({
      type: "updates",
      version: 5,
      updates: [{ clientID: "peer-1", changes: changesJSON(5, 5, 5, "!") }],
    });
    await flushMicro();
    const replacement = lastSocket();
    expect(replacement.url).not.toContain("version=");

    cleanup();
    const remounted = mountEditor(tab, session);
    await flushMicro();

    replacement.open();
    hello(replacement);
    type(remounted.view, "X");
    await flushMicro();
    expect(replacement.frames("push")).toHaveLength(0);

    replacement.frame(snap("Phello", 7));
    await flushMicro();
    expect({ pushes: replacement.frames("push").length, editor: remounted.view.state.doc.toString(), saved: tab.saved,
      choice: session.firstAttachChoicePending() }).toEqual({ pushes: 0, editor: "helloX", saved: "hello", choice: true });
    remounted.cleanup();
  });

  test("binding an editor with a dirty first-attach base during a fresh redial holds judgment until the replacement snapshot", async () => {
    const tab = fileTab({ content: "hello", saved: "hello" });
    resetLayout([tab]);
    const live = readTab(tab.id)!;
    const session = acquireDocSession(live)!;
    const s0 = lastSocket();
    s0.open();
    hello(s0);
    s0.frame(snap("hello", 0));
    await flushMicro();

    // Version gap starts a fresh redial before any editor ever attached.
    s0.frame({
      type: "updates",
      version: 5,
      updates: [{ clientID: "peer-1", changes: changesJSON(5, 5, 5, "!") }],
    });
    await flushMicro();
    const replacement = lastSocket();
    expect(replacement.url).not.toContain("version=");

    // Editor mounts during the hold with a locally edited buffer.
    live.content = "helloX";
    const { cleanup } = mountEditor(live, session);
    await flushMicro();

    replacement.open();
    hello(replacement);
    replacement.frame(snap("world", 6));
    await flushMicro();

    expect(live.doc?.firstAttachChoice).toBe(true);
    expect(conflictDialog.open).toBe(true);
    expect(replacement.frames("push")).toHaveLength(0);
    cleanup();
  });

  test("choosing Reload on a first-attach conflict during a fresh-dial hold applies immediately, and a snapshot with other text over an edit typed since asks again", async () => {
    const tab = fileTab({ content: "hello!", saved: "hello" });
    resetLayout([tab]);
    const live = readTab(tab.id)!;
    const { session, sock, view, cleanup } = await attached(live, "hello there");
    expect(live.doc?.firstAttachChoice).toBe(true);

    sock.frame({
      type: "updates",
      version: 5,
      updates: [{ clientID: "peer-1", changes: changesJSON(11, 11, 11, "!") }],
    });
    await flushMicro();
    const replacement = lastSocket();
    expect(replacement.url).not.toContain("version=");

    // Open the fresh socket before clicking Reload: Reload must apply to the
    // view immediately without promoting status to "attached" before snapshot.
    replacement.open();
    hello(replacement);
    expect(session.chooseFirstAttach("reload")).toBe(true);
    expect(view.state.doc.toString()).toBe("hello there");
    expect(live.doc?.firstAttachChoice).toBe(false);
    expect(live.doc?.state).toBe("connecting");

    // Typing after Reload during the hold stays held until the snapshot lands.
    type(view, "Z");
    await flushMicro();
    expect(replacement.frames("push")).toHaveLength(0);

    // The snapshot carries the other text: the typed edit is kept and the
    // session asks again.
    replacement.frame(snap("hello there!", 6));
    await flushMicro();
    expect({ pushes: replacement.frames("push").length, editor: view.state.doc.toString(), choice: live.doc?.firstAttachChoice })
      .toEqual({ pushes: 0, editor: "hello thereZ", choice: true });
    cleanup();
  });

  test("an accepted push whose echo was lost before a drop does not duplicate when a later local edit is outstanding", async () => {
    vi.useFakeTimers();
    const tab = fileTab();
    const { sock, view, cleanup } = await attached(tab, "hello");

    type(view, "A");
    await flushMicro();
    expect(sock.frames("push")).toHaveLength(1);

    // Authority accepts A as "helloA" (v1), but its echo and push-ok are lost
    // before the socket drops. Meanwhile the user types B locally.
    type(view, "B");
    await flushMicro();
    expect(view.state.doc.toString()).toBe("helloAB");
    expect(sock.frames("push")).toHaveLength(1);

    sock.drop();
    await vi.advanceTimersByTimeAsync(500);
    const replacement = lastSocket();
    expect(replacement).not.toBe(sock);
    expect(replacement.url).toContain("version=0");

    replacement.open();
    hello(replacement);
    replacement.frame(snap("helloA", 1));
    await flushMicro();

    const docAfterSnapshot = view.state.doc.toString();
    const authorityDoc = authorityAfterPushes(replacement, "helloA");
    cleanup();

    expect(docAfterSnapshot).toBe("helloAB");
    expect(["helloA", "helloAB"]).toContain(authorityDoc);
  });

  test("an accepted push whose own-clientID echo arrived before a drop keeps a later edit without duplicating", async () => {
    vi.useFakeTimers();
    const tab = fileTab();
    const { sock, view, cleanup } = await attached(tab, "hello");

    type(view, "A");
    await flushMicro();
    expect(sock.frames("push")).toHaveLength(1);
    await ackLastPush(sock, 0);

    sock.drop();
    type(view, "B");
    await flushMicro();
    expect(view.state.doc.toString()).toBe("helloAB");

    await vi.advanceTimersByTimeAsync(500);
    const replacement = lastSocket();
    expect(replacement).not.toBe(sock);
    expect(replacement.url).toContain("version=1");

    replacement.open();
    hello(replacement);
    replacement.frame({ type: "flush", dirty: false, mtime_ns: MTIME, size: 6 });
    await flushMicro();

    expect(replacement.frames("push")).toHaveLength(1);
    await ackLastPush(replacement, 1);
    expect(view.state.doc.toString()).toBe("helloAB");
    expect(tab.saved).toBe("helloAB");
    cleanup();
  });
});

// ---- degradation ------------------------------------------------------------

describe("degradation", () => {
  test("a redial made while another dial's attach window is open keeps its own window", async () => {
    vi.useFakeTimers();
    const tab = fileTab();
    const { session, sock, view, cleanup } = await attached(tab, "hello");
    type(view, "L");
    await flushMicro();
    expect(sock.frames("push")).toHaveLength(1);
    sock.drop();
    await vi.advanceTimersByTimeAsync(500);
    lastSocket().drop();
    await vi.advanceTimersByTimeAsync(1000);
    lastSocket().drop();
    expect(tab.doc?.state).toBe("degraded");

    await vi.advanceTimersByTimeAsync(2000);
    const retry = lastSocket();
    retry.open();
    expect(tab.doc?.state).toBe("degraded");
    await vi.advanceTimersByTimeAsync(1000);
    // The tab takes the disk's text: the session dials again at once.
    session.resetForDiskText();
    await flushMicro();
    const healed = lastSocket();
    expect(healed).not.toBe(retry);
    expect(retry.closedByClient).toBe(true);

    await vi.advanceTimersByTimeAsync(DOC_ATTACH_TIMEOUT_MS - 1000 + 1);
    expect(healed.closedByClient, "the previous dial must not close the new socket").toBe(false);
    await vi.advanceTimersByTimeAsync(999);
    expect(healed.closedByClient, "the new dial must still time out on its own deadline").toBe(true);
    cleanup();
  });

  test("socket drop: reconnect grace suppresses autosave, then degrades, then heals", async () => {
    vi.useFakeTimers();
    const tab = fileTab();
    const { sock, cleanup } = await attached(tab, "hello");
    sock.drop();
    expect(tab.doc?.state).toBe("reconnecting");
    expect(isDocAttached(tab)).toBe(true); // autosave stays suppressed
    await vi.advanceTimersByTimeAsync(500);
    lastSocket().drop();
    expect(tab.doc?.state).toBe("reconnecting");
    await vi.advanceTimersByTimeAsync(1000);
    lastSocket().drop();
    // Past the 2-attempt grace the status says so. The session still
    // holds the tab's saves: it has not stopped, it is dialing.
    expect(tab.doc?.state).toBe("degraded");
    expect(isDocAttached(tab)).toBe(false);
    expect(isDocSavePaused(tab)).toBe(true);
    // Background retry keeps going and heals with a resync.
    await vi.advanceTimersByTimeAsync(2000);
    const healed = lastSocket();
    expect(healed).not.toBe(sock);
    healed.open();
    healed.frame(snap("hello", 3));
    await flushMicro();
    expect(tab.doc?.state).toBe("attached");
    cleanup();
  });

  test("an attach-failed error frame degrades without a retry loop", async () => {
    vi.useFakeTimers();
    const tab = fileTab();
    acquireDocSession(tab);
    const sock = lastSocket();
    sock.open();
    // The server refuses the attach with a frame BEFORE the close, so
    // the capability probe never reads this as an old server.
    sock.frame({ type: "error", message: "no such file", reason: "attach-failed" });
    sock.drop();
    expect(tab.doc?.state).toBe("degraded");
    await vi.advanceTimersByTimeAsync(30_000);
    expect(sockets.length).toBe(1); // no redial of a permanently bad attach
    // The module-wide latch is untouched: other tabs still attach.
    expect(acquireDocSession(fileTab())).not.toBeNull();
  });

  test("capability probe: first close before any frame latches doc sync off", async () => {
    const tab = fileTab();
    const session = acquireDocSession(tab);
    expect(session).not.toBeNull();
    lastSocket().drop();
    expect(tab.doc?.state).toBe("off");
    // Module-wide latch: further acquires are refused outright.
    expect(acquireDocSession(fileTab())).toBeNull();
  });

  test("an attach TIMEOUT close does not latch capability off; the dial retries", async () => {
    vi.useFakeTimers();
    const tab = fileTab();
    acquireDocSession(tab);
    const first = lastSocket();
    // The dial hangs: no frame at all. The client closes the socket
    // itself when the attach window runs out.
    await vi.advanceTimersByTimeAsync(DOC_ATTACH_TIMEOUT_MS + 50);
    expect(first.closedByClient).toBe(true);
    // A self-inflicted timeout close proves nothing about the server:
    // the module latch must stay unknown and the session must redial.
    expect(tab.doc?.state).not.toBe("off");
    await vi.advanceTimersByTimeAsync(600);
    expect(sockets.length).toBe(2);
    const retry = lastSocket();
    retry.open();
    retry.frame(snap("hello", 0));
    await flushMicro();
    expect(tab.doc?.state).toBe("attached");
    // Other tabs still get sessions: nothing was latched module-wide.
    expect(acquireDocSession(fileTab())).not.toBeNull();
  });

  test("a degraded session with no bound view heals to attached on the retry snapshot", async () => {
    vi.useFakeTimers();
    const tab = fileTab();
    const session = acquireDocSession(tab)!;
    // No editor mount at all: the session syncs its shadow, then the
    // channel dies past the grace.
    const first = lastSocket();
    first.open();
    first.frame(snap("hello", 0));
    await flushMicro();
    expect(tab.doc?.state).toBe("attached");
    first.drop();
    await vi.advanceTimersByTimeAsync(500);
    lastSocket().drop();
    await vi.advanceTimersByTimeAsync(1000);
    lastSocket().drop();
    expect(tab.doc?.state).toBe("degraded");
    // Background retry lands a snapshot while still unbound: the
    // session must heal, or a later bind would pump collab while the
    // classic PUT path stays armed side by side.
    await vi.advanceTimersByTimeAsync(2000);
    const healed = lastSocket();
    healed.open();
    healed.frame(snap("hello", 0));
    await flushMicro();
    expect(tab.doc?.state).toBe("attached");
    // The late bind attaches against the healed shadow as usual.
    const mounted = mountEditor(tab, session);
    await flushMicro();
    expect(tab.doc?.state).toBe("attached");
    expect(mounted.view.state.doc.toString()).toBe("hello");
    expect(healed.frames("push")).toHaveLength(0);
    mounted.cleanup();
  });

  test("registry-initiated closed frame turns the session off for good", async () => {
    vi.useFakeTimers();
    const tab = fileTab();
    const { sock, cleanup } = await attached(tab, "hello");
    const dials = sockets.length;
    sock.frame({ type: "closed", reason: "reset" });
    await vi.advanceTimersByTimeAsync(20_000);
    expect(tab.doc?.state).toBe("off");
    expect(sockets.length).toBe(dials); // no redial
    cleanup();
  });

  test("closed{import} tears down exactly like reset (reason-agnostic)", async () => {
    vi.useFakeTimers();
    const tab = fileTab();
    const { sock, cleanup } = await attached(tab, "hello");
    const dials = sockets.length;
    sock.frame({ type: "closed", reason: "import" });
    await vi.advanceTimersByTimeAsync(20_000);
    expect(tab.doc?.state).toBe("off");
    expect(sockets.length).toBe(dials);
    cleanup();
  });

  test("a no-workspace error (dial racing a reset swap) retries, never latches", async () => {
    vi.useFakeTimers();
    const tab = fileTab();
    acquireDocSession(tab);
    const sock = lastSocket();
    sock.open();
    // The server answers the race with a FRAME before closing, so the
    // capability probe must not read this as a pre-doc-sync server and
    // the session must redial once the cell swap settles.
    sock.frame({ type: "error", message: "workspace resetting", reason: "no-workspace" });
    sock.drop();
    expect(tab.doc?.state).not.toBe("off");
    await vi.advanceTimersByTimeAsync(600);
    expect(sockets.length).toBe(2);
    const retry = lastSocket();
    retry.open();
    retry.frame(snap("hello", 0));
    await flushMicro();
    expect(tab.doc?.state).toBe("attached");
  });
});

// ---- the server's first frame ------------------------------------------------

// Guards, on fake time alone: the session has no arm for the hello, and each
// case holds what being a socket's first frame does and does not do.
describe("the server's hello, the first frame of a document socket", () => {
  /// A first dial whose socket has opened and heard the hello.
  function greeted(): { tab: FileTab; sock: FakeSocket } {
    vi.useFakeTimers();
    const tab = fileTab();
    expect(acquireDocSession(tab)).not.toBeNull();
    const sock = lastSocket();
    sock.open();
    hello(sock);
    return { tab, sock };
  }

  function silence(): { warn: ReturnType<typeof vi.spyOn>; error: ReturnType<typeof vi.spyOn> } {
    return {
      warn: vi.spyOn(console, "warn").mockImplementation(() => {}),
      error: vi.spyOn(console, "error").mockImplementation(() => {}),
    };
  }

  test("a silent attach is closed at the snapshot bound and dialed again, and the redial's snapshot attaches", async () => {
    const { warn } = silence();
    const { tab, sock } = greeted();
    await vi.advanceTimersByTimeAsync(DOC_SNAPSHOT_TIMEOUT_MS - 1);
    expect({ state: tab.doc?.state, paused: isDocSavePaused(tab) }).toEqual({ state: "connecting", paused: true });
    await vi.advanceTimersByTimeAsync(1);
    expect({
      state: tab.doc?.state,
      paused: isDocSavePaused(tab),
      closedByClient: sock.closedByClient,
      dials: sockets.length,
      warned: warn.mock.calls,
    }).toEqual({
      state: "degraded",
      paused: true,
      closedByClient: true,
      dials: 1,
      warned: [["[chan] doc session: no snapshot after the hello, redialing", "notes/a.md"]],
    });
    // A snapshot that comes late on the closed socket reaches nobody.
    sock.frame(snap("late", 9));
    await flushMicro();
    expect({ state: tab.doc?.state, version: tab.authorityVersion ?? null }).toEqual({ state: "degraded", version: null });
    await vi.advanceTimersByTimeAsync(500);
    const redial = lastSocket();
    expect({ dials: sockets.length, another: redial !== sock }).toEqual({ dials: 2, another: true });
    redial.open();
    hello(redial);
    redial.frame(snap("hello", 4));
    await flushMicro();
    expect({ state: tab.doc?.state, paused: isDocSavePaused(tab), version: tab.authorityVersion, dials: sockets.length }).toEqual({
      state: "attached", paused: true, version: 4, dials: 2,
    });
  });

  test("a snapshot inside the bound leaves no later timeout", async () => {
    const { warn, error } = silence();
    const { tab, sock } = greeted();
    await vi.advanceTimersByTimeAsync(DOC_SNAPSHOT_TIMEOUT_MS - 1);
    sock.frame(snap("hello", 4));
    await flushMicro();
    await vi.advanceTimersByTimeAsync(DOC_SNAPSHOT_TIMEOUT_MS * 2);
    expect({
      state: tab.doc?.state,
      version: tab.authorityVersion,
      closedByClient: sock.closedByClient,
      dials: sockets.length,
      warned: warn.mock.calls,
      errors: error.mock.calls,
    }).toEqual({ state: "attached", version: 4, closedByClient: false, dials: 1, warned: [], errors: [] });
  });

  test("it ends the attach window: past it the client has neither closed the socket nor redialed", async () => {
    const { sock } = greeted();
    await vi.advanceTimersByTimeAsync(DOC_ATTACH_TIMEOUT_MS * 3);
    expect({ closedByClient: sock.closedByClient, dials: sockets.length }).toEqual({ closedByClient: false, dials: 1 });
  });

  test("it sets the latch: a close after it and before a snapshot turns nothing off, and the session redials", async () => {
    const { tab, sock } = greeted();
    sock.drop();
    expect(tab.doc?.state).toBe("connecting");
    await vi.advanceTimersByTimeAsync(600);
    expect({ state: tab.doc?.state, dials: sockets.length, redial: lastSocket() !== sock }).toEqual({
      state: "connecting",
      dials: 2,
      redial: true,
    });
    // Nothing is latched for the page: another tab still gets a session.
    expect(acquireDocSession(fileTab())).not.toBeNull();
  });

  test("it changes no status and the socket has sent nothing", () => {
    const { tab, sock } = greeted();
    expect({ state: tab.doc?.state, ownsSaves: isDocAttached(tab), sent: sock.sent }).toEqual({
      state: "connecting",
      ownsSaves: true,
      sent: [],
    });
  });

  test("it logs nothing", () => {
    const { warn, error } = silence();
    greeted();
    expect({ warned: warn.mock.calls, errors: error.mock.calls }).toEqual({ warned: [], errors: [] });
  });

  test("a snapshot that comes after the attach window attaches the session, as a first frame does", async () => {
    const { tab, sock } = greeted();
    await vi.advanceTimersByTimeAsync(DOC_ATTACH_TIMEOUT_MS + 1000);
    sock.frame(snap("hello", 4));
    await flushMicro();
    expect({
      state: tab.doc?.state,
      version: tab.authorityVersion ?? null,
      closedByClient: sock.closedByClient,
      dials: sockets.length,
    }).toEqual({ state: "attached", version: 4, closedByClient: false, dials: 1 });
  });

  test("a no-workspace error after it redials and attaches at the next snapshot, as that error alone does", async () => {
    const { warn } = silence();
    const { tab, sock } = greeted();
    sock.frame({ type: "error", message: "workspace resetting", reason: "no-workspace" });
    sock.drop();
    expect(tab.doc?.state).toBe("connecting");
    await vi.advanceTimersByTimeAsync(600);
    expect(sockets.length).toBe(2);
    const retry = lastSocket();
    retry.open();
    hello(retry);
    retry.frame(snap("hello", 0));
    await flushMicro();
    expect({ state: tab.doc?.state, dials: sockets.length, warned: warn.mock.calls }).toEqual({
      state: "attached",
      dials: 2,
      warned: [["[chan] doc session error", "notes/a.md", "no-workspace", "workspace resetting"]],
    });
  });

  test("an attach-failed error after it degrades with no redial and leaves the latch, as that error alone does", async () => {
    const { warn } = silence();
    const { tab, sock } = greeted();
    sock.frame({ type: "error", message: "no such file", reason: "attach-failed" });
    sock.drop();
    expect(tab.doc?.state).toBe("degraded");
    await vi.advanceTimersByTimeAsync(30_000);
    expect({ state: tab.doc?.state, dials: sockets.length, warned: warn.mock.calls }).toEqual({
      state: "degraded",
      dials: 1,
      warned: [["[chan] doc session error", "notes/a.md", "attach-failed", "no such file"]],
    });
    expect(acquireDocSession(fileTab())).not.toBeNull();
  });

  test("on a resumed socket it leaves the session attached, sends nothing more and keeps the socket past the attach window", async () => {
    vi.useFakeTimers();
    const { warn, error } = silence();
    const tab = fileTab();
    const { sock, cleanup } = await attached(tab, "hello", 3);
    // Nothing is unconfirmed, so the redial names the version it holds and
    // the session is attached at the socket's open.
    sock.drop();
    expect(tab.doc?.state).toBe("reconnecting");
    await vi.advanceTimersByTimeAsync(600);
    const resumed = lastSocket();
    expect({ redial: resumed !== sock, version: new URL(resumed.url).searchParams.get("version") }).toEqual({
      redial: true,
      version: "3",
    });
    resumed.open();
    expect(tab.doc?.state).toBe("attached");
    const sentAtOpen = [...resumed.sent];

    hello(resumed);
    await flushMicro();
    await vi.advanceTimersByTimeAsync(DOC_SNAPSHOT_TIMEOUT_MS + DOC_ATTACH_TIMEOUT_MS);
    expect({
      state: tab.doc?.state,
      sent: resumed.sent,
      closedByClient: resumed.closedByClient,
      dials: sockets.length,
      warned: warn.mock.calls,
      errors: error.mock.calls,
    }).toEqual({ state: "attached", sent: sentAtOpen, closedByClient: false, dials: 2, warned: [], errors: [] });
    cleanup();
  });
});

// ---- connection-outage save suppression (task-Web-Fable-3, option B) ----------

describe("connection-outage suppression", () => {
  /// Attach, make an unconfirmed local edit, then drop the socket past
  /// the grace so the session is degraded by a still-retrying dead-server
  /// outage (retryStopped false, socket down).
  async function outageDegraded(
    tab: FileTab,
  ): Promise<{ sock: FakeSocket; view: EditorView; cleanup(): void }> {
    const { sock, view, cleanup } = await attached(tab, "hello");
    type(view, "!"); // unconfirmed -> tab.content "hello!"
    await flushMicro();
    sock.drop();
    await vi.advanceTimersByTimeAsync(500);
    lastSocket().drop();
    await vi.advanceTimersByTimeAsync(1000);
    lastSocket().drop();
    return { sock, view, cleanup };
  }

  test("degraded-by-outage suppresses the doomed PUT and never sets tab.error", async () => {
    vi.useFakeTimers();
    const tab = fileTab();
    resetLayout([tab]);
    const t = readTab(tab.id)!;
    const writeSpy = vi.spyOn(api, "write");
    const { view, cleanup } = await outageDegraded(t);
    expect(t.doc?.state).toBe("degraded");
    expect(isDocSavePaused(t)).toBe(true);
    // A save (Cmd+S / close-time) must NOT PUT and must NOT set tab.error
    // (which would swap the editor for the error placeholder); the edit
    // stays in the buffer for the reattach diff-push.
    await saveTab(t);
    expect(writeSpy).not.toHaveBeenCalled();
    expect(t.error).toBeNull();
    expect(t.content).toBe("hello!");
    cleanup();
    void view;
  });

  test("scheduleAutosave stays quiet during an outage, re-arms once it heals", async () => {
    vi.useFakeTimers();
    const tab = fileTab();
    const pane = resetLayout([tab]);
    const t = readTab(tab.id)!;
    const writeSpy = vi
      .spyOn(api, "write")
      .mockResolvedValue({ mtime: 2, mtime_ns: "999" });
    const { cleanup } = await outageDegraded(t);
    scheduleAutosave(pane.id, t.id);
    await vi.advanceTimersByTimeAsync(1000);
    expect(writeSpy).not.toHaveBeenCalled();
    // Heal with the original pending lineage intact; the versioned dial
    // can still receive the authority snapshot below.
    await vi.advanceTimersByTimeAsync(2000);
    const healed = lastSocket();
    healed.open();
    expect(healed.url).toContain("version=0");
    healed.frame(snap("hello"));
    await flushMicro();
    expect(t.doc?.state).toBe("attached");
    expect(isDocSavePaused(t)).toBe(true); // attached -> still paused (flush path)
    expect(healed.frames("push").length).toBeGreaterThan(0);
    expect(writeSpy).not.toHaveBeenCalled();
    cleanup();
  });

  test("a permanent stop (attach-failed) is not outage-paused; classic errors surface", async () => {
    vi.useFakeTimers();
    const tab = fileTab();
    resetLayout([tab]);
    const t = readTab(tab.id)!;
    acquireDocSession(t);
    const sock = lastSocket();
    sock.open();
    sock.frame({ type: "error", message: "no such file", reason: "attach-failed" });
    sock.drop();
    expect(t.doc?.state).toBe("degraded");
    expect(isDocSavePaused(t)).toBe(false); // retryStopped -> classic resumes
  });
});

// ---- save funnel (dirty-audit rows 1-3) --------------------------------------

describe("save funnel", () => {
  test("isDocAttached truth table (autosave suppression states)", () => {
    for (const s of ["attached", "connecting", "reconnecting"] as const) {
      expect(isDocAttached(fileTab({ doc: { state: s, peers: 0 } }))).toBe(true);
    }
    for (const s of ["degraded", "off"] as const) {
      expect(isDocAttached(fileTab({ doc: { state: s, peers: 0 } }))).toBe(false);
    }
    expect(isDocAttached(fileTab())).toBe(false);
  });

  test("attached save flushes through the session: no PUT, no ConflictModal", async () => {
    const tab = fileTab();
    resetLayout([tab]);
    const t = readTab(tab.id)!;
    const writeSpy = vi.spyOn(api, "write");
    const { sock, view, cleanup } = await attached(t, "hello");
    type(view, "!");
    await flushMicro();
    await ackLastPush(sock, 0);
    const save = saveTab(t);
    await flushMicro();
    // The authority flushes on its debounce and reports clean.
    sock.frame({ type: "flush", dirty: false, mtime_ns: "42" });
    await save;
    expect(writeSpy).not.toHaveBeenCalled();
    expect(conflictDialog.open).toBe(false);
    expect(t.error).toBeNull();
    expect(t.savedMtimeNs).toBe("42");
    expect(t.saved).toBe("hello!");
    cleanup();
  });

  test("a missing document ack through the save's quiet window withholds the PUT", async () => {
    vi.useFakeTimers();
    const tab = fileTab();
    const pane = resetLayout([tab]);
    const t = readTab(tab.id)!;
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "999" });
    const { sock, view, cleanup } = await attached(t, "hello");
    type(view, "!");
    await flushMicro();
    const saving = saveTab(t);
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + 1);
    await saving;
    expect(write, "unresolved document push must not race a PUT").not.toHaveBeenCalled();
    expect(sock.closedByClient, "the silent socket is closed and dialed again").toBe(true);
    expect(t.content).toBe("hello!");
    expect(t.saveError).toBe("Save unconfirmed: reconnecting after the server did not answer.");
    expect(t.error).toBeNull();
    expect(isDirty(t)).toBe(true);
    expect(isDocUnflushed(t.id)).toBe(true);
    const again = saveTab(t);
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + 1);
    await again;
    scheduleAutosave(pane.id, t.id);
    await vi.advanceTimersByTimeAsync(801);
    expect(write, "repeated save and autosave must stay withheld").not.toHaveBeenCalled();
    cleanup();
  });

  test("a deliberate closed frame leaves an unanswered document push unsaved", async () => {
    const tab = fileTab();
    resetLayout([tab]);
    const t = readTab(tab.id)!;
    const write = vi.spyOn(api, "write");
    const { sock, view, cleanup } = await attached(t, "hello");
    type(view, "!");
    await flushMicro();
    expect(sock.frames("push")).toHaveLength(1);
    sock.frame({ type: "closed", reason: "reset" });
    await saveTab(t);

    expect(write, "retirement cannot settle an unanswered push").not.toHaveBeenCalled();
    expect(t.doc?.state).toBe("off");
    expect(t.content).toBe("hello!");
    expect(t.saveError).toContain("last sent edits");
    expect(t.error).toBeNull();
    expect(isDirty(t)).toBe(true);
    cleanup();
  });

  test("an unresolved document save marks the replacement tab after a reorder", async () => {
    vi.useFakeTimers();
    const tab = fileTab();
    resetLayout([tab, fileTab()]);
    const t = readTab(tab.id)!;
    const write = vi.spyOn(api, "write");
    const { view, cleanup } = await attached(t, "hello");
    type(view, "!");
    await flushMicro();
    const saving = saveTab(t);
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS / 2);
    reorderTab("pane-test", t.id, 1);
    const moved = readTab(t.id)!;
    expect(moved).not.toBe(t);
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS / 2 + 1);
    await saving;
    expect({ reason: moved.saveError, dirty: isDirty(moved), buffer: moved.content }).toEqual({
      reason: "Save unconfirmed: reconnecting after the server did not answer.",
      dirty: true,
      buffer: "hello!",
    });
    expect(write).not.toHaveBeenCalled();
    cleanup();
  });

  test("a save's silent socket is closed, and the redial's snapshot recovers the edit live", async () => {
    vi.useFakeTimers();
    const tab = fileTab();
    resetLayout([tab]);
    const t = readTab(tab.id)!;
    const write = vi.spyOn(api, "write");
    const { sock, view, cleanup } = await attached(t, "hello");
    type(view, "!");
    await flushMicro();
    const saving = saveTab(t);
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + 1);
    await saving;
    expect(sock.closedByClient).toBe(true);
    expect(t.unresolvedLivePush).toBe(true);
    expect(write, "socket close cannot settle the claim").not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(500);
    const back = lastSocket();
    expect(back.url).toContain("version=0");
    back.open();
    back.frame(snap("hello", 0));
    await flushMicro();
    expect(back.frames("push")).toHaveLength(1);
    const recovered = saveTab(t);
    await ackLastPush(back, 0);
    back.frame({ type: "flush", dirty: false, mtime_ns: "9000000000" });
    await recovered;
    expect(write).not.toHaveBeenCalled();
    expect(t.saveError).toBeNull();
    expect(isDirty(t)).toBe(false);
    cleanup();
  });

  test("a slow-but-flowing funnel never degrades: frames past the quiet window keep it alive", async () => {
    vi.useFakeTimers();
    const tab = fileTab();
    resetLayout([tab]);
    const t = readTab(tab.id)!;
    const writeSpy = vi.spyOn(api, "write");
    const { sock, view, cleanup } = await attached(t, "hello");
    type(view, "!");
    await flushMicro();
    const save = saveTab(t);
    // High-RTT channel: the push confirm lands only at 3.5s, restarting
    // the quiet window...
    await vi.advanceTimersByTimeAsync(3500);
    await ackLastPush(sock, 0);
    // ...so 7s total is not a timeout; the authority's flush completes
    // the save with no degrade and no PUT.
    await vi.advanceTimersByTimeAsync(3500);
    sock.frame({ type: "flush", dirty: false, mtime_ns: "4242" });
    await save;
    expect(t.doc?.state).toBe("attached");
    expect(writeSpy).not.toHaveBeenCalled();
    expect(conflictDialog.open).toBe(false);
    expect(t.saved).toBe("hello!");
    expect(t.savedMtimeNs).toBe("4242");
    cleanup();
  });

  test("the absolute cap ends the wait on a session that streams frames without confirming: attached, the save held", async () => {
    vi.useFakeTimers();
    const tab = fileTab();
    resetLayout([tab]);
    const t = readTab(tab.id)!;
    const writeSpy = vi
      .spyOn(api, "write")
      .mockResolvedValue({ mtime: 2, mtime_ns: "999" });
    const { sock, view, cleanup } = await attached(t, "hello");
    type(view, "!");
    await flushMicro();
    await ackLastPush(sock, 0);
    const save = saveTab(t);
    // The authority keeps reporting dirty (its own disk flush never
    // lands clean): constant progress restarts the quiet window every
    // time, but the absolute cap still ends the wait.
    for (let elapsed = 0; elapsed < DOC_FLUSH_CAP_MS; elapsed += 2000) {
      sock.frame({ type: "flush", dirty: true, mtime_ns: MTIME });
      await vi.advanceTimersByTimeAsync(2000);
    }
    await save;
    expect({ state: t.doc?.state, closed: sock.closedByClient, reason: t.saveError, dirty: isDirty(t) }).toEqual({
      state: "attached",
      closed: false,
      reason: "Save unconfirmed: waiting for the server to write the document to disk.",
      dirty: true,
    });
    expect(writeSpy).not.toHaveBeenCalled();
    cleanup();
  });

  test("a flush error frame ends a pending save held, with the session attached", async () => {
    const tab = fileTab();
    resetLayout([tab]);
    const t = readTab(tab.id)!;
    const writeSpy = vi
      .spyOn(api, "write")
      .mockResolvedValue({ mtime: 2, mtime_ns: "999" });
    const { sock, view, cleanup } = await attached(t, "hello");
    type(view, "!");
    await flushMicro();
    await ackLastPush(sock, 0);
    const save = saveTab(t);
    await flushMicro();
    sock.frame({ type: "flush", dirty: true, error: "write failed" });
    await save;
    expect(writeSpy).not.toHaveBeenCalled();
    expect({ state: t.doc?.state, closed: sock.closedByClient, reason: t.saveError, dirty: isDirty(t) }).toEqual({
      state: "attached",
      closed: false,
      reason: "the server could not write it (write failed)",
      dirty: true,
    });
    cleanup();
  });

  test("a flush error keeps the editor and says the file is not saved until a flush lands", async () => {
    const tab = fileTab();
    resetLayout([tab]);
    const t = readTab(tab.id)!;
    const { sock, view, cleanup } = await attached(t, "hello");
    type(view, "!");
    await flushMicro();
    await ackLastPush(sock, 0);
    sock.frame({ type: "flush", dirty: true, error: "disk full" });
    await flushMicro();
    const failed = { error: t.error, saveError: t.saveError ?? null };
    sock.frame({ type: "flush", dirty: false, mtime_ns: "2000000000" });
    await flushMicro();
    expect({ failed, landed: t.saveError ?? null }).toEqual({
      failed: { error: null, saveError: "the server could not write it (disk full)" },
      landed: null,
    });
    cleanup();
  });

  test("a flush that lands leaves a save error the classic save wrote", async () => {
    const tab = fileTab();
    resetLayout([tab]);
    const t = readTab(tab.id)!;
    const { sock, cleanup } = await attached(t, "hello");
    t.saveError = "the classic save's reason";
    sock.frame({ type: "flush", dirty: false, mtime_ns: "2000000000" });
    await flushMicro();
    expect(t.saveError).toBe("the classic save's reason");
    cleanup();
  });

  test("scheduleAutosave's timer re-checks attachment before firing", async () => {
    vi.useFakeTimers();
    const tab = fileTab({ doc: { state: "attached", peers: 0 } });
    const pane = resetLayout([tab]);
    const t = readTab(tab.id)!;
    t.content = "hello edited";
    const writeSpy = vi
      .spyOn(api, "write")
      .mockResolvedValue({ mtime: 2, mtime_ns: "999" });
    scheduleAutosave(pane.id, t.id);
    await vi.advanceTimersByTimeAsync(1000);
    expect(writeSpy).not.toHaveBeenCalled();
    // Degraded: the same schedule now performs the classic save.
    t.doc = { state: "degraded", peers: 0 };
    scheduleAutosave(pane.id, t.id);
    await vi.advanceTimersByTimeAsync(1000);
    expect(writeSpy).toHaveBeenCalledTimes(1);
  });

  test("save and close during a fresh-dial hold stay withheld until the 30 s bound without a classic PUT", async () => {
    vi.useFakeTimers();
    const tab = fileTab();
    const pane = resetLayout([tab]);
    const t = readTab(tab.id)!;
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "9000" });
    const { sock, view, cleanup } = await attached(t, "hello");

    sock.frame({
      type: "updates",
      version: 5,
      updates: [{ clientID: "peer-1", changes: changesJSON(5, 5, 5, "!") }],
    });
    await flushMicro();
    const replacement = lastSocket();
    expect(replacement.url).not.toContain("version=");
    replacement.open();
    hello(replacement);

    type(view, "X");
    await flushMicro();
    expect(replacement.frames("push")).toHaveLength(0);

    // Explicit save past the 4 s flush quiet window stays withheld, does not
    // degrade early, and does not send a classic PUT or start a heal dial.
    const saving = saveTab(t);
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + 50);
    await saving;
    expect(write).not.toHaveBeenCalled();
    expect(sockets).toHaveLength(2);
    expect(t.doc?.state).toBe("attached");
    expect(t.saveError).toBe("Save unconfirmed: reconnecting. Your text is still in this tab.");
    expect(isDirty(t)).toBe(true);
    expect(isDocUnflushed(t.id)).toBe(true);

    // Closing the dirty tab during the hold also withholds without a classic PUT
    // and asks before discarding, naming the same save reason.
    const closing = closeTab(pane.id, t.id);
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + 50);
    expect(write).not.toHaveBeenCalled();
    expect(confirmState.open).toBe(true);
    expect(confirmState.title).toBe("Close without saving?");
    expect(confirmState.message).toContain("Save unconfirmed: reconnecting. Your text is still in this tab.");
    resolveConfirm(false);
    await closing;
    expect(readTab(t.id)).toBeDefined();

    // Typing again before the replacement snapshot arrives converges cleanly
    // with zero classic PUT and zero duplication.
    type(view, "Y");
    await flushMicro();
    replacement.frame(snap("hello", 6));
    await flushMicro();
    expect(replacement.frames("push")).toHaveLength(1);
    await ackLastPush(replacement, 6);
    replacement.frame({ type: "flush", dirty: false, mtime_ns: "9999", size: 7 });
    await flushMicro();

    expect(write).not.toHaveBeenCalled();
    expect(view.state.doc.toString()).toBe("helloXY");
    expect(t.saved).toBe("helloXY");
    expect(t.saveError).toBeNull();
    expect(isDirty(t)).toBe(false);
    cleanup();
  });

  test("a held snapshot landing right after the 4 s flush timeout does not race a classic PUT or double text", async () => {
    vi.useFakeTimers();
    const tab = fileTab();
    resetLayout([tab]);
    const t = readTab(tab.id)!;
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "9000" });
    const { sock, view, cleanup } = await attached(t, "hello");

    sock.frame({
      type: "updates",
      version: 5,
      updates: [{ clientID: "peer-1", changes: changesJSON(5, 5, 5, "!") }],
    });
    await flushMicro();
    const replacement = lastSocket();
    replacement.open();
    hello(replacement);

    type(view, "X");
    await flushMicro();
    const saving = saveTab(t);
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + 50);
    await saving;
    expect(write).not.toHaveBeenCalled();

    replacement.frame(snap("hello", 6));
    await flushMicro();
    expect(replacement.frames("push")).toHaveLength(1);
    await ackLastPush(replacement, 6);
    replacement.frame({ type: "flush", dirty: false, mtime_ns: "9999", size: 6 });
    await flushMicro();

    expect(write).not.toHaveBeenCalled();
    expect(view.state.doc.toString()).toBe("helloX");
    expect(t.saved).toBe("helloX");
    cleanup();
  });

  test("a fresh-dial hold without a prior unresolved push keeps the save past the 30 s snapshot bound, which closes the socket", async () => {
    vi.useFakeTimers();
    const tab = fileTab();
    resetLayout([tab]);
    const t = readTab(tab.id)!;
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "9000" });
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const { sock, view, cleanup } = await attached(t, "hello");

    sock.frame({
      type: "updates",
      version: 5,
      updates: [{ clientID: "peer-1", changes: changesJSON(5, 5, 5, "!") }],
    });
    await flushMicro();
    const replacement = lastSocket();
    replacement.open();
    hello(replacement);

    type(view, "X");
    await flushMicro();
    const earlySave = saveTab(t);
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + 50);
    await earlySave;
    expect(write).not.toHaveBeenCalled();
    expect(t.doc?.state).toBe("attached");

    // Past the remaining 30 s snapshot bound the socket is closed and
    // dialed again. The session has not stopped, so it keeps the save.
    await vi.advanceTimersByTimeAsync(DOC_SNAPSHOT_TIMEOUT_MS);
    expect({ state: t.doc?.state, closed: replacement.closedByClient, held: isDocSavePaused(t) }).toEqual({
      state: "degraded", closed: true, held: true,
    });
    await saveTab(t);
    expect(write).not.toHaveBeenCalled();
    expect({ reason: t.saveError, dirty: isDirty(t) }).toEqual({
      reason: "Save unconfirmed: reconnecting after the server did not answer.", dirty: true,
    });
    cleanup();
  });

  test("a versioned catch-up with an unresolved push keeps classic save withheld past the answer bound", async () => {
    vi.useFakeTimers();
    const tab = fileTab();
    resetLayout([tab]);
    const t = readTab(tab.id)!;
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "9000" });
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const { sock, view, cleanup } = await attached(t, "hello");

    type(view, "A");
    await flushMicro();
    expect(sock.frames("push")).toHaveLength(1);
    sock.drop();
    await vi.advanceTimersByTimeAsync(500);
    const replacement = lastSocket();
    expect(replacement.url).toContain("version=0");
    replacement.open();
    hello(replacement);

    const earlySave = saveTab(t);
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + 50);
    await earlySave;
    expect(write).not.toHaveBeenCalled();

    await vi.advanceTimersByTimeAsync(DOC_SNAPSHOT_TIMEOUT_MS);
    expect(t.doc?.state).toBe("degraded");
    expect(t.unresolvedLivePush).toBe(true);
    await saveTab(t);
    expect(write).not.toHaveBeenCalled();
    cleanup();
  });

  test("before the first snapshot arrives, a save is held and its window closes nothing", async () => {
    vi.useFakeTimers();
    const tab = fileTab({ content: "hello", saved: "hello" });
    resetLayout([tab]);
    const t = readTab(tab.id)!;
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "9000" });
    const session = acquireDocSession(t)!;
    const { view, cleanup } = mountEditor(t, session);
    await flushMicro();
    const s0 = lastSocket();
    s0.open();
    hello(s0);

    type(view, "X");
    await flushMicro();
    const saving = saveTab(t);
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + 50);
    await saving;

    expect(write).not.toHaveBeenCalled();
    expect({ state: t.doc?.state, closed: s0.closedByClient, reason: t.saveError, dirty: isDirty(t) }).toEqual({
      state: "connecting",
      closed: false,
      reason: "Save unconfirmed: reconnecting. Your text is still in this tab.",
      dirty: true,
    });
    cleanup();
  });

  test("before the first snapshot arrives, closing a dirty tab writes nothing and asks", async () => {
    vi.useFakeTimers();
    const tab = fileTab({ content: "hello", saved: "hello" });
    const pane = resetLayout([tab]);
    const t = readTab(tab.id)!;
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "9000" });
    const session = acquireDocSession(t)!;
    const { view, cleanup } = mountEditor(t, session);
    await flushMicro();
    const s0 = lastSocket();
    s0.open();
    hello(s0);

    type(view, "X");
    await flushMicro();
    const closing = closeTab(pane.id, t.id);
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + 50);
    expect(confirmState.open).toBe(true);
    expect(confirmState.message).toContain("Save unconfirmed: reconnecting. Your text is still in this tab.");
    resolveConfirm(false);
    await closing;

    expect(write).not.toHaveBeenCalled();
    expect(readTab(t.id)).toBeDefined();
    cleanup();
  });

  test("a first-attach timeout followed by a refused upgrade before any frame still permits subsequent classic saves", async () => {
    vi.useFakeTimers();
    const tab = fileTab({ content: "hello", saved: "hello" });
    resetLayout([tab]);
    const t = readTab(tab.id)!;
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "9000" });
    const session = acquireDocSession(t)!;
    const { view, cleanup } = mountEditor(t, session);
    await flushMicro();

    // First dial times out with no frames -> redial starts.
    await vi.advanceTimersByTimeAsync(DOC_ATTACH_TIMEOUT_MS + 600);
    const s1 = lastSocket();
    type(view, "X");
    await flushMicro();

    const firstSave = saveTab(t);
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + 50);
    await firstSave;

    // Server refuses the second upgrade before any frame -> capability probe sets "off".
    s1.drop();
    expect(t.doc?.state).toBe("off");
    expect(t.unresolvedLivePush ?? false).toBe(false);

    type(view, "Y");
    await flushMicro();
    // The write names the text it is based on, the tab's saved text.
    const base = t.saved;
    await saveTab(t);
    expect(write).toHaveBeenLastCalledWith("notes/a.md", "helloXY", expect.anything(), expect.anything(), null, base);
    cleanup();
  });

  test("destroying a session after a hold-withheld save releases the gate so classic save writes", async () => {
    vi.useFakeTimers();
    const tab = fileTab();
    resetLayout([tab]);
    const t = readTab(tab.id)!;
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "9000" });
    const { sock, view, cleanup } = await attached(t, "hello");

    sock.frame({
      type: "updates",
      version: 5,
      updates: [{ clientID: "peer-1", changes: changesJSON(5, 5, 5, "!") }],
    });
    await flushMicro();
    const replacement = lastSocket();
    replacement.open();
    hello(replacement);

    type(view, "X");
    await flushMicro();
    const saving = saveTab(t);
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + 50);
    await saving;
    expect(write).not.toHaveBeenCalled();
    // The hold marks the save, and no push: none was sent.
    expect({ push: t.unresolvedLivePush ?? false, save: t.unresolvedLiveSave }).toEqual({ push: false, save: true });

    // Session is released (e.g., mode left source/wysiwyg or linger expired).
    // X was never sent, so the tab's text is not known written: the mark
    // stays, says why, and holds no classic save.
    releaseDocSession(t.id, { immediate: true });
    expect({ push: t.unresolvedLivePush ?? false, save: t.unresolvedLiveSave }).toEqual({ push: false, save: true });
    expect(t.saveError).toBe(DOC_SAVE_SENTENCES.stoppedUnpushed);

    await saveTab(t);
    expect(write).toHaveBeenCalledTimes(1);
    expect(write.mock.calls[0]?.[1]).toBe("helloX");
    expect({ save: t.unresolvedLiveSave, line: t.saveError }).toEqual({ save: false, line: null });
    cleanup();
  });

  test("destroying a session while a save is awaiting a redial hold releases onto classic PUT without resurrecting tab.doc", async () => {
    vi.useFakeTimers();
    const tab = fileTab();
    resetLayout([tab]);
    const t = readTab(tab.id)!;
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "9000" });
    const { sock, view, cleanup } = await attached(t, "hello");

    sock.frame({
      type: "updates",
      version: 5,
      updates: [{ clientID: "peer-1", changes: changesJSON(5, 5, 5, "!") }],
    });
    await flushMicro();
    const replacement = lastSocket();
    replacement.open();
    hello(replacement);

    type(view, "X");
    await flushMicro();
    const saving = saveTab(t);
    await vi.advanceTimersByTimeAsync(500);
    releaseDocSession(t.id, { immediate: true });
    await saving;

    expect(t.doc).toBeUndefined();
    expect(t.unresolvedLivePush ?? false).toBe(false);
    expect(write).toHaveBeenCalledTimes(1);
    expect(write.mock.calls[0]?.[1]).toBe("helloX");
    cleanup();
  });

  test("saving a clean tab during a redial hold and then re-acquiring a new session does not raise a text choice", async () => {
    vi.useFakeTimers();
    const tab = fileTab();
    resetLayout([tab]);
    const t = readTab(tab.id)!;
    const { sock, cleanup } = await attached(t, "hello");

    sock.frame({
      type: "updates",
      version: 5,
      updates: [{ clientID: "peer-1", changes: changesJSON(5, 5, 5, "!") }],
    });
    await flushMicro();
    const replacement = lastSocket();
    replacement.open();
    hello(replacement);

    // Save on a clean tab during the hold, then release the session before snapshot.
    const saving = saveTab(t);
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + 50);
    await saving;
    cleanup();
    releaseDocSession(t.id, { immediate: true });

    // New session attaches and sees a changed authority on a buffer nobody edited:
    // must adopt quietly with no conflict prompt.
    const nextSession = acquireDocSession(t)!;
    const mounted2 = mountEditor(t, nextSession);
    await flushMicro();
    const sNext = lastSocket();
    sNext.open();
    hello(sNext);
    sNext.frame(snap("hello!", 6));
    await flushMicro();

    expect(conflictDialog.open).toBe(false);
    expect(t.doc?.firstAttachChoice).toBe(false);
    expect(mounted2.view.state.doc.toString()).toBe("hello!");
    expect(t.saved).toBe("hello!");
    mounted2.cleanup();
  });

  test("destroying a session with no editor attached while a clean save waits for flush does not leave the tab unsaveable", async () => {
    vi.useFakeTimers();
    const tab = fileTab({ content: "hello", saved: "hello" });
    resetLayout([tab]);
    const t = readTab(tab.id)!;
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "9000" });

    // Adopt a dirty-authority snapshot with no editor bound: firstAttachBase is
    // set, collabInstalled is false, and flush() waits for the authority flush.
    const session = acquireDocSession(t)!;
    expect(session).not.toBeNull();
    const s0 = lastSocket();
    s0.open();
    hello(s0);
    s0.frame(snap("hello", 0, { dirty: true }));
    await flushMicro();
    expect(t.doc?.state).toBe("attached");

    const saving = saveTab(t);
    await vi.advanceTimersByTimeAsync(100);
    releaseDocSession(t.id, { immediate: true });
    await saving;

    expect(t.doc).toBeUndefined();
    expect(t.unresolvedLivePush ?? false).toBe(false);
    expect(t.saveError).toBeNull();
    expect(write).toHaveBeenCalledTimes(1);
    expect(write.mock.calls[0]?.[1]).toBe("hello");

    // A later edit and save must also write cleanly via classic PUT.
    t.content = "helloX";
    await saveTab(t);
    expect(write).toHaveBeenCalledTimes(2);
    expect(write.mock.calls[1]?.[1]).toBe("helloX");
  });

  test("closing a tab after a hold-withheld save while its redial is unanswered keeps the hold's claim in the closed-tab record on reopen, and the reopened tab's next session ends it with nothing asked; a real unresolved push survives too", async () => {
    vi.useFakeTimers();
    const tab = fileTab({ id: "hold-reopen", content: "hello", saved: "hello" });
    const pane = resetLayout([tab]);
    const t = readTab(tab.id)!;
    const { sock, cleanup } = await attached(t, "hello");

    sock.frame({
      type: "updates",
      version: 5,
      updates: [{ clientID: "peer-1", changes: changesJSON(5, 5, 5, "!") }],
    });
    await flushMicro();
    const replacement = lastSocket();
    replacement.open();
    hello(replacement);

    // Save on a clean tab during the redial hold -> the save is marked held.
    const earlySave = saveTab(t);
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + 50);
    await earlySave;
    expect({ push: t.unresolvedLivePush ?? false, save: t.unresolvedLiveSave }).toEqual({ push: false, save: true });

    // Close the tab ("Close without saving"), then reopen it from the closed-tab record.
    const closing = closeTab(pane.id, t.id);
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + 50);
    expect(confirmState.open).toBe(true);
    resolveConfirm(true);
    await closing;
    cleanup();
    expect(readTab(t.id)).toBeUndefined();

    // What the server did after the socket was lost is not known: the tab
    // reopens unsaved, and says why.
    expect(reopenClosedTab()).toBe(true);
    const reopened = readTab(t.id)!;
    expect(reopened).toBeDefined();
    expect(reopened.unresolvedLivePush ?? false).toBe(false);
    expect(reopened.unresolvedLiveSave ?? false).toBe(true);
    expect(reopened.saveError).toBe(DOC_SAVE_SENTENCES.stoppedUnwritten);
    expect(isDirty(reopened)).toBe(true);

    // Attaching a new session with a changed authority adopts quietly without
    // prompting: the server had said it wrote the tab's text before the
    // socket was lost. Its clean snapshot ends the mark.
    const nextSession = acquireDocSession(reopened)!;
    const mounted2 = mountEditor(reopened, nextSession);
    await flushMicro();
    const sNext = lastSocket();
    sNext.open();
    hello(sNext);
    sNext.frame(snap("hello!", 6));
    await flushMicro();
    expect(conflictDialog.open).toBe(false);
    expect(mounted2.view.state.doc.toString()).toBe("hello!");
    expect({ mark: reopened.unresolvedLiveSave ?? false, line: reopened.saveError ?? null, dirty: isDirty(reopened) }).toEqual({
      mark: false, line: null, dirty: false,
    });
    mounted2.cleanup();
    resetDocSyncForTests();
    clearRecentlyClosedTabsForTest();

    // Control: a REAL unresolved live push (push sent, socket dropped before ack)
    // must still survive into the closed-tab record on reopen.
    const realTab = fileTab({ id: "real-reopen", content: "hello", saved: "hello" });
    const pane2 = resetLayout([realTab]);
    const rt = readTab(realTab.id)!;
    const realRes = await attached(rt, "hello");
    type(realRes.view, "A");
    await flushMicro();
    realRes.sock.drop();
    expect(rt.unresolvedLivePush).toBe(true);

    const closingReal = closeTab(pane2.id, rt.id);
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + 2_500);
    expect(confirmState.open).toBe(true);
    resolveConfirm(true);
    await closingReal;
    realRes.cleanup();
    expect(readTab(rt.id)).toBeUndefined();

    expect(reopenClosedTab()).toBe(true);
    const reopenedReal = readTab(rt.id)!;
    expect(reopenedReal.unresolvedLivePush).toBe(true);
  });

  test("forced pane close detaches the live session before recording the closed tab, so the record carries what its end left: a hold's claim while the redial is unanswered stays on reopen", async () => {
    vi.useFakeTimers();
    const tab = fileTab({ id: "pane-hold-reopen", content: "hello", saved: "hello" });
    const pane = resetLayout([tab]);
    const t = readTab(tab.id)!;
    const { sock, cleanup } = await attached(t, "hello");

    sock.frame({
      type: "updates",
      version: 5,
      updates: [{ clientID: "peer-1", changes: changesJSON(5, 5, 5, "!") }],
    });
    await flushMicro();
    const replacement = lastSocket();
    replacement.open();
    hello(replacement);

    const earlySave = saveTab(t);
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + 50);
    await earlySave;
    expect({ push: t.unresolvedLivePush ?? false, save: t.unresolvedLiveSave }).toEqual({ push: false, save: true });

    // Forced pane close runs dropTabsById(..., true).
    await closePane(pane.id, { force: true });
    cleanup();
    expect(readTab(t.id)).toBeUndefined();

    expect(reopenClosedTab()).toBe(true);
    const reopened = readTab(t.id)!;
    expect(reopened.unresolvedLivePush ?? false).toBe(false);
    expect(reopened.unresolvedLiveSave ?? false).toBe(true);
    expect(reopened.saveError).toBe(DOC_SAVE_SENTENCES.stoppedUnwritten);
  });

  test("forced close with a push in flight records the unresolved claim until a reopened session's first snapshot reconciles and clears the reason", async () => {
    // Authority had applied the in-flight push ("helloA"): first snapshot adopts
    // without re-pushing and clears both claim and reason text.
    const tabApplied = fileTab({ id: "force-reopen-applied", content: "hello", saved: "hello" });
    const pane1 = resetLayout([tabApplied]);
    const t1 = readTab(tabApplied.id)!;
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "9000" });
    const res1 = await attached(t1, "hello");
    type(res1.view, "A");
    await flushMicro();
    expect(res1.sock.frames("push")).toHaveLength(1);

    await closeTab(pane1.id, t1.id, { force: true });
    res1.cleanup();
    expect(reopenClosedTab()).toBe(true);
    const reopened1 = readTab(t1.id)!;
    expect(reopened1.unresolvedLivePush).toBe(true);
    // Before any new session attaches, saving must withhold classic PUT rather
    // than racing an unknown push on the authority.
    await saveTab(reopened1);
    expect(write).not.toHaveBeenCalled();

    const s1 = acquireDocSession(reopened1)!;
    const m1 = mountEditor(reopened1, s1);
    await flushMicro();
    const sock1 = lastSocket();
    sock1.open();
    hello(sock1);
    sock1.frame(snap("helloA", 1));
    await flushMicro();
    expect(m1.view.state.doc.toString()).toBe("helloA");
    expect(sock1.frames("push")).toHaveLength(0);
    expect(reopened1.unresolvedLivePush).toBe(false);
    expect(reopened1.unresolvedLiveSave).toBe(false);
    expect(reopened1.saveError).toBeNull();
    m1.cleanup();
    resetDocSyncForTests();
    clearRecentlyClosedTabsForTest();

    // Authority still at the prior version ("hello", v0): the prior socket's
    // packet may still land, so the reopened session holds local edits behind
    // the explicit choice instead of re-pushing under a new client ID.
    const tabUnapplied = fileTab({ id: "force-reopen-unapplied", content: "hello", saved: "hello" });
    const pane2 = resetLayout([tabUnapplied]);
    const t2 = readTab(tabUnapplied.id)!;
    const res2 = await attached(t2, "hello");
    type(res2.view, "A");
    await flushMicro();
    expect(res2.sock.frames("push")).toHaveLength(1);

    await closeTab(pane2.id, t2.id, { force: true });
    res2.cleanup();
    expect(reopenClosedTab()).toBe(true);
    const reopened2 = readTab(t2.id)!;
    expect(reopened2.unresolvedLivePush).toBe(true);
    await saveTab(reopened2);
    expect(reopened2.unresolvedLiveSave).toBe(true);

    const s2 = acquireDocSession(reopened2)!;
    const m2 = mountEditor(reopened2, s2);
    await flushMicro();
    const sock2 = lastSocket();
    sock2.open();
    hello(sock2);
    sock2.frame(snap("hello", 0));
    await flushMicro();
    expect(sock2.frames("push")).toHaveLength(0);
    expect(s2.firstAttachChoicePending()).toBe(true);
    expect(reopened2.doc?.choiceReason).toBe("unconfirmed");
    expect(reopened2.unresolvedLivePush).toBe(true);
    expect(reopened2.unresolvedLiveSave).toBe(true);
    expect(reopened2.saveError).toBe("Saving paused: choose which text to keep.");
    m2.cleanup();
  });

  test("a save whose 4 s wait spans the 30 s snapshot bound is held when the bound closes the socket", async () => {
    vi.useFakeTimers();
    const tab = fileTab();
    resetLayout([tab]);
    const t = readTab(tab.id)!;
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "9000" });
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const { sock, view, cleanup } = await attached(t, "hello");

    sock.frame({
      type: "updates",
      version: 5,
      updates: [{ clientID: "peer-1", changes: changesJSON(5, 5, 5, "!") }],
    });
    await flushMicro();
    const replacement = lastSocket();
    replacement.open();
    hello(replacement);

    type(view, "X");
    await flushMicro();
    await vi.advanceTimersByTimeAsync(DOC_SNAPSHOT_TIMEOUT_MS - 1_500);
    const saving = saveTab(t);
    await vi.advanceTimersByTimeAsync(1_600);
    await saving;

    expect({ state: t.doc?.state, closed: replacement.closedByClient, reason: t.saveError, dirty: isDirty(t) }).toEqual({
      state: "degraded",
      closed: true,
      reason: "Save unconfirmed: reconnecting after the server did not answer.",
      dirty: true,
    });
    expect(write).not.toHaveBeenCalled();
    cleanup();
  });

  test("a 30 s snapshot bound firing on an already-degraded session closes the socket and keeps the hold", async () => {
    vi.useFakeTimers();
    const tab = fileTab();
    resetLayout([tab]);
    const t = readTab(tab.id)!;
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "9000" });
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const { sock, view, cleanup } = await attached(t, "hello");

    sock.frame({
      type: "updates",
      version: 5,
      updates: [{ clientID: "peer-1", changes: changesJSON(5, 5, 5, "!") }],
    });
    await flushMicro();
    const replacement = lastSocket();
    replacement.open();
    hello(replacement);

    type(view, "X");
    await flushMicro();
    const earlySave = saveTab(t);
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + 50);
    await earlySave;
    expect(write).not.toHaveBeenCalled();
    expect({ push: t.unresolvedLivePush ?? false, save: t.unresolvedLiveSave }).toEqual({ push: false, save: true });

    // Unbind the editor (keeping the session alive) and drop past reconnect grace so
    // onSocketClosed sets status="degraded". With no bound view, the next
    // reconnect's open stays "degraded" and hello arms the 30 s bound.
    cleanup();
    replacement.drop();
    await vi.advanceTimersByTimeAsync(500);
    lastSocket().drop();
    await vi.advanceTimersByTimeAsync(1_000);
    lastSocket().drop();
    expect(t.doc?.state).toBe("degraded");
    expect({ push: t.unresolvedLivePush ?? false, save: t.unresolvedLiveSave }).toEqual({ push: false, save: true });

    // Next reconnect opens and sends hello (arming 30 s bound while already degraded), then stays silent.
    await vi.advanceTimersByTimeAsync(2_000);
    const late = lastSocket();
    expect(late.closedByClient).toBe(false);
    late.open();
    hello(late);
    expect(t.doc?.state).toBe("degraded");
    await vi.advanceTimersByTimeAsync(DOC_SNAPSHOT_TIMEOUT_MS + 50);

    // The bound closes the socket for another dial and hands nothing to
    // the classic path: the session keeps the save and the tab its mark.
    expect(late.closedByClient).toBe(true);
    expect({ push: t.unresolvedLivePush ?? false, save: t.unresolvedLiveSave }).toEqual({ push: false, save: true });
    await saveTab(t);
    expect(write).not.toHaveBeenCalled();
    expect(isDirty(t)).toBe(true);
  });

  test("a closed frame during a redial hold releases a hold-only save gate so classic PUT writes", async () => {
    vi.useFakeTimers();
    const tab = fileTab();
    resetLayout([tab]);
    const t = readTab(tab.id)!;
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "9000" });
    const { sock, view, cleanup } = await attached(t, "hello");

    sock.frame({
      type: "updates",
      version: 5,
      updates: [{ clientID: "peer-1", changes: changesJSON(5, 5, 5, "!") }],
    });
    await flushMicro();
    const replacement = lastSocket();
    replacement.open();
    hello(replacement);

    type(view, "X");
    await flushMicro();
    const earlySave = saveTab(t);
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + 50);
    await earlySave;
    expect(write).not.toHaveBeenCalled();
    expect({ push: t.unresolvedLivePush ?? false, save: t.unresolvedLiveSave }).toEqual({ push: false, save: true });

    replacement.frame({ type: "closed", reason: "reset" });
    expect(t.doc?.state).toBe("off");
    // X was never sent: the mark stays until the classic save writes it.
    expect({ push: t.unresolvedLivePush ?? false, save: t.unresolvedLiveSave }).toEqual({ push: false, save: true });
    await saveTab(t);
    expect(write).toHaveBeenCalledTimes(1);
    expect(write.mock.calls[0]?.[1]).toBe("helloX");
    expect(t.unresolvedLiveSave).toBe(false);
    cleanup();
  });

  test("a new session degrading before its first snapshot does not clear a prior session's real unresolved push", async () => {
    vi.useFakeTimers();
    const tab = fileTab();
    resetLayout([tab]);
    const t = readTab(tab.id)!;
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "9000" });
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const { sock, view, cleanup } = await attached(t, "hello");

    type(view, "A");
    await flushMicro();
    sock.drop();
    expect(t.unresolvedLivePush).toBe(true);
    cleanup();
    releaseDocSession(t.id, { immediate: true });
    expect(t.unresolvedLivePush).toBe(true);

    // Acquire a second session whose first dial times out at 30 s before any snapshot:
    // degrading must NOT wipe out the prior session's unresolvedLivePush claim.
    acquireDocSession(t);
    const s2 = lastSocket();
    s2.open();
    hello(s2);
    await vi.advanceTimersByTimeAsync(DOC_SNAPSHOT_TIMEOUT_MS + 50);

    expect(t.doc?.state).toBe("degraded");
    expect(t.unresolvedLivePush).toBe(true);
    await saveTab(t);
    expect(write).not.toHaveBeenCalled();
  });

  test("a clean non-dirty snapshot clears a hold-withheld save error, while a dirty snapshot keeps it until flush", async () => {
    vi.useFakeTimers();
    // Clean tab: snapshot with dirty=false and no local edits clears the hold error with no flush frame.
    const cleanTab = fileTab({ id: "clean-hold" });
    resetLayout([cleanTab]);
    const tc = readTab(cleanTab.id)!;
    const cleanRes = await attached(tc, "hello");
    cleanRes.sock.frame({
      type: "updates",
      version: 5,
      updates: [{ clientID: "peer-1", changes: changesJSON(5, 5, 5, "!") }],
    });
    await flushMicro();
    const repClean = lastSocket();
    repClean.open();
    hello(repClean);
    const cleanSave = saveTab(tc);
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + 50);
    await cleanSave;
    expect(tc.saveError).toBe("Save unconfirmed: reconnecting. Your text is still in this tab.");

    repClean.frame(snap("hello", 6));
    await flushMicro();
    expect(tc.saveError).toBeNull();
    expect(isDirty(tc)).toBe(false);
    cleanRes.cleanup();
    resetDocSyncForTests();

    // Dirty tab: snapshot pushes local edit "X", so saveError must remain until ack + flush land.
    const dirtyTab = fileTab({ id: "dirty-hold" });
    resetLayout([dirtyTab]);
    const td = readTab(dirtyTab.id)!;
    const dirtyRes = await attached(td, "hello");
    dirtyRes.sock.frame({
      type: "updates",
      version: 5,
      updates: [{ clientID: "peer-1", changes: changesJSON(5, 5, 5, "!") }],
    });
    await flushMicro();
    const repDirty = lastSocket();
    repDirty.open();
    hello(repDirty);
    type(dirtyRes.view, "X");
    await flushMicro();
    const dirtySave = saveTab(td);
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + 50);
    await dirtySave;
    expect(td.saveError).toBe("Save unconfirmed: reconnecting. Your text is still in this tab.");

    repDirty.frame(snap("hello", 6));
    await flushMicro();
    expect(repDirty.frames("push")).toHaveLength(1);
    expect(td.saveError, "must keep saveError while local edit X is still unconfirmed/unflushed").toBe(
      "Save unconfirmed: checking whether the last sent edits reached the server.",
    );
    expect(td.unresolvedLiveSave).toBe(true);

    await ackLastPush(repDirty, 6);
    repDirty.frame({ type: "flush", dirty: false, mtime_ns: "9999", size: 6 });
    await flushMicro();
    expect(td.saveError).toBeNull();
    expect(td.unresolvedLiveSave).toBe(false);
    dirtyRes.cleanup();
  });

  test("a redial snapshot that already applied and flushed an earlier unresolved push clears the reason and dirty state, while an unflushed snapshot keeps them until flush", async () => {
    vi.useFakeTimers();
    // Case 1: server applied and flushed ("helloA", dirty: false).
    const tabFlushed = fileTab({ id: "redial-retired-flushed", content: "hello", saved: "hello" });
    resetLayout([tabFlushed]);
    const tf = readTab(tabFlushed.id)!;
    const res1 = await attached(tf, "hello");
    type(res1.view, "A");
    await flushMicro();
    expect(res1.sock.frames("push")).toHaveLength(1);
    res1.sock.drop();
    expect(tf.unresolvedLivePush).toBe(true);
    expect(tf.unresolvedLiveSave).toBe(true);
    expect(tf.saveError).toBe("Save unconfirmed: reconnecting. Your text is still in this tab.");

    await vi.advanceTimersByTimeAsync(500);
    const rep1 = lastSocket();
    expect(rep1.url).toContain("version=0");
    rep1.open();
    hello(rep1);
    rep1.frame(snap("helloA", 1, { dirty: false }));
    await flushMicro();

    expect(res1.view.state.doc.toString()).toBe("helloA");
    expect(rep1.frames("push")).toHaveLength(0);
    expect(tf.unresolvedLivePush).toBe(false);
    expect(tf.unresolvedLiveSave).toBe(false);
    expect(tf.saveError).toBeNull();
    expect(isDirty(tf)).toBe(false);
    res1.cleanup();
    resetDocSyncForTests();

    // Case 2: server applied ("helloA") but has NOT flushed to disk yet (dirty: true).
    const tabUnflushed = fileTab({ id: "redial-retired-unflushed", content: "hello", saved: "hello" });
    resetLayout([tabUnflushed]);
    const tu = readTab(tabUnflushed.id)!;
    const res2 = await attached(tu, "hello");
    type(res2.view, "A");
    await flushMicro();
    res2.sock.drop();
    expect(tu.unresolvedLivePush).toBe(true);

    await vi.advanceTimersByTimeAsync(500);
    const rep2 = lastSocket();
    rep2.open();
    hello(rep2);
    rep2.frame(snap("helloA", 1, { dirty: true }));
    await flushMicro();

    expect(tu.unresolvedLivePush).toBe(false);
    expect(tu.unresolvedLiveSave).toBe(true);
    expect(tu.saveError).toBe("Save unconfirmed: waiting for the server to write the document to disk.");

    rep2.frame({ type: "flush", dirty: false, mtime_ns: "9999", size: 6 });
    await flushMicro();
    expect(tu.unresolvedLiveSave).toBe(false);
    expect(tu.saveError).toBeNull();
    expect(isDirty(tu)).toBe(false);
    res2.cleanup();
  });
});

// ---- dirty/saved consumer audit ----------------------------------------------

describe("dirty consumers", () => {
  test("mirrorToSiblings skips attached siblings (their sync arrives as updates)", async () => {
    const origin = fileTab({ id: "origin", content: "classic edit", saved: "old" });
    const sibling = fileTab({
      id: "sibling",
      content: "authority text",
      saved: "authority text",
      doc: { state: "attached", peers: 1 },
    });
    resetLayout([origin, sibling]);
    const o = readTab("origin")!;
    const s = readTab("sibling")!;
    vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "999" });
    await saveTab(o);
    expect(o.saved).toBe("classic edit");
    // The attached sibling was NOT forked from its confirmed shadow.
    expect(s.content).toBe("authority text");
    expect(s.saved).toBe("authority text");
  });

  test("empty-file discard on close releases the doc session BEFORE the remove", async () => {
    // A tab that never held text: opened empty, clean and empty still.
    const tab = fileTab({ content: "", saved: "", openedEmpty: true });
    const pane = resetLayout([tab]);
    const t = readTab(tab.id)!;
    const session = acquireDocSession(t);
    expect(session).not.toBeNull();
    let sessionAtRemove: DocSession | undefined = session!;
    vi.spyOn(api, "remove").mockImplementation(async () => {
      sessionAtRemove = docSessionFor(t.id);
    });
    await closeTab(pane.id, t.id);
    expect(sessionAtRemove).toBeUndefined();
    expect(readTab(tab.id)).toBeUndefined();
  });

  test("flagExternalChange no-ops while attached (no banner, live merge)", () => {
    const tab = fileTab({ doc: { state: "attached", peers: 0 } });
    resetLayout([tab]);
    flagExternalChange(tab.id);
    expect(readTab(tab.id)?.externalChange).toBeFalsy();
    readTab(tab.id)!.doc = { state: "degraded", peers: 0 };
    flagExternalChange(tab.id);
    expect(readTab(tab.id)?.externalChange).toBe(true);
  });

  test("scheduleMissingFileCheck no-ops while attached (the removed frame owns it)", async () => {
    vi.useFakeTimers();
    const tab = fileTab({ doc: { state: "attached", peers: 0 } });
    resetLayout([tab]);
    const readSpy = vi.spyOn(api, "readStream");
    scheduleMissingFileCheck(tab.id, tab.path);
    await vi.advanceTimersByTimeAsync(500);
    expect(readSpy).not.toHaveBeenCalled();
    expect(readTab(tab.id)?.fileMissing).toBeNull();
  });

  test("the removed frame routes into the missing-file machinery", async () => {
    const tab = fileTab();
    resetLayout([tab]);
    const t = readTab(tab.id)!;
    const { sock, cleanup } = await attached(t, "hello");
    sock.frame({ type: "removed" });
    await flushMicro();
    expect(t.fileMissing).not.toBeNull();
    expect(t.savedMtimeNs).toBeNull();
    expect(t.savedMtime).toBeNull();
    cleanup();
  });
});

// ---- presence -----------------------------------------------------------------

describe("presence", () => {
  test("peer cursors drive the tab peers count; self-window frames do not", async () => {
    const tab = fileTab();
    const { sock, view, cleanup } = await attached(tab, "hello");
    sock.frame({ type: "cursor", id: 1, w: "peer-win", anchor: 2, head: 2, version: 0 });
    await flushMicro();
    expect(tab.doc?.peers).toBe(1);
    expect(peersIn(view.state).size).toBe(1);
    // Another pane of THIS window is not a peer.
    sock.frame({
      type: "cursor",
      id: 2,
      w: sessionWindowId(),
      anchor: 0,
      head: 0,
      version: 0,
    });
    await flushMicro();
    expect(tab.doc?.peers).toBe(1);
    expect(peersIn(view.state).size).toBe(1);
    sock.frame({ type: "cursor-gone", id: 1 });
    await flushMicro();
    expect(tab.doc?.peers).toBe(0);
    expect(peersIn(view.state).size).toBe(0);
    cleanup();
  });

  test("snapshot cursors seed the presence field", async () => {
    const tab = fileTab();
    const { view, cleanup } = await attached(tab, "hello");
    const sock = lastSocket();
    sock.frame(
      snap("hello", 0, {
        cursors: [{ id: 9, w: "peer-win", anchor: 1, head: 3, version: 0 }],
      }),
    );
    await flushMicro();
    expect(tab.doc?.peers).toBe(1);
    expect(peersIn(view.state).size).toBe(1);
    cleanup();
  });

  test("outbound cursor frames are trailing-edge throttled", async () => {
    vi.useFakeTimers();
    const tab = fileTab();
    const { sock, view, cleanup } = await attached(tab, "hello");
    view.dispatch({ selection: { anchor: 1 } });
    view.dispatch({ selection: { anchor: 2 } });
    view.dispatch({ selection: { anchor: 3 } });
    expect(sock.frames("cursor")).toHaveLength(0);
    await vi.advanceTimersByTimeAsync(150);
    const cursors = sock.frames("cursor");
    expect(cursors).toHaveLength(1);
    expect(cursors[0]).toMatchObject({ type: "cursor", anchor: 3, head: 3 });
    cleanup();
  });
});

// ---- lifecycle ------------------------------------------------------------------

describe("lifecycle", () => {
  test("release lingers; re-acquire within the window keeps the session", async () => {
    vi.useFakeTimers();
    const tab = fileTab();
    const session = acquireDocSession(tab)!;
    releaseDocSession(tab.id);
    await vi.advanceTimersByTimeAsync(DOC_RELEASE_LINGER_MS - 100);
    expect(acquireDocSession(tab)).toBe(session);
    await vi.advanceTimersByTimeAsync(DOC_RELEASE_LINGER_MS * 4);
    expect(docSessionFor(tab.id)).toBe(session);
    releaseDocSession(tab.id);
    await vi.advanceTimersByTimeAsync(DOC_RELEASE_LINGER_MS + 50);
    expect(docSessionFor(tab.id)).toBeUndefined();
    expect(lastSocket().closedByClient).toBe(true);
    expect(tab.doc).toBeUndefined();
  });

  test("session token is stable across re-acquire, distinct across sessions", () => {
    // The editor memoizes its per-mount extension on `${token}:${mode}`;
    // a re-acquire (editor remount within the linger) must keep the same
    // token so the extension is not re-minted, while a genuinely new
    // session gets a fresh token.
    const tab = fileTab();
    const s1 = acquireDocSession(tab)!;
    const t1 = s1.token;
    expect(acquireDocSession(tab)!.token).toBe(t1); // re-acquire: same
    s1.release({ immediate: true });
    const s2 = acquireDocSession(fileTab())!;
    expect(s2.token).not.toBe(t1); // new session: distinct
  });

  test("immediate release destroys now", () => {
    const tab = fileTab();
    acquireDocSession(tab);
    releaseDocSession(tab.id, { immediate: true });
    expect(docSessionFor(tab.id)).toBeUndefined();
    expect(lastSocket().closedByClient).toBe(true);
  });
});

// ---- convergence through a pure-TS authority -----------------------------------

/// A minimal chan-server doc authority: version-gated pushes, full
/// echo broadcast (sender included), push-ok after the broadcast on
/// the same socket, push-stale on version mismatch. Pumped manually so
/// tests control interleaving.
class Authority {
  version = 0;
  clients: FakeSocket[] = [];
  private pumped = new Map<FakeSocket, number>();

  attach(sock: FakeSocket, doc: string): void {
    this.clients.push(sock);
    this.pumped.set(sock, sock.sent.length);
    sock.open();
    sock.frame(snap(doc, this.version));
  }

  /// Process every unhandled client->server frame on `sock`.
  pump(sock: FakeSocket): void {
    const from = this.pumped.get(sock) ?? 0;
    const frames = sock.sent.slice(from).map((s) => JSON.parse(s));
    this.pumped.set(sock, sock.sent.length);
    for (const f of frames) {
      if (f.type !== "push") continue;
      if (f.version !== this.version) {
        sock.frame({ type: "push-stale", version: this.version });
        continue;
      }
      const base = this.version;
      this.version += (f.updates as unknown[]).length;
      for (const c of this.clients) {
        c.frame({ type: "updates", version: base, updates: f.updates });
      }
      sock.frame({ type: "push-ok", version: this.version });
    }
  }
}

describe("convergence", () => {
  test("two editors on one path converge, including a concurrent-stale round", async () => {
    const authority = new Authority();
    const tabA = fileTab({ id: "conv-a", content: "base", saved: "base" });
    const tabB = fileTab({ id: "conv-b", content: "base", saved: "base" });

    const sessionA = acquireDocSession(tabA)!;
    const sockA = lastSocket();
    const a = mountEditor(tabA, sessionA);
    const sessionB = acquireDocSession(tabB)!;
    const sockB = lastSocket();
    const b = mountEditor(tabB, sessionB);
    await flushMicro();
    authority.attach(sockA, "base");
    authority.attach(sockB, "base");
    await flushMicro();
    expect(tabA.doc?.state).toBe("attached");
    expect(tabB.doc?.state).toBe("attached");

    // Sequential edits from both sides.
    type(a.view, "A", 0);
    await flushMicro();
    authority.pump(sockA);
    await flushMicro();
    type(b.view, "B"); // at end
    await flushMicro();
    authority.pump(sockB);
    await flushMicro();
    expect(a.view.state.doc.toString()).toBe("AbaseB");
    expect(b.view.state.doc.toString()).toBe("AbaseB");

    // Concurrent edits: both push at the same version; B goes stale,
    // rebases over A's broadcast, re-pushes.
    type(a.view, "1", 0);
    type(b.view, "2"); // at end
    await flushMicro();
    authority.pump(sockA); // A accepted + broadcast
    await flushMicro();
    authority.pump(sockB); // B stale -> latch -> rebase -> re-push
    await flushMicro();
    authority.pump(sockB); // accept B's rebased push
    await flushMicro();

    const docA = a.view.state.doc.toString();
    const docB = b.view.state.doc.toString();
    expect(docA).toBe(docB);
    expect(docA).toBe("1AbaseB2");
    expect(tabA.saved).toBe(docA);
    expect(tabB.saved).toBe(docB);

    a.cleanup();
    b.cleanup();
  });
});

// ---- conflicts --------------------------------------------------------------

describe("conflicts", () => {
  test("a held conflicted snapshot cannot resolve disk with the local buffer absent", async () => {
    const tab = fileTab({ content: "hello!", saved: "hello" });
    resetLayout([tab]);
    const live = readTab(tab.id)!;
    const resolve = vi.spyOn(api, "resolveSessionConflict");
    const session = acquireDocSession(live)!;
    const { cleanup } = mountEditor(live, session);
    const sock = lastSocket();
    sock.open();
    sock.frame({ ...snap("hello there", 0, { dirty: true }), conflicted: true });
    await flushMicro();
    expect(live.doc?.firstAttachChoice).toBe(true);
    expect(live.diskConflicted).toBe(false);
    await overwriteDiskConflict(live.id);
    expect(resolve).not.toHaveBeenCalled();
    expect(live.content).toBe("hello!");
    expect(sock.frames("push")).toHaveLength(0);
    await overwriteConflictedTab();
    expect(sock.frames("push")).toHaveLength(1);
    expect(authorityAfterPushes(sock, "hello there")).toBe("hello!");
    expect(live.diskConflicted).toBe(true);
    expect(resolve).not.toHaveBeenCalled();
    cleanup();
  });
  test("a conflict frame raises tab.diskConflicted; resolution clears it", async () => {
    const tab = fileTab();
    resetLayout([tab]);
    const { sock, cleanup } = await attached(tab);
    expect(readTab(tab.id)!.diskConflicted ?? false).toBe(false);

    sock.frame({ type: "conflict", active: true, disk_mtime_ns: MTIME });
    expect(readTab(tab.id)!.diskConflicted).toBe(true);

    sock.frame({ type: "conflict", active: false });
    expect(readTab(tab.id)!.diskConflicted).toBe(false);
    cleanup();
  });

  // The conflict frame names the disk side, which is the file an Overwrite of
  // the disk decides over: the server writes over it only while the file is
  // still that one. A frame that names a time and no side's name, from a
  // server of the previous release, is no side the page was shown: Overwrite
  // disk reads the path first and names what that read names, its time alone
  // where it names no side either, and null for a file that is gone.
  test.each([
    ["a time", { disk_mtime_ns: MTIME }, "1751234567890999999"],
    ["a file that is gone", {}, null],
  ] as const)("Overwrite disk over a conflict frame that names %s and no side reads the path first and names the read's disk time", async (_what, named, readAt) => {
    const tab = fileTab();
    resetLayout([tab]);
    const { sock, cleanup } = await attached(tab);
    const resolve = vi.spyOn(api, "resolveSessionConflict").mockRejectedValue(new Error("offline"));
    const live = readTab(tab.id)!;
    const read = vi.spyOn(api, "read").mockResolvedValue({ path: live.path, content: live.content, mtime: 1, mtime_ns: "100",
      authority_version: live.authorityVersion ?? null, authority_epoch: live.authorityEpoch ?? null, disk_conflicted: true,
      conflict_disk_mtime_ns: readAt, writable: true });
    sock.frame({ type: "conflict", active: true, ...named });
    const done = overwriteDiskConflict(tab.id);
    await vi.waitFor(() => expect(confirmState.open).toBe(true));
    resolveConfirm(true);
    await done;
    const sent = resolve.mock.calls.at(-1)?.[2] as { diskMtimeNs?: string | null; diskSide?: string } | undefined;

    expect({ disk: sent?.diskMtimeNs, side: sent?.diskSide, reads: read.mock.calls.length }).toEqual({
      disk: readAt, side: undefined, reads: 1,
    });
    cleanup();
  });

  // The disk side's name tells apart two sides at one time: a rewrite of the
  // file that kept its time moves the name and not the time. Overwrite disk
  // names the side the conflict showed by its name, beside its time, and the
  // server refuses it where its conflict took in another side since.
  describe("the disk side Overwrite disk names, by its name", () => {
    async function overwriteNamed(tab: FileTab, resolve: MockInstance): Promise<unknown> {
      const done = overwriteDiskConflict(tab.id);
      await vi.waitFor(() => expect(confirmState.open).toBe(true));
      resolveConfirm(true);
      await done;
      return resolve.mock.calls.at(-1)?.[2];
    }

    test("a conflict frame names the side, and a frame that moved the side at the same time names the new one; a gone side names its own", async () => {
      const tab = fileTab();
      resetLayout([tab]);
      const { sock, cleanup } = await attached(tab);
      const resolve = vi.spyOn(api, "resolveSessionConflict").mockRejectedValue(new Error("offline"));
      const read = vi.spyOn(api, "read");
      sock.frame({ type: "conflict", active: true, disk_mtime_ns: MTIME, disk_side: "aaaaaaaaaaaaaaaa" });
      const first = await overwriteNamed(tab, resolve);
      sock.frame({ type: "conflict", active: true, disk_mtime_ns: MTIME, disk_side: "bbbbbbbbbbbbbbbb" });
      const moved = await overwriteNamed(tab, resolve);
      sock.frame({ type: "conflict", active: true, disk_side: "cccccccccccccccc" });
      const gone = await overwriteNamed(tab, resolve);

      expect({ first, moved, gone, reads: read.mock.calls.length }).toEqual({
        first: expect.objectContaining({ diskMtimeNs: MTIME, diskSide: "aaaaaaaaaaaaaaaa" }),
        moved: expect.objectContaining({ diskMtimeNs: MTIME, diskSide: "bbbbbbbbbbbbbbbb" }),
        gone: expect.objectContaining({ diskMtimeNs: null, diskSide: "cccccccccccccccc" }),
        reads: 0,
      });
      cleanup();
    });

    test("a conflicted snapshot names the side, and Overwrite disk names it with no read first", async () => {
      const tab = fileTab();
      resetLayout([tab]);
      const live = readTab(tab.id)!;
      const session = acquireDocSession(live)!;
      const { cleanup } = mountEditor(live, session);
      const sock = lastSocket();
      sock.open();
      sock.frame({ ...snap(live.content, 0, { dirty: true }), conflicted: true, conflict_disk_mtime_ns: MTIME,
        conflict_disk_side: "dddddddddddddddd" });
      await flushMicro();
      const resolve = vi.spyOn(api, "resolveSessionConflict").mockRejectedValue(new Error("offline"));
      const read = vi.spyOn(api, "read");

      expect({ named: await overwriteNamed(live, resolve), reads: read.mock.calls.length }).toEqual({
        named: expect.objectContaining({ diskMtimeNs: MTIME, diskSide: "dddddddddddddddd" }), reads: 0,
      });
      cleanup();
    });

    // The question asked again decides over the side the read that asked it
    // named. A conflict frame heard while that question is open names a side
    // the person was not shown: the yes names the read's side, which the
    // server refuses, and the question is asked again over the frame's.
    test("a conflict frame heard while the question asked again is open: the yes names the read's side, is refused, and is asked again over the frame's", async () => {
      const tab = fileTab();
      resetLayout([tab]);
      const { sock, cleanup } = await attached(tab);
      sock.frame({ type: "conflict", active: true, disk_mtime_ns: MTIME, disk_side: "aaaaaaaaaaaaaaaa" });
      const error = "the document changed since this choice was asked; nothing was resolved";
      const stale = new ApiError(409, error, { error, code: "stale_resolution" });
      const resolve = vi.spyOn(api, "resolveSessionConflict")
        .mockRejectedValueOnce(stale)
        .mockRejectedValueOnce(stale)
        .mockRejectedValue(new Error("offline"));
      const live = readTab(tab.id)!;
      const readOf = (mtimeNs: string, side: string) => ({ path: live.path, content: live.content, mtime: 1, mtime_ns: "100",
        authority_version: live.authorityVersion ?? null, authority_epoch: live.authorityEpoch ?? null, disk_conflicted: true,
        conflict_disk_mtime_ns: mtimeNs, conflict_disk_side: side, writable: true });
      vi.spyOn(api, "read").mockResolvedValueOnce(readOf("1751234567890200000", "bbbbbbbbbbbbbbbb"))
        .mockResolvedValueOnce(readOf("1751234567890300000", "cccccccccccccccc"));
      const done = overwriteDiskConflict(tab.id);
      await vi.waitFor(() => expect(confirmState.open).toBe(true));
      resolveConfirm(true);
      await vi.waitFor(() => expect(confirmState.open && confirmState.message.includes("changed after")).toBe(true));
      sock.frame({ type: "conflict", active: true, disk_mtime_ns: "1751234567890300000", disk_side: "cccccccccccccccc" });
      resolveConfirm(true);
      await vi.waitFor(() => expect(resolve).toHaveBeenCalledTimes(2));
      await vi.waitFor(() => expect(confirmState.open && confirmState.message.includes("changed after")).toBe(true));
      resolveConfirm(true);
      await done;
      const named = resolve.mock.calls.map((call) => {
        const over = call[2] as { diskMtimeNs?: string | null; diskSide?: string };
        return [over.diskMtimeNs, over.diskSide];
      });

      expect(named).toEqual([[MTIME, "aaaaaaaaaaaaaaaa"], ["1751234567890200000", "bbbbbbbbbbbbbbbb"],
        ["1751234567890300000", "cccccccccccccccc"]]);
      cleanup();
    });

    // A read of the path is the session's freshest word of the side, as of
    // its time: an Overwrite refused over a side taken in at the same time,
    // and its question asked again answered no, names the read's side the
    // next time it is chosen, with no read of its own.
    test("a read after a refusal names the side taken in at the same time, and the session takes it as its word", async () => {
      const tab = fileTab();
      resetLayout([tab]);
      const { sock, cleanup } = await attached(tab);
      sock.frame({ type: "conflict", active: true, disk_mtime_ns: MTIME, disk_side: "aaaaaaaaaaaaaaaa" });
      const error = "the document changed since this choice was asked; nothing was resolved";
      const resolve = vi.spyOn(api, "resolveSessionConflict")
        .mockRejectedValueOnce(new ApiError(409, error, { error, code: "stale_resolution" }))
        .mockRejectedValue(new Error("offline"));
      const live = readTab(tab.id)!;
      const read = vi.spyOn(api, "read").mockResolvedValue({ path: live.path, content: live.content, mtime: 1, mtime_ns: "100",
        authority_version: live.authorityVersion ?? null, authority_epoch: live.authorityEpoch ?? null, disk_conflicted: true,
        conflict_disk_mtime_ns: MTIME, conflict_disk_side: "eeeeeeeeeeeeeeee", writable: true });
      const done = overwriteDiskConflict(tab.id);
      await vi.waitFor(() => expect(confirmState.open).toBe(true));
      resolveConfirm(true);
      // The question asked again over the read's side, answered no.
      await vi.waitFor(() => expect(read).toHaveBeenCalledTimes(1));
      await vi.waitFor(() => expect(confirmState.open).toBe(true));
      resolveConfirm(false);
      await done;
      const refused = resolve.mock.calls[0]?.[2];
      const later = await overwriteNamed(tab, resolve);

      expect({ refused, later, reads: read.mock.calls.length }).toEqual({
        refused: expect.objectContaining({ diskMtimeNs: MTIME, diskSide: "aaaaaaaaaaaaaaaa" }),
        later: expect.objectContaining({ diskMtimeNs: MTIME, diskSide: "eeeeeeeeeeeeeeee" }),
        reads: 1,
      });
      cleanup();
    });
  });

  test("a conflicted snapshot marks the tab on attach", async () => {
    const tab = fileTab();
    resetLayout([tab]);
    const session = acquireDocSession(tab);
    expect(session).not.toBeNull();
    const sock = lastSocket();
    const mounted = mountEditor(tab, session!);
    await flushMicro();
    sock.open();
    sock.frame({ ...snap(tab.content, 0, { dirty: true }), conflicted: true });
    await flushMicro();
    expect(readTab(tab.id)!.diskConflicted).toBe(true);
    // A later clean snapshot (hard resync after resolution) clears it.
    sock.frame(snap(tab.content, 0));
    await flushMicro();
    expect(readTab(tab.id)!.diskConflicted).toBe(false);
    mounted.cleanup();
  });
});

// ---- a session whose tab was replaced under it ------------------------------
//
// Every reorder, cross-pane move and Hybrid Nav commit rebuilds a tab as a
// clone, and a session survives those without rebinding. A session that holds
// the object it was constructed with therefore writes its status onto a copy
// nobody renders or saves from, and the tab in the layout keeps whatever it
// was last mirrored with.

describe("a session follows its tab through a move", () => {
  function liveTab(id: string): FileTab {
    const pane = layout.nodes["pane-test"] as LeafNode;
    return pane.tabs.find((t) => t.id === id) as FileTab;
  }

  test("a status change after a reorder reaches the tab in the layout", async () => {
    const tab = fileTab();
    const other = fileTab();
    resetLayout([tab, other]);
    const { sock, cleanup } = await attached(tab);
    expect(liveTab(tab.id).doc?.state).toBe("attached");

    reorderTab("pane-test", tab.id, 1);
    // The clone is a different object; the session was not told.
    expect(liveTab(tab.id)).not.toBe(tab);

    sock.drop();
    await flushMicro();

    // Reconnecting or degraded, the point is that it moved off "attached".
    expect(liveTab(tab.id).doc?.state).not.toBe("attached");
    cleanup();
  });

  test("a status change during Hybrid Nav reaches the committed tab", async () => {
    // The draft's panes hold the tab the layout holds, and the commit keeps
    // it, so a status the session mirrored while the draft was up is on the
    // committed tab. A tab left at "attached" over a session that has
    // stopped owning saves would tell the classic save path to stand down.
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2" });
    const tab = fileTab();
    resetLayout([tab]);
    const { sock, cleanup } = await attached(tab);
    expect(liveTab(tab.id).doc?.state).toBe("attached");

    enterPaneMode();
    // The server closes the session: it stops for good.
    sock.frame({ type: "closed", reason: "reset" });
    commitPaneMode();

    const moved = liveTab(tab.id);
    expect(isDocAttached(moved)).toBe(false);
    expect(isDocSavePaused(moved)).toBe(false);

    moved.content = moved.content + "\n";
    await saveTab(moved);
    await flushMicro();

    expect(write).toHaveBeenCalledTimes(1);
    cleanup();
  });

  test("a conflict frame during Hybrid Nav reaches the committed tab", async () => {
    // The session writes the conflict flag on the tab the layout holds,
    // which the commit keeps. The server sends the transition once, so a
    // flag lost at the commit would not be resent: the banner would never
    // show, the tab would still read attached so autosave would stand down,
    // and the authority would accept pushes it will not flush.
    const tab = fileTab();
    resetLayout([tab]);
    const { sock, cleanup } = await attached(tab);
    expect(liveTab(tab.id).diskConflicted ?? false).toBe(false);

    enterPaneMode();
    sock.frame({ type: "conflict", active: true, disk_mtime_ns: MTIME });
    commitPaneMode();

    expect(liveTab(tab.id).diskConflicted).toBe(true);
    cleanup();
  });

  test("a stop during the save's own flush reaches the moved tab's gate", async () => {
    // `performSaveOnce` awaits the delegate for as long as the flush takes.
    // A move in that window replaces the tab object, and the mirror the
    // stop writes lands on the new one, so a gate still reading the
    // object the call was handed sees a frozen "attached" and skips the
    // PUT the delegate just asked for.
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2" });
    const tab = fileTab();
    const other = fileTab();
    resetLayout([tab, other]);
    const handed = liveTab(tab.id);
    const { sock, view, cleanup } = await attached(handed, "hello");
    type(view, "!");
    await flushMicro();
    await ackLastPush(sock, 0);

    const saving = saveTab(handed);
    await flushMicro();
    reorderTab("pane-test", tab.id, 1);
    expect(liveTab(tab.id)).not.toBe(handed);
    // The server closes the session, so the delegate hands the save to
    // the classic path.
    sock.frame({ type: "closed", reason: "reset" });
    await saving;
    await flushMicro();

    expect(write).toHaveBeenCalledTimes(1);
    cleanup();
  });

  test("a stopped session after a reorder does not suppress the classic save", async () => {
    // isDocSavePaused answers true for anything isDocAttached answers true
    // for, so a tab frozen at "attached" over a session that has stopped
    // owning saves swallows the PUT and the buffer never reaches disk.
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2" });
    const tab = fileTab();
    const other = fileTab();
    resetLayout([tab, other]);
    const { sock, cleanup } = await attached(tab);

    reorderTab("pane-test", tab.id, 1);
    sock.frame({ type: "closed", reason: "reset" });
    await flushMicro();

    const moved = liveTab(tab.id);
    expect(isDocAttached(moved)).toBe(false);
    expect(isDocSavePaused(moved)).toBe(false);

    moved.content = moved.content + "\n";
    await saveTab(moved);
    await flushMicro();

    expect(write).toHaveBeenCalledTimes(1);
    cleanup();
  });
});
