// @vitest-environment jsdom

// Launcher window-feed WebSocket liveness and post-wake recovery:
// - sends app-level `{"type":"ping"}` heartbeats and ignores `{"type":"pong"}`
//   replies without passing them to `onSet`
// - retires and redials a half-open socket that fails to answer a wake probe
// - skips reconnect backoff on wake (`visibilitychange`, `online`)

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { liveApi, type WindowSet } from "./library";

class FakeWebSocket {
  static OPEN = 1;
  static CLOSED = 3;
  static instances: FakeWebSocket[] = [];

  readyState = 0;
  sent: string[] = [];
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

  send(data: string): void {
    this.sent.push(data);
  }

  message(data: string): void {
    this.onmessage?.({ data });
  }

  close(): void {
    if (this.readyState === FakeWebSocket.CLOSED) return;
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

describe("liveApi.watchWindows wake and heartbeat", () => {
  it("ignores pong frames instead of passing them to onSet", () => {
    const sets: WindowSet[] = [];
    const dispose = liveApi.watchWindows((set) => sets.push(set));
    const s0 = FakeWebSocket.instances[0]!;
    s0.open();
    s0.message(JSON.stringify({ windows: [] }));
    s0.message(JSON.stringify({ type: "pong" }));

    expect(sets).toHaveLength(1);
    dispose();
  });

  it("probes on hidden-to-visible resume and redials a silent half-open socket", () => {
    const dispose = liveApi.watchWindows(() => {});
    const s0 = FakeWebSocket.instances[0]!;
    s0.open();
    s0.message(JSON.stringify({ windows: [] }));
    s0.sent.length = 0;

    setVisibility("hidden");
    setVisibility("visible");

    expect(s0.sent).toContain('{"type":"ping"}');

    // No pong arrives -> force-close stale socket and open a fresh one.
    vi.advanceTimersByTime(5_000);
    expect(s0.readyState).toBe(FakeWebSocket.CLOSED);
    expect(FakeWebSocket.instances.length).toBeGreaterThanOrEqual(2);
    dispose();
  });

  it("skips reconnect backoff on online event", () => {
    const dispose = liveApi.watchWindows(() => {});
    const s0 = FakeWebSocket.instances[0]!;
    s0.open();
    s0.close();
    expect(FakeWebSocket.instances).toHaveLength(1);

    window.dispatchEvent(new Event("online"));

    expect(FakeWebSocket.instances).toHaveLength(2);
    dispose();
  });

  it("coalesces a burst of wake signals into one probe ping", () => {
    const dispose = liveApi.watchWindows(() => {});
    const s0 = FakeWebSocket.instances[0]!;
    s0.open();
    s0.message(JSON.stringify({ windows: [] }));
    s0.sent.length = 0;

    setVisibility("hidden");
    vi.setSystemTime(Date.now() + 10_000);
    setVisibility("visible");
    const ev = new Event("pageshow") as Event & { persisted: boolean };
    Object.defineProperty(ev, "persisted", { value: true });
    window.dispatchEvent(ev);
    window.dispatchEvent(new Event("online"));
    vi.advanceTimersByTime(2_000);

    const pings = s0.sent.filter((m) => m === '{"type":"ping"}');
    expect(pings, "one wake burst sends one ping, not four").toHaveLength(1);
    dispose();
  });
});
