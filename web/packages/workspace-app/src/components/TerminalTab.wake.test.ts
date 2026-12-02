// @vitest-environment jsdom

// Post-wake reconnection for TerminalTab on a resumed mobile WebView:
// - returning from hidden to visible (even under WAKE_GAP_MS) probes the open
//   PTY socket and redials if no pong arrives.
// - waking while waiting in reconnect backoff skips the backoff timer and dials
//   at once.

vi.mock("../terminal/backend", async (importOriginal) =>
  (await import("../__tests__/ghosttyTab")).ghosttyBackendModule(importOriginal),
);

import { mount, tick, unmount } from "svelte";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import TerminalTab from "./TerminalTab.svelte";
import { openedGhostty, typeInGhostty } from "../__tests__/ghosttyTab";
import { terminalPreferences } from "../__tests__/standalone";
import {
  attach,
  installTerminalDom,
  receive,
  resetTerminals,
  seatTerminals,
  sentFrames,
  TerminalSocket,
  terminalTab,
} from "../__tests__/terminalTab";
import { sessionWindowId } from "../api/client";
import {
  __testResetSessionDiscarded,
  __testSetStandalonePreferences,
  isWindowDiscardedByLibrary,
  onWatchEvent,
  recoverFailedWindowClose,
} from "../state/store.svelte";
import { __resetWindowLifecycle } from "../state/windowLifecycle.svelte";
import { WAKE_GAP_MS } from "../wakeGap";

installTerminalDom();

const mounted: Array<Record<string, unknown>> = [];
let visibility: DocumentVisibilityState = "visible";

function setVisibility(state: DocumentVisibilityState): void {
  visibility = state;
  Object.defineProperty(document, "visibilityState", {
    configurable: true,
    get: () => visibility,
  });
  document.dispatchEvent(new Event("visibilitychange"));
}

async function mountAttachedTerminal() {
  const [tab] = seatTerminals([terminalTab()]);
  const target = document.createElement("div");
  document.body.append(target);
  const component = mount(TerminalTab, {
    target,
    props: { tab: tab!, paneId: "pane-1", side: "a", active: true, focused: true },
  });
  mounted.push(component as Record<string, unknown>);
  await tick();
  await tick();
  const term = await openedGhostty(target);
  await vi.waitFor(() => expect(TerminalSocket.all.length).toBeGreaterThanOrEqual(1));
  const socket = TerminalSocket.all.at(-1)!;
  await attach(socket);
  return { tab: tab!, socket, term };
}

beforeEach(() => {
  vi.useFakeTimers();
  visibility = "visible";
  Object.defineProperty(document, "visibilityState", {
    configurable: true,
    get: () => visibility,
  });
  for (const [property, px] of [["clientWidth", 640], ["clientHeight", 384]] as const) {
    const original = Object.getOwnPropertyDescriptor(Element.prototype, property)!.get!;
    vi.spyOn(Element.prototype, property, "get").mockImplementation(function (this: Element) {
      if (!this.classList.contains("terminal-host")) return original.call(this);
      return px;
    });
  }
  __testResetSessionDiscarded();
  __resetWindowLifecycle();
  __testSetStandalonePreferences(terminalPreferences());
});

afterEach(async () => {
  for (const component of mounted.splice(0)) await unmount(component);
  resetTerminals();
  __testResetSessionDiscarded();
  __resetWindowLifecycle();
  __testSetStandalonePreferences(null);
  document.body.innerHTML = "";
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe("TerminalTab post-wake PTY recovery", () => {
  test("probes the PTY socket when returning from hidden to visible without waiting for a 6s wall-clock gap", async () => {
    const { socket } = await mountAttachedTerminal();
    socket.sent.splice(0);

    setVisibility("hidden");
    await vi.advanceTimersByTimeAsync(2_000);
    setVisibility("visible");
    await tick();

    expect(
      sentFrames(socket).some((frame) => frame.type === "ping"),
      "returning from hidden sends a wake probe ping",
    ).toBe(true);

    // Silence after the wake probe retires the half-open socket and dials a new one.
    await vi.advanceTimersByTimeAsync(5_000);
    expect(TerminalSocket.all.length).toBeGreaterThanOrEqual(2);
  });

  test("skips reconnect backoff and dials immediately when returning from hidden to visible", async () => {
    const { socket } = await mountAttachedTerminal();
    socket.close();
    const countAfterClose = TerminalSocket.all.length;

    // Backoff timer is pending (500ms+); returning from hidden must dial immediately.
    setVisibility("hidden");
    setVisibility("visible");
    await tick();

    expect(TerminalSocket.all.length).toBe(countAfterClose + 1);
  });

  test("coalesces a burst of visibilitychange, persisted pageshow, online, and gap tick into one probe ping", async () => {
    const { socket } = await mountAttachedTerminal();
    socket.sent.splice(0);

    setVisibility("hidden");
    vi.setSystemTime(Date.now() + 10_000);
    setVisibility("visible");
    const ev = new Event("pageshow") as Event & { persisted: boolean };
    Object.defineProperty(ev, "persisted", { value: true });
    window.dispatchEvent(ev);
    window.dispatchEvent(new Event("online"));
    await vi.advanceTimersByTimeAsync(2_000);
    await tick();

    const pings = sentFrames(socket).filter((frame) => frame.type === "ping");
    expect(pings, "one wake burst sends one ping, not four").toHaveLength(1);
  });

  test("short tab switch below WAKE_GAP_MS pings without holding typed input", async () => {
    const { socket, term } = await mountAttachedTerminal();
    await receive(socket, { type: "pong" });
    socket.sent.splice(0);

    setVisibility("hidden");
    vi.setSystemTime(Date.now() + WAKE_GAP_MS - 1);
    setVisibility("visible");
    await tick();

    expect(sentFrames(socket).some((frame) => frame.type === "ping")).toBe(true);
    typeInGhostty(term, "a");
    expect(
      sentFrames(socket).some((frame) => frame.type === "input" && frame.data === "a"),
      "short tab switch must not delay typed input waiting for a pong",
    ).toBe(true);
  });

  test("hide at or above WAKE_GAP_MS holds typed input until pong arrives", async () => {
    const { socket, term } = await mountAttachedTerminal();
    await receive(socket, { type: "pong" });
    socket.sent.splice(0);

    setVisibility("hidden");
    vi.setSystemTime(Date.now() + WAKE_GAP_MS);
    setVisibility("visible");
    await tick();

    expect(sentFrames(socket).some((frame) => frame.type === "ping")).toBe(true);
    typeInGhostty(term, "b");
    expect(
      sentFrames(socket).some((frame) => frame.type === "input" && frame.data === "b"),
      "hide >= WAKE_GAP_MS must hold input until pong proves the socket",
    ).toBe(false);

    await receive(socket, { type: "pong" });
    expect(
      sentFrames(socket).some((frame) => frame.type === "input" && frame.data === "b"),
    ).toBe(true);
  });

  test("persisted pageshow and online hold typed input until pong arrives", async () => {
    const { socket, term } = await mountAttachedTerminal();
    await receive(socket, { type: "pong" });
    socket.sent.splice(0);

    const ev = new Event("pageshow") as Event & { persisted: boolean };
    Object.defineProperty(ev, "persisted", { value: true });
    window.dispatchEvent(ev);
    await tick();

    typeInGhostty(term, "c");
    expect(sentFrames(socket).some((frame) => frame.type === "input" && frame.data === "c")).toBe(false);
    await receive(socket, { type: "pong" });
    expect(sentFrames(socket).some((frame) => frame.type === "input" && frame.data === "c")).toBe(true);

    vi.setSystemTime(Date.now() + 1_000);
    socket.sent.splice(0);
    window.dispatchEvent(new Event("online"));
    await tick();

    typeInGhostty(term, "d");
    expect(sentFrames(socket).some((frame) => frame.type === "input" && frame.data === "d")).toBe(false);
    await receive(socket, { type: "pong" });
    expect(sentFrames(socket).some((frame) => frame.type === "input" && frame.data === "d")).toBe(true);
  });

  test("wall clock set backwards does not suppress a subsequent wake probe", async () => {
    const { socket } = await mountAttachedTerminal();
    await receive(socket, { type: "pong" });
    socket.sent.splice(0);

    window.dispatchEvent(new Event("online"));
    await tick();
    expect(sentFrames(socket).filter((frame) => frame.type === "ping")).toHaveLength(1);

    // Clock steps backwards by 5 seconds: negative delta is "not recent".
    vi.setSystemTime(Date.now() - 5_000);
    window.dispatchEvent(new Event("online"));
    await tick();
    expect(sentFrames(socket).filter((frame) => frame.type === "ping")).toHaveLength(2);
  });

  test("hide during which the wall clock steps backwards holds typed input until pong", async () => {
    const { socket, term } = await mountAttachedTerminal();
    await receive(socket, { type: "pong" });
    socket.sent.splice(0);

    setVisibility("hidden");
    vi.setSystemTime(Date.now() - 5_000);
    setVisibility("visible");
    await tick();

    expect(sentFrames(socket).some((frame) => frame.type === "ping")).toBe(true);
    typeInGhostty(term, "k");
    expect(
      sentFrames(socket).some((frame) => frame.type === "input" && frame.data === "k"),
      "negative hide duration is unknown and must hold input until pong",
    ).toBe(false);

    await receive(socket, { type: "pong" });
    expect(sentFrames(socket).some((frame) => frame.type === "input" && frame.data === "k")).toBe(true);
  });

  test("a coalesced online follow-up within 250 ms upgrades a short-hide ping into an input hold", async () => {
    const { socket, term } = await mountAttachedTerminal();
    await receive(socket, { type: "pong" });
    socket.sent.splice(0);

    setVisibility("hidden");
    vi.setSystemTime(Date.now() + 1_000);
    setVisibility("visible");
    await tick();
    expect(sentFrames(socket).filter((frame) => frame.type === "ping")).toHaveLength(1);

    // Follow-up online inside the 250 ms coalesce window sends no duplicate ping
    // but upgrades the active probe to hold keystrokes until pong arrives.
    vi.setSystemTime(Date.now() + 50);
    window.dispatchEvent(new Event("online"));
    await tick();
    expect(sentFrames(socket).filter((frame) => frame.type === "ping")).toHaveLength(1);

    typeInGhostty(term, "u");
    expect(sentFrames(socket).some((frame) => frame.type === "input" && frame.data === "u")).toBe(false);
    await receive(socket, { type: "pong" });
    expect(sentFrames(socket).some((frame) => frame.type === "input" && frame.data === "u")).toBe(true);
  });

  test("a gap-detector wake after the wall clock steps backwards is not suppressed by an earlier event resume", async () => {
    vi.setSystemTime(100_000);
    const { socket, term } = await mountAttachedTerminal();
    await receive(socket, { type: "pong" });
    socket.sent.splice(0);

    // Record an event-driven resume at t=100_000.
    setVisibility("hidden");
    setVisibility("visible");
    await tick();
    await receive(socket, { type: "pong" });
    socket.sent.splice(0);

    // Step wall clock back well before lastEventResumeAt, let the 2 s detector
    // take a baseline sample there, then jump forward past WAKE_GAP_MS while
    // still earlier than lastEventResumeAt (so Date.now() - lastEventResumeAt < 0).
    vi.setSystemTime(40_000);
    await vi.advanceTimersByTimeAsync(2_000);
    expect(sentFrames(socket).filter((frame) => frame.type === "ping")).toHaveLength(0);

    vi.setSystemTime(42_000 + WAKE_GAP_MS + 5_000);
    await vi.advanceTimersByTimeAsync(2_000);
    await tick();

    expect(sentFrames(socket).filter((frame) => frame.type === "ping")).toHaveLength(1);
    typeInGhostty(term, "g");
    expect(sentFrames(socket).some((frame) => frame.type === "input" && frame.data === "g")).toBe(false);
    await receive(socket, { type: "pong" });
    expect(sentFrames(socket).some((frame) => frame.type === "input" && frame.data === "g")).toBe(true);
  });

  test("a terminal mounted while the page is already hidden measures hide time from mount and holds after WAKE_GAP_MS", async () => {
    visibility = "hidden";
    Object.defineProperty(document, "visibilityState", {
      configurable: true,
      get: () => visibility,
    });
    const { socket, term } = await mountAttachedTerminal();
    await receive(socket, { type: "pong" });
    socket.sent.splice(0);

    vi.setSystemTime(Date.now() + WAKE_GAP_MS + 1_000);
    setVisibility("visible");
    await tick();

    expect(sentFrames(socket).some((frame) => frame.type === "ping")).toBe(true);
    typeInGhostty(term, "m");
    expect(sentFrames(socket).some((frame) => frame.type === "input" && frame.data === "m")).toBe(false);
    await receive(socket, { type: "pong" });
    expect(sentFrames(socket).some((frame) => frame.type === "input" && frame.data === "m")).toBe(true);
  });

  test("never probes or redials its PTY socket after window_discarded", async () => {
    const { socket } = await mountAttachedTerminal();
    socket.sent.splice(0);
    const socketsBefore = TerminalSocket.all.length;

    onWatchEvent({
      type: "window_command",
      window_id: sessionWindowId(),
      command: "window_discarded",
    });
    recoverFailedWindowClose("navigation failed");
    expect(isWindowDiscardedByLibrary()).toBe(true);

    // Returning from hidden and online events must neither ping nor redial.
    setVisibility("hidden");
    await vi.advanceTimersByTimeAsync(WAKE_GAP_MS + 1_000);
    setVisibility("visible");
    window.dispatchEvent(new Event("online"));
    await tick();
    await vi.advanceTimersByTimeAsync(5_000);

    expect(sentFrames(socket).some((frame) => frame.type === "ping")).toBe(false);
    expect(TerminalSocket.all.length).toBe(socketsBefore);

    // Dropping the PTY socket after discard must not schedule or execute a redial.
    socket.close();
    setVisibility("hidden");
    setVisibility("visible");
    await tick();
    await vi.advanceTimersByTimeAsync(10_000);

    expect(TerminalSocket.all.length).toBe(socketsBefore);
  });

  test("an in-flight PTY redial closes immediately on open without sending frames if window_discarded arrived while connecting", async () => {
    const { socket } = await mountAttachedTerminal();
    TerminalSocket.connecting = true;
    try {
      // Trigger a redial that stays CONNECTING while window_discarded arrives.
      socket.close();
      setVisibility("hidden");
      setVisibility("visible");
      await tick();

      const inFlight = TerminalSocket.all.at(-1)!;
      expect(inFlight).not.toBe(socket);
      expect(inFlight.readyState).toBe(0);
      const countAtDial = TerminalSocket.all.length;

      onWatchEvent({
        type: "window_command",
        window_id: sessionWindowId(),
        command: "window_discarded",
      });
      recoverFailedWindowClose("navigation failed");
      expect(isWindowDiscardedByLibrary()).toBe(true);

      // The in-flight dial opens after discard: it must close immediately, send
      // zero attach/heartbeat/resize/focus frames, and never redial again.
      inFlight.open();
      await tick();

      expect(inFlight.readyState).toBe(3);
      expect(sentFrames(inFlight)).toEqual([]);

      setVisibility("hidden");
      setVisibility("visible");
      await tick();
      await vi.advanceTimersByTimeAsync(10_000);
      expect(TerminalSocket.all.length).toBe(countAtDial);
    } finally {
      TerminalSocket.connecting = false;
    }
  });
});
