// @vitest-environment jsdom

import { afterEach, describe, expect, test, vi } from "vitest";
import { api } from "../api/client";
import { ApiError } from "../api/errors";
import type { SearchHit } from "../api/types";
import {
  attemptInPlaceReopen,
  cancelMissingFileCheck,
  checkFileAfterRefusedAttach,
  closeTab,
  commitPaneMode,
  conflictDialog,
  enterPaneMode,
  forgetFileChecksForTests,
  layout,
  paneMode,
  saveTab,
  scheduleMissingFileCheck,
  type FileTab,
  type LeafNode,
} from "./tabs.svelte";
import { fileTab, readTab, resetLayout } from "../__tests__/tabs";
import { confirmState, resolveConfirm } from "./confirm.svelte";
import { draftPath } from "../__tests__/drafts";

/// Wait long enough for `scheduleMissingFileCheck`'s 150 ms
/// debounce + the awaited api.read / api.search calls to
/// settle. Real timers because fake-timer flushing doesn't
/// reliably drain the multi-level await chain inside
/// `resolveMissingFileCheck`.
async function flushDebounce(): Promise<void> {
  await new Promise((resolve) => setTimeout(resolve, 250));
}

function recoveryHit(path: string): SearchHit {
  return { path, is_dir: false, mtime: null, size: 0 };
}

const ENOENT = new Error("io error: No such file or directory (os error 2)");

afterEach(() => {
  if (confirmState.open) resolveConfirm(false);
  forgetFileChecksForTests();
  vi.restoreAllMocks();
  vi.useRealTimers();
});

describe("scheduleMissingFileCheck - debounced watcher reaction", () => {
  test("does NOT mark fileMissing when the file is back within the debounce window", async () => {
    const seed = fileTab({ id: "tab-a", path: "notes/a.md" });
    resetLayout([seed]);
    const readSpy = vi
      .spyOn(api, "readStream")
      .mockResolvedValue({ path: seed.path, content: "still here", mtime: 7, writable: true });
    // Search spy so the suggest path doesn't fire unrelated.
    vi.spyOn(api, "search").mockResolvedValue([]);

    scheduleMissingFileCheck(seed.id, seed.path);
    expect(readTab(seed.id)?.fileMissing).toBeNull(); // no immediate flash

    await flushDebounce();

    expect(readSpy).toHaveBeenCalledTimes(1);
    expect(readSpy.mock.calls[0]?.[0]).toBe(seed.path);
    const after = readTab(seed.id);
    expect(after?.fileMissing).toBeNull();
    expect(after?.content).toBe("still here");
  });

  test("marks fileMissing only AFTER the debounce confirms the file is gone", async () => {
    const seed = fileTab({ id: "tab-b", path: "notes/gone.md", content: "x", saved: "x" });
    resetLayout([seed]);
    vi.spyOn(api, "readStream").mockRejectedValue(ENOENT);
    vi.spyOn(api, "search").mockResolvedValue([]);

    scheduleMissingFileCheck(seed.id, seed.path);
    expect(readTab(seed.id)?.fileMissing).toBeNull(); // no immediate flash

    await flushDebounce();

    const after = readTab(seed.id);
    expect(after?.fileMissing).not.toBeNull();
    expect(after?.fileMissing?.path).toBe(seed.path);
  });

  test("debounces overlapping watcher events to a single re-check", async () => {
    const seed = fileTab({ id: "tab-c", path: "notes/spammy.md" });
    resetLayout([seed]);
    const readSpy = vi
      .spyOn(api, "readStream")
      .mockResolvedValue({ path: seed.path, content: "ok", mtime: 1, writable: true });
    vi.spyOn(api, "search").mockResolvedValue([]);

    scheduleMissingFileCheck(seed.id, seed.path);
    scheduleMissingFileCheck(seed.id, seed.path);
    scheduleMissingFileCheck(seed.id, seed.path);

    await flushDebounce();

    expect(readSpy).toHaveBeenCalledTimes(1);
  });

  test("cancelMissingFileCheck silences a pending check (e.g. a Created frame followed Removed)", async () => {
    const seed = fileTab({ id: "tab-d", path: "notes/back.md" });
    resetLayout([seed]);
    const readSpy = vi.spyOn(api, "read");
    vi.spyOn(api, "search").mockResolvedValue([]);

    scheduleMissingFileCheck(seed.id, seed.path);
    cancelMissingFileCheck(seed.id);

    await flushDebounce();

    expect(readSpy).not.toHaveBeenCalled();
    expect(readTab(seed.id)?.fileMissing).toBeNull();
  });

  test("does NOT clobber a dirty buffer when the file is still on disk", async () => {
    const seed = fileTab({
      id: "tab-e",
      path: "notes/wip.md",
      content: "user has been typing here", // dirty
      saved: "older saved content",
    });
    resetLayout([seed]);
    vi.spyOn(api, "read").mockResolvedValue({
      path: seed.path,
      content: "disk version",
      mtime: 9,
      writable: true,
    });
    vi.spyOn(api, "search").mockResolvedValue([]);

    scheduleMissingFileCheck(seed.id, seed.path);
    await flushDebounce();

    // Dirty branch: probe existence + clear any fileMissing,
    // DO NOT overwrite buffer.
    const after = readTab(seed.id);
    expect(after?.content).toBe("user has been typing here");
    expect(after?.saved).toBe("older saved content");
    expect(after?.fileMissing).toBeNull();
  });
});

describe("Find-suggest lookup", () => {
  test("populates suggestedPath with a unique basename match at a different path", async () => {
    const seed = fileTab({ id: "tab-f", path: "notes/a.md" });
    resetLayout([seed]);
    vi.spyOn(api, "readStream").mockRejectedValue(ENOENT);
    const searchSpy = vi
      .spyOn(api, "search")
      .mockResolvedValue([recoveryHit("archive/a.md")]);

    scheduleMissingFileCheck(seed.id, seed.path);
    await flushDebounce();

    expect(searchSpy).toHaveBeenCalledWith("a.md", 5);
    expect(readTab(seed.id)?.fileMissing?.suggestedPath).toBe("archive/a.md");
  });

  test("leaves suggestedPath null when multiple basename matches exist (ambiguous)", async () => {
    const seed = fileTab({ id: "tab-g", path: "notes/a.md" });
    resetLayout([seed]);
    vi.spyOn(api, "readStream").mockRejectedValue(ENOENT);
    vi.spyOn(api, "search").mockResolvedValue([
      recoveryHit("archive/a.md"),
      recoveryHit("drafts/a.md"),
    ]);

    scheduleMissingFileCheck(seed.id, seed.path);
    await flushDebounce();

    const after = readTab(seed.id);
    expect(after?.fileMissing).not.toBeNull();
    expect(after?.fileMissing?.suggestedPath ?? null).toBeNull();
  });

  test("ignores the original path if it reappears during recovery", async () => {
    const seed = fileTab({ id: "tab-h", path: "notes/specific.md" });
    resetLayout([seed]);
    vi.spyOn(api, "readStream").mockRejectedValue(ENOENT);
    vi.spyOn(api, "search").mockResolvedValue([
      recoveryHit("notes/specific.md"),
    ]);

    scheduleMissingFileCheck(seed.id, seed.path);
    await flushDebounce();

    const after = readTab(seed.id);
    expect(after?.fileMissing).not.toBeNull();
    expect(after?.fileMissing?.suggestedPath ?? null).toBeNull();
  });
});

/// The Re-open button, answered yes where the tab's text may be its only
/// copy: the question comes first, and these tests are about the read.
async function reopenAgreed(tabId: string): Promise<boolean> {
  const reopening = attemptInPlaceReopen(tabId);
  await vi.waitFor(() => expect(confirmState.open).toBe(true));
  resolveConfirm(true);
  return reopening;
}

describe("attemptInPlaceReopen - Re-open button behaviour", () => {
  test("clears fileMissing when the original path is readable again", async () => {
    const seed = fileTab({
      id: "tab-i",
      path: "notes/recovered.md",
      fileMissing: { path: "notes/recovered.md", fragment: null },
    });
    resetLayout([seed]);
    vi.spyOn(api, "readStream").mockResolvedValue({
      path: seed.path,
      content: "back from the dead",
      mtime: 11,
      writable: true,
    });

    const ok = await reopenAgreed(seed.id);

    expect(ok).toBe(true);
    const after = readTab(seed.id);
    expect(after?.fileMissing).toBeNull();
    expect(after?.content).toBe("back from the dead");
    expect(after?.saved).toBe("back from the dead");
  });

  test("returns false when the file is still gone (caller falls through to FB navigation)", async () => {
    const seed = fileTab({
      id: "tab-j",
      path: "notes/still-gone.md",
      fileMissing: { path: "notes/still-gone.md", fragment: null },
    });
    resetLayout([seed]);
    vi.spyOn(api, "readStream").mockRejectedValue(ENOENT);

    const ok = await reopenAgreed(seed.id);

    expect(ok).toBe(false);
    expect(readTab(seed.id)?.fileMissing).not.toBeNull();
  });
});

describe("closeTab - a draft whose file vanished is not trapped open", () => {
  // A draft can vanish under its tab (discarded from another window, or
  // removed on disk), which puts the tab into the missing-file overlay. The
  // draft close flow must NOT call inspectDraft (it would be refused and
  // return false, trapping the tab so no Cmd+W / Ctrl+D / X could dismiss
  // it). The tab holds the only copy of the draft's text, so the close asks
  // before it drops it, and its answer closes the tab.
  test("asks about the only copy of its text, and closes the tab without inspecting the gone draft", async () => {
    const seed = fileTab({
      id: "tab-draft-gone",
      path: draftPath("untitled-3"),
      content: "scratch",
      saved: "scratch",
      fileMissing: { path: draftPath("untitled-3"), fragment: null },
    });
    const pane = resetLayout([seed]);
    const inspectSpy = vi.spyOn(api, "inspectDraft");
    const discardSpy = vi.spyOn(api, "discardDraft");

    const closing = closeTab(pane.id, seed.id);
    await vi.waitFor(() => expect(confirmState.open).toBe(true));
    expect(confirmState.title).toBe("Close without saving?");
    resolveConfirm(true);
    await closing;

    // Read the live $state proxy, not the pre-insert `pane` reference.
    const livePane = layout.nodes[pane.id] as LeafNode;
    expect(readTab(seed.id)).toBeUndefined();
    expect(livePane.tabs.length).toBe(0);
    // Nothing to save or discard: the draft is already gone on disk.
    expect(inspectSpy).not.toHaveBeenCalled();
    expect(discardSpy).not.toHaveBeenCalled();
  });
});

describe("a watcher reload that lands during Hybrid Nav", () => {
  /// The server's compare-and-swap, as the write route implements it: a PUT
  /// whose expected version is not the one on disk is refused with a 409 and
  /// the current version, which is what raises the conflict modal.
  function casWrite(diskMtimeNs: string) {
    return vi
      .spyOn(api, "write")
      .mockImplementation(async (_path, _content, expectedMtimeNs) => {
        if ((expectedMtimeNs ?? null) !== diskMtimeNs) {
          throw new ApiError(409, "file changed on disk since it was read", {
            error: "file changed on disk since it was read",
            code: "write_conflict",
            current_mtime: 9,
            current_mtime_ns: diskMtimeNs,
          });
        }
        return { mtime: 10, mtime_ns: "10000000010" };
      });
  }

  function reloadSeed(): FileTab {
    return fileTab({
      id: "tab-hn",
      path: "notes/a.md",
      content: "mine",
      saved: "mine",
      savedMtime: 1,
      savedMtimeNs: "1000000001",
    });
  }

  function armReload(): void {
    vi.spyOn(api, "readStream").mockResolvedValue({
      path: "notes/a.md",
      content: "theirs",
      mtime: 9,
      mtime_ns: "9000000009",
      writable: true,
    });
    vi.spyOn(api, "search").mockResolvedValue([]);
  }

  function draftTab(): FileTab {
    const node = paneMode.draft?.nodes["pane-test"];
    if (!node || node.kind !== "leaf") throw new Error("no draft pane");
    const t = node.tabs[0];
    if (!t || t.kind !== "file") throw new Error("no draft file tab");
    return t;
  }

  test("does not let the draft's buffer overwrite the new file", async () => {
    // The check runs while the mode is up, over text typed into the tab the
    // draft's pane holds, which is the layout's tab. It reloads nothing under
    // that text, as it reloads nothing under a dirty tab outside the mode.
    // The commit keeps the tab on the base its text was typed over, so the
    // next save meets the writer's bytes as the write conflict, which asks,
    // and nothing is overwritten.
    const seed = reloadSeed();
    resetLayout([seed]);
    armReload();
    const write = casWrite("9000000009");

    enterPaneMode();
    draftTab().content = "mine, and more";
    scheduleMissingFileCheck(seed.id, seed.path);
    await flushDebounce();
    commitPaneMode();

    const committed = readTab(seed.id);
    expect(committed?.content).toBe("mine, and more");
    await saveTab(committed as FileTab);

    expect(write).toHaveBeenCalled();
    expect(write.mock.calls[0]?.[2]).toBe("1000000001");
    expect(conflictDialog.open).toBe(true);
    expect(readTab(seed.id)?.externalChange ?? false, "no buffer moved under the typed text").toBe(false);
  });

  test("adopts the reload when nothing was typed into the draft", async () => {
    // Same reload with nothing typed. The check finds a clean buffer safe
    // to replace and installs the whole tuple on the tab, which the commit
    // keeps: the old bytes are never paired with the new version.
    const seed = reloadSeed();
    resetLayout([seed]);
    armReload();
    casWrite("9000000009");

    enterPaneMode();
    scheduleMissingFileCheck(seed.id, seed.path);
    await flushDebounce();
    commitPaneMode();

    const committed = readTab(seed.id);
    expect(committed?.content).toBe("theirs");
    expect(committed?.saved).toBe("theirs");
    expect(committed?.savedMtimeNs).toBe("9000000009");
    expect(committed?.externalChange ?? false, "nothing to warn about").toBe(false);
  });
});

// A read that says nothing of the file (a transport error, a refusal other
// than 404) leaves the word that started the check standing: the check is
// asked again, after a wait that doubles from 1 s, until a read answers.
describe("a check of the file whose read says nothing of it is asked again", () => {
  const GONE = (path: string) => new ApiError(404, `not found: ${path}`);

  test("the watcher's check of a tab holding unsaved text marks it missing at the read that answers", async () => {
    vi.useFakeTimers();
    const seed = fileTab({ id: "tab-retry-a", path: "notes/retry-a.md", content: "typed", saved: "older" });
    resetLayout([seed]);
    const read = vi.spyOn(api, "read")
      .mockRejectedValueOnce(new TypeError("Failed to fetch"))
      .mockRejectedValueOnce(new ApiError(503, "service unavailable"))
      .mockRejectedValue(GONE(seed.path));
    vi.spyOn(api, "search").mockResolvedValue([]);

    scheduleMissingFileCheck(seed.id, seed.path);
    await vi.advanceTimersByTimeAsync(200);
    const afterFirst = { reads: read.mock.calls.length, missing: readTab(seed.id)?.fileMissing ?? null };
    await vi.advanceTimersByTimeAsync(5_000);

    expect(afterFirst).toEqual({ reads: 1, missing: null });
    expect(read).toHaveBeenCalledTimes(3);
    expect(readTab(seed.id)?.fileMissing?.path).toBe(seed.path);
    expect(readTab(seed.id)?.content).toBe("typed");
  });

  test("the check a refused attach asks marks the tab missing at the read that answers", async () => {
    vi.useFakeTimers();
    const seed = fileTab({ id: "tab-retry-b", path: "notes/retry-b.md", content: "x", saved: "x" });
    resetLayout([seed]);
    const read = vi.spyOn(api, "read")
      .mockRejectedValueOnce(new TypeError("Failed to fetch"))
      .mockRejectedValue(GONE(seed.path));
    vi.spyOn(api, "search").mockResolvedValue([]);

    checkFileAfterRefusedAttach(seed.id, seed.path);
    await vi.advanceTimersByTimeAsync(0);
    const afterFirst = { reads: read.mock.calls.length, missing: readTab(seed.id)?.fileMissing ?? null };
    await vi.advanceTimersByTimeAsync(1_500);

    expect(afterFirst).toEqual({ reads: 1, missing: null });
    expect(read).toHaveBeenCalledTimes(2);
    expect(readTab(seed.id)?.fileMissing?.path).toBe(seed.path);
  });

  test("a read that finds the file ends the checks asked again", async () => {
    vi.useFakeTimers();
    const seed = fileTab({ id: "tab-retry-c", path: "notes/retry-c.md", content: "typed", saved: "older" });
    resetLayout([seed]);
    const read = vi.spyOn(api, "read")
      .mockRejectedValueOnce(new TypeError("Failed to fetch"))
      .mockResolvedValue({ path: seed.path, content: "older", mtime: 1, writable: true });
    vi.spyOn(api, "search").mockResolvedValue([]);

    scheduleMissingFileCheck(seed.id, seed.path);
    await vi.advanceTimersByTimeAsync(120_000);

    expect(read).toHaveBeenCalledTimes(2);
    expect(readTab(seed.id)?.fileMissing).toBeNull();
  });

  // A check asked again that finds its tab gone from the path has nothing
  // left to ask, and it ends: the next check of that tab starts afresh, its
  // first wait the first one.
  test("a check asked again whose tab left the path ends, and the next check of the tab waits the first wait again", async () => {
    vi.useFakeTimers();
    const seed = fileTab({ id: "tab-retry-e", path: "notes/retry-e.md", content: "x", saved: "x" });
    resetLayout([seed]);
    const read = vi.spyOn(api, "read").mockRejectedValue(new TypeError("Failed to fetch"));
    vi.spyOn(api, "search").mockResolvedValue([]);

    checkFileAfterRefusedAttach(seed.id, seed.path);
    await vi.advanceTimersByTimeAsync(0);
    readTab(seed.id)!.path = "notes/elsewhere.md";
    await vi.advanceTimersByTimeAsync(1_500);
    const afterMove = read.mock.calls.length;
    readTab(seed.id)!.path = seed.path;
    checkFileAfterRefusedAttach(seed.id, seed.path);
    await vi.advanceTimersByTimeAsync(0);
    await vi.advanceTimersByTimeAsync(1_100);

    expect({ afterMove, reads: read.mock.calls.length }).toEqual({ afterMove: 1, reads: 3 });
  });

  // A load reads the file, but one that fails says nothing of it: a check
  // asked again that meets a loading tab waits and asks again, so the chain
  // ends only at a read that answers.
  test("a check asked again that meets a loading tab asks again, and marks the tab missing at the read that answers", async () => {
    vi.useFakeTimers();
    const seed = fileTab({ id: "tab-retry-f", path: "notes/retry-f.md", content: "x", saved: "x" });
    resetLayout([seed]);
    const read = vi.spyOn(api, "read")
      .mockRejectedValueOnce(new TypeError("Failed to fetch"))
      .mockRejectedValue(GONE(seed.path));
    vi.spyOn(api, "search").mockResolvedValue([]);

    checkFileAfterRefusedAttach(seed.id, seed.path);
    await vi.advanceTimersByTimeAsync(0);
    readTab(seed.id)!.loading = true;
    await vi.advanceTimersByTimeAsync(1_500);
    const whileLoading = read.mock.calls.length;
    readTab(seed.id)!.loading = false;
    await vi.advanceTimersByTimeAsync(5_000);

    expect({ whileLoading, reads: read.mock.calls.length, missing: readTab(seed.id)?.fileMissing?.path ?? null }).toEqual({
      whileLoading: 1, reads: 2, missing: seed.path,
    });
  });

  test("the watcher's word that the file is back ends a check that was to be asked again", async () => {
    vi.useFakeTimers();
    const seed = fileTab({ id: "tab-retry-d", path: "notes/retry-d.md", content: "typed", saved: "older" });
    resetLayout([seed]);
    const read = vi.spyOn(api, "read").mockRejectedValue(new TypeError("Failed to fetch"));
    vi.spyOn(api, "search").mockResolvedValue([]);

    scheduleMissingFileCheck(seed.id, seed.path);
    await vi.advanceTimersByTimeAsync(200);
    cancelMissingFileCheck(seed.id);
    await vi.advanceTimersByTimeAsync(120_000);

    expect(read).toHaveBeenCalledTimes(1);
    expect(readTab(seed.id)?.fileMissing).toBeNull();
  });
});

// While a check of whether a tab's file is there has had no answer (its read
// failed and it is asked again, its read is still out, or the watcher's
// removal waits for the live session that holds the tab), the file may be
// gone, so a clean tab may hold the only copy of its text: its close asks
// before it drops that text, as a missing file's does.
describe("a tab whose file check has had no answer may hold the only copy of its text", () => {
  const GONE = (path: string) => new ApiError(404, `not found: ${path}`);

  test.each([
    ["the check's read failed in transport and is asked again", "transport-then-404"],
    ["the check's read is still out", "stalled"],
    ["the check's read found no file (the control)", "404-at-once"],
  ] as const)("%s: a clean tab's close asks before it drops the text", async (_what, arm) => {
    vi.useFakeTimers();
    const path = `notes/probe-${arm}.md`;
    const seed = fileTab({ id: `tab-${arm}`, path, content: "mine", saved: "mine" });
    const pane = resetLayout([seed]);
    const read = vi.spyOn(api, "readStream");
    if (arm === "transport-then-404") read.mockRejectedValueOnce(new TypeError("Failed to fetch")).mockRejectedValue(GONE(path));
    else if (arm === "stalled") read.mockReturnValue(new Promise(() => {}));
    else read.mockRejectedValue(GONE(path));
    vi.spyOn(api, "search").mockResolvedValue([]);

    scheduleMissingFileCheck(seed.id, path);
    await vi.advanceTimersByTimeAsync(200);
    const before = { missing: readTab(seed.id)?.fileMissing?.path ?? null, content: readTab(seed.id)?.content };
    const closing = closeTab(pane.id, seed.id);
    await vi.advanceTimersByTimeAsync(0);
    const asked = confirmState.open ? confirmState.title : null;
    if (confirmState.open) resolveConfirm(false);
    await closing;

    expect({ before, asked, kept: readTab(seed.id)?.content ?? null }).toEqual({
      before: { missing: arm === "404-at-once" ? path : null, content: "mine" },
      asked: "Close without saving?",
      kept: "mine",
    });
  });

  test("a refused attach's check whose read is still out: a clean tab's close asks", async () => {
    vi.useFakeTimers();
    const path = "notes/probe-refused.md";
    const seed = fileTab({ id: "tab-refused", path, content: "mine", saved: "mine" });
    const pane = resetLayout([seed]);
    vi.spyOn(api, "read").mockReturnValue(new Promise(() => {}));

    checkFileAfterRefusedAttach(seed.id, path);
    await vi.advanceTimersByTimeAsync(0);
    const closing = closeTab(pane.id, seed.id);
    await vi.advanceTimersByTimeAsync(0);
    const asked = confirmState.open ? confirmState.title : null;
    if (confirmState.open) resolveConfirm(false);
    await closing;

    expect({ asked, kept: readTab(seed.id)?.content ?? null }).toEqual({ asked: "Close without saving?", kept: "mine" });
  });

  test("a removal heard while a live session holds a clean tab, waiting for that session: its close asks", async () => {
    vi.useFakeTimers();
    const path = "notes/probe-held.md";
    const seed = fileTab({ id: "tab-held", path, content: "mine", saved: "mine", doc: { state: "attached", peers: 0 } });
    const pane = resetLayout([seed]);
    const read = vi.spyOn(api, "readStream");

    scheduleMissingFileCheck(seed.id, path);
    await vi.advanceTimersByTimeAsync(200);
    const closing = closeTab(pane.id, seed.id);
    await vi.advanceTimersByTimeAsync(0);
    const asked = confirmState.open ? confirmState.title : null;
    if (confirmState.open) resolveConfirm(false);
    await closing;

    expect({ reads: read.mock.calls.length, asked, kept: readTab(seed.id)?.content ?? null }).toEqual({
      reads: 0, asked: "Close without saving?", kept: "mine",
    });
  });

  // A guard: the check that answers ends it, and the close asks nothing.
  test("a check whose read found the file: the close asks nothing", async () => {
    vi.useFakeTimers();
    const path = "notes/probe-there.md";
    const seed = fileTab({ id: "tab-there", path, content: "mine", saved: "mine" });
    const pane = resetLayout([seed]);
    vi.spyOn(api, "readStream").mockRejectedValueOnce(new TypeError("Failed to fetch"))
      .mockResolvedValue({ path, content: "mine", mtime: 1, writable: true });
    vi.spyOn(api, "search").mockResolvedValue([]);

    scheduleMissingFileCheck(seed.id, path);
    await vi.advanceTimersByTimeAsync(5_000);
    const closing = closeTab(pane.id, seed.id);
    await vi.advanceTimersByTimeAsync(0);
    const asked = confirmState.open ? confirmState.title : null;
    if (confirmState.open) resolveConfirm(false);
    await closing;

    expect({ asked, open: readTab(seed.id) !== undefined }).toEqual({ asked: null, open: false });
  });
});
