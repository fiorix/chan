// @vitest-environment jsdom

// Disconnected launcher state: rejected loopback/network fetches ("Load failed"
// on WebKit/iOS, "Failed to fetch" on Chromium/Android) enter a single
// disconnected state instead of popping a raw error bubble on every click,
// while logging the real error and letting Retry recover via mobile IPC when
// available.

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { backend } from "../api/backend";
import { ApiError } from "../api/library";
import { clearNotices, notices } from "./notices.svelte";
import {
  clearError,
  library,
  loadLibrary,
  reportError,
  stopWatching,
} from "./library.svelte";
import { installUnhandledRejectionNotice } from "./unhandledRejection.svelte";

beforeEach(() => {
  stopWatching();
  clearNotices();
  clearError();
  library.error = null;
});

afterEach(() => {
  stopWatching();
  clearNotices();
  clearError();
  vi.restoreAllMocks();
});

describe("launcher disconnected state on transport fetch failures", () => {
  it.each([
    ["WebKit iOS Load failed", new TypeError("Load failed")],
    ["Chromium Android Failed to fetch", new TypeError("Failed to fetch")],
    ["Firefox NetworkError", new TypeError("NetworkError when attempting to fetch resource.")],
    ["wrapped CommandLauncher Load failed", new Error("Connect: Load failed")],
  ])("suppresses raw error bubbles and logs the real error for %s", (_label, err) => {
    const consoleErr = vi.spyOn(console, "error").mockImplementation(() => {});

    reportError(err);
    reportError(err);

    expect(
      notices.items,
      "repeated disconnected clicks must not pop raw Load failed / Failed to fetch bubbles",
    ).toEqual([]);
    expect((library as { disconnected?: boolean }).disconnected).toBe(true);
    expect(consoleErr).toHaveBeenCalled();
  });

  it("still raises a normal error bubble for HTTP ApiError responses even when their message matches fetch failure text", () => {
    reportError(new ApiError(500, "backend exploded"));
    reportError(new ApiError(502, "Load failed"));
    reportError(new ApiError(503, "Failed to fetch"));

    expect(notices.items).toHaveLength(3);
    expect(notices.items[0]!.message).toContain("backend exploded");
    expect(notices.items[1]!.message).toContain("Load failed");
    expect(notices.items[2]!.message).toContain("Failed to fetch");
    expect((library as { disconnected?: boolean }).disconnected ?? false).toBe(false);
  });

  it("does not misclassify native iOS offline wording as a browser fetch disconnect", () => {
    reportError(new Error("The Internet connection appears to be offline."));

    expect(notices.items).toHaveLength(1);
    expect(notices.items[0]!.message).toContain("offline");
    expect((library as { disconnected?: boolean }).disconnected ?? false).toBe(false);
  });

  it("routes unhandled Load failed rejections into disconnected state without popping a bubble", () => {
    const consoleErr = vi.spyOn(console, "error").mockImplementation(() => {});
    const uninstall = installUnhandledRejectionNotice();
    try {
      window.dispatchEvent(
        new PromiseRejectionEvent("unhandledrejection", {
          promise: Promise.resolve() as unknown as Promise<unknown>,
          reason: new TypeError("Load failed"),
        }),
      );
      expect(notices.items).toEqual([]);
      expect((library as { disconnected?: boolean }).disconnected).toBe(true);
      expect(consoleErr).toHaveBeenCalled();
    } finally {
      uninstall();
    }
  });

  it("enters disconnected state on loadLibrary fetch failure and clears once loadLibrary succeeds", async () => {
    vi.spyOn(console, "error").mockImplementation(() => {});
    const listWs = vi
      .spyOn(backend, "listWorkspaces")
      .mockRejectedValueOnce(new TypeError("Load failed"))
      .mockResolvedValueOnce([]);
    const listDs = vi.spyOn(backend, "listDevservers").mockResolvedValue([]);
    const listGw = vi.spyOn(backend, "listGateways").mockResolvedValue([]);
    const watch = vi.spyOn(backend, "watchWindows").mockImplementation(() => () => {});
    try {
      await loadLibrary();
      expect((library as { disconnected?: boolean }).disconnected).toBe(true);
      expect(notices.items).toEqual([]);

      await loadLibrary();
      expect((library as { disconnected?: boolean }).disconnected).toBe(false);
    } finally {
      listWs.mockRestore();
      listDs.mockRestore();
      listGw.mockRestore();
      watch.mockRestore();
    }
  });
});
