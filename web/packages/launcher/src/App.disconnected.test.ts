// @vitest-environment jsdom

// Mounted launcher App disconnected banner: multiple failed clicks raise one
// disconnected surface with Retry and Reload (zero "Error: Load failed" notice
// bubbles), Retry invokes mobile_recover_connection when advertised, and Reload
// invokes mobile_recover_connection + reload_window without falling through to
// location.reload() if recovery explicitly fails.

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, tick, unmount } from "svelte";
import App from "./App.svelte";
import { backend } from "./api/backend";
import { clearNotices } from "./state/notices.svelte";
import { clearError, library, reportError, stopWatching } from "./state/library.svelte";

vi.mock("./api/backend", async () => {
  const { mockApi } = await import("./api/mock");
  return { backend: mockApi };
});

type TauriWin = Window & {
  __TAURI__?: {
    core?: { invoke: (cmd: string, args?: unknown) => Promise<unknown> };
    event?: { listen: (event: string, cb: (e: { payload: unknown }) => void) => Promise<() => void> };
  };
};

let target: HTMLElement | null = null;
let app: Record<string, unknown> | null = null;

async function settle(): Promise<void> {
  for (let i = 0; i < 20; i++) await Promise.resolve();
  await tick();
  flushSync();
}

beforeEach(() => {
  stopWatching();
  clearNotices();
  clearError();
  library.error = null;
});

afterEach(() => {
  if (app) unmount(app);
  app = null;
  target?.remove();
  target = null;
  stopWatching();
  clearNotices();
  clearError();
  delete (window as TauriWin).__TAURI__;
  vi.restoreAllMocks();
});

describe("launcher disconnected state UI", () => {
  it("shows one disconnected banner with Retry and Reload instead of Load failed bubbles", async () => {
    vi.spyOn(console, "error").mockImplementation(() => {});
    target = document.createElement("div");
    document.body.appendChild(target);
    app = mount(App, { target, props: { animatedBackground: false } });
    await settle();

    reportError(new TypeError("Load failed"));
    reportError(new TypeError("Failed to fetch"));
    flushSync();

    expect(target.querySelectorAll('.notice-bubble[role="alert"]')).toHaveLength(0);
    const banners = target.querySelectorAll("[data-disconnected-banner]");
    expect(banners).toHaveLength(1);
    const buttons = [...banners[0]!.querySelectorAll("button")].map((b) => b.textContent?.trim());
    expect(buttons).toEqual(["Retry", "Reload"]);
  });

  it("Retry clears disconnected state when mobile_recover_connection resolves with recovered or tooSoon", async () => {
    vi.spyOn(console, "error").mockImplementation(() => {});
    const invoke = vi.fn(async (cmd: string) => {
      if (cmd === "native_vocabulary") {
        return { version: "0.137.0", build: "test", commands: ["native_vocabulary", "mobile_recover_connection", "reload_window"] };
      }
      if (cmd === "mobile_recover_connection") {
        return { outcome: "tooSoon" };
      }
      return undefined;
    });
    (window as TauriWin).__TAURI__ = {
      core: { invoke },
      event: { listen: async () => () => {} },
    };

    target = document.createElement("div");
    document.body.appendChild(target);
    app = mount(App, { target, props: { animatedBackground: false } });
    await settle();

    reportError(new TypeError("Load failed"));
    flushSync();

    const retryBtn = [...target.querySelectorAll<HTMLButtonElement>("[data-disconnected-banner] button")].find(
      (b) => b.textContent?.trim() === "Retry",
    )!;
    expect(retryBtn).toBeDefined();
    retryBtn.click();
    await settle();

    expect(invoke).toHaveBeenCalledWith("mobile_recover_connection", undefined);
    expect(target.querySelector("[data-disconnected-banner]")).toBeNull();
  });

  it("Reload calls mobile_recover_connection then reload_window, and surfaces recovery error without location.reload()", async () => {
    vi.spyOn(console, "error").mockImplementation(() => {});
    const reloadSpy = vi.fn();
    const originalLocation = window.location;
    Object.defineProperty(window, "location", {
      value: { ...originalLocation, reload: reloadSpy },
      configurable: true,
      writable: true,
    });
    const invoke = vi.fn(async (cmd: string) => {
      if (cmd === "native_vocabulary") {
        return { version: "0.137.0", build: "test", commands: ["native_vocabulary", "mobile_recover_connection", "reload_window"] };
      }
      if (cmd === "mobile_recover_connection") {
        throw new Error("loopback port is already in use");
      }
      return undefined;
    });
    (window as TauriWin).__TAURI__ = {
      core: { invoke },
      event: { listen: async () => () => {} },
    };

    try {
      target = document.createElement("div");
      document.body.appendChild(target);
      app = mount(App, { target, props: { animatedBackground: false } });
      await settle();

      reportError(new TypeError("Load failed"));
      flushSync();

      const reloadBtn = [...target.querySelectorAll<HTMLButtonElement>("[data-disconnected-banner] button")].find(
        (b) => b.textContent?.trim() === "Reload",
      )!;
      reloadBtn.click();
      await settle();

      expect(invoke).toHaveBeenCalledWith("mobile_recover_connection", undefined);
      expect(invoke).not.toHaveBeenCalledWith("reload_window", expect.anything());
      expect(reloadSpy).not.toHaveBeenCalled();
      expect(target.querySelector("[data-disconnected-banner]")?.textContent).toContain(
        "loopback port is already in use",
      );
    } finally {
      Object.defineProperty(window, "location", {
        value: originalLocation,
        configurable: true,
        writable: true,
      });
    }
  });

  it("filters mobile-recovery-state by affectsCurrentPage and sequence, reloads on ready and listeners-ready, and redials theme watch only when replaced", async () => {
    vi.spyOn(console, "error").mockImplementation(() => {});
    class FakeThemeWebSocket {
      static OPEN = 1;
      static CLOSED = 3;
      static instances: FakeThemeWebSocket[] = [];
      url: string;
      readyState = 0;
      onopen: (() => void) | null = null;
      onmessage: ((e: { data: string }) => void) | null = null;
      onclose: (() => void) | null = null;
      onerror: (() => void) | null = null;
      constructor(url: string) {
        this.url = url;
        FakeThemeWebSocket.instances.push(this);
      }
      open(): void {
        this.readyState = FakeThemeWebSocket.OPEN;
        this.onopen?.();
      }
      message(data: string): void {
        this.onmessage?.({ data });
      }
      close(): void {
        this.readyState = FakeThemeWebSocket.CLOSED;
        this.onclose?.();
      }
    }
    const OrigWebSocket = globalThis.WebSocket;
    globalThis.WebSocket = FakeThemeWebSocket as unknown as typeof WebSocket;

    const listeners = new Map<string, (e: { payload: unknown }) => void>();
    (window as TauriWin).__TAURI__ = {
      core: { invoke: vi.fn(async () => undefined) },
      event: {
        listen: async (name, cb) => {
          listeners.set(name, cb);
          return () => {};
        },
      },
    };
    const listWs = vi.spyOn(backend, "listWorkspaces").mockResolvedValue([]);

    try {
      target = document.createElement("div");
      document.body.appendChild(target);
      app = mount(App, { target, props: { animatedBackground: false } });
      await settle();

      const themeSockets = () =>
        FakeThemeWebSocket.instances.filter((s) => s.url.includes("/api/library/local-theme/watch"));
      expect(themeSockets()).toHaveLength(1);
      const t0 = themeSockets()[0]!;
      t0.open();
      t0.message(JSON.stringify({ theme: "dark" }));

      reportError(new TypeError("Load failed"));
      flushSync();
      listWs.mockClear();
      expect(target.querySelector("[data-disconnected-banner]")).not.toBeNull();

      // Other gateway's error and ready (affectsCurrentPage: false) must be ignored.
      listeners.get("mobile-recovery-state")?.({
        payload: { phase: "retrying", sequence: 1, affectsCurrentPage: false, gatewayId: "gw-b", error: "other gw error", replaced: false },
      });
      listeners.get("mobile-recovery-state")?.({
        payload: { phase: "ready", sequence: 2, affectsCurrentPage: false, gatewayId: "gw-b", error: null, replaced: true },
      });
      await settle();
      expect(target.querySelector("[data-disconnected-banner]")?.textContent).not.toContain("other gw error");
      expect(listWs).not.toHaveBeenCalled();
      expect(themeSockets(), "replaced on another page must not redial launcher theme watch").toHaveLength(1);

      // Error affecting current page shows on banner.
      listeners.get("mobile-recovery-state")?.({
        payload: { phase: "retrying", sequence: 5, affectsCurrentPage: true, gatewayId: null, error: "listener bind failed", replaced: false },
      });
      await settle();
      expect(target.querySelector("[data-disconnected-banner]")?.textContent).toContain("listener bind failed");

      // Lower sequence ready is ignored.
      listeners.get("mobile-recovery-state")?.({
        payload: { phase: "listeners-ready", sequence: 4, affectsCurrentPage: true, gatewayId: null, error: null, replaced: false },
      });
      await settle();
      expect(target.querySelector("[data-disconnected-banner]")?.textContent).toContain("listener bind failed");
      expect(listWs).not.toHaveBeenCalled();

      // Higher sequence listeners-ready with replaced: false clears the error
      // immediately (before the registry reload finishes) and reloads registries
      // without redialing the healthy theme watch.
      let resolveReload: ((v: []) => void) | null = null;
      listWs.mockImplementationOnce(
        () => new Promise<[]>((resolve) => {
          resolveReload = resolve;
        }),
      );
      listeners.get("mobile-recovery-state")?.({
        payload: { phase: "listeners-ready", sequence: 6, affectsCurrentPage: true, gatewayId: null, error: null, replaced: false },
      });
      await tick();
      flushSync();
      expect(listWs).toHaveBeenCalledTimes(1);
      expect(
        target.querySelector("[data-disconnected-banner]")?.textContent ?? "",
        "error text must clear before loadLibrary resolves",
      ).not.toContain("listener bind failed");
      expect(themeSockets(), "listeners-ready with replaced: false must not redial theme watch").toHaveLength(1);
      resolveReload!([]);
      await settle();
      expect(target.querySelector("[data-disconnected-banner]")).toBeNull();

      // ready with affectsCurrentPage: true and replaced: false also reloads registries without redialing theme watch.
      listWs.mockClear();
      listeners.get("mobile-recovery-state")?.({
        payload: { phase: "ready", sequence: 7, affectsCurrentPage: true, gatewayId: null, error: null, replaced: false },
      });
      await settle();
      expect(listWs).toHaveBeenCalledTimes(1);
      expect(themeSockets(), "ready with replaced: false must not redial theme watch").toHaveLength(1);

      // listeners-ready with affectsCurrentPage: true and replaced: true DOES redial the theme watch once.
      listeners.get("mobile-recovery-state")?.({
        payload: { phase: "listeners-ready", sequence: 8, affectsCurrentPage: true, gatewayId: null, error: null, replaced: true },
      });
      await settle();
      expect(t0.readyState).toBe(FakeThemeWebSocket.CLOSED);
      expect(themeSockets()).toHaveLength(2);
    } finally {
      globalThis.WebSocket = OrigWebSocket;
    }
  });
});
