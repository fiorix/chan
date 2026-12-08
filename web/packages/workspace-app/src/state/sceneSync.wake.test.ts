// @vitest-environment jsdom

// Bound-canvas tests for SceneSession narrow post-wake reconnection.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import "../api/desktop";
import { setSocketFactory } from "../api/transport";
import {
  acquireSceneSession,
  releaseSceneSession,
  resetSceneSyncForTests,
  type SceneCanvasBinding,
  type WireElement,
} from "./sceneSync.svelte";
import { fileTab, resetLayout } from "../__tests__/tabs";
import { WAKE_GAP_MS, WAKE_PROBE_MS } from "../wakeGap";

class FakeSocket {
  url: string;
  readyState = 0;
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

const SCENE_BUFFER = JSON.stringify({
  type: "excalidraw",
  version: 2,
  source: "test",
  elements: [],
  appState: {},
  files: {},
});

const sockets: FakeSocket[] = [];
let visibility: DocumentVisibilityState = "visible";
const tauriListeners = new Map<string, Set<(e: { payload: unknown }) => void>>();

function installTauriEventStub(): void {
  tauriListeners.clear();
  Object.defineProperty(window, "__TAURI__", {
    configurable: true,
    value: {
      event: {
        listen: async (event: string, handler: (e: { payload: unknown }) => void) => {
          let set = tauriListeners.get(event);
          if (!set) {
            set = new Set();
            tauriListeners.set(event, set);
          }
          set.add(handler);
          return () => {
            set?.delete(handler);
          };
        },
      },
    },
  });
}

function emitTauriEvent(event: string, payload: unknown): void {
  for (const handler of tauriListeners.get(event) ?? []) {
    handler({ payload });
  }
}

function setVisibility(state: DocumentVisibilityState): void {
  visibility = state;
  Object.defineProperty(document, "visibilityState", {
    configurable: true,
    get: () => visibility,
  });
  document.dispatchEvent(new Event("visibilitychange"));
}

function dispatchPersistedPageshow(): void {
  const ev = new Event("pageshow") as Event & { persisted: boolean };
  Object.defineProperty(ev, "persisted", { value: true });
  window.dispatchEvent(ev);
}

function elem(id: string, version = 1): WireElement {
  return { id, type: "rectangle", version, versionNonce: 1, isDeleted: false };
}

function openAttachedBoundScene(path = "board.excalidraw") {
  const tab = fileTab({
    id: `scene-${path}`,
    path,
    fileKind: "text",
    content: SCENE_BUFFER,
    saved: SCENE_BUFFER,
    savedMtimeNs: "1000000000",
    mode: "canvas",
  });
  const session = acquireSceneSession(tab)!;
  const pending: WireElement[] = [];
  const binding: SceneCanvasBinding = {
    applySnapshot: (elements) => {
      // Remove any pending elements that the authority snapshot already holds
      // at the same or newer version (mirrors ExcalidrawCanvas reconciliation).
      for (const el of elements) {
        const idx = pending.findIndex((p) => p.id === el.id && (p.version ?? 0) <= (el.version ?? 0));
        if (idx >= 0) pending.splice(idx, 1);
      }
    },
    applyUpdate: () => {},
    collaboratorsChanged: () => {},
    hasPendingLocal: () => pending.length > 0,
    forgetBroadcast: (elements) => {
      for (const el of elements) {
        if (!pending.some((p) => p.id === el.id)) pending.push(el);
      }
    },
    flushPendingLocal: () => {
      if (pending.length === 0) return;
      if (session.pushScene([...pending])) pending.length = 0;
    },
    replaceScene: () => {
      pending.length = 0;
    },
  };
  session.bindCanvas(binding);
  const s0 = sockets.at(-1)!;
  s0.open();
  s0.frame({ type: "hello" });
  s0.frame({
    type: "snapshot",
    version: 1,
    elements: [],
    appState: {},
    files: {},
    mtime_ns: "1",
    size: SCENE_BUFFER.length,
    conflicted: false,
    cursors: [],
  });
  return { tab, session, s0, pending, binding };
}

beforeEach(() => {
  vi.useFakeTimers();
  sockets.length = 0;
  visibility = "visible";
  Object.defineProperty(document, "visibilityState", {
    configurable: true,
    get: () => visibility,
  });
  installTauriEventStub();
  setSocketFactory((url) => new FakeSocket(url) as unknown as WebSocket);
  resetLayout();
  resetSceneSyncForTests();
});

afterEach(() => {
  resetSceneSyncForTests();
  setSocketFactory(null);
  delete (window as unknown as { __TAURI__?: unknown }).__TAURI__;
  tauriListeners.clear();
  vi.useRealTimers();
});

describe("sceneSync narrow post-wake reconnection", () => {
  test("generic wake signals never close an OPEN, CONNECTING, or pre-snapshot scene socket", () => {
    const { tab, s0 } = openAttachedBoundScene("open.excalidraw");
    expect(sockets).toHaveLength(1);

    setVisibility("hidden");
    vi.setSystemTime(Date.now() + WAKE_GAP_MS + 4_000);
    setVisibility("visible");
    dispatchPersistedPageshow();
    window.dispatchEvent(new Event("online"));
    vi.advanceTimersByTime(WAKE_PROBE_MS);

    expect(s0.closedByClient).toBe(false);
    expect(sockets).toHaveLength(1);
    releaseSceneSession(tab.id);

    // CONNECTING and pre-snapshot sockets stay open too.
    sockets.length = 0;
    const tab2 = fileTab({
      id: "scene-connecting",
      path: "connecting.excalidraw",
      fileKind: "text",
      content: SCENE_BUFFER,
      saved: SCENE_BUFFER,
      mode: "canvas",
    });
    acquireSceneSession(tab2);
    const sConn = sockets[0]!;
    setVisibility("hidden");
    setVisibility("visible");
    expect(sConn.closedByClient).toBe(false);
    expect(sockets).toHaveLength(1);
    sConn.open();
    sConn.frame({ type: "hello" });
    window.dispatchEvent(new Event("online"));
    expect(sConn.closedByClient).toBe(false);
    expect(sockets).toHaveLength(1);
    releaseSceneSession(tab2.id);
  });

  test("generic wake expedites backoff once across a burst and replays local strokes after the replacement snapshot", () => {
    const { tab, s0, pending, binding } = openAttachedBoundScene("backoff.excalidraw");
    s0.drop();
    pending.push(elem("stroke-1", 2));
    binding.flushPendingLocal();
    expect(sockets).toHaveLength(1);

    setVisibility("hidden");
    vi.setSystemTime(Date.now() + WAKE_GAP_MS + 4_000);
    setVisibility("visible");
    dispatchPersistedPageshow();
    window.dispatchEvent(new Event("online"));
    vi.advanceTimersByTime(WAKE_PROBE_MS);

    expect(sockets).toHaveLength(2);
    const s1 = sockets[1]!;
    expect(s1.closedByClient).toBe(false);
    s1.open();
    s1.frame({ type: "hello" });
    expect(s1.frames("push")).toHaveLength(0);
    s1.frame({
      type: "snapshot",
      version: 1,
      elements: [],
      appState: {},
      files: {},
      mtime_ns: "1",
      size: SCENE_BUFFER.length,
      conflicted: false,
      cursors: [],
    });
    expect(s1.frames("push")).toHaveLength(1);
    releaseSceneSession(tab.id);
  });

  test("mobile-recovery-state ready redials an OPEN scene socket once only when replaced and affectsCurrentPage are true", () => {
    const { tab, s0 } = openAttachedBoundScene("mobile.excalidraw");

    emitTauriEvent("mobile-recovery-state", { phase: "ready" });
    emitTauriEvent("mobile-recovery-state", { phase: "ready", replaced: true, affectsCurrentPage: false });
    emitTauriEvent("mobile-recovery-state", { phase: "ready", replaced: false, affectsCurrentPage: true });
    expect(s0.closedByClient).toBe(false);
    expect(sockets).toHaveLength(1);

    emitTauriEvent("mobile-recovery-state", { phase: "ready", replaced: true, affectsCurrentPage: true });
    expect(s0.closedByClient).toBe(true);
    expect(sockets).toHaveLength(2);

    // Must not cancel the replacement while CONNECTING or waiting for its snapshot.
    const s1 = sockets[1]!;
    emitTauriEvent("mobile-recovery-state", { phase: "ready", replaced: true, affectsCurrentPage: true });
    expect(s1.closedByClient).toBe(false);
    expect(sockets).toHaveLength(2);
    releaseSceneSession(tab.id);
  });

  test("mobile replaced event never closes a scene socket with an unacknowledged stroke; push-ok settles on one socket", () => {
    const { tab, session, s0 } = openAttachedBoundScene("mobile-inflight-ack.excalidraw");
    expect(session.pushScene([elem("stroke-1", 2)])).toBe(true);
    expect(s0.frames("push")).toHaveLength(1);

    emitTauriEvent("mobile-recovery-state", { phase: "ready", sequence: 20, replaced: true, affectsCurrentPage: true });
    vi.advanceTimersByTime(120_000);
    emitTauriEvent("mobile-recovery-state", { phase: "ready", sequence: 21, replaced: true, affectsCurrentPage: true });
    expect(s0.closedByClient, "must never close scene socket while an unacknowledged stroke is in flight").toBe(false);
    expect(sockets).toHaveLength(1);

    s0.frame({ type: "push-ok", version: 2, changed: true });
    expect(s0.closedByClient).toBe(false);
    expect(sockets).toHaveLength(1);
    releaseSceneSession(tab.id);
  });

  test("mobile replaced event lets a scene socket with unacknowledged and queued strokes take its own close and re-offer only unaccepted strokes", () => {
    const { tab, session, s0, pending } = openAttachedBoundScene("mobile-inflight-close.excalidraw");
    const s1Elem = elem("stroke-1", 2);
    const s2Elem = elem("stroke-2", 3);
    expect(session.pushScene([s1Elem])).toBe(true);
    expect(session.pushScene([s2Elem])).toBe(true);
    expect(s0.frames("push")).toHaveLength(1);

    emitTauriEvent("mobile-recovery-state", { phase: "ready", sequence: 22, replaced: true, affectsCurrentPage: true });
    vi.advanceTimersByTime(30_000);
    expect(s0.closedByClient).toBe(false);
    expect(sockets).toHaveLength(1);

    // Only the socket's own close triggers ordinary drop recovery and releases unaccepted claims immediately.
    s0.drop();
    expect(pending.map((e) => e.id)).toEqual(["stroke-1", "stroke-2"]);
    vi.advanceTimersByTime(500);
    expect(sockets).toHaveLength(2);
    const s1 = sockets[1]!;
    s1.open();
    s1.frame({ type: "hello" });
    // Authority accepted stroke-1 before the drop, did not receive queued stroke-2.
    s1.frame({
      type: "snapshot",
      version: 2,
      elements: [s1Elem],
      appState: {},
      files: {},
      mtime_ns: "2",
      size: SCENE_BUFFER.length,
      conflicted: false,
      cursors: [],
    });

    // Only unaccepted stroke-2 is re-offered; accepted stroke-1 is not doubled.
    const pushes = s1.frames("push");
    expect(pushes).toHaveLength(1);
    expect((pushes[0]!.elements as WireElement[]).map((e) => e.id)).toEqual(["stroke-2"]);
    releaseSceneSession(tab.id);
  });

  test("mobile replaced event does not close an open scene socket carrying unbound unresolved claims", () => {
    const { tab, session, s0, binding } = openAttachedBoundScene("mobile-unbound-unresolved.excalidraw");
    expect(session.pushScene([elem("stroke-u", 2)])).toBe(true);
    expect(s0.frames("push")).toHaveLength(1);

    // Unbind canvas before drop so releaseUnaccepted parks stroke-u in unboundClaims.
    session.unbindCanvas(binding);
    s0.drop();
    vi.advanceTimersByTime(500);
    expect(sockets).toHaveLength(2);
    const s1 = sockets[1]!;
    s1.open();
    s1.frame({ type: "hello" });
    s1.frame({
      type: "snapshot",
      version: 1,
      elements: [],
      appState: {},
      files: {},
      mtime_ns: "1",
      size: SCENE_BUFFER.length,
      conflicted: false,
      cursors: [],
    });

    // s1 is OPEN and has its snapshot with pushInFlight=false, unacked=null,
    // queued=null, but pushOutcomeUnresolved=true from unboundClaims.
    emitTauriEvent("mobile-recovery-state", { phase: "ready", sequence: 30, replaced: true, affectsCurrentPage: true });
    expect(s1.closedByClient).toBe(false);
    expect(sockets).toHaveLength(2);
    releaseSceneSession(tab.id);
  });
});
