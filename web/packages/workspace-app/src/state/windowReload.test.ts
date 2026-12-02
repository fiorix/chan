// @vitest-environment jsdom

// Reload-boundary departure hooks: verify windowReload.ts flushes editor
// recovery copies, layout hash, and session state (flushSessionSaveOnExit)
// in order at the reload boundary without blocking reload on failure, without
// writing into a discarded window, and only after mobile recovery succeeds.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import { json, recordRequests, stopRecordingRequests } from "../__tests__/fetch";
import { fileTab, resetLayout } from "../__tests__/tabs";
import { sessionWindowId } from "../api/client";
import { reloadWindow } from "../api/desktop";
import { resetHostVocabularyForTests } from "../api/nativeVocabulary";
import { runBeforeReloadHooks, runPreRecoveryFlushHooks } from "../api/reloadHooks";
import "./windowReload";
import {
  __testResetSessionDiscarded,
  __testResetSessionWrites,
  __testSetBootstrapHydrated,
  __testSetSessionLoad,
  discardWindowSessionLocal,
  isWindowDiscardedByLibrary,
  onWatchEvent,
  recoverFailedWindowClose,
  scheduleSessionSave,
} from "./store.svelte";
import { __resetWindowLifecycle } from "./windowLifecycle.svelte";
import { registerPendingEditFlush } from "./tabs.svelte";

type W = Window & typeof globalThis & { __TAURI_INTERNALS__?: unknown };

let requests: ReturnType<typeof recordRequests>;
let originalLocation: Location;
let locationReload: ReturnType<typeof vi.fn>;

function sessionRequests(method: string) {
  return requests.filter((r) => r.path === "/api/session" && r.method === method);
}

beforeEach(() => {
  vi.useFakeTimers();
  originalLocation = window.location;
  locationReload = vi.fn();
  Object.defineProperty(window, "location", {
    configurable: true,
    value: {
      href: "http://localhost:3000/?w=reload-exit",
      origin: "http://localhost:3000",
      pathname: "/",
      search: "?w=reload-exit",
      hash: "",
      reload: locationReload,
    },
  });
  window.history.replaceState({}, "", "/?w=reload-exit");
  sessionStorage.clear();
  localStorage.clear();
  resetHostVocabularyForTests();
  __resetWindowLifecycle();
  __testResetSessionDiscarded();
  __testResetSessionWrites();
  __testSetBootstrapHydrated(true);
  __testSetSessionLoad(true);
  resetLayout([fileTab({ id: "t1", path: "notes/a.md", content: "hello", saved: "hello" })]);
  requests = recordRequests((request) => {
    if (request.path === "/api/session") return new Response(null, { status: 204 });
    return json({});
  });
});

afterEach(() => {
  stopRecordingRequests();
  __testResetSessionWrites();
  __testResetSessionDiscarded();
  __resetWindowLifecycle();
  delete (window as W).__TAURI_INTERNALS__;
  Object.defineProperty(window, "location", {
    configurable: true,
    value: originalLocation,
  });
  resetHostVocabularyForTests();
  vi.restoreAllMocks();
  vi.useRealTimers();
});

describe("windowReload departure hooks", () => {
  test("flushes editor edits, layout hash, and keepalive session PUT in order before reload_window", async () => {
    const order: string[] = [];
    const unregisterEdit = registerPendingEditFlush("t1", () => {
      order.push("editor-flush");
    });
    const replaceSpy = vi.spyOn(window.history, "replaceState").mockImplementation((...args) => {
      order.push("hash-persist");
      return History.prototype.replaceState.apply(window.history, args);
    });
    stopRecordingRequests();
    const fetchSpy = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      if (url.includes("/api/session") && init?.method === "PUT") {
        order.push("session-put");
      }
      return new Response(null, { status: 204 });
    });
    vi.stubGlobal("fetch", fetchSpy);

    const invoke = vi.fn(async (cmd: string) => {
      order.push(cmd);
      return undefined;
    });
    (window as W).__TAURI_INTERNALS__ = { invoke };

    try {
      scheduleSessionSave();
      await reloadWindow();

      expect(order).toEqual(["editor-flush", "hash-persist", "session-put", "reload_window"]);
      const putCall = fetchSpy.mock.calls.find(
        ([input, init]) => String(input).includes("/api/session") && init?.method === "PUT",
      );
      expect(putCall).toBeDefined();
      expect(putCall?.[1]?.keepalive).toBe(true);
      expect(String(putCall?.[1]?.body)).toContain("notes/a.md");
      expect(sessionStorage.getItem(`chan.layout.ownReload:${sessionWindowId()}`)).toBe("1");
    } finally {
      unregisterEdit();
      replaceSpy.mockRestore();
      vi.unstubAllGlobals();
    }
  });

  test("a throwing hash write or session flush never blocks reload_window", async () => {
    vi.spyOn(console, "error").mockImplementation(() => {});
    const replaceSpy = vi.spyOn(window.history, "replaceState").mockImplementation(() => {
      throw new Error("hash write failed");
    });
    stopRecordingRequests();
    const fetchSpy = vi.fn(() => {
      throw new Error("sync fetch failure");
    });
    vi.stubGlobal("fetch", fetchSpy);
    const invoke = vi.fn(async () => undefined);
    (window as W).__TAURI_INTERNALS__ = { invoke };

    try {
      // Clear any hash-write cooldown left by an earlier test so replaceState actually runs.
      vi.advanceTimersByTime(15_000);
      scheduleSessionSave();
      await expect(reloadWindow()).resolves.toBeUndefined();

      expect(replaceSpy).toHaveBeenCalled();
      expect(fetchSpy).toHaveBeenCalled();
      expect(invoke).toHaveBeenCalledWith("reload_window", { tokenStored: false });
    } finally {
      replaceSpy.mockRestore();
      vi.unstubAllGlobals();
    }
  });

  test("does not save a discarded window on reload", async () => {
    const invoke = vi.fn(async () => undefined);
    (window as W).__TAURI_INTERNALS__ = { invoke };

    discardWindowSessionLocal();
    await reloadWindow();

    expect(sessionRequests("PUT")).toHaveLength(0);
    expect(sessionRequests("DELETE")).toHaveLength(0);
    expect(invoke).toHaveBeenCalledWith("reload_window", { tokenStored: false });
  });

  test("on mobile, skips session exit flush when recovery rejects and runs it after recovery resolves before reload_window", async () => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const order: string[] = [];
    const unregisterEdit = registerPendingEditFlush("t1", () => {
      order.push("editor-flush");
    });
    stopRecordingRequests();
    const fetchSpy = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      if (url.includes("/api/session") && init?.method === "PUT") {
        order.push("session-put");
      }
      return new Response(null, { status: 204 });
    });
    vi.stubGlobal("fetch", fetchSpy);

    let failRecovery = true;
    let outcome: "recovered" | "tooSoon" = "recovered";
    const invoke = vi.fn(async (cmd: string): Promise<unknown> => {
      order.push(cmd);
      if (cmd === "native_vocabulary") {
        return {
          version: "0.137.0",
          build: "mobile-test",
          commands: ["native_vocabulary", "mobile_recover_connection", "reload_window"],
        };
      }
      if (cmd === "mobile_recover_connection") {
        if (failRecovery) throw new Error("tunnel offline");
        return { outcome };
      }
      return undefined;
    });
    (window as W).__TAURI_INTERNALS__ = { invoke };

    try {
      // Trigger vocabulary fetch once so mobile_recover_connection is advertised.
      Object.defineProperty(navigator, "userAgent", {
        configurable: true,
        value: "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X)",
      });
      scheduleSessionSave();

      // Rejected recovery: pre-recovery editor flush runs, session PUT does NOT run.
      await expect(reloadWindow()).rejects.toThrow("tunnel offline");
      expect(order).toEqual(["native_vocabulary", "editor-flush", "mobile_recover_connection"]);
      expect(sessionStorage.getItem(`chan.layout.ownReload:${sessionWindowId()}`)).toBeNull();

      // Resolved recovery ("recovered"): session PUT runs after recovery and before reload_window.
      failRecovery = false;
      order.length = 0;
      await reloadWindow();
      expect(order).toEqual([
        "editor-flush",
        "mobile_recover_connection",
        "editor-flush",
        "session-put",
        "reload_window",
      ]);

      // Resolved recovery ("tooSoon") with a changed layout also flushes before reload_window.
      outcome = "tooSoon";
      order.length = 0;
      resetLayout([fileTab({ id: "t2", path: "notes/b.md", content: "next", saved: "next" })]);
      await reloadWindow();
      expect(order).toEqual([
        "editor-flush",
        "mobile_recover_connection",
        "editor-flush",
        "session-put",
        "reload_window",
      ]);
    } finally {
      unregisterEdit();
      vi.unstubAllGlobals();
    }
  });

  test.each(["mobile-tauri", "browser"] as const)(
    "a library-discarded window never reloads, runs recovery, or writes on exit (%s)",
    async (mode) => {
      const editorFlush = vi.fn();
      const unregisterEdit = registerPendingEditFlush("t1", editorFlush);
      const replaceSpy = vi.spyOn(window.history, "replaceState");
      const storageWrites = vi.spyOn(Storage.prototype, "setItem");
      const invoke = vi.fn(async (cmd: string): Promise<unknown> => {
        if (cmd === "native_vocabulary") {
          return {
            version: "0.137.0",
            build: "mobile-test",
            commands: ["native_vocabulary", "mobile_recover_connection", "reload_window"],
          };
        }
        return undefined;
      });
      if (mode === "mobile-tauri") {
        (window as W).__TAURI_INTERNALS__ = { invoke };
        Object.defineProperty(navigator, "userAgent", {
          configurable: true,
          value: "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X)",
        });
      }

      try {
        onWatchEvent({
          type: "window_command",
          window_id: sessionWindowId(),
          command: "window_discarded",
        });
        // Even if a racing failed close clears local sessionDiscarded, the
        // library discard latch remains permanently set.
        recoverFailedWindowClose("navigation failed");
        expect(isWindowDiscardedByLibrary()).toBe(true);

        replaceSpy.mockClear();
        storageWrites.mockClear();
        invoke.mockClear();
        scheduleSessionSave();

        await reloadWindow();

        expect(editorFlush).not.toHaveBeenCalled();
        expect(invoke).not.toHaveBeenCalled();
        expect(locationReload).not.toHaveBeenCalled();
        expect(replaceSpy).not.toHaveBeenCalled();
        expect(storageWrites).not.toHaveBeenCalled();
        expect(sessionRequests("PUT")).toHaveLength(0);
        expect(sessionRequests("DELETE")).toHaveLength(0);
        expect(sessionStorage.getItem(`chan.layout.ownReload:${sessionWindowId()}`)).toBeNull();
        expect(sessionStorage.getItem(`chan.layout.reload:${sessionWindowId()}`)).toBeNull();
      } finally {
        unregisterEdit();
      }
    },
  );

  test("window_discarded arriving during mobile_recover_connection cancels departure hooks and reload", async () => {
    const editorFlush = vi.fn();
    const unregisterEdit = registerPendingEditFlush("t1", editorFlush);
    let finishRecovery!: () => void;
    const invoke = vi.fn(async (cmd: string): Promise<unknown> => {
      if (cmd === "native_vocabulary") {
        return {
          version: "0.137.0",
          build: "mobile-test",
          commands: ["native_vocabulary", "mobile_recover_connection", "reload_window"],
        };
      }
      if (cmd === "mobile_recover_connection") {
        return await new Promise<{ outcome: "recovered" }>((resolve) => {
          finishRecovery = () => resolve({ outcome: "recovered" });
        });
      }
      return undefined;
    });
    (window as W).__TAURI_INTERNALS__ = { invoke };
    Object.defineProperty(navigator, "userAgent", {
      configurable: true,
      value: "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X)",
    });

    try {
      scheduleSessionSave();
      const pending = reloadWindow();
      await vi.waitFor(() => expect(finishRecovery).toBeDefined());
      // Pre-recovery editor flush ran before discard arrived.
      expect(editorFlush).toHaveBeenCalledTimes(1);

      // Library discard arrives while recovery is in flight.
      onWatchEvent({
        type: "window_command",
        window_id: sessionWindowId(),
        command: "window_discarded",
      });
      recoverFailedWindowClose("navigation failed");

      finishRecovery();
      await pending;

      // No departure editor flush, no session write, no ownReload, no reload_window.
      expect(editorFlush).toHaveBeenCalledTimes(1);
      expect(invoke.mock.calls.some(([cmd]) => cmd === "reload_window")).toBe(false);
      expect(locationReload).not.toHaveBeenCalled();
      expect(sessionRequests("PUT")).toHaveLength(0);
      expect(sessionStorage.getItem(`chan.layout.ownReload:${sessionWindowId()}`)).toBeNull();
    } finally {
      unregisterEdit();
    }
  });

  test("direct pre-recovery and departure reload hooks write nothing after window_discarded", () => {
    const editorFlush = vi.fn();
    const unregisterEdit = registerPendingEditFlush("t1", editorFlush);
    const replaceSpy = vi.spyOn(window.history, "replaceState");
    const storageWrites = vi.spyOn(Storage.prototype, "setItem");

    try {
      onWatchEvent({
        type: "window_command",
        window_id: sessionWindowId(),
        command: "window_discarded",
      });
      recoverFailedWindowClose("navigation failed");

      vi.advanceTimersByTime(15_000);
      replaceSpy.mockClear();
      storageWrites.mockClear();
      scheduleSessionSave();

      runPreRecoveryFlushHooks();
      runBeforeReloadHooks();

      expect(editorFlush).not.toHaveBeenCalled();
      expect(replaceSpy).not.toHaveBeenCalled();
      expect(storageWrites).not.toHaveBeenCalled();
      expect(sessionRequests("PUT")).toHaveLength(0);
    } finally {
      unregisterEdit();
    }
  });

  test("window_discarded arriving while native_vocabulary is pending cancels recovery, hooks, and reload", async () => {
    const editorFlush = vi.fn();
    const unregisterEdit = registerPendingEditFlush("t1", editorFlush);
    const vocabResolvers: Array<(v: unknown) => void> = [];
    const invoke = vi.fn(async (cmd: string): Promise<unknown> => {
      if (cmd === "native_vocabulary") {
        return await new Promise((resolve) => {
          vocabResolvers.push(resolve);
        });
      }
      return undefined;
    });
    (window as W).__TAURI_INTERNALS__ = { invoke };
    Object.defineProperty(navigator, "userAgent", {
      configurable: true,
      value: "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X)",
    });

    try {
      scheduleSessionSave();
      const pending = reloadWindow();
      await vi.waitFor(() => expect(vocabResolvers.length).toBeGreaterThanOrEqual(1));

      onWatchEvent({
        type: "window_command",
        window_id: sessionWindowId(),
        command: "window_discarded",
      });
      recoverFailedWindowClose("navigation failed");

      const vocab = {
        version: "0.137.0",
        build: "mobile-test",
        commands: ["native_vocabulary", "mobile_recover_connection", "reload_window"],
      };
      for (const resolve of vocabResolvers.splice(0)) resolve(vocab);
      await pending;

      expect(editorFlush).not.toHaveBeenCalled();
      expect(invoke.mock.calls.some(([cmd]) => cmd === "mobile_recover_connection")).toBe(false);
      expect(invoke.mock.calls.some(([cmd]) => cmd === "reload_window")).toBe(false);
      expect(locationReload).not.toHaveBeenCalled();
      expect(sessionRequests("PUT")).toHaveLength(0);
      expect(sessionStorage.getItem(`chan.layout.ownReload:${sessionWindowId()}`)).toBeNull();
    } finally {
      unregisterEdit();
    }
  });

  test("window_discarded arriving while mobile_recover_connection rejects settles quietly without throwing or reloading", async () => {
    const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => {});
    const editorFlush = vi.fn();
    const unregisterEdit = registerPendingEditFlush("t1", editorFlush);
    let rejectRecovery!: (err: Error) => void;
    const invoke = vi.fn(async (cmd: string): Promise<unknown> => {
      if (cmd === "native_vocabulary") {
        return {
          version: "0.137.0",
          build: "mobile-test",
          commands: ["native_vocabulary", "mobile_recover_connection", "reload_window"],
        };
      }
      if (cmd === "mobile_recover_connection") {
        return await new Promise<void>((_resolve, reject) => {
          rejectRecovery = reject;
        });
      }
      return undefined;
    });
    (window as W).__TAURI_INTERNALS__ = { invoke };
    Object.defineProperty(navigator, "userAgent", {
      configurable: true,
      value: "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X)",
    });

    try {
      scheduleSessionSave();
      const pending = reloadWindow();
      await vi.waitFor(() => expect(rejectRecovery).toBeDefined());
      expect(editorFlush).toHaveBeenCalledTimes(1);

      onWatchEvent({
        type: "window_command",
        window_id: sessionWindowId(),
        command: "window_discarded",
      });
      recoverFailedWindowClose("navigation failed");

      rejectRecovery(new Error("tunnel offline"));
      await expect(pending).resolves.toBeUndefined();

      expect(editorFlush).toHaveBeenCalledTimes(1);
      expect(warnSpy).not.toHaveBeenCalled();
      expect(invoke.mock.calls.some(([cmd]) => cmd === "reload_window")).toBe(false);
      expect(locationReload).not.toHaveBeenCalled();
      expect(sessionRequests("PUT")).toHaveLength(0);
      expect(sessionStorage.getItem(`chan.layout.ownReload:${sessionWindowId()}`)).toBeNull();
    } finally {
      unregisterEdit();
    }
  });

  test("window_discarded arriving while reload_window is in flight and fails refuses fallback location.reload", async () => {
    const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => {});
    let rejectReload!: (err: Error) => void;
    const invoke = vi.fn(async (cmd: string): Promise<unknown> => {
      if (cmd === "reload_window") {
        return await new Promise<void>((_resolve, reject) => {
          rejectReload = reject;
        });
      }
      return undefined;
    });
    (window as W).__TAURI_INTERNALS__ = { invoke };

    scheduleSessionSave();
    const pending = reloadWindow();
    await vi.waitFor(() => expect(rejectReload).toBeDefined());
    // Departure flush already ran before reload_window was invoked.
    expect(sessionRequests("PUT")).toHaveLength(1);
    expect(sessionRequests("DELETE")).toHaveLength(0);

    onWatchEvent({
      type: "window_command",
      window_id: sessionWindowId(),
      command: "window_discarded",
    });
    recoverFailedWindowClose("navigation failed");

    rejectReload(new Error("webview reload failed"));
    await expect(pending).resolves.toBeUndefined();

    // After the discard frame: no fallback location.reload, no extra PUT/DELETE.
    expect(locationReload).not.toHaveBeenCalled();
    expect(warnSpy).not.toHaveBeenCalled();
    expect(sessionRequests("PUT")).toHaveLength(1);
    expect(sessionRequests("DELETE")).toHaveLength(0);
  });
});
