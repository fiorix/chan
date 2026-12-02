// @vitest-environment jsdom

// Dedicated per-library focus-colour watch. Pins that it opens a
// WebSocket to /api/library/local-color/watch, delivers `{ color }` frames (hex
// or null) to the callback, drops malformed frames, and the disposer closes the
// socket + defuses the reconnect. jsdom has no WebSocket, so a controllable fake
// stands in (mirrors fbWatch.test.ts).

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import "./desktop";
import { openLocalColorWatch } from "./transport";

class FakeWebSocket {
  static OPEN = 1;
  static instances: FakeWebSocket[] = [];

  readyState = 0; // CONNECTING
  onopen: (() => void) | null = null;
  onmessage: ((m: { data: string }) => void) | null = null;
  onclose: (() => void) | null = null;
  onerror: (() => void) | null = null;

  constructor(public url: string) {
    FakeWebSocket.instances.push(this);
  }
  open(): void {
    this.readyState = FakeWebSocket.OPEN;
    this.onopen?.();
  }
  message(data: string): void {
    this.onmessage?.({ data });
  }
  close(): void {
    this.readyState = 3; // CLOSED
  }
}

function latest(): FakeWebSocket {
  const ws = FakeWebSocket.instances.at(-1);
  if (!ws) throw new Error("no socket opened");
  return ws;
}

beforeEach(() => {
  FakeWebSocket.instances = [];
  vi.stubGlobal("WebSocket", FakeWebSocket as unknown as typeof WebSocket);
  window.history.replaceState(null, "", "/");
});

afterEach(() => {
  vi.unstubAllGlobals();
});

describe("openLocalColorWatch", () => {
  test("opens a WS to the local-color watch path", () => {
    const dispose = openLocalColorWatch(() => {});
    expect(latest().url).toContain("/api/library/local-color/watch");
    dispose();
  });

  test("delivers a hex colour frame to the callback", () => {
    const seen: (string | null)[] = [];
    const dispose = openLocalColorWatch((c) => seen.push(c));
    latest().open();
    latest().message(JSON.stringify({ color: "#e58c4d" }));
    expect(seen).toEqual(["#e58c4d"]);
    dispose();
  });

  test("delivers a null colour frame (library colour cleared)", () => {
    const seen: (string | null)[] = [];
    const dispose = openLocalColorWatch((c) => seen.push(c));
    latest().message(JSON.stringify({ color: null }));
    expect(seen).toEqual([null]);
    dispose();
  });

  test("drops a malformed frame without throwing or calling back", () => {
    const seen: (string | null)[] = [];
    const dispose = openLocalColorWatch((c) => seen.push(c));
    expect(() => latest().message("not json")).not.toThrow();
    expect(seen).toEqual([]);
    dispose();
  });

  test("the disposer closes the socket and defuses the reconnect", () => {
    const dispose = openLocalColorWatch(() => {});
    const ws = latest();
    dispose();
    expect(ws.readyState).toBe(3); // CLOSED
    // Handlers defused before close → a queued onclose can't schedule a reconnect.
    expect(ws.onclose).toBeNull();
  });

  test("generic wake never closes an open or connecting watch, expedites backoff once per burst, and redials on mobile replaced ready", async () => {
    vi.useFakeTimers();
    const listeners = new Map<string, Set<(e: { payload: unknown }) => void>>();
    Object.defineProperty(window, "__TAURI__", {
      configurable: true,
      value: {
        event: {
          listen: async (event: string, handler: (e: { payload: unknown }) => void) => {
            let set = listeners.get(event);
            if (!set) {
              set = new Set();
              listeners.set(event, set);
            }
            set.add(handler);
            return () => set?.delete(handler);
          },
        },
      },
    });
    try {
      let visibility: DocumentVisibilityState = "visible";
      Object.defineProperty(document, "visibilityState", {
        configurable: true,
        get: () => visibility,
      });
      const dispose = openLocalColorWatch(() => {});
      await Promise.resolve();
      const s0 = latest();
      s0.open();
      s0.message(JSON.stringify({ color: "#e58c4d" }));

      // Generic wake must not close an OPEN watch socket.
      visibility = "hidden";
      document.dispatchEvent(new Event("visibilitychange"));
      visibility = "visible";
      document.dispatchEvent(new Event("visibilitychange"));
      window.dispatchEvent(new Event("online"));
      expect(s0.readyState).toBe(FakeWebSocket.OPEN);
      expect(FakeWebSocket.instances).toHaveLength(1);

      // Mobile recovery ready without replaced/affectsCurrentPage leaves it open.
      for (const fn of listeners.get("mobile-recovery-state") ?? []) {
        fn({ payload: { phase: "ready", replaced: false, affectsCurrentPage: true } });
        fn({ payload: { phase: "ready", replaced: true, affectsCurrentPage: false } });
      }
      expect(FakeWebSocket.instances).toHaveLength(1);

      // Mobile recovery ready with replaced && affectsCurrentPage redials once,
      // and a duplicate event while CONNECTING does not cancel the replacement.
      for (const fn of listeners.get("mobile-recovery-state") ?? []) {
        fn({ payload: { phase: "ready", replaced: true, affectsCurrentPage: true } });
        fn({ payload: { phase: "ready", replaced: true, affectsCurrentPage: true } });
      }
      expect(s0.readyState).toBe(3);
      expect(FakeWebSocket.instances).toHaveLength(2);

      // Drop s1 into reconnect backoff, then a later wake burst expedites once.
      const s1 = latest();
      s1.open();
      s1.onclose?.();
      expect(FakeWebSocket.instances).toHaveLength(2);
      vi.setSystemTime(Date.now() + 1_000);
      visibility = "hidden";
      document.dispatchEvent(new Event("visibilitychange"));
      visibility = "visible";
      document.dispatchEvent(new Event("visibilitychange"));
      window.dispatchEvent(new Event("online"));
      expect(FakeWebSocket.instances).toHaveLength(3);
      dispose();
    } finally {
      delete (window as unknown as { __TAURI__?: unknown }).__TAURI__;
      vi.useRealTimers();
    }
  });
});
