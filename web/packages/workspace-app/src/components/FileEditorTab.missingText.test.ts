// @vitest-environment jsdom
//
// A tab whose file went may hold the only copy of its text, whether it reads
// saved or not: the file was deleted, or moved where this tab does not
// follow. While such a tab holds text (whitespace is text) its close asks
// before it drops it, its recovery record is kept, its missing state shows
// the text read-only, and Save here writes it to the tab's path again. A tab
// that holds no text has nothing to lose: it closes unasked, keeps no record
// and shows no text, as before. A gone draft's tab has its own rule
// (`FileEditorTab.missingDraft`, `FileEditorTab.missingStandaloneDraft`).
//
// The tab is mounted over the in-memory demo workspace, which has no file at
// the tab's path.

import { mount, tick, unmount } from "svelte";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import FileEditorTab from "./FileEditorTab.svelte";
import { fileTab } from "../__tests__/tabs";
import { api } from "../api/client";
import { ApiError } from "../api/errors";
import { installDemoWorkspace, uninstallDemoWorkspace } from "../demo/install";
import { trackTimers, type TimerTrack } from "../demo/timers";
import { confirmState, resolveConfirm } from "../state/confirm.svelte";
import { flushPendingBufferWrites, readEditorBuffer, SESSION_ID } from "../state/editorBuffer";
import { dismissStatus, refreshWorkspace } from "../state/store.svelte";
import {
  cancelMissingFileCheck,
  closeTab,
  closeTabsInPane,
  holdsOnlyCopyText,
  isDocAttached,
  layout,
  markTabFileMissing,
  scheduleMissingFileCheck,
  type FileTab,
  type LeafNode,
} from "../state/tabs.svelte";

class TestResizeObserver {
  observe() {}
  unobserve() {}
  disconnect() {}
}
globalThis.ResizeObserver = TestResizeObserver as unknown as typeof ResizeObserver;
Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);
Object.defineProperty(window, "matchMedia", {
  configurable: true,
  value: (query: string) => ({
    matches: false,
    media: query,
    onchange: null,
    addEventListener() {},
    removeEventListener() {},
    addListener() {},
    removeListener() {},
    dispatchEvent() {
      return false;
    },
  }),
});

const PANE = "missing-text-pane";
const GONE = "notes/gone.md";
const GONE_TOO = "notes/gone-too.md";
const OTHER = "notes/other.md";
const TEXT = "# Gone\n\nthe only copy of these words\n";
const ASKED = "gone.md may hold the only copy of its text: its file was moved or deleted. Its text will be lost.";
const mounted: Array<Record<string, unknown>> = [];
let timers: TimerTrack;

beforeEach(async () => {
  timers = trackTimers();
  installDemoWorkspace({
    metadata: { workspaceRoot: "demo", label: "demo", generatedAt: 1_700_000_000_000, fileCount: 1, textCount: 1 },
    files: [{ path: OTHER, kind: "document", size: 8, mtime: 100, content: "# Other\n" }],
  });
  await refreshWorkspace();
  localStorage.clear();
});

afterEach(async () => {
  if (confirmState.open) resolveConfirm(false);
  for (const view of mounted.splice(0)) unmount(view);
  document.body.innerHTML = "";
  dismissStatus();
  await settle();
  flushPendingBufferWrites();
  localStorage.clear();
  uninstallDemoWorkspace();
  timers.release();
  vi.restoreAllMocks();
});

async function settle(turns = 6): Promise<void> {
  for (let i = 0; i < turns; i += 1) {
    await tick();
    await new Promise((r) => setTimeout(r, 0));
  }
}

/// A tab on `path`, whose file is not in the workspace, holding `content`
/// over `saved`, missing its file.
function goneTab(content: string, saved = content, path = GONE, id = "gone-tab", over: Partial<FileTab> = {}): FileTab {
  return fileTab({ id, path, content, saved, savedMtime: 1, savedMtimeNs: "1000000000",
    fileMissing: { path, fragment: null }, ...over });
}

/// Seat `seeds` in one pane and mount each; answers the first one's host and
/// the tabs as the layout holds them.
async function host(...seeds: FileTab[]): Promise<{ target: HTMLElement; tabs: FileTab[] }> {
  layout.nodes = { [PANE]: { kind: "leaf", id: PANE, tabs: seeds, activeTabId: seeds[0]!.id } };
  layout.rootId = PANE;
  layout.activePaneId = PANE;
  const tabs = (layout.nodes[PANE] as LeafNode).tabs as FileTab[];
  const targets = tabs.map((tab, i) => {
    const target = document.body.appendChild(document.createElement("div"));
    mounted.push(mount(FileEditorTab, { target, props: { tab, active: i === 0, focused: false } }));
    return target;
  });
  await settle();
  return { target: targets[0]!, tabs };
}

function paneTabIds(): string[] {
  return ((layout.nodes[PANE] as LeafNode | undefined)?.tabs ?? []).map((t) => t.id);
}

function labels(target: HTMLElement): string[] {
  return [...target.querySelectorAll<HTMLButtonElement>(".missing-actions button")].map(
    (b) => b.textContent?.trim() ?? "",
  );
}

/// The text the missing state shows with the name its box carries, or null
/// where it shows none.
function shown(target: HTMLElement): { text: string; readOnly: boolean; name: string | null } | null {
  const box = target.querySelector<HTMLTextAreaElement>(".missing-file-state textarea");
  return box ? { text: box.value, readOnly: box.readOnly, name: box.getAttribute("aria-label") } : null;
}

/// The sentences of the missing state, whitespace collapsed.
function sentences(target: HTMLElement): string[] {
  return [...target.querySelectorAll(".missing-file-state .missing-suggest")].map(
    (line) => line.textContent?.replace(/\s+/g, " ").trim() ?? "",
  );
}

/// What recovery storage holds for `path` once every queued write has landed.
function stored(path: string): string | null {
  flushPendingBufferWrites();
  return readEditorBuffer(path)?.content ?? null;
}

/// Start the close of the pane's first tab and wait until it asks or the tab
/// is gone; answers what it asked, or null.
async function closeAsking(tabId: string): Promise<{ asked: string | null; closing: Promise<void> }> {
  const closing = closeTab(PANE, tabId);
  await vi.waitFor(() => expect(confirmState.open || !paneTabIds().includes(tabId)).toBe(true));
  return { asked: confirmState.open ? confirmState.message : null, closing };
}

describe("the close of a tab whose file went", () => {
  test("asks before it drops saved text, and Keep editing leaves the tab with its text shown, its record and Save here", async () => {
    const { target, tabs } = await host(goneTab(TEXT));
    const { asked, closing } = await closeAsking(tabs[0]!.id);
    const title = confirmState.title;
    resolveConfirm(false);
    await closing;
    await settle(2);

    expect({ asked, title, open: paneTabIds(), content: tabs[0]!.content, missing: tabs[0]!.fileMissing !== null,
      record: stored(GONE), save: labels(target).includes("Save here"), shown: shown(target)?.text ?? null }).toEqual({
      asked: ASKED, title: "Close without saving?", open: ["gone-tab"], content: TEXT, missing: true, record: TEXT,
      save: true, shown: TEXT,
    });
  });

  test("Close without saving closes it", async () => {
    const { tabs } = await host(goneTab(TEXT));
    const { asked, closing } = await closeAsking(tabs[0]!.id);
    resolveConfirm(true);
    await closing;

    expect({ asked, open: paneTabIds() }).toEqual({ asked: ASKED, open: [] });
  });

  test.each([["only blank lines", "\n\n"], ["only spaces", "   "], ["one line end", "\n"]])("asks for a text of %s", async (_what, content) => {
    const { tabs } = await host(goneTab(content));
    const { asked, closing } = await closeAsking(tabs[0]!.id);
    resolveConfirm(false);
    await closing;

    expect({ asked, open: paneTabIds() }).toEqual({ asked: ASKED, open: ["gone-tab"] });
  });

  test("of a pane's tabs asks once, naming each file that went", async () => {
    await host(goneTab(TEXT), goneTab("more\n", "more\n", GONE_TOO, "gone-too-tab"),
      fileTab({ id: "here-tab", path: OTHER, content: "# Other\n", saved: "# Other\n" }));
    const closing = closeTabsInPane(PANE);
    await vi.waitFor(() => expect(confirmState.open).toBe(true));
    const asked = confirmState.message;
    resolveConfirm(false);
    const closed = await closing;

    expect({ asked, closed, open: paneTabIds() }).toEqual({
      asked: "2 files were moved or deleted: gone.md and gone-too.md. Their tabs may hold the only copy of their text, which will be lost.",
      closed: false,
      open: ["gone-tab", "gone-too-tab", "here-tab"],
    });
  });

  // Guards: a tab that holds no text closes unasked; one that holds unsaved
  // text is asked about as before.
  test("closes a tab that holds no text unasked", async () => {
    const { tabs } = await host(goneTab(""));
    const { asked, closing } = await closeAsking(tabs[0]!.id);
    await closing;

    expect({ asked, open: paneTabIds() }).toEqual({ asked: null, open: [] });
  });

  test("asks about unsaved text as before", async () => {
    // chan-server refuses a write that names a file time over a file that is
    // gone as the write conflict with no time; the demo's server would take
    // it.
    vi.spyOn(api, "write").mockRejectedValue(new ApiError(409, "file changed on disk since it was read",
      { code: "write_conflict", disk_conflicted: false }));
    const { tabs } = await host(goneTab(TEXT, "# Gone\n"));
    const { asked, closing } = await closeAsking(tabs[0]!.id);
    resolveConfirm(false);
    await closing;

    expect({ asked, open: paneTabIds() }).toEqual({
      asked: "gone.md was not saved because its file was moved or deleted. Its changes will be lost.",
      open: ["gone-tab"],
    });
  });
});

describe("the recovery record of a tab whose file went", () => {
  test("is kept while the tab holds saved text", async () => {
    await host(goneTab(TEXT));

    // Past the write's debounce, with nothing flushed: the write lands on its
    // own, and nothing clears it after.
    await new Promise((r) => setTimeout(r, 650));
    await settle(2);
    const kept = readEditorBuffer(GONE);
    expect({ content: kept?.content ?? null, path: kept?.path ?? null, load: kept?.sessionId ?? null }).toEqual({
      content: TEXT, path: GONE, load: SESSION_ID,
    });
  });

  test("is written when the file goes under a tab that reads saved", async () => {
    const { tabs } = await host(fileTab({ id: "gone-tab", path: GONE, content: TEXT, saved: TEXT, savedMtime: 1,
      savedMtimeNs: "1000000000" }));
    const before = stored(GONE);

    markTabFileMissing(tabs[0]!.id);
    await settle(2);

    expect({ before, after: stored(GONE) }).toEqual({ before: null, after: TEXT });
  });

  test.each([["only blank lines", "\n\n"], ["only spaces", "   "]])("is kept for a text of %s", async (_what, content) => {
    await host(goneTab(content));

    expect(stored(GONE)).toBe(content);
  });

  // A guard: a tab with no text keeps no record.
  test("is not kept for a tab that holds no text", async () => {
    await host(goneTab(""));

    expect(stored(GONE)).toBeNull();
  });
});

// The watcher's word that a file was removed is checked by a read of the
// path, or, for a tab a live session holds, waits for that session's word.
// Until either answers, the file may be gone: the tab may hold the only copy
// of its text, saved or not (`holdsUncheckedFileText`). A page reload then
// must not lose it, so the tab's recovery record is kept from the moment the
// check is asked, as a missing file's is, and through a read that says
// nothing of the file and the wait before it is asked again. The watcher's
// word that the file is back answers the check, and the record of a tab that
// reads saved goes.
describe("the recovery record of a tab whose file a check has not answered for", () => {
  test.each([
    ["held by its live session", true],
    ["with no live session", false],
  ] as const)("%s: is written as the check is asked, kept while it has no answer, and let go once the file is back", async (_what, live) => {
    if (!live) localStorage.setItem("chan.docsync", "0");
    const { tabs } = await host(fileTab({ id: "checked-tab", path: OTHER, content: "# Other\n", saved: "# Other\n", savedMtime: 100 }));
    const tab = tabs[0]!;
    vi.spyOn(api, "readStream").mockRejectedValue(new TypeError("Failed to fetch"));
    // The mount settles first, so the check's start is all that changes.
    await new Promise((r) => setTimeout(r, 700));
    await settle(2);
    const before = { record: stored(OTHER), session: isDocAttached(tab) };

    scheduleMissingFileCheck(tab.id, OTHER);
    await settle(2);
    const asked = stored(OTHER);
    // Past the check's debounce: a read that fails says nothing of the file,
    // and the check waits to ask again.
    await new Promise((r) => setTimeout(r, 300));
    await settle(2);
    const unanswered = { record: stored(OTHER), onlyCopy: holdsOnlyCopyText(tab), loading: tab.loading, content: tab.content };
    cancelMissingFileCheck(tab.id);
    await settle(2);

    expect({ before, asked, unanswered, answered: stored(OTHER) }).toEqual({
      before: { record: null, session: live },
      asked: "# Other\n",
      unanswered: { record: "# Other\n", onlyCopy: true, loading: false, content: "# Other\n" },
      answered: null,
    });
  });
});

describe("the missing state of a tab whose file went", () => {
  const NAMED = "Text of the file that was moved or deleted";
  const BOARD = '{ "type": "excalidraw", "elements": [] }';

  test("shows the saved text the tab holds, read-only, beside Save here and the re-opens", async () => {
    const { target } = await host(goneTab(TEXT));

    expect({ shown: shown(target), actions: labels(target), says: sentences(target) }).toEqual({
      shown: { text: TEXT, readOnly: true, name: NAMED }, actions: ["Save here", "Re-open", "Find", "Close"],
      says: ["This tab may hold the only copy of the file's text. Save here writes it to this path again."],
    });
  });

  test("shows text the tab has not saved, beside Save here", async () => {
    const { target } = await host(goneTab("typed and never saved\n", "# Gone\n"));

    expect({ shown: shown(target), actions: labels(target), says: sentences(target) }).toEqual({
      shown: { text: "typed and never saved\n", readOnly: true, name: NAMED }, actions: ["Save here", "Find", "Close"],
      says: ["The unsaved edits are still in this tab. Save here writes them to this path again."],
    });
  });

  test.each([["only blank lines", "\n\n"], ["only spaces", "   "], ["one line end", "\n"]])("shows a text of %s as it is", async (_what, content) => {
    const { target } = await host(goneTab(content));

    expect({ shown: shown(target), actions: labels(target) }).toEqual({
      shown: { text: content, readOnly: true, name: NAMED }, actions: ["Save here", "Re-open", "Find", "Close"],
    });
  });

  test("shows a drawing's text as it is", async () => {
    const { target } = await host(goneTab(BOARD, BOARD, "notes/gone.excalidraw", "gone-tab", { fileKind: "text", mode: "canvas" }));

    expect({ shown: shown(target), actions: labels(target) }).toEqual({
      shown: { text: BOARD, readOnly: true, name: NAMED }, actions: ["Save here", "Re-open", "Find", "Close"],
    });
  });

  test("shows the text where Save here is held, under the sentences that say why", async () => {
    const { target } = await host(goneTab("typed and never saved\n", "# Gone\n", GONE, "gone-tab", { unresolvedLivePush: true }));

    expect({ shown: shown(target), actions: labels(target), held: target.querySelectorAll(".missing-held").length > 0,
      says: sentences(target)[0] }).toEqual({
      shown: { text: "typed and never saved\n", readOnly: true, name: NAMED }, actions: ["Save here", "Find", "Close"],
      held: true,
      says: "The unsaved edits are still in this tab. Save here cannot write them until the file is back at this path and live editing has checked whether the last sent edits arrived.",
    });
  });

  // Guards: a tab that holds no text shows none, and is offered what it was.
  test("shows no text for a tab that holds none", async () => {
    const { target } = await host(goneTab(""));

    expect({ shown: shown(target), actions: labels(target), says: sentences(target) }).toEqual({
      shown: null, actions: ["Re-open", "Find", "Close"], says: [],
    });
  });

  test("shows no text where an unsaved edit left the tab empty, and still offers Save here", async () => {
    const { target } = await host(goneTab("", "# Gone\n"));

    expect({ shown: shown(target), actions: labels(target) }).toEqual({ shown: null, actions: ["Save here", "Find", "Close"] });
  });
});

describe("Save here, on a tab whose file went", () => {
  test("is offered beside the re-opens where the tab reads saved, and writes its text to the path again", async () => {
    const { target, tabs } = await host(goneTab(TEXT));
    const offered = labels(target);
    [...target.querySelectorAll<HTMLButtonElement>(".missing-actions button")]
      .find((b) => b.textContent?.trim() === "Save here")!.click();
    await vi.waitFor(async () => expect((await api.read(GONE)).content).toBe(TEXT));
    await settle();

    expect({ offered, missing: tabs[0]!.fileMissing, saved: tabs[0]!.saved, record: stored(GONE),
      shown: shown(target) }).toEqual({
      offered: ["Save here", "Re-open", "Find", "Close"], missing: null, saved: TEXT, record: null, shown: null,
    });
  });

  test("is offered for a text of only whitespace", async () => {
    const { target } = await host(goneTab("\n"));

    expect(labels(target)).toEqual(["Save here", "Re-open", "Find", "Close"]);
  });

  // A guard: a tab that holds no text has nothing to write.
  test("is not offered to a tab that holds no text", async () => {
    const { target } = await host(goneTab(""));

    expect(labels(target)).toEqual(["Re-open", "Find", "Close"]);
  });
});
