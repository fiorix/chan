// @vitest-environment jsdom
//
// What a file move leaves in the status pill. A success that rewrote links
// says so and clears itself, like every other action confirmation; a success
// with nothing to report leaves no status, not even the "Moving..." a slow
// move shows; a failure stays until the user dismisses it.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import { api } from "../api/client";
import { ApiError } from "../api/errors";
import type { MoveResponse } from "../api/types";
import { fileTab, readTab, resetLayout } from "../__tests__/tabs";
import { dismissStatus, fileOps, setTransientStatus, ui } from "./store.svelte";
import { registerLiveSessionKind } from "./tabs.svelte";

/// Every release of a tab's live session, as the session kinds are told.
const releases: { tabId: string; leavingPath: boolean }[] = [];
registerLiveSessionKind({
  save: async () => "classic",
  release: (tabId, _immediate, leavingPath) => { releases.push({ tabId, leavingPath: leavingPath === true }); },
  savePaused: () => false,
  unflushed: () => false,
  fallbackSaved: () => {},
  tookDisk: () => {},
  tookResolution: () => false,
});

function moved(overrides: Partial<MoveResponse> = {}): MoveResponse {
  return { renamed: [["a.md", "b.md"]], rewritten: [], conflicts: [], ...overrides };
}

beforeEach(() => {
  vi.useFakeTimers();
  vi.spyOn(api, "list").mockResolvedValue([]);
  releases.length = 0;
});

afterEach(() => {
  dismissStatus();
  vi.clearAllTimers();
  vi.useRealTimers();
  vi.restoreAllMocks();
  ui.status = null;
  ui.statusKind = null;
});

describe("the status a move leaves", () => {
  test("a move that updated links says so, then clears itself", async () => {
    vi.spyOn(api, "move").mockResolvedValue(moved({ rewritten: ["index.md"] }));
    await fileOps.moveTo("a.md", "b.md");

    expect(ui.status).toBe("Moved 'b.md' (1 link updated)");
    expect(ui.statusKind).toBe("transient");
    await vi.advanceTimersByTimeAsync(3000);
    expect(ui.status).toBeNull();
  });

  test("a slow move with nothing to report shows Moving..., then nothing", async () => {
    let finish: (response: MoveResponse) => void = () => {};
    vi.spyOn(api, "move").mockReturnValue(new Promise((resolve) => (finish = resolve)));
    const move = fileOps.moveTo("a.md", "b.md");
    await vi.advanceTimersByTimeAsync(200);
    expect(ui.status).toBe("Moving...");

    finish(moved());
    await move;
    expect(ui.status).toBeNull();
  });

  test("a failed move stays until it is dismissed", async () => {
    vi.spyOn(api, "move").mockRejectedValue(new Error("permission denied"));
    await fileOps.moveTo("a.md", "b.md");

    expect(ui.status).toBe("move failed: permission denied");
    expect(ui.statusKind).not.toBe("transient");
    await vi.advanceTimersByTimeAsync(10_000);
    expect(ui.status).toBe("move failed: permission denied");
  });
});

// chan-server writes the sessions at a move's sources before it renames, and
// refuses the move while one still holds text it cannot write: nothing moved.
describe("a move the server refuses over edits not yet written", () => {
  const REFUSAL = "nothing was moved: a.md holds edits not yet written to its file; move again once they are saved or its conflict is resolved";
  const refused = () => new ApiError(409, REFUSAL, { error: REFUSAL, code: "unwritten_edits", paths: ["a.md"] });
  const open = () => resetLayout([fileTab({ id: "doc", path: "a.md", content: "hello\ntyped", saved: "hello\ntyped" })]);

  test("a rename: the tab stays at its path with its session, and the status says the server's sentence", async () => {
    open();
    vi.spyOn(api, "move").mockRejectedValue(refused());
    await fileOps.moveTo("a.md", "b.md");

    expect({ path: readTab("doc")?.path, releases, status: ui.status, kind: ui.statusKind }).toEqual({
      path: "a.md", releases: [], status: `move failed: ${REFUSAL}`, kind: null,
    });
  });

  test("a move into a folder: the tab stays at its path with its session, and the status says the server's sentence", async () => {
    open();
    vi.spyOn(api, "fsTransfer").mockRejectedValue(refused());
    const landed = await fileOps.moveManyTo(["a.md"], "notes");

    expect({ landed, path: readTab("doc")?.path, releases, status: ui.status }).toEqual({
      landed: [], path: "a.md", releases: [], status: `move failed: ${REFUSAL}`,
    });
  });

  // A guard: a move the server made takes the tab with the file, and tells
  // the session the tab leaves its path.
  test("a rename the server made: the tab follows the file, and its session is told it leaves the path", async () => {
    open();
    vi.spyOn(api, "move").mockResolvedValue(moved());
    await fileOps.moveTo("a.md", "b.md");

    expect({ path: readTab("doc")?.path, releases }).toEqual({ path: "b.md", releases: [{ tabId: "doc", leavingPath: true }] });
  });
});

test("transient expiry preserves bare replacement text", async () => {
  setTransientStatus("Copied", 1000);
  ui.status = "upload failed";
  await vi.advanceTimersByTimeAsync(1000);
  expect(ui.status, "expiry leaves replacement text").toBe("upload failed");
});

test("a newer transient survives the older deadline", async () => {
  setTransientStatus("Copied", 1000);
  await vi.advanceTimersByTimeAsync(500);
  setTransientStatus("Saved", 1000);
  await vi.advanceTimersByTimeAsync(500);
  expect(ui.status).toBe("Saved");
  await vi.advanceTimersByTimeAsync(500);
  expect(ui.status).toBeNull();
});

test("a stale runnable callback cannot clear a newer transient with the same text", async () => {
  const timer = vi.spyOn(globalThis, "setTimeout");
  setTransientStatus("Copied", 1000);
  const stale = timer.mock.calls.at(-1)![0] as () => void;
  setTransientStatus("Copied", 2000);
  stale();
  expect(ui.status, "stale callback cannot clear a new owner").toBe("Copied");
  await vi.advanceTimersByTimeAsync(2000);
  expect(ui.status).toBeNull();
});

test("Dismiss cancels transient ownership and its pending callback", () => {
  const timer = vi.spyOn(globalThis, "setTimeout");
  setTransientStatus("Copied", 1000);
  const stale = timer.mock.calls.at(-1)![0] as () => void;
  dismissStatus();
  expect(ui.status, "Dismiss clears the owned text").toBeNull();
  expect(ui.statusKind).toBeNull();
  expect(ui.statusAction).toBeNull();
  expect(vi.getTimerCount(), "Dismiss cancels its pending timer").toBe(0);
  ui.status = "Copied";
  ui.statusKind = "transient";
  stale();
  expect(ui.status, "dismissed owner cannot clear later text").toBe("Copied");
});
