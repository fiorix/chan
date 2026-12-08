// @vitest-environment jsdom

// Library-discarded window wake and transport-replacement guards:
// - window-owned sockets (`/ws` watcher and root color/theme watches) never
//   probe, reconnect, or redial as a live window after `window_discarded`
//   (even if a failed close later clears local `sessionDiscarded`).
// - file-content channels (`DocSession` and `SceneSession`) stay out of the
//   window discard latch so edits typed while a doc or scene socket is down
//   still push to the server once the socket comes back.
// Deliberately does NOT import `state/windowReload.ts` so the latch works
// whenever `store.svelte.ts` is loaded on its own.

import { EditorState } from "@codemirror/state";
import { EditorView } from "@codemirror/view";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import "./desktop";
import { api, ApiError, sessionWindowId } from "./client";
import {
  openLocalColorWatch,
  openLocalThemeWatch,
  openWatch,
  setSocketFactory,
} from "./transport";
import { fileTab as harnessFileTab, resetLayout } from "../__tests__/tabs";
import {
  acquireDocSession,
  releaseDocSession,
  resetDocSyncForTests,
  type DocSession,
} from "../state/docSync.svelte";
import {
  acquireSceneSession,
  releaseSceneSession,
  resetSceneSyncForTests,
  type SceneCanvasBinding,
  type WireElement,
} from "../state/sceneSync.svelte";
import {
  __testResetSessionDiscarded,
  __testResetSessionWrites,
  isWindowDiscardedByLibrary,
  onWatchEvent,
  recoverFailedWindowClose,
  resumeWatcher,
  scheduleSessionSave,
  teardown,
} from "../state/store.svelte";
import type { FileTab } from "../state/tabs.svelte";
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

  frames(type?: string): Record<string, unknown>[] {
    const all = this.sent.map((s) => JSON.parse(s) as Record<string, unknown>);
    return type === undefined ? all : all.filter((f) => f.type === type);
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

async function discardByLibraryAndFailClose(source: "frame" | "PUT"): Promise<void> {
  if (source === "frame") {
    onWatchEvent({
      type: "window_command",
      window_id: sessionWindowId(),
      command: "window_discarded",
    });
  } else {
    resetLayout([harnessFileTab()]);
    vi.spyOn(api, "putSession").mockRejectedValue(new ApiError(410, "window was discarded", { code: "window_discarded" }));
    scheduleSessionSave();
    await vi.advanceTimersByTimeAsync(750);
    expect(api.putSession).toHaveBeenCalledOnce();
  }
  // Simulate a racing failed close clearing local sessionDiscarded while
  // windowDiscardedByLibrary stays permanently latched.
  recoverFailedWindowClose("navigation failed");
  expect(isWindowDiscardedByLibrary()).toBe(true);
}

function mountEditor(tab: FileTab, session: DocSession) {
  const target = document.createElement("div");
  document.body.append(target);
  const view = new EditorView({
    state: EditorState.create({
      doc: tab.content,
      extensions: [
        session.extension(),
        EditorView.updateListener.of((u) => {
          if (u.docChanged) tab.content = u.state.doc.toString();
        }),
      ],
    }),
    parent: target,
  });
  return {
    view,
    cleanup() {
      view.destroy();
      target.remove();
    },
  };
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

describe("library-discarded window socket guards vs file-content sync", () => {
  test.each(["frame", "PUT"] as const)("openWatch and resumeWatcher never ping, probe, or redial /ws after a discarded-window %s", async (source) => {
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

    await discardByLibraryAndFailClose(source);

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

  test.each(["frame", "PUT"] as const)("root push watches never redial on mobile transport replacement, wake, or close after a discarded-window %s", async (source) => {
    const disposeColor = openLocalColorWatch(() => {});
    const disposeTheme = openLocalThemeWatch(() => {});
    await Promise.resolve();
    expect(sockets).toHaveLength(2);
    const [colorWs, themeWs] = sockets;
    colorWs!.open();
    colorWs!.frame({ color: "#112233" });
    themeWs!.open();
    themeWs!.frame({ theme: "dark" });

    await discardByLibraryAndFailClose(source);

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

  test("DocSession stays out of the window discard latch: an edit typed while down is pushed once when the socket comes back", async () => {
    const tab = harnessFileTab({
      id: "doc-1",
      path: "notes/discard.md",
      content: "hello",
      saved: "hello",
    });
    resetLayout([tab]);
    const session = acquireDocSession(tab)!;
    const ed = mountEditor(tab, session);
    try {
      await Promise.resolve();
      expect(sockets).toHaveLength(1);
      const first = sockets[0]!;
      first.open();
      first.frame({ type: "hello", client_id: 1, peer_count: 1 });
      first.frame({
        type: "snapshot",
        path: "notes/discard.md",
        version: 1,
        doc: "hello",
        dirty: false,
        mtime_ns: "1000000000",
        size: 5,
        conflicted: false,
        cursors: [],
      });

      // Socket drops; user types while down; window_discarded arrives before redial.
      first.drop();
      ed.view.dispatch({ changes: { from: 5, insert: "!" } });
      expect(ed.view.state.doc.toString()).toBe("hello!");

      await discardByLibraryAndFailClose("frame");

      // Wake / backoff brings the doc socket back; the edit must push once.
      setVisibility("hidden");
      setVisibility("visible");
      await vi.advanceTimersByTimeAsync(1_000);

      expect(sockets).toHaveLength(2);
      const second = sockets[1]!;
      expect(second.url).toContain("version=1");
      second.open();
      second.frame({ type: "hello", client_id: 2, peer_count: 1 });

      const pushes = second.frames("push");
      expect(pushes).toHaveLength(1);
      expect(JSON.stringify(pushes[0])).toContain("!");

      // Echo + ack + flushed settles the edit cleanly and sends no second push.
      const updates = pushes[0]!.updates as { clientID: string; changes: unknown }[];
      second.frame({ type: "updates", version: 1, updates });
      second.frame({ type: "push-ok", version: 1 + updates.length });
      second.frame({ type: "flush", version: 1 + updates.length, mtime_ns: "2000000000", size: 6 });
      expect(second.frames("push")).toHaveLength(1);
      expect(session.hasUnflushedState()).toBe(false);

      // Mobile transport replacement also remains active for doc sessions.
      emitMobileTransportReplaced();
      expect(sockets).toHaveLength(3);
    } finally {
      ed.cleanup();
      releaseDocSession(tab.id, { immediate: true });
    }
  });

  test("SceneSession stays out of the window discard latch: an edit queued while down is pushed once when the socket comes back", async () => {
    const emptyScene = JSON.stringify({
      type: "excalidraw",
      version: 2,
      elements: [],
      appState: {},
      files: {},
    });
    const tab = harnessFileTab({
      id: "scene-1",
      path: "boards/discard.excalidraw",
      content: emptyScene,
      saved: emptyScene,
      mode: "canvas",
    });
    resetLayout([tab]);
    const session = acquireSceneSession(tab)!;
    const pending: WireElement[] = [];
    const binding: SceneCanvasBinding = {
      applySnapshot: (elements) => {
        for (const el of elements) {
          const idx = pending.findIndex(
            (p) => p.id === el.id && (p.version ?? 0) <= (el.version ?? 0),
          );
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
    try {
      await Promise.resolve();
      expect(sockets).toHaveLength(1);
      const first = sockets[0]!;
      first.open();
      first.frame({ type: "hello" });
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

      // Socket drops; user draws while down; window_discarded arrives before redial.
      first.drop();
      pending.push({ id: "rect-1", type: "rectangle", version: 1, versionNonce: 1, isDeleted: false });

      await discardByLibraryAndFailClose("frame");

      // Backoff / wake brings the scene socket back and flushes the pending element once.
      setVisibility("hidden");
      setVisibility("visible");
      await vi.advanceTimersByTimeAsync(1_000);

      expect(sockets).toHaveLength(2);
      const second = sockets[1]!;
      second.open();
      second.frame({ type: "hello" });
      second.frame({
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

      const pushes = second.frames("push");
      expect(pushes).toHaveLength(1);
      expect(JSON.stringify(pushes[0])).toContain("rect-1");

      // Mobile transport replacement also remains active for scene sessions.
      second.frame({ type: "push-ok", version: 2 });
      emitMobileTransportReplaced();
      expect(sockets).toHaveLength(3);
    } finally {
      releaseSceneSession(tab.id, { immediate: true });
    }
  });
});
