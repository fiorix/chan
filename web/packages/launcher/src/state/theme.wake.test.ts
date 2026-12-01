// @vitest-environment jsdom

// Narrow post-wake reconnection for the launcher's local-theme watch WebSocket.

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { notifyThemeWatchTransportReplaced, watchLocalTheme } from "./theme.svelte";

class FakeWebSocket {
  static OPEN = 1;
  static CLOSED = 3;
  static instances: FakeWebSocket[] = [];

  readyState = 0;
  onopen: (() => void) | null = null;
  onmessage: ((ev: { data: string }) => void) | null = null;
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
    this.readyState = FakeWebSocket.CLOSED;
    this.onclose?.();
  }
}

let visibility: DocumentVisibilityState = "visible";

function setVisibility(state: DocumentVisibilityState): void {
  visibility = state;
  Object.defineProperty(document, "visibilityState", {
    configurable: true,
    get: () => visibility,
  });
  document.dispatchEvent(new Event("visibilitychange"));
}

beforeEach(() => {
  vi.useFakeTimers();
  FakeWebSocket.instances = [];
  visibility = "visible";
  Object.defineProperty(document, "visibilityState", {
    configurable: true,
    get: () => visibility,
  });
  vi.stubGlobal("WebSocket", FakeWebSocket as unknown as typeof WebSocket);
});

afterEach(() => {
  vi.unstubAllGlobals();
  vi.useRealTimers();
});

describe("watchLocalTheme narrow post-wake reconnection", () => {
  it("never closes an open or connecting socket on generic wake signals", () => {
    const dispose = watchLocalTheme();
    const s0 = FakeWebSocket.instances[0]!;
    s0.open();
    s0.message(JSON.stringify({ theme: "dark" }));

    setVisibility("hidden");
    setVisibility("visible");
    window.dispatchEvent(new Event("online"));

    expect(s0.readyState).toBe(FakeWebSocket.OPEN);
    expect(FakeWebSocket.instances).toHaveLength(1);
    dispose();
  });

  it("expedites reconnect backoff once across a wake burst", () => {
    const dispose = watchLocalTheme();
    const s0 = FakeWebSocket.instances[0]!;
    s0.open();
    s0.close();
    expect(FakeWebSocket.instances).toHaveLength(1);

    setVisibility("hidden");
    setVisibility("visible");
    window.dispatchEvent(new Event("online"));

    expect(FakeWebSocket.instances).toHaveLength(2);
    dispose();
  });

  it("redials an open socket once when notified of a mobile transport replacement, and skips while connecting", () => {
    const dispose = watchLocalTheme();
    const s0 = FakeWebSocket.instances[0]!;
    // While CONNECTING or pre-first-message, replacement notice does not cancel.
    notifyThemeWatchTransportReplaced();
    expect(FakeWebSocket.instances).toHaveLength(1);

    s0.open();
    notifyThemeWatchTransportReplaced();
    expect(FakeWebSocket.instances).toHaveLength(1);

    s0.message(JSON.stringify({ theme: "dark" }));
    notifyThemeWatchTransportReplaced();
    expect(FakeWebSocket.instances).toHaveLength(2);
    expect(s0.readyState).toBe(FakeWebSocket.CLOSED);

    // Duplicate notice while s1 is CONNECTING does not cancel s1.
    notifyThemeWatchTransportReplaced();
    expect(FakeWebSocket.instances).toHaveLength(2);
    dispose();
  });
});
