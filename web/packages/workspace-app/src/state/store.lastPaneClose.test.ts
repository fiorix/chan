// @vitest-environment jsdom

import { flushSync, mount, unmount } from "svelte";
import { afterEach, expect, test, vi } from "vitest";

vi.mock("../api/desktop", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../api/desktop")>()),
  isTauriDesktop: () => false,
}));

vi.mock("../api/libraryCommand", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../api/libraryCommand")>()),
  closeCurrentLibraryWindow: vi.fn(async () => {}),
}));

import { sessionWindowId } from "../api/client";
import { closeCurrentLibraryWindow } from "../api/libraryCommand";
import SessionEndedOverlay from "../components/SessionEndedOverlay.svelte";
import { __testResetSessionDiscarded, closeWindowFromLastPane, onWatchEvent } from "./store.svelte";
import { __resetWindowLifecycle, windowLifecycle } from "./windowLifecycle.svelte";

let view: Record<string, unknown> | null = null;

afterEach(async () => {
  if (view) await unmount(view);
  view = null;
  __resetWindowLifecycle();
  __testResetSessionDiscarded();
  vi.restoreAllMocks();
  document.body.innerHTML = "";
});

test.each(["session", "library"] as const)(
  "a self-close keeps its wording when the discard frame arrives before the %s discard request settles",
  async (pending) => {
    const target = document.body.appendChild(document.createElement("div"));
    view = mount(SessionEndedOverlay, { target });
    const close = vi.spyOn(window, "close").mockImplementation(() => {});
    let release = () => {};
    const held = new Promise<void>((resolve) => { release = resolve; });
    vi.mocked(closeCurrentLibraryWindow).mockReturnValueOnce(pending === "library" ? held : Promise.resolve());
    const closing = closeWindowFromLastPane({
      movedOut: null,
      discard: () => pending === "session" ? held : Promise.resolve(),
    });

    try {
      onWatchEvent({ type: "window_command", window_id: sessionWindowId(), command: "window_discarded" });
      flushSync();

      expect(target.querySelector('[data-cover="session-ended"]')).toBeNull();
      expect(target.querySelector("button.close")).toBeNull();
      expect(close).not.toHaveBeenCalled();
    } finally {
      release();
      await closing;
    }

    flushSync();
    expect(target.querySelector(".title")?.textContent).toBe("window closed");
    expect(target.querySelector(".subline")?.textContent).toBe(
      "this window and its terminals were closed; it cannot be reopened",
    );
    expect(close).toHaveBeenCalledTimes(1);
  },
);

test("a stalled self-close keeps its cover down until the discard wait elapses", async () => {
  vi.useFakeTimers();
  try {
    const target = document.body.appendChild(document.createElement("div"));
    view = mount(SessionEndedOverlay, { target });
    const close = vi.spyOn(window, "close").mockImplementation(() => {});
    const never = new Promise<void>(() => {});
    vi.mocked(closeCurrentLibraryWindow).mockReturnValueOnce(never);
    const closing = closeWindowFromLastPane({ movedOut: null, discard: () => never });

    flushSync();
    await vi.advanceTimersByTimeAsync(2_999);
    flushSync();
    expect(target.querySelector('[data-cover="session-ended"]')).toBeNull();
    expect(target.querySelector("button.close")).toBeNull();
    expect(close).not.toHaveBeenCalled();

    await vi.advanceTimersByTimeAsync(1);
    await closing;
    flushSync();
    expect(target.querySelector(".title")?.textContent).toBe("window closed");
    expect(target.querySelector("button.close")).not.toBeNull();
    expect(close).toHaveBeenCalledTimes(1);
    onWatchEvent({ type: "window_command", window_id: sessionWindowId(), command: "window_discarded" });
    flushSync();
    expect(target.querySelector(".title")?.textContent).toBe("window closed");
  } finally {
    vi.useRealTimers();
  }
});

test.each(["session", "library"] as const)(
  "a %s discard that throws synchronously does not leave the pending self-close mark set",
  async (throwing) => {
    const target = document.body.appendChild(document.createElement("div"));
    view = mount(SessionEndedOverlay, { target });
    const close = vi.spyOn(window, "close").mockImplementation(() => {});
    if (throwing === "library") {
      vi.mocked(closeCurrentLibraryWindow).mockImplementationOnce(() => {
        throw new Error("thrown before any request");
      });
    }

    await expect(
      closeWindowFromLastPane({
        movedOut: null,
        discard:
          throwing === "session"
            ? () => {
                throw new Error("thrown before any request");
              }
            : async () => {},
      }),
    ).rejects.toThrow("thrown before any request");
    flushSync();

    expect(windowLifecycle.ended).toBeNull();
    expect(target.querySelector('[data-cover="session-ended"]')).toBeNull();
    expect(close).not.toHaveBeenCalled();

    onWatchEvent({ type: "window_command", window_id: sessionWindowId(), command: "window_hidden" });
    flushSync();
    expect(target.querySelector(".title")?.textContent).toBe("hidden by the session leader");

    onWatchEvent({ type: "window_command", window_id: sessionWindowId(), command: "window_discarded" });
    flushSync();
    expect(target.querySelector(".title")?.textContent).toBe("closed by the session leader");
  },
);
