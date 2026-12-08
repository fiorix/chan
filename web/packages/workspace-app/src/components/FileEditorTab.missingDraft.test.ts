// @vitest-environment jsdom
//
// A tab on a workspace's draft that is gone holds the only copy of its text,
// whether it reads saved or not. Its missing state shows that text, to read,
// select and copy, and offers to save it as a new draft, which moves the tab
// to that draft. While the tab holds the text its recovery record is kept, so
// a reload offers the text again. A tab that holds only a new draft's seed,
// or nothing, is only closed.
//
// The tab is mounted over the in-memory demo workspace, whose server makes
// the new draft and refuses every request on the one that is gone.

import { mount, tick, unmount } from "svelte";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import FileEditorTab from "./FileEditorTab.svelte";
import { demoFile, draftPath } from "../__tests__/drafts";
import { closeTabsAndForgetKeptDrafts, fileTab } from "../__tests__/tabs";
import { api } from "../api/client";
import { installDemoWorkspace, uninstallDemoWorkspace } from "../demo/install";
import type { MockWorkspaceStore } from "../demo/store";
import { trackTimers, type TimerTrack } from "../demo/timers";
import { confirmState, resolveConfirm } from "../state/confirm.svelte";
import { resetDraftsForTests } from "../state/drafts.svelte";
import { bufferKey, flushPendingBufferWrites, readEditorBuffer, SESSION_ID } from "../state/editorBuffer";
import { dismissStatus, refreshWorkspace, ui } from "../state/store.svelte";
import {
  closeTab,
  isDirty,
  layout,
  markTabFileMissing,
  restoreLayout,
  serializeLayout,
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

const PANE = "missing-draft-pane";
/// A draft the demo's server has no lifetime for: it is gone.
const GONE = draftPath("untitled-7");
const TEXT = "# Notes\n\nthe only copy of these words\n";
/// Mirror of the server's seed for a new draft.
const DRAFT_SEED = "# Draft\n";
const mounted: Array<Record<string, unknown>> = [];
let timers: TimerTrack;
let disk: MockWorkspaceStore;

beforeEach(async () => {
  timers = trackTimers();
  disk = installDemoWorkspace({
    metadata: { workspaceRoot: "demo", label: "demo", generatedAt: 1_700_000_000_000, fileCount: 0, textCount: 0 },
    files: [],
  });
  await refreshWorkspace();
  resetDraftsForTests();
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
  resetDraftsForTests();
  await closeTabsAndForgetKeptDrafts();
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

/// A tab on the gone draft, missing its file, holding `content` over `saved`.
function goneTab(content: string, saved = content, over: Partial<FileTab> = {}): FileTab {
  return fileTab({ id: "gone-draft", path: GONE, content, saved, fileMissing: { path: GONE, fragment: null }, ...over });
}

/// Seat `seeds` in one pane, as the layout's only tabs.
function seat(...seeds: FileTab[]): void {
  layout.nodes = { [PANE]: { kind: "leaf", id: PANE, tabs: seeds, activeTabId: seeds[0]!.id } };
  layout.rootId = PANE;
  layout.activePaneId = PANE;
}

/// Seat `seeds` and mount each; answers the first one's host and the tabs as
/// the layout holds them.
function host(...seeds: FileTab[]): Promise<{ target: HTMLElement; tabs: FileTab[] }> {
  seat(...seeds);
  return hostLayout();
}

/// Mount each tab of the layout's one pane.
async function hostLayout(): Promise<{ target: HTMLElement; tabs: FileTab[] }> {
  const tabs = (layout.nodes[layout.rootId] as LeafNode).tabs as FileTab[];
  const targets = tabs.map((tab, i) => {
    const target = document.body.appendChild(document.createElement("div"));
    mounted.push(mount(FileEditorTab, { target, props: { tab, active: i === 0, focused: false } }));
    return target;
  });
  await settle();
  return { target: targets[0]!, tabs };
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

/// The text the missing state shows, or null where it shows none.
function shown(target: HTMLElement): { text: string; readOnly: boolean } | null {
  const box = target.querySelector<HTMLTextAreaElement>(".missing-file-state textarea");
  return box ? { text: box.value, readOnly: box.readOnly } : null;
}

/// What recovery storage holds for `path` once every queued write has landed.
function stored(path: string): string | null {
  flushPendingBufferWrites();
  return readEditorBuffer(path)?.content ?? null;
}

describe("Keep editing, at the close of a tab whose draft is gone", () => {
  test("leaves the saved text shown, kept in recovery storage and offered to save", async () => {
    // The tab reads saved on a draft that was discarded elsewhere, which the
    // close's own question to the server finds out.
    const { target, tabs } = await host(fileTab({ id: "gone-draft", path: GONE, content: TEXT, saved: TEXT }));

    const closing = closeTab(PANE, tabs[0]!.id);
    await vi.waitFor(() => expect(confirmState.open).toBe(true));
    const asked = confirmState.message;
    resolveConfirm(false);
    await closing;
    await settle(2);

    expect({ asked, tab: { content: tabs[0]!.content, missing: tabs[0]!.fileMissing !== null }, shown: shown(target),
      actions: labels(target), record: stored(GONE) }).toEqual({
      asked: "draft.md holds the only copy of its text: its draft was moved or deleted. Its text will be lost.",
      tab: { content: TEXT, missing: true }, shown: { text: TEXT, readOnly: true },
      actions: ["Save as new draft", "Close"], record: TEXT,
    });
  });
});

describe("the recovery record of a tab whose draft is gone", () => {
  test("is kept while the tab holds saved text that is not a new draft's seed", async () => {
    await host(goneTab(TEXT));

    // Past the write's debounce, with nothing flushed: the write lands on
    // its own, and nothing clears it after.
    await new Promise((r) => setTimeout(r, 650));
    await settle(2);
    const kept = readEditorBuffer(GONE);
    expect({ content: kept?.content ?? null, path: kept?.path ?? null, load: kept?.sessionId ?? null }).toEqual({
      content: TEXT, path: GONE, load: SESSION_ID,
    });
  });

  test("is written when the draft goes under a tab that reads saved", async () => {
    const { tabs } = await host(fileTab({ id: "gone-draft", path: GONE, content: TEXT, saved: TEXT }));
    const before = stored(GONE);

    markTabFileMissing(tabs[0]!.id);
    await settle(2);

    expect({ before, after: stored(GONE) }).toEqual({ before: null, after: TEXT });
  });

  test.each([["only blank lines", "\n\n"], ["only spaces", "   "]])("is kept for a text of %s", async (_what, content) => {
    await host(goneTab(content));

    expect(stored(GONE)).toBe(content);
  });

  test("is offered to the tab a reload restores on the gone draft, and Restore shows the text to save", async () => {
    // What an earlier page load leaves a reload: its layout, with the tab on
    // the gone draft, and the record it kept for that tab.
    seat(goneTab(TEXT));
    const left = JSON.parse(JSON.stringify(serializeLayout())) as NonNullable<ReturnType<typeof serializeLayout>>;
    localStorage.setItem(bufferKey(GONE), JSON.stringify({ content: TEXT, updatedAt: Date.now(), path: GONE,
      sessionId: "an-earlier-load" }));

    // The reload reads the draft, which is gone, so its tab holds no text.
    await restoreLayout(left);
    const { target, tabs } = await hostLayout();
    const restored = { path: tabs[0]!.path, content: tabs[0]!.content, missing: tabs[0]!.fileMissing !== null };
    const offered = target.querySelector(".recovery-banner") !== null;
    const keptByTheEmptyTab = stored(GONE);

    target.querySelector<HTMLButtonElement>(".recovery-banner .recovery-banner-restore")?.click();
    await settle(2);

    expect({ restored, offered, keptByTheEmptyTab, content: tabs[0]!.content, shown: shown(target),
      actions: labels(target) }).toEqual({
      restored: { path: GONE, content: "", missing: true }, offered: true, keptByTheEmptyTab: TEXT, content: TEXT,
      shown: { text: TEXT, readOnly: true }, actions: ["Save as new draft", "Close"],
    });
  });

  // A guard: a tab with nothing of its own to lose keeps no record.
  test.each([["a new draft's seed", DRAFT_SEED], ["no text", ""]])("is not kept for a tab that holds %s", async (_what, content) => {
    await host(goneTab(content));

    expect(stored(GONE)).toBeNull();
  });
});

describe("the missing state of a tab whose draft is gone", () => {
  test("shows the saved text the tab holds, read-only, and offers Save as new draft and Close", async () => {
    const { target } = await host(goneTab(TEXT));

    expect({ shown: shown(target), actions: labels(target),
      title: target.querySelector(".missing-title")?.textContent,
      name: target.querySelector(".missing-file-state textarea")?.getAttribute("aria-label") }).toEqual({
      shown: { text: TEXT, readOnly: true }, actions: ["Save as new draft", "Close"],
      title: "This draft no longer exists", name: "Text of the draft that no longer exists",
    });
  });

  test("shows text the tab has not saved", async () => {
    const { target } = await host(goneTab("typed and never saved\n", "as saved\n"));

    expect({ shown: shown(target), actions: labels(target) }).toEqual({
      shown: { text: "typed and never saved\n", readOnly: true }, actions: ["Save as new draft", "Close"],
    });
  });

  test.each([["only blank lines", "\n\n"], ["only spaces", "   "]])("shows a text of %s as it is", async (_what, content) => {
    const { target } = await host(goneTab(content));

    expect({ shown: shown(target), actions: labels(target) }).toEqual({
      shown: { text: content, readOnly: true }, actions: ["Save as new draft", "Close"],
    });
  });

  // A guard: a tab that holds a new draft's seed, or nothing, is only closed.
  test.each([["a new draft's seed", DRAFT_SEED], ["no text", ""]])("shows no text and offers only Close for a tab that holds %s", async (_what, content) => {
    const { target } = await host(goneTab(content));

    expect({ shown: shown(target), actions: labels(target) }).toEqual({ shown: null, actions: ["Close"] });
  });
});

describe("Save as new draft, from the missing state", () => {
  test("writes the text into a new draft, moves the tab there, saved, and retires the gone draft's record", async () => {
    const asked = [vi.spyOn(api, "inspectDraft"), vi.spyOn(api, "promoteDraft"), vi.spyOn(api, "discardDraft")];
    const { target, tabs } = await host(goneTab(TEXT));
    const tab = tabs[0]!;
    const before = stored(GONE);

    button(target, "Save as new draft").click();
    await vi.waitFor(() => expect(tab.path).not.toBe(GONE));
    await settle();

    expect({
      before,
      onServer: demoFile(disk, tab.path)?.content ?? null,
      tab: { content: tab.content, saved: tab.saved, missing: tab.fileMissing !== null, unsaved: isDirty(tab) },
      missingState: target.querySelector(".missing-file-state") !== null,
      goneRecord: stored(GONE),
      newRecord: stored(tab.path),
      askedOfTheGoneDraft: asked.map((route) => route.mock.calls.length),
      status: ui.status,
    }).toEqual({
      before: TEXT,
      onServer: TEXT,
      tab: { content: TEXT, saved: TEXT, missing: false, unsaved: false },
      missingState: false,
      goneRecord: null,
      newRecord: null,
      askedOfTheGoneDraft: [0, 0, 0],
      status: "Saved as new draft untitled-1",
    });
  });

  test("that fails leaves the text shown, the tab missing its file and the record kept, and says why", async () => {
    const write = vi.spyOn(api, "write").mockRejectedValue(new Error("the disk is full"));
    const { target, tabs } = await host(goneTab(TEXT));
    const tab = tabs[0]!;

    button(target, "Save as new draft").click();
    await vi.waitFor(() => expect(write).toHaveBeenCalled());
    await settle();

    expect({
      status: ui.status,
      tab: { path: tab.path, content: tab.content, saved: tab.saved, missing: tab.fileMissing !== null },
      shown: shown(target),
      actions: labels(target),
      offeredAgain: !button(target, "Save as new draft").disabled,
      record: stored(GONE),
    }).toEqual({
      status: "Save as new draft failed: the disk is full",
      tab: { path: GONE, content: TEXT, saved: TEXT, missing: true },
      shown: { text: TEXT, readOnly: true },
      actions: ["Save as new draft", "Close"],
      offeredAgain: true,
      record: TEXT,
    });
  });

  test("leaves the record to another tab that is still on the gone draft", async () => {
    const { target, tabs } = await host(goneTab(TEXT), goneTab(TEXT, TEXT, { id: "gone-draft-too" }));

    button(target, "Save as new draft").click();
    await vi.waitFor(() => expect(tabs[0]!.path).not.toBe(GONE));
    await settle();

    expect({ other: { path: tabs[1]!.path, missing: tabs[1]!.fileMissing !== null }, record: stored(GONE) }).toEqual({
      other: { path: GONE, missing: true }, record: TEXT,
    });
  });
});
