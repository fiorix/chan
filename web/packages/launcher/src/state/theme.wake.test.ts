// @vitest-environment jsdom

// Post-wake reconnection for the launcher's local-theme watch WebSocket.

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { watchLocalTheme } from "./theme.svelte";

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

describe("watchLocalTheme post-wake reconnection", () => {
  it("redials a half-open socket when returning from hidden to visible", () => {
    const dispose = watchLocalTheme();
    const s0 = FakeWebSocket.instances[0]!;
    s0.open();

    setVisibility("hidden");
    setVisibility("visible");

    expect(s0.readyState).toBe(FakeWebSocket.CLOSED);
    expect(FakeWebSocket.instances).toHaveLength(2);
    dispose();
  });

  it("skips reconnect backoff on online event", () => {
    const dispose = watchLocalTheme();
    const s0 = FakeWebSocket.instances[0]!;
    s0.open();
    s0.close();
    expect(FakeWebSocket.instances).toHaveLength(1);

    window.dispatchEvent(new Event("online"));

    expect(FakeWebSocket.instances).toHaveLength(2);
    dispose();
  });
});
