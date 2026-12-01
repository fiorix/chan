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

  it("Retry calls mobile_recover_connection when advertised and clears disconnected state on success", async () => {
    vi.spyOn(console, "error").mockImplementation(() => {});
    const invoke = vi.fn(async (cmd: string) => {
      if (cmd === "native_vocabulary") {
        return { version: "0.137.0", build: "test", commands: ["native_vocabulary", "mobile_recover_connection", "reload_window"] };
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

  it("re-syncs on mobile-recovery-state ready event and clears disconnected state", async () => {
    vi.spyOn(console, "error").mockImplementation(() => {});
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

    target = document.createElement("div");
    document.body.appendChild(target);
    app = mount(App, { target, props: { animatedBackground: false } });
    await settle();

    reportError(new TypeError("Load failed"));
    flushSync();
    expect(target.querySelector("[data-disconnected-banner]")).not.toBeNull();

    listeners.get("mobile-recovery-state")?.({ payload: { phase: "ready" } });
    await settle();

    expect(listWs).toHaveBeenCalled();
    expect(target.querySelector("[data-disconnected-banner]")).toBeNull();
  });
});
