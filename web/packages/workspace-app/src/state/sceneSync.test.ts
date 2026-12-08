// @vitest-environment jsdom

// sceneSync behavior pins: the capability probe, the push pump
// (coalescing + ack-based saved), snapshot/update fan-in through the
// canvas binding seam, presence, degrade-to-classic, the save funnel,
// and the tabs.svelte.ts delegate-array coexistence with docSync. The
// wire shapes match the serde pins in
// crates/chan-server/src/routes/scene.rs.

import { afterEach, beforeEach, describe, expect, test, vi, type MockInstance } from "vitest";
import { api, sessionWindowId } from "../api/client";
import { ApiError } from "../api/errors";
import { draftPath } from "../__tests__/drafts";
import { setSocketFactory } from "../api/transport";
import {
  acquireSceneSession,
  isSceneSyncEligible,
  releaseSceneSession,
  resetSceneSyncForTests,
  SCENE_ATTACH_TIMEOUT_MS,
  SCENE_FLUSH_TIMEOUT_MS,
  SCENE_FALLBACK_SETTLE_MS,
  SCENE_RELEASE_ANSWER_MS,
  SCENE_SNAPSHOT_TIMEOUT_MS,
  sceneSessionFor,
  sceneWsPath,
  type SceneCanvasBinding,
  type SceneSession,
  type WireAppState,
  type WireElement,
  type WireFiles,
} from "./sceneSync.svelte";
// Imported for the delegate-array coexistence pins: registers the doc
// delegates alongside the scene ones.
import { resetDocSyncForTests } from "./docSync.svelte";
import {
  activeLayout,
  cancelPaneMode,
  clearMovedTabMissing,
  closePane,
  closeTab,
  commitPaneMode,
  DOC_SAVE_SENTENCES,
  enterPaneMode,
  forceReloadFromDisk,
  isDocAttached,
  isClassicSaveRunning,
  isDocSavePaused,
  isDocUnflushed,
  isDirty,
  overwriteDiskConflict,
  ownMoveIsOut,
  rekeyTabsForRename,
  reloadTabFromDisk,
  reorderTab,
  saveMissingTabHere,
  saveTab,
  scheduleAutosave,
  UNRESOLVED_LIVE_PUSH_REASON,
  type FileTab,
  type LeafNode,
} from "./tabs.svelte";
import { confirmState, resolveConfirm } from "./confirm.svelte";
import { setNotifyHandler } from "./notify.svelte";
import { fileTab, readTab, resetLayout as harnessResetLayout } from "../__tests__/tabs";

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

/// The first message of every accepted upgrade of the scene socket, as its
/// bytes on the wire: the server sends it before it attaches the session.
const HELLO = '{"type":"hello"}';

function hello(sock: FakeSocket): void {
  sock.onmessage?.({ data: HELLO });
}

// ---- fixtures ---------------------------------------------------------------

let nextTabId = 0;

const SCENE_BUFFER = JSON.stringify({
  type: "excalidraw",
  version: 2,
  source: "test",
  elements: [],
  appState: {},
  files: {},
});

function sceneTab(partial: Partial<FileTab> = {}): FileTab {
  nextTabId += 1;
  return fileTab({
    fileKind: "text",
    id: `scene-tab-${nextTabId}`,
    path: "boards/b.excalidraw",
    content: SCENE_BUFFER,
    saved: SCENE_BUFFER,
    savedMtimeNs: "1000000000",
    mode: "canvas",
    ...partial,
  });
}

function resetLayout(tabs: FileTab[]): LeafNode {
  return harnessResetLayout(tabs, { id: "pane-scene-test" });
}

/// Install these tabs and hand back the objects the layout holds. Every
/// component reads its tab from the layout, so the proxy is the only
/// object production hands to a session or to saveTab; a test holding
/// the raw object it built exercises a shape the app does not have.
function installTabs(tabs: FileTab[]): FileTab[] {
  resetLayout(tabs);
  return tabs.map((t) => readTab(t.id)!);
}

const MTIME = "1751234567890123456";

function elem(id: string, version = 1, extra: Record<string, unknown> = {}): WireElement {
  return {
    id,
    type: "rectangle",
    version,
    versionNonce: 1,
    index: "a1",
    isDeleted: false,
    ...extra,
  };
}

/// The disk file's time a conflicted snapshot names by default, and that
/// disk side's name.
const DISK_SIDE_MTIME = "1500000000";
const DISK_SIDE_NAME = "1500150015001500";

/// A snapshot as chan-server sends it (`ServerFrame::Snapshot` in
/// routes/scene.rs), which always says whether the authority holds a disk
/// conflict and, while it holds one, names the disk side that conflict
/// holds: the file's time (`conflict_disk_mtime_ns`, null for a gone file)
/// and the side's name (`conflict_disk_side`). A test sets both undefined
/// for a server of the previous release, which names neither.
function snap(
  elements: WireElement[] = [],
  extra: Partial<{
    dirty: boolean;
    conflicted: boolean;
    conflict_disk_mtime_ns: string | null | undefined;
    conflict_disk_side: string | undefined;
    mtime_ns: string | null;
    cursors: unknown[];
    appState: WireAppState;
    files: WireFiles;
  }> = {},
): Record<string, unknown> {
  return {
    type: "snapshot",
    path: "boards/b.excalidraw",
    version: 0,
    elements,
    appState: {},
    files: {},
    dirty: false,
    conflicted: false,
    mtime_ns: MTIME,
    cursors: [],
    ...(extra.conflicted === true ? { conflict_disk_mtime_ns: DISK_SIDE_MTIME, conflict_disk_side: DISK_SIDE_NAME } : {}),
    ...extra,
  };
}

class FakeBinding implements SceneCanvasBinding {
  snapshots: { elements: WireElement[]; appState: WireAppState | undefined; files: WireFiles }[] = [];
  updates: { elements: WireElement[]; appState?: WireAppState; files?: WireFiles }[] = [];
  collabCalls = 0;
  pending: WireElement[] = [];
  // The canvas's other two marks: `knownFiles` excludes a file from every
  // later push once the session took it, and its appState baseline does the
  // same for the keys this window changed once they were offered. Here
  // "still pending" stands for "not marked".
  pendingFiles: WireFiles = {};
  pendingAppState: WireAppState | null = null;
  session: SceneSession | null = null;
  applySnapshot(elements: WireElement[], appState: WireAppState | undefined, files: WireFiles): void {
    this.snapshots.push({ elements, appState, files });
    this.adopt(elements, appState, files);
  }
  applyUpdate(f: {
    elements: WireElement[];
    appState?: WireAppState;
    files?: WireFiles;
  }): void {
    this.updates.push(f);
    this.adopt(f.elements, f.appState, f.files);
  }
  /// The canvas's adopt of a frame moves its three marks: an element the
  /// frame holds at the same or a newer version is noted as the authority's,
  /// a file the frame names is known, and a handed appState becomes what the
  /// next push is compared with. The keys the board changed and has not
  /// offered stay pending over it where the session keeps an offered key as
  /// a claim, and go with it elsewhere.
  private adopt(elements: WireElement[], appState?: WireAppState, files?: WireFiles): void {
    const held = new Map(elements.map((el) => [el.id, Number(el.version)]));
    this.pending = this.pending.filter((el) => !(Number(el.version) <= (held.get(el.id) ?? -1)));
    if (files !== undefined) {
      this.pendingFiles = Object.fromEntries(Object.entries(this.pendingFiles).filter(([k]) => !(k in files)));
    }
    if (appState !== undefined && !this.session?.keepsAppStateClaim()) this.pendingAppState = null;
  }
  collaboratorsChanged(): void {
    this.collabCalls += 1;
  }
  hasPendingLocal(): boolean {
    return this.pending.length > 0;
  }
  flushPendingLocal(): void {
    if (!this.session) return;
    const files = Object.keys(this.pendingFiles).length > 0 ? this.pendingFiles : undefined;
    const appState = this.pendingAppState ?? undefined;
    if (this.pending.length === 0 && files === undefined && appState === undefined) return;
    // Mirrors the canvas: the deltas stay pending unless the session took
    // them, which is what lets a dropped push survive to the reconnect. An
    // appState is marked at the offer, since the session keeps it as a claim.
    const taken = this.session.pushScene(this.pending, appState, files);
    this.pendingAppState = null;
    if (taken) {
      this.pending = [];
      this.pendingFiles = {};
    }
  }
  forgetBroadcast(elements: WireElement[], files?: WireFiles): void {
    // The canvas drops the broadcast mark, which puts the element back in
    // its delta set; here the pending list is that set. The file keys come
    // back the same way, until an adopt moves them.
    this.pending.push(...elements);
    if (files !== undefined) this.pendingFiles = { ...this.pendingFiles, ...files };
  }
  replaced: { elements: WireElement[]; appState: WireAppState; files: WireFiles }[] = [];
  /// The canvas puts the scene in place of its own: nothing of the board's
  /// is pending after it.
  replaceScene(elements: WireElement[], appState: WireAppState, files: WireFiles): void {
    this.replaced.push({ elements, appState, files });
    this.pending = [];
    this.pendingFiles = {};
    this.pendingAppState = null;
  }
}

/// Acquire + snapshot: a fully attached session with a bound canvas.
function attached(
  tab: FileTab,
  elements: WireElement[] = [],
): { session: SceneSession; binding: FakeBinding; sock: FakeSocket } {
  const session = acquireSceneSession(tab);
  expect(session).not.toBeNull();
  const sock = lastSocket();
  const binding = new FakeBinding();
  binding.session = session;
  session!.bindCanvas(binding);
  sock.open();
  sock.frame(snap(elements));
  return { session: session!, binding, sock };
}

/// A canvas that binds in place of `old`, as after a remount, with the
/// session's replay recorded on it.
function rebind(session: SceneSession, old: FakeBinding): FakeBinding {
  session.unbindCanvas(old);
  const next = new FakeBinding();
  next.session = session;
  session.bindCanvas(next);
  return next;
}

async function flushMicro(): Promise<void> {
  for (let i = 0; i < 8; i++) await Promise.resolve();
}

beforeEach(() => {
  localStorage.setItem("chan.scenesync", "1");
  localStorage.setItem("chan.docsync", "1");
  sockets.length = 0;
  setSocketFactory((url) => new FakeSocket(url) as unknown as WebSocket);
});

afterEach(() => {
  resetSceneSyncForTests();
  resetDocSyncForTests();
  setSocketFactory(null);
  // Hybrid Nav is module state: a test that enters and does not commit
  // would leave the next one reading a draft instead of the layout.
  cancelPaneMode();
  vi.restoreAllMocks();
  vi.useRealTimers();
  localStorage.clear();
});

// ---- eligibility ------------------------------------------------------------

describe("eligibility", () => {
  test("a classic drawing save in flight postpones new scene acquisition", async () => {
    const [tab] = installTabs([sceneTab({ content: `${SCENE_BUFFER} ` })]);
    let finish!: (value: { mtime: number; mtime_ns: string }) => void;
    const response = new Promise<{ mtime: number; mtime_ns: string }>((resolve) => { finish = resolve; });
    vi.spyOn(api, "write").mockReturnValue(response);
    const save = saveTab(tab!);
    expect(isClassicSaveRunning(tab!.id)).toBe(true);
    expect(acquireSceneSession(tab!)).toBeNull();
    expect(sockets).toHaveLength(0);
    finish({ mtime: 2, mtime_ns: "2000000000" });
    await save;
    expect(isClassicSaveRunning(tab!.id)).toBe(false);
    expect(acquireSceneSession(tab!)).not.toBeNull();
    expect(sockets).toHaveLength(1);
  });

  test("excalidraw canvas tabs qualify; other modes, kinds, drafts do not", () => {
    expect(isSceneSyncEligible(sceneTab())).toBe(true);
    expect(isSceneSyncEligible(sceneTab({ mode: "source" }))).toBe(false);
    expect(isSceneSyncEligible(sceneTab({ path: "notes/a.md" }))).toBe(false);
    expect(isSceneSyncEligible(sceneTab({ loading: true }))).toBe(false);
    expect(
      isSceneSyncEligible(
        sceneTab({ fileMissing: { path: "boards/b.excalidraw", fragment: null } }),
      ),
    ).toBe(false);
    expect
      .soft(isSceneSyncEligible(sceneTab({ path: draftPath("untitled", "draft.excalidraw") })))
      .toBe(false);
    // A workspace folder named `.Drafts` holds ordinary boards.
    expect
      .soft(isSceneSyncEligible(sceneTab({ path: ".Drafts/untitled/draft.excalidraw" })))
      .toBe(true);
    // Read-only tabs still attach: not an eligibility input.
    expect(isSceneSyncEligible(sceneTab({ readMode: true }))).toBe(true);
  });

  test("the flag defaults ON and localStorage '0' opts out", () => {
    localStorage.removeItem("chan.scenesync");
    expect(isSceneSyncEligible(sceneTab())).toBe(true);
    localStorage.setItem("chan.scenesync", "0");
    expect(isSceneSyncEligible(sceneTab())).toBe(false);
    expect(acquireSceneSession(sceneTab())).toBeNull();
  });

  test("oversized buffers refuse a session untracked", () => {
    const big = sceneTab({ content: "x".repeat(2 * 1024 * 1024 + 1) });
    expect(acquireSceneSession(big)).toBeNull();
  });

  test("the ws path pins the query parameter names", () => {
    expect(sceneWsPath("boards/b.excalidraw", "win-1")).toBe(
      "/api/scene/ws?path=boards%2Fb.excalidraw&w=win-1",
    );
  });
});

// ---- attach ----------------------------------------------------------------

describe("attach", () => {
  test("snapshot attaches: status, mtime stamp, binding fan-in with tombstones", () => {
    const tab = sceneTab();
    const dead = elem("gone", 3, { isDeleted: true });
    const { binding } = attached(tab, [elem("x"), dead]);
    expect(tab.doc?.state).toBe("attached");
    expect(tab.savedMtimeNs).toBe(MTIME);
    expect(tab.authorityVersion).toBe(0);
    expect(binding.snapshots).toHaveLength(1);
    expect(binding.snapshots[0]!.elements.map((e) => e.id)).toEqual(["x", "gone"]);
    expect(binding.collabCalls).toBeGreaterThan(0);
  });

  test("a canvas binding after the snapshot replays the shadow, updates included", () => {
    const tab = sceneTab();
    const session = acquireSceneSession(tab)!;
    const sock = lastSocket();
    sock.open();
    sock.frame(snap([elem("x")]));
    sock.frame({ type: "update", version: 1, elements: [elem("y", 2)] });
    expect(tab.doc?.state).toBe("attached");

    const binding = new FakeBinding();
    binding.session = session;
    session.bindCanvas(binding);
    expect(binding.snapshots).toHaveLength(1);
    expect(binding.snapshots[0]!.elements.map((e) => e.id).sort()).toEqual(["x", "y"]);
  });

  test("update frames reach a bound canvas verbatim", () => {
    const tab = sceneTab();
    const { binding, sock } = attached(tab);
    sock.frame({
      type: "update",
      version: 1,
      elements: [elem("y", 2)],
      appState: { gridSize: 20 },
      files: { f1: { dataURL: "data:x" } },
    });
    expect(binding.updates).toHaveLength(1);
    expect(binding.updates[0]!.elements[0]!.id).toBe("y");
    expect(binding.updates[0]!.appState).toEqual({ gridSize: 20 });
    expect(binding.updates[0]!.files).toEqual({ f1: { dataURL: "data:x" } });
  });
});

// ---- push pump --------------------------------------------------------------

describe("push pump", () => {
  test("pushScene sends, coalesces while in flight, drains on ack", () => {
    const tab = sceneTab();
    const { session, sock } = attached(tab);

    session.pushScene([elem("a", 1)]);
    expect(sock.frames("push")).toHaveLength(1);

    // In flight: two more pushes coalesce, same id keeps the latest.
    session.pushScene([elem("b", 1)], { gridSize: 10 });
    session.pushScene([elem("b", 2)], undefined, { f1: { dataURL: "data:x" } });
    expect(sock.frames("push")).toHaveLength(1);

    sock.frame({ type: "push-ok", version: 1 });
    const pushes = sock.frames("push");
    expect(pushes).toHaveLength(2);
    const drained = pushes[1]!;
    const els = drained.elements as WireElement[];
    expect(els).toHaveLength(1);
    expect(els[0]!.id).toBe("b");
    expect(els[0]!.version).toBe(2);
    expect(drained.appState).toEqual({ gridSize: 10 });
    expect(drained.files).toEqual({ f1: { dataURL: "data:x" } });
  });

  test("push-ok with nothing pending advances tab.saved to tab.content", () => {
    const tab = sceneTab();
    const { session, sock } = attached(tab);
    tab.content = SCENE_BUFFER.replace("[]", '[{"id":"a"}]');
    session.pushScene([elem("a", 1)]);
    expect(tab.saved).toBe(SCENE_BUFFER);

    sock.frame({ type: "push-ok", version: 1 });
    expect(tab.saved).toBe(tab.content);
  });

  test("pushes while the channel is down or read-only are dropped", () => {
    const tab = sceneTab({ readMode: true });
    const { session, sock } = attached(tab);
    session.pushScene([elem("a")]);
    expect(sock.frames("push")).toHaveLength(0);
  });
});

// ---- presence ---------------------------------------------------------------

describe("presence", () => {
  test("cursor frames count peer windows, repaint collaborators, and clean up", () => {
    const tab = sceneTab();
    const { session, binding, sock } = attached(tab);
    const paintsAfterAttach = binding.collabCalls;

    sock.frame({ type: "cursor", id: 7, w: "win-other", x: 4.5, y: 6, tool: "selection" });
    expect(session.peers()).toBe(1);
    expect(tab.doc?.peers).toBe(1);
    expect(binding.collabCalls).toBeGreaterThan(paintsAfterAttach);
    expect(session.peerCursorSnapshot().get(7)?.x).toBe(4.5);

    // Our own other-pane attachment does not count as a peer window.
    sock.frame({ type: "cursor", id: 9, w: sessionWindowId(), x: 0, y: 0 });
    expect(session.peers()).toBe(1);

    sock.frame({ type: "cursor-gone", id: 7 });
    expect(session.peers()).toBe(0);
    expect(tab.doc?.peers).toBe(0);
  });

  test("sendCursor throttles to the trailing edge", () => {
    vi.useFakeTimers();
    const tab = sceneTab();
    const { session, sock } = attached(tab);
    session.sendCursor(1, 1);
    session.sendCursor(2, 2);
    session.sendCursor(3, 3, "freedraw", ["a"]);
    expect(sock.frames("cursor")).toHaveLength(0);
    vi.advanceTimersByTime(150);
    const cursors = sock.frames("cursor");
    expect(cursors).toHaveLength(1);
    expect(cursors[0]!.x).toBe(3);
    expect(cursors[0]!.tool).toBe("freedraw");
    expect(cursors[0]!.selected).toEqual(["a"]);
  });
});

// ---- capability probe + degrade ----------------------------------------------

describe("probe and degrade", () => {
  test("a fallback redial keeps its own attach window", async () => {
    vi.useFakeTimers();
    const tab = sceneTab();
    const { session, sock } = attached(tab);
    sock.drop();
    await vi.advanceTimersByTimeAsync(500);
    lastSocket().drop();
    await vi.advanceTimersByTimeAsync(1000);
    lastSocket().drop();
    expect(tab.doc?.state).toBe("degraded");

    await vi.advanceTimersByTimeAsync(2000);
    const retry = lastSocket();
    retry.open();
    await vi.advanceTimersByTimeAsync(1000);
    session.healAfterFallbackSave();
    const healed = lastSocket();
    expect(healed).not.toBe(retry);
    expect(retry.closedByClient).toBe(true);

    await vi.advanceTimersByTimeAsync(SCENE_ATTACH_TIMEOUT_MS - 1000 + 1);
    expect(healed.closedByClient, "the previous dial must not close the new socket").toBe(false);
    await vi.advanceTimersByTimeAsync(999);
    expect(healed.closedByClient, "the new dial must still time out on its own deadline").toBe(true);
  });

  test("a close before any frame latches scene sync off module-wide", () => {
    const tab = sceneTab();
    const session = acquireSceneSession(tab)!;
    const sock = lastSocket();
    sock.open();
    sock.drop();
    expect(tab.doc?.state).toBe("off");
    expect(session.ownsSaves()).toBe(false);
    // Latched: the next acquire refuses without dialing.
    expect(acquireSceneSession(sceneTab())).toBeNull();
  });

  test("repeated drops past the grace degrade; outage pauses classic saves", () => {
    vi.useFakeTimers();
    const tab = sceneTab();
    const { sock } = attached(tab);
    expect(tab.doc?.state).toBe("attached");

    sock.drop();
    expect(tab.doc?.state).toBe("reconnecting");
    expect(isDocAttached(tab)).toBe(true);

    // Redial 1 fails, redial 2 fails: attempts exceed the grace.
    vi.advanceTimersByTime(600);
    lastSocket().drop();
    expect(tab.doc?.state).toBe("reconnecting");
    vi.advanceTimersByTime(1200);
    lastSocket().drop();
    expect(tab.doc?.state).toBe("degraded");
    expect(isDocAttached(tab)).toBe(false);
    // Still-retrying connection outage: the classic PUT stays paused
    // (exercises the registered save-paused query through the array).
    expect(isDocSavePaused(tab)).toBe(true);

    // A later successful redial + snapshot heals to attached.
    vi.advanceTimersByTime(3000);
    const revived = lastSocket();
    revived.open();
    revived.frame(snap());
    expect(tab.doc?.state).toBe("attached");
  });

  test("a closed frame stops the session for good", () => {
    const tab = sceneTab();
    const { session, sock } = attached(tab);
    sock.frame({ type: "closed", reason: "reset" });
    expect(tab.doc?.state).toBe("off");
    expect(session.ownsSaves()).toBe(false);
  });

  test("a permanent error reason stops retries and degrades", () => {
    vi.useFakeTimers();
    const tab = sceneTab();
    const { sock } = attached(tab);
    sock.frame({ type: "error", message: "scene too big", reason: "doc-too-large" });
    expect(tab.doc?.state).toBe("degraded");
    const count = sockets.length;
    sock.drop();
    vi.advanceTimersByTime(10_000);
    expect(sockets.length).toBe(count);
    // Permanent stop, not a connection outage: classic saves resume.
    expect(isDocSavePaused(tab)).toBe(false);
  });
});

// ---- the server's first frame --------------------------------------------------

// Guards, on fake time alone: the session has no arm for the hello, and each
// case holds what being a socket's first frame does and does not do.
describe("the server's hello, the first frame of a scene socket", () => {
  /// A first dial with a board bound, whose socket has opened and heard the
  /// hello.
  function greeted(): { tab: FileTab; session: SceneSession; binding: FakeBinding; sock: FakeSocket } {
    vi.useFakeTimers();
    const tab = sceneTab();
    const session = acquireSceneSession(tab)!;
    expect(session).not.toBeNull();
    const sock = lastSocket();
    const binding = new FakeBinding();
    binding.session = session;
    session.bindCanvas(binding);
    sock.open();
    hello(sock);
    return { tab, session, binding, sock };
  }

  function silence(): { warn: ReturnType<typeof vi.spyOn>; error: ReturnType<typeof vi.spyOn> } {
    return {
      warn: vi.spyOn(console, "warn").mockImplementation(() => {}),
      error: vi.spyOn(console, "error").mockImplementation(() => {}),
    };
  }

  test("a silent attach degrades at the snapshot bound and a late snapshot attaches", () => {
    const { warn } = silence();
    const { tab, session, binding, sock } = greeted();
    vi.advanceTimersByTime(SCENE_SNAPSHOT_TIMEOUT_MS - 1);
    expect({ state: tab.doc?.state, ownsSaves: session.ownsSaves() }).toEqual({ state: "connecting", ownsSaves: true });
    vi.advanceTimersByTime(1);
    expect({
      state: tab.doc?.state,
      ownsSaves: session.ownsSaves(),
      paused: isDocSavePaused(tab),
      closedByClient: sock.closedByClient,
      dials: sockets.length,
      warned: warn.mock.calls,
    }).toEqual({
      state: "degraded",
      ownsSaves: false,
      paused: false,
      closedByClient: false,
      dials: 1,
      warned: [["[chan] scene session: no snapshot after the hello, degrading", "boards/b.excalidraw"]],
    });
    sock.frame(snap([elem("a")]));
    expect({
      state: tab.doc?.state,
      reaches: session.reachesAuthority(),
      adopted: binding.snapshots.map((taken) => taken.elements.map((el) => el.id)),
      dials: sockets.length,
    }).toEqual({ state: "attached", reaches: true, adopted: [["a"]], dials: 1 });
  });

  test("a snapshot inside the bound leaves no later timeout", () => {
    const { warn, error } = silence();
    const { tab, session, binding, sock } = greeted();
    vi.advanceTimersByTime(SCENE_SNAPSHOT_TIMEOUT_MS - 1);
    sock.frame(snap([elem("a")]));
    vi.advanceTimersByTime(SCENE_SNAPSHOT_TIMEOUT_MS * 2);
    expect({
      state: tab.doc?.state,
      reaches: session.reachesAuthority(),
      adopted: binding.snapshots.map((taken) => taken.elements.map((el) => el.id)),
      closedByClient: sock.closedByClient,
      dials: sockets.length,
      warned: warn.mock.calls,
      errors: error.mock.calls,
    }).toEqual({ state: "attached", reaches: true, adopted: [["a"]], closedByClient: false, dials: 1, warned: [], errors: [] });
  });

  test("it ends the attach window: past it the client has neither closed the socket nor redialed", () => {
    const { sock } = greeted();
    vi.advanceTimersByTime(SCENE_ATTACH_TIMEOUT_MS * 3);
    expect({ closedByClient: sock.closedByClient, dials: sockets.length }).toEqual({ closedByClient: false, dials: 1 });
  });

  test("it sets the latch: a close after it and before a snapshot turns nothing off, and the session redials", () => {
    const { tab, sock } = greeted();
    sock.drop();
    expect(tab.doc?.state).toBe("connecting");
    vi.advanceTimersByTime(600);
    expect({ state: tab.doc?.state, dials: sockets.length, redial: lastSocket() !== sock }).toEqual({
      state: "connecting",
      dials: 2,
      redial: true,
    });
    // Nothing is latched for the page: another tab still gets a session.
    expect(acquireSceneSession(sceneTab())).not.toBeNull();
  });

  test("it changes no status, the socket has sent nothing and the board has no authority to reach", () => {
    const { tab, session, binding, sock } = greeted();
    expect({
      state: tab.doc?.state,
      ownsSaves: session.ownsSaves(),
      sent: sock.sent,
      reaches: session.reachesAuthority(),
      adopted: binding.snapshots.length,
    }).toEqual({ state: "connecting", ownsSaves: true, sent: [], reaches: false, adopted: 0 });
  });

  test("it logs nothing", () => {
    const { warn, error } = silence();
    greeted();
    expect({ warned: warn.mock.calls, errors: error.mock.calls }).toEqual({ warned: [], errors: [] });
  });

  test("a snapshot that comes after the attach window attaches the session, as a first frame does", () => {
    const { tab, session, binding, sock } = greeted();
    vi.advanceTimersByTime(SCENE_ATTACH_TIMEOUT_MS + 1000);
    sock.frame(snap([elem("a")]));
    expect({
      state: tab.doc?.state,
      reaches: session.reachesAuthority(),
      adopted: binding.snapshots.map((taken) => taken.elements.map((el) => el.id)),
      closedByClient: sock.closedByClient,
      dials: sockets.length,
    }).toEqual({ state: "attached", reaches: true, adopted: [["a"]], closedByClient: false, dials: 1 });
  });

  test("a no-workspace error after it redials and attaches at the next snapshot, as that error alone does", () => {
    const { warn } = silence();
    const { tab, sock } = greeted();
    sock.frame({ type: "error", message: "workspace resetting", reason: "no-workspace" });
    sock.drop();
    expect(tab.doc?.state).toBe("connecting");
    vi.advanceTimersByTime(600);
    expect(sockets.length).toBe(2);
    const retry = lastSocket();
    retry.open();
    hello(retry);
    retry.frame(snap());
    expect({ state: tab.doc?.state, dials: sockets.length, warned: warn.mock.calls }).toEqual({
      state: "attached",
      dials: 2,
      warned: [["[chan] scene session error", "boards/b.excalidraw", "no-workspace", "workspace resetting"]],
    });
  });

  // A move holds the session it wrote for its rename and refuses a push by
  // that name: the session dials again and its attach meets what the move
  // left. The word says nothing of the file.
  test("a push refused while a move holds the session: it redials and attaches at the next snapshot, and nothing marks the tab missing", () => {
    const { warn } = silence();
    const { tab, sock } = greeted();
    sock.frame({ type: "error", message: "the file is being moved; the edit was not applied and is sent again later", reason: "moving" });
    sock.drop();
    const refused = { state: tab.doc?.state, missing: tab.fileMissing !== null };
    vi.advanceTimersByTime(600);
    const retry = lastSocket();
    retry.open();
    hello(retry);
    retry.frame(snap());
    expect({ refused, state: tab.doc?.state, missing: tab.fileMissing !== null, dials: sockets.length, warned: warn.mock.calls.length }).toEqual({
      refused: { state: "connecting", missing: false },
      state: "attached",
      missing: false,
      dials: 2,
      warned: 1,
    });
  });

  test("an attach-failed error after it degrades with no redial and leaves the latch, as that error alone does", () => {
    const { warn } = silence();
    const { tab, session, sock } = greeted();
    sock.frame({ type: "error", message: "no such file", reason: "attach-failed" });
    sock.drop();
    expect(tab.doc?.state).toBe("degraded");
    vi.advanceTimersByTime(30_000);
    expect({
      state: tab.doc?.state,
      reaches: session.reachesAuthority(),
      dials: sockets.length,
      warned: warn.mock.calls,
    }).toEqual({
      state: "degraded",
      reaches: false,
      dials: 1,
      warned: [["[chan] scene session error", "boards/b.excalidraw", "attach-failed", "no such file"]],
    });
    expect(acquireSceneSession(sceneTab())).not.toBeNull();
  });

  // The refusal does not say why, and one reason is that the file is gone
  // with no session left to say so: the files route is asked.
  test.each([[true, "gone"], [false, "still there"]] as const)("an attach refused for good with the file %s: the files route is asked once, and the tab is missing its file only where it is gone", async (gone, _what) => {
    silence();
    vi.useFakeTimers();
    const seed = sceneTab();
    resetLayout([seed]);
    const tab = readTab(seed.id)!;
    const session = acquireSceneSession(tab)!;
    const sock = lastSocket();
    const binding = new FakeBinding();
    binding.session = session;
    session.bindCanvas(binding);
    sock.open();
    hello(sock);
    const probe = vi.spyOn(api, "read").mockImplementation(async () => {
      if (gone) throw new ApiError(404, "not found: boards/b.excalidraw");
      return { path: tab.path, content: SCENE_BUFFER, mtime: 1, mtime_ns: "1000000000", writable: true } as Awaited<ReturnType<typeof api.read>>;
    });
    const load = vi.spyOn(api, "readStream");
    vi.spyOn(api, "search").mockResolvedValue([]);
    sock.frame({ type: "error", message: "not found: boards/b.excalidraw", reason: "attach-failed" });
    sock.drop();
    await flushMicro();

    expect({ missing: tab.fileMissing !== null, probes: probe.mock.calls.length, loads: load.mock.calls.length, scene: tab.content }).toEqual({
      missing: gone, probes: 1, loads: 0, scene: SCENE_BUFFER,
    });
  });
});

// ---- a board's authority -------------------------------------------------------

describe("a session's authority, for its board", () => {
  test("it has none to reach until a board has adopted a snapshot of it", () => {
    const tab = sceneTab();
    const session = acquireSceneSession(tab)!;
    const sock = lastSocket();
    sock.open();
    const noFrame = session.reachesAuthority();
    // A snapshot with no board bound is adopted by none.
    sock.frame(snap());
    const unbound = session.reachesAuthority();
    const binding = new FakeBinding();
    binding.session = session;
    session.bindCanvas(binding);

    expect({ noFrame, unbound, adopted: session.reachesAuthority() }).toEqual({
      noFrame: false,
      unbound: false,
      adopted: true,
    });
  });
});

// Restore over a board that adopted no live scene ends the claim and leaves
// the queued push its elements. A resolution that takes the disk's scene
// drops that push whole (below).
describe("an appState claim ended with the board it was picked on", () => {
  test("a push queued behind one on the wire sends its elements and no appState once the claim has ended", () => {
    const tab = sceneTab();
    const { session, sock } = attached(tab);
    session.pushScene([elem("a", 1)]);
    // Picked while the first push waits for its ack, so it is queued.
    session.pushScene([elem("b", 1)], { viewBackgroundColor: "#123456" });
    session.endAppStateClaim();
    sock.frame({ type: "push-ok", version: 1 });

    expect(
      sock.frames("push").map((push) => ({
        ids: (push.elements as WireElement[]).map((el) => el.id),
        appState: push.appState,
      })),
    ).toEqual([
      { ids: ["a"], appState: undefined },
      { ids: ["b"], appState: undefined },
    ]);
  });
});

// ---- save funnel --------------------------------------------------------------

describe("save funnel", () => {
  test("flush resolves true at quiescence and false on flush error", async () => {
    const tab = sceneTab();
    const { session, sock } = attached(tab);

    // Clean and confirmed: resolves immediately.
    await expect(session.flush()).resolves.toBe(true);

    // Dirty authority: waits for the flush frame.
    sock.frame({ type: "update", version: 1, elements: [elem("y", 2)] });
    const pending = session.flush();
    sock.frame({ type: "flush", dirty: false, mtime_ns: "2000000000" });
    await expect(pending).resolves.toBe(true);
    expect(tab.savedMtimeNs).toBe("2000000000");

    // Flush error: resolves false and says so on the save line.
    sock.frame({ type: "update", version: 2, elements: [elem("z", 2)] });
    const failing = session.flush();
    sock.frame({ type: "flush", dirty: true, error: "disk full" });
    await expect(failing).resolves.toBe(false);
    expect(tab.saveError).toContain("disk full");
  });

  test("a flush error keeps the board and says the file is not saved until a flush lands", () => {
    const tab = sceneTab();
    const { sock } = attached(tab);
    sock.frame({ type: "update", version: 1, elements: [elem("y", 2)] });
    sock.frame({ type: "flush", dirty: true, error: "disk full" });
    const failed = { error: tab.error, saveError: tab.saveError ?? null };
    sock.frame({ type: "flush", dirty: false, mtime_ns: "2000000000" });
    expect({ failed, landed: tab.saveError ?? null }).toEqual({
      failed: { error: null, saveError: "the server could not write it (disk full)" },
      landed: null,
    });
  });

  test("attached scene tabs save through the delegate arrays, never a PUT", async () => {
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2" });
    const [tab] = installTabs([sceneTab()]);
    attached(tab);
    await saveTab(tab);
    await flushMicro();
    expect(write).not.toHaveBeenCalled();
    expect(tab.error).toBeNull();
  });

  test("degraded scene tabs fall back to the classic PUT", async () => {
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2" });
    const [tab] = installTabs([sceneTab()]);
    const { session, sock } = attached(tab);
    sock.frame({ type: "closed", reason: "reset" });
    expect(session.ownsSaves()).toBe(false);
    tab.content = tab.content + "\n";
    await saveTab(tab);
    await flushMicro();
    expect(write).toHaveBeenCalledTimes(1);
    expect(write.mock.calls[0]![4]).toBe(0);
  });

  test("a save whose flush fails sends its PUT after the push on the wire, with the version it stamps", async () => {
    vi.useFakeTimers();
    try {
      const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2" });
      const [tab] = installTabs([sceneTab()]);
      const { session, sock } = attached(tab);
      session.pushScene([elem("a", 2)]);
      tab.content = tab.content + "\n";
      const saving = saveTab(tab);
      // The flush never answers, so the save degrades once its bound passes.
      await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS + 1);
      const beforeAck = write.mock.calls.length;
      sock.frame({ type: "push-ok", version: 7 });
      await vi.advanceTimersByTimeAsync(0);
      await saving;
      expect({ beforeAck, calls: write.mock.calls.length, version: write.mock.calls[0]?.[4] }).toEqual({
        beforeAck: 0,
        calls: 1,
        version: 7,
      });
    } finally {
      vi.useRealTimers();
    }
  });

  test("a delayed scene ack beyond both save bounds withholds the PUT", async () => {
    vi.useFakeTimers();
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2" });
    const [tab] = installTabs([sceneTab()]);
    const { session, sock } = attached(tab);
    session.pushScene([elem("late", 2)]);
    tab.content = sceneBufferWith("late");
    const saving = saveTab(tab);
    await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS + SCENE_FALLBACK_SETTLE_MS + 1);
    await saving;
    expect(write, "unresolved scene push must not race a PUT").not.toHaveBeenCalled();
    expect(tab.content).toContain("late");
    expect(tab.saveError).toContain("push");
    expect(tab.error).toBeNull();
    expect(isDirty(tab)).toBe(true);
    expect(isDocUnflushed(tab.id)).toBe(true);
    await saveTab(tab);
    expect(write, "repeated save must stay withheld").not.toHaveBeenCalled();
    scheduleAutosave("pane-scene-test", tab.id);
    await vi.advanceTimersByTimeAsync(801);
    expect(write, "autosave must stay withheld").not.toHaveBeenCalled();
    sock.frame({ type: "push-ok", version: 1 });
    await saveTab(tab);
    expect(write).toHaveBeenCalledTimes(1);
  });

  test("a queued second scene push keeps fallback withheld after the first ack", async () => {
    vi.useFakeTimers();
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2" });
    const [tab] = installTabs([sceneTab()]);
    const { session, sock } = attached(tab);
    session.pushScene([elem("first", 2)]);
    session.pushScene([elem("second", 2)]);
    tab.content = sceneBufferWith("second");
    const saving = saveTab(tab);
    await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS + SCENE_FALLBACK_SETTLE_MS + 1);
    await saving;
    sock.frame({ type: "push-ok", version: 1 });
    expect(sock.frames("push")).toHaveLength(2);
    await saveTab(tab);
    expect(write, "first ack cannot settle a queued second push").not.toHaveBeenCalled();
    sock.frame({ type: "push-ok", version: 2 });
    await saveTab(tab);
    expect(write).toHaveBeenCalledTimes(1);
  });

  test("an ack after the settle timer fires but before its continuation permits fallback", async () => {
    vi.useFakeTimers();
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2" });
    const [tab] = installTabs([sceneTab()]);
    const { session, sock } = attached(tab);
    session.pushScene([elem("boundary", 2)]);
    tab.content = sceneBufferWith("boundary");
    const saving = saveTab(tab);
    await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS);
    vi.advanceTimersByTime(SCENE_FALLBACK_SETTLE_MS);
    sock.frame({ type: "push-ok", version: 7 });
    await saving;

    expect(write).toHaveBeenCalledTimes(1);
    expect(write.mock.calls[0]?.[4]).toBe(7);
  });

  test("a deliberate closed frame leaves an unanswered scene push unsaved", async () => {
    const write = vi.spyOn(api, "write");
    const [tab] = installTabs([sceneTab()]);
    const { session, sock } = attached(tab);
    session.pushScene([elem("retired", 2)]);
    tab.content = sceneBufferWith("retired");
    sock.frame({ type: "closed", reason: "reset" });
    await saveTab(tab);

    expect(write, "retirement cannot settle an unanswered push").not.toHaveBeenCalled();
    expect(tab.doc?.state).toBe("off");
    expect(tab.content).toContain("retired");
    expect(tab.saveError).toContain("push");
    expect(tab.error).toBeNull();
    expect(isDirty(tab)).toBe(true);
  });

  test("a save timeout marks the tab a move put in the layout", async () => {
    vi.useFakeTimers();
    const write = vi.spyOn(api, "write");
    const [tab] = installTabs([sceneTab(), sceneTab()]);
    const { session } = attached(tab);
    session.pushScene([elem("moved", 2)]);
    tab.content = sceneBufferWith("moved");
    const saving = saveTab(tab);
    await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS);
    reorderTab("pane-scene-test", tab.id, 1);
    const moved = readTab(tab.id)!;
    expect(moved).not.toBe(tab);
    await vi.advanceTimersByTimeAsync(SCENE_FALLBACK_SETTLE_MS);
    await saving;

    expect(write).not.toHaveBeenCalled();
    expect(moved.content).toContain("moved");
    expect(moved.saveError).toContain("push");
    expect(isDirty(moved)).toBe(true);
  });

  test("a lost scene socket retains its claim until a fresh snapshot and live flush", async () => {
    vi.useFakeTimers();
    const write = vi.spyOn(api, "write");
    const [tab] = installTabs([sceneTab()]);
    const { session, sock, binding } = attached(tab);
    session.pushScene([elem("local", 2)]);
    tab.content = sceneBufferWith("local");
    const saving = saveTab(tab);
    await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS + SCENE_FALLBACK_SETTLE_MS + 1);
    await saving;
    sock.frame(snap([]));
    expect(tab.unresolvedLivePush).toBe(true);
    expect(write, "same-socket snapshot cannot settle the claim").not.toHaveBeenCalled();
    sock.drop();
    expect(binding.pending.map((e) => e.id)).toContain("local");
    expect(tab.unresolvedLivePush).toBe(true);
    expect(write, "socket close cannot settle the claim").not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(600);
    const back = lastSocket();
    back.open();
    back.frame(snap([]));
    expect(back.frames("push")).toHaveLength(1);
    const recovered = saveTab(tab);
    back.frame({ type: "push-ok", version: 1 });
    back.frame({ type: "flush", dirty: false, mtime_ns: "9000000000" });
    await recovered;
    expect(write).not.toHaveBeenCalled();
    expect(tab.saveError).toBeNull();
    expect(isDirty(tab)).toBe(false);
  });
});

// The authority acks a push at once and writes the file after its debounce,
// and it acks a push that changed nothing and writes nothing after it. So the
// ack says which it was, and a save that waited on the push answers saved only
// once the file holds it.
describe("a save that waits on this window's own push", () => {
  /// A save waiting on the session's flush, and what it has answered so far:
  /// null until it answers.
  function waitingSave(session: SceneSession): () => boolean | null {
    let answer: boolean | null = null;
    void session.flush().then((ok) => {
      answer = ok;
    });
    return () => answer;
  }

  test("answers at the authority's flush frame when the push changed the scene, not at its ack", async () => {
    const [tab] = installTabs([sceneTab()]);
    const { session, sock } = attached(tab!);
    session.pushScene([elem("mine", 2)]);
    const answer = waitingSave(session);
    sock.frame({ type: "push-ok", version: 1, changed: true });
    await flushMicro();
    const atAck = answer();
    sock.frame({ type: "flush", dirty: false, mtime_ns: "2000000000" });
    await flushMicro();

    expect({ atAck, atFlush: answer() }).toEqual({ atAck: null, atFlush: true });
  });

  test.each([
    ["changed nothing", { changed: false }],
    ["does not say whether it changed anything", {}],
  ])("answers at the ack of a push that %s", async (_what, said) => {
    const [tab] = installTabs([sceneTab()]);
    const { session, sock } = attached(tab!);
    session.pushScene([elem("mine", 2)]);
    const answer = waitingSave(session);
    sock.frame({ type: "push-ok", version: 0, ...said });
    await flushMicro();

    expect(answer()).toBe(true);
  });

  test("still waits for the flush frame of a peer's edit when its own push changed nothing", async () => {
    const [tab] = installTabs([sceneTab()]);
    const { session, sock } = attached(tab!);
    sock.frame({ type: "update", version: 1, elements: [elem("peer", 2)] });
    session.pushScene([elem("mine", 2)]);
    const answer = waitingSave(session);
    sock.frame({ type: "push-ok", version: 1, changed: false });
    await flushMicro();
    const atAck = answer();
    sock.frame({ type: "flush", dirty: false, mtime_ns: "2000000000" });
    await flushMicro();

    expect({ atAck, atFlush: answer() }).toEqual({ atAck: null, atFlush: true });
  });
});

// A tab can hold a session and no board: a restored drawing nobody brought to
// the front, or a board whose library never reported its init. Its buffer is
// as old as its load while the session keeps stamping the authority's tokens
// on the tab, so a classic write of it would pass the server's check and
// delete every element a peer drew since.
describe("a save of a drawing whose session has no canvas", () => {
  /// What the save line says of a save refused for want of a board.
  const NO_BOARD_SAID = "the server has not confirmed writing it, and this tab has no board open to save it from";

  /// A tab attached with no canvas bound, over an authority a peer has
  /// drawn on since the tab's load and has not written.
  function unboundOverPeerEdit() {
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2" });
    const [tab] = installTabs([sceneTab()]);
    const session = acquireSceneSession(tab!)!;
    const sock = lastSocket();
    sock.open();
    sock.frame(snap());
    sock.frame({ type: "update", version: 1, elements: [elem("peer", 2)] });
    return { tab: tab!, session, sock, write };
  }

  test("writes nothing when its flush fails by an error frame, and says the file was not saved", async () => {
    const { tab, session, sock, write } = unboundOverPeerEdit();
    const saving = saveTab(tab);
    sock.frame({ type: "flush", dirty: true, error: "disk full" });
    await saving;
    await flushMicro();

    expect({ writes: write.mock.calls.length, said: tab.saveError }).toEqual({
      writes: 0,
      said: "the server could not write it (disk full)",
    });
    expect({ state: tab.doc?.state, owns: session.ownsSaves(), unflushed: isDocUnflushed(tab.id) }).toEqual({
      state: "attached",
      owns: true,
      unflushed: true,
    });
  });

  test("writes nothing when its flush times out, says why, and saves once the authority has written", async () => {
    vi.useFakeTimers();
    const { tab, sock, write } = unboundOverPeerEdit();
    const saving = saveTab(tab);
    await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS + SCENE_FALLBACK_SETTLE_MS + 1);
    await saving;
    expect({ writes: write.mock.calls.length, said: tab.saveError }).toEqual({
      writes: 0,
      said: NO_BOARD_SAID,
    });

    sock.frame({ type: "flush", dirty: false, mtime_ns: "2000000000" });
    await saveTab(tab);
    expect({ writes: write.mock.calls.length, said: tab.saveError ?? null }).toEqual({ writes: 0, said: null });
  });

  test("with a canvas bound, the same failed flush falls back to the classic write", async () => {
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2" });
    const [tab] = installTabs([sceneTab()]);
    const { session, sock } = attached(tab!);
    sock.frame({ type: "update", version: 1, elements: [elem("peer", 2)] });
    const saving = saveTab(tab!);
    sock.frame({ type: "flush", dirty: true, error: "disk full" });
    await saving;
    await flushMicro();

    expect({ writes: write.mock.calls.length, owns: session.ownsSaves() }).toEqual({ writes: 1, owns: true });
  });

  // The buffer is no more the session's to write once the session stops
  // owning saves: nothing has mirrored a board into it either way.
  test("writes nothing at the save after one its session degraded under", async () => {
    vi.useFakeTimers();
    const { tab, sock, write } = unboundOverPeerEdit();
    const saving = saveTab(tab);
    // Past the reconnect grace, inside the flush's wait.
    sock.drop();
    vi.advanceTimersByTime(600);
    lastSocket().drop();
    vi.advanceTimersByTime(1200);
    lastSocket().drop();
    await saving;
    const first = write.mock.calls.length;
    // The redial's socket is open and has sent no snapshot, so no outage
    // pauses a classic write.
    await vi.advanceTimersByTimeAsync(2000);
    lastSocket().open();
    const before = { state: tab.doc?.state, paused: isDocSavePaused(tab) };
    await saveTab(tab);

    expect({ before, first, second: write.mock.calls.length - first, said: tab.saveError ?? null }).toEqual({
      before: { state: "degraded", paused: false },
      first: 0,
      second: 0,
      said: NO_BOARD_SAID,
    });
  });

  test.each([
    ["a permanent error", { type: "error", message: "scene too big", reason: "doc-too-large" }, "degraded"],
    ["a closed frame", { type: "closed", reason: "reset" }, "off"],
  ])("writes nothing after %s inside the wait, at that save or the next", async (_what, frame, state) => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const { tab, sock, write } = unboundOverPeerEdit();
    const saving = saveTab(tab);
    sock.frame(frame);
    await saving;
    const first = write.mock.calls.length;
    await saveTab(tab);
    await flushMicro();

    expect({ state: tab.doc?.state, first, second: write.mock.calls.length - first, said: tab.saveError ?? null }).toEqual({
      state,
      first: 0,
      second: 0,
      said: NO_BOARD_SAID,
    });
  });

  // A release resolves the wait, and whatever released the session owns the
  // tab from there: a switch to Source, a rename, a reload, a close.
  test.each([
    ["nothing of this window's unresolved", false, null],
    ["a push of this window's on the wire", true, "the previous live push has not been confirmed"],
  ])("a session released inside the wait, with %s, leaves the tab as its release did", async (_what, pushing, said) => {
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2" });
    const [tab] = installTabs([sceneTab()]);
    const { session, sock } = attached(tab!);
    sock.frame({ type: "update", version: 1, elements: [elem("peer", 2)] });
    if (pushing) session.pushScene([elem("mine", 2)]);
    const saving = saveTab(tab!);
    session.release({ immediate: true });
    await saving;
    await flushMicro();

    expect({ writes: write.mock.calls.length, said: tab!.saveError ?? null, status: tab!.doc }).toEqual({
      writes: 0,
      said,
      status: undefined,
    });
  });

  test.each<[string, (at: { session: SceneSession; sock: FakeSocket }) => void]>([
    [
      "a board binds",
      ({ session }) => {
        const binding = new FakeBinding();
        binding.session = session;
        session.bindCanvas(binding);
      },
    ],
    ["the session is released", ({ session }) => session.release({ immediate: true })],
    [
      "a new socket's snapshot says the file holds the scene",
      ({ sock }) => {
        sock.drop();
        vi.advanceTimersByTime(600);
        lastSocket().open();
        lastSocket().frame(snap([elem("peer", 2)]));
      },
    ],
  ])("the refusal's reason goes when %s", async (_what, then) => {
    vi.useFakeTimers();
    const { tab, session, sock } = unboundOverPeerEdit();
    const saving = saveTab(tab);
    await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS + 1);
    await saving;
    const refused = tab.saveError ?? null;
    then({ session, sock });

    expect({ refused, after: tab.saveError ?? null }).toEqual({ refused: NO_BOARD_SAID, after: null });
  });
});

// ---- lifecycle ----------------------------------------------------------------

describe("lifecycle", () => {
  test("removed routes into the missing-file machinery", () => {
    const [tab] = installTabs([sceneTab()]);
    const { sock } = attached(tab);
    sock.frame({ type: "removed" });
    expect(tab.savedMtimeNs).toBeNull();
    expect(tab.savedMtime).toBeNull();
    expect(tab.authorityVersion).toBeNull();
  });

  // chan-server takes no push into a session that let its file go: it
  // refuses the push by the name `removed` and closes the socket, after the
  // `removed` it said when the file went, or with that frame left unsent
  // where the push was there to read first. A scene's push cannot land
  // twice, so either word answers it: the stroke stays the tab's unsaved
  // scene, the tab is missing its file, and no push is left in doubt to hold
  // Save here.
  test.each([
    ["removed, then the refusal", [{ type: "removed" }, { type: "error", reason: "removed", message: "the file is gone" }]],
    ["the refusal alone", [{ type: "error", reason: "removed", message: "the file is gone" }]],
  ] as const)("a stroke on the wire as the session lets its file go, %s: the tab is missing its file, unsaved, with no push in doubt", (_heard, frames) => {
    const [tab] = installTabs([sceneTab()]);
    const { session, sock, binding } = attached(tab);
    binding.pending = [elem("stroke")];
    const sent = session.pushScene([elem("stroke")]);
    for (const frame of frames) {
      if (sceneSessionFor(tab.id) === undefined) break;
      sock.frame(frame);
      // What the tab's host does for a tab missing its file.
      if (tab.fileMissing !== null) releaseSceneSession(tab.id, { immediate: true });
    }

    expect({ sent, pushes: sock.frames("push").length, missing: tab.fileMissing !== null, token: tab.savedMtimeNs ?? null,
      version: tab.authorityVersion ?? null, pushUnanswered: tab.unresolvedLivePush === true, paused: isDocSavePaused(tab),
      session: sceneSessionFor(tab.id) !== undefined }).toEqual({
      sent: true, pushes: 1, missing: true, token: null, version: null, pushUnanswered: false, paused: false, session: false,
    });
  });

  // A guard: a push whose socket was lost before the file went is answered
  // by nothing the page heard, and stays in doubt.
  test("a stroke whose socket was lost, then removed on the next socket: that push stays in doubt", () => {
    vi.useFakeTimers();
    const [tab] = installTabs([sceneTab()]);
    const { session, sock, binding } = attached(tab);
    binding.pending = [elem("stroke")];
    session.pushScene([elem("stroke")]);
    sock.drop();
    vi.advanceTimersByTime(500);
    const next = lastSocket();
    next.open();
    next.frame({ type: "removed" });
    if (tab.fileMissing !== null) releaseSceneSession(tab.id, { immediate: true });

    expect({ another: next !== sock, missing: tab.fileMissing !== null, pushUnanswered: tab.unresolvedLivePush === true })
      .toEqual({ another: true, missing: true, pushUnanswered: true });
  });

  test("release lingers for a remount and immediate release detaches now", () => {
    vi.useFakeTimers();
    const tab = sceneTab();
    const { session, sock } = attached(tab);
    session.release();
    expect(sceneSessionFor(tab.id)).toBe(session);
    session.retain();
    vi.advanceTimersByTime(1000);
    expect(sceneSessionFor(tab.id)).toBe(session);
    expect(sock.closedByClient).toBe(false);

    session.release({ immediate: true });
    expect(sceneSessionFor(tab.id)).toBeUndefined();
    expect(sock.closedByClient).toBe(true);
    expect(tab.doc).toBeUndefined();
  });

  // A pane's close leaves each session to its host's lingering release, so a
  // board torn down with the pane can still hand over what it commits. A
  // forced one drops that, as a forced tab close does.
  test.each([
    ["a pane's close leaves its tab's session attached", undefined, false],
    ["a forced pane close detaches its tab's session at once", { force: true }, true],
  ])("%s", async (_what, opts, detached) => {
    const [tab] = installTabs([sceneTab()]);
    const { sock } = attached(tab!);
    await closePane("pane-scene-test", opts);

    expect({ gone: readTab(tab!.id) === undefined, detached: sock.closedByClient }).toEqual({ gone: true, detached });
  });

  test("Reload from disk answered with a file another program put at the path, heard before the session's removal: the session is released first, so the removal reaches nobody and the tab keeps the file it took", async () => {
    const [tab] = installTabs([sceneTab({ diskConflicted: true })]);
    const session = acquireSceneSession(tab!)!;
    const sock = lastSocket();
    const binding = new FakeBinding();
    binding.session = session;
    session.bindCanvas(binding);
    sock.open();
    // The authority holds a disk conflict: another program deleted the file.
    sock.frame(snap([], { conflicted: true }));
    // The reload finds the file gone and says so to every attachment, then
    // the route reads the file another program put at the path since, which
    // no session holds: its own time, and no session's version.
    const RECREATED = sceneBufferWith("theirs");
    vi.spyOn(api, "resolveSessionConflict").mockResolvedValue({
      path: tab!.path, content: RECREATED, mtime: 3, mtime_ns: "3000000000", disk_conflicted: false, writable: true,
    } as Awaited<ReturnType<typeof api.resolveSessionConflict>>);
    const reloading = forceReloadFromDisk(tab!.id);
    await vi.waitFor(() => expect(confirmState.open).toBe(true));
    resolveConfirm(true);
    await reloading;
    // The removal, said on the socket before the answer, arrives after it.
    sock.frame({ type: "removed" });

    expect({ missing: tab!.fileMissing !== null, content: tab!.content, mtimeNs: tab!.savedMtimeNs ?? null,
      conflicted: tab!.diskConflicted ?? false, session: sceneSessionFor(tab!.id) === undefined,
      detached: sock.closedByClient }).toEqual({
      missing: false, content: RECREATED, mtimeNs: "3000000000", conflicted: false, session: true, detached: true,
    });
  });
});

// chan-server refuses a push whole, and applies none of it, by these names:
// a move holds the session it wrote for its rename (`moving`), a storage
// reset holds the editors (`resetting`), the scene does not parse
// (`bad-scene`), or it is past the size limit (`doc-too-large`). Such a
// refusal on the socket of the push on the wire answers that push: its
// elements are the board's unsent strokes, and no push is in doubt.
describe("a push the server refuses whole", () => {
  const ids = (sock: FakeSocket) => sock.frames("push").map((p) => (p.elements as WireElement[]).map((el) => el.id));

  beforeEach(() => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
  });

  /// A board attached over nothing, its stroke on the wire, mirrored into
  /// the tab.
  function strokeOnTheWire() {
    const [tab] = installTabs([sceneTab()]);
    const { session, sock, binding } = attached(tab!);
    binding.pending = [elem("stroke")];
    binding.flushPendingLocal();
    tab!.content = bufferOf("stroke");
    return { tab: tab!, session, sock, binding };
  }

  test.each([["moving"], ["resetting"], ["bad-scene"]])("refused as %s: the stroke goes back to the board with no push in doubt, and the next snapshot's flush sends it once", (reason) => {
    vi.useFakeTimers();
    const { tab, sock, binding } = strokeOnTheWire();
    sock.frame({ type: "error", message: "the push was not applied", reason });
    sock.drop();
    const refused = { pushUnanswered: tab.unresolvedLivePush === true, handed: binding.pending.map((el) => el.id),
      state: tab.doc?.state };
    vi.advanceTimersByTime(600);
    const retry = lastSocket();
    retry.open();
    hello(retry);
    retry.frame(snap());

    expect({ refused, dials: sockets.length, resent: ids(retry), state: tab.doc?.state }).toEqual({
      refused: { pushUnanswered: false, handed: ["stroke"], state: "reconnecting" },
      dials: 2,
      resent: [["stroke"]],
      state: "attached",
    });
  });

  test("refused as doc-too-large: the session stops for good, and no push is in doubt to hold the files route's save", async () => {
    const { tab, sock, binding } = strokeOnTheWire();
    sock.frame({ type: "error", message: "scene too big", reason: "doc-too-large" });
    sock.drop();
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2000000000" });
    await saveTab(tab);

    expect({ pushUnanswered: tab.unresolvedLivePush === true, handed: binding.pending.map((el) => el.id),
      state: tab.doc?.state, writes: write.mock.calls.length, wrote: String(write.mock.calls[0]?.[1]) }).toEqual({
      pushUnanswered: false, handed: ["stroke"], state: "degraded", writes: 1, wrote: bufferOf("stroke"),
    });
  });

  // A move another window asked for refuses this window's push, and the move
  // takes the file away: the redial meets a session that let its file go,
  // which says so after a snapshot that names no file. The stroke is the
  // tab's unsaved scene, and Save here writes it.
  test("refused as moving, then the move ends with the file gone: the tab is missing its file with no push in doubt, and Save here writes the stroke", async () => {
    vi.useFakeTimers();
    const { tab, sock } = strokeOnTheWire();
    sock.frame({ type: "error", message: "the file is being moved; the edit was not applied and is sent again later", reason: "moving" });
    sock.drop();
    vi.advanceTimersByTime(600);
    const retry = lastSocket();
    retry.open();
    hello(retry);
    retry.frame(snap([], { mtime_ns: null }));
    retry.frame({ type: "removed" });
    // What the tab's host does for a tab missing its file.
    if (tab.fileMissing !== null) releaseSceneSession(tab.id, { immediate: true });
    vi.useRealTimers();
    vi.spyOn(api, "read").mockRejectedValue(new ApiError(404, "not found"));
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2000000000" });
    await saveMissingTabHere(tab.id);

    expect({ missing: tab.fileMissing !== null, pushUnanswered: tab.unresolvedLivePush === true,
      writes: write.mock.calls.length, wrote: String(write.mock.calls[0]?.[1]), line: tab.saveError ?? null }).toEqual({
      missing: false, pushUnanswered: false, writes: 1, wrote: bufferOf("stroke"), line: null,
    });
  });

  // A frame the server could not parse may have been any frame, and a
  // closed session's refusal follows its `closed`: neither says what came of
  // the push, which stays in doubt.
  test.each([["malformed-frame"], ["session-closed"]])("an error named %s answers no push: the push on the wire stays in doubt", (reason) => {
    vi.useFakeTimers();
    const { tab, sock } = strokeOnTheWire();
    sock.frame({ type: "error", message: "closing", reason });
    sock.drop();

    expect({ pushUnanswered: tab.unresolvedLivePush === true }).toEqual({ pushUnanswered: true });
  });
});

// The tab of a live board reads saved at each ack, before the authority has
// written the file. Where the session ends with no session of the server's
// left to write what it took into the file the tab is on, nothing says the
// file holds the tab's scene.
describe("a drawing whose session ends over strokes the server has not written", () => {
  const STROKE = sceneBufferWith("stroke");
  const SENTENCES = DOC_SAVE_SENTENCES;

  /// A board that drew a stroke, mirrored it into the buffer and heard the
  /// authority take it: the tab reads saved, and no flush has said the file
  /// holds the stroke.
  function taken() {
    const [tab] = installTabs([sceneTab()]);
    const f = attached(tab!);
    f.binding.pending.push(elem("stroke", 2));
    f.binding.flushPendingLocal();
    tab!.content = STROKE;
    f.session.bufferMirrored();
    f.sock.frame({ type: "push-ok", version: 1, changed: true });
    return { tab: tab!, id: tab!.id, ...f };
  }
  const reads = (id: string) => {
    const t = readTab(id)!;
    return { path: t.path, unsaved: isDirty(t), mark: t.unresolvedLiveSave === true, line: t.saveError ?? null };
  };
  const SAVED = { path: "boards/b.excalidraw", unsaved: false, mark: false, line: null };
  const UNWRITTEN = { path: "boards/b.excalidraw", unsaved: true, mark: true, line: SENTENCES.stoppedUnwritten };

  /// The socket is lost and the redial's attach is refused for good.
  async function refusedAtRedial(sock: FakeSocket, reason: string): Promise<void> {
    sock.drop();
    vi.advanceTimersByTime(600);
    const next = lastSocket();
    expect(next).not.toBe(sock);
    next.open();
    hello(next);
    next.frame({ type: "error", reason, message: "refused" });
    next.drop();
    await flushMicro();
  }
  /// The files route finds the drawing's file where it was.
  const fileIsThere = () => vi.spyOn(api, "read").mockResolvedValue({ path: "boards/b.excalidraw", content: SCENE_BUFFER,
    mtime: 1, mtime_ns: MTIME, writable: true } as Awaited<ReturnType<typeof api.read>>);

  beforeEach(() => {
    vi.useFakeTimers();
    vi.spyOn(console, "warn").mockImplementation(() => {});
  });

  // The session that took the stroke is not there to write it, and no other
  // will be.
  test.each([["doc-too-large"], ["attach-failed"]])("a stroke the server took and has not written, the socket lost, and the redial refused as %s: the tab reads unsaved, and its saves are the files route's", async (reason) => {
    fileIsThere();
    const f = taken();
    const before = reads(f.id);
    await refusedAtRedial(f.sock, reason);

    expect({ before, after: { ...reads(f.id), state: f.tab.doc?.state, held: isDocSavePaused(f.tab) } }).toEqual({
      before: SAVED,
      after: { ...UNWRITTEN, state: "degraded", held: false },
    });
  });

  test("the files route's save of such a tab writes the scene and ends the mark, and a save that fails leaves the close asking", async () => {
    fileIsThere();
    const write = vi.spyOn(api, "write").mockRejectedValueOnce(new Error("offline")).mockResolvedValue({ mtime: 3, mtime_ns: "3000000000" });
    const f = taken();
    await refusedAtRedial(f.sock, "doc-too-large");
    const closing = closeTab("pane-scene-test", f.id);
    await vi.waitFor(() => expect(confirmState.open).toBe(true));
    const asked = { writes: write.mock.calls.length, open: readTab(f.id) !== undefined, unsaved: isDirty(f.tab) };
    resolveConfirm(false);
    await closing;
    await saveTab(f.tab);

    expect({ asked, writes: write.mock.calls.length, wrote: String(write.mock.calls[1]?.[1]), ...reads(f.id) }).toEqual({
      asked: { writes: 1, open: true, unsaved: true },
      writes: 2, wrote: STROKE, ...SAVED,
    });
  });

  test("an element the board had not handed over at that end: the line says the server did not confirm the last edits", async () => {
    fileIsThere();
    const f = taken();
    f.binding.pending.push(elem("later", 2));
    f.tab.content = bufferOf("stroke", "later");
    f.session.bufferMirrored();
    await refusedAtRedial(f.sock, "attach-failed");

    expect(reads(f.id)).toEqual({ ...UNWRITTEN, line: SENTENCES.stoppedUnpushed });
  });

  test("a write error the server reported before that end stands as the line", async () => {
    fileIsThere();
    const f = taken();
    f.sock.frame({ type: "flush", dirty: true, error: "disk full" });
    await refusedAtRedial(f.sock, "attach-failed");

    expect(reads(f.id)).toEqual({ ...UNWRITTEN, line: "the server could not write it (disk full)" });
  });

  // A push refused for good is another matter: the session that refused it
  // holds what it took before and writes it.
  test("a push the server refuses for good after a stroke it took: the refusal marks nothing", () => {
    const f = taken();
    f.binding.pending.push(elem("huge", 2));
    f.binding.flushPendingLocal();
    f.sock.frame({ type: "error", reason: "doc-too-large", message: "scene too big" });

    expect({ state: f.tab.doc?.state, mark: f.tab.unresolvedLiveSave === true, line: f.tab.saveError ?? null }).toEqual({
      state: "degraded", mark: false, line: null,
    });
  });

  // Guards: a first dial the server refuses has heard no server that held the
  // tab's scene, and a session no board has adopted the scene of holds
  // nothing the tab's buffer has.
  test("a first dial refused for good: the tab reads saved, as the files route left it", async () => {
    fileIsThere();
    const [tab] = installTabs([sceneTab()]);
    const session = acquireSceneSession(tab!)!;
    const binding = new FakeBinding();
    binding.session = session;
    session.bindCanvas(binding);
    const sock = lastSocket();
    sock.open();
    hello(sock);
    sock.frame({ type: "error", reason: "attach-failed", message: "refused" });
    sock.drop();
    await flushMicro();

    expect({ ...reads(tab!.id), state: tab!.doc?.state }).toEqual({ ...SAVED, state: "degraded" });
  });

  test.each([
    ["the file", "boards/b.excalidraw", "boards/moved.excalidraw", "boards/moved.excalidraw"],
    ["its folder", "boards", "sketches", "sketches/b.excalidraw"],
  ])("a stroke the server took and has not written, then the rename of %s: the tab reads unsaved at its new path", (_what, from, to, path) => {
    const f = taken();
    const before = reads(f.id);
    rekeyTabsForRename(from, to);

    expect({ before, renamed: { ...reads(f.id), session: sceneSessionFor(f.id) !== undefined, detached: f.sock.closedByClient } }).toEqual({
      before: SAVED,
      renamed: { ...UNWRITTEN, path, session: false, detached: true },
    });
  });

  test("a session no board has adopted the scene of, whose authority holds changes it has not written, then the rename: the tab reads saved", () => {
    const [tab] = installTabs([sceneTab()]);
    acquireSceneSession(tab!);
    const sock = lastSocket();
    sock.open();
    sock.frame(snap([elem("peer", 2)], { dirty: true }));
    rekeyTabsForRename("boards/b.excalidraw", "boards/moved.excalidraw");

    expect({ ...reads(tab!.id), detached: sock.closedByClient }).toEqual({ ...SAVED, path: "boards/moved.excalidraw", detached: true });
  });

  // Guards: what the authority said it wrote went with the file, and a
  // release that leaves the tab at its path leaves the write to the server.
  test("a stroke taken and written, then the rename: the tab reads saved at its new path", () => {
    const f = taken();
    f.sock.frame({ type: "flush", dirty: false, mtime_ns: "2000000000" });
    rekeyTabsForRename("boards/b.excalidraw", "boards/moved.excalidraw");

    expect(reads(f.id)).toEqual({ ...SAVED, path: "boards/moved.excalidraw" });
  });

  test("a stroke taken and not written, then a release at the same path: the tab reads saved", () => {
    const f = taken();
    releaseSceneSession(f.id, { immediate: true });

    expect({ ...reads(f.id), detached: f.sock.closedByClient }).toEqual({ ...SAVED, detached: true });
  });

  // The mark is settled at a session's first end only: a later one heard
  // nothing since, while the files route may have written the scene.
  test("a refused attach, the files route's save, then the rename: the tab reads saved at its new path", async () => {
    fileIsThere();
    vi.spyOn(api, "write").mockResolvedValue({ mtime: 3, mtime_ns: "3000000000" });
    const f = taken();
    await refusedAtRedial(f.sock, "doc-too-large");
    await saveTab(f.tab);
    const written = reads(f.id);
    rekeyTabsForRename("boards/b.excalidraw", "boards/moved.excalidraw");

    expect({ written, renamed: reads(f.id) }).toEqual({ written: SAVED, renamed: { ...SAVED, path: "boards/moved.excalidraw" } });
  });

  describe("and the session that takes the tab at its new path", () => {
    /// The tab after the rename, taken by a session at its new path with the
    /// board that drew the stroke bound to it. What a board marks as the
    /// authority's is of one session, so the stroke is the board's to offer
    /// until this session's snapshot holds it.
    function takenAgain(f: ReturnType<typeof taken>, heldByTheFile: WireElement[], word: Parameters<typeof snap>[1] = {}) {
      rekeyTabsForRename("boards/b.excalidraw", "boards/moved.excalidraw");
      const tab = readTab(f.id)!;
      const session = acquireSceneSession(tab)!;
      const sock = lastSocket();
      const board = new FakeBinding();
      board.session = session;
      board.pending = [elem("stroke", 2)];
      session.bindCanvas(board);
      sock.open();
      sock.frame(snap(heldByTheFile, word));
      return { tab, session, sock, board };
    }
    const MOVED = { ...SAVED, path: "boards/moved.excalidraw" };
    const MOVED_UNWRITTEN = { ...UNWRITTEN, path: "boards/moved.excalidraw" };
    const pushed = (sock: FakeSocket) => sock.frames("push").map((p) => (p.elements as WireElement[]).map((el) => el.id));

    test("over a file the move brought with the stroke in it: nothing is pushed, and the mark ends at the snapshot that says it is written", () => {
      const next = takenAgain(taken(), [elem("stroke", 2)]);

      expect({ ...reads(next.tab.id), pushed: pushed(next.sock), state: next.tab.doc?.state }).toEqual({
        ...MOVED, pushed: [], state: "attached",
      });
    });

    test("over a file that lacks the stroke: the board pushes it, and the mark ends at the flush that says it is written", () => {
      const next = takenAgain(taken(), []);
      const atTheSnapshot = { ...reads(next.tab.id), pushed: pushed(next.sock) };
      next.sock.frame({ type: "push-ok", version: 1, changed: true });
      const taken2 = reads(next.tab.id);
      next.sock.frame({ type: "flush", dirty: false, mtime_ns: "3000000000" });

      expect({ atTheSnapshot, taken: taken2, written: reads(next.tab.id) }).toEqual({
        atTheSnapshot: { ...MOVED_UNWRITTEN, pushed: [["stroke"]] },
        taken: MOVED_UNWRITTEN,
        written: MOVED,
      });
    });

    // Guards: each leaves the mark for the word that says the scene written.
    test("a read-only tab's board cannot push the stroke the file lacks: the mark stays", () => {
      const f = taken();
      f.tab.readMode = true;
      const next = takenAgain(f, []);

      expect({ ...reads(next.tab.id), pushed: pushed(next.sock) }).toEqual({ ...MOVED_UNWRITTEN, pushed: [] });
    });

    test("an authority that holds the scene unwritten: the mark stays until its flush", () => {
      const next = takenAgain(taken(), [elem("stroke", 2)], { dirty: true });
      const atTheSnapshot = reads(next.tab.id);
      next.sock.frame({ type: "flush", dirty: false, mtime_ns: "3000000000" });

      expect({ atTheSnapshot, written: reads(next.tab.id) }).toEqual({ atTheSnapshot: MOVED_UNWRITTEN, written: MOVED });
    });

    test("an authority that names no file time, taken once it has said no removed within the bound: the mark stays", async () => {
      const next = takenAgain(taken(), [elem("stroke", 2)], { mtime_ns: null });
      await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS + 1);

      expect({ ...reads(next.tab.id), state: next.tab.doc?.state, token: next.tab.savedMtimeNs ?? null }).toEqual({
        ...MOVED_UNWRITTEN, state: "attached", token: null,
      });
    });

    test("a session with no board bound speaks for no buffer: the mark stays", () => {
      const f = taken();
      rekeyTabsForRename("boards/b.excalidraw", "boards/moved.excalidraw");
      acquireSceneSession(readTab(f.id)!);
      const sock = lastSocket();
      sock.open();
      sock.frame(snap([elem("stroke", 2)]));

      expect({ ...reads(f.id), state: readTab(f.id)!.doc?.state }).toEqual({ ...MOVED_UNWRITTEN, state: "attached" });
    });

    test("a tab that holds an element past its saved scene: the mark stays with it", () => {
      const f = taken();
      f.binding.pending.push(elem("later", 2));
      f.tab.content = bufferOf("stroke", "later");
      f.session.bufferMirrored();
      // The file the move brought holds both, and the board marks them the
      // authority's at the snapshot: nothing says the buffer's text is saved.
      const next = takenAgain(f, [elem("stroke", 2), elem("later", 2)]);

      expect({ ...reads(next.tab.id), pushed: pushed(next.sock) }).toEqual({
        ...MOVED_UNWRITTEN, line: SENTENCES.stoppedUnpushed, pushed: [],
      });
    });

    test("a session that has stopped for good owns no mark: a snapshot on its open socket ends none", () => {
      const next = takenAgain(taken(), [elem("stroke", 2)], { dirty: true });
      next.sock.frame({ type: "error", reason: "doc-too-large", message: "scene too big" });
      next.sock.frame(snap([elem("stroke", 2)]));

      expect({ ...reads(next.tab.id), state: next.tab.doc?.state }).toEqual({ ...MOVED_UNWRITTEN, state: "degraded" });
    });
  });
});

// chan-server says a write it could not make with a flush frame that carries
// the error: after repeated failures, and at a close of the session over a
// scene its file does not hold, where `closed` follows. Its session then holds
// a stroke the file lacks, or is gone with it.
describe("a drawing whose server says it could not write a stroke it took, or closes over it", () => {
  const STROKE = sceneBufferWith("stroke");
  const SENTENCES = DOC_SAVE_SENTENCES;
  const CLOSED_UNWRITTEN = "the drawing session closed before its scene was written to the file";

  /// A board that drew a stroke, mirrored it into the buffer and heard the
  /// authority take it: the tab reads saved, and no flush has said the file
  /// holds the stroke.
  function taken() {
    const [tab] = installTabs([sceneTab()]);
    const f = attached(tab!);
    f.binding.pending.push(elem("stroke", 2));
    f.binding.flushPendingLocal();
    tab!.content = STROKE;
    f.session.bufferMirrored();
    f.sock.frame({ type: "push-ok", version: 1, changed: true });
    return { tab: tab!, id: tab!.id, ...f };
  }
  const reads = (id: string) => {
    const t = readTab(id)!;
    return { unsaved: isDirty(t), mark: t.unresolvedLiveSave === true, line: t.saveError ?? null, state: t.doc?.state ?? null };
  };
  /// What the board holds: no frame took the stroke off it, and the session
  /// has not seeded it again.
  const board = (f: ReturnType<typeof taken>) => ({ seeded: f.binding.snapshots.length, updates: f.binding.updates.length });
  const errorLine = (error: string) => `the server could not write it (${error})`;

  /// The close of the tab: whether it asks, and what it wrote before.
  async function closeAsks(f: ReturnType<typeof taken>, write: ReturnType<typeof vi.spyOn>) {
    const closing = closeTab("pane-scene-test", f.id);
    await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS + SCENE_FALLBACK_SETTLE_MS + 1);
    const asked = confirmState.open;
    if (asked) resolveConfirm(false);
    await closing;
    return { asked, open: readTab(f.id) !== undefined, writes: write.mock.calls.length };
  }

  beforeEach(() => {
    vi.useFakeTimers();
    vi.spyOn(console, "warn").mockImplementation(() => {});
  });

  test("a write error the server reports over a stroke it took: the tab reads unsaved with the error as its line, the board keeps the stroke, and the close asks", async () => {
    const write = vi.spyOn(api, "write").mockRejectedValue(new Error("offline"));
    const f = taken();
    const before = reads(f.id);
    f.sock.frame({ type: "flush", dirty: true, error: "disk full" });

    expect({ before, after: reads(f.id), board: board(f), close: await closeAsks(f, write) }).toEqual({
      before: { unsaved: false, mark: false, line: null, state: "attached" },
      after: { unsaved: true, mark: true, line: errorLine("disk full"), state: "attached" },
      board: { seeded: 1, updates: 0 },
      close: { asked: true, open: true, writes: 1 },
    });
  });

  test("the close of the server's session over a stroke its file does not hold: its error and then closed leave the tab unsaved with that error, and the files route's save writes the stroke and ends the mark", async () => {
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 3, mtime_ns: "3000000000" });
    const f = taken();
    f.sock.frame({ type: "flush", dirty: true, error: CLOSED_UNWRITTEN });
    f.sock.frame({ type: "closed", reason: "reset" });
    const after = { ...reads(f.id), board: board(f), redials: sockets.length - 1 };
    await saveTab(f.tab);

    expect({ after, wrote: String(write.mock.calls[0]?.[1]), saved: reads(f.id) }).toEqual({
      after: { unsaved: true, mark: true, line: errorLine(CLOSED_UNWRITTEN), state: "off", board: { seeded: 1, updates: 0 }, redials: 0 },
      wrote: STROKE,
      saved: { unsaved: false, mark: false, line: null, state: "off" },
    });
  });

  test("a closed frame over a stroke the server took, with no word that it wrote it: the tab reads unsaved, and the close asks", async () => {
    const write = vi.spyOn(api, "write").mockRejectedValue(new Error("offline"));
    const f = taken();
    f.sock.frame({ type: "closed", reason: "shutdown" });

    expect({ after: reads(f.id), close: await closeAsks(f, write) }).toEqual({
      after: { unsaved: true, mark: true, line: SENTENCES.stoppedUnwritten, state: "off" },
      close: { asked: true, open: true, writes: 1 },
    });
  });

  // The error says the server holds what it could not write, whatever its
  // last flush said: a Reload from disk would discard it.
  test("a write error heard after a flush said the scene written: the tab reads unsaved, and the session counts the scene unwritten", () => {
    const f = taken();
    f.sock.frame({ type: "flush", dirty: false, mtime_ns: "2000000000" });
    const written = { ...reads(f.id), unflushed: isDocUnflushed(f.id) };
    f.sock.frame({ type: "flush", dirty: true, error: "disk full" });

    expect({ written, errored: { ...reads(f.id), unflushed: isDocUnflushed(f.id) } }).toEqual({
      written: { unsaved: false, mark: false, line: null, state: "attached", unflushed: false },
      errored: { unsaved: true, mark: true, line: errorLine("disk full"), state: "attached", unflushed: true },
    });
  });

  test("a flush that says the scene is written after a write error ends the mark", () => {
    const f = taken();
    f.sock.frame({ type: "flush", dirty: true, error: "disk full" });
    f.sock.frame({ type: "flush", dirty: false, mtime_ns: "2000000000" });

    expect(reads(f.id)).toEqual({ unsaved: false, mark: false, line: null, state: "attached" });
  });

  // Guards: a scene the authority said it wrote is in the file, and a session
  // no board has adopted the scene of holds nothing the tab's buffer has.
  test("a closed frame over a stroke the server said it wrote marks nothing", () => {
    const f = taken();
    f.sock.frame({ type: "flush", dirty: false, mtime_ns: "2000000000" });
    f.sock.frame({ type: "closed", reason: "reset" });

    expect(reads(f.id)).toEqual({ unsaved: false, mark: false, line: null, state: "off" });
  });

  test("a write error and a closed frame on a session no board has adopted the scene of: the line says the error, and nothing is marked", () => {
    const [tab] = installTabs([sceneTab()]);
    acquireSceneSession(tab!);
    const sock = lastSocket();
    sock.open();
    sock.frame(snap([]));
    sock.frame({ type: "update", version: 1, elements: [elem("theirs", 2)] });
    sock.frame({ type: "flush", dirty: true, error: "disk full" });
    const errored = reads(tab!.id);
    sock.frame({ type: "closed", reason: "reset" });

    expect({ errored, closed: reads(tab!.id) }).toEqual({
      errored: { unsaved: false, mark: false, line: errorLine("disk full"), state: "attached" },
      closed: { unsaved: false, mark: false, line: errorLine("disk full"), state: "off" },
    });
  });
});

describe("an authority that holds no file, met at a socket's first snapshot", () => {
  /// A session for `tab` with a board bound, its socket open and greeted and
  /// no snapshot yet. `pending` are elements the board holds that no
  /// authority has taken.
  function greeted(tab: FileTab, pending: WireElement[] = []) {
    const session = acquireSceneSession(tab)!;
    const sock = lastSocket();
    const binding = new FakeBinding();
    binding.session = session;
    binding.pending = pending;
    session.bindCanvas(binding);
    sock.open();
    hello(sock);
    return { session, sock, binding };
  }
  /// What chan-server answers an attach to a session whose file went: the
  /// scene it let go, clean, with no conflict and no file time. `removed`
  /// follows it.
  const letGo = () => snap([elem("let-go")], { mtime_ns: null });
  const handed = (binding: FakeBinding) => binding.snapshots.map((s) => s.elements.map((el) => el.id));

  test("a clean drawing: the board is handed nothing of the scene the session let go and the tab keeps its token, and the removed that follows leaves the tab missing its file with its own scene", () => {
    const [tab] = installTabs([sceneTab()]);
    const { sock, binding } = greeted(tab);
    sock.frame(letGo());
    const waiting = { handed: handed(binding), state: tab.doc?.state, token: tab.savedMtimeNs ?? null };
    sock.frame({ type: "removed" });

    expect({ waiting, handed: handed(binding), pushes: sock.frames("push").length, missing: tab.fileMissing !== null,
      token: tab.savedMtimeNs ?? null, scene: tab.content === SCENE_BUFFER && tab.saved === SCENE_BUFFER }).toEqual({
      waiting: { handed: [], state: "connecting", token: "1000000000" },
      handed: [], pushes: 0, missing: true, token: null, scene: true,
    });
  });

  test("a clean drawing whose next snapshot on that socket names the file: the board is handed that scene and the session attaches", () => {
    const [tab] = installTabs([sceneTab()]);
    const { sock, binding } = greeted(tab);
    sock.frame(letGo());
    sock.frame(snap([elem("theirs")]));

    expect({ handed: handed(binding), state: tab.doc?.state, token: tab.savedMtimeNs ?? null, missing: tab.fileMissing !== null })
      .toEqual({ handed: [["theirs"]], state: "attached", token: MTIME, missing: false });
  });

  /// A drawing whose board holds an element no authority has taken, mirrored
  /// into the tab's buffer and not saved.
  const EDITED = SCENE_BUFFER.replace('"elements":[]', '"elements":[{"id":"mine"}]');
  const edited = () => sceneTab({ content: EDITED });

  // chan-server says removed at once after such a snapshot. An authority that
  // has not said it within the bound let no file go: it holds a file whose
  // time no token carries, and its snapshot is the socket's first.
  test("a snapshot that names no file time and no removed within the bound: the board is handed nothing while the session waits, and that scene once the bound has passed", async () => {
    vi.useFakeTimers();
    const [tab] = installTabs([sceneTab()]);
    const { sock, binding } = greeted(tab);
    sock.frame(letGo());
    await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS - 1);
    const waiting = { handed: handed(binding), state: tab.doc?.state, missing: tab.fileMissing !== null };
    await vi.advanceTimersByTimeAsync(2);

    expect({ waiting, handed: handed(binding), state: tab.doc?.state, missing: tab.fileMissing !== null }).toEqual({
      waiting: { handed: [], state: "connecting", missing: false }, handed: [["let-go"]], state: "attached", missing: false,
    });
  });

  test("a board that holds an element of its own, a snapshot that names no file time and no removed within the bound: the element is pushed once the bound has passed", async () => {
    vi.useFakeTimers();
    const [tab] = installTabs([edited()]);
    const { sock, binding } = greeted(tab, [elem("mine", 2)]);
    sock.frame(letGo());
    await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS - 1);
    const waiting = { handed: handed(binding), pushes: sock.frames("push").length };
    await vi.advanceTimersByTimeAsync(2);

    expect({ waiting, pushes: sock.frames("push").length, state: tab.doc?.state }).toEqual({
      waiting: { handed: [], pushes: 0 }, pushes: 1, state: "attached",
    });
  });

  // A guard: the removed that comes within the bound ends the wait, and the
  // snapshot kept for it is handed to nobody afterwards.
  test("a snapshot that names no file time, then removed: nothing is handed to the board once the bound has passed", async () => {
    vi.useFakeTimers();
    const [tab] = installTabs([sceneTab()]);
    const { sock, binding } = greeted(tab);
    sock.frame(letGo());
    sock.frame({ type: "removed" });
    await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS + 1);

    expect({ handed: handed(binding), missing: tab.fileMissing !== null }).toEqual({ handed: [], missing: true });
  });

  test("a drawing that holds an element of its own: the board is handed nothing of the scene the session let go and pushes nothing, a stroke made meanwhile is not taken, and the removed that follows leaves the tab missing its file and unsaved, the element still the board's, with no push in doubt", () => {
    const [tab] = installTabs([edited()]);
    const { session, sock, binding } = greeted(tab, [elem("mine", 2)]);
    sock.frame(letGo());
    const waiting = { handed: handed(binding), pushes: sock.frames("push").length, state: tab.doc?.state,
      token: tab.savedMtimeNs ?? null, stroke: session.pushScene([elem("stroke")]) };
    sock.frame({ type: "removed" });

    expect({ waiting, handed: handed(binding), pushes: sock.frames("push").length, missing: tab.fileMissing !== null,
      unsaved: isDirty(tab), board: binding.pending.map((el) => el.id), pushUnanswered: tab.unresolvedLivePush === true })
      .toEqual({
        waiting: { handed: [], pushes: 0, state: "connecting", token: "1000000000", stroke: false },
        handed: [], pushes: 0, missing: true, unsaved: true, board: ["mine"], pushUnanswered: false,
      });
  });

  test("a drawing that holds an element of its own, whose next snapshot on that socket names the file: the board is handed that scene and pushes its element", () => {
    const [tab] = installTabs([edited()]);
    const { sock, binding } = greeted(tab, [elem("mine", 2)]);
    sock.frame(letGo());
    sock.frame(snap([elem("theirs")]));

    expect({ handed: handed(binding), pushed: sock.frames("push").map((f) => (f.elements as WireElement[]).map((el) => el.id)),
      state: tab.doc?.state }).toEqual({ handed: [["theirs"]], pushed: [["mine"]], state: "attached" });
  });

  test("a snapshot that names no file time on a socket that had its own: the board is handed it, as it is any later snapshot", () => {
    const [tab] = installTabs([sceneTab()]);
    const { sock, binding } = greeted(tab);
    sock.frame(snap([elem("first")]));
    sock.frame(snap([elem("later")], { mtime_ns: null }));

    expect({ handed: handed(binding), state: tab.doc?.state }).toEqual({ handed: [["first"], ["later"]], state: "attached" });
  });

  test.each([
    ["holds scene it has not written", { dirty: true }],
    ["holds a disk conflict", { conflicted: true }],
  ])("a clean drawing whose first snapshot names no file time from an authority that %s: the board is handed that scene", (_what, word) => {
    const [tab] = installTabs([sceneTab()]);
    const { sock, binding } = greeted(tab);
    sock.frame(snap([elem("theirs")], { mtime_ns: null, ...word }));

    expect({ handed: handed(binding), state: tab.doc?.state }).toEqual({ handed: [["theirs"]], state: "attached" });
  });
});

describe("a snapshot's word of a disk conflict", () => {
  /// A session for `tab` with a canvas bound and its socket open, waiting
  /// for its first snapshot.
  function opened(tab: FileTab): FakeSocket {
    const session = acquireSceneSession(tab)!;
    const sock = lastSocket();
    const binding = new FakeBinding();
    binding.session = session;
    session.bindCanvas(binding);
    sock.open();
    return sock;
  }

  test("an attach answered by an authority that holds a conflict marks the tab conflicted, so its question shows at once", () => {
    const [tab] = installTabs([sceneTab()]);
    const sock = opened(tab!);
    const before = tab!.diskConflicted ?? false;
    sock.frame(snap([], { conflicted: true }));

    expect({ before, after: tab!.diskConflicted ?? false, state: tab!.doc?.state }).toEqual({
      before: false, after: true, state: "attached",
    });
  });

  test("the snapshot the authority sends every attachment once a peer's Overwrite resolved the conflict clears the mark the tab's read left", () => {
    // The read said the session holds a conflict, and so does the attach.
    const [tab] = installTabs([sceneTab({ diskConflicted: true })]);
    const sock = opened(tab!);
    sock.frame(snap([], { conflicted: true }));
    const atAttach = tab!.diskConflicted ?? false;
    // Another window's Overwrite wrote the authority's scene over the disk.
    sock.frame(snap([], { mtime_ns: "2000000000" }));

    expect({ atAttach, resolved: tab!.diskConflicted ?? false, mtimeNs: tab!.savedMtimeNs ?? null }).toEqual({
      atAttach: true, resolved: false, mtimeNs: "2000000000",
    });
  });
});

// ---- a drawing in conflict with the disk, and the resolve route ---------------

const E1 = bufferOf("e1");
const WRITTEN = "2000000000";

/// A snapshot of the scene `ids` at `version`, as the authority holds it in
/// conflict with the disk or, with a file time, written.
const scene = (ids: string[], version: number,
  word: { conflicted: boolean; mtime_ns?: string; conflict_disk_mtime_ns?: string | null; conflict_disk_side?: string }) => ({
  ...snap(ids.map((id) => elem(id, 2)), { dirty: word.conflicted, ...word }),
  version,
});

/// What the resolve route answers a resolution the server made at
/// `version`, which left the scene `content`.
const answered = (content: string, version: number) => ({
  path: "boards/b.excalidraw", content, mtime: 2, mtime_ns: WRITTEN, authority_version: version,
  disk_conflicted: false, writable: true,
}) as Awaited<ReturnType<typeof api.resolveSessionConflict>>;

/// A resolve request that stays out until it is answered or fails.
function heldResolve() {
  let answer: (response: Awaited<ReturnType<typeof api.resolveSessionConflict>>) => void = () => {};
  let refuse: (failure: Error) => void = () => {};
  const sent = vi.spyOn(api, "resolveSessionConflict").mockImplementation(() => new Promise((resolve, reject) => {
    answer = resolve;
    refuse = reject;
  }));
  return {
    sent,
    answer: (response: Awaited<ReturnType<typeof api.resolveSessionConflict>>) => answer(response),
    refuse: (failure: Error) => refuse(failure),
  };
}

/// A board attached over e1, which the authority holds at version 1 in
/// conflict with the disk.
function conflictedBoard() {
  const [tab] = installTabs([sceneTab({ content: E1, saved: E1 })]);
  const session = acquireSceneSession(tab!)!;
  const sock = lastSocket();
  const binding = new FakeBinding();
  binding.session = session;
  session.bindCanvas(binding);
  sock.open();
  sock.frame(scene(["e1"], 1, { conflicted: true }));
  return { tab: tab!, session, sock, binding };
}

/// What the socket hears of an Overwrite the server made at version 1: the
/// flush of its write, then the snapshot it sends every attachment.
function overwriteHeard(sock: FakeSocket): void {
  sock.frame({ type: "flush", dirty: false, mtime_ns: WRITTEN });
  sock.frame(scene(["e1"], 1, { conflicted: false, mtime_ns: WRITTEN }));
}

type Board = ReturnType<typeof conflictedBoard>;
/// The board's flush: the buffer takes the board's scene and the session is
/// told.
const mirror = (f: Board, buffer: string) => {
  f.tab.content = buffer;
  f.session.bufferMirrored();
};

/// A read of `tab`'s path while its session holds a conflict with the disk:
/// the session's scene and version, and the disk side the conflict holds,
/// its file time and its name, which a server of the previous release does
/// not name (`named` false).
function conflictRead(tab: FileTab, named = true) {
  return vi.spyOn(api, "read").mockResolvedValue({ path: tab.path, content: tab.content, mtime: 1, mtime_ns: "100",
    authority_version: 1, disk_conflicted: true, conflict_disk_mtime_ns: "150",
    ...(named ? { conflict_disk_side: "0150015001500150" } : {}), writable: true });
}

/// A resolution chosen on `tab` and answered yes, its request out: Reload
/// from disk, or Overwrite disk.
async function resolutionChosen(tab: FileTab, action: "reload" | "overwrite") {
  const held = heldResolve();
  // Where no frame named the conflict's disk side, Overwrite disk reads the
  // path first, which names the one the server's conflict holds.
  if (action === "overwrite" && !vi.isMockFunction(api.read)) conflictRead(tab);
  const done = action === "reload" ? forceReloadFromDisk(tab.id) : overwriteDiskConflict(tab.id);
  await vi.waitFor(() => expect(confirmState.open).toBe(true));
  resolveConfirm(true);
  await vi.waitFor(() => expect(held.sent).toHaveBeenCalledTimes(1));
  return { ...held, done };
}

// The resolve route's answer says what the server held when it resolved, and
// it can reach the page after frames the server sent later. A board that has
// adopted its session's scene mirrors those frames into the tab, so the tab's
// scene, its version and its conflict with the disk are the session's word,
// never the answer's.
describe("Overwrite disk's answer on a drawing whose board holds its session's scene", () => {
  const BOTH = bufferOf("e1", "e2");
  const overwriteChosen = (tab: FileTab) => resolutionChosen(tab, "overwrite");

  const reads = (tab: FileTab) => ({ content: tab.content, saved: tab.saved, version: tab.authorityVersion ?? null,
    conflicted: tab.diskConflicted ?? false });

  test.each([
    [
      "a stroke of this window's that was on the wire at the choice",
      (f: Board) => {
        f.binding.pending.push(elem("e2", 2));
        f.binding.flushPendingLocal();
        mirror(f, BOTH);
      },
      (f: Board) => f.sock.frame({ type: "push-ok", version: 2, changed: true }),
    ],
    [
      "another window's stroke the board mirrored",
      () => {},
      (f: Board) => {
        f.sock.frame({ type: "update", version: 2, elements: [elem("e2", 2)] });
        mirror(f, BOTH);
      },
    ],
  ])("the answer made at version 1, heard after %s was confirmed at version 2: no stroke is reverted and the version stays 2", async (_what, beforeTheChoice, confirmed) => {
    const f = conflictedBoard();
    beforeTheChoice(f);
    const chosen = await overwriteChosen(f.tab);
    // The server resolved at version 1, over e1, and took e2 after it.
    overwriteHeard(f.sock);
    confirmed(f);
    const before = reads(f.tab);
    chosen.answer(answered(E1, 1));
    await chosen.done;

    expect({ before, after: reads(f.tab) }).toEqual({
      before: { content: BOTH, saved: BOTH, version: 2, conflicted: false },
      after: { content: BOTH, saved: BOTH, version: 2, conflicted: false },
    });
  });

  test.each([
    ["on the same socket", (f: ReturnType<typeof conflictedBoard>) => f.sock],
    ["at the next socket's first snapshot", (f: ReturnType<typeof conflictedBoard>) => {
      vi.useFakeTimers();
      f.sock.drop();
      vi.advanceTimersByTime(600);
      vi.useRealTimers();
      const next = lastSocket();
      next.open();
      return next;
    }],
  ])("the answer heard after a conflict that began after the server resolved, said %s: the tab stays in conflict", async (_where, socketOf) => {
    const f = conflictedBoard();
    const chosen = await overwriteChosen(f.tab);
    overwriteHeard(f.sock);
    const resolved = f.tab.diskConflicted ?? false;
    // Another program wrote the file again, and the authority holds that as a
    // conflict at the very version the answer names.
    socketOf(f).frame(scene(["e1"], 1, { conflicted: true, mtime_ns: WRITTEN }));
    chosen.answer(answered(E1, 1));
    await chosen.done;

    expect({ resolved, after: reads(f.tab) }).toEqual({
      resolved: false,
      after: { content: E1, saved: E1, version: 1, conflicted: true },
    });
  });

  // The socket brings the resolution's end as it brought the conflict: the
  // answer that comes first ends nothing.
  test("the answer heard before the socket says the conflict is over: the tab stays in conflict until the snapshot that says so", async () => {
    const f = conflictedBoard();
    const chosen = await overwriteChosen(f.tab);
    chosen.answer(answered(E1, 1));
    await chosen.done;
    const atTheAnswer = f.tab.diskConflicted ?? false;
    overwriteHeard(f.sock);

    expect({ atTheAnswer, heard: f.tab.diskConflicted ?? false, token: f.tab.savedMtimeNs ?? null }).toEqual({
      atTheAnswer: true, heard: false, token: WRITTEN,
    });
  });

  // Guards, as the classic adoption has them: the answer is all such a tab has.
  const THEIRS = bufferOf("e1", "theirs");

  // The tab names no version of the session, which has heard nothing yet:
  // an Overwrite that names nothing would be judged with no guard, so none
  // is sent, and the tab keeps its scene and its conflict.
  test("a session that has heard nothing yet: Overwrite disk is not sent, and the tab keeps its scene and conflict", async () => {
    const [tab] = installTabs([sceneTab({ content: E1, saved: E1, diskConflicted: true })]);
    const session = acquireSceneSession(tab!)!;
    const binding = new FakeBinding();
    binding.session = session;
    session.bindCanvas(binding);
    lastSocket().open();
    const resolve = vi.spyOn(api, "resolveSessionConflict");
    const done = overwriteDiskConflict(tab!.id);
    await vi.waitFor(() => expect(confirmState.open).toBe(true));
    resolveConfirm(true);
    await done;

    expect({ sent: resolve.mock.calls.length, content: tab!.content, conflicted: tab!.diskConflicted === true }).toEqual({
      sent: 0, content: E1, conflicted: true,
    });
  });

  test("a session no board has adopted the scene of speaks for no buffer: the tab takes the answer's scene, version and conflict", async () => {
    const [tab] = installTabs([sceneTab({ content: E1, saved: E1 })]);
    acquireSceneSession(tab!);
    const sock = lastSocket();
    sock.open();
    sock.frame(scene(["e1"], 1, { conflicted: true }));
    const chosen = await overwriteChosen(tab!);
    chosen.answer(answered(THEIRS, 4));
    await chosen.done;

    expect({ state: tab!.doc?.state, ...reads(tab!) }).toEqual({
      state: "attached", content: THEIRS, saved: THEIRS, version: 4, conflicted: false,
    });
  });

  test("a session that has stopped owning the tab's saves leaves the answer to the classic adoption", async () => {
    const f = conflictedBoard();
    f.session.degrade();
    const chosen = await overwriteChosen(f.tab);
    chosen.answer(answered(THEIRS, 4));
    await chosen.done;

    expect(reads(f.tab)).toEqual({ content: THEIRS, saved: THEIRS, version: 4, conflicted: false });
  });

  // A Reload's answer is another matter: the board holds strokes no frame of
  // the session's removes, so the disk's scene reaches it only as the tab's
  // buffer, and a Reload that changes the scene sends no snapshot to say the
  // conflict is over.
  test("Reload from disk on such a board takes the answer's scene, version and word of the conflict", async () => {
    const DISK = bufferOf("on-disk");
    const f = conflictedBoard();
    const held = heldResolve();
    const reloading = forceReloadFromDisk(f.tab.id);
    await vi.waitFor(() => expect(confirmState.open).toBe(true));
    resolveConfirm(true);
    await vi.waitFor(() => expect(held.sent).toHaveBeenCalledTimes(1));
    // The reload changed the scene, which every attachment hears as an update.
    f.sock.frame({ type: "update", version: 2, elements: [elem("e1", 3, { isDeleted: true }), elem("on-disk", 2)] });
    held.answer(answered(DISK, 2));
    await reloading;

    expect({ state: f.tab.doc?.state, ...reads(f.tab), token: f.tab.savedMtimeNs ?? null }).toEqual({
      state: "attached", content: DISK, saved: DISK, version: 2, conflicted: false, token: WRITTEN,
    });
  });
});

// The server discards what its session holds unwritten when a Reload reaches
// it, and writes it when an Overwrite does, and either can reach it after a
// push the page sent later: a stroke drawn since the choice would be taken and
// then discarded, or would move the session past what the choice named. So no
// session of the page at the path sends a push while such a request is out,
// and what was held goes once the answer is dealt with.
describe("a drawing's pushes while a resolution of its path is out", () => {
  const DISK = bufferOf("on-disk");
  const REFUSED = () => new ApiError(409, "scene session conflict could not be resolved");
  const pushed = (sock: FakeSocket) => sock.frames("push").map((p) => (p.elements as WireElement[]).map((el) => el.id));

  /// The board draws `id`: it offers the element to its session and mirrors
  /// its scene, `buffer`, into the tab.
  function draw(f: Board, id: string, buffer: string): void {
    f.binding.pending.push(elem(id, 2));
    f.binding.flushPendingLocal();
    mirror(f, buffer);
  }

  /// A board for `tab`, attached over e1 to an authority in conflict with the
  /// disk, holding `pending` that no authority has taken.
  function boardOn(tab: FileTab, pending: WireElement[] = []) {
    const session = acquireSceneSession(tab)!;
    const sock = lastSocket();
    const binding = new FakeBinding();
    binding.session = session;
    binding.pending = pending;
    session.bindCanvas(binding);
    sock.open();
    sock.frame(scene(["e1"], 1, { conflicted: true }));
    return { tab, session, sock, binding };
  }

  afterEach(() => setNotifyHandler(() => {}));

  test("a stroke drawn while Reload from disk's request is out is not sent, and goes once the answer is dealt with", async () => {
    const said: string[] = [];
    setNotifyHandler((msg) => said.push(msg));
    const f = conflictedBoard();
    const chosen = await resolutionChosen(f.tab, "reload");
    draw(f, "stroke", bufferOf("e1", "stroke"));
    const whileOut = { pushed: pushed(f.sock), unsaved: isDirty(f.tab) };
    // The Reload reaches the server, whose session never held the stroke. It
    // takes the disk's scene, which every attachment hears as an update, and
    // the board mirrors that under its stroke.
    f.sock.frame({ type: "update", version: 2, elements: [elem("e1", 3, { isDeleted: true }), elem("on-disk", 2)] });
    mirror(f, bufferOf("on-disk", "stroke"));
    const heard = pushed(f.sock);
    chosen.answer(answered(DISK, 2));
    await chosen.done;
    const after = { pushed: pushed(f.sock), stillTheBoards: f.binding.pending.map((el) => el.id) };
    // The server takes the stroke over the disk's scene, and writes it: its
    // scene is the disk's element and the stroke, as the board's is.
    f.sock.frame({ type: "push-ok", version: 3, changed: true });
    f.sock.frame({ type: "flush", dirty: false, mtime_ns: "3000000000" });

    expect({ whileOut, heard, after, said, end: { content: f.tab.content, unsaved: isDirty(f.tab), conflicted: f.tab.diskConflicted ?? false } }).toEqual({
      whileOut: { pushed: [], unsaved: true },
      heard: [],
      after: { pushed: [["stroke"]], stillTheBoards: [] },
      said: ["Reload of boards/b.excalidraw was not applied: the tab was edited while it read. The tab keeps its text."],
      end: { content: bufferOf("on-disk", "stroke"), unsaved: false, conflicted: false },
    });
  });

  test("a stroke drawn while Overwrite disk's request is out is not sent, not at the snapshot the Overwrite sends either, and goes once its answer is taken", async () => {
    const f = conflictedBoard();
    const chosen = await resolutionChosen(f.tab, "overwrite");
    draw(f, "stroke", bufferOf("e1", "stroke"));
    const whileOut = pushed(f.sock);
    overwriteHeard(f.sock);
    const heard = pushed(f.sock);
    chosen.answer(answered(E1, 1));
    await chosen.done;

    expect({ whileOut, heard, after: pushed(f.sock), content: f.tab.content, conflicted: f.tab.diskConflicted ?? false }).toEqual({
      whileOut: [], heard: [], after: [["stroke"]], content: bufferOf("e1", "stroke"), conflicted: false,
    });
  });

  test("a background picked while the request is out is not sent, and goes once the answer is dealt with", async () => {
    const PICKED = { viewBackgroundColor: "#123456" };
    const f = conflictedBoard();
    const chosen = await resolutionChosen(f.tab, "overwrite");
    f.binding.pendingAppState = PICKED;
    f.binding.flushPendingLocal();
    const whileOut = f.sock.frames("push").length;
    chosen.answer(answered(E1, 1));
    await chosen.done;

    expect({ whileOut, sent: f.sock.frames("push").map((p) => p.appState) }).toEqual({ whileOut: 0, sent: [PICKED] });
  });

  test.each([
    ["a Reload the server refuses", "reload", REFUSED],
    ["a Reload whose request the transport gives up on", "reload", () => new Error("the request timed out")],
    ["an Overwrite the server refuses", "overwrite", () => new ApiError(503, "the workspace is busy")],
  ] as const)("%s: the stroke held while it was out goes", async (_what, action, failure) => {
    const f = conflictedBoard();
    const chosen = await resolutionChosen(f.tab, action);
    draw(f, "stroke", bufferOf("e1", "stroke"));
    const whileOut = pushed(f.sock);
    chosen.refuse(failure());
    await chosen.done;

    expect({ whileOut, after: pushed(f.sock) }).toEqual({ whileOut: [], after: [["stroke"]] });
  });

  describe("a push queued behind one on the wire as the request goes out", () => {
    /// Two strokes drawn before the choice: `a` is on the wire and `b` waits
    /// for its ack.
    function queued(): Board {
      const f = conflictedBoard();
      f.binding.pending.push(elem("a", 2));
      f.binding.flushPendingLocal();
      f.binding.pending.push(elem("b", 2));
      f.binding.flushPendingLocal();
      mirror(f, bufferOf("e1", "a", "b"));
      return f;
    }
    const ack = (f: Board, version: number) => f.sock.frame({ type: "push-ok", version, changed: true });

    test("is not sent at that push's ack, and goes in its turn once a refusal is dealt with", async () => {
      const f = queued();
      const chosen = await resolutionChosen(f.tab, "reload");
      ack(f, 2);
      const atTheAck = { pushed: pushed(f.sock), unsaved: isDirty(f.tab), unflushed: isDocUnflushed(f.tab.id) };
      chosen.refuse(REFUSED());
      await chosen.done;
      const after = pushed(f.sock);
      ack(f, 3);

      expect({ atTheAck, after, unsaved: isDirty(f.tab), pushInDoubt: f.tab.unresolvedLivePush === true }).toEqual({
        atTheAck: { pushed: [["a"]], unsaved: true, unflushed: true },
        after: [["a"], ["b"]],
        unsaved: false,
        pushInDoubt: false,
      });
    });

    // chan-server sends a Reload's update before it answers, and the board
    // lays what it holds over that update and mirrors it into the tab. That
    // is the Reload's own change, and what the board held before the choice
    // is the scene the person gave up.
    test.each([
      ["", false],
      [", the update's clean flush heard too", true],
    ] as const)("a Reload whose own update is heard and mirrored before its answer%s takes the disk's scene, and the queued push goes with the scene given up", async (_how, flushed) => {
      const said: string[] = [];
      setNotifyHandler((msg) => said.push(msg));
      const f = queued();
      const chosen = await resolutionChosen(f.tab, "reload");
      // The server took a before the Reload reached it; b waits, held.
      ack(f, 2);
      f.sock.frame({ type: "update", version: 3, elements: [elem("e1", 3, { isDeleted: true }), elem("a", 3, { isDeleted: true }), elem("on-disk", 2)] });
      if (flushed) f.sock.frame({ type: "flush", dirty: false, mtime_ns: WRITTEN });
      mirror(f, bufferOf("on-disk", "b"));
      chosen.answer(answered(DISK, 3));
      await chosen.done;

      expect({ pushed: pushed(f.sock), said, content: f.tab.content, unflushed: isDocUnflushed(f.tab.id) }).toEqual({
        pushed: [["a"]], said: [], content: DISK, unflushed: false,
      });
    });

    test("a background picked before the choice and a Reload whose own update comes first: the pick goes with the scene given up", async () => {
      const PICKED = { viewBackgroundColor: "#111111" };
      const f = conflictedBoard();
      f.binding.pendingAppState = PICKED;
      f.binding.flushPendingLocal();
      const before = f.sock.frames("push").length;
      const chosen = await resolutionChosen(f.tab, "reload");
      f.sock.frame({ type: "update", version: 2, elements: [elem("e1", 3, { isDeleted: true }), elem("on-disk", 2)] });
      mirror(f, bufferOf("on-disk"));
      chosen.answer(answered(DISK, 2));
      await chosen.done;

      expect({ sentSince: f.sock.frames("push").slice(before).map((p) => p.appState ?? null), content: f.tab.content }).toEqual({
        sentSince: [], content: DISK,
      });
    });

    test("waits for the push on the wire where the answer comes before its ack", async () => {
      const f = queued();
      const chosen = await resolutionChosen(f.tab, "overwrite");
      chosen.answer(answered(E1, 1));
      await chosen.done;
      const atTheAnswer = pushed(f.sock);
      ack(f, 2);

      expect({ atTheAnswer, atTheAck: pushed(f.sock) }).toEqual({ atTheAnswer: [["a"]], atTheAck: [["a"], ["b"]] });
    });

    // Held at its turn, it is still a push with no known outcome: a save
    // that had fallen back waits for it as for one on the wire.
    test("held at its turn, keeps a save that had fallen back from writing the buffer", async () => {
      vi.useFakeTimers();
      const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 3, mtime_ns: "3000000000" });
      const f = queued();
      const saving = saveTab(f.tab);
      // The flush wait ends, and the save waits for the push on the wire.
      await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS + 1);
      const chosen = await resolutionChosen(f.tab, "reload");
      ack(f, 2);
      await vi.advanceTimersByTimeAsync(SCENE_FALLBACK_SETTLE_MS + 1);
      await saving;
      const held = { writes: write.mock.calls.length, pushed: pushed(f.sock), pushInDoubt: f.tab.unresolvedLivePush === true };
      chosen.refuse(REFUSED());
      await chosen.done;

      expect({ held, after: pushed(f.sock) }).toEqual({
        held: { writes: 0, pushed: [["a"]], pushInDoubt: true },
        after: [["a"], ["b"]],
      });
    });

    // A socket's snapshot comes before anything else on it.
    test("held at its turn on a socket the session then replaced, goes on the next one once, after that socket's snapshot", async () => {
      const f = queued();
      const chosen = await resolutionChosen(f.tab, "reload");
      ack(f, 2);
      // The session redials on its own, as after a classic save healed it.
      f.session.degrade();
      f.session.healAfterFallbackSave();
      const next = lastSocket();
      next.open();
      chosen.refuse(REFUSED());
      await chosen.done;
      const beforeItsSnapshot = pushed(next);
      next.frame(scene(["e1", "a"], 2, { conflicted: true }));

      expect({ another: next !== f.sock, first: pushed(f.sock), beforeItsSnapshot, after: pushed(next) }).toEqual({
        another: true, first: [["a"]], beforeItsSnapshot: [], after: [["b"]],
      });
    });

    // The person chose the disk's scene over the one that held both strokes,
    // and the board is seeded again from the answer: a stroke of the scene
    // that went, sent after the Reload, would come back on the server alone.
    test.each([
      ["the ack before the answer", true],
      ["the answer before the ack", false],
    ])("is dropped where the tab takes the disk's scene, %s: nothing of the scene that went is sent after the Reload", async (_order, ackFirst) => {
      const f = queued();
      const chosen = await resolutionChosen(f.tab, "reload");
      if (ackFirst) ack(f, 2);
      chosen.answer(answered(DISK, 3));
      await chosen.done;
      if (!ackFirst) ack(f, 2);

      expect({ pushed: pushed(f.sock), content: f.tab.content, unsaved: isDirty(f.tab), pushInDoubt: f.tab.unresolvedLivePush === true }).toEqual({
        pushed: [["a"]], content: DISK, unsaved: false, pushInDoubt: false,
      });
    });
  });

  // Two requests out at once: the second was asked over the scene that held
  // the stroke, and its answer puts the disk's scene in its place. The board
  // is seeded again from that answer, so what it held is not offered again.
  test("a stroke held for one Reload is not sent where the tab takes the disk's scene at a second, asked over that stroke", async () => {
    const f = conflictedBoard();
    const answers: ((response: Awaited<ReturnType<typeof api.resolveSessionConflict>>) => void)[] = [];
    const sent = vi.spyOn(api, "resolveSessionConflict").mockImplementation(() => new Promise((resolve) => { answers.push(resolve); }));
    const ask = async (nth: number) => {
      const done = forceReloadFromDisk(f.tab.id);
      await vi.waitFor(() => expect(confirmState.open).toBe(true));
      resolveConfirm(true);
      await vi.waitFor(() => expect(sent).toHaveBeenCalledTimes(nth));
      return { done };
    };
    const first = await ask(1);
    draw(f, "stroke", bufferOf("e1", "stroke"));
    const second = await ask(2);
    // Not applied: the tab was edited after the first was asked for.
    answers[0]!(answered(DISK, 2));
    await first.done;
    const between = { pushed: pushed(f.sock), content: f.tab.content };
    answers[1]!(answered(DISK, 2));
    await second.done;

    expect({ between, pushed: pushed(f.sock), content: f.tab.content }).toEqual({
      between: { pushed: [], content: bufferOf("e1", "stroke") },
      pushed: [],
      content: DISK,
    });
  });

  test("a second tab of the drawing is held too, and a drawing at another path is not", async () => {
    const [first, second, elsewhere] = installTabs([
      sceneTab({ content: E1, saved: E1 }),
      sceneTab({ content: E1, saved: E1 }),
      sceneTab({ path: "boards/other.excalidraw", content: E1, saved: E1 }),
    ]);
    boardOn(first!);
    const sibling = boardOn(second!);
    const other = boardOn(elsewhere!);
    const chosen = await resolutionChosen(first!, "reload");
    for (const board of [sibling, other]) {
      board.binding.pending.push(elem("stroke", 2));
      board.binding.flushPendingLocal();
    }
    const whileOut = { sibling: pushed(sibling.sock), other: pushed(other.sock) };
    chosen.refuse(REFUSED());
    await chosen.done;

    expect({ whileOut, sibling: pushed(sibling.sock) }).toEqual({
      whileOut: { sibling: [], other: [["stroke"]] },
      sibling: [["stroke"]],
    });
  });

  test("a session that takes the tab at the path while the request is out is held as the first was, at its own first snapshot too", async () => {
    const f = conflictedBoard();
    const chosen = await resolutionChosen(f.tab, "reload");
    releaseSceneSession(f.tab.id, { immediate: true });
    const next = boardOn(f.tab, [elem("stroke", 2)]);
    const whileOut = { another: next.session !== f.session, pushed: pushed(next.sock) };
    chosen.refuse(REFUSED());
    await chosen.done;

    expect({ whileOut, after: pushed(next.sock) }).toEqual({ whileOut: { another: true, pushed: [] }, after: [["stroke"]] });
  });

  // A save whose flush cannot complete falls back to a classic write of the
  // buffer, which would carry the held stroke to the server ahead of the
  // resolution as a push would.
  test("a save asked for while the request is out writes the buffer no other way, and its session stays attached", async () => {
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 3, mtime_ns: "3000000000" });
    const f = conflictedBoard();
    const chosen = await resolutionChosen(f.tab, "reload");
    draw(f, "stroke", bufferOf("e1", "stroke"));
    vi.useFakeTimers();
    const saving = saveTab(f.tab);
    await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS + SCENE_FALLBACK_SETTLE_MS + 1);
    await saving;
    const held = { writes: write.mock.calls.length, pushed: pushed(f.sock), state: f.tab.doc?.state, unsaved: isDirty(f.tab) };
    chosen.refuse(REFUSED());
    await chosen.done;

    expect({ held, after: pushed(f.sock) }).toEqual({
      held: { writes: 0, pushed: [], state: "attached", unsaved: true },
      after: [["stroke"]],
    });
  });

  // A guard: the hold is the request's, and ends with it.
  test("a stroke drawn once the answer is dealt with goes at once", async () => {
    const f = conflictedBoard();
    const chosen = await resolutionChosen(f.tab, "overwrite");
    chosen.answer(answered(E1, 1));
    await chosen.done;
    draw(f, "stroke", bufferOf("e1", "stroke"));

    expect(pushed(f.sock)).toEqual([["stroke"]]);
  });

  // A Reload seeds the board again from the file's scene, which can hold an
  // element at a lower version than the board offered before it, and a
  // background other than the one it offered. An edit of that element, a
  // pick of that background again, and an image's file, made while a later
  // Reload's request is out, are the person's edits all the same.
  describe("an edit made while a Reload is out", () => {
    const NOT_APPLIED = "Reload of boards/b.excalidraw was not applied: the tab was edited while it read. The tab keeps its text.";
    const PICKED = { viewBackgroundColor: "#111111" };
    const sent = (sock: FakeSocket, from: number) => sock.frames("push").slice(from).map((p) => ({
      ids: (p.elements as WireElement[]).map((el) => el.id),
      background: (p.appState as WireAppState | undefined)?.viewBackgroundColor ?? null,
      files: Object.keys((p.files as WireFiles | undefined) ?? {}),
    }));

    /// A board that offered what `offer` gives before a first Reload, which
    /// the authority took, and that Reload answered; then `between` reaches
    /// the session, after which a second Reload asks.
    async function reloadedOnce(offer: (f: Board) => void, between: (f: Board) => void): Promise<Board> {
      const f = conflictedBoard();
      offer(f);
      f.sock.frame({ type: "push-ok", version: 2, changed: true });
      const first = await resolutionChosen(f.tab, "reload");
      first.answer(answered(DISK, 2));
      await first.done;
      between(f);
      return f;
    }
    /// Another program writes the file again: the authority holds a conflict
    /// once more, and its snapshot says so.
    const conflictedAgain = (f: Board) => f.sock.frame(scene(["on-disk"], 2, { conflicted: true }));
    /// A peer's stroke the server has not written, with no appState.
    const peerStroke = (f: Board) => f.sock.frame({ type: "update", version: 3, elements: [elem("peer", 1)] });

    const offerE1At = (version: number) => (f: Board) => {
      f.binding.pending.push(elem("e1", version));
      f.binding.flushPendingLocal();
    };
    const pick = (f: Board) => {
      f.binding.pendingAppState = PICKED;
      f.binding.flushPendingLocal();
    };

    // The Reload put back e1 at version 2 and no background: a snapshot
    // between the two Reloads lowers no version on the board, and a peer's
    // stroke hands it no appState, so only the first Reload's answer can
    // have made either edit new.
    test.each([
      ["an element the board offered at version 5, edited at version 3", offerE1At(5), conflictedAgain, offerE1At(3),
        { ids: ["e1"], background: null, files: [] }],
      ["a background picked again", pick, peerStroke, pick, { ids: [], background: PICKED.viewBackgroundColor, files: [] }],
    ] as const)("%s after a first Reload: a second Reload asked meanwhile is not applied, and the edit goes once its answer is in", async (_what, before, between, edit, goes) => {
      const said: string[] = [];
      setNotifyHandler((msg) => said.push(msg));
      const f = await reloadedOnce(before, between);
      const from = f.sock.frames("push").length;
      const second = await resolutionChosen(f.tab, "reload");
      edit(f);
      const whileOut = sent(f.sock, from);
      // Made at the version the session holds: no later writer passed it.
      second.answer(answered(DISK, f.tab.authorityVersion ?? 0));
      await second.done;

      expect({ whileOut, said, sent: sent(f.sock, from) }).toEqual({ whileOut: [], said: [NOT_APPLIED], sent: [goes] });
    });

    // A peer's update or a snapshot hands the board the authority's
    // background in place of the one this window picked: picking that one
    // again is an edit.
    test.each([
      ["a peer's update", (f: Board) => f.sock.frame({ type: "update", version: 3, elements: [], appState: { viewBackgroundColor: "#222222" } })],
      ["a snapshot", (f: Board) => f.sock.frame({ ...scene(["e1"], 3, { conflicted: true }), appState: { viewBackgroundColor: "#222222" } })],
    ] as const)("a background picked, then %s handing the board another: the pick again while a Reload is out is not applied over", async (_what, handed) => {
      const said: string[] = [];
      setNotifyHandler((msg) => said.push(msg));
      const f = conflictedBoard();
      pick(f);
      f.sock.frame({ type: "push-ok", version: 2, changed: true });
      handed(f);
      const from = f.sock.frames("push").length;
      const chosen = await resolutionChosen(f.tab, "reload");
      pick(f);
      chosen.answer(answered(DISK, 3));
      await chosen.done;

      expect({ said, sent: sent(f.sock, from).map((p) => p.background) }).toEqual({ said: [NOT_APPLIED], sent: [PICKED.viewBackgroundColor] });
    });

    test("an image's file the board offers while a Reload is out: the Reload is not applied, and the file goes once its answer is in", async () => {
      const said: string[] = [];
      setNotifyHandler((msg) => said.push(msg));
      const f = conflictedBoard();
      const chosen = await resolutionChosen(f.tab, "reload");
      f.binding.pendingFiles = { f1: { id: "f1", dataURL: "data:image/png;base64,AA==" } };
      f.binding.flushPendingLocal();
      chosen.answer(answered(DISK, 2));
      await chosen.done;

      expect({ said, sent: sent(f.sock, 0) }).toEqual({ said: [NOT_APPLIED], sent: [{ ids: [], background: null, files: ["f1"] }] });
    });

    // A guard: a redial's snapshot hands back what was on the wire, and the
    // board offers it again. That is no edit since the choice: the person
    // gave it up with the scene the Reload replaced.
    test("a stroke and its file on the wire as Reload is chosen, offered again at a redial's snapshot while the request is out: the Reload is applied, and neither is sent", async () => {
      const said: string[] = [];
      setNotifyHandler((msg) => said.push(msg));
      const f = conflictedBoard();
      f.binding.pending.push(elem("stroke", 2));
      f.binding.pendingFiles = { f1: { id: "f1", dataURL: "data:image/png;base64,AA==" } };
      f.binding.flushPendingLocal();
      const chosen = await resolutionChosen(f.tab, "reload");
      f.sock.drop();
      await vi.waitFor(() => expect(sockets).toHaveLength(2));
      const next = lastSocket();
      next.open();
      // The server took the Reload: the disk's scene, at version 2.
      next.frame(scene(["on-disk"], 2, { conflicted: false }));
      const offeredAgain = f.binding.pending.map((el) => el.id);
      chosen.answer(answered(DISK, 2));
      await chosen.done;

      expect({ offeredAgain, said, sent: sent(next, 0) }).toEqual({ offeredAgain: ["stroke"], said: [], sent: [] });
    });
  });

  // chan-server sends a Reload's update before it answers, and another
  // writer's change can reach the session between the two: the answer then
  // names an older version than the session holds. With no edit of the
  // person's since the choice, the tab keeps the scene the session heard,
  // and what was given up goes.
  describe("a Reload answered after another writer's later change", () => {
    const held = (el: WireElement) => `${String(el.id)}@${String(el.version)}${el.isDeleted === true ? " deleted" : ""}`;

    /// A board whose stroke `a` is on the wire and whose stroke `b` and edit
    /// of e1 wait behind it as Reload is chosen; the server takes `a`, then
    /// the Reload, which deletes it and brings the disk's element, then a
    /// peer's element, before the answer made at the Reload's version.
    async function queuedThenPassed() {
      const said: string[] = [];
      setNotifyHandler((msg) => said.push(msg));
      const f = conflictedBoard();
      f.binding.pending = [elem("a", 2)];
      f.binding.flushPendingLocal();
      f.binding.pending = [elem("b", 2), elem("e1", 3)];
      f.binding.flushPendingLocal();
      const chosen = await resolutionChosen(f.tab, "reload");
      f.sock.frame({ type: "push-ok", version: 2, changed: true });
      f.sock.frame({ type: "update", version: 3, elements: [elem("a", 3, { isDeleted: true }), elem("on-disk", 2)] });
      f.sock.frame({ type: "update", version: 4, elements: [elem("peer", 1)] });
      const from = f.sock.frames("push").length;
      return { f, said, chosen, from };
    }

    test("a push queued as Reload was chosen: the board takes the session's scene without it, the peer's element kept, and nothing is sent", async () => {
      const { f, said, chosen, from } = await queuedThenPassed();
      chosen.answer(answered(DISK, 3));
      await chosen.done;

      expect({ said, replaced: f.binding.replaced.map((r) => r.elements.map(held).sort()),
        sent: f.sock.frames("push").slice(from).length, conflicted: f.tab.diskConflicted ?? false,
        unflushed: isDocUnflushed(f.tab.id) }).toEqual({
        said: [], replaced: [["a@3 deleted", "e1@2", "on-disk@2", "peer@1"]], sent: 0, conflicted: false, unflushed: true,
      });
    });

    // With no board bound, the session keeps nothing: the tab takes the
    // answer whole, its version included, as at any Reload, so its buffer and
    // the version it names are one scene. The session still replays its own
    // scene to the next board, the peer's element in it and the queued push's
    // parts out of it, over that buffer. Nothing is said, and nothing given up
    // is sent then or after.
    test("with no board bound: the tab takes the answer whole, its version included, and the next board the session's scene without the queued push; nothing is said or sent", async () => {
      const { f, said, chosen, from } = await queuedThenPassed();
      f.session.unbindCanvas(f.binding);
      chosen.answer(answered(DISK, 3));
      await chosen.done;
      const at = { content: f.tab.content === DISK, saved: f.tab.saved === DISK, version: f.tab.authorityVersion ?? null };
      const next = new FakeBinding();
      next.session = f.session;
      f.session.bindCanvas(next);
      next.flushPendingLocal();
      await flushMicro();

      expect({ said, at, replaced: f.binding.replaced.length, replayed: next.snapshots.map((s) => s.elements.map(held).sort()),
        sent: f.sock.frames("push").slice(from).length }).toEqual({
        said: [], at: { content: true, saved: true, version: 3 }, replaced: 0,
        replayed: [["a@3 deleted", "e1@2", "on-disk@2", "peer@1"]], sent: 0,
      });
    });

    // The session ends with no board bound, as when its linger runs out, and
    // the tab is saved from its buffer, as from Source. The buffer holds the
    // answer's scene, so the save names the answer's version: the server
    // meets it as the write conflict, the peer's change being past it. Named
    // at the session's version, the server's replace would take out the
    // peer's change, which the buffer never showed.
    test("with no board bound, then the session's end and a save of the buffer: the save names the answer's version", async () => {
      const { f, chosen } = await queuedThenPassed();
      f.session.unbindCanvas(f.binding);
      chosen.answer(answered(DISK, 3));
      await chosen.done;
      releaseSceneSession(f.tab.id, { immediate: true });
      const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2" });
      f.tab.content = `${DISK}\n`;
      await saveTab(f.tab);

      expect(write.mock.calls.map((call) => ({ buffer: call[1] === `${DISK}\n`, version: call[4] }))).toEqual([
        { buffer: true, version: 3 },
      ]);
    });
  });

  // A Reload answered at the version its own update brought, with no later
  // writer: the tab takes the answer's scene, and the session's own copy of
  // the authority's scene gives up the queued push's parts, which the
  // authority never had. A board bound later in that session, as at a
  // remount inside its linger, is replayed the session's scene without
  // them, so nothing the person gave up comes back on it.
  describe("a plain Reload with a push queued as it was chosen", () => {
    const held = (el: WireElement) => `${String(el.id)}@${String(el.version)}${el.isDeleted === true ? " deleted" : ""}`;

    /// Stroke `a` on the wire, and stroke `b` and an edit of e1 queued
    /// behind it, as Reload is chosen; the server takes `a`, then the
    /// Reload, which deletes it and brings the disk's element.
    async function queuedThenReloaded() {
      const said: string[] = [];
      setNotifyHandler((msg) => said.push(msg));
      const f = conflictedBoard();
      f.binding.pending = [elem("a", 2)];
      f.binding.flushPendingLocal();
      f.binding.pending = [elem("b", 2), elem("e1", 3)];
      f.binding.flushPendingLocal();
      const chosen = await resolutionChosen(f.tab, "reload");
      f.sock.frame({ type: "push-ok", version: 2, changed: true });
      f.sock.frame({ type: "update", version: 3, elements: [elem("a", 3, { isDeleted: true }), elem("on-disk", 2)] });
      const from = f.sock.frames("push").length;
      return { f, said, chosen, from };
    }

    test.each([
      ["a board bound at the answer, then bound again", true],
      ["no board bound at the answer, then one bound", false],
    ] as const)("%s: the board is replayed the session's scene without the queued push's parts, and nothing is said or sent", async (_how, boundAtAnswer) => {
      const { f, said, chosen, from } = await queuedThenReloaded();
      if (!boundAtAnswer) f.session.unbindCanvas(f.binding);
      chosen.answer(answered(DISK, 3));
      await chosen.done;
      const at = { content: f.tab.content === DISK, version: f.tab.authorityVersion ?? null };
      let next: FakeBinding;
      if (boundAtAnswer) {
        next = rebind(f.session, f.binding);
      } else {
        next = new FakeBinding();
        next.session = f.session;
        f.session.bindCanvas(next);
      }
      next.flushPendingLocal();
      await flushMicro();

      expect({ said, at, replayed: next.snapshots.map((s) => s.elements.map(held).sort()),
        sent: f.sock.frames("push").slice(from).length }).toEqual({
        said: [], at: { content: true, version: 3 },
        replayed: [["a@3 deleted", "e1@2", "on-disk@2"]], sent: 0,
      });
    });
  });
});

// The disk side a drawing's conflict holds is what Overwrite disk decides
// over: the server refuses it where its conflict holds another side, a side
// taken in at the same time included, or where the file is not that one any
// more. A snapshot names it while the conflict stands, by its file time and
// its name, and a conflict frame names the side the conflict moved to.
describe("the disk side a drawing's conflict holds", () => {
  const named = (chosen: Awaited<ReturnType<typeof resolutionChosen>>) => chosen.sent.mock.calls.at(-1)?.[2];
  const reads = () => vi.mocked(api.read).mock.calls.length;

  test("a conflicted snapshot names the disk side, and Overwrite disk names it by its time and its name, with no read first", async () => {
    const f = conflictedBoard();
    const chosen = await resolutionChosen(f.tab, "overwrite");

    expect({ named: named(chosen), reads: reads() }).toEqual({
      named: { version: 1, epoch: null, diskMtimeNs: DISK_SIDE_MTIME, diskSide: DISK_SIDE_NAME }, reads: 0,
    });
  });

  test("a conflict frame names the side the conflict moved to, and Overwrite disk names that", async () => {
    const f = conflictedBoard();
    f.sock.frame({ type: "conflict", active: true, disk_mtime_ns: "1600000000", disk_side: "1600160016001600" });
    const chosen = await resolutionChosen(f.tab, "overwrite");

    expect(named(chosen)).toEqual({ version: 1, epoch: null, diskMtimeNs: "1600000000", diskSide: "1600160016001600" });
  });

  // Another program rewrote the file and put its time back: the side moved
  // and its time did not.
  test("a conflict frame that moved the side at the same time: Overwrite disk names the new side", async () => {
    const f = conflictedBoard();
    f.sock.frame({ type: "conflict", active: true, disk_mtime_ns: DISK_SIDE_MTIME, disk_side: "5a5a5a5a5a5a5a5a" });
    const chosen = await resolutionChosen(f.tab, "overwrite");

    expect(named(chosen)).toEqual({ version: 1, epoch: null, diskMtimeNs: DISK_SIDE_MTIME, diskSide: "5a5a5a5a5a5a5a5a" });
  });

  test.each([
    ["a snapshot over a gone file",
      (f: Board) => f.sock.frame(scene(["e1"], 1, { conflicted: true, conflict_disk_mtime_ns: null, conflict_disk_side: "9090909090909090" }))],
    ["a conflict frame over a gone file", (f: Board) => f.sock.frame({ type: "conflict", active: true, disk_side: "9090909090909090" })],
  ] as const)("%s: Overwrite disk names the file as gone, and the gone side by its name", async (_what, heard) => {
    const f = conflictedBoard();
    heard(f);
    const chosen = await resolutionChosen(f.tab, "overwrite");

    expect(named(chosen)).toEqual({ version: 1, epoch: null, diskMtimeNs: null, diskSide: "9090909090909090" });
  });

  // A read of the path is the scene session's freshest word of the side, as
  // it is a document session's: an Overwrite refused over a side the
  // conflict took in, and its question asked again answered no, names the
  // read's side the next time it is chosen, with no read of its own.
  test("a read after a refusal gives the session the side it names, which a later Overwrite names", async () => {
    const f = conflictedBoard();
    f.sock.frame({ type: "conflict", active: true, disk_mtime_ns: "1600000000", disk_side: "aaaaaaaaaaaaaaaa" });
    const error = "the drawing changed since this choice was asked; nothing was resolved";
    const resolve = vi.spyOn(api, "resolveSessionConflict")
      .mockRejectedValueOnce(new ApiError(409, error, { error, code: "stale_resolution" }))
      .mockRejectedValue(new Error("offline"));
    const read = vi.spyOn(api, "read").mockResolvedValue({ path: f.tab.path, content: f.tab.content, mtime: 1, mtime_ns: "100",
      authority_version: 1, disk_conflicted: true, conflict_disk_mtime_ns: "1700000000", conflict_disk_side: "bbbbbbbbbbbbbbbb",
      writable: true });
    const done = overwriteDiskConflict(f.tab.id);
    await vi.waitFor(() => expect(confirmState.open).toBe(true));
    resolveConfirm(true);
    await vi.waitFor(() => expect(confirmState.open && confirmState.message.includes("changed after")).toBe(true));
    resolveConfirm(false);
    await done;
    const later = overwriteDiskConflict(f.tab.id);
    await vi.waitFor(() => expect(confirmState.open).toBe(true));
    resolveConfirm(true);
    await later;
    const named = resolve.mock.calls.map((call) => {
      const over = call[2] as { diskMtimeNs?: string | null; diskSide?: string };
      return [over.diskMtimeNs, over.diskSide];
    });

    expect({ named, reads: read.mock.calls.length }).toEqual({
      named: [["1600000000", "aaaaaaaaaaaaaaaa"], ["1700000000", "bbbbbbbbbbbbbbbb"]], reads: 1,
    });
  });

  // The question asked again decides over the side the read that asked it
  // named. A conflict frame heard while that question is open names a side
  // the person was not shown: the yes names the read's side, which the server
  // refuses, and the question is asked again over the frame's.
  test("a conflict frame heard while the question asked again is open: the yes names the read's side, is refused, and is asked again over the frame's", async () => {
    const f = conflictedBoard();
    const error = "the drawing changed since this choice was asked; nothing was resolved";
    const stale = new ApiError(409, error, { error, code: "stale_resolution" });
    const resolve = vi.spyOn(api, "resolveSessionConflict")
      .mockRejectedValueOnce(stale)
      .mockRejectedValueOnce(stale)
      .mockRejectedValue(new Error("offline"));
    const readOf = (mtimeNs: string, side: string) => ({ path: f.tab.path, content: f.tab.content, mtime: 1, mtime_ns: "100",
      authority_version: 1, disk_conflicted: true, conflict_disk_mtime_ns: mtimeNs, conflict_disk_side: side, writable: true });
    vi.spyOn(api, "read").mockResolvedValueOnce(readOf("1700000000", "bbbbbbbbbbbbbbbb"))
      .mockResolvedValueOnce(readOf("1800000000", "cccccccccccccccc"));
    const done = overwriteDiskConflict(f.tab.id);
    await vi.waitFor(() => expect(confirmState.open).toBe(true));
    resolveConfirm(true);
    await vi.waitFor(() => expect(confirmState.open && confirmState.message.includes("changed after")).toBe(true));
    f.sock.frame({ type: "conflict", active: true, disk_mtime_ns: "1800000000", disk_side: "cccccccccccccccc" });
    resolveConfirm(true);
    await vi.waitFor(() => expect(resolve).toHaveBeenCalledTimes(2));
    await vi.waitFor(() => expect(confirmState.open && confirmState.message.includes("changed after")).toBe(true));
    resolveConfirm(true);
    await done;
    const named = resolve.mock.calls.map((call) => {
      const over = call[2] as { diskMtimeNs?: string | null; diskSide?: string };
      return [over.diskMtimeNs, over.diskSide];
    });

    expect(named).toEqual([[DISK_SIDE_MTIME, DISK_SIDE_NAME], ["1700000000", "bbbbbbbbbbbbbbbb"],
      ["1800000000", "cccccccccccccccc"]]);
  });

  // A guard: a server of the previous release names no disk side on a
  // snapshot or a read. With no side named, the Overwrite reads the path
  // first, whatever time the tab was told, and names what that read names.
  test("a snapshot that names no disk side: Overwrite disk reads the path first and names what the read names", async () => {
    const f = conflictedBoard();
    f.sock.frame(scene(["e1"], 1, { conflicted: true, conflict_disk_mtime_ns: undefined, conflict_disk_side: undefined }));
    f.tab.diskConflictMtimeNs = "1400000000";
    conflictRead(f.tab, false);
    const chosen = await resolutionChosen(f.tab, "overwrite");

    expect({ named: named(chosen), reads: reads() }).toEqual({ named: { version: 1, epoch: null, diskMtimeNs: "150" }, reads: 1 });
  });

  // A Reload ends the conflict the session named. A conflict a read reports
  // afterwards is named as the read names it.
  test("after a Reload, Overwrite disk over a conflict a read reports names the read's disk side", async () => {
    const f = conflictedBoard();
    const reload = await resolutionChosen(f.tab, "reload");
    reload.answer(answered(bufferOf("on-disk"), 2));
    await reload.done;
    f.tab.diskConflicted = true;
    f.tab.diskConflictMtimeNs = "1700000000";
    f.tab.diskConflictSide = "1700170017001700";
    const chosen = await resolutionChosen(f.tab, "overwrite");

    expect(named(chosen)).toEqual({ version: 2, epoch: null, diskMtimeNs: "1700000000", diskSide: "1700170017001700" });
  });
});

// chan-server writes the sessions at a move's sources, renames, and then has
// each of them let its file go and say `removed` on the path the file left,
// before it answers the move; a push it reads after that write is refused as
// `removed`. The page that asked for the move hears those words first, and
// they are not of a file that went: the file is where the move put it, and
// the answer takes the tab there.
describe("a move this page asked for, whose server says removed at the path the drawing leaves before the move is answered", () => {
  const FROM = "boards/b.excalidraw";
  const TO = "boards/moved.excalidraw";
  const STROKE = bufferOf("e1", "stroke");
  const pushed = (sock: FakeSocket) => sock.frames("push").map((p) => (p.elements as WireElement[]).map((el) => el.id));

  /// A board attached over e1 at the path the move takes away, whose file
  /// holds e1.
  function board() {
    const [tab] = installTabs([sceneTab({ content: E1, saved: E1 })]);
    return { tab: tab!, id: tab!.id, ...attached(tab!, [elem("e1", 2)]) };
  }
  type Moving = ReturnType<typeof board>;

  /// The board draws a stroke: it offers it to its session and mirrors its
  /// scene into the tab.
  function draw(f: Moving): void {
    f.binding.pending.push(elem("stroke", 2));
    f.binding.flushPendingLocal();
    f.tab.content = STROKE;
    f.session.bufferMirrored();
  }

  /// The sources of the move this page has out, which `afterEach` ends where
  /// a test did not.
  let out: string[] = [];
  function moveOut(sources: string[] = [FROM]): void {
    out = sources;
    ownMoveIsOut(sources, true);
  }
  /// The move ends with the tab still at its path: refused, failed, or
  /// answered where the page could not hear it.
  function moveEnded(): void {
    const sources = out;
    out = [];
    ownMoveIsOut(sources, false);
  }
  /// What the file browser does at a move's answer: its tabs follow the file,
  /// and the move is no longer on its way.
  function moveAnswered(f: Moving): void {
    rekeyTabsForRename(FROM, TO);
    clearMovedTabMissing(f.id);
    moveEnded();
  }

  /// The server's session refuses the push on the wire, which it read after
  /// the move's write, by the name `removed`, and closes the socket.
  function refusedAsRemoved(sock: FakeSocket): void {
    sock.frame({ type: "error", reason: "removed", message: "the file was moved" });
    sock.drop();
  }

  /// The tab at its new path, taken by a session whose server object was
  /// built from the file the move put there, which holds `moved`. The board
  /// that was bound at the old path binds to it.
  function takenAt(f: Moving, moved: WireElement[]) {
    const tab = readTab(f.id)!;
    const session = acquireSceneSession(tab)!;
    const sock = lastSocket();
    f.binding.session = session;
    session.bindCanvas(f.binding);
    sock.open();
    sock.frame(snap(moved));
    return { tab, session, sock };
  }

  const reads = (id: string) => {
    const t = readTab(id)!;
    return { path: t.path, missing: t.fileMissing !== null, unsaved: isDirty(t), mark: t.unresolvedLiveSave === true,
      line: t.saveError ?? null, token: t.savedMtimeNs ?? null, version: t.authorityVersion ?? null };
  };
  const AS_IT_WAS = { path: FROM, missing: false, unsaved: false, mark: false, line: null, token: MTIME, version: 0 };

  let read: MockInstance<typeof api.read>;
  beforeEach(() => {
    vi.useFakeTimers();
    vi.spyOn(console, "warn").mockImplementation(() => {});
    read = vi.spyOn(api, "read").mockRejectedValue(new ApiError(404, `not found: ${FROM}`));
  });
  afterEach(() => {
    if (out.length > 0) moveEnded();
  });

  test("the removed reaches a clean drawing first: the tab is not missing its file and keeps what it names, and at the answer the session at the new path takes it with nothing sent", () => {
    const f = board();
    moveOut();
    f.sock.frame({ type: "removed" });
    vi.advanceTimersByTime(SCENE_FLUSH_TIMEOUT_MS + 1);
    const during = { ...reads(f.id), state: f.tab.doc?.state, redials: sockets.length - 1 };
    moveAnswered(f);
    const next = takenAt(f, [elem("e1", 2)]);

    expect({ during, after: reads(f.id), out: { pushed: pushed(next.sock), state: next.tab.doc?.state, asked: read.mock.calls.length } }).toEqual({
      during: { ...AS_IT_WAS, state: "attached", redials: 0 },
      after: { ...AS_IT_WAS, path: TO },
      out: { pushed: [], state: "attached", asked: 0 },
    });
  });

  test("a stroke the server took before the move's write goes with the file: the removed marks nothing, and the tab reads saved at its new path", () => {
    const f = board();
    draw(f);
    f.sock.frame({ type: "push-ok", version: 1, changed: true });
    moveOut();
    // The move's write of what the session holds, said with a flush, then
    // the rename's word.
    f.sock.frame({ type: "flush", dirty: false, mtime_ns: "2000000000" });
    f.sock.frame({ type: "removed" });
    const during = reads(f.id);
    moveAnswered(f);
    const renamed = reads(f.id);
    const next = takenAt(f, [elem("e1", 2), elem("stroke", 2)]);

    const WRITTEN = { ...AS_IT_WAS, token: "2000000000", version: 1 };
    expect({ during, renamed, after: { ...reads(f.id), content: next.tab.content, pushed: pushed(next.sock) } }).toEqual({
      during: WRITTEN,
      renamed: { ...WRITTEN, path: TO },
      after: { ...AS_IT_WAS, path: TO, content: STROKE, pushed: [] },
    });
  });

  test("a stroke drawn while the move is on its way, its push read after the move's write and refused as removed: the stroke stays the board's and the tab's unsaved scene, the tab is not missing its file, and the session at the new path is sent it once", () => {
    const f = board();
    moveOut();
    draw(f);
    refusedAsRemoved(f.sock);
    vi.advanceTimersByTime(SCENE_FLUSH_TIMEOUT_MS + 1);
    const during = { ...reads(f.id), sent: pushed(f.sock), board: f.binding.pending.map((el) => el.id),
      pushUnanswered: f.tab.unresolvedLivePush === true, redials: sockets.length - 1 };
    moveAnswered(f);
    const next = takenAt(f, [elem("e1", 2)]);
    const offered = { ...reads(f.id), pushed: pushed(next.sock) };
    next.sock.frame({ type: "push-ok", version: 1, changed: true });
    next.sock.frame({ type: "flush", dirty: false, mtime_ns: "3000000000" });

    expect({ during, offered, after: { ...reads(f.id), content: next.tab.content, pushed: pushed(next.sock) } }).toEqual({
      during: { ...AS_IT_WAS, unsaved: true, sent: [["stroke"]], board: ["stroke"], pushUnanswered: false, redials: 0 },
      offered: { ...AS_IT_WAS, path: TO, unsaved: true, pushed: [["stroke"]] },
      after: { ...AS_IT_WAS, path: TO, token: "3000000000", version: 1, content: STROKE, pushed: [["stroke"]] },
    });
  });

  test("a stroke drawn after the removed was heard is not sent to the session that said it, and the session at the new path is sent it once", () => {
    const f = board();
    moveOut();
    f.sock.frame({ type: "removed" });
    draw(f);
    vi.advanceTimersByTime(SCENE_FLUSH_TIMEOUT_MS + 1);
    const during = { ...reads(f.id), sent: pushed(f.sock), board: f.binding.pending.map((el) => el.id), redials: sockets.length - 1 };
    moveAnswered(f);
    const next = takenAt(f, [elem("e1", 2)]);

    expect({ during, after: { ...reads(f.id), pushed: pushed(next.sock) } }).toEqual({
      during: { ...AS_IT_WAS, unsaved: true, sent: [], board: ["stroke"], redials: 0 },
      after: { ...AS_IT_WAS, path: TO, unsaved: true, pushed: [["stroke"]] },
    });
  });

  // A save whose flush cannot complete falls back to a classic write of the
  // buffer, which here would go to the path the file has left.
  test("a save asked for while that word is held writes the buffer no other way, and its session stays as it is", async () => {
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 3, mtime_ns: "3000000000" });
    const f = board();
    moveOut();
    f.sock.frame({ type: "removed" });
    draw(f);
    const saving = saveTab(f.tab);
    await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS + SCENE_FALLBACK_SETTLE_MS + 1);
    await saving;

    expect({ ...reads(f.id), writes: write.mock.calls.length, sent: pushed(f.sock), state: f.tab.doc?.state }).toEqual({
      ...AS_IT_WAS, unsaved: true, writes: 0, sent: [], state: "attached",
    });
  });

  // The rename failed after the move's write: the server's session is as it
  // was, and said nothing but the refusal of the push it read meanwhile.
  test.each([
    ["the drawing", [FROM]],
    ["its folder", ["boards"]],
  ])("a push refused as removed by a move of %s whose rename then failed: at the move's failure the session takes a snapshot again and sends the stroke to the session it was refused by, once", (_what, sources) => {
    const f = board();
    moveOut(sources);
    draw(f);
    refusedAsRemoved(f.sock);
    const during = { ...reads(f.id), redials: sockets.length - 1 };
    moveEnded();
    const redial = lastSocket();
    redial.open();
    redial.frame(snap([elem("e1", 2)]));
    const offered = pushed(redial);
    redial.frame({ type: "push-ok", version: 1, changed: true });
    redial.frame({ type: "flush", dirty: false, mtime_ns: "3000000000" });

    expect({ during, another: redial !== f.sock, offered, after: { ...reads(f.id), state: f.tab.doc?.state, pushed: pushed(redial) },
      asked: read.mock.calls.length }).toEqual({
      during: { ...AS_IT_WAS, unsaved: true, redials: 0 },
      another: true,
      offered: [["stroke"]],
      after: { ...AS_IT_WAS, token: "3000000000", version: 1, state: "attached", pushed: [["stroke"]] },
      asked: 0,
    });
  });

  // The file moved and the page never heard the move's answer: the tab did
  // not follow, so the word that its file went stands.
  test("the removed heard, then the move ends with no answer the page could follow: the session asks the server again, and the tab is missing its file with its scene", () => {
    const f = board();
    moveOut();
    draw(f);
    refusedAsRemoved(f.sock);
    const during = reads(f.id).missing;
    moveEnded();
    const redial = lastSocket();
    redial.open();
    hello(redial);
    // The answer is the scene the server's session let go, then `removed`.
    redial.frame(snap([elem("e1", 2)], { mtime_ns: null }));
    redial.frame({ type: "removed" });
    // What the tab's host does for a tab missing its file.
    if (f.tab.fileMissing !== null) releaseSceneSession(f.id, { immediate: true });

    expect({ during, another: redial !== f.sock, redials: sockets.length - 1, sent: pushed(redial),
      after: { ...reads(f.id), content: f.tab.content, pushUnanswered: f.tab.unresolvedLivePush === true } }).toEqual({
      during: false, another: true, redials: 1, sent: [],
      after: { ...AS_IT_WAS, missing: true, unsaved: true, token: null, version: null, content: STROKE, pushUnanswered: false },
    });
  });

  test("a session that stopped for good while it held that word dials nothing at the move's end, and the files route is asked about its tab", async () => {
    const f = board();
    moveOut();
    f.sock.frame({ type: "removed" });
    f.sock.frame({ type: "closed", reason: "shutdown" });
    const during = { ...reads(f.id), state: f.tab.doc?.state };
    moveEnded();
    await flushMicro();

    expect({ during, redials: sockets.length - 1, asked: read.mock.calls.map((call) => call[0]), missing: f.tab.fileMissing !== null }).toEqual({
      during: { ...AS_IT_WAS, state: "off" }, redials: 0, asked: [FROM], missing: true,
    });
  });

  // A guard: the server refused the move (409 `unwritten_edits`) and marked
  // nothing, so no session heard of it.
  test("a move the server refused leaves the tab as it was: its session goes on, and a stroke drawn is sent to it", () => {
    const f = board();
    moveOut();
    draw(f);
    moveEnded();
    f.sock.frame({ type: "push-ok", version: 1, changed: true });
    f.sock.frame({ type: "flush", dirty: false, mtime_ns: "2000000000" });

    expect({ ...reads(f.id), sent: pushed(f.sock), redials: sockets.length - 1, state: f.tab.doc?.state }).toEqual({
      ...AS_IT_WAS, token: "2000000000", version: 1, sent: [["stroke"]], redials: 0, state: "attached",
    });
  });

  // The tab's dial is answered only once the move has let go of the path,
  // where no session and no file are left.
  test.each([
    ["the move is answered", true],
    ["the move ends with no answer the page could follow", false],
  ])("an attach refused for good while the move is on its way asks the files route nothing until %s", async (_how, answered) => {
    const [tab] = installTabs([sceneTab({ content: E1, saved: E1 })]);
    const session = acquireSceneSession(tab!)!;
    const sock = lastSocket();
    const binding = new FakeBinding();
    binding.session = session;
    session.bindCanvas(binding);
    moveOut();
    sock.open();
    hello(sock);
    sock.frame({ type: "error", reason: "attach-failed", message: "not found" });
    sock.drop();
    await flushMicro();
    const during = { missing: tab!.fileMissing !== null, asked: read.mock.calls.length };
    if (answered) moveAnswered({ id: tab!.id } as Moving);
    else moveEnded();
    await flushMicro();

    expect({ during, path: readTab(tab!.id)!.path, missing: readTab(tab!.id)!.fileMissing !== null, asked: read.mock.calls.map((call) => call[0]) }).toEqual({
      during: { missing: false, asked: 0 }, path: answered ? TO : FROM, missing: !answered, asked: answered ? [] : [FROM],
    });
  });
});

// ---- one writer, and the whole live-session contract -------------------------

describe("a degraded session has exactly one writer", () => {
  test("pushScene stops sending once the session degrades", () => {
    const [tab] = installTabs([sceneTab()]);
    const { session, sock } = attached(tab);
    expect(sock.frames("push")).toHaveLength(0);

    // Degrade with the channel still up: the classic autosave PUT takes over
    // (isDocAttached goes false) while this socket stays usable.
    session.degrade();
    expect(isDocAttached(tab)).toBe(false);

    session.pushScene([elem("a", 2)]);

    expect(sock.frames("push")).toHaveLength(0);
  });

  test("a classic save hands ownership back to a degraded session", async () => {
    vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2" });
    const [tab] = installTabs([sceneTab()]);
    const { session } = attached(tab);
    session.degrade();
    expect(session.ownsSaves()).toBe(false);

    tab.content = tab.content + "\n";
    await saveTab(tab);
    await flushMicro();

    expect(session.ownsSaves()).toBe(true);
  });

  test("a classic save whose own update and flush reach the degraded session's open socket before its answer: the tab takes the answer and reads saved, and the session takes ownership back", async () => {
    // chan-server takes the write through the drawing's session, and every
    // attachment hears the update and the flush before the request is
    // answered: they name the version and the file's time on the tab first.
    let answer: (taken: Awaited<ReturnType<typeof api.write>>) => void = () => {};
    vi.spyOn(api, "write").mockImplementation(() => new Promise((resolve) => { answer = resolve; }));
    const [tab] = installTabs([sceneTab()]);
    const { session, sock } = attached(tab);
    session.degrade();
    tab.content = tab.content + "\n";
    const saving = saveTab(tab);
    await flushMicro();
    sock.frame({ type: "update", version: 5, elements: [] });
    sock.frame({ type: "flush", dirty: false, mtime_ns: "2000000000", size: 1 });
    const named = { token: tab.savedMtimeNs ?? null, version: tab.authorityVersion ?? null };
    answer({ mtime: 2, mtime_ns: "2000000000", authority_version: 5 });
    await saving;
    await flushMicro();

    expect({ named, unsaved: isDirty(readTab(tab.id)!), owns: session.ownsSaves() }).toEqual({
      named: { token: "2000000000", version: 5 },
      unsaved: false,
      owns: true,
    });
  });
});


// ---- a session whose tab was replaced under it -------------------------------
//
// A move rebuilds a tab as a clone, and a Hybrid Nav commit rebuilds the
// panes around the tab the layout holds, while the session survives both
// without rebinding. Everything the session writes has to land on the object
// the layout holds, or the canvas reads a status its session left behind.

describe("a scene session follows its tab through a move", () => {
  test("a status change after a reorder reaches the tab in the layout", () => {
    const [tab] = installTabs([sceneTab(), sceneTab()]);
    const { session } = attached(tab!);
    expect(readTab(tab!.id)!.doc?.state).toBe("attached");

    reorderTab("pane-scene-test", tab!.id, 1);
    // The clone is a different object; the session was not told.
    expect(readTab(tab!.id)).not.toBe(tab);

    session.degrade();

    expect(readTab(tab!.id)!.doc?.state).toBe("degraded");
  });

  test("a status change during Hybrid Nav reaches the committed tab", async () => {
    // The draft's panes hold the tab the layout holds, and the commit keeps
    // it, so a status mirrored while the draft was up is on the committed
    // tab. A tab left at "attached" over a session that has stopped owning
    // saves would swallow the classic save.
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2" });
    const [tab] = installTabs([sceneTab()]);
    const { session } = attached(tab!);
    expect(readTab(tab!.id)!.doc?.state).toBe("attached");

    enterPaneMode();
    session.degrade();
    commitPaneMode();

    const moved = readTab(tab!.id)!;
    expect(isDocAttached(moved)).toBe(false);
    expect(isDocSavePaused(moved)).toBe(false);

    moved.content = moved.content + "\n";
    await saveTab(moved);
    await flushMicro();

    expect(write).toHaveBeenCalledTimes(1);
  });
});

describe("the force-reload prompt can see unflushed scene state", () => {
  test("a canvas tab with an unconfirmed push reports unflushed", () => {
    const [tab] = installTabs([sceneTab()]);
    const { session, sock } = attached(tab);

    session.pushScene([elem("a", 2)]);
    expect(sock.frames("push")).toHaveLength(1);

    // No push-ok has landed, so the authority holds state the disk does not.
    expect(isDocUnflushed(tab.id)).toBe(true);
  });

  test("a push the authority took and has not written reports unflushed until its flush frame", () => {
    const [tab] = installTabs([sceneTab()]);
    const { session, sock } = attached(tab!);
    session.pushScene([elem("a", 2)]);
    sock.frame({ type: "push-ok", version: 1, changed: true });
    const acked = isDocUnflushed(tab!.id);
    sock.frame({ type: "flush", dirty: false, mtime_ns: "2000000000" });

    expect({ acked, written: isDocUnflushed(tab!.id) }).toEqual({ acked: true, written: false });
  });

  test("a push that changed nothing reports nothing unflushed once it is acked", () => {
    const [tab] = installTabs([sceneTab()]);
    const { session, sock } = attached(tab!);
    session.pushScene([elem("a", 2)]);
    sock.frame({ type: "push-ok", version: 0, changed: false });

    expect(isDocUnflushed(tab!.id)).toBe(false);
  });
});

describe("the saved mark after the canvas mirrors its board", () => {
  // The buffer as the canvas writes it after a peer's element reached the board.
  const MIRRORED = sceneBufferWith("peer");

  test("moves when nothing of this window is unconfirmed", () => {
    const [tab] = installTabs([sceneTab()]);
    const { session } = attached(tab!);
    tab!.content = MIRRORED;
    session.bufferMirrored();

    expect(tab!.saved).toBe(MIRRORED);
  });

  test("stays while an element of this window is not handed over", () => {
    const [tab] = installTabs([sceneTab()]);
    const { session, binding } = attached(tab!);
    binding.pending.push(elem("mine", 2));
    tab!.content = MIRRORED;
    session.bufferMirrored();

    expect(tab!.saved).toBe(SCENE_BUFFER);
  });

  test("stays while a push of this window is on the wire or queued behind it", () => {
    const [tab] = installTabs([sceneTab()]);
    const { session, binding, sock } = attached(tab!);
    binding.pending.push(elem("mine", 2));
    binding.flushPendingLocal();
    binding.pending.push(elem("mine", 3));
    binding.flushPendingLocal();
    tab!.content = MIRRORED;
    session.bufferMirrored();
    const whileQueued = tab!.saved;
    sock.frame({ type: "push-ok", version: 1 });
    session.bufferMirrored();

    expect({ pushes: sock.frames("push").length, whileQueued, onTheWire: tab!.saved }).toEqual({
      pushes: 2,
      whileQueued: SCENE_BUFFER,
      onTheWire: SCENE_BUFFER,
    });
  });

  test.each([
    ["degraded", (session: SceneSession) => session.degrade()],
    ["reconnecting", (_session: SceneSession, sock: FakeSocket) => sock.drop()],
  ])("stays while the session is %s", (state, leave) => {
    vi.useFakeTimers();
    const [tab] = installTabs([sceneTab()]);
    const { session, sock } = attached(tab!);
    leave(session, sock);
    tab!.content = MIRRORED;
    session.bufferMirrored();

    expect({ state: tab!.doc?.state, saved: tab!.saved }).toEqual({ state, saved: SCENE_BUFFER });
  });

  test("a frame does not move it, since the buffer may hold an appState this window has not pushed", () => {
    const [tab] = installTabs([sceneTab()]);
    const { binding, sock } = attached(tab!);
    binding.pendingAppState = { gridModeEnabled: true };
    tab!.content = MIRRORED;
    sock.frame({ type: "update", version: 1, elements: [elem("peer", 2)] });

    expect(tab!.saved).toBe(SCENE_BUFFER);
  });
});

// While Hybrid Nav is up the app renders the draft, whose panes hold the tab
// the layout holds: a board mirrors into that tab, the session marks it, and
// the commit keeps it.
describe("the saved mark through a Hybrid Nav commit", () => {
  /// The tab the app renders while the mode is up: the one the draft's panes
  /// hold, which is the layout's.
  function renderedTab(id: string): FileTab {
    for (const node of Object.values(activeLayout().nodes)) {
      if (node.kind !== "leaf") continue;
      const tab = node.tabs.find((t) => t.id === id);
      if (tab?.kind === "file") return tab;
    }
    throw new Error(`no rendered tab ${id}`);
  }

  /// What the board's flush does with `buffer` during the mode: write it
  /// into the rendered tab and tell the session.
  function mirror(session: SceneSession, tabId: string, buffer: string): void {
    renderedTab(tabId).content = buffer;
    session.bufferMirrored();
  }

  test("a peer's element mirrored during the mode reads saved after the commit, and the tab's close closes it", async () => {
    const [tab] = installTabs([sceneTab()]);
    const { session, sock } = attached(tab!);
    enterPaneMode();
    sock.frame({ type: "update", version: 1, elements: [elem("peer", 2)] });
    mirror(session, tab!.id, sceneBufferWith("peer"));
    // The authority has written the peer's edit.
    sock.frame({ type: "flush", dirty: false, mtime_ns: "2000000000" });
    commitPaneMode();
    const committed = readTab(tab!.id)!;
    const dirty = isDirty(committed);
    await closeTab("pane-scene-test", tab!.id);

    expect(committed.content).toBe(sceneBufferWith("peer"));
    expect({ dirty, closed: readTab(tab!.id) === undefined }).toEqual({ dirty: false, closed: true });
  });

  test.each([
    ["on the wire", (binding: FakeBinding) => binding.flushPendingLocal()],
    ["not handed over", () => {}],
  ])("a stroke of this window's that is %s reads unsaved after the commit", (_where, hand) => {
    const [tab] = installTabs([sceneTab()]);
    const { session, binding } = attached(tab!);
    enterPaneMode();
    binding.pending.push(elem("mine", 2));
    hand(binding);
    mirror(session, tab!.id, sceneBufferWith("mine"));
    commitPaneMode();

    expect(isDirty(readTab(tab!.id)!)).toBe(true);
  });

  test("a stroke on the wire at the commit reads saved at its ack", () => {
    const [tab] = installTabs([sceneTab()]);
    const { session, binding, sock } = attached(tab!);
    enterPaneMode();
    binding.pending.push(elem("mine", 2));
    binding.flushPendingLocal();
    mirror(session, tab!.id, sceneBufferWith("mine"));
    commitPaneMode();
    sock.frame({ type: "push-ok", version: 1 });

    expect(isDirty(readTab(tab!.id)!)).toBe(false);
  });

  test("a session whose canvas is gone leaves the mark of a buffer nothing mirrored", () => {
    const [tab] = installTabs([sceneTab()]);
    const { session, binding } = attached(tab!);
    session.unbindCanvas(binding);
    enterPaneMode();
    // No board writes this buffer, so the session cannot speak for it.
    renderedTab(tab!.id).content = sceneBufferWith("typed");
    commitPaneMode();

    expect(isDirty(readTab(tab!.id)!)).toBe(true);
  });
});

// ---- does the classic PUT rescue the element? -------------------------------
//
// The server is not a participant in the loss: a push is the only way an
// element enters the authority, reattach is one-way, and while a session is
// live the classic PUT is diverted into that same authority, applied and
// flushed. So "lost from the file" turns entirely on whether the SPA sends the
// element down either channel during the outage.
//
// The canvas mirrors every serialize into `tab.content` whether or not a
// session is bound (the buffer half is pinned in ExcalidrawCanvas.test.ts), so
// the element is in the buffer the classic PUT would carry. What decides the
// case is whether that PUT fires, and these two arms are the two outages.

/// The scene buffer the canvas would have written after an element was drawn.
function sceneBufferWith(elementId: string): string {
  return bufferOf(elementId);
}

/// The scene buffer the canvas writes of a board that holds these elements.
function bufferOf(...elementIds: string[]): string {
  return JSON.stringify({
    type: "excalidraw",
    version: 2,
    source: "test",
    elements: elementIds.map((id) => elem(id, 2)),
    appState: {},
    files: {},
  });
}

describe("an element drawn while the channel is down", () => {
  test("reaches the authority on the reconnect", () => {
    vi.useFakeTimers();
    const [tab] = installTabs([sceneTab()]);
    const { binding } = attached(tab!);

    // Past the reconnect grace: degraded, socket down, redial running.
    lastSocket().drop();
    vi.advanceTimersByTime(600);
    lastSocket().drop();
    vi.advanceTimersByTime(1200);
    lastSocket().drop();
    expect(readTab(tab!.id)!.doc?.state).toBe("degraded");

    // The user draws. Nothing can carry it right now, and the canvas has
    // to keep it: a push marked as sent here is the element that is lost.
    binding.pending.push(elem("drawn-during-outage", 2));
    binding.flushPendingLocal();
    expect(binding.hasPendingLocal()).toBe(true);

    // The redial lands and the authority answers with its snapshot. The
    // backoff doubles per attempt, so step until a new socket appears
    // rather than guessing a delay.
    const beforeRedial = sockets.length;
    for (let i = 0; i < 40 && sockets.length === beforeRedial; i += 1) {
      vi.advanceTimersByTime(250);
    }
    expect(sockets.length).toBeGreaterThan(beforeRedial);
    const back = lastSocket();
    back.open();
    back.frame(snap([]));

    expect(back.frames("push")).toHaveLength(1);
    expect(
      (back.frames("push")[0]!.elements as WireElement[]).map((e) => e.id),
    ).toEqual(["drawn-during-outage"]);
    expect(binding.hasPendingLocal()).toBe(false);
    vi.useRealTimers();
  });
});

describe("a push coalesced behind another", () => {
  // RED BY DESIGN until the coalescing branch stops claiming a payload it
  // can still discard.
  //
  // `pushScene` answers true when it folds elements into `queued`, and the
  // canvas reads true as "the authority has this" and marks them broadcast.
  // But `onSocketClosed` and `onSnapshot` both drop `queued`, and nothing
  // rewinds the broadcast marks, so those elements are never offered again:
  // they sit on the canvas, never reached the authority, and the next
  // push-ok finds nothing pending and advances `saved`, so the tab reads
  // clean. Draw A, draw B inside A's ack window, blip the socket.
  test("is re-offered after the drop that discarded it", () => {
    vi.useFakeTimers();
    const [tab] = installTabs([sceneTab()]);
    const { binding } = attached(tab!);

    binding.pending.push(elem("a", 2));
    binding.flushPendingLocal();
    expect(lastSocket().frames("push")).toHaveLength(1);

    // B lands inside A's ack window, so it is coalesced, not sent.
    binding.pending.push(elem("b", 2));
    binding.flushPendingLocal();
    expect(lastSocket().frames("push")).toHaveLength(1);

    // The socket blips before either is acked; the queue goes with it.
    lastSocket().drop();
    vi.advanceTimersByTime(600);
    const beforeRedial = sockets.length;
    for (let i = 0; i < 40 && sockets.length === beforeRedial; i += 1) {
      vi.advanceTimersByTime(250);
    }
    const back = lastSocket();
    back.open();
    back.frame(snap([]));

    const ids = back
      .frames("push")
      .flatMap((f) => (f.elements as WireElement[]).map((e) => e.id));
    expect(ids, "the coalesced element reaches the authority").toContain("b");
    vi.useRealTimers();
  });
});

describe("a push the authority never accepted", () => {
  /// Drive one push, drop the socket before its ack, and run the redial to
  /// the snapshot that opens the next epoch. Returns the reconnected socket.
  function dropAndRedial(snapshot: Record<string, unknown> = snap([])): FakeSocket {
    lastSocket().drop();
    vi.advanceTimersByTime(600);
    const beforeRedial = sockets.length;
    for (let i = 0; i < 40 && sockets.length === beforeRedial; i += 1) {
      vi.advanceTimersByTime(250);
    }
    const back = lastSocket();
    back.open();
    back.frame(snapshot);
    return back;
  }

  test("offers its files again", () => {
    // Paste an image and blip the socket before the ack. The element is
    // handed back, so the authority gets it on the reconnect, but a file
    // key that stays marked is excluded from every later push: the
    // authority ends up holding an element that references a file it does
    // not have, which is a broken image for every other participant and
    // after any reload. The snapshot cannot repair it either, because
    // applying one only adds the keys the authority already has.
    vi.useFakeTimers();
    const [tab] = installTabs([sceneTab()]);
    const { binding } = attached(tab!);

    binding.pending.push(elem("pasted", 2));
    binding.pendingFiles = { "file-a": { dataURL: "data:image/png;base64,AAA" } };
    binding.flushPendingLocal();
    expect(lastSocket().frames("push")).toHaveLength(1);

    const back = dropAndRedial();

    const ids = back
      .frames("push")
      .flatMap((f) => (f.elements as WireElement[]).map((e) => e.id));
    expect(ids, "the element half already works").toContain("pasted");
    const keys = back
      .frames("push")
      .flatMap((f) => Object.keys((f.files ?? {}) as WireFiles));
    expect(keys, "the pasted file reaches the authority").toContain("file-a");
    vi.useRealTimers();
  });

  test("lays its appState over the reattach's snapshot and offers it again with its element", () => {
    // Same drop with an appState change riding the push. The session keeps
    // the change as this window's claim, hands the canvas the reattach's
    // snapshot with the claim laid over its appState, and the push of the
    // element the snapshot lacks carries the claim.
    vi.useFakeTimers();
    const [tab] = installTabs([sceneTab()]);
    const { binding } = attached(tab!);

    binding.pending.push(elem("a", 2));
    binding.pendingAppState = { gridModeEnabled: true };
    binding.flushPendingLocal();
    expect(lastSocket().frames("push")).toHaveLength(1);

    const back = dropAndRedial(snap([], { appState: { gridModeEnabled: false } }));

    expect({
      elements: back.frames("push").flatMap((f) => (f.elements as WireElement[]).map((e) => e.id)),
      appStates: back.frames("push").flatMap((f) => (f.appState === undefined ? [] : [f.appState])),
      adopted: binding.snapshots.at(-1)?.appState,
      pending: binding.pendingAppState,
    }).toEqual({ elements: ["a"], appStates: [{ gridModeEnabled: true }], adopted: { gridModeEnabled: true }, pending: null });
    vi.useRealTimers();
  });

  test("keeps the key it picked over a peer's across the drop, and the peer's other key with it", () => {
    // The push that carried the claim is dropped with its socket before the
    // authority reads it. The claim stands all the same, so the next
    // socket's snapshot, which carries a peer's background and grid, is
    // handed with this window's background laid over it, and the push that
    // goes out once it is applied sends the same: the peer's grid stays.
    vi.useFakeTimers();
    const [tab] = installTabs([sceneTab()]);
    const { binding, sock } = attached(tab!);
    binding.pendingAppState = { viewBackgroundColor: "#111111" };
    binding.flushPendingLocal();
    const PEERS = { viewBackgroundColor: "#222222", gridModeEnabled: true };
    sock.frame({ type: "update", version: 1, elements: [], appState: PEERS });
    const whileOnTheWire = binding.updates.at(-1)?.appState;

    const back = dropAndRedial(snap([], { appState: PEERS }));

    const BOTH = { viewBackgroundColor: "#111111", gridModeEnabled: true };
    expect({ whileOnTheWire, handed: binding.snapshots.at(-1)?.appState, pushed: back.frames("push") }).toEqual({
      whileOnTheWire: undefined,
      handed: BOTH,
      pushed: [{ type: "push", elements: [], appState: BOTH }],
    });
    vi.useRealTimers();
  });

  /// The buffer once a board has mirrored a claimed appState into it.
  const MIRRORED_CLAIM = sceneBufferWith("mirrored");
  /// How an offered appState misses the authority: what puts the session
  /// there, and whether the pick comes before the redial (true), after the
  /// new socket opens (false), or with no redial at all (null).
  const REFUSALS: [string, (sock: FakeSocket, session: SceneSession) => void, boolean | null][] = [
    ["while the socket is down", (sock) => sock.drop(), true],
    ["between a new socket's opening and its snapshot", (sock) => sock.drop(), false],
    ["while the session is degraded with its socket open", (_sock, session) => session.degrade(), null],
  ];

  test.each(REFUSALS)("an appState refused %s is this window's claim and goes out once the next snapshot is applied", (_when, miss, pickBeforeRedial) => {
    vi.useFakeTimers();
    const MINE = { viewBackgroundColor: "#111111" };
    const [tab] = installTabs([sceneTab()]);
    const { session, binding, sock } = attached(tab!);
    miss(sock, session);
    const pick = () => {
      binding.pendingAppState = MINE;
      binding.flushPendingLocal();
    };
    let on = sock;
    if (pickBeforeRedial !== null) {
      if (pickBeforeRedial) pick();
      const before = sockets.length;
      for (let i = 0; i < 40 && sockets.length === before; i += 1) vi.advanceTimersByTime(250);
      on = lastSocket();
      on.open();
      if (!pickBeforeRedial) pick();
    } else {
      pick();
    }
    const refused = { pushes: on.frames("push").length, offeredAgain: binding.pendingAppState, unflushed: isDocUnflushed(tab!.id) };
    tab!.content = MIRRORED_CLAIM;
    // A peer changed the same key and another one meanwhile.
    on.frame(snap([], { appState: { viewBackgroundColor: "#222222", gridModeEnabled: true } }));
    session.bufferMirrored();
    const waiting = { handed: binding.snapshots.at(-1)?.appState, pushed: on.frames("push"), saved: tab!.saved, state: tab!.doc?.state };
    on.frame({ type: "push-ok", version: 1 });
    vi.useRealTimers();

    const BOTH = { ...MINE, gridModeEnabled: true };
    expect({ refused, waiting, saved: tab!.saved, unflushed: isDocUnflushed(tab!.id) }).toEqual({
      refused: { pushes: 0, offeredAgain: null, unflushed: true },
      waiting: {
        handed: BOTH,
        pushed: [{ type: "push", elements: [], appState: BOTH }],
        saved: SCENE_BUFFER,
        state: "attached",
      },
      saved: MIRRORED_CLAIM,
      unflushed: false,
    });
  });

  test("a key picked after another joins the claim, and both go out over the authority's", () => {
    vi.useFakeTimers();
    const [tab] = installTabs([sceneTab()]);
    const { binding, sock } = attached(tab!);
    sock.drop();
    binding.pendingAppState = { viewBackgroundColor: "#111111" };
    binding.flushPendingLocal();
    binding.pendingAppState = { gridModeEnabled: true };
    binding.flushPendingLocal();
    const before = sockets.length;
    for (let i = 0; i < 40 && sockets.length === before; i += 1) vi.advanceTimersByTime(250);
    const back = lastSocket();
    back.open();
    // The authority holds a key neither pick touched, and a peer's value for
    // one of the two.
    back.frame(snap([], { appState: { gridSize: 40, viewBackgroundColor: "#222222" } }));
    vi.useRealTimers();

    const ALL = { gridSize: 40, viewBackgroundColor: "#111111", gridModeEnabled: true };
    expect({ handed: binding.snapshots.at(-1)?.appState, pushed: back.frames("push") }).toEqual({
      handed: ALL,
      pushed: [{ type: "push", elements: [], appState: ALL }],
    });
  });

  test("the authority's appState after an ack is the one the push sent, which a later bind replays", () => {
    const [tab] = installTabs([sceneTab()]);
    const { session, binding, sock } = attached(tab!, []);
    sock.frame({ type: "update", version: 1, elements: [], appState: { gridSize: 40 } });
    binding.pendingAppState = { viewBackgroundColor: "#111111" };
    binding.flushPendingLocal();
    sock.frame({ type: "push-ok", version: 2 });
    // A peer's later appState is the authority's again: the claim ended at
    // the ack, so nothing of it is laid over.
    const acked = rebind(session, binding).snapshots[0]?.appState;
    sock.frame({ type: "update", version: 3, elements: [], appState: { gridSize: 10 } });
    const after = rebind(session, binding).snapshots[0]?.appState;

    expect({ acked, after }).toEqual({
      acked: { gridSize: 40, viewBackgroundColor: "#111111" },
      after: { gridSize: 10 },
    });
  });

  test.each([
    ["inside the release's linger takes the claim", 0, true],
    ["past the release's linger takes none", 300, false],
  ])("a session its tab acquires %s", (_when, wait, taken) => {
    vi.useFakeTimers();
    const MINE = { viewBackgroundColor: "#111111" };
    const PEERS = { viewBackgroundColor: "#222222", gridModeEnabled: true };
    const [tab] = installTabs([sceneTab()]);
    const { binding, sock } = attached(tab!);
    sock.drop();
    binding.pendingAppState = MINE;
    binding.flushPendingLocal();
    // A rename releases the session at once; the tab's host acquires the next.
    releaseSceneSession(tab!.id, { immediate: true });
    vi.advanceTimersByTime(wait);
    const next = acquireSceneSession(tab!)!;
    const held = isDocUnflushed(tab!.id);
    const board = new FakeBinding();
    board.session = next;
    next.bindCanvas(board);
    const on = lastSocket();
    on.open();
    on.frame(snap([], { appState: PEERS }));
    vi.useRealTimers();

    const BOTH = { ...PEERS, ...MINE };
    expect({ held, handed: board.snapshots.at(-1)?.appState, pushed: on.frames("push") }).toEqual({
      held: taken,
      handed: taken ? BOTH : PEERS,
      pushed: taken ? [{ type: "push", elements: [], appState: BOTH }] : [],
    });
  });

  test.each([
    ["read only drops its claim and hands the board the authority's appState", true],
    ["writable keeps its claim", false],
  ])("a session told that its tab turned read only while the tab is %s", (_what, readOnly) => {
    const [tab] = installTabs([sceneTab()]);
    const { session, binding } = attached(tab!);
    session.degrade();
    binding.pendingAppState = { viewBackgroundColor: "#111111" };
    binding.flushPendingLocal();
    tab!.readMode = readOnly;
    session.tabTurnedReadOnly();

    expect({ claimed: isDocUnflushed(tab!.id), handed: binding.updates.map((u) => u.appState) }).toEqual({
      claimed: !readOnly,
      handed: readOnly ? [{}] : [],
    });
  });

  test("a tab that turns read only with its claim queued behind a push keeps the pick on its board, and the push sends it", () => {
    // The queued push goes out at the ack whatever the tab's mode, so the
    // scene's appState is the one that push sends.
    const MINE = { viewBackgroundColor: "#111111" };
    const [tab] = installTabs([sceneTab()]);
    const { session, binding, sock } = attached(tab!);
    binding.pending.push(elem("mine", 2));
    binding.flushPendingLocal();
    binding.pendingAppState = MINE;
    binding.flushPendingLocal();
    tab!.readMode = true;
    session.tabTurnedReadOnly();
    sock.frame({ type: "push-ok", version: 1 });

    expect({ handed: binding.updates.map((u) => u.appState), drained: sock.frames("push")[1] }).toEqual({
      handed: [MINE],
      drained: { type: "push", elements: [], appState: MINE },
    });
  });

  test("a pick offered after its tab turned read only and back joins the keys a queued push carries, and the drain sends both", () => {
    const FIRST = { viewBackgroundColor: "#111111" };
    const SECOND = { gridModeEnabled: true };
    const [tab] = installTabs([sceneTab()]);
    const { session, binding, sock } = attached(tab!);
    binding.pending.push(elem("mine", 2));
    binding.flushPendingLocal();
    // The first pick queues behind the push on the wire.
    binding.pendingAppState = FIRST;
    binding.flushPendingLocal();
    // Read only and back ends the session's claim; the queued push still
    // carries the pick, and the board is handed it.
    tab!.readMode = true;
    session.tabTurnedReadOnly();
    tab!.readMode = false;
    binding.pendingAppState = SECOND;
    binding.flushPendingLocal();
    sock.frame({ type: "push-ok", version: 1 });
    const drained = sock.frames("push")[1];
    const waiting = isDocUnflushed(tab!.id);
    sock.frame({ type: "push-ok", version: 2 });

    expect({
      handed: binding.updates.map((u) => u.appState),
      drained,
      waiting,
      pushes: sock.frames("push").length,
      unflushed: isDocUnflushed(tab!.id),
    }).toEqual({
      handed: [FIRST],
      drained: { type: "push", elements: [], appState: { ...FIRST, ...SECOND } },
      waiting: true,
      pushes: 2,
      unflushed: false,
    });
  });

  test("an appState offered by a canvas that binds between two sockets is this window's claim, laid over the next socket's snapshot and pushed after it", () => {
    // A canvas mounted while the socket is down gets no replay and shows the
    // buffer it seeded from. A seed is never offered, so what it offers is a
    // pick its user made there.
    vi.useFakeTimers();
    const [tab] = installTabs([sceneTab()]);
    const { session, binding, sock } = attached(tab!);
    sock.drop();
    const mountedSince = rebind(session, binding);
    mountedSince.pendingAppState = { viewBackgroundColor: "#111111" };
    mountedSince.flushPendingLocal();
    const offered = isDocUnflushed(tab!.id);
    const before = sockets.length;
    for (let i = 0; i < 40 && sockets.length === before; i += 1) vi.advanceTimersByTime(250);
    const back = lastSocket();
    back.open();
    // A peer changed the same key and another one meanwhile.
    const PEERS = { viewBackgroundColor: "#222222", gridModeEnabled: true };
    back.frame(snap([], { appState: PEERS }));
    const handed = mountedSince.snapshots.at(-1)?.appState;
    const pushed = back.frames("push");
    back.frame({ type: "push-ok", version: 1 });
    vi.useRealTimers();

    const BOTH = { viewBackgroundColor: "#111111", gridModeEnabled: true };
    expect(offered, "a pick offered between two sockets is a claim").toBe(true);
    expect(handed, "the board is handed its pick over the next snapshot, and a peer's other key").toEqual(BOTH);
    expect(pushed, "the claim made between two sockets is pushed after the snapshot").toEqual([
      { type: "push", elements: [], appState: BOTH },
    ]);
    expect(isDocUnflushed(tab!.id), "the ack ends the claim made between two sockets").toBe(false);
  });

  test("an appState offered before a session's first snapshot is this window's claim, laid over that snapshot and pushed after it", () => {
    // The socket has opened and the server has said hello: the board shows
    // the buffer it seeded from until the snapshot is built and lands.
    vi.useFakeTimers();
    const [tab] = installTabs([sceneTab()]);
    const session = acquireSceneSession(tab!)!;
    const sock = lastSocket();
    const binding = new FakeBinding();
    binding.session = session;
    session.bindCanvas(binding);
    sock.open();
    hello(sock);
    binding.pendingAppState = { viewBackgroundColor: "#111111" };
    binding.flushPendingLocal();
    const refused = { pushes: sock.frames("push").length, unflushed: isDocUnflushed(tab!.id) };
    // A peer holds another value for that key, and a key this window did not
    // pick.
    const PEERS = { viewBackgroundColor: "#222222", gridModeEnabled: true };
    sock.frame(snap([], { appState: PEERS }));
    const handed = binding.snapshots.at(-1)?.appState;
    const pushed = sock.frames("push");
    const waiting = { state: tab!.doc?.state, unflushed: isDocUnflushed(tab!.id) };
    sock.frame({ type: "push-ok", version: 1 });
    vi.useRealTimers();

    const BOTH = { viewBackgroundColor: "#111111", gridModeEnabled: true };
    expect(refused, "a pick offered before the first snapshot is a claim and no push").toEqual({
      pushes: 0,
      unflushed: true,
    });
    expect(handed, "the board is handed its pick over the first snapshot, and a peer's other key").toEqual(BOTH);
    expect(pushed, "the claim made before the first snapshot is pushed after it").toEqual([
      { type: "push", elements: [], appState: BOTH },
    ]);
    expect(waiting, "the tab reads unsaved until the push's ack").toEqual({ state: "attached", unflushed: true });
    expect(isDocUnflushed(tab!.id), "the ack ends the claim made before the first snapshot").toBe(false);
  });

  test("an appState offered while another is on the wire is the claim that stands through the first ack", () => {
    const [tab] = installTabs([sceneTab()]);
    const { session, binding, sock } = attached(tab!);
    binding.pendingAppState = { viewBackgroundColor: "#111111" };
    binding.flushPendingLocal();
    session.degrade();
    binding.pendingAppState = { viewBackgroundColor: "#333333" };
    binding.flushPendingLocal();
    sock.frame({ type: "push-ok", version: 1 });
    const afterFirstAck = isDocUnflushed(tab!.id);
    sock.frame(snap([], { appState: { viewBackgroundColor: "#111111" } }));

    expect({ afterFirstAck, pushed: sock.frames("push").map((f) => f.appState) }).toEqual({
      afterFirstAck: true,
      pushed: [{ viewBackgroundColor: "#111111" }, { viewBackgroundColor: "#333333" }],
    });
  });

  test.each([
    ["whose tab is read only", (tab: FileTab) => void (tab.readMode = true)],
    ["the server closed for good", (_tab: FileTab, sock: FakeSocket) => sock.frame({ type: "closed" })],
  ])("a session %s keeps no appState claim", (_which, stop) => {
    const [tab] = installTabs([sceneTab()]);
    const { binding, sock } = attached(tab!);
    stop(tab!, sock);
    binding.pendingAppState = { viewBackgroundColor: "#111111" };
    binding.flushPendingLocal();

    expect({ unflushed: isDocUnflushed(tab!.id), pushes: sock.frames("push") }).toEqual({ unflushed: false, pushes: [] });
  });

  test("a claim standing when the server closes the session for good is dropped", () => {
    const [tab] = installTabs([sceneTab()]);
    const { session, binding, sock } = attached(tab!);
    session.degrade();
    binding.pendingAppState = { viewBackgroundColor: "#111111" };
    binding.flushPendingLocal();
    const standing = isDocUnflushed(tab!.id);
    sock.frame({ type: "closed" });

    expect({ standing, after: isDocUnflushed(tab!.id) }).toEqual({ standing: true, after: false });
  });

  test("a bind offers the claim alone when the snapshot holds every element that waited for a canvas", () => {
    vi.useFakeTimers();
    const MINE = { viewBackgroundColor: "#111111" };
    const [tab] = installTabs([sceneTab()]);
    const { session, binding, sock } = attached(tab!);
    const local = elem("local", 2);
    session.pushScene([local], MINE);
    session.unbindCanvas(binding);
    sock.drop();
    const before = sockets.length;
    for (let i = 0; i < 40 && sockets.length === before; i += 1) vi.advanceTimersByTime(250);
    const back = lastSocket();
    back.open();
    // The authority read the elements of the push the drop discarded.
    back.frame(snap([local]));
    const whileUnbound = back.frames("push").length;
    const next = new FakeBinding();
    next.session = session;
    session.bindCanvas(next);
    vi.useRealTimers();

    expect({ whileUnbound, pushed: back.frames("push"), replayed: next.snapshots[0]?.appState }).toEqual({
      whileUnbound: 0,
      pushed: [{ type: "push", elements: [], appState: MINE }],
      replayed: MINE,
    });
  });

  test("a save pushes a claim that no push carries", async () => {
    vi.useFakeTimers();
    const MINE = { viewBackgroundColor: "#111111" };
    const [tab] = installTabs([sceneTab()]);
    const { binding, sock } = attached(tab!);
    sock.drop();
    binding.pendingAppState = MINE;
    binding.flushPendingLocal();
    // The tab is read only when the reattach's snapshot lands, so the claim
    // is not pushed then, and writable again when the user saves.
    tab!.readMode = true;
    const before = sockets.length;
    for (let i = 0; i < 40 && sockets.length === before; i += 1) vi.advanceTimersByTime(250);
    const back = lastSocket();
    back.open();
    back.frame(snap([]));
    const whileReadOnly = back.frames("push").length;
    tab!.readMode = false;
    tab!.content = MIRRORED_CLAIM;
    const saving = saveTab(tab!);
    await flushMicro();
    const pushed = back.frames("push");
    back.frame({ type: "push-ok", version: 1 });
    await vi.advanceTimersByTimeAsync(0);
    await saving;
    vi.useRealTimers();

    expect({ whileReadOnly, pushed, saved: tab!.saved }).toEqual({
      whileReadOnly: 0,
      pushed: [{ type: "push", elements: [], appState: MINE }],
      saved: MIRRORED_CLAIM,
    });
  });
});

describe("an update that crosses this window's appState claim", () => {
  // The authority applies a push after every update it fanned before the
  // push arrived, and replaces its appState with the push's, so while an
  // appState of this window's is on the wire, an update's is one that push
  // replaces. With none on the wire, the update's is the authority's: this
  // window's claim is laid over it, and a push still queued sends its
  // appState over it too.
  const MINE = { viewBackgroundColor: "#111111" };
  const PEERS = { viewBackgroundColor: "#222222", gridModeEnabled: true };
  const LATER = { viewBackgroundColor: "#333333" };
  const handed = (binding: FakeBinding) =>
    binding.updates.map((u) => ({ ids: u.elements.map((e) => e.id), appState: u.appState, files: u.files }));

  test("hands its elements and files and withholds its appState until the claim's ack", () => {
    const [tab] = installTabs([sceneTab()]);
    const { binding, sock } = attached(tab!);
    binding.pendingAppState = MINE;
    binding.flushPendingLocal();
    const files = { "file-p": { dataURL: "data:image/png;base64,AAA" } };
    sock.frame({ type: "update", version: 1, elements: [elem("peer", 2)], appState: PEERS, files });
    sock.frame({ type: "push-ok", version: 2 });
    sock.frame({ type: "update", version: 3, elements: [], appState: LATER });

    expect(handed(binding)).toEqual([
      { ids: ["peer"], appState: undefined, files },
      { ids: [], appState: LATER, files: undefined },
    ]);
  });

  test("hands its appState with the claim's key laid over it while the claim waits behind a push that sends none", () => {
    const [tab] = installTabs([sceneTab()]);
    const { binding, sock } = attached(tab!);
    binding.pending.push(elem("mine", 2));
    binding.flushPendingLocal();
    binding.pendingAppState = MINE;
    binding.flushPendingLocal();
    sock.frame({ type: "update", version: 1, elements: [], appState: PEERS });

    expect({ pushes: sock.frames("push").length, handed: handed(binding) }).toEqual({
      pushes: 1,
      handed: [{ ids: [], appState: { ...PEERS, ...MINE }, files: undefined }],
    });
  });

  test("is in the appState a queued push sends, under the claim's key, once the push before it is acked", () => {
    // The pick is queued behind a push of elements alone. A peer's grid,
    // which the authority took before it read that push, is the authority's
    // still when the queued push goes out, and that push's appState replaces
    // the authority's whole.
    const [tab] = installTabs([sceneTab()]);
    const { session, binding, sock } = attached(tab!);
    binding.pending.push(elem("mine", 2));
    binding.flushPendingLocal();
    binding.pendingAppState = MINE;
    binding.flushPendingLocal();
    sock.frame({ type: "update", version: 1, elements: [], appState: PEERS });
    sock.frame({ type: "push-ok", version: 2 });
    const drained = sock.frames("push")[1];
    sock.frame({ type: "push-ok", version: 3 });

    const BOTH = { ...PEERS, ...MINE };
    expect({ drained, replayed: rebind(session, binding).snapshots[0]?.appState }).toEqual({
      drained: { type: "push", elements: [], appState: BOTH },
      replayed: BOTH,
    });
  });

  test("stays out of the appState a queued push sends while an appState of this window's is on the wire", () => {
    // The push on the wire replaces the authority's appState, the peer's
    // grid with it, so the queued one is laid over what that push sent.
    const [tab] = installTabs([sceneTab()]);
    const { binding, sock } = attached(tab!);
    binding.pendingAppState = MINE;
    binding.flushPendingLocal();
    binding.pendingAppState = { gridSize: 40 };
    binding.flushPendingLocal();
    sock.frame({ type: "update", version: 1, elements: [], appState: PEERS });
    sock.frame({ type: "push-ok", version: 2 });

    expect({ handed: handed(binding), drained: sock.frames("push")[1] }).toEqual({
      handed: [{ ids: [], appState: undefined, files: undefined }],
      drained: { type: "push", elements: [], appState: { ...MINE, gridSize: 40 } },
    });
  });

  test("hands its appState with the claim's key laid over it while a claim the session refused stands", () => {
    const [tab] = installTabs([sceneTab()]);
    const { session, binding, sock } = attached(tab!);
    session.degrade();
    binding.pendingAppState = MINE;
    binding.flushPendingLocal();
    sock.frame({ type: "update", version: 1, elements: [elem("peer", 2)], appState: PEERS });

    expect({ pushes: sock.frames("push").length, handed: handed(binding) }).toEqual({
      pushes: 0,
      handed: [{ ids: ["peer"], appState: { ...PEERS, ...MINE }, files: undefined }],
    });
  });

  test("withholds an update's appState after a drop until the claim offered again is acked", () => {
    vi.useFakeTimers();
    const [tab] = installTabs([sceneTab()]);
    const { binding, sock } = attached(tab!);
    binding.pendingAppState = MINE;
    binding.flushPendingLocal();
    sock.frame({ type: "update", version: 1, elements: [], appState: PEERS });
    sock.drop();
    const before = sockets.length;
    for (let i = 0; i < 40 && sockets.length === before; i += 1) vi.advanceTimersByTime(250);
    const back = lastSocket();
    back.open();
    back.frame(snap([], { appState: PEERS }));
    back.frame({ type: "update", version: 2, elements: [], appState: PEERS });
    back.frame({ type: "push-ok", version: 3 });
    back.frame({ type: "update", version: 4, elements: [], appState: LATER });
    vi.useRealTimers();

    expect(handed(binding)).toEqual([
      { ids: [], appState: undefined, files: undefined },
      { ids: [], appState: undefined, files: undefined },
      { ids: [], appState: LATER, files: undefined },
    ]);
  });
});

describe("the scene a later bind replays", () => {
  const MINE = { viewBackgroundColor: "#111111" };
  const PEERS = { viewBackgroundColor: "#222222" };

  test("leaves out the elements and files of a push the session refused and holds its appState", () => {
    const [tab] = installTabs([sceneTab()]);
    const { session, binding } = attached(tab!);
    session.degrade();
    binding.pending.push(elem("refused", 2));
    binding.pendingAppState = MINE;
    binding.pendingFiles = { "file-r": { dataURL: "data:image/png;base64,AAA" } };
    binding.flushPendingLocal();
    const replay = rebind(session, binding).snapshots[0];

    expect({
      refused: binding.pending.map((e) => e.id),
      elements: replay?.elements.map((e) => e.id),
      appState: replay?.appState,
      files: Object.keys(replay?.files ?? {}),
    }).toEqual({ refused: ["refused"], elements: [], appState: MINE, files: [] });
  });

  test("holds the appState and files this window pushed", () => {
    const [tab] = installTabs([sceneTab()]);
    const { session, binding, sock } = attached(tab!);
    binding.pendingAppState = MINE;
    binding.pendingFiles = { "file-m": { dataURL: "data:image/png;base64,AAA" } };
    binding.flushPendingLocal();
    sock.frame({ type: "push-ok", version: 1 });
    const replay = rebind(session, binding).snapshots[0];

    expect({ appState: replay?.appState, files: Object.keys(replay?.files ?? {}) }).toEqual({
      appState: MINE,
      files: ["file-m"],
    });
  });

  test.each(["on the wire", "queued behind a push on the wire"])(
    "holds this window's appState claim, %s, over an update that crossed it",
    (where) => {
      const [tab] = installTabs([sceneTab()]);
      const { session, binding, sock } = attached(tab!);
      if (where !== "on the wire") {
        binding.pending.push(elem("mine", 2));
        binding.flushPendingLocal();
      }
      binding.pendingAppState = MINE;
      binding.flushPendingLocal();
      sock.frame({ type: "update", version: 1, elements: [], appState: PEERS });
      sock.frame({ type: "push-ok", version: 2 });
      if (where !== "on the wire") sock.frame({ type: "push-ok", version: 3 });

      expect(rebind(session, binding).snapshots[0]?.appState).toEqual(MINE);
    },
  );
});

describe("a socket's snapshot comes before anything else on it", () => {
  // Every dial answers with a snapshot taken when the socket attached, so a
  // push sent before it lands is applied by the authority after it, and the
  // snapshot then hands the canvas back a push the authority is applying.
  const idsOf = (sock: FakeSocket) =>
    sock.frames("push").map((p) => (p.elements as WireElement[]).map((e) => e.id));

  /// Drop the socket and step the redial's backoff until a new one opens.
  function redial(): FakeSocket {
    lastSocket().drop();
    const before = sockets.length;
    for (let i = 0; i < 40 && sockets.length === before; i += 1) vi.advanceTimersByTime(250);
    expect(sockets.length).toBeGreaterThan(before);
    const back = lastSocket();
    back.open();
    return back;
  }

  test("a push after a drop waits for the new socket's snapshot and then goes once", () => {
    vi.useFakeTimers();
    const [tab] = installTabs([sceneTab()]);
    const { binding } = attached(tab!);
    const back = redial();
    binding.pending.push(elem("drawn", 2));
    binding.flushPendingLocal();
    const beforeSnapshot = idsOf(back);
    back.frame(snap([]));
    vi.useRealTimers();

    expect({ beforeSnapshot, after: idsOf(back) }).toEqual({ beforeSnapshot: [], after: [["drawn"]] });
  });

  test("a push after a heal's redial waits for the new socket's snapshot", async () => {
    vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2" });
    const [tab] = installTabs([sceneTab()]);
    const { session, binding } = attached(tab!);
    session.degrade();
    const before = sockets.length;
    tab!.content = tab!.content + "\n";
    await saveTab(tab!);
    await flushMicro();
    const back = lastSocket();
    back.open();
    binding.pending.push(elem("drawn", 2));
    binding.flushPendingLocal();
    const beforeSnapshot = idsOf(back);
    back.frame(snap([]));

    expect({ redialed: sockets.length > before, beforeSnapshot, after: idsOf(back) }).toEqual({
      redialed: true,
      beforeSnapshot: [],
      after: [["drawn"]],
    });
  });

  test("a bind after a drop replays nothing until the new socket's snapshot, which reaches it", () => {
    vi.useFakeTimers();
    const [tab] = installTabs([sceneTab()]);
    const { session, binding, sock } = attached(tab!);
    binding.pending.push(elem("never-accepted", 2));
    binding.flushPendingLocal();
    sock.drop();
    const next = rebind(session, binding);
    const beforeSnapshot = next.snapshots.length;
    const before = sockets.length;
    for (let i = 0; i < 40 && sockets.length === before; i += 1) vi.advanceTimersByTime(250);
    lastSocket().open();
    lastSocket().frame(snap([elem("authority", 3)]));
    vi.useRealTimers();

    expect({ beforeSnapshot, replays: next.snapshots.map((s) => s.elements.map((e) => e.id)) }).toEqual({
      beforeSnapshot: 0,
      replays: [["authority"]],
    });
  });

  test("an unbound canvas keeps its unacknowledged scene through a fresh socket snapshot", async () => {
    vi.useFakeTimers();
    const write = vi.spyOn(api, "write");
    const [tab] = installTabs([sceneTab()]);
    const { session, binding, sock } = attached(tab!);
    const local = elem("local", 2);
    const appState = { viewBackgroundColor: "#123456" };
    const files = { "local-file": { dataURL: "data:image/png;base64,AAA" } };
    session.pushScene([local], appState, files);
    tab!.content = sceneBufferWith("local");
    session.unbindCanvas(binding);
    sock.drop();

    const before = sockets.length;
    for (let i = 0; i < 40 && sockets.length === before; i += 1) vi.advanceTimersByTime(250);
    const back = lastSocket();
    back.open();
    back.frame(snap([elem("peer", 3)]));
    const saving = saveTab(tab!);
    await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS + 1);
    await saving;
    expect(write, "an unbound claim cannot fall back to PUT").not.toHaveBeenCalled();
    expect(tab!.saveError).toContain("push");
    const next = new FakeBinding();
    next.session = session;
    session.bindCanvas(next);

    expect(next.snapshots[0]?.elements.map((el) => el.id)).toEqual(["peer", "local"]);
    expect(next.snapshots[0]?.appState).toEqual(appState);
    expect(next.snapshots[0]?.files).toHaveProperty("local-file");
    expect(back.frames("push")).toEqual([
      expect.objectContaining({ elements: [local], appState, files }),
    ]);
    expect(tab!.content).toContain("local");
    back.frame({ type: "push-ok", version: 1 });
    back.frame({ type: "flush", dirty: false, mtime_ns: "9000000000" });
    await saveTab(tab!);
    expect(tab!.saveError).toBeNull();
    vi.useRealTimers();
  });
});

describe("a snapshot the server fans on a socket that had its own", () => {
  // A conflict's resolution fans a snapshot to every attachment on the socket
  // it has. The authority applies a push it reads after that snapshot and
  // acks it on the same socket, so the snapshot ends none of this window's
  // pushes.
  const MINE = { viewBackgroundColor: "#111111" };
  const PEERS = { viewBackgroundColor: "#222222" };
  const idsOf = (sock: FakeSocket) =>
    sock.frames("push").map((p) => (p.elements as WireElement[]).map((e) => e.id));

  test("keeps the push on the wire: its ack is that push's, and a drop after the next push hands that one back", () => {
    vi.useFakeTimers();
    const [tab] = installTabs([sceneTab()]);
    const { binding, sock } = attached(tab!);
    binding.pending.push(elem("x", 2));
    binding.flushPendingLocal();
    binding.pending.push(elem("y", 2));
    binding.flushPendingLocal();
    sock.frame(snap([]));
    const afterFan = idsOf(sock);
    sock.frame({ type: "push-ok", version: 1 });
    const afterAck = idsOf(sock);
    sock.drop();
    vi.useRealTimers();

    expect({ afterFan, afterAck, handedBack: binding.pending.map((e) => e.id) }).toEqual({
      afterFan: [["x"]],
      afterAck: [["x"], ["y"]],
      handedBack: ["y"],
    });
  });

  test("withholds its appState while this window's claim stands, and a later bind replays the claim", () => {
    const [tab] = installTabs([sceneTab()]);
    const { session, binding, sock } = attached(tab!);
    binding.pendingAppState = MINE;
    binding.flushPendingLocal();
    sock.frame(snap([], { appState: PEERS }));
    const handed = binding.snapshots.at(-1)?.appState;
    sock.frame({ type: "push-ok", version: 1 });

    expect({
      handed,
      pushes: sock.frames("push").length,
      replayed: rebind(session, binding).snapshots[0]?.appState,
    }).toEqual({ handed: undefined, pushes: 1, replayed: MINE });
  });

  test("leaves a claimed element it lacks in the scene a later bind replays", () => {
    const [tab] = installTabs([sceneTab()]);
    const { session, binding, sock } = attached(tab!);
    binding.pending.push(elem("drawn", 2));
    binding.flushPendingLocal();
    sock.frame(snap([elem("peer", 3)]));
    sock.frame({ type: "push-ok", version: 1 });

    expect(rebind(session, binding).snapshots[0]?.elements.map((e) => e.id)).toEqual(["peer", "drawn"]);
  });

  test("puts its own element in the scene a later bind replays where it is newer than the claim", () => {
    const [tab] = installTabs([sceneTab()]);
    const { session, binding, sock } = attached(tab!, [elem("x", 1)]);
    binding.pending.push(elem("x", 2));
    binding.flushPendingLocal();
    sock.frame(snap([elem("x", 3)]));
    sock.frame({ type: "push-ok", version: 1 });

    expect(rebind(session, binding).snapshots[0]?.elements.map((e) => [e.id, e.version])).toEqual([["x", 3]]);
  });

  test("leaves a claimed file in the scene a later bind replays", () => {
    const [tab] = installTabs([sceneTab()]);
    const { session, binding, sock } = attached(tab!);
    binding.pendingFiles = { "file-m": { dataURL: "data:image/png;base64,AAA" } };
    binding.flushPendingLocal();
    sock.frame(snap([], { files: { "file-p": { dataURL: "data:image/png;base64,BBB" } } }));
    sock.frame({ type: "push-ok", version: 1 });

    expect(Object.keys(rebind(session, binding).snapshots[0]?.files ?? {}).sort()).toEqual(["file-m", "file-p"]);
  });

  test("takes the appState claim queued behind the push on the wire as the one that stands", () => {
    const QUEUED = { viewBackgroundColor: "#333333" };
    const [tab] = installTabs([sceneTab()]);
    const { session, binding, sock } = attached(tab!);
    binding.pendingAppState = MINE;
    binding.flushPendingLocal();
    binding.pendingAppState = QUEUED;
    binding.flushPendingLocal();
    sock.frame(snap([], { appState: PEERS }));
    const handed = binding.snapshots.at(-1)?.appState;
    sock.frame({ type: "push-ok", version: 1 });
    sock.frame({ type: "push-ok", version: 2 });

    expect({ handed, replayed: rebind(session, binding).snapshots[0]?.appState }).toEqual({
      handed: undefined,
      replayed: QUEUED,
    });
  });

  test("hands its appState under a claim queued behind a push that sends none, and the queued push sends both", () => {
    const FANNED = { ...PEERS, gridModeEnabled: true };
    const [tab] = installTabs([sceneTab()]);
    const { binding, sock } = attached(tab!);
    binding.pending.push(elem("x", 2));
    binding.flushPendingLocal();
    binding.pendingAppState = MINE;
    binding.flushPendingLocal();
    sock.frame(snap([], { appState: FANNED }));
    const handed = binding.snapshots.at(-1)?.appState;
    sock.frame({ type: "push-ok", version: 1 });

    const BOTH = { ...FANNED, ...MINE };
    expect({ handed, drained: sock.frames("push")[1] }).toEqual({
      handed: BOTH,
      drained: { type: "push", elements: [], appState: BOTH },
    });
  });

  test("hands its appState to the board when no claim of this window stands", () => {
    const [tab] = installTabs([sceneTab()]);
    const { binding, sock } = attached(tab!);
    sock.frame(snap([], { appState: PEERS }));

    expect(binding.snapshots.map((s) => s.appState)).toEqual([{}, PEERS]);
  });

  test("attaches a degraded session whose socket stayed open and pushes what it refused", () => {
    const [tab] = installTabs([sceneTab()]);
    const { session, binding, sock } = attached(tab!);
    session.degrade();
    binding.pending.push(elem("drawn", 2));
    binding.flushPendingLocal();
    const whileDegraded = idsOf(sock);
    sock.frame(snap([]));

    expect({ whileDegraded, state: tab!.doc?.state, after: idsOf(sock) }).toEqual({
      whileDegraded: [],
      state: "attached",
      after: [["drawn"]],
    });
  });

  /// This window claims x at version 5 with nonce 20, and the later snapshot
  /// holds x deleted at version 5 with `snapshotNonce`: what of x the scene a
  /// canvas binding after the ack replays holds.
  function replayedOnATie(snapshotNonce: number): { versionNonce: unknown; isDeleted: unknown } {
    const [tab] = installTabs([sceneTab()]);
    const { session, binding, sock } = attached(tab!, [elem("x", 4)]);
    binding.pending.push(elem("x", 5, { versionNonce: 20 }));
    binding.flushPendingLocal();
    sock.frame(snap([elem("x", 5, { versionNonce: snapshotNonce, isDeleted: true })]));
    sock.frame({ type: "push-ok", version: 1 });
    const x = rebind(session, binding).snapshots[0]?.elements.find((e) => e.id === "x");
    return { versionNonce: x?.versionNonce, isDeleted: x?.isDeleted };
  }

  test("on a tie of versions leaves the snapshot's element, whose nonce is the lower, in the scene a later bind replays", () => {
    expect(replayedOnATie(10)).toEqual({ versionNonce: 10, isDeleted: true });
  });

  test("on a tie of versions leaves the claim's element, whose nonce is the lower, in the scene a later bind replays", () => {
    expect(replayedOnATie(30)).toEqual({ versionNonce: 20, isDeleted: false });
  });
});

describe("the classic PUT during an outage", () => {
  test("a still-retrying socket outage sends nothing at all", async () => {
    vi.useFakeTimers();
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2" });
    const [tab] = installTabs([sceneTab()]);
    const { sock } = attached(tab);

    // Past the reconnect grace: degraded, socket down, redial still running.
    sock.drop();
    vi.advanceTimersByTime(600);
    lastSocket().drop();
    vi.advanceTimersByTime(1200);
    lastSocket().drop();
    expect(tab.doc?.state).toBe("degraded");
    expect(isDocSavePaused(tab)).toBe(true);

    tab.content = sceneBufferWith("drawn-during-outage");
    await saveTab(tab);
    await flushMicro();

    // Neither channel carried it: the push was dropped and the PUT is
    // suppressed because it would hit the same unreachable server.
    expect(write).not.toHaveBeenCalled();
  });

  test("a save held by the outage says nothing on the save line and marks nothing, and a close is refused with no question", async () => {
    // A document session's hold writes its reason and marks the tab
    // unsaved; a drawing's outage pause is the silent one it has been.
    vi.useFakeTimers();
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2" });
    const [tab] = installTabs([sceneTab()]);
    const { sock } = attached(tab);
    sock.drop();
    vi.advanceTimersByTime(600);
    lastSocket().drop();
    vi.advanceTimersByTime(1200);
    lastSocket().drop();
    expect({ state: tab.doc?.state, paused: isDocSavePaused(tab) }).toEqual({ state: "degraded", paused: true });

    tab.content = sceneBufferWith("drawn-during-outage");
    await saveTab(tab);
    await flushMicro();
    const held = { line: tab.saveError ?? null, mark: tab.unresolvedLiveSave === true, push: tab.unresolvedLivePush === true };
    await closeTab("pane-scene-test", tab.id);
    await flushMicro();

    expect({ writes: write.mock.calls.length, ...held, asked: confirmState.open, open: readTab(tab.id) !== undefined }).toEqual({
      writes: 0, line: null, mark: false, push: false, asked: false, open: true,
    });
  });

  test("a degraded session whose socket is up PUTs the element", async () => {
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2" });
    const [tab] = installTabs([sceneTab()]);
    const { session } = attached(tab);
    session.degrade();
    expect(isDocSavePaused(tab)).toBe(false);

    tab.content = sceneBufferWith("drawn-during-outage");
    await saveTab(tab);
    await flushMicro();

    expect(write).toHaveBeenCalledTimes(1);
    expect(String(write.mock.calls[0]![1])).toContain("drawn-during-outage");
  });
});

describe("a drawing's save line when its live session confirms the scene written", () => {
  test("a classic save's failure on the line stays: only a document tab's goes with the unsaved mark", () => {
    const [tab] = installTabs([sceneTab({ unresolvedLiveSave: true, saveError: "the save request failed (Failed to fetch)" })]);
    const { sock } = attached(tab!);
    sock.frame({ type: "flush", dirty: false, mtime_ns: "2000000000" });
    expect({ mark: tab!.unresolvedLiveSave === true, line: tab!.saveError ?? null }).toEqual({
      mark: false, line: "the save request failed (Failed to fetch)",
    });
  });
});

describe("a drawing the layout closed while Hybrid Nav's draft still shows it", () => {
  /// A board with a stroke it has not saved and no session; Hybrid Nav up;
  /// then the layout lets go of the tab and the draft keeps it, so its
  /// canvas could still be mounted.
  function closedUnderTheDraft(): FileTab {
    const pane = resetLayout([sceneTab({ content: sceneBufferWith("discarded") })]);
    const tab = pane.tabs[0] as FileTab;
    enterPaneMode();
    pane.tabs.splice(0, 1);
    const shown = (activeLayout().nodes[pane.id] as LeafNode).tabs[0];
    expect({ held: readTab(tab.id) ?? null, shown: shown === tab }).toEqual({ held: null, shown: true });
    return tab;
  }

  test("does not qualify for a session", () => {
    expect(isSceneSyncEligible(closedUnderTheDraft())).toBe(false);
  });

  test("is given none when one is asked for, and nothing dials", () => {
    const tab = closedUnderTheDraft();

    expect({ session: acquireSceneSession(tab), dialed: sockets.length }).toEqual({ session: null, dialed: 0 });
  });
});

// A drawing whose board leaves for Source releases its session at once, and
// a stroke the board's last flush pushed can still be on the wire. Its answer
// comes on that push's socket, so the socket stays, detached from the tab,
// until the answer and the flush that writes it, within a bound. The tab's
// save waits on the answer meanwhile, with nothing on its save line: a
// classic write while the push may still land after it would be undone by
// it. The answer stamps the tab with the version and the file time the
// write must name, over what the release left only, and only where no other
// writer's frame came on the socket, whose change the buffer lacks.
describe("a drawing released at once with its push on the wire", () => {
  /// An attached board whose stroke is on the wire as its tab leaves for
  /// Source.
  function releasedWithPush() {
    const [tab] = installTabs([sceneTab()]);
    const { session, binding, sock } = attached(tab!, [elem("e1")]);
    binding.pending.push(elem("stroke"));
    binding.flushPendingLocal();
    expect(sock.frames("push")).toHaveLength(1);
    releaseSceneSession(tab!.id, { immediate: true, untilAnswered: true });
    return { tab: tab!, session, sock };
  }

  const state = (tab: FileTab, sock: FakeSocket) => ({
    closed: sock.closedByClient, held: tab.unresolvedLivePush === true, line: tab.saveError ?? null,
    version: tab.authorityVersion ?? null, mtimeNs: tab.savedMtimeNs ?? null,
  });

  test("the tab is let go at once, its save waits with nothing said, and the push's answer and flush end the wait and name the push's version and the file's time", () => {
    const { tab, sock } = releasedWithPush();
    const released = { session: sceneSessionFor(tab.id) ?? null, attached: isDocAttached(tab), paused: isDocSavePaused(tab),
      ...state(tab, sock) };
    sock.frame({ type: "push-ok", version: 1, changed: true });
    const answered = state(tab, sock);
    sock.frame({ type: "flush", dirty: false, mtime_ns: "2000000000" });

    expect({ released, answered, written: state(tab, sock) }).toEqual({
      released: { session: null, attached: false, paused: true, closed: false, held: true, line: null, version: 0, mtimeNs: MTIME },
      answered: { closed: false, held: true, line: null, version: 1, mtimeNs: MTIME },
      written: { closed: true, held: false, line: null, version: 1, mtimeNs: "2000000000" },
    });
  });

  test("with no answer within the bound, the socket goes and the push stays in doubt, as at a release with no wait", () => {
    vi.useFakeTimers();
    const { tab, sock } = releasedWithPush();
    vi.advanceTimersByTime(SCENE_RELEASE_ANSWER_MS);

    expect(state(tab, sock)).toEqual({
      closed: true, held: true, line: UNRESOLVED_LIVE_PUSH_REASON, version: 0, mtimeNs: MTIME,
    });
  });

  test("another writer's change heard before the answer: the wait ends at the answer, and the tab names nothing of it", () => {
    const { tab, sock } = releasedWithPush();
    sock.frame({ type: "update", version: 1, elements: [elem("peer")] });
    sock.frame({ type: "push-ok", version: 2, changed: true });
    sock.frame({ type: "flush", dirty: false, mtime_ns: "2000000000" });

    expect(state(tab, sock)).toEqual({ closed: true, held: false, line: null, version: 0, mtimeNs: MTIME });
  });

  // Another writer's change handed to the board before it left, which the
  // server has not written, may not be in the buffer the board left with: the
  // board puts a handed change there at its next render only. The answer and
  // the flush stamp nothing then, so the save names what the tab had and is
  // asked; with nothing handed they stamp the tab.
  test.each([
    ["another writer's change handed to the board", true, { closed: true, held: false, line: null, version: 1, mtimeNs: MTIME }],
    ["nothing handed", false, { closed: true, held: false, line: null, version: 1, mtimeNs: "2000000000" }],
  ])("%s before it leaves with its push on the wire: the answer and the flush stamp the tab only where nothing was handed", (_name, handed, expected) => {
    const [tab] = installTabs([sceneTab()]);
    const { binding, sock } = attached(tab!, [elem("e1")]);
    binding.pending.push(elem("stroke"));
    binding.flushPendingLocal();
    if (handed) sock.frame({ type: "update", version: 1, elements: [elem("peer")] });
    releaseSceneSession(tab!.id, { immediate: true, untilAnswered: true });
    sock.frame({ type: "push-ok", version: handed ? 2 : 1, changed: true });
    sock.frame({ type: "flush", dirty: false, mtime_ns: "2000000000" });

    expect(state(tab!, sock)).toEqual(expected);
  });

  test("a refusal of the push answers it: the wait ends, and the tab names nothing of it", () => {
    const { tab, sock } = releasedWithPush();
    sock.frame({ type: "error", reason: "moving", message: "the session is moving" });

    expect(state(tab, sock)).toEqual({ closed: true, held: false, line: null, version: 0, mtimeNs: MTIME });
  });

  // A session the tab takes meanwhile, back on its board, judges the push at
  // its first snapshot, and the wait's end touches nothing of the tab.
  test("a session the tab takes during the wait: the answer on the released socket names nothing on the tab, and the new session's snapshot ends the hold", () => {
    const { tab, sock } = releasedWithPush();
    const next = acquireSceneSession(tab)!;
    const nextSock = lastSocket();
    sock.frame({ type: "push-ok", version: 1, changed: true });
    sock.frame({ type: "flush", dirty: false, mtime_ns: "2000000000" });
    const answered = state(tab, sock);
    nextSock.open();
    nextSock.frame(snap([elem("e1"), elem("stroke")], { mtime_ns: "3000000000" }));

    expect({ answered, snapshot: state(tab, nextSock), same: next === sceneSessionFor(tab.id) }).toEqual({
      answered: { closed: true, held: true, line: null, version: 0, mtimeNs: MTIME },
      snapshot: { closed: false, held: false, line: null, version: 0, mtimeNs: "3000000000" },
      same: true,
    });
  });

  /// A load of the tab's file inside the wait, as a Reload in Source makes:
  /// the files route serves the session's scene, at `version`, with the time
  /// of the file as `mtimeNs` names it.
  async function loadedInWait(tab: FileTab, version: number, mtimeNs: string) {
    vi.spyOn(api, "readStream").mockResolvedValue({ path: tab.path, content: SCENE_BUFFER, mtime: 1, mtime_ns: mtimeNs,
      authority_version: version, writable: true } as Awaited<ReturnType<typeof api.readStream>>);
    await reloadTabFromDisk(tab.id);
  }

  // A load inside the wait gives the tab another base, of which the push
  // says nothing: here the session's scene past another writer's change
  // applied after the push, read before the push's answer came on its
  // socket. The answer names nothing over that base: the version the release
  // left is the only one it moves.
  test("a load that gives the tab another base before the push's answer: the answer names nothing on the tab", async () => {
    const { tab, sock } = releasedWithPush();
    await loadedInWait(tab, 2, MTIME);
    const loaded = state(tab, sock);
    sock.frame({ type: "push-ok", version: 1, changed: true });
    const answered = state(tab, sock);
    sock.frame({ type: "update", version: 2, elements: [elem("peer")] });
    sock.frame({ type: "flush", dirty: false, mtime_ns: "2000000000" });

    expect({ loaded, answered, flushed: state(tab, sock) }).toEqual({
      loaded: { closed: false, held: false, line: null, version: 2, mtimeNs: MTIME },
      answered: { closed: true, held: false, line: null, version: 2, mtimeNs: MTIME },
      flushed: { closed: true, held: false, line: null, version: 2, mtimeNs: MTIME },
    });
  });

  // With no answer within the bound, a push in doubt holds only the base the
  // release left: a tab that took another meanwhile is not held for it.
  test("a load that gives the tab another base, and no answer within the bound: nothing holds the tab's save", async () => {
    vi.useFakeTimers();
    const { tab, sock } = releasedWithPush();
    await loadedInWait(tab, 2, "3000000000");
    vi.advanceTimersByTime(SCENE_RELEASE_ANSWER_MS);

    expect(state(tab, sock)).toEqual({ closed: true, held: false, line: null, version: 2, mtimeNs: "3000000000" });
  });

  // A guard: a release at once that does not wait, as a tab's close, closes
  // the socket and leaves the push in doubt as before.
  test("a release at once without the wait closes the socket and leaves the push in doubt", () => {
    const [tab] = installTabs([sceneTab()]);
    const { binding, sock } = attached(tab!, [elem("e1")]);
    binding.pending.push(elem("stroke"));
    binding.flushPendingLocal();
    releaseSceneSession(tab!.id, { immediate: true });

    expect(state(tab!, sock)).toEqual({ closed: true, held: true, line: UNRESOLVED_LIVE_PUSH_REASON, version: 0, mtimeNs: MTIME });
  });
});

// A board whose push the server acked before it left for Source, with the
// flush that writes it still to come, would leave the tab naming the file's
// time from before that flush, which a save from Source names and the server
// meets as another program's change. Where the buffer holds what that flush
// writes, a board adopted the session's scene and made each change the server
// has not written, the release keeps that socket for the flush, within the
// same bound and under the same guards as for a push on the wire, and the
// flush's file time is stamped on the tab.
describe("a drawing released at once with its push acked and the flush that writes it to come", () => {
  /// An attached board whose stroke the server acked and has not written as
  /// its tab leaves for Source.
  function releasedBeforeFlush() {
    const [tab] = installTabs([sceneTab()]);
    const { binding, sock } = attached(tab!, [elem("e1")]);
    binding.pending.push(elem("stroke"));
    binding.flushPendingLocal();
    sock.frame({ type: "push-ok", version: 1, changed: true });
    releaseSceneSession(tab!.id, { immediate: true, untilAnswered: true });
    return { tab: tab!, sock };
  }

  const state = (tab: FileTab, sock: FakeSocket) => ({
    closed: sock.closedByClient, held: tab.unresolvedLivePush === true, line: tab.saveError ?? null,
    version: tab.authorityVersion ?? null, mtimeNs: tab.savedMtimeNs ?? null,
  });

  test("the socket stays for the flush, the tab's save waits with nothing said, and the flush names the file's time", () => {
    const { tab, sock } = releasedBeforeFlush();
    const released = { session: sceneSessionFor(tab.id) ?? null, attached: isDocAttached(tab), paused: isDocSavePaused(tab),
      ...state(tab, sock) };
    sock.frame({ type: "flush", dirty: false, mtime_ns: "2000000000" });

    expect({ released, written: state(tab, sock) }).toEqual({
      released: { session: null, attached: false, paused: true, closed: false, held: true, line: null, version: 1, mtimeNs: MTIME },
      written: { closed: true, held: false, line: null, version: 1, mtimeNs: "2000000000" },
    });
  });

  test("with no flush within the bound, the socket goes and the save is let go naming the time the tab had", () => {
    vi.useFakeTimers();
    const { tab, sock } = releasedBeforeFlush();
    vi.advanceTimersByTime(SCENE_RELEASE_ANSWER_MS);

    expect(state(tab, sock)).toEqual({ closed: true, held: false, line: null, version: 1, mtimeNs: MTIME });
  });

  test("another writer's change heard before the flush: the flush names nothing on the tab", () => {
    const { tab, sock } = releasedBeforeFlush();
    sock.frame({ type: "update", version: 2, elements: [elem("peer")] });
    sock.frame({ type: "flush", dirty: false, mtime_ns: "2000000000" });

    expect(state(tab, sock)).toEqual({ closed: true, held: false, line: null, version: 1, mtimeNs: MTIME });
  });

  // Guards: a session whose server has written everything it took lets the
  // socket go at once, and so does one whose tab's buffer may lack what the
  // flush writes: no board adopted its scene, or the board was handed a
  // change the server has not written, which it mirrors into the buffer only
  // at the library's next render.
  test("a session whose server has written everything lets the socket go at once", () => {
    const [tab] = installTabs([sceneTab()]);
    const { binding, sock } = attached(tab!, [elem("e1")]);
    binding.pending.push(elem("stroke"));
    binding.flushPendingLocal();
    sock.frame({ type: "push-ok", version: 1, changed: true });
    sock.frame({ type: "flush", dirty: false, mtime_ns: "2000000000" });
    releaseSceneSession(tab!.id, { immediate: true, untilAnswered: true });

    expect(state(tab!, sock)).toEqual({ closed: true, held: false, line: null, version: 1, mtimeNs: "2000000000" });
  });

  test("a session no board adopted, its server holding another writer's change unwritten, lets the socket go at once", () => {
    const [tab] = installTabs([sceneTab()]);
    expect(acquireSceneSession(tab!)).not.toBeNull();
    const sock = lastSocket();
    sock.open();
    sock.frame(snap([elem("peer")], { dirty: true }));
    releaseSceneSession(tab!.id, { immediate: true, untilAnswered: true });

    expect(state(tab!, sock)).toEqual({ closed: true, held: false, line: null, version: 0, mtimeNs: MTIME });
  });

  // A session offers its tab's appState claim at its snapshot, board or not:
  // here one a board picked before its session's first snapshot, handed on
  // when that session was released at once. Its ack leaves the server dirty
  // with nothing handed, and no board adopted the scene the flush writes.
  test("a session no board adopted, whose ack of a claim handed on from the tab's last session left its server dirty, lets the socket go at once", () => {
    const [tab] = installTabs([sceneTab()]);
    const first = acquireSceneSession(tab!)!;
    const binding = new FakeBinding();
    binding.session = first;
    first.bindCanvas(binding);
    binding.pendingAppState = { viewBackgroundColor: "#123456" };
    binding.flushPendingLocal();
    releaseSceneSession(tab!.id, { immediate: true });
    expect(acquireSceneSession(tab!)).not.toBeNull();
    const sock = lastSocket();
    sock.open();
    sock.frame(snap([elem("e1")]));
    const offered = sock.frames("push").map((push) => (push.appState as WireAppState | undefined)?.viewBackgroundColor ?? null);
    sock.frame({ type: "push-ok", version: 1, changed: true });
    releaseSceneSession(tab!.id, { immediate: true, untilAnswered: true });

    expect({ offered, ...state(tab!, sock) }).toEqual({
      offered: ["#123456"], closed: true, held: false, line: null, version: 1, mtimeNs: MTIME,
    });
  });

  test("a stroke acked, then another writer's change the server has not written: the socket goes at once", () => {
    const [tab] = installTabs([sceneTab()]);
    const { binding, sock } = attached(tab!, [elem("e1")]);
    binding.pending.push(elem("stroke"));
    binding.flushPendingLocal();
    sock.frame({ type: "push-ok", version: 1, changed: true });
    sock.frame({ type: "update", version: 2, elements: [elem("peer")] });
    releaseSceneSession(tab!.id, { immediate: true, untilAnswered: true });

    expect(state(tab!, sock)).toEqual({ closed: true, held: false, line: null, version: 2, mtimeNs: MTIME });
  });

  // A flush ends it: what the server took before that flush is written, and
  // the board mirrored it long before.
  test("another writer's change the server wrote, then a stroke acked: the socket stays for the stroke's flush", () => {
    const [tab] = installTabs([sceneTab()]);
    const { binding, sock } = attached(tab!, [elem("e1")]);
    sock.frame({ type: "update", version: 1, elements: [elem("peer")] });
    sock.frame({ type: "flush", dirty: false, mtime_ns: "1500000000" });
    binding.pending.push(elem("stroke"));
    binding.flushPendingLocal();
    sock.frame({ type: "push-ok", version: 2, changed: true });
    releaseSceneSession(tab!.id, { immediate: true, untilAnswered: true });
    const released = state(tab!, sock);
    sock.frame({ type: "flush", dirty: false, mtime_ns: "2000000000" });

    expect({ released, written: state(tab!, sock) }).toEqual({
      released: { closed: false, held: true, line: null, version: 2, mtimeNs: "1500000000" },
      written: { closed: true, held: false, line: null, version: 2, mtimeNs: "2000000000" },
    });
  });
});

// A push the page lost with its socket is in doubt until the next socket's
// first snapshot, which says what the authority holds: from there the push
// has a known outcome, and the board offers again what the snapshot lacks.
// The save line then says what is still unconfirmed while the tab's unsaved
// mark stands, the server's write of the scene, and no longer that a push
// has not been confirmed. The write ends both.
describe("the save line once a push left in doubt is settled", () => {
  test("a new socket's first snapshot ends the line that the previous push has not been confirmed, and the flush after the push it offers again ends the mark", async () => {
    vi.useFakeTimers();
    const [tab] = installTabs([sceneTab()]);
    const { sock, binding } = attached(tab!);
    binding.pending.push(elem("stroke", 2));
    binding.flushPendingLocal();
    tab!.content = sceneBufferWith("stroke");
    sock.drop();
    const lost = { line: tab!.saveError ?? null, inDoubt: tab!.unresolvedLivePush === true };
    await vi.advanceTimersByTimeAsync(600);
    const back = lastSocket();
    back.open();
    back.frame(snap([]));
    const settled = { line: tab!.saveError ?? null, inDoubt: tab!.unresolvedLivePush === true,
      offered: back.frames("push").length, dirty: isDirty(tab!) };
    back.frame({ type: "push-ok", version: 1, changed: true });
    back.frame({ type: "flush", dirty: false, mtime_ns: "9000000000" });

    expect({ lost, settled, written: { line: tab!.saveError ?? null, dirty: isDirty(tab!) } }).toEqual({
      lost: { line: UNRESOLVED_LIVE_PUSH_REASON, inDoubt: true },
      settled: { line: DOC_SAVE_SENTENCES.waitingForDisk, inDoubt: false, offered: 1, dirty: true },
      written: { line: null, dirty: false },
    });
  });
});
