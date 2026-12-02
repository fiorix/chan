// @vitest-environment jsdom

// Real-discard tests for requestCloseWindow()'s older-shell mobile fallback
// (kept separate from desktop.test.ts, which mocks ./libraryCommand).

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import { requestCloseWindow } from "./desktop";
import { resetScopedLibraryCapability } from "./libraryCommand";
import { resetHostVocabularyForTests } from "./nativeVocabulary";
import { setFetchImpl } from "./transport";

type W = Window & typeof globalThis & { __TAURI_INTERNALS__?: unknown };

function setTauriInternals(invoke: (cmd: string, args?: unknown) => Promise<unknown>): void {
  Object.defineProperty(window, "__TAURI_INTERNALS__", {
    configurable: true,
    value: { invoke },
  });
}

function clearTauriGlobals(): void {
  delete (window as W).__TAURI_INTERNALS__;
}

beforeEach(() => {
  clearTauriGlobals();
  resetHostVocabularyForTests();
  resetScopedLibraryCapability();
  setFetchImpl(null);
});

afterEach(() => {
  clearTauriGlobals();
  resetHostVocabularyForTests();
  resetScopedLibraryCapability();
  setFetchImpl(null);
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe("requestCloseWindow older-shell mobile fallback (real library discard)", () => {
  test("discards first, bounds an unanswered discard to 1500 ms, then returns to Computers with ok: true", async () => {
    vi.useFakeTimers();
    const order: string[] = [];
    let aborted = false;
    setTauriInternals(async (cmd: string) => {
      order.push(cmd);
      if (cmd === "request_close_window") {
        throw "Command request_close_window not allowed by ACL";
      }
      if (cmd === "native_vocabulary") {
        return { version: "0.136.0", build: "test", commands: ["mobile_back_to_computers"] };
      }
      if (cmd === "mobile_back_to_computers") {
        return undefined;
      }
      throw new Error(`unexpected ${cmd}`);
    });
    setFetchImpl((_url, init) => {
      order.push("library_fetch");
      return new Promise((_resolve, reject) => {
        init?.signal?.addEventListener("abort", () => {
          aborted = true;
          reject(new DOMException("Aborted", "AbortError"));
        });
      });
    });

    let result: Awaited<ReturnType<typeof requestCloseWindow>> | null = null;
    const pending = requestCloseWindow().then((r) => {
      result = r;
    });

    // Discard starts first; Computers navigation waits for the discard bound.
    await vi.advanceTimersByTimeAsync(1499);
    expect(order).toEqual(["request_close_window", "native_vocabulary", "library_fetch"]);
    expect(result).toBeNull();
    expect(aborted).toBe(false);

    // At 1500 ms the bound aborts the hung discard and returns to Computers.
    await vi.advanceTimersByTimeAsync(1);
    expect(aborted).toBe(true);
    expect(result).toEqual({ ok: true });
    await pending;
    expect(order).toEqual([
      "request_close_window",
      "native_vocabulary",
      "library_fetch",
      "mobile_back_to_computers",
    ]);
  });

  test("an unanswered discard followed by a failed return to Computers settles within 1500 ms and reports the reason", async () => {
    vi.useFakeTimers();
    vi.spyOn(console, "warn").mockImplementation(() => {});
    setTauriInternals(async (cmd: string) => {
      if (cmd === "request_close_window") {
        throw "Command request_close_window not allowed by ACL";
      }
      if (cmd === "native_vocabulary") {
        return { version: "0.136.0", build: "test", commands: ["mobile_back_to_computers"] };
      }
      if (cmd === "mobile_back_to_computers") {
        throw "  navigation failed  ";
      }
      throw new Error(`unexpected ${cmd}`);
    });
    setFetchImpl((_url, init) => {
      return new Promise((_resolve, reject) => {
        init?.signal?.addEventListener("abort", () => {
          reject(new DOMException("Aborted", "AbortError"));
        });
      });
    });

    let result: Awaited<ReturnType<typeof requestCloseWindow>> | null = null;
    const pending = requestCloseWindow().then((r) => {
      result = r;
    });

    await vi.advanceTimersByTimeAsync(1500);
    expect(result).toEqual({ ok: false, reason: "navigation failed" });
    await pending;
  });

  test.each(["network error", "HTTP 500 on action"] as const)(
    "a rejected discard (%s) still returns to Computers and resolves ok: true",
    async (kind) => {
      const order: string[] = [];
      setTauriInternals(async (cmd: string) => {
        order.push(cmd);
        if (cmd === "request_close_window") {
          throw "Command request_close_window not allowed by ACL";
        }
        if (cmd === "native_vocabulary") {
          return { version: "0.136.0", build: "test", commands: ["mobile_back_to_computers"] };
        }
        if (cmd === "mobile_back_to_computers") {
          return undefined;
        }
        throw new Error(`unexpected ${cmd}`);
      });
      setFetchImpl(async (url) => {
        order.push(`library_fetch:${url}`);
        if (kind === "network error") {
          throw new TypeError("Failed to fetch");
        }
        if (url.endsWith("/api/library/command-capabilities")) {
          return new Response(JSON.stringify({ token: "cap-1", expires_in_seconds: 300 }), {
            status: 200,
            headers: { "content-type": "application/json" },
          });
        }
        return new Response(JSON.stringify({ error: "discard failed" }), {
          status: 500,
          headers: { "content-type": "application/json" },
        });
      });

      await expect(requestCloseWindow()).resolves.toEqual({ ok: true });
      const expectedFetches =
        kind === "network error"
          ? ["library_fetch:/api/library/command-capabilities"]
          : [
              "library_fetch:/api/library/command-capabilities",
              "library_fetch:/api/library/command-capabilities/cap-1/actions",
            ];
      expect(order).toEqual([
        "request_close_window",
        "native_vocabulary",
        ...expectedFetches,
        "mobile_back_to_computers",
      ]);
    },
  );
});
