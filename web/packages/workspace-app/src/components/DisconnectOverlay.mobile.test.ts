// @vitest-environment jsdom

// Mobile reconnecting cover contracts:
// - offers Reload immediately when the cover blocks the command launcher,
//   even on local or control windows, and flushes unsaved editor input before
//   asking the mobile core to recover and reload.
// - surfaces recovery failures on the cover without falling through to
//   window.location.reload().
// - a pending Restart connection (or any other pending action) never blocks
//   Show in Computers, Abandon, or Reload from firing immediately.

import { mount, tick, unmount } from "svelte";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import type { WsStatus } from "../api/client";
import { resetHostVocabularyForTests } from "../api/nativeVocabulary";
import { resetConnectionHealthForTests, setConnectionWatchStatus, watchConnectionProbe } from "../state/connectionHealth.svelte";
import { overlayStack, ui } from "../state/store.svelte";
import { registerPendingEditFlush } from "../state/tabs.svelte";
import DisconnectOverlay from "./DisconnectOverlay.svelte";

type TauriWindow = {
  __TAURI_INTERNALS__?: {
    invoke: (cmd: string, args?: unknown) => Promise<unknown>;
    metadata?: { currentWindow?: { label?: string }; currentWebview?: { label?: string } };
  };
  __TAURI__?: {
    event?: {
      listen: (name: string, cb: (ev: { payload: unknown }) => void) => Promise<() => void>;
    };
  };
};

const MOBILE_VOCAB = {
  version: "0.137.0",
  build: "mobile-test",
  commands: [
    "native_vocabulary",
    "show_computers_for_window",
    "reconnect_devserver_for_window",
    "abandon_devserver_for_window",
    "mobile_recover_connection",
    "reload_window",
  ],
};

let invoke: ReturnType<typeof vi.fn<(cmd: string, args?: unknown) => Promise<unknown>>>;
let eventListeners: Map<string, (ev: { payload: unknown }) => void>;
const mounted: Array<Record<string, unknown>> = [];

function watchStatus(status: WsStatus): void {
  ui.ws = status;
  setConnectionWatchStatus(status);
  if (status === "open") {
    watchConnectionProbe.pingSent();
    watchConnectionProbe.frameReceived();
    watchConnectionProbe.pongReceived();
  }
}

async function settle(): Promise<void> {
  for (let i = 0; i < 40; i++) await Promise.resolve();
  await tick();
}

function mobileWindow(lib = "lib-dev-1"): void {
  (window as TauriWindow).__TAURI_INTERNALS__ = { invoke };
  (window as TauriWindow).__TAURI__ = {
    event: {
      listen: async (name, cb) => {
        eventListeners.set(name, cb);
        return () => {};
      },
    },
  };
  history.replaceState(null, "", `/?lib=${lib}`);
}

async function mountAndDrop(advanceMs = 600): Promise<HTMLElement> {
  const target = document.body.appendChild(document.createElement("div"));
  mounted.push(mount(DisconnectOverlay, { target }) as Record<string, unknown>);
  await settle();
  watchStatus("reconnecting");
  await tick();
  vi.advanceTimersByTime(advanceMs);
  await settle();
  expect(target.querySelector('[data-cover="reconnect"]')).not.toBeNull();
  return target;
}

function button(target: HTMLElement, label: string): HTMLButtonElement | undefined {
  return [...target.querySelectorAll<HTMLButtonElement>(".actions button")].find(
    (candidate) => candidate.textContent?.trim() === label,
  );
}

beforeEach(() => {
  vi.useFakeTimers();
  resetConnectionHealthForTests();
  resetHostVocabularyForTests();
  eventListeners = new Map();
  invoke = vi.fn(async (cmd: string) => {
    if (cmd === "native_vocabulary") return MOBILE_VOCAB;
    return undefined;
  });
  watchStatus("open");
  ui.wsAttempt = 0;
  ui.terminalControl = false;
  overlayStack.ids = [];
});

afterEach(() => {
  for (const view of mounted.splice(0)) unmount(view);
  resetConnectionHealthForTests();
  resetHostVocabularyForTests();
  document.body.innerHTML = "";
  delete (window as TauriWindow).__TAURI_INTERNALS__;
  delete (window as TauriWindow).__TAURI__;
  history.replaceState(null, "", "/");
  vi.useRealTimers();
  vi.restoreAllMocks();
  ui.ws = "connecting";
  ui.wsAttempt = 0;
  ui.terminalControl = false;
  overlayStack.ids = [];
});

describe("DisconnectOverlay on mobile", () => {
  test("offers Reload immediately on a mobile window before the 8 s recovery delay", async () => {
    mobileWindow("lib-dev-1");
    const target = await mountAndDrop(600);

    expect(button(target, "Reload")).toBeDefined();
    expect(button(target, "Reload")?.disabled).toBe(false);
    expect(button(target, "Show in Computers")).toBeDefined();
  });

  test("offers Reload on a mobile control/local window too", async () => {
    mobileWindow("local");
    const target = await mountAndDrop(600);

    expect(button(target, "Reload")).toBeDefined();
  });

  test("Reload flushes unsaved editor edits before recovery and again at the reload boundary", async () => {
    mobileWindow("lib-dev-1");
    const order: string[] = [];
    const unregister = registerPendingEditFlush("tab-1", () => {
      order.push("flush");
    });
    invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "native_vocabulary") return MOBILE_VOCAB;
      order.push(cmd);
      return undefined;
    });
    try {
      const target = await mountAndDrop(600);
      button(target, "Reload")!.click();
      await settle();

      expect(order).toEqual(["flush", "mobile_recover_connection", "flush", "reload_window"]);
    } finally {
      unregister();
    }
  });

  test("surfaces mobile_recover_connection error on the cover without falling through to location.reload()", async () => {
    mobileWindow("lib-dev-1");
    const reloadSpy = vi.fn();
    const originalLocation = window.location;
    Object.defineProperty(window, "location", {
      value: { ...originalLocation, reload: reloadSpy },
      configurable: true,
      writable: true,
    });
    vi.spyOn(console, "warn").mockImplementation(() => {});
    invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "native_vocabulary") return MOBILE_VOCAB;
      if (cmd === "mobile_recover_connection") throw new Error("proxy port already in use");
      return undefined;
    });

    try {
      const target = await mountAndDrop(600);
      button(target, "Reload")!.click();
      await settle();

      expect(target.querySelector('[role="alert"]')?.textContent).toBe("proxy port already in use");
      expect(invoke).not.toHaveBeenCalledWith("reload_window", expect.anything());
      expect(reloadSpy).not.toHaveBeenCalled();
      expect(button(target, "Reload")?.disabled).toBe(false);
    } finally {
      Object.defineProperty(window, "location", {
        value: originalLocation,
        configurable: true,
        writable: true,
      });
    }
  });

  test("a hung Restart connection never blocks Show in Computers, Abandon, or Reload", async () => {
    mobileWindow("lib-dev-1");
    let finishReconnect!: () => void;
    invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "native_vocabulary") return MOBILE_VOCAB;
      if (cmd === "reconnect_devserver_for_window") {
        return new Promise<void>((resolve) => {
          finishReconnect = resolve;
        });
      }
      return undefined;
    });

    const target = await mountAndDrop(8_000);
    button(target, "Restart connection")!.click();
    await settle();

    // Restart is pending and disabled, while Abandon, Show in Computers, and Reload stay clickable.
    expect(button(target, "Restarting...")?.disabled).toBe(true);
    expect(button(target, "Abandon")?.disabled).toBe(false);
    expect(button(target, "Show in Computers")?.disabled).toBe(false);
    expect(button(target, "Reload")?.disabled).toBe(false);

    // Clicking Show in Computers and Abandon fires immediately without waiting for Reconnect.
    button(target, "Show in Computers")!.click();
    await settle();
    expect(invoke).toHaveBeenCalledWith("show_computers_for_window", undefined);

    button(target, "Abandon")!.click();
    await settle();
    expect(invoke).toHaveBeenCalledWith("abandon_devserver_for_window", undefined);

    finishReconnect();
    await settle();
  });

  test("surfaces native mobile-recovery-state error only when affectsCurrentPage is true, drops lower sequences, and clears only on ready", async () => {
    mobileWindow("lib-dev-1");
    const target = await mountAndDrop(600);

    // Other gateway's error (affectsCurrentPage: false or omitted) is ignored.
    eventListeners.get("mobile-recovery-state")?.({
      payload: { phase: "retrying", sequence: 1, affectsCurrentPage: false, gatewayId: "gw-b", error: "other gateway failed", replaced: false },
    });
    eventListeners.get("mobile-recovery-state")?.({
      payload: { phase: "retrying", sequence: 2, error: "missing flag" },
    });
    await settle();
    expect(target.querySelector('[role="alert"]')).toBeNull();

    // Current page error with higher sequence is displayed.
    eventListeners.get("mobile-recovery-state")?.({
      payload: { phase: "retrying", sequence: 5, affectsCurrentPage: true, gatewayId: "gw-a", error: "gateway handshake timed out", replaced: false },
    });
    await settle();
    expect(target.querySelector('[role="alert"]')?.textContent).toBe("gateway handshake timed out");

    // Lower sequence ready or error from an older attempt is ignored.
    eventListeners.get("mobile-recovery-state")?.({
      payload: { phase: "ready", sequence: 4, affectsCurrentPage: true, gatewayId: "gw-a", error: null, replaced: false },
    });
    eventListeners.get("mobile-recovery-state")?.({
      payload: { phase: "retrying", sequence: 3, affectsCurrentPage: true, gatewayId: "gw-a", error: "stale error", replaced: false },
    });
    await settle();
    expect(target.querySelector('[role="alert"]')?.textContent).toBe("gateway handshake timed out");

    // listeners-ready does NOT clear a gateway page's cover error, nor does another gateway's ready.
    eventListeners.get("mobile-recovery-state")?.({
      payload: { phase: "listeners-ready", sequence: 6, affectsCurrentPage: true, gatewayId: null, error: null, replaced: false },
    });
    eventListeners.get("mobile-recovery-state")?.({
      payload: { phase: "ready", sequence: 7, affectsCurrentPage: false, gatewayId: "gw-b", error: null, replaced: false },
    });
    await settle();
    expect(target.querySelector('[role="alert"]')?.textContent).toBe("gateway handshake timed out");

    // Higher-sequence ready affecting this page clears the error.
    eventListeners.get("mobile-recovery-state")?.({
      payload: { phase: "ready", sequence: 8, affectsCurrentPage: true, gatewayId: "gw-a", error: null, replaced: false },
    });
    await settle();
    expect(target.querySelector('[role="alert"]')).toBeNull();
  });

  test("decides mobile by advertised command, not user agent, when vocabulary answers", async () => {
    vi.spyOn(navigator, "userAgent", "get").mockReturnValue(
      "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15",
    );
    invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "native_vocabulary") {
        return {
          version: "0.137.0",
          build: "desktop-test",
          commands: ["native_vocabulary", "show_computers_for_window"],
        };
      }
      return undefined;
    });
    mobileWindow("lib-dev-1");
    const target = await mountAndDrop(600);

    expect(button(target, "Show in Computers")).toBeDefined();
    expect(button(target, "Reload")).toBeUndefined();
  });

  test("still offers Reload on a cut-off mobile main webview when native_vocabulary has no answer", async () => {
    invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "native_vocabulary") throw new Error("Command native_vocabulary not allowed by ACL");
      return undefined;
    });
    (window as TauriWindow).__TAURI_INTERNALS__ = {
      invoke,
      metadata: { currentWindow: { label: "main" }, currentWebview: { label: "main" } },
    };
    history.replaceState(null, "", "/?lib=lib-dev-1");
    const target = await mountAndDrop(600);

    expect(button(target, "Reload")).toBeDefined();
    expect(button(target, "Reload")?.disabled).toBe(false);
  });
});
