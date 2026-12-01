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
import { openedGhostty } from "../__tests__/ghosttyTab";
import { terminalPreferences } from "../__tests__/standalone";
import {
  attach,
  installTerminalDom,
  resetTerminals,
  seatTerminals,
  sentFrames,
  TerminalSocket,
  terminalTab,
} from "../__tests__/terminalTab";
import { __testSetStandalonePreferences } from "../state/store.svelte";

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
  await openedGhostty(target);
  await vi.waitFor(() => expect(TerminalSocket.all.length).toBeGreaterThanOrEqual(1));
  const socket = TerminalSocket.all.at(-1)!;
  await attach(socket);
  return { tab: tab!, socket };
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
  __testSetStandalonePreferences(terminalPreferences());
});

afterEach(async () => {
  for (const component of mounted.splice(0)) await unmount(component);
  resetTerminals();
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
});
