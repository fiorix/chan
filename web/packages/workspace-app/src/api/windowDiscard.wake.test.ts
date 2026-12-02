// @vitest-environment jsdom

// Library-discarded window wake and transport-replacement redial guards:
// once `window_discarded` arrives (even if a failed close later clears local
// `sessionDiscarded`), the watcher `/ws`, root push watches, DocSession, and
// SceneSession never probe, reconnect, or redial as a live window.
// Deliberately does NOT import `state/windowReload.ts` so the latch works
// whenever `store.svelte.ts` is loaded on its own.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import "./desktop";
import { sessionWindowId } from "./client";
import {
  openLocalColorWatch,
  openLocalThemeWatch,
  openWatch,
  setSocketFactory,
} from "./transport";
import { fileTab as harnessFileTab, resetLayout } from "../__tests__/tabs";
import { acquireDocSession, releaseDocSession, resetDocSyncForTests } from "../state/docSync.svelte";
import { acquireSceneSession, releaseSceneSession, resetSceneSyncForTests } from "../state/sceneSync.svelte";
import {
  __testResetSessionDiscarded,
  __testResetSessionWrites,
  isWindowDiscardedByLibrary,
  onWatchEvent,
  recoverFailedWindowClose,
  resumeWatcher,
  teardown,
} from "../state/store.svelte";
import { __resetWindowLifecycle } from "../state/windowLifecycle.svelte";
import { WAKE_GAP_MS, WAKE_PROBE_MS } from "../wakeGap";

class FakeSocket {
  static CONNECTING = 0;
  static OPEN = 1;
  static CLOSING = 2;
  static CLOSED = 3;

  url: string;
  readyState = FakeSocket.CONNECTING;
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
    this.readyState = FakeSocket.CLOSED;
  }

  open(): void {
    this.readyState = FakeSocket.OPEN;
    this.onopen?.();
  }

  frame(f: unknown): void {
    this.onmessage?.({ data: JSON.stringify(f) });
  }

  drop(): void {
    this.readyState = FakeSocket.CLOSED;
    this.onclose?.();
  }
}

const sockets: FakeSocket[] = [];
let visibility: DocumentVisibilityState = "visible";
const tauriListeners = new Map<string, Set<(e: { payload: unknown }) => void>>();
let nextSeq = 1;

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

function emitMobileTransportReplaced(): void {
  const payload = {
    phase: "ready",
    sequence: nextSeq++,
    replaced: true,
    affectsCurrentPage: true,
  };
  for (const fn of tauriListeners.get("mobile-recovery-state") ?? []) {
    fn({ payload });
  }
}

function setVisibility(next: DocumentVisibilityState): void {
  visibility = next;
  Object.defineProperty(document, "visibilityState", {
    configurable: true,
    get: () => visibility,
  });
  document.dispatchEvent(new Event("visibilitychange"));
}

function discardByLibraryAndFailClose(): void {
  onWatchEvent({
    type: "window_command",
    window_id: sessionWindowId(),
    command: "window_discarded",
  });
  // Simulate a racing failed close clearing local sessionDiscarded while
  // windowDiscardedByLibrary stays permanently latched.
  recoverFailedWindowClose("navigation failed");
  expect(isWindowDiscardedByLibrary()).toBe(true);
}

beforeEach(() => {
  vi.useFakeTimers();
  sockets.length = 0;
  visibility = "visible";
  Object.defineProperty(document, "visibilityState", {
    configurable: true,
    get: () => visibility,
  });
  vi.stubGlobal("WebSocket", FakeSocket as unknown as typeof WebSocket);
  setSocketFactory((url) => new FakeSocket(url) as unknown as WebSocket);
  installTauriEventStub();
  __resetWindowLifecycle();
  __testResetSessionDiscarded();
  __testResetSessionWrites();
  resetDocSyncForTests();
  resetSceneSyncForTests();
});

afterEach(() => {
  teardown();
  resetDocSyncForTests();
  resetSceneSyncForTests();
  __testResetSessionWrites();
  __testResetSessionDiscarded();
  __resetWindowLifecycle();
  setSocketFactory(null);
  delete (window as Window & { __TAURI__?: unknown }).__TAURI__;
  delete (window as Window & { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
  vi.unstubAllGlobals();
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe("library-discarded window never redials sockets on wake or recovery", () => {
  test("openWatch and resumeWatcher never ping, probe, or redial /ws after window_discarded", async () => {
    const statuses: string[] = [];
    const watch = openWatch(
      () => {},
      (status) => statuses.push(status),
      () => {},
      sessionWindowId(),
    );
    expect(sockets).toHaveLength(1);
    const first = sockets[0]!;
    first.open();
    first.sent.length = 0;
    statuses.length = 0;

    discardByLibraryAndFailClose();

    // Probe, persisted pageshow, online, and wall-clock wake gap must neither
    // ping nor force-reconnect the socket.
    watch.probe();
    const persisted = new Event("pageshow");
    Object.defineProperty(persisted, "persisted", { value: true });
    window.dispatchEvent(persisted);
    window.dispatchEvent(new Event("online"));
    vi.setSystemTime(Date.now() + WAKE_GAP_MS + 5_000);
    await vi.advanceTimersByTimeAsync(WAKE_PROBE_MS + 5_000);

    expect(first.sent).toHaveLength(0);
    expect(sockets).toHaveLength(1);

    // Dropping the socket after discard must not schedule a reconnect or dial.
    first.drop();
    await vi.advanceTimersByTimeAsync(10_000);
    expect(sockets).toHaveLength(1);
    expect(statuses).not.toContain("reconnecting");

    // Calling resumeWatcher() with no live watcher must not open a fresh /ws.
    watch.close();
    resumeWatcher();
    await vi.advanceTimersByTimeAsync(1_000);
    expect(sockets).toHaveLength(1);
  });

  test("root push watches never redial on mobile transport replacement, wake, or close after window_discarded", async () => {
    const disposeColor = openLocalColorWatch(() => {});
    const disposeTheme = openLocalThemeWatch(() => {});
    await Promise.resolve();
    expect(sockets).toHaveLength(2);
    const [colorWs, themeWs] = sockets;
    colorWs!.open();
    colorWs!.frame({ color: "#112233" });
    themeWs!.open();
    themeWs!.frame({ theme: "dark" });

    discardByLibraryAndFailClose();

    emitMobileTransportReplaced();
    expect(sockets).toHaveLength(2);

    colorWs!.drop();
    themeWs!.drop();
    setVisibility("hidden");
    setVisibility("visible");
    window.dispatchEvent(new Event("online"));
    await vi.advanceTimersByTimeAsync(10_000);

    expect(sockets).toHaveLength(2);
    disposeColor();
    disposeTheme();
  });

  test("DocSession never redials /api/doc/ws on mobile transport replacement, wake, or close after window_discarded", async () => {
    const tab = harnessFileTab({ id: "doc-1", path: "notes/discard.md", content: "hi", saved: "hi" });
    resetLayout([tab]);
    const session = acquireDocSession(tab);
    await Promise.resolve();
    expect(session).not.toBeNull();
    expect(sockets).toHaveLength(1);
    const first = sockets[0]!;
    first.open();
    first.frame({ type: "hello", client_id: 1, peer_count: 1 });
    first.frame({
      type: "snapshot",
      path: "notes/discard.md",
      version: 1,
      doc: "hi",
      dirty: false,
      mtime_ns: "1000000000",
      size: 2,
      conflicted: false,
      cursors: [],
    });

    discardByLibraryAndFailClose();

    emitMobileTransportReplaced();
    expect(sockets).toHaveLength(1);

    first.drop();
    setVisibility("hidden");
    setVisibility("visible");
    window.dispatchEvent(new Event("online"));
    await vi.advanceTimersByTimeAsync(10_000);

    expect(sockets).toHaveLength(1);
    releaseDocSession(tab.id, { immediate: true });
  });

  test("SceneSession never redials /api/scene/ws on mobile transport replacement, wake, or close after window_discarded", async () => {
    const emptyScene = JSON.stringify({ type: "excalidraw", version: 2, elements: [], appState: {}, files: {} });
    const tab = harnessFileTab({
      id: "scene-1",
      path: "boards/discard.excalidraw",
      content: emptyScene,
      saved: emptyScene,
    });
    resetLayout([tab]);
    const session = acquireSceneSession(tab);
    await Promise.resolve();
    expect(session).not.toBeNull();
    expect(sockets).toHaveLength(1);
    const first = sockets[0]!;
    first.open();
    first.frame({ type: "hello", client_id: 1, peer_count: 1 });
    first.frame({
      type: "snapshot",
      version: 1,
      elements: [],
      appState: {},
      files: {},
      mtime_ns: "1",
      size: emptyScene.length,
      conflicted: false,
      cursors: [],
    });

    discardByLibraryAndFailClose();

    emitMobileTransportReplaced();
    expect(sockets).toHaveLength(1);

    first.drop();
    setVisibility("hidden");
    setVisibility("visible");
    window.dispatchEvent(new Event("online"));
    await vi.advanceTimersByTimeAsync(10_000);

    expect(sockets).toHaveLength(1);
    releaseSceneSession(tab.id, { immediate: true });
  });
});
