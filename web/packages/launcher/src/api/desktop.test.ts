// Unit test: the launcher's Tauri event bridge (global `window.__TAURI__`).
//
// Off-desktop (no global) the bridge is a no-op so launcher boot never breaks;
// on desktop it subscribes via `__TAURI__.event.listen` and delivers the raw
// payload to the handler, returning the unlisten handle.

import { describe, it, expect, afterEach, vi } from "vitest";
import {
  hasTauriEvents,
  isLauncherHost,
  onTauriEvent,
  recoverMobileConnection,
  reloadLauncher,
  requestDesktopQuit,
  resetLauncherVocabularyForTests,
  restartDesktopAfterUpdate,
} from "./desktop";
import type { WindowRecord } from "./library";

type W = Window & typeof globalThis & { __TAURI__?: unknown; __TAURI_INTERNALS__?: unknown };

afterEach(() => {
  delete (window as W).__TAURI__;
  delete (window as W).__TAURI_INTERNALS__;
  resetLauncherVocabularyForTests();
  Reflect.deleteProperty(window, "__CHAN_LAUNCHER_WINDOW__");
});

describe("isLauncherHost", () => {
  it("keeps a control terminal marked after its pending library identity changes", () => {
    Object.defineProperty(window, "__CHAN_LAUNCHER_WINDOW__", {
      value: { windowId: "control-terminal-ds-1", libraryId: null }, configurable: true,
    });
    const control = { window_id: "control-terminal-ds-1", library_id: "ds-1", control: true } as WindowRecord;
    expect(isLauncherHost(control)).toBe(true);
    expect(isLauncherHost({ ...control, library_id: "lib-remote" })).toBe(true);
    expect(isLauncherHost({ ...control, control: false })).toBe(false);
  });
});

describe("hasTauriEvents", () => {
  it("is false in a plain browser (no __TAURI__)", () => {
    expect(hasTauriEvents()).toBe(false);
  });

  it("is false when __TAURI__ has no event.listen", () => {
    Object.defineProperty(window, "__TAURI__", { value: {}, configurable: true });
    expect(hasTauriEvents()).toBe(false);
  });

  it("is true when __TAURI__.event.listen is present", () => {
    Object.defineProperty(window, "__TAURI__", {
      value: { event: { listen: () => Promise.resolve(() => {}) } },
      configurable: true,
    });
    expect(hasTauriEvents()).toBe(true);
  });
});

describe("onTauriEvent", () => {
  it("returns a no-op unlisten off-desktop and never calls the handler", async () => {
    const handler = vi.fn();
    const unlisten = await onTauriEvent("devserver-control-attention", handler);
    expect(typeof unlisten).toBe("function");
    expect(handler).not.toHaveBeenCalled();
    unlisten(); // must not throw
  });

  it("subscribes and delivers the payload, returning the unlisten handle", async () => {
    const unlistenSpy = vi.fn();
    let captured: ((e: { payload: unknown }) => void) | null = null;
    const listen = vi.fn((_event: string, cb: (e: { payload: unknown }) => void) => {
      captured = cb;
      return Promise.resolve(unlistenSpy);
    });
    Object.defineProperty(window, "__TAURI__", {
      value: { event: { listen } },
      configurable: true,
    });

    const handler = vi.fn();
    const unlisten = await onTauriEvent<string>("devserver-control-attention", handler);
    expect(listen).toHaveBeenCalledWith("devserver-control-attention", expect.any(Function));

    captured!({ payload: "ds-1" });
    expect(handler).toHaveBeenCalledWith("ds-1");

    unlisten();
    expect(unlistenSpy).toHaveBeenCalled();
  });

  it("degrades to a no-op when listen rejects", async () => {
    Object.defineProperty(window, "__TAURI__", {
      value: { event: { listen: () => Promise.reject(new Error("boom")) } },
      configurable: true,
    });
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    const unlisten = await onTauriEvent("devserver-control-attention", vi.fn());
    expect(typeof unlisten).toBe("function");
    unlisten(); // must not throw
    warn.mockRestore();
  });
});

describe("restartDesktopAfterUpdate", () => {
  it("invokes the narrow restart app command", async () => {
    const invoke = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(window, "__TAURI__", {
      value: { core: { invoke } },
      configurable: true,
    });

    await restartDesktopAfterUpdate();

    expect(invoke).toHaveBeenCalledWith("restart_desktop_after_update", undefined);
  });
});

describe("requestDesktopQuit", () => {
  it("invokes the narrow confirm-then-quit app command", async () => {
    const invoke = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(window, "__TAURI__", {
      value: { core: { invoke } },
      configurable: true,
    });

    await requestDesktopQuit();

    expect(invoke).toHaveBeenCalledWith("request_app_quit", undefined);
  });
});

describe("reloadLauncher and recoverMobileConnection", () => {
  it("reloads via location.reload() off-Tauri", async () => {
    const reload = vi.fn();
    const original = window.location;
    Object.defineProperty(window, "location", {
      value: { ...original, reload },
      configurable: true,
      writable: true,
    });
    try {
      await expect(recoverMobileConnection()).resolves.toBe(false);
      await reloadLauncher();
      expect(reload).toHaveBeenCalledTimes(1);
    } finally {
      Object.defineProperty(window, "location", { value: original, configurable: true, writable: true });
    }
  });

  it("calls reload_window on desktop when mobile_recover_connection is not advertised", async () => {
    const invoke = vi.fn(async (cmd: string): Promise<unknown> => {
      if (cmd === "native_vocabulary") throw new Error("not available in launcher");
      return undefined;
    });
    Object.defineProperty(window, "__TAURI__", {
      value: { core: { invoke } },
      configurable: true,
    });

    await reloadLauncher();

    expect(invoke).toHaveBeenCalledWith("reload_window", undefined);
    expect(invoke).not.toHaveBeenCalledWith("mobile_recover_connection", expect.anything());
  });

  it("calls mobile_recover_connection before reload_window on mobile and stops on recovery error", async () => {
    const reload = vi.fn();
    const original = window.location;
    Object.defineProperty(window, "location", {
      value: { ...original, reload },
      configurable: true,
      writable: true,
    });
    const order: string[] = [];
    const invoke = vi.fn(async (cmd: string): Promise<unknown> => {
      order.push(cmd);
      if (cmd === "native_vocabulary") {
        return {
          version: "0.137.0",
          build: "test",
          commands: ["native_vocabulary", "mobile_recover_connection", "reload_window"],
        };
      }
      return undefined;
    });
    Object.defineProperty(window, "__TAURI_INTERNALS__", {
      value: { invoke },
      configurable: true,
    });
    try {
      await reloadLauncher();
      expect(order).toEqual(["native_vocabulary", "mobile_recover_connection", "reload_window"]);
      expect(reload).not.toHaveBeenCalled();

      // Any resolved outcome (recovered or tooSoon) must proceed to reload_window.
      for (const outcome of ["recovered", "tooSoon"] as const) {
        order.length = 0;
        invoke.mockImplementation(async (cmd: string) => {
          order.push(cmd);
          if (cmd === "mobile_recover_connection") return { outcome };
          return undefined;
        });
        await reloadLauncher();
        expect(order, `resolved outcome ${outcome} must proceed to reload_window`).toEqual([
          "mobile_recover_connection",
          "reload_window",
        ]);
      }

      invoke.mockImplementation(async (cmd: string) => {
        if (cmd === "mobile_recover_connection") throw new Error("port collision");
        return undefined;
      });
      await expect(reloadLauncher()).rejects.toThrow("port collision");
      expect(reload).not.toHaveBeenCalled();
    } finally {
      Object.defineProperty(window, "location", { value: original, configurable: true, writable: true });
    }
  });
});
