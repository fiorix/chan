// @vitest-environment jsdom
//
// What a file move leaves in the status pill. A success that rewrote links
// says so and clears itself, like every other action confirmation; a success
// with nothing to report leaves no status, not even the "Moving..." a slow
// move shows; a failure stays until the user dismisses it.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import { api } from "../api/client";
import { ApiError, UncertainOutcomeError } from "../api/errors";
import type { MoveResponse, TransferResponse } from "../api/types";
import { fileTab, readTab, resetLayout } from "../__tests__/tabs";
import { dismissStatus, fileOps, setTransientStatus, ui } from "./store.svelte";
import { leavesByOwnMove, ownMoveIsOut, registerLiveSessionKind, reloadTabFromDisk } from "./tabs.svelte";

/// Every release of a tab's live session, as the session kinds are told.
const releases: { tabId: string; leavingPath: boolean }[] = [];
/// What the session kinds are told of a move, in order: a tab's session
/// released, and a move of this page's ended, with whether its source still
/// read as leaving at that moment.
const told: string[] = [];
registerLiveSessionKind({
  save: async () => "classic",
  release: (tabId, _immediate, leavingPath) => {
    releases.push({ tabId, leavingPath: leavingPath === true });
    told.push(`released ${tabId}`);
  },
  ownMoveEnded: (source) => { told.push(`ended ${source}${leavesByOwnMove(source) ? ", still leaving" : ""}`); },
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
  told.length = 0;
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

  // The server made the move, and only the listing after its answer failed:
  // a stale view, not a failed move.
  test("a rename the server made whose listing then failed: the tab follows the file, and nothing says the move failed", async () => {
    open();
    vi.spyOn(api, "move").mockResolvedValue(moved());
    vi.spyOn(api, "list").mockRejectedValue(new Error("busy"));
    await fileOps.moveTo("a.md", "b.md");

    expect({ path: readTab("doc")?.path, status: ui.status, releases, told }).toEqual({
      path: "b.md", status: null, releases: [{ tabId: "doc", leavingPath: true }], told: ["released doc", "ended a.md"],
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

describe("a move's sources are leaving by this page's own move while its request is out", () => {
  const open = () => resetLayout([fileTab({ id: "doc", path: "notes/a.md", content: "hello", saved: "hello" })]);
  /// A rename of the file, and a move of its folder into another: the
  /// request held until `answer` or `fail` ends it.
  const MOVES = [
    ["a rename of the file", "notes/a.md", "notes/b.md", () => {
      let answer: (response: MoveResponse) => void = () => {};
      let fail: (reason: Error) => void = () => {};
      vi.spyOn(api, "move").mockReturnValue(new Promise((resolve, reject) => { answer = resolve; fail = reject; }));
      const done = fileOps.moveTo("notes/a.md", "notes/b.md");
      return { done, answer: () => answer(moved({ renamed: [["notes/a.md", "notes/b.md"]] })), fail: (e: Error) => fail(e) };
    }],
    ["a move of its folder", "notes", "docs/notes/a.md", () => {
      let answer: (response: TransferResponse) => void = () => {};
      let fail: (reason: Error) => void = () => {};
      vi.spyOn(api, "fsTransfer").mockReturnValue(new Promise((resolve, reject) => { answer = resolve; fail = reject; }));
      const done = fileOps.moveManyTo(["notes"], "docs");
      return { done, answer: () => answer({ moved: [{ from: "notes", to: "docs/notes" }], skipped: [], conflicts: [] }),
        fail: (e: Error) => fail(e) };
    }],
  ] as const;

  test.each(MOVES)("%s: from the request to the tabs' following of its answer, and the session kinds hear the move's end after the tab left", async (_what, source, landed, send) => {
    open();
    const before = leavesByOwnMove("notes/a.md");
    const move = send();
    await vi.advanceTimersByTimeAsync(0);
    const during = { tab: leavesByOwnMove("notes/a.md"), source: leavesByOwnMove(source), other: leavesByOwnMove("notesx/a.md"), told: [...told] };
    move.answer();
    await move.done;

    expect({ before, during, after: leavesByOwnMove("notes/a.md"), path: readTab("doc")?.path, told }).toEqual({
      before: false, during: { tab: true, source: true, other: false, told: [] }, after: false, path: landed,
      told: ["released doc", `ended ${source}`],
    });
  });

  test.each(MOVES)("%s the server refused or that failed: until that is heard, and the session kinds hear the move's end with the tab where it was", async (_what, source, _landed, send) => {
    open();
    const move = send();
    await vi.advanceTimersByTimeAsync(0);
    const during = leavesByOwnMove("notes/a.md");
    move.fail(new Error("permission denied"));
    await move.done;

    expect({ during, after: leavesByOwnMove("notes/a.md"), path: readTab("doc")?.path, told }).toEqual({
      during: true, after: false, path: "notes/a.md", told: [`ended ${source}`],
    });
  });

  // The page drops the watcher's frames for a path it is moving, so a move
  // that ends with a tab still at its source leaves nobody to say whether
  // that tab's file is there.
  test.each([
    ["got no answer in time, and the file is gone", () => new UncertainOutcomeError("POST", "/api/move", 10_000), false, true],
    ["got no answer in time, and the file is there", () => new UncertainOutcomeError("POST", "/api/move", 10_000), true, false],
    ["failed, and the file is gone", () => new Error("network down"), false, true],
    ["was refused, and the file is there", () => new ApiError(409, "destination exists: notes/b.md"), true, false],
  ] as const)("a rename that %s: a tab with no live session left at the source is asked about at the files route", async (_what, failure, there, missing) => {
    open();
    vi.spyOn(api, "move").mockRejectedValue(failure());
    const read = vi.spyOn(api, "read").mockImplementation(async (path) => {
      if (!there) throw new ApiError(404, `not found: ${path}`);
      return { path, content: "hello", mtime: 1, mtime_ns: "1000000000", writable: true } as Awaited<ReturnType<typeof api.read>>;
    });
    await fileOps.moveTo("notes/a.md", "notes/b.md");
    await vi.advanceTimersByTimeAsync(0);

    expect({ asked: read.mock.calls.map((call) => call[0]), path: readTab("doc")?.path, missing: readTab("doc")?.fileMissing != null,
      text: readTab("doc")?.content }).toEqual({ asked: ["notes/a.md"], path: "notes/a.md", missing, text: "hello" });
  });

  test("a move of a folder that got no answer: the tabs under it are asked about, and no tab elsewhere", async () => {
    resetLayout([
      fileTab({ id: "doc", path: "notes/a.md", content: "hello", saved: "hello" }),
      fileTab({ id: "deep", path: "notes/sub/b.md", content: "there", saved: "there" }),
      fileTab({ id: "other", path: "notesx/c.md", content: "else", saved: "else" }),
    ]);
    vi.spyOn(api, "fsTransfer").mockRejectedValue(new UncertainOutcomeError("POST", "/api/fs/transfer", 10_000));
    const read = vi.spyOn(api, "read").mockRejectedValue(new ApiError(404, "not found"));
    await fileOps.moveManyTo(["notes"], "docs");
    await vi.advanceTimersByTimeAsync(0);

    expect({ asked: read.mock.calls.map((call) => call[0]).sort(),
      missing: ["doc", "deep", "other"].map((id) => readTab(id)?.fileMissing != null) }).toEqual({
      asked: ["notes/a.md", "notes/sub/b.md"], missing: [true, true, false],
    });
  });

  test("a tab a live session holds is not asked about: its session speaks for the path", async () => {
    resetLayout([fileTab({ id: "doc", path: "notes/a.md", content: "hello", saved: "hello", doc: { state: "attached", peers: 0 } })]);
    vi.spyOn(api, "move").mockRejectedValue(new UncertainOutcomeError("POST", "/api/move", 10_000));
    const read = vi.spyOn(api, "read").mockRejectedValue(new ApiError(404, "not found"));
    await fileOps.moveTo("notes/a.md", "notes/b.md");
    await vi.advanceTimersByTimeAsync(0);

    expect({ asked: read.mock.calls.length, missing: readTab("doc")?.fileMissing != null }).toEqual({ asked: 0, missing: false });
  });

  test("a move the page followed asks the files route nothing", async () => {
    open();
    vi.spyOn(api, "move").mockResolvedValue(moved({ renamed: [["notes/a.md", "notes/b.md"]] }));
    const read = vi.spyOn(api, "read").mockRejectedValue(new ApiError(404, "not found"));
    await fileOps.moveTo("notes/a.md", "notes/b.md");
    await vi.advanceTimersByTimeAsync(0);

    expect({ asked: read.mock.calls.length, path: readTab("doc")?.path, missing: readTab("doc")?.fileMissing != null }).toEqual({
      asked: 0, path: "notes/b.md", missing: false,
    });
  });

  test("two moves of one source out at once: the source leaves until the last has ended, and the session kinds hear the end then", () => {
    ownMoveIsOut(["notes/a.md"], true);
    ownMoveIsOut(["notes/a.md"], true);
    ownMoveIsOut(["notes/a.md"], false);
    const afterFirst = { leaving: leavesByOwnMove("notes/a.md"), told: [...told] };
    ownMoveIsOut(["notes/a.md"], false);

    expect({ afterFirst, leaving: leavesByOwnMove("notes/a.md"), told }).toEqual({
      afterFirst: { leaving: true, told: [] }, leaving: false, told: ["ended notes/a.md"],
    });
  });
});

// At a move's answer the file browser ends a word that the file went, heard
// from the path it left while the move was on its way: the file is where the
// move put it. A read that failed is no such word. Its tab holds none of the
// file, and reads as failed until a load gives it the file's text.
describe("a move's answer ends a word that the file went, and not a load's failure", () => {
  /// A rename of the file, and a move of it into a folder: each answered.
  const MOVES = [
    ["a rename of the file", "notes/b.md", () => {
      vi.spyOn(api, "move").mockResolvedValue(moved({ renamed: [["notes/a.md", "notes/b.md"]] }));
      return fileOps.moveTo("notes/a.md", "notes/b.md");
    }],
    ["a move of the file into a folder", "docs/a.md", () => {
      vi.spyOn(api, "fsTransfer").mockResolvedValue({ moved: [{ from: "notes/a.md", to: "docs/a.md" }], skipped: [], conflicts: [] });
      return fileOps.moveManyTo(["notes/a.md"], "docs");
    }],
  ] as const;
  const FAILURE = "the server sent nothing for 30 s";

  test.each(MOVES)("%s: a tab whose first read failed keeps that failure at the new path, until a load gives it the file's text", async (_what, landed, move) => {
    resetLayout([fileTab({ id: "doc", path: "notes/a.md", content: "", saved: "", savedMtime: null })]);
    const stream = vi.spyOn(api, "readStream").mockRejectedValueOnce(new Error(FAILURE));
    await reloadTabFromDisk("doc");
    const failed = readTab("doc")?.error;
    await move();
    const t = readTab("doc")!;
    const followed = { path: t.path, error: t.error, missing: t.fileMissing, text: t.content };
    stream.mockResolvedValueOnce({ path: landed, content: "hello", mtime: 1, mtime_ns: "1000000000", writable: true });
    await reloadTabFromDisk("doc");
    const r = readTab("doc")!;

    expect({ failed, followed, loaded: { error: r.error, text: r.content, saved: r.saved } }).toEqual({
      failed: FAILURE,
      followed: { path: landed, error: FAILURE, missing: null, text: "" },
      loaded: { error: null, text: "hello", saved: "hello" },
    });
  });

  // A guard: a tab the word that the file went had marked missing at the
  // source is not missing the file the move took it with.
  test.each(MOVES)("%s: a tab marked missing at the source is not missing its file at the new path", async (_what, landed, move) => {
    resetLayout([fileTab({ id: "doc", path: "notes/a.md", content: "hello", saved: "hello", fileMissing: { path: "notes/a.md", fragment: null } })]);
    await move();
    const t = readTab("doc")!;

    expect({ path: t.path, missing: t.fileMissing, error: t.error, text: t.content }).toEqual({ path: landed, missing: null, error: null, text: "hello" });
  });

  // The page's own move marks nothing missing while it is on its way, so a
  // tab still missing its file at the answer was missing it before: the file
  // the move brought is another program's, and the tab's text, which may be
  // its only copy, is kept unsaved, so a session or a save meets that file
  // as the conflict. A tab that holds no text has nothing to keep.
  test.each(MOVES)("%s: a tab missing its file before the move keeps its text unsaved at the new path, and one holding none is clean", async (_what, landed, move) => {
    resetLayout([fileTab({ id: "doc", path: "notes/a.md", content: "mine", saved: "mine", fileMissing: { path: "notes/a.md", fragment: null } }),
      fileTab({ id: "empty", path: "notes/a.md", content: "", saved: "", fileMissing: { path: "notes/a.md", fragment: null } })]);
    await move();
    const at = (id: string) => {
      const t = readTab(id)!;
      return { path: t.path, missing: t.fileMissing, text: t.content, unsaved: t.unresolvedLiveSave === true };
    };

    expect({ doc: at("doc"), empty: at("empty") }).toEqual({
      doc: { path: landed, missing: null, text: "mine", unsaved: true },
      empty: { path: landed, missing: null, text: "", unsaved: false },
    });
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
