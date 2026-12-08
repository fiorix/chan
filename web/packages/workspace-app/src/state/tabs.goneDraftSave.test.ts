// @vitest-environment jsdom
//
// A tab whose draft is gone holds the only copy of its text, and its missing
// state offers to save that text as a new draft. The save makes a new draft
// of the tab's kind, writes the tab's text into it whole and moves the tab
// there with the tokens of that write, so the tab is on a draft that exists
// and reads saved. It asks nothing of the draft that is gone, which has
// nothing left to inspect or to promote. A step that fails leaves the tab as
// it was, missing its file with its text, and the status line says why. A
// draft made before its write failed or got no answer is kept for the tab:
// the next ask writes into it again where it still holds what the tab's
// attempts left in it, and makes no second draft.
//
// The draft routes are stubbed, so each case reads the requests the save
// made and the tab the layout holds afterwards.

import { afterEach, beforeEach, describe, expect, test, vi, type MockInstance } from "vitest";

import { draftPath } from "../__tests__/drafts";
import { closeTabsAndForgetKeptDrafts, fileTab, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { ApiError, UncertainOutcomeError } from "../api/errors";
import type { DraftList } from "../api/types";
import { refreshDrafts, resetDraftsForTests } from "./drafts.svelte";
import { editorToolsPrefs } from "./editorTools.svelte";
import * as notifications from "./notify.svelte";
import { isDirty, reloadTabFromDisk, saveGoneDraftAsNewDraft, type FileTab } from "./tabs.svelte";

const TAB = "gone-draft";
const GONE = draftPath("untitled-9");
const NEW = draftPath("untitled-10");
const NEWER = draftPath("untitled-11");
const GONE_DRAWING = draftPath("untitled-9", "untitled.excalidraw");
const NEW_DRAWING = draftPath("untitled-10", "untitled.excalidraw");
const TEXT = "# Draft\n\nwords on disk\n";
const BOARD = '{ "type": "excalidraw", "elements": [] }';
/// Mirrors of the server's seeds for a new draft and a new drawing.
const DRAFT_SEED = "# Draft\n";
const BOARD_SEED = '{"type":"excalidraw","version":2,"source":"chan","elements":[],"appState":{},"files":{}}';

/// The draft routes as a server that still has every draft but the gone one
/// answers them: a new draft is made and takes a write, and the list names
/// it. A request on the gone draft is refused, as its lifetime ended.
function routes() {
  const stale = () => new ApiError(409, "draft `untitled-9` session closed", { code: "draft_stale", name: "untitled-9" });
  const listed = (name: string, path: string) => ({ name, draftId: `life-${name}`, path, hasAttachments: false, busy: false });
  return {
    createDraft: vi.spyOn(api, "createDraft").mockResolvedValue({ path: NEW, name: "untitled-10" }),
    createDiagram: vi.spyOn(api, "createDiagram").mockResolvedValue({ path: NEW_DRAWING, name: "untitled-10" }),
    write: vi.spyOn(api, "write").mockResolvedValue({ mtime: 12, mtime_ns: "12" }),
    inspect: vi.spyOn(api, "inspectDraft").mockRejectedValue(stale()),
    promote: vi.spyOn(api, "promoteDraft").mockRejectedValue(stale()),
    discard: vi.spyOn(api, "discardDraft").mockRejectedValue(stale()),
    read: vi.spyOn(api, "read").mockRejectedValue(stale()),
    readStream: vi.spyOn(api, "readStream").mockRejectedValue(stale()),
    list: vi.spyOn(api, "listDrafts").mockResolvedValue({ drafts: [listed("untitled-10", NEW)], warnings: [] }),
  };
}

/// The gone draft's tab in the layout, missing its file, holding `content`
/// over `saved`.
function gone(content = TEXT, saved = content, over: Partial<FileTab> = {}): void {
  const path = over.path ?? GONE;
  resetLayout([fileTab({ id: TAB, path, content, saved, savedMtime: 10, savedMtimeNs: "10",
    fileMissing: { path, fragment: null }, ...over })]);
}

/// What the layout's tab holds of its file.
function held() {
  const t = readTab(TAB);
  return t === undefined ? null : { path: t.path, content: t.content, saved: t.saved, missing: t.fileMissing !== null,
    unsaved: isDirty(t), mtimeNs: t.savedMtimeNs ?? null };
}

let notice: MockInstance<typeof notifications.notify>;

beforeEach(() => {
  resetDraftsForTests();
  notice = vi.spyOn(notifications, "notify");
});

afterEach(async () => {
  editorToolsPrefs.stripTrailingWhitespaceOnSave = false;
  vi.restoreAllMocks();
  await closeTabsAndForgetKeptDrafts();
  resetDraftsForTests();
});

describe("Save as new draft, on a tab whose draft is gone", () => {
  test("writes the tab's saved text into a new draft and moves the tab there, saved, with that write's token", async () => {
    const r = routes();
    gone();

    const saved = await saveGoneDraftAsNewDraft(TAB);

    expect({ saved, made: r.createDraft.mock.calls.length, drawings: r.createDiagram.mock.calls.length,
      written: r.write.mock.calls, tab: held() }).toEqual({
      saved: true, made: 1, drawings: 0, written: [[NEW, TEXT]],
      tab: { path: NEW, content: TEXT, saved: TEXT, missing: false, unsaved: false, mtimeNs: "12" },
    });
    expect(notice).toHaveBeenLastCalledWith("Saved as new draft untitled-10");
  });

  test("asks nothing of the draft that is gone", async () => {
    const r = routes();
    gone();

    await saveGoneDraftAsNewDraft(TAB);

    const named = [r.write, r.read, r.readStream].flatMap((route) => route.mock.calls.map((call) => call[0]));
    expect({ inspected: r.inspect.mock.calls.length, promoted: r.promote.mock.calls.length,
      discarded: r.discard.mock.calls.length, named }).toEqual({ inspected: 0, promoted: 0, discarded: 0, named: [NEW] });
  });

  test("writes text the tab has not saved, and the tab reads saved on the new draft", async () => {
    const r = routes();
    gone("typed and never saved\n", "as saved\n");

    const saved = await saveGoneDraftAsNewDraft(TAB);

    expect({ saved, written: r.write.mock.calls, tab: held() }).toEqual({
      saved: true, written: [[NEW, "typed and never saved\n"]],
      tab: { path: NEW, content: "typed and never saved\n", saved: "typed and never saved\n", missing: false,
        unsaved: false, mtimeNs: "12" },
    });
  });

  // Whitespace is text: what the tab holds is written as it is, also where
  // an ordinary save would strip the ends of its lines.
  test.each([["only blank lines", "\n\n"], ["only spaces", "   "], ["spaces at its line ends", "kept   \n\t\n"]])("writes a text of %s as it is", async (_what, content) => {
    const r = routes();
    editorToolsPrefs.stripTrailingWhitespaceOnSave = true;
    gone(content);

    const saved = await saveGoneDraftAsNewDraft(TAB);

    expect({ saved, written: r.write.mock.calls, tab: held() }).toEqual({
      saved: true, written: [[NEW, content]],
      tab: { path: NEW, content, saved: content, missing: false, unsaved: false, mtimeNs: "12" },
    });
  });

  test("saves a drawing's text as a new drawing, and the tab keeps its mode", async () => {
    const r = routes();
    gone(BOARD, BOARD, { path: GONE_DRAWING, fileKind: "text", mode: "source" });

    const saved = await saveGoneDraftAsNewDraft(TAB);

    expect({ saved, made: r.createDraft.mock.calls.length, drawings: r.createDiagram.mock.calls.length,
      written: r.write.mock.calls, tab: held(), kind: readTab(TAB)?.fileKind, mode: readTab(TAB)?.mode }).toEqual({
      saved: true, made: 0, drawings: 1, written: [[NEW_DRAWING, BOARD]],
      tab: { path: NEW_DRAWING, content: BOARD, saved: BOARD, missing: false, unsaved: false, mtimeNs: "12" },
      kind: "text", mode: "source",
    });
  });

  test("ends a Reload still reading the gone draft, whose answer then marks nothing on the new draft", async () => {
    const r = routes();
    gone();
    let answer: (e: Error) => void = () => {};
    r.readStream.mockImplementation(() => new Promise((_, reject) => (answer = reject)));
    const reloading = reloadTabFromDisk(TAB);
    await vi.waitFor(() => expect(readTab(TAB)?.loading).toBe(true));

    const saved = await saveGoneDraftAsNewDraft(TAB);
    const moved = { ...held(), loading: readTab(TAB)?.loading };
    answer(new ApiError(404, "no such file"));
    await reloading;

    expect({ saved, moved, after: { ...held(), loading: readTab(TAB)?.loading } }).toEqual({
      saved: true,
      moved: { path: NEW, content: TEXT, saved: TEXT, missing: false, unsaved: false, mtimeNs: "12", loading: false },
      after: { path: NEW, content: TEXT, saved: TEXT, missing: false, unsaved: false, mtimeNs: "12", loading: false },
    });
  });

  test("is not marked missing on the new draft by a list asked for before that draft existed", async () => {
    const r = routes();
    gone();
    // A list is out since before the save, so it names no new draft, and it
    // is answered as the tab lands on that draft.
    let answer: (list: DraftList) => void = () => {};
    r.list.mockReturnValueOnce(new Promise<DraftList>((resolve) => (answer = resolve)));
    const early = refreshDrafts();
    notice.mockImplementation((said) => {
      if (said.startsWith("Saved as new draft")) answer({ drafts: [], warnings: [] });
    });

    const saved = await saveGoneDraftAsNewDraft(TAB);
    await early;

    expect({ saved, lists: r.list.mock.calls.length, tab: held() }).toEqual({
      saved: true, lists: 2,
      tab: { path: NEW, content: TEXT, saved: TEXT, missing: false, unsaved: false, mtimeNs: "12" },
    });
  });

  test("asked twice while the first is out, makes one draft", async () => {
    const r = routes();
    gone();
    let made: (created: { path: string; name: string }) => void = () => {};
    r.createDraft.mockImplementation(() => new Promise((resolve) => (made = resolve)));

    const first = saveGoneDraftAsNewDraft(TAB);
    const second = saveGoneDraftAsNewDraft(TAB);
    await vi.waitFor(() => expect(r.createDraft).toHaveBeenCalled());
    made({ path: NEW, name: "untitled-10" });

    expect({ answers: await Promise.all([first, second]), made: r.createDraft.mock.calls.length,
      written: r.write.mock.calls, tab: held() }).toEqual({
      answers: [true, false], made: 1, written: [[NEW, TEXT]],
      tab: { path: NEW, content: TEXT, saved: TEXT, missing: false, unsaved: false, mtimeNs: "12" },
    });
  });

  test("leaves a tab that left the gone draft while the text was written where it is", async () => {
    const r = routes();
    gone();
    // The news that the draft was saved to the workspace arrives while the
    // write is out, and the tab follows that file.
    r.write.mockImplementation(async () => {
      const t = readTab(TAB)!;
      t.path = "notes/final.md";
      t.fileMissing = null;
      return { mtime: 12, mtime_ns: "12" };
    });

    const saved = await saveGoneDraftAsNewDraft(TAB);

    expect({ saved, written: r.write.mock.calls.length, tab: held() }).toEqual({
      saved: true, written: 1,
      tab: { path: "notes/final.md", content: TEXT, saved: TEXT, missing: false, unsaved: false, mtimeNs: "10" },
    });
  });
});

describe("Save as new draft that fails", () => {
  const AS_IT_WAS = { path: GONE, content: TEXT, saved: TEXT, missing: true, unsaved: false, mtimeNs: "10" };

  test("at the new draft: the tab keeps its text and its missing state, and the status line says why", async () => {
    const r = routes();
    gone();
    r.createDraft.mockRejectedValue(new Error("the drafts are full"));

    const saved = await saveGoneDraftAsNewDraft(TAB);

    expect({ saved, written: r.write.mock.calls.length, tab: held() }).toEqual({ saved: false, written: 0, tab: AS_IT_WAS });
    expect(notice).toHaveBeenLastCalledWith("Save as new draft failed: the drafts are full");
  });

  test("at the new draft, with no answer in time: the status line says the draft may have been made, and asks the list", async () => {
    const r = routes();
    gone();
    r.createDraft.mockRejectedValue(new UncertainOutcomeError("POST", "/api/drafts/new", 10_000));

    const saved = await saveGoneDraftAsNewDraft(TAB);

    expect({ saved, written: r.write.mock.calls.length, listed: r.list.mock.calls.length, tab: held() }).toEqual({
      saved: false, written: 0, listed: 1, tab: AS_IT_WAS,
    });
    expect(notice).toHaveBeenLastCalledWith(
      "Save as new draft failed: making the new draft may have completed: no answer within 10 s",
    );
  });

  test("at the write: the tab keeps its text and its missing state, and the status line says why", async () => {
    const r = routes();
    gone();
    r.write.mockRejectedValue(new Error("the disk is full"));

    const saved = await saveGoneDraftAsNewDraft(TAB);

    expect({ saved, written: r.write.mock.calls, listed: r.list.mock.calls.length, tab: held() }).toEqual({
      saved: false, written: [[NEW, TEXT]], listed: 1, tab: AS_IT_WAS,
    });
    expect(notice).toHaveBeenLastCalledWith("Save as new draft failed: the disk is full");
  });

  test("at the write, with text the tab has not saved: the tab still reads unsaved over its base", async () => {
    const r = routes();
    gone("typed and never saved\n", "as saved\n");
    r.write.mockRejectedValue(new Error("the disk is full"));

    const saved = await saveGoneDraftAsNewDraft(TAB);

    expect({ saved, tab: held() }).toEqual({
      saved: false,
      tab: { path: GONE, content: "typed and never saved\n", saved: "as saved\n", missing: true, unsaved: true, mtimeNs: "10" },
    });
  });

  // A save refuses a drawing's text that does not parse, and so does this
  // one: the board would open over a scene it cannot read.
  test("over a drawing's text that does not parse: nothing is made, and the status line says why", async () => {
    const r = routes();
    const unparsed = '{ "type": "excalidraw", "elements": [], }';
    gone(unparsed, BOARD, { path: GONE_DRAWING, fileKind: "text", mode: "source" });

    const saved = await saveGoneDraftAsNewDraft(TAB);

    expect({ saved, made: r.createDiagram.mock.calls.length + r.createDraft.mock.calls.length,
      written: r.write.mock.calls.length, tab: held() }).toEqual({
      saved: false, made: 0, written: 0,
      tab: { path: GONE_DRAWING, content: unparsed, saved: BOARD, missing: true, unsaved: true, mtimeNs: "10" },
    });
    expect(notice).toHaveBeenLastCalledWith(expect.stringMatching(/^Save as new draft failed: the drawing does not parse \(.+\)$/));
  });
});

describe("Save as new draft, asked again after an attempt that made a draft", () => {
  type Routes = ReturnType<typeof routes>;
  const AS_IT_WAS = { path: GONE, content: TEXT, saved: TEXT, missing: true, unsaved: false, mtimeNs: "10" };
  const ON_THE_FIRST = { path: NEW, content: TEXT, saved: TEXT, missing: false, unsaved: false, mtimeNs: "12" };
  const stale = () => new ApiError(409, "draft `untitled-9` session closed", { code: "draft_stale", name: "untitled-9" });

  /// The first ask: the draft is made, and its write fails or gets no answer.
  async function madeAndNotWritten(r: Routes, why: unknown = new TypeError("Failed to fetch")): Promise<void> {
    r.write.mockRejectedValueOnce(why);
    expect(await saveGoneDraftAsNewDraft(TAB)).toBe(false);
  }

  /// A second draft is made: the server answers with it, and lists it with
  /// `others`.
  function makesAnother(r: Routes, ...others: Array<[name: string, path: string]>): void {
    r.createDraft.mockResolvedValue({ path: NEWER, name: "untitled-11" });
    r.list.mockResolvedValue({
      drafts: [...others, ["untitled-11", NEWER] as const].map(([name, path]) => ({
        name, draftId: `life-${name}`, path, hasAttachments: false, busy: false,
      })),
      warnings: [],
    });
  }

  /// The files route's read of the draft the first ask made, holding
  /// `content`; any other draft is the gone one.
  function holds(r: Routes, content: string, over: { authority_version?: number; authority_epoch?: string } = {},
    at = NEW): void {
    r.read.mockImplementation(async (path) => {
      if (path !== at) throw stale();
      return { path, content, mtime: 11, mtime_ns: "11", writable: true, ...over };
    });
  }

  test("writes into the draft the first attempt made, over the seed it still holds, and makes no second draft", async () => {
    const r = routes();
    gone();
    await madeAndNotWritten(r);
    holds(r, DRAFT_SEED);

    const saved = await saveGoneDraftAsNewDraft(TAB);

    expect({ saved, made: r.createDraft.mock.calls.length, read: r.read.mock.calls, written: r.write.mock.calls,
      tab: held() }).toEqual({
      saved: true, made: 1, read: [[NEW]],
      // The second write names what the read found, so text another writer
      // put there after the read is met as the write conflict.
      written: [[NEW, TEXT], [NEW, TEXT, "11", 11, null, DRAFT_SEED, null]],
      tab: ON_THE_FIRST,
    });
    expect(notice).toHaveBeenLastCalledWith("Saved as new draft untitled-10");
  });

  test("writes into it again where the first write landed and only its answer was lost", async () => {
    const r = routes();
    gone();
    await madeAndNotWritten(r);
    holds(r, TEXT);

    const saved = await saveGoneDraftAsNewDraft(TAB);

    expect({ saved, made: r.createDraft.mock.calls.length, written: r.write.mock.calls, tab: held() }).toEqual({
      saved: true, made: 1, written: [[NEW, TEXT], [NEW, TEXT, "11", 11, null, TEXT, null]], tab: ON_THE_FIRST,
    });
  });

  test("names the version and the session object of a draft a live session holds", async () => {
    const r = routes();
    gone();
    await madeAndNotWritten(r);
    holds(r, DRAFT_SEED, { authority_version: 4, authority_epoch: "object-1" });

    const saved = await saveGoneDraftAsNewDraft(TAB);

    expect({ saved, written: r.write.mock.calls.at(-1) }).toEqual({
      saved: true, written: [NEW, TEXT, "11", 11, 4, DRAFT_SEED, "object-1"],
    });
  });

  test("still makes one draft over three asks, and takes a text an earlier ask sent as its own", async () => {
    const r = routes();
    gone();
    await madeAndNotWritten(r);
    // The tab's text changes between the asks, and the second ask's write
    // gets no answer either.
    readTab(TAB)!.content = "a later text\n";
    holds(r, DRAFT_SEED);
    await madeAndNotWritten(r);
    // The first ask's write is the one that landed.
    holds(r, TEXT);

    const saved = await saveGoneDraftAsNewDraft(TAB);

    expect({ saved, made: r.createDraft.mock.calls.length, written: r.write.mock.calls, tab: held() }).toEqual({
      saved: true, made: 1,
      written: [[NEW, TEXT], [NEW, "a later text\n", "11", 11, null, DRAFT_SEED, null],
        [NEW, "a later text\n", "11", 11, null, TEXT, null]],
      tab: { ...ON_THE_FIRST, content: "a later text\n", saved: "a later text\n" },
    });
  });

  test("of a drawing writes into the drawing the first attempt made", async () => {
    const r = routes();
    gone(BOARD, BOARD, { path: GONE_DRAWING, fileKind: "text", mode: "source" });
    await madeAndNotWritten(r);
    holds(r, BOARD_SEED, {}, NEW_DRAWING);

    const saved = await saveGoneDraftAsNewDraft(TAB);

    expect({ saved, made: r.createDiagram.mock.calls.length + r.createDraft.mock.calls.length,
      written: r.write.mock.calls, path: readTab(TAB)?.path }).toEqual({
      saved: true, made: 1, written: [[NEW_DRAWING, BOARD], [NEW_DRAWING, BOARD, "11", 11, null, BOARD_SEED, null]],
      path: NEW_DRAWING,
    });
  });

  test("makes another draft where the first holds text that is not the tab's, and writes nothing over that text", async () => {
    const r = routes();
    gone();
    await madeAndNotWritten(r);
    // Another tab or window opened the draft the first ask left and typed.
    holds(r, "typed there since\n");
    makesAnother(r, ["untitled-10", NEW]);

    const saved = await saveGoneDraftAsNewDraft(TAB);

    expect({ saved, made: r.createDraft.mock.calls.length, written: r.write.mock.calls, tab: held() }).toEqual({
      saved: true, made: 2, written: [[NEW, TEXT], [NEWER, TEXT]], tab: { ...ON_THE_FIRST, path: NEWER },
    });
    expect(notice).toHaveBeenLastCalledWith("Saved as new draft untitled-11");
  });

  test.each([
    ["answers that its file is gone", (r: Routes) => r.read.mockRejectedValue(new ApiError(404, "no such file"))],
    // The server answers a request on a lifetime that ended as stale, and
    // the list, which no longer has the draft, says it is gone.
    ["is gone from the drafts list", (r: Routes) => r.list.mockResolvedValueOnce({ drafts: [], warnings: [] })],
  ])("makes another draft where the first %s", async (_what, goes) => {
    const r = routes();
    gone();
    await madeAndNotWritten(r);
    makesAnother(r);
    goes(r);

    const saved = await saveGoneDraftAsNewDraft(TAB);

    expect({ saved, made: r.createDraft.mock.calls.length, written: r.write.mock.calls, tab: held() }).toEqual({
      saved: true, made: 2, written: [[NEW, TEXT], [NEWER, TEXT]], tab: { ...ON_THE_FIRST, path: NEWER },
    });
  });

  test("that cannot read the draft it made leaves the tab as it was, and the next ask writes into that draft", async () => {
    const r = routes();
    gone();
    await madeAndNotWritten(r);
    r.read.mockRejectedValue(new TypeError("Failed to fetch"));

    const unread = await saveGoneDraftAsNewDraft(TAB);
    const after = { made: r.createDraft.mock.calls.length, writes: r.write.mock.calls.length, tab: held(),
      said: notice.mock.calls.at(-1)?.[0] };
    holds(r, DRAFT_SEED);
    const saved = await saveGoneDraftAsNewDraft(TAB);

    expect({ unread, after, saved, made: r.createDraft.mock.calls.length, tab: held() }).toEqual({
      unread: false,
      after: { made: 1, writes: 1, tab: AS_IT_WAS, said: "Save as new draft failed: Failed to fetch" },
      saved: true, made: 1, tab: ON_THE_FIRST,
    });
  });

  test("that meets another writer's change between its read and its write leaves the tab and that change as they were", async () => {
    const r = routes();
    gone();
    await madeAndNotWritten(r);
    holds(r, DRAFT_SEED);
    r.write.mockRejectedValueOnce(new ApiError(409, "file changed on disk since it was read", { code: "write_conflict" }));

    const saved = await saveGoneDraftAsNewDraft(TAB);

    expect({ saved, made: r.createDraft.mock.calls.length, written: r.write.mock.calls, tab: held() }).toEqual({
      saved: false, made: 1, written: [[NEW, TEXT], [NEW, TEXT, "11", 11, null, DRAFT_SEED, null]], tab: AS_IT_WAS,
    });
    expect(notice).toHaveBeenLastCalledWith("Save as new draft failed: file changed on disk since it was read");
  });

  test("makes a new draft for a tab that has left the gone draft the first was made for", async () => {
    const r = routes();
    gone();
    await madeAndNotWritten(r);
    // The tab is on another draft by now, which went too, with that draft's
    // text: the draft made for the first one may hold the first one's text.
    const elsewhere = draftPath("untitled-12");
    const t = readTab(TAB)!;
    t.path = elsewhere;
    t.fileMissing = { path: elsewhere, fragment: null };
    t.content = "another draft's words\n";
    t.saved = "another draft's words\n";
    holds(r, TEXT);
    makesAnother(r, ["untitled-10", NEW]);

    const saved = await saveGoneDraftAsNewDraft(TAB);

    expect({ saved, made: r.createDraft.mock.calls.length, read: r.read.mock.calls.length, written: r.write.mock.calls,
      tab: held() }).toEqual({
      saved: true, made: 2, read: 0, written: [[NEW, TEXT], [NEWER, "another draft's words\n"]],
      tab: { ...ON_THE_FIRST, path: NEWER, content: "another draft's words\n", saved: "another draft's words\n" },
    });
  });

  test("makes a new draft for a tab of the same id once the tab the first was made for has closed", async () => {
    const r = routes();
    gone();
    await madeAndNotWritten(r);
    // The tab closes, and another tab's ask runs while it is closed.
    const other = draftPath("untitled-12");
    resetLayout([fileTab({ id: "other-tab", path: other, content: "x\n", saved: "x\n",
      fileMissing: { path: other, fragment: null } })]);
    r.createDraft.mockResolvedValue({ path: draftPath("untitled-13"), name: "untitled-13" });
    await saveGoneDraftAsNewDraft("other-tab");
    gone();
    holds(r, DRAFT_SEED);
    makesAnother(r, ["untitled-10", NEW], ["untitled-13", draftPath("untitled-13")]);
    const before = { made: r.createDraft.mock.calls.length, read: r.read.mock.calls.length };

    const saved = await saveGoneDraftAsNewDraft(TAB);

    expect({ saved, made: r.createDraft.mock.calls.length - before.made, read: r.read.mock.calls.length - before.read,
      written: r.write.mock.calls.at(-1), tab: held() }).toEqual({
      saved: true, made: 1, read: 0, written: [NEWER, TEXT], tab: { ...ON_THE_FIRST, path: NEWER },
    });
  });

  test("makes a new draft where the tab is back on a gone draft after it moved onto the one made for it", async () => {
    const r = routes();
    gone();
    await madeAndNotWritten(r);
    holds(r, DRAFT_SEED);
    expect(await saveGoneDraftAsNewDraft(TAB)).toBe(true);
    // The draft the tab moved onto is the tab's file now, no longer one kept
    // for a retry: a later ask from the same gone path makes its own.
    gone();
    holds(r, TEXT);
    makesAnother(r, ["untitled-10", NEW]);
    const reads = r.read.mock.calls.length;

    const saved = await saveGoneDraftAsNewDraft(TAB);

    expect({ saved, made: r.createDraft.mock.calls.length, read: r.read.mock.calls.length - reads,
      written: r.write.mock.calls.at(-1), tab: held() }).toEqual({
      saved: true, made: 2, read: 0, written: [NEWER, TEXT], tab: { ...ON_THE_FIRST, path: NEWER },
    });
  });
});

describe("Save as new draft has nothing to save", () => {
  test.each([
    ["a new draft's seed", () => gone(DRAFT_SEED)],
    ["a new drawing's seed", () => gone(BOARD_SEED, BOARD_SEED, { path: GONE_DRAWING, fileKind: "text", mode: "source" })],
    ["no text", () => gone("")],
    ["text, on a draft that is there", () => gone(TEXT, TEXT, { fileMissing: null })],
    ["text, on a workspace file that is gone", () => gone(TEXT, TEXT, { path: "notes/gone.md" })],
  ])("for a tab that holds %s: it makes no draft and leaves the tab as it is", async (_what, open) => {
    const r = routes();
    open();
    const before = held();

    const saved = await saveGoneDraftAsNewDraft(TAB);

    expect({ saved, made: r.createDraft.mock.calls.length + r.createDiagram.mock.calls.length,
      written: r.write.mock.calls.length, tab: held() }).toEqual({ saved: false, made: 0, written: 0, tab: before });
  });
});
