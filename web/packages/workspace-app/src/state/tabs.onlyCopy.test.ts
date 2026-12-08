// @vitest-environment jsdom
//
// A tab that holds text that may be its only copy (text past its base or the
// unsaved mark, a missing file's text, a gone draft's) never has that text
// replaced or dropped unasked. The missing panel's re-opens and Reload from
// disk ask first; a load nobody chose over that text that finds a file back
// at the tab's path with other text keeps the tab's text, unsaved; and a
// layout from another window keeps the tab.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import { api } from "../api/client";
import { draftClientPath } from "../api/fileIdentity";
import type { FileResponse } from "../api/types";
import { fileTab, readTab, resetLayout } from "../__tests__/tabs";
import { confirmState, resolveConfirm } from "./confirm.svelte";
import { setNotifyHandler } from "./notify.svelte";
import {
  attemptInPlaceReopen,
  beginMissingFileReopen,
  cancelMissingFileCheck,
  closeFileTabAfterMove,
  forceReloadFromDisk,
  holdsUnsavedText,
  layout,
  openInPane,
  reconcileLayout,
  reloadChangedOnDisk,
  saveTab,
  scheduleMissingFileCheck,
  type FileTab,
} from "./tabs.svelte";

const TAB = "only-copy";
const PATH = "notes/gone.md";
const OTHER = "elsewhere/other.md";
const FILE_BACK = "a file is back at this path with other text; a save meets it as a conflict";

/// A tab whose file was deleted while it read saved: it holds the text the
/// file held, which may be the only copy now.
function missingTab(over: Partial<FileTab> = {}): FileTab {
  return fileTab({
    id: TAB, path: PATH, mode: "source", content: "mine", saved: "mine", savedMtime: 1, savedMtimeNs: "1000000000",
    fileMissing: { path: PATH, fragment: null }, ...over,
  });
}

function served(path: string, content: string): FileResponse {
  return { path, content, mtime: 2, mtime_ns: "2000000000", writable: true };
}

const reads = (t = readTab(TAB)!) => ({ path: t.path, content: t.content, missing: t.fileMissing !== null });

let notes: string[] = [];

beforeEach(() => {
  notes = [];
  setNotifyHandler((msg) => notes.push(msg));
});

afterEach(() => {
  setNotifyHandler(() => {});
  if (confirmState.open) resolveConfirm(false);
  cancelMissingFileCheck(TAB);
  vi.restoreAllMocks();
  vi.useRealTimers();
});

describe("the missing panel's re-opens ask before they replace text that may be the tab's only copy", () => {
  test.each([
    ["no", false, { path: PATH, content: "mine", missing: true }, 0],
    ["yes", true, { path: OTHER, content: "another file", missing: false }, 1],
  ] as const)("Re-open there, answered %s", async (_answer, yes, after, read) => {
    resetLayout([missingTab()]);
    const stream = vi.spyOn(api, "readStream").mockResolvedValue(served(OTHER, "another file"));
    beginMissingFileReopen(TAB, "open");
    const opening = openInPane(layout.activePaneId, OTHER);
    await vi.waitFor(() => expect(confirmState.open).toBe(true));
    const asked = { title: confirmState.title, message: confirmState.message };
    resolveConfirm(yes);
    await opening;

    expect({ asked, after: reads(), reads: stream.mock.calls.length }).toEqual({
      asked: { title: "Re-open?", message: "Re-open replaces this tab's text, which may be its only copy." },
      after,
      reads: read,
    });
  });

  test("Re-open over a file back at the path with other text, answered no: nothing is read and the tab stays as it was", async () => {
    resetLayout([missingTab()]);
    const stream = vi.spyOn(api, "readStream").mockResolvedValue(served(PATH, "theirs"));
    const reopening = attemptInPlaceReopen(TAB);
    await vi.waitFor(() => expect(confirmState.open).toBe(true));
    resolveConfirm(false);
    const done = await reopening;

    expect({ done, after: reads(), reads: stream.mock.calls.length }).toEqual({
      done: true, after: { path: PATH, content: "mine", missing: true }, reads: 0,
    });
  });

  test("Re-open answered yes, its file still gone: the pick that follows asks nothing more and reads the picked file", async () => {
    resetLayout([missingTab()]);
    const stream = vi.spyOn(api, "readStream")
      .mockRejectedValueOnce(new Error("not found: notes/gone.md"))
      .mockResolvedValue(served(OTHER, "another file"));
    const reopening = attemptInPlaceReopen(TAB);
    await vi.waitFor(() => expect(confirmState.open).toBe(true));
    resolveConfirm(true);
    const done = await reopening;
    // Armed with that answer, as the panel arms its pick; an open the caller
    // settles stands in for the pick, whose instruction is not on the
    // status bus here.
    beginMissingFileReopen(TAB, "open", true);
    await openInPane(layout.activePaneId, OTHER);

    expect({ done, asked: confirmState.open, after: reads(), reads: stream.mock.calls.length }).toEqual({
      done: false, asked: false, after: { path: OTHER, content: "another file", missing: false }, reads: 2,
    });
  });

  // A guard: a missing tab that holds no text has nothing to lose, and is
  // asked nothing.
  test("a missing tab that holds no text re-opens unasked", async () => {
    resetLayout([missingTab({ content: "", saved: "" })]);
    vi.spyOn(api, "readStream").mockResolvedValue(served(OTHER, "another file"));
    beginMissingFileReopen(TAB, "open");
    await openInPane(layout.activePaneId, OTHER);

    expect({ asked: confirmState.open, after: reads() }).toEqual({
      asked: false, after: { path: OTHER, content: "another file", missing: false },
    });
  });
});

describe("Reload from disk asks before it replaces a missing file's text", () => {
  test.each([
    ["no", false, { path: PATH, content: "mine", missing: true }],
    ["yes", true, { path: PATH, content: "theirs", missing: false }],
  ] as const)("a missing tab that reads saved, its file back with other text, answered %s", async (_answer, yes, after) => {
    resetLayout([missingTab()]);
    vi.spyOn(api, "readStream").mockResolvedValue(served(PATH, "theirs"));
    const reloading = forceReloadFromDisk(TAB);
    await vi.waitFor(() => expect(confirmState.open).toBe(true));
    const asked = confirmState.message;
    resolveConfirm(yes);
    await reloading;

    expect({ asked, after: reads() }).toEqual({
      asked: "This tab's text, which may be its only copy, will be replaced by the file on disk.", after,
    });
  });
});

describe("a file back at the path of a missing tab that holds its only copy", () => {
  /// The watcher's check of the path, after a frame said the file changed.
  async function checked(back: string): Promise<FileTab> {
    vi.useFakeTimers();
    vi.spyOn(api, "readStream").mockResolvedValue(served(PATH, back));
    vi.spyOn(api, "read").mockResolvedValue(served(PATH, back));
    scheduleMissingFileCheck(TAB, PATH);
    await vi.advanceTimersByTimeAsync(1000);
    return readTab(TAB)!;
  }

  test("with other text: the tab is no longer missing it, keeps its text unsaved, and its line says why", async () => {
    resetLayout([missingTab()]);
    const t = await checked("theirs");

    expect({ after: reads(t), unsaved: holdsUnsavedText(t), line: t.saveError ?? null, said: notes }).toEqual({
      after: { path: PATH, content: "mine", missing: false },
      unsaved: true,
      line: FILE_BACK,
      said: ["notes/gone.md is back with other text. The tab keeps its text, unsaved."],
    });
  });

  // A guard: the file holds the tab's own text, so nothing of it is lost and
  // the tab takes the file as any load takes it.
  test("with the tab's own text: the tab takes the file and reads saved", async () => {
    resetLayout([missingTab()]);
    const t = await checked("mine");

    expect({ after: reads(t), unsaved: holdsUnsavedText(t), token: t.savedMtimeNs ?? null }).toEqual({
      after: { path: PATH, content: "mine", missing: false }, unsaved: false, token: "2000000000",
    });
  });
});

describe("a layout from another window keeps a tab that holds text that may be its only copy", () => {
  const DRAFT = draftClientPath({ path: "untitled/draft.md", draft_id: "v1:gone" });

  test.each([
    ["a missing file's tab that reads saved", () => missingTab()],
    ["a gone draft's tab that reads saved", () => missingTab({ path: DRAFT, fileMissing: { path: DRAFT, fragment: null } })],
  ] as const)("%s", (_what, tab) => {
    resetLayout([tab()]);
    reconcileLayout({ k: "l", t: [] } as Parameters<typeof reconcileLayout>[0]);

    expect(readTab(TAB)?.content ?? null).toBe("mine");
  });

  // A guard: a tab that holds nothing that could be lost goes with the layout.
  test("a missing file's tab that holds no text is dropped", () => {
    resetLayout([missingTab({ content: "", saved: "" })]);
    reconcileLayout({ k: "l", t: [] } as Parameters<typeof reconcileLayout>[0]);

    expect(readTab(TAB) ?? null).toBeNull();
  });
});

describe("every other path keeps text that may be the tab's only copy", () => {
  const DRAFT = draftClientPath({ path: "untitled/draft.md", draft_id: "v1:gone" });

  // The target window of a move to another window reads the path, where no
  // file is: the tab stays in this window with its text.
  test.each([
    ["a missing file's tab that reads saved", () => missingTab()],
    ["a gone draft's tab that reads saved", () => missingTab({ path: DRAFT, fileMissing: { path: DRAFT, fragment: null } })],
  ] as const)("%s, moved to another window, stays in this one", async (_what, tab) => {
    resetLayout([tab()]);
    await closeFileTabAfterMove(layout.activePaneId, TAB);

    expect({ kept: readTab(TAB)?.content ?? null, said: notes.some((n) => n.includes("stays in this window")) }).toEqual({
      kept: "mine", said: true,
    });
  });

  // Another tab of the path writes the file with other text: the missing
  // tab's text is not replaced by that save. The file is back under it, so
  // the tab is no longer missing it, and reads unsaved.
  test("a missing file's tab keeps its text, unsaved, when another tab of the path saves other text", async () => {
    resetLayout([missingTab(), fileTab({ id: "saver", path: PATH, mode: "source", content: "recreated", saved: "" })]);
    vi.spyOn(api, "write").mockResolvedValue({ mtime: 3, mtime_ns: "3000000000" });
    await saveTab(readTab("saver")!);

    expect({ ...reads(), unsaved: holdsUnsavedText(readTab(TAB)!), saver: readTab("saver")?.saved }).toEqual({
      path: PATH, content: "mine", missing: false, unsaved: true, saver: "recreated",
    });
  });

  // The changed-on-disk banner's Reload over unsaved text where the file is
  // there asks before it replaces that text, and a no reads nothing.
  test("the changed-on-disk banner's Reload over unsaved text asks first, and a no keeps the text", async () => {
    resetLayout([fileTab({ id: TAB, path: PATH, mode: "source", content: "mine", saved: "base", savedMtime: 1,
      savedMtimeNs: "1000000000", externalChange: true })]);
    const stream = vi.spyOn(api, "readStream").mockResolvedValue(served(PATH, "disk-text"));
    const reloading = reloadChangedOnDisk(TAB);
    await vi.waitFor(() => expect(confirmState.open).toBe(true));
    const asked = confirmState.title;
    resolveConfirm(false);
    await reloading;

    expect({ asked, ...reads(), reads: stream.mock.calls.length }).toEqual({
      asked: "Reload from disk?", path: PATH, content: "mine", missing: false, reads: 0,
    });
  });

  // A tab closed while Re-open asked has nothing left to re-open: the answer
  // says there is nothing more to do, so no pick follows for it.
  test("Re-open of a tab closed while it was asked is over", async () => {
    resetLayout([missingTab()]);
    const reopening = attemptInPlaceReopen(TAB);
    await vi.waitFor(() => expect(confirmState.open).toBe(true));
    resetLayout([]);
    resolveConfirm(true);

    expect(await reopening).toBe(true);
  });
});

// A clean tab whose file check has had no answer (its read failed, and it is
// asked again) may hold the only copy of its text, its file perhaps gone:
// the paths that keep a missing file's text keep it too.
describe("a tab whose file check has had no answer keeps its text where a missing file's is kept", () => {
  async function unchecked(): Promise<void> {
    vi.useFakeTimers();
    resetLayout([fileTab({ id: TAB, path: PATH, mode: "source", content: "mine", saved: "mine", savedMtime: 1,
      savedMtimeNs: "1000000000" })]);
    vi.spyOn(api, "readStream").mockRejectedValue(new TypeError("Failed to fetch"));
    vi.spyOn(api, "search").mockResolvedValue([]);
    scheduleMissingFileCheck(TAB, PATH);
    await vi.advanceTimersByTimeAsync(200);
  }

  test("a layout from another window that no longer holds it keeps it", async () => {
    await unchecked();
    reconcileLayout({ k: "l", t: [] } as Parameters<typeof reconcileLayout>[0]);

    expect(readTab(TAB)?.content ?? null).toBe("mine");
  });

  test("moved to another window, it stays in this one", async () => {
    await unchecked();
    await closeFileTabAfterMove(layout.activePaneId, TAB);

    expect({ kept: readTab(TAB)?.content ?? null, said: notes.some((n) => n.includes("stays in this window")) }).toEqual({
      kept: "mine", said: true,
    });
  });

  test("Reload from disk asks before it replaces the text, and a no keeps it", async () => {
    await unchecked();
    const reloading = forceReloadFromDisk(TAB);
    await vi.advanceTimersByTimeAsync(0);
    const asked = confirmState.open ? confirmState.message : null;
    if (confirmState.open) resolveConfirm(false);
    await reloading;

    expect({ asked, kept: readTab(TAB)?.content }).toEqual({
      asked: "This tab's text, which may be its only copy, will be replaced by the file on disk.", kept: "mine",
    });
  });
});
