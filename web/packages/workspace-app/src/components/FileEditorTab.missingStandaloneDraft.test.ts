// @vitest-environment jsdom
//
// A standalone window's draft is a file under the tenant's drafts directory,
// so its tab, missing that file, shows the state of any file that went: File
// moved or deleted, the re-opens, Find. Its text has no other copy once the
// draft is gone, whether the tab reads saved or not. While the tab holds text
// that is not a new draft's seed, that state shows the text read-only and
// offers Save as new draft, which this window can make: the tenant that
// names a drafts directory serves the route that makes one. A tab that holds
// only the seed, or nothing, is offered what it was.
//
// The window's capabilities are those of a standalone window whose tenant
// serves files and drafts, and the draft routes are stubbed, so each case
// reads the requests the save made and the tab the layout holds afterwards.

import { mount, tick, unmount } from "svelte";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

vi.mock("../state/windowCaps", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../state/windowCaps")>()),
  windowCaps: { workspace: false, files: true, drafts: true, terminal: true },
}));

import FileEditorTab from "./FileEditorTab.svelte";
import { serveMeta } from "../__tests__/standalone";
import { closeTabsAndForgetKeptDrafts, fileTab } from "../__tests__/tabs";
import { api } from "../api/client";
import { UncertainOutcomeError } from "../api/errors";
import { setFetchImpl } from "../api/transport";
import { trackTimers, type TimerTrack } from "../demo/timers";
import { confirmState, resolveConfirm } from "../state/confirm.svelte";
import { flushPendingBufferWrites, readEditorBuffer } from "../state/editorBuffer";
import { dismissStatus, ui } from "../state/store.svelte";
import { closeTab, isDirty, layout, type FileTab, type LeafNode } from "../state/tabs.svelte";
import { standaloneDrafts } from "../state/workspace.svelte";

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

const PANE = "missing-standalone-draft-pane";
const DRAFTS_DIR = "home/u/.chan/Drafts";
const GONE = `${DRAFTS_DIR}/untitled/draft.md`;
const NEW = `${DRAFTS_DIR}/untitled-2/draft.md`;
const GONE_BOARD = `${DRAFTS_DIR}/untitled-3/untitled-3.excalidraw`;
const NEW_BOARD = `${DRAFTS_DIR}/untitled-4/untitled-4.excalidraw`;
const TEXT = "# Notes\n\nthe only copy of these words\n";
const BOARD = '{ "type": "excalidraw", "elements": [] }';
/// Mirror of the server's seed for a new draft.
const DRAFT_SEED = "# Draft\n";
const NAMED = "Text of the file that was moved or deleted";
const OFFERED = "This tab may hold the only copy of the draft's text. Save as new draft writes it to a new draft.";
const mounted: Array<Record<string, unknown>> = [];
let timers: TimerTrack;

/// The routes a standalone tenant that serves drafts answers the save by: a
/// new draft or drawing is made and takes a write. It serves no drafts list.
function routes() {
  return {
    createDraft: vi.spyOn(api, "createDraft").mockResolvedValue({ path: NEW, name: "untitled-2" }),
    createDiagram: vi.spyOn(api, "createDiagram").mockResolvedValue({ path: NEW_BOARD, name: "untitled-4" }),
    write: vi.spyOn(api, "write").mockResolvedValue({ mtime: 12, mtime_ns: "12" }),
    list: vi.spyOn(api, "listDrafts"),
  };
}

beforeEach(() => {
  timers = trackTimers();
  window.history.replaceState({}, "", "/?kind=terminal&w=w-mini");
  serveMeta("chan-files", true);
  serveMeta("chan-drafts", true);
  standaloneDrafts.dir = DRAFTS_DIR;
  // Every request the case does not stub is one this tenant does not serve.
  setFetchImpl(async () => new Response(JSON.stringify({ error: "not served" }), { status: 404 }));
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
  await closeTabsAndForgetKeptDrafts();
  standaloneDrafts.dir = null;
  setFetchImpl(null);
  serveMeta("chan-files", false);
  serveMeta("chan-drafts", false);
  window.history.replaceState({}, "", "/");
  timers.release();
  vi.restoreAllMocks();
});

async function settle(turns = 6): Promise<void> {
  for (let i = 0; i < turns; i += 1) {
    await tick();
    await new Promise((r) => setTimeout(r, 0));
  }
}

/// A tab on the gone draft, missing its file, holding `content` over `saved`.
function goneTab(content: string, saved = content, over: Partial<FileTab> = {}): FileTab {
  const path = over.path ?? GONE;
  return fileTab({ id: "gone-draft", path, content, saved, savedMtime: 10, savedMtimeNs: "10",
    fileMissing: { path, fragment: null }, ...over });
}

/// Seat `seed` alone in one pane and mount it; answers its host and the tab
/// as the layout holds it.
async function host(seed: FileTab): Promise<{ target: HTMLElement; tab: FileTab }> {
  layout.nodes = { [PANE]: { kind: "leaf", id: PANE, tabs: [seed], activeTabId: seed.id } };
  layout.rootId = PANE;
  layout.activePaneId = PANE;
  const tab = (layout.nodes[PANE] as LeafNode).tabs[0] as FileTab;
  const target = document.body.appendChild(document.createElement("div"));
  mounted.push(mount(FileEditorTab, { target, props: { tab, active: true, focused: false } }));
  await settle();
  return { target, tab };
}

function labels(target: HTMLElement): string[] {
  return [...target.querySelectorAll<HTMLButtonElement>(".missing-actions button")].map(
    (b) => b.textContent?.trim() ?? "",
  );
}

function button(target: HTMLElement, label: string): HTMLButtonElement {
  const found = [...target.querySelectorAll<HTMLButtonElement>(".missing-actions button")].find(
    (b) => b.textContent?.trim() === label,
  );
  if (!found) throw new Error(`no ${label} button`);
  return found;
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

describe("the missing state of a standalone window's tab whose draft is gone", () => {
  test("shows the saved text the tab holds, read-only, and offers Save as new draft beside the re-opens", async () => {
    const { target } = await host(goneTab(TEXT));

    expect({ shown: shown(target), actions: labels(target), says: sentences(target),
      title: target.querySelector(".missing-title")?.textContent, record: stored(GONE) }).toEqual({
      shown: { text: TEXT, readOnly: true, name: NAMED }, actions: ["Save as new draft", "Re-open", "Find", "Close"],
      says: [OFFERED], title: "File moved or deleted", record: TEXT,
    });
  });

  test("still shows it, offered to save, after Keep editing at the tab's close", async () => {
    const { target, tab } = await host(goneTab(TEXT));

    const closing = closeTab(PANE, tab.id);
    await vi.waitFor(() => expect(confirmState.open).toBe(true));
    const asked = confirmState.message;
    resolveConfirm(false);
    await closing;
    await settle(2);

    expect({ asked, tab: { content: tab.content, missing: tab.fileMissing !== null }, shown: shown(target)?.text ?? null,
      actions: labels(target), record: stored(GONE) }).toEqual({
      asked: "draft.md holds the only copy of its text: its draft was moved or deleted. Its text will be lost.",
      tab: { content: TEXT, missing: true }, shown: TEXT,
      actions: ["Save as new draft", "Re-open", "Find", "Close"], record: TEXT,
    });
  });

  test("shows text the tab has not saved, beside Save here and Save as new draft", async () => {
    const { target } = await host(goneTab("typed and never saved\n", "as saved\n"));

    expect({ shown: shown(target), actions: labels(target), says: sentences(target) }).toEqual({
      shown: { text: "typed and never saved\n", readOnly: true, name: NAMED },
      actions: ["Save here", "Save as new draft", "Find", "Close"],
      says: ["The unsaved edits are still in this tab. Save here writes them to this path again.", OFFERED],
    });
  });

  test.each([["only blank lines", "\n\n"], ["only spaces", "   "]])("shows a text of %s as it is", async (_what, content) => {
    const { target } = await host(goneTab(content));

    expect({ shown: shown(target), actions: labels(target) }).toEqual({
      shown: { text: content, readOnly: true, name: NAMED }, actions: ["Save as new draft", "Re-open", "Find", "Close"],
    });
  });

  // A guard: a tab that holds a new draft's seed, or nothing, is offered
  // what it was, and shows no text.
  test.each([["a new draft's seed", DRAFT_SEED], ["no text", ""]])("shows no text and offers no save for a tab that holds %s", async (_what, content) => {
    const { target } = await host(goneTab(content));

    expect({ shown: shown(target), actions: labels(target), says: sentences(target), record: stored(GONE) }).toEqual({
      shown: null, actions: ["Re-open", "Find", "Close"], says: [], record: null,
    });
  });
});

describe("Save as new draft, from the missing state of a standalone window's draft", () => {
  test("makes a draft in this window, writes the text into it and moves the tab there, saved", async () => {
    const r = routes();
    const { target, tab } = await host(goneTab(TEXT));
    const before = stored(GONE);

    button(target, "Save as new draft").click();
    await vi.waitFor(() => expect(tab.path).not.toBe(GONE));
    await settle();

    expect({
      before,
      made: r.createDraft.mock.calls.length,
      drawings: r.createDiagram.mock.calls.length,
      written: r.write.mock.calls,
      lists: r.list.mock.calls.length,
      tab: { path: tab.path, content: tab.content, saved: tab.saved, missing: tab.fileMissing !== null, unsaved: isDirty(tab),
        mtimeNs: tab.savedMtimeNs ?? null },
      missingState: target.querySelector(".missing-file-state") !== null,
      goneRecord: stored(GONE),
      newRecord: stored(NEW),
      status: ui.status,
    }).toEqual({
      before: TEXT,
      made: 1,
      drawings: 0,
      written: [[NEW, TEXT]],
      lists: 0,
      tab: { path: NEW, content: TEXT, saved: TEXT, missing: false, unsaved: false, mtimeNs: "12" },
      missingState: false,
      goneRecord: null,
      newRecord: null,
      status: "Saved as new draft untitled-2",
    });
  });

  test("saves a drawing's text as a new drawing", async () => {
    const r = routes();
    const { target, tab } = await host(goneTab(BOARD, BOARD, { path: GONE_BOARD, fileKind: "text", mode: "source" }));
    const offered = { shown: shown(target), actions: labels(target) };

    button(target, "Save as new draft").click();
    await vi.waitFor(() => expect(tab.path).not.toBe(GONE_BOARD));
    await settle();

    expect({ offered, made: r.createDraft.mock.calls.length, drawings: r.createDiagram.mock.calls.length,
      written: r.write.mock.calls, tab: { path: tab.path, saved: tab.saved, missing: tab.fileMissing !== null } }).toEqual({
      offered: { shown: { text: BOARD, readOnly: true, name: NAMED }, actions: ["Save as new draft", "Re-open", "Find", "Close"] },
      made: 0, drawings: 1, written: [[NEW_BOARD, BOARD]],
      tab: { path: NEW_BOARD, saved: BOARD, missing: false },
    });
  });

  test("that fails leaves the text shown, the tab missing its file and the record kept, and says why", async () => {
    const r = routes();
    r.write.mockRejectedValue(new Error("the disk is full"));
    const { target, tab } = await host(goneTab(TEXT));

    button(target, "Save as new draft").click();
    await vi.waitFor(() => expect(r.write).toHaveBeenCalled());
    await settle();

    expect({
      status: ui.status,
      tab: { path: tab.path, content: tab.content, saved: tab.saved, missing: tab.fileMissing !== null },
      shown: shown(target)?.text ?? null,
      actions: labels(target),
      offeredAgain: !button(target, "Save as new draft").disabled,
      record: stored(GONE),
      lists: r.list.mock.calls.length,
    }).toEqual({
      status: "Save as new draft failed: the disk is full",
      tab: { path: GONE, content: TEXT, saved: TEXT, missing: true },
      shown: TEXT,
      actions: ["Save as new draft", "Re-open", "Find", "Close"],
      offeredAgain: true,
      record: TEXT,
      // The tenant serves no drafts list, so none is asked for.
      lists: 0,
    });
  });

  test("whose making gets no answer in time says the draft may have been made, and asks for no list", async () => {
    const r = routes();
    r.createDraft.mockRejectedValue(new UncertainOutcomeError("POST", "/api/drafts/new", 10_000));
    const { target, tab } = await host(goneTab(TEXT));

    button(target, "Save as new draft").click();
    await vi.waitFor(() => expect(ui.status).not.toBeNull());
    await settle();

    expect({ status: ui.status, path: tab.path, written: r.write.mock.calls.length, lists: r.list.mock.calls.length }).toEqual({
      status: "Save as new draft failed: making the new draft may have completed: no answer within 10 s",
      path: GONE, written: 0, lists: 0,
    });
  });
});
