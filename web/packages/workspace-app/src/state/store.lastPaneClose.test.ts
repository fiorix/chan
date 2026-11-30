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
import { __resetWindowLifecycle } from "./windowLifecycle.svelte";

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
  "a self-close keeps its cover when the discard frame arrives before the %s DELETE settles",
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

      expect(target.querySelector(".title")?.textContent).toBe("window closed");
      expect(target.querySelector(".subline")?.textContent).toBe(
        "this window and its terminals were closed; it cannot be reopened",
      );
      expect(close).not.toHaveBeenCalled();
    } finally {
      release();
      await closing;
    }

    flushSync();
    expect(target.querySelector(".title")?.textContent).toBe("window closed");
    expect(close).toHaveBeenCalledTimes(1);
  },
);
