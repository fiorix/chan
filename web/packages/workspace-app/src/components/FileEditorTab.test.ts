// @vitest-environment jsdom
//
// FileEditorTab, mounted over the in-memory demo workspace with its real
// editors. The tab menu and the body menu are opened the way the pane opens
// them (openTabMenu, a right-click in the editor body) and driven by clicks.

import { highlightingFor } from "@codemirror/language";
import { EditorView } from "@codemirror/view";
import { tags } from "@lezer/highlight";
import { flushSync, mount, tick, unmount } from "svelte";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import FileEditorTab from "./FileEditorTab.svelte";
import ConflictModal from "./ConflictModal.svelte";
import Pane from "./Pane.svelte";
import { api } from "../api/client";
import { ApiError } from "../api/errors";
import { setSocketFactory } from "../api/transport";
import { installDemoWorkspace, uninstallDemoWorkspace } from "../demo/install";
import { demoSocketFactory } from "../demo/socket";
import { resetDocSyncForTests } from "../state/docSync.svelte";
import { resetSceneSyncForTests } from "../state/sceneSync.svelte";
import { trackTimers, type TimerTrack } from "../demo/timers";
import { bufferKey, flushPendingBufferWrites, readEditorBuffer, SESSION_ID } from "../state/editorBuffer";
import * as editorBuffer from "../state/editorBuffer";
import { loadLockName } from "../state/editorLiveness";
import { settleLocks } from "../__tests__/fakeLocks";
import { assignOverride, clearOverride } from "../state/keymapOverrides.svelte";
import { chordFor, SHORTCUTS } from "../state/shortcuts";
import {
  allCommands,
  commandById,
  registerCommands,
  unregisterCommands,
  type Command,
} from "../state/commands";
import "../state/commands/install";
import { settingEntry } from "./settings/settingsIndex";
import type { MockWorkspaceStore } from "../demo/store";
import { githubDarkHighlight, githubLightHighlight } from "../editor/highlight";
import { ownershipWarnings } from "../__tests__/svelteWarnings";
import { fileTab as harnessFileTab, terminalTab } from "../__tests__/tabs";
import {
  fileOps,
  hybridSurfaceThemes,
  paneWidths,
  refreshTree,
  refreshWorkspace,
  searchPanel,
  teardown,
  ui,
} from "../state/store.svelte";
import { closeTabMenu, openTabMenu, tabMenu } from "../state/tabMenu.svelte";
import { confirmState, resolveConfirm } from "../state/confirm.svelte";
import { workspace } from "../state/workspace.svelte";
import {
  bumpTabFocusPulse,
  closeFind,
  conflictDialog,
  dismissConflict,
  ensureTabSlidePreview,
  layout,
  markTabFileMissing,
  localEditsForTests,
  openFind,
  registerLiveSessionKind,
  registerPendingEditFlush,
  rekeyTabsForRename,
  reloadTabFromDisk,
  saveTab,
  scheduleAutosave,
  showFirstAttachConflict,
  setMode,
  setTabContent,
  type FileTab,
  type LeafNode,
} from "../state/tabs.svelte";

/// One fake lock manager for the windows of this origin; the page under test
/// is "this-window". Installed before editorBuffer loads, which takes its
/// page's lock manager at load.
const lockManager = await vi.hoisted(async () => {
  const { FakeLockManager } = await import("../__tests__/fakeLocks");
  const manager = new FakeLockManager();
  Object.defineProperty(globalThis.navigator, "locks", { value: manager.client("this-window"), configurable: true });
  return manager;
});

const h = vi.hoisted(() => ({
  urlUnderCursor: null as string | null,
  wikiUnderCursor: null as { target: string; anchorEl: HTMLElement } | null,
  previews: [] as Array<{ mode?: string; onClose?: () => void }>,
}));

vi.mock("../state/slidePreview", () => ({
  openSlidePreview: vi.fn((opts: { mode?: string; onClose?: () => void }) => {
    h.previews.push(opts);
    return { update() {}, close() {} };
  }),
}));

vi.mock("../editor/external_links", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../editor/external_links")>();
  return {
    ...actual,
    externalUrlAtCoords: () => h.urlUnderCursor,
    openExternalUrl: vi.fn(async () => {}),
  };
});

vi.mock("../editor/link_preview", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../editor/link_preview")>();
  return {
    ...actual,
    internalLinkAtPoint: () => h.wikiUnderCursor,
    openLinkPreview: vi.fn(() => ({ dismiss() {} })),
  };
});

/// The board island, replaced by a probe that keeps the props FileEditorTab
/// hands it and answers the calls FileEditorTab makes on a board, as a board
/// with no live session does.
const island = vi.hoisted(() => {
  const island = {
    props: null as Record<string, unknown> | null,
    session: null as object | null,
    releases: 0,
    module: {
      default: (_anchor: unknown, props: Record<string, unknown>) => {
        island.props = props;
        return { focusCanvas() {}, flushPendingEdits() {}, restoreOverScene: () => "not-live" as const };
      },
    },
  };
  return island;
});

vi.mock("../editor/ExcalidrawCanvas.svelte", () => island.module);

/// With `island.session` set, a canvas tab is eligible for a live scene
/// session and gets that object as its session.
vi.mock("../state/sceneSync.svelte", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../state/sceneSync.svelte")>();
  return {
    ...actual,
    isSceneSyncEligible: (tab: { mode: string }) =>
      island.session ? tab.mode === "canvas" : actual.isSceneSyncEligible(tab as never),
    acquireSceneSession: (tab: { mode: string }) =>
      island.session ?? actual.acquireSceneSession(tab as never),
    releaseSceneSession: (id: string) => {
      island.releases += 1;
      if (!island.session) actual.releaseSceneSession(id);
    },
  };
});

vi.mock("../state/tabs.svelte", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../state/tabs.svelte")>();
  return { ...actual, saveDraftTabToWorkspace: vi.fn(async () => false) };
});

vi.mock("../state/fileActionExecutors", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../state/fileActionExecutors")>()),
  exportPathToPdf: vi.fn(async () => {}),
}));

import { openExternalUrl } from "../editor/external_links";
import { openLinkPreview } from "../editor/link_preview";
import { exportPathToPdf } from "../state/fileActionExecutors";
import { saveDraftTabToWorkspace } from "../state/tabs.svelte";
import { draftPath } from "../__tests__/drafts";
import { startSoftKeyboardWatch } from "../terminal/mobileKeyboard";

const caps = vi.hoisted(() => ({ workspace: true }));

vi.mock("../state/windowCaps", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../state/windowCaps")>()),
  windowCaps: {
    get workspace() {
      return caps.workspace;
    },
    files: true,
    drafts: true,
    terminal: true,
  },
}));

class TestResizeObserver {
  observe() {}
  unobserve() {}
  disconnect() {}
}
globalThis.ResizeObserver = TestResizeObserver as unknown as typeof ResizeObserver;
Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);
HTMLElement.prototype.setPointerCapture = () => {};
HTMLElement.prototype.releasePointerCapture = () => {};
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

const PANE = "file-editor-tab-pane";
const DOC = "# Plan\n\nThe first paragraph.\n";
const mounted: Array<Record<string, unknown>> = [];
let timers: TimerTrack;
let disk: MockWorkspaceStore;

function fileTab(over: Partial<FileTab> = {}): FileTab {
  return harnessFileTab({ path: "notes/plan.md", content: DOC, saved: DOC, ...over });
}

/// Seats the tab in a one-pane layout and returns the live (proxied) copy.
function seat(tab: FileTab): FileTab {
  layout.nodes = { [PANE]: { kind: "leaf", id: PANE, tabs: [tab], activeTabId: tab.id } };
  layout.rootId = PANE;
  layout.activePaneId = PANE;
  return (layout.nodes[PANE] as LeafNode).tabs[0] as FileTab;
}

async function settle(turns = 6): Promise<void> {
  for (let i = 0; i < turns; i += 1) {
    await tick();
    await new Promise((r) => setTimeout(r, 0));
  }
}

async function render(
  tab: FileTab,
  props: { active?: boolean; focused?: boolean } = {},
): Promise<{ target: HTMLElement; component: Record<string, unknown> }> {
  const target = document.createElement("div");
  document.body.append(target);
  const component = mount(FileEditorTab, {
    target,
    props: { tab, active: props.active ?? true, focused: props.focused ?? false },
  });
  mounted.push(component);
  await settle();
  return { target, component };
}

/// Seats the tab alone in a pane and mounts the pane, the parent the app
/// mounts a tab body under: Svelte checks prop ownership only below a parent.
async function inPane(tab: FileTab): Promise<{ target: HTMLElement; tab: FileTab }> {
  const live = seat(tab);
  const target = document.createElement("div");
  document.body.append(target);
  mounted.push(mount(Pane, { target, props: { pane: layout.nodes[PANE] as LeafNode } }));
  await settle();
  return { target, tab: live };
}

function editorView(target: HTMLElement): EditorView {
  const content = target.querySelector<HTMLElement>(".cm-content");
  if (!content) throw new Error("no editor rendered");
  const view = EditorView.findFromDOM(content);
  if (!view) throw new Error("no editor view");
  return view;
}

async function openMenu(tab: FileTab): Promise<void> {
  openTabMenu(tab.id, { left: 10, top: 10, right: 10, bottom: 10 });
  await settle(2);
}

function bubble(): HTMLElement | null {
  return document.body.querySelector<HTMLElement>(".tab-menu-bubble");
}

/// The open menu's separators, fields and action rows in the order they
/// show, whichever of them sit inside one of the tab menu's own menus.
function menuParts(): Element[] {
  return [...(bubble()?.querySelectorAll(".action-list :is(.msep, .name-row, .page-width-row, .mbtn)") ?? [])];
}

/// The menu's rows in order: "---" for a separator, "Name" for the name row,
/// "Page width" for the slider row, else the button's label.
function menuRows(): string[] {
  return menuParts().map((el) => {
    if (el.getAttribute("role") === "separator") return "---";
    if (el.classList.contains("name-row")) return "Name";
    if (el.classList.contains("page-width-row")) return "Page width";
    return el.querySelector(".mbtn-label")?.textContent?.trim() ?? "?";
  });
}

function row(label: string): HTMLButtonElement {
  const found = [...(bubble()?.querySelectorAll<HTMLButtonElement>("button.mbtn") ?? [])].find(
    (b) => b.querySelector(".mbtn-label")?.textContent?.trim() === label,
  );
  if (!found) throw new Error(`no menu row ${label}`);
  return found;
}

async function rightClickBody(target: HTMLElement): Promise<void> {
  target
    .querySelector(".editor-host")!
    .dispatchEvent(new MouseEvent("contextmenu", { bubbles: true, cancelable: true, clientX: 30, clientY: 40 }));
  await settle(2);
}

beforeEach(async () => {
  caps.workspace = true;
  timers = trackTimers();
  disk = installDemoWorkspace({
    metadata: {
      workspaceRoot: "demo",
      label: "demo",
      generatedAt: 1_700_000_000_000,
      fileCount: 1,
      textCount: 1,
    },
    files: [{ path: "notes/plan.md", kind: "document", size: DOC.length, mtime: 100, content: DOC }],
  });
  await refreshWorkspace();
  h.urlUnderCursor = null;
  h.wikiUnderCursor = null;
  h.previews = [];
  island.props = null;
  island.session = null;
  localStorage.clear();
});

afterEach(async () => {
  closeTabMenu();
  for (const app of mounted.splice(0)) unmount(app);
  document.body.innerHTML = "";
  await settle(2);
  teardown();
  uninstallDemoWorkspace();
  timers.release();
  vi.restoreAllMocks();
  vi.clearAllMocks();
});

describe("the tab menu", () => {
  test("orders the name, page width, view toggles, file actions and Close", async () => {
    const tab = seat(fileTab());
    await render(tab);
    await openMenu(tab);

    expect(menuRows()).toEqual([
      "Name",
      "---",
      "Page width",
      "---",
      "Outline",
      "Details",
      "Style toolbar",
      "---",
      "Copy file path",
      "Delete file",
      "Duplicate file",
      "Reload from disk",
      "---",
      "Flip pane",
      "Close tab",
    ]);
    expect(bubble()!.parentElement, "portaled to the page body").toBe(document.body);
    expect(bubble()!.querySelector<HTMLInputElement>(".name-input")!.value).toBe("notes/plan.md");
    expect(row("Close tab").querySelector(".mbtn-chord")?.textContent).toBe(chordFor("app.tab.close") ?? "");
    expect(row("Flip pane").querySelector(".mbtn-chord")?.textContent).toBe(chordFor("app.pane.flip") ?? "");
  });

  test.each([
    ["Outline", "outlineOpen", "aside.inspector.left"],
    ["Details", "inspectorOpen", "aside.inspector.right"],
    ["Style toolbar", "styleToolbarOpen", ".style-toolbar"],
  ] as const)("%s changes the clicked tab and returns focus to its editor", async (label, field, selector) => {
    const tab = seat(fileTab());
    const pane = layout.nodes[PANE] as LeafNode;
    pane.tabs.push(fileTab({ id: "other-tab" }));
    const other = pane.tabs[1] as FileTab;
    const { target } = await render(tab);

    for (const wasOpen of [false, true]) {
      await openMenu(tab);
      expect(row(label).getAttribute("aria-checked")).toBe(String(wasOpen));
      row(label).focus();
      row(label).click();
      await settle();
      expect(tab[field]).toBe(!wasOpen);
      expect(other[field]).toBe(false);
      expect(!!target.querySelector(selector)).toBe(!wasOpen);
      expect(bubble()).toBeNull();
      expect(editorView(target).hasFocus).toBe(true);
    }
  });

  test("a canvas tab has no page width, Outline or style toolbar row", async () => {
    const tab = seat(fileTab({ path: "boards/b.excalidraw", fileKind: "text", mode: "canvas", content: "{}", saved: "{}" }));
    await render(tab);
    await openMenu(tab);

    expect(menuRows()).not.toContain("Page width");
    expect(menuRows().slice(1)).toEqual([
      "---",
      "Details",
      "---",
      "Copy file path",
      "Delete file",
      "Duplicate file",
      "Reload from disk",
      "---",
      "Flip pane",
      "Close tab",
    ]);
  });

  test("a canvas tab in source mode offers no Outline or style toolbar", async () => {
    const tab = seat(fileTab({ path: "boards/b.excalidraw", fileKind: "text", mode: "source", content: "{}", saved: "{}", outlineOpen: true, styleToolbarOpen: true }));
    const { target } = await render(tab);
    await openMenu(tab);

    expect(menuRows()).toContain("Details");
    expect(menuRows()).not.toContain("Outline");
    expect(menuRows()).not.toContain("Style toolbar");
    expect(target.querySelector("aside.inspector.left")).toBeNull();
    expect(target.querySelector(".style-toolbar")).toBeNull();
  });

  test("a files-capable standalone editor offers Details", async () => {
    caps.workspace = false;
    const tab = seat(fileTab());
    await render(tab);
    await openMenu(tab);
    expect(menuRows()).toContain("Details");
  });

  test("on macOS a canvas tab's Close advertises Cmd+W", async () => {
    // The canvas keeps Ctrl+D for Excalidraw's duplicate gesture, so the
    // menu names the app-level close that still works there.
    const ua = Object.getOwnPropertyDescriptor(window.navigator, "userAgent");
    Object.defineProperty(window.navigator, "userAgent", {
      configurable: true,
      value: "Mozilla/5.0 (Macintosh; Intel Mac OS X 14_0)",
    });
    try {
      const tab = seat(fileTab({ path: "boards/b.excalidraw", fileKind: "text", mode: "canvas", content: "{}", saved: "{}" }));
      await render(tab);
      await openMenu(tab);
      expect(row("Close tab").querySelector(".mbtn-chord")?.textContent).toBe("Cmd+W");
    } finally {
      if (ua) Object.defineProperty(window.navigator, "userAgent", ua);
      else delete (window.navigator as { userAgent?: string }).userAgent;
    }
  });

  test("a draft tab offers Save draft in place of the Name row", async () => {
    const tab = seat(fileTab({ path: draftPath("untitled-1") }));
    await render(tab);
    await openMenu(tab);

    expect(menuRows()[0]).toBe("Save draft");
    expect(bubble()!.querySelector(".name-row")).toBeNull();
    row("Save draft").click();
    await settle(2);
    expect(saveDraftTabToWorkspace).toHaveBeenCalledWith(tab);
    expect(bubble(), "the menu closes").toBeNull();
  });

  test("a draft tab copies its path as a person reads it and offers no Delete or Duplicate", async () => {
    const tab = seat(fileTab({ path: draftPath("untitled-1") }));
    await render(tab);
    const writeText = vi.fn(async () => {});
    Object.defineProperty(navigator, "clipboard", { configurable: true, value: { writeText } });

    await openMenu(tab);
    expect.soft(menuRows()).not.toContain("Delete file");
    expect.soft(menuRows()).not.toContain("Duplicate file");
    row("Copy file path").click();
    await settle(2);

    expect.soft(writeText).toHaveBeenCalledWith("Drafts/untitled-1/draft.md");
  });

  test("the file actions copy the path, delete and duplicate this file", async () => {
    const tab = seat(fileTab());
    await render(tab);
    const writeText = vi.fn(async () => {});
    Object.defineProperty(navigator, "clipboard", { configurable: true, value: { writeText } });
    const remove = vi.spyOn(fileOps, "remove").mockResolvedValue(true);
    const duplicate = vi.spyOn(fileOps, "duplicateFile").mockResolvedValue(undefined);

    await openMenu(tab);
    row("Copy file path").click();
    await settle(2);
    expect(writeText).toHaveBeenCalledWith("notes/plan.md");
    expect(bubble(), "each action closes the menu").toBeNull();

    await openMenu(tab);
    row("Delete file").click();
    await settle(2);
    expect(remove).toHaveBeenCalledWith("notes/plan.md", false);

    await openMenu(tab);
    row("Duplicate file").click();
    await settle(2);
    expect(duplicate).toHaveBeenCalledWith("notes/plan.md");
  });
});

describe("the Name row", () => {
  test("Enter renames the file in place, keeping its extension", async () => {
    await refreshTree();
    const tab = seat(fileTab());
    await render(tab);
    await openMenu(tab);
    const input = bubble()!.querySelector<HTMLInputElement>(".name-input")!;

    input.focus();
    input.value = "  notes/renamed  ";
    input.dispatchEvent(new Event("input", { bubbles: true }));
    input.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true }));
    await settle(10);

    expect(tab.path).toBe("notes/renamed.md");
    expect(disk.get("notes/renamed.md")?.content, "the file moved on disk").toBe(DOC);
    expect(disk.get("notes/plan.md")).toBeUndefined();
  });

  test("a name that gains a backslash is refused in the path prompt's words, and nothing is sent", async () => {
    await refreshTree();
    const tab = seat(fileTab());
    await render(tab);
    const move = vi.spyOn(api, "move");
    ui.status = null;
    await openMenu(tab);
    const input = bubble()!.querySelector<HTMLInputElement>(".name-input")!;

    input.focus();
    input.value = "notes/pl\\an";
    input.dispatchEvent(new Event("input", { bubbles: true }));
    input.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true }));
    await settle(10);

    expect(move, "no move is sent").not.toHaveBeenCalled();
    expect(ui.status).toBe("rename failed: \\ cannot be added to a name");
    expect(tab.path).toBe("notes/plan.md");
    expect(disk.get("notes/plan.md")?.content, "the file stays where it was").toBe(DOC);
  });

  test("a name that holds a backslash keeps it through a rename", async () => {
    disk.create("notes/a\\b.md", false, DOC);
    await refreshTree();
    const tab = seat(fileTab({ path: "notes/a\\b.md" }));
    await render(tab);
    ui.status = null;
    await openMenu(tab);
    const input = bubble()!.querySelector<HTMLInputElement>(".name-input")!;

    input.focus();
    input.value = "notes/a\\c";
    input.dispatchEvent(new Event("input", { bubbles: true }));
    input.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true }));
    await settle(10);

    expect(ui.status).toBeNull();
    expect(tab.path).toBe("notes/a\\c.md");
    expect(disk.get("notes/a\\c.md")?.content, "the file moved on disk").toBe(DOC);
  });

  test("on a Windows server a name typed in the server's spelling is sent as typed", async () => {
    await refreshTree();
    const tab = seat(fileTab());
    await render(tab);
    workspace.info = { ...workspace.info!, root: "C:\\ws" };
    const move = vi.spyOn(api, "move");
    ui.status = null;
    await openMenu(tab);
    const input = bubble()!.querySelector<HTMLInputElement>(".name-input")!;

    input.focus();
    input.value = "notes\\renamed";
    input.dispatchEvent(new Event("input", { bubbles: true }));
    input.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true }));
    await settle(10);

    expect({ sent: move.mock.calls, told: ui.status }).toEqual({
      sent: [["notes/plan.md", "notes\\renamed.md"]],
      told: null,
    });
  });

  test("Escape reverts the draft and renames nothing", async () => {
    const tab = seat(fileTab());
    await render(tab);
    const rename = vi.spyOn(fileOps, "renameInPlace");
    await openMenu(tab);
    const input = bubble()!.querySelector<HTMLInputElement>(".name-input")!;

    input.focus();
    input.value = "notes/other";
    input.dispatchEvent(new Event("input", { bubbles: true }));
    input.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
    await settle(2);

    expect(rename).not.toHaveBeenCalled();
    expect(input.value).toBe("notes/plan.md");
    expect(tab.path).toBe("notes/plan.md");
  });

  test("a blur with an unchanged or empty draft renames nothing", async () => {
    const tab = seat(fileTab());
    await render(tab);
    const rename = vi.spyOn(fileOps, "renameInPlace");
    await openMenu(tab);
    const input = bubble()!.querySelector<HTMLInputElement>(".name-input")!;

    for (const draft of ["notes/plan.md", "   "]) {
      input.focus();
      input.value = draft;
      input.dispatchEvent(new Event("input", { bubbles: true }));
      input.blur();
      await settle(2);
    }
    expect(rename).not.toHaveBeenCalled();
    expect(input.value).toBe("notes/plan.md");
  });
});

describe("the body menu", () => {
  test("a right-click in the editor opens Cut, Copy, Paste, Find and Reload", async () => {
    const tab = seat(fileTab());
    const { target } = await render(tab);
    await rightClickBody(target);

    expect(tabMenu.source).toBe("body");
    expect(menuRows()).toEqual([
      "Cut",
      "Copy",
      "Paste",
      "---",
      "Find",
      "---",
      "Reload from disk",
      "---",
      "Command launcher",
    ]);
    expect(row("Cut").disabled, "nothing to cut without a selection").toBe(true);
    expect(row("Copy").disabled).toBe(true);
    expect(row("Paste").disabled).toBe(false);
  });

  test("a text selection enables Cut and Copy and adds Search selection", async () => {
    const tab = seat(fileTab());
    const { target } = await render(tab);
    const view = editorView(target);
    const at = view.state.doc.toString().indexOf("first");
    view.dispatch({ selection: { anchor: at, head: at + "first".length } });
    await rightClickBody(target);

    expect(row("Cut").disabled).toBe(false);
    expect(row("Copy").disabled).toBe(false);
    expect(menuRows()).toContain("Search selection");
  });

  test("Cut and Copy act on the editor's selection", async () => {
    const tab = seat(fileTab());
    const { target } = await render(tab);
    const writeText = vi.fn(async () => {});
    Object.defineProperty(navigator, "clipboard", { configurable: true, value: { writeText } });
    const view = editorView(target);
    const at = view.state.doc.toString().indexOf("first");
    view.dispatch({ selection: { anchor: at, head: at + "first".length } });

    await rightClickBody(target);
    row("Copy").click();
    await settle(2);
    expect(writeText).toHaveBeenLastCalledWith("first");
    expect(view.state.doc.toString()).toContain("first");

    await rightClickBody(target);
    row("Cut").click();
    await settle(2);
    expect(writeText).toHaveBeenLastCalledWith("first");
    expect(view.state.doc.toString()).not.toContain("first");
  });

  test("Find opens this tab's find bar", async () => {
    const tab = seat(fileTab());
    const { target } = await render(tab);
    await rightClickBody(target);

    row("Find").click();
    await settle(2);
    expect(tab.find?.open).toBe(true);
    expect(bubble()).toBeNull();
  });

  test("on an external link it offers Open link and Copy link", async () => {
    const tab = seat(fileTab());
    const { target } = await render(tab);
    const writeText = vi.fn(async () => {});
    Object.defineProperty(navigator, "clipboard", { configurable: true, value: { writeText } });
    h.urlUnderCursor = "https://example.com/doc";

    await rightClickBody(target);
    expect(menuRows()).toEqual([
      "Cut",
      "Copy",
      "Paste",
      "---",
      "Open link",
      "Copy link",
      "---",
      "Find",
      "---",
      "Reload from disk",
      "---",
      "Command launcher",
    ]);
    row("Open link").click();
    expect(openExternalUrl).toHaveBeenCalledWith("https://example.com/doc");

    await rightClickBody(target);
    row("Copy link").click();
    await settle(2);
    expect(writeText).toHaveBeenCalledWith("https://example.com/doc");
  });

  test("on an internal link it offers Preview, which opens the link preview", async () => {
    const tab = seat(fileTab());
    const { target } = await render(tab);
    const anchorEl = document.createElement("span");
    h.wikiUnderCursor = { target: "notes/other.md", anchorEl };

    await rightClickBody(target);
    expect(menuRows()).toContain("Preview");
    expect(menuRows()).not.toContain("Open link");
    row("Preview").click();

    expect(openLinkPreview).toHaveBeenCalledTimes(1);
    const [opts] = vi.mocked(openLinkPreview).mock.calls[0]!;
    expect(opts.hit).toEqual({ target: "notes/other.md", anchorEl });
    expect(opts.fromPath).toBe("notes/plan.md");
  });
});

describe("the rows every menu ends with", () => {
  test("the tab menu's Flip pane flips the tab's own pane to its other side", async () => {
    const tab = seat(fileTab());
    await render(tab);
    await openMenu(tab);

    row("Flip pane").click();
    await settle(2);

    expect((layout.nodes[PANE] as LeafNode).side).toBe("b");
    expect(bubble(), "the menu closes").toBeNull();
  });

  test("a window whose panes have no second side offers no Flip pane", async () => {
    const tab = seat(fileTab());
    (layout.nodes[PANE] as LeafNode).tabs.push(
      terminalTab({ id: "tmux", terminalSessionId: "s0", tmuxPane: { connection: 1, pane: "%0" } }),
    );
    await render(tab);
    await openMenu(tab);

    expect(menuRows().slice(-3)).toEqual(["Reload from disk", "---", "Close tab"]);
  });

  test("the tab menu's Close tab closes this tab", async () => {
    const tab = seat(fileTab());
    await render(tab);
    await openMenu(tab);

    row("Close tab").click();
    await settle(2);

    expect((layout.nodes[PANE] as LeafNode).tabs.map((t) => t.id)).toEqual([]);
  });

  test("the body menu's launcher row asks the window for the launcher, from the editor", async () => {
    const tab = seat(fileTab());
    const { target } = await render(tab, { focused: true });
    const asked: Array<{ name: string; focus: Element | null }> = [];
    const onCommand = (event: Event): void => {
      asked.push({ name: (event as CustomEvent<{ name: string }>).detail.name, focus: document.activeElement });
    };
    window.addEventListener("chan:command", onCommand);
    try {
      await rightClickBody(target);
      row("Command launcher").focus();
      row("Command launcher").click();
      await settle(2);
    } finally {
      window.removeEventListener("chan:command", onCommand);
    }

    // The launcher hands focus back to what held it as it opened, so the
    // editor holds it by then and not the row, which goes with its menu.
    expect(asked).toEqual([{ name: "app.launcher.toggle", focus: editorView(target).contentDOM }]);
    expect(bubble(), "the menu closes").toBeNull();
  });

  test("the launcher row shows the launcher's chord", async () => {
    const tab = seat(fileTab());
    const { target } = await render(tab);
    await rightClickBody(target);

    expect(row("Command launcher").querySelector(".mbtn-chord")?.textContent).toBe(
      chordFor("app.launcher.toggle") ?? "",
    );
  });
});

// A row that performs a catalog command is worded by the registry, a row
// that is a Settings field by the settings index, and the launcher's row by
// the shortcut table. A row with words of its own is named here with the
// reason no table holds them.
describe("where a menu row's words come from", () => {
  type Worded =
    | { command: string }
    | { setting: string }
    | { shortcut: string }
    | { own: string; because: string };

  const TAB_MENU: Worded[] = [
    { own: "Name", because: "a field label over the rename input" },
    { setting: "editor.pageWidth" },
    { command: "app.editor.outline" },
    { command: "app.editor.details" },
    { command: "app.editor.styleToolbar" },
    { command: "app.editor.copyPath" },
    { command: "app.file.delete" },
    { command: "app.file.duplicate" },
    { command: "app.editor.reloadFromDisk" },
    { command: "app.pane.flip" },
    { command: "app.tab.close" },
  ];

  const DRAFT_TAB_MENU: Worded[] = [
    { command: "app.draft.save" },
    { setting: "editor.pageWidth" },
    { command: "app.editor.outline" },
    { command: "app.editor.details" },
    { command: "app.editor.styleToolbar" },
    { command: "app.editor.copyPath" },
    { command: "app.editor.reloadFromDisk" },
    { command: "app.pane.flip" },
    { command: "app.tab.close" },
  ];

  const CLIPBOARD = "the editor's own text clipboard, on its selection";
  const LINK = "acts on the link under the pointer, which no command reaches";
  const BODY_MENU: Worded[] = [
    { own: "Cut", because: CLIPBOARD },
    { own: "Copy", because: CLIPBOARD },
    { own: "Paste", because: CLIPBOARD },
    { own: "Open link", because: LINK },
    { own: "Copy link", because: LINK },
    { own: "Preview", because: LINK },
    { command: "app.find.open" },
    { command: "app.editor.searchSelection" },
    { command: "app.editor.reloadFromDisk" },
    { shortcut: "app.launcher.toggle" },
  ];

  const pageWidth = settingEntry("editor.pageWidth") as { label: string };
  const launcher = SHORTCUTS.find((shortcut) => shortcut.id === "app.launcher.toggle") as { label: string };
  const tables = { pageWidth: pageWidth.label, launcher: launcher.label };
  let catalog: Command[] | null = null;

  /// Gives every command, the page width field and the launcher's shortcut
  /// words that spell their ids, so a row that reads its table shows the id
  /// and a row that types its words does not.
  function respellTables(): void {
    catalog = allCommands();
    unregisterCommands(() => true);
    registerCommands(catalog.map((command) => ({ ...command, title: `<${command.id}>` })));
    pageWidth.label = "<editor.pageWidth>";
    launcher.label = "<app.launcher.toggle>";
  }

  afterEach(() => {
    if (catalog) {
      unregisterCommands(() => true);
      registerCommands(catalog);
      catalog = null;
    }
    pageWidth.label = tables.pageWidth;
    launcher.label = tables.launcher;
  });

  /// The words the row's table holds for it now.
  function words(row: Worded): string {
    if ("command" in row) {
      const command = commandById(row.command);
      if (!command) throw new Error(`no command ${row.command}`);
      return command.title;
    }
    if ("setting" in row) return settingEntry(row.setting).label;
    if ("shortcut" in row) {
      const shortcut = SHORTCUTS.find((candidate) => candidate.id === row.shortcut);
      if (!shortcut) throw new Error(`no shortcut ${row.shortcut}`);
      return shortcut.label;
    }
    return row.own;
  }

  /// What a respelled table makes of the row: its id, or its own words.
  function respelled(row: Worded): string {
    if ("command" in row) return `<${row.command}>`;
    if ("setting" in row) return `<${row.setting}>`;
    if ("shortcut" in row) return `<${row.shortcut}>`;
    return row.own;
  }

  /// The visible words of every row of the open menu, in order.
  function menuLabels(): string[] {
    return menuParts()
      .filter((el) => el.getAttribute("role") !== "separator")
      .map((el) =>
        (el.querySelector(".mbtn-label, .name-label, .page-width-label")?.textContent ?? "").trim(),
      );
  }

  async function openTabMenuOn(path?: string): Promise<void> {
    const tab = seat(fileTab(path ? { path } : {}));
    await render(tab);
    await openMenu(tab);
  }

  /// The body menu with every row it can show: a selection, and a pointer
  /// over both an external and an internal link.
  async function openFullBodyMenu(): Promise<void> {
    const tab = seat(fileTab());
    const { target } = await render(tab);
    const view = editorView(target);
    const at = view.state.doc.toString().indexOf("first");
    view.dispatch({ selection: { anchor: at, head: at + "first".length } });
    h.urlUnderCursor = "https://example.com/doc";
    h.wikiUnderCursor = { target: "notes/other.md", anchorEl: document.createElement("span") };
    await rightClickBody(target);
  }

  const MENUS = [
    ["the tab menu", TAB_MENU, () => openTabMenuOn()],
    ["a draft's tab menu", DRAFT_TAB_MENU, () => openTabMenuOn(draftPath("untitled-1"))],
    ["the body menu", BODY_MENU, openFullBodyMenu],
  ] as const;

  test.each(MENUS)(
    "every row of %s carries the words of its table, or its own for a named reason",
    async (_menu, rows, open) => {
      await open();

      expect(menuLabels()).toEqual(rows.map(words));
      for (const row of rows) {
        if ("own" in row) expect(row.because, row.own).not.toBe("");
      }
    },
  );

  test.each(MENUS)("every row of %s follows its table when the words there change", async (_menu, rows, open) => {
    respellTables();
    await open();

    expect(menuLabels()).toEqual(rows.map(respelled));
  });

  test("the conflict banner's reload and the refused drawing's hint name their commands", async () => {
    respellTables();
    const conflicted = await render(seat(fileTab({ diskConflicted: true })));
    expect(conflicted.target.querySelector(".recovery-banner-restore")?.textContent?.trim()).toBe(
      "Use disk text (replace everyone's live edits)",
    );

    const refused = await render(
      seat(fileTab({ id: "board", path: "boards/b.excalidraw", fileKind: "text", mode: "canvas", content: "{", saved: "{}", refusedUnwritten: true })),
    );
    expect(refused.target.querySelector(".refused-placeholder")?.textContent?.trim()).toBe(
      `This drawing has not been saved. Use <app.editor.toggleMode> (${chordFor("app.editor.toggleMode")}) to review it.`,
    );
  });

  test("a view row's check is the state its command reports", async () => {
    const tab = seat(fileTab({ outlineOpen: true }));
    await render(tab);
    await openMenu(tab);

    const checks = (["app.editor.outline", "app.editor.details", "app.editor.styleToolbar"] as const).map((id) => {
      const command = commandById(id)!;
      const button = row(command.title);
      return {
        id,
        role: button.getAttribute("role"),
        checked: button.getAttribute("aria-checked"),
        mark: button.querySelector(".mbtn-icon svg") !== null,
      };
    });
    expect(checks).toEqual([
      { id: "app.editor.outline", role: "menuitemcheckbox", checked: "true", mark: true },
      { id: "app.editor.details", role: "menuitemcheckbox", checked: "false", mark: false },
      { id: "app.editor.styleToolbar", role: "menuitemcheckbox", checked: "false", mark: false },
    ]);
  });

  test("a view row's check follows its command when the command reports another state", async () => {
    const tab = seat(fileTab({ outlineOpen: true }));
    await render(tab);
    // The registry's Details now reports on while the tab's panel is closed.
    catalog = allCommands();
    unregisterCommands(() => true);
    registerCommands(
      catalog.map((command) => (command.id === "app.editor.details" ? { ...command, state: () => true } : command)),
    );
    await openMenu(tab);

    expect(tab.inspectorOpen).toBe(false);
    expect(row("Details").getAttribute("aria-checked")).toBe("true");
    expect(row("Details").querySelector(".mbtn-icon svg")).not.toBeNull();
  });
});

// A menu row and the command of the same name run one function, so they
// cannot come to do different things.
describe("a menu row and its command", () => {
  function run(id: string): void {
    const command = commandById(id);
    if (!command) throw new Error(`no command ${id}`);
    command.run();
  }

  afterEach(() => {
    searchPanel.open = false;
    searchPanel.query = "";
  });

  test("Search selection seeds workspace search with the editor's selection from either", async () => {
    const tab = seat(fileTab());
    const { target } = await render(tab);
    const view = editorView(target);
    const at = view.state.doc.toString().indexOf("first paragraph");
    view.dispatch({ selection: { anchor: at, head: at + "first paragraph".length } });

    await rightClickBody(target);
    row("Search selection").click();
    await settle(2);
    expect([searchPanel.open, searchPanel.query]).toEqual([true, "first paragraph"]);
    expect(bubble(), "the menu closes").toBeNull();

    searchPanel.open = false;
    searchPanel.query = "";
    run("app.editor.searchSelection");
    expect([searchPanel.open, searchPanel.query]).toEqual([true, "first paragraph"]);
  });

  test("Delete file and Duplicate file reach the file through one function each", async () => {
    const tab = seat(fileTab());
    await render(tab);
    const remove = vi.spyOn(fileOps, "remove").mockResolvedValue(true);
    const duplicate = vi.spyOn(fileOps, "duplicateFile").mockResolvedValue(undefined);

    await openMenu(tab);
    row("Delete file").click();
    run("app.file.delete");
    await openMenu(tab);
    row("Duplicate file").click();
    run("app.file.duplicate");
    await settle(2);

    expect(remove.mock.calls).toEqual([
      ["notes/plan.md", false],
      ["notes/plan.md", false],
    ]);
    expect(duplicate.mock.calls).toEqual([["notes/plan.md"], ["notes/plan.md"]]);
  });

  test("the Details panel's actions are the editor's commands and run what they run", async () => {
    await refreshTree();
    const tab = seat(fileTab({ inspectorOpen: true }));
    const { target } = await render(tab);
    await settle();
    const download = vi.spyOn(fileOps, "downloadPathWithProgress").mockImplementation(() => {});
    const details = target.querySelector<HTMLElement>("aside.inspector.right")!;
    const titled = (id: string): string => commandById(id)!.title;
    /// Opens the caret menu and returns its items.
    const items = (): HTMLButtonElement[] => {
      details.querySelector<HTMLButtonElement>(".pill-caret")!.click();
      flushSync();
      return [...details.querySelectorAll<HTMLButtonElement>(".action-menu-item")];
    };
    const item = (id: string): HTMLButtonElement => {
      const found = items().find((el) => el.textContent?.trim() === titled(id));
      if (!found) throw new Error(`no Details action ${titled(id)}`);
      return found;
    };

    expect(details.querySelector(".pill-main")?.textContent?.trim()).toBe(titled("app.editor.showInBrowser"));
    expect(items().map((el) => el.textContent?.trim())).toEqual(
      ["app.editor.download", "app.editor.terminalFromHere", "app.editor.exportPdf", "app.editor.graphFromHere"].map(titled),
    );
    // The caret toggles: close the menu the read above left open.
    details.querySelector<HTMLButtonElement>(".pill-caret")!.click();
    flushSync();

    item("app.editor.download").click();
    run("app.editor.download");
    expect(download.mock.calls).toEqual([
      ["notes/plan.md", false],
      ["notes/plan.md", false],
    ]);

    item("app.editor.exportPdf").click();
    run("app.editor.exportPdf");
    await settle(2);
    expect(vi.mocked(exportPathToPdf).mock.calls).toEqual([["notes/plan.md"], ["notes/plan.md"]]);
  });

  // A workspace's draft has no entry for the file inspector to act on. Its
  // Details panel names the draft and offers the editor's two commands for
  // it, each through the command's own function.
  test("a workspace draft's Details panel offers Download and Export to PDF, and runs what their commands run", async () => {
    const path = draftPath("untitled-1");
    const tab = seat(fileTab({ path, inspectorOpen: true }));
    const { target } = await render(tab);
    const download = vi.spyOn(fileOps, "downloadPath").mockImplementation(() => {});
    const details = target.querySelector<HTMLElement>("aside.inspector.right")!;
    const titled = (id: string): string => commandById(id)!.title;
    const main = details.querySelector<HTMLButtonElement>(".pill-main")!;
    const items = (): HTMLButtonElement[] => {
      details.querySelector<HTMLButtonElement>(".pill-caret")!.click();
      flushSync();
      return [...details.querySelectorAll<HTMLButtonElement>(".action-menu-item")];
    };

    expect(details.querySelector(".drafts-chip"), "the draft's own body").not.toBeNull();
    expect(main.textContent?.trim()).toBe(titled("app.editor.download"));
    main.click();
    run("app.editor.download");
    expect(download.mock.calls).toEqual([
      [path, false],
      [path, false],
    ]);

    const [exportItem, ...rest] = items();
    expect([exportItem?.textContent?.trim(), rest.length]).toEqual([titled("app.editor.exportPdf"), 0]);
    exportItem!.click();
    run("app.editor.exportPdf");
    await settle(2);
    expect(vi.mocked(exportPathToPdf).mock.calls).toEqual([[path], [path]]);
  });

  // The two actions read the server's copy, which trails the editor by the
  // autosave's delay and for as long as a save keeps failing.
  test("a draft's Details actions save what was typed before they send the draft, and send nothing when the save fails", async () => {
    const path = draftPath("untitled-1");
    const tab = seat(fileTab({ path, inspectorOpen: true }));
    const { target } = await render(tab);
    const seen: string[] = [];
    let refusal: Error | null = null;
    vi.spyOn(api, "write").mockImplementation(async (_path, content) => {
      seen.push(`write ${content.split("\n")[0]}`);
      if (refusal) throw refusal;
      return { mtime: 200, mtime_ns: "200" };
    });
    vi.spyOn(fileOps, "downloadPath").mockImplementation(() => void seen.push("download"));
    vi.mocked(exportPathToPdf).mockImplementation(async () => void seen.push("export"));
    const details = target.querySelector<HTMLElement>("aside.inspector.right")!;
    const type = async (text: string): Promise<void> => {
      editorView(target).dispatch({ changes: { from: 0, insert: text } });
      await settle(1);
    };

    await type("one ");
    details.querySelector<HTMLButtonElement>(".pill-main")!.click();
    await vi.waitFor(() => expect(seen).toEqual(["write one # Plan", "download"]));

    seen.splice(0);
    await type("two ");
    details.querySelector<HTMLButtonElement>(".pill-caret")!.click();
    flushSync();
    details.querySelector<HTMLButtonElement>(".action-menu-item")!.click();
    await vi.waitFor(() => expect(seen).toEqual(["write two one # Plan", "export"]));

    seen.splice(0);
    refusal = new Error("no space left on device");
    await type("three ");
    details.querySelector<HTMLButtonElement>(".pill-main")!.click();
    await vi.waitFor(() =>
      expect(ui.status).toMatch(/was not saved because the save request failed \(no space left on device\)\.$/),
    );
    expect(seen, "the save was tried and nothing was sent").toEqual(["write three two one # Plan"]);
  });

  // The file inspector draws the panel of a file that is no workspace draft,
  // and its Download and Export to PDF are the editor's two functions there.
  // A live document session takes a workspace file's edits as they are
  // typed, so the sessions are off here: the file saves by the classic
  // autosave alone, as a file of a standalone window does, and the server
  // lags what was typed. A file that is no draft is still sent as the server
  // holds it: neither action commits or saves the tab.
  test("a file's Details actions send the file as the server holds it, with nothing committed or saved first", async () => {
    localStorage.setItem("chan.docsync", "0");
    await refreshTree();
    const tab = seat(fileTab({ inspectorOpen: true }));
    const { target } = await render(tab);
    await settle();
    const seen: string[] = [];
    vi.spyOn(api, "write").mockImplementation(async (_path, content) => {
      seen.push(`write ${content.split("\n")[0]}`);
      return { mtime: 200, mtime_ns: "200" };
    });
    vi.spyOn(fileOps, "downloadPathWithProgress").mockImplementation((path) => void seen.push(`download ${path}`));
    vi.mocked(exportPathToPdf).mockImplementation(async (path) => void seen.push(`export ${path}`));
    const commit = vi.fn();
    const forget = registerPendingEditFlush(tab.id, commit);
    const details = target.querySelector<HTMLElement>("aside.inspector.right")!;
    /// Opens the caret menu and presses the action of the command `id`.
    const press = (id: string): void => {
      details.querySelector<HTMLButtonElement>(".pill-caret")!.click();
      flushSync();
      const found = [...details.querySelectorAll<HTMLButtonElement>(".action-menu-item")].find(
        (el) => el.textContent?.trim() === commandById(id)!.title,
      );
      if (!found) throw new Error(`no Details action ${id}`);
      found.click();
    };

    expect(details.querySelector(".drafts-chip"), "the file inspector's body").toBeNull();
    editorView(target).dispatch({ changes: { from: 0, insert: "one " } });
    await settle(1);
    expect(tab.content === tab.saved, "the tab holds text the server lacks").toBe(false);

    press("app.editor.download");
    press("app.editor.exportPdf");
    forget();

    expect(seen, "both left inside the press, with no write").toEqual(["download notes/plan.md", "export notes/plan.md"]);
    expect(commit, "the editor was not asked to commit its input").not.toHaveBeenCalled();
    expect(tab.content === tab.saved, "nothing was saved").toBe(false);
  });

  test("a workspace draft that is not Markdown offers Download alone", async () => {
    const tab = seat(
      fileTab({ path: draftPath("untitled-1", "data.json"), fileKind: "text", mode: "source", content: "{}", saved: "{}", inspectorOpen: true }),
    );
    const { target } = await render(tab);
    const details = target.querySelector<HTMLElement>("aside.inspector.right")!;

    expect(details.querySelector(".pill-main")?.textContent?.trim()).toBe(commandById("app.editor.download")!.title);
    expect(details.querySelector(".pill-caret")).toBeNull();
  });
});

// A menu role is true inside a menu, and a menu holds items alone. The body
// menu is a menu of action rows. The tab menu also holds the Name field and
// the page width slider, so it is a dialog, and its action rows sit in menus
// inside it. Every action row of either is a menu item, and a row with a
// check a menu item checkbox.
describe("the menus' roles", () => {
  /// The menus inside the open tab menu, each as its name and the roles of
  /// what it holds.
  function innerMenus(): Array<[string | null, Array<string | null>]> {
    return [...bubble()!.querySelectorAll<HTMLElement>('[role="menu"]')].map((menu) => [
      menu.getAttribute("aria-label"),
      [...menu.children].map((child) => child.getAttribute("role")),
    ]);
  }

  /// The labels of the open menu's items that no menu holds.
  function itemsOutsideAMenu(): string[] {
    const root = bubble()!;
    return [...root.querySelectorAll<HTMLElement>('[role="menuitem"], [role="menuitemcheckbox"]')]
      .filter((item) => item.closest('[role="menu"]') === null)
      .map((item) => item.querySelector(".mbtn-label")?.textContent?.trim() ?? "");
  }

  /// Every button of the open menu, as its label and its role.
  function buttonRoles(): Array<[string, string | null]> {
    return [...bubble()!.querySelectorAll<HTMLButtonElement>("button")].map((button) => [
      button.querySelector(".mbtn-label")?.textContent?.trim() ?? "",
      button.getAttribute("role"),
    ]);
  }

  /// Opens the body menu with every row it can show: a selection, and a
  /// pointer over both an external and an internal link.
  async function openFullBodyMenu(): Promise<void> {
    const tab = seat(fileTab());
    const { target } = await render(tab);
    const view = editorView(target);
    const at = view.state.doc.toString().indexOf("first");
    view.dispatch({ selection: { anchor: at, head: at + "first".length } });
    h.urlUnderCursor = "https://example.com/doc";
    h.wikiUnderCursor = { target: "notes/other.md", anchorEl: document.createElement("span") };
    await rightClickBody(target);
  }

  test("every row of the body menu is a menu item", async () => {
    await openFullBodyMenu();

    expect(bubble()!.getAttribute("role")).toBe("menu");
    expect(buttonRoles()).toEqual(
      [
        "Cut",
        "Copy",
        "Paste",
        "Open link",
        "Copy link",
        "Preview",
        "Find",
        "Search selection",
        "Reload from disk",
        "Command launcher",
      ].map((label) => [label, "menuitem"]),
    );
  });

  test("the body menu holds no field, and every item of it is the menu's own", async () => {
    await openFullBodyMenu();

    expect(bubble()!.querySelectorAll("input")).toHaveLength(0);
    expect(itemsOutsideAMenu()).toEqual([]);
  });

  test("the tab menu is a dialog that holds its two fields, with its action rows in a menu of items alone", async () => {
    const tab = seat(fileTab());
    await render(tab);
    await openMenu(tab);
    const dialog = bubble()!;

    expect([dialog.getAttribute("role"), dialog.getAttribute("aria-label")]).toEqual(["dialog", "tab menu"]);
    expect(innerMenus()).toEqual([
      [
        "tab actions",
        [
          "menuitemcheckbox",
          "menuitemcheckbox",
          "menuitemcheckbox",
          "separator",
          "menuitem",
          "menuitem",
          "menuitem",
          "menuitem",
          "separator",
          "menuitem",
          "menuitem",
        ],
      ],
    ]);
    expect(itemsOutsideAMenu()).toEqual([]);
    // The Name field and the page width slider, neither inside a menu.
    const fields = [...dialog.querySelectorAll("input")];
    expect(fields.map((field) => field.getAttribute("aria-label"))).toEqual([
      "file path",
      settingEntry("editor.pageWidth").label,
    ]);
    expect(fields.filter((field) => field.closest('[role="menu"]') !== null)).toEqual([]);
  });

  test("a draft's tab menu holds Save draft in a menu of its own, before the slider", async () => {
    const tab = seat(fileTab({ path: draftPath("untitled-1") }));
    await render(tab);
    await openMenu(tab);

    expect(bubble()!.getAttribute("role")).toBe("dialog");
    expect(innerMenus().map(([name]) => name)).toEqual(["draft actions", "tab actions"]);
    expect(innerMenus()[0]![1]).toEqual(["menuitem"]);
    const held = innerMenus().flatMap(([, roles]) => roles);
    expect(held.filter((role) => !["menuitem", "menuitemcheckbox", "separator"].includes(role ?? ""))).toEqual([]);
    expect(itemsOutsideAMenu()).toEqual([]);
    expect(menuRows().slice(0, 3)).toEqual([commandById("app.draft.save")!.title, "---", "Page width"]);
  });

  test("every action row of the tab menu is a menu item, a view row a checkbox", async () => {
    const tab = seat(fileTab());
    await render(tab);
    await openMenu(tab);

    expect(buttonRoles()).toEqual([
      ["Outline", "menuitemcheckbox"],
      ["Details", "menuitemcheckbox"],
      ["Style toolbar", "menuitemcheckbox"],
      ["Copy file path", "menuitem"],
      ["Delete file", "menuitem"],
      ["Duplicate file", "menuitem"],
      ["Reload from disk", "menuitem"],
      ["Flip pane", "menuitem"],
      ["Close tab", "menuitem"],
    ]);
  });

  test("a draft's Save draft row is a menu item too", async () => {
    const tab = seat(fileTab({ path: draftPath("untitled-1") }));
    await render(tab);
    await openMenu(tab);

    expect(buttonRoles()[0]).toEqual(["Save draft", "menuitem"]);
  });

  test("a disabled row stays a disabled menu item", async () => {
    const tab = seat(fileTab());
    const { target } = await render(tab);
    await rightClickBody(target);

    expect([row("Cut").getAttribute("role"), row("Cut").disabled]).toEqual(["menuitem", true]);
  });
});

// The editor keeps focus while its menu is open, so an Escape goes first to
// CodeMirror, which collapses a selection on it. An open menu takes the key
// before the editor does.
describe("Escape over a menu", () => {
  /// Select "first" and focus the editor, as a user leaves it before a
  /// right-click.
  function selectFirst(target: HTMLElement): { view: EditorView; selection: [number, number] } {
    const view = editorView(target);
    const at = view.state.doc.toString().indexOf("first");
    view.dispatch({ selection: { anchor: at, head: at + "first".length } });
    view.focus();
    return { view, selection: [at, at + "first".length] };
  }

  function selection(view: EditorView): [number, number] {
    return [view.state.selection.main.anchor, view.state.selection.main.head];
  }

  function pressEscape(): void {
    (document.activeElement ?? document.body).dispatchEvent(
      new KeyboardEvent("keydown", { key: "Escape", code: "Escape", bubbles: true, cancelable: true }),
    );
  }

  test("with no menu open is the editor's: it collapses the selection", async () => {
    const tab = seat(fileTab());
    const { target } = await render(tab);
    const { view, selection: selected } = selectFirst(target);
    expect(document.activeElement).toBe(view.contentDOM);

    pressEscape();
    await settle(2);

    expect(selection(view)).toEqual([selected[1], selected[1]]);
  });

  test.each(["body menu", "tab menu"] as const)(
    "closes the %s and leaves the editor its selection and the keyboard",
    async (menu) => {
      const tab = seat(fileTab());
      const { target } = await render(tab);
      const { view, selection: selected } = selectFirst(target);
      if (menu === "body menu") await rightClickBody(target);
      else await openMenu(tab);
      expect(bubble(), "the menu opened").not.toBeNull();
      view.focus();
      expect(document.activeElement, "the editor keeps the keyboard while its menu is open").toBe(view.contentDOM);

      pressEscape();
      await settle(2);

      expect({ open: bubble() !== null, opened: tabMenu.openForTabId, selection: selection(view) }).toEqual({
        open: false,
        opened: null,
        selection: selected,
      });
      expect(document.activeElement).toBe(view.contentDOM);
      pressEscape();
      await settle(2);
      expect(selection(view), "the next Escape is the editor's").toEqual([selected[1], selected[1]]);
    },
  );
});

describe("recovering unsaved work from an earlier page load", () => {
  /// A buffer another page load left behind for the tab's path: that load
  /// held its lock when it wrote, and nothing holds the lock now.
  function strandBuffer(path: string, content: string): void {
    localStorage.setItem(
      bufferKey(path),
      JSON.stringify({ content, updatedAt: Date.now(), path, sessionId: "an-earlier-load", liveness: "lock" }),
    );
  }

  function banner(target: HTMLElement): HTMLElement | null {
    return target.querySelector<HTMLElement>(".recovery-banner");
  }

  test("offers a diverging buffer, and Restore puts it in the editor", async () => {
    strandBuffer("notes/plan.md", "# Plan\n\nWork that never reached disk.\n");
    const tab = seat(fileTab());
    const { target } = await render(tab);

    expect(banner(target)?.textContent).toContain("A recovery copy from an earlier page load");
    [...banner(target)!.querySelectorAll("button")].find((b) => b.textContent?.trim() === "Restore copy (may overwrite others' edits)")!.click();
    await settle(2);
    expect(tab.content).toBe("# Plan\n\nWork that never reached disk.\n");
    expect(banner(target)).toBeNull();
  });

  // Restore is the person's choice of the copy's text, made through the
  // tab's text: it counts as an edit of theirs, so a Reload answered after it
  // replaces none of it. Discard changes no text and counts nothing.
  test.each(["Restore copy (may overwrite others' edits)", "Discard recovery copy"])("%s: the tab's count of the person's edits", async (label) => {
    strandBuffer("notes/plan.md", "# Plan\n\nWork that never reached disk.\n");
    const tab = seat(fileTab());
    const { target } = await render(tab);
    const before = localEditsForTests(tab.id);
    [...banner(target)!.querySelectorAll("button")].find((b) => b.textContent?.trim() === label)!.click();
    await settle(2);

    expect(localEditsForTests(tab.id) - before).toBe(label.startsWith("Restore") ? 1 : 0);
  });

  test("Restore in a pane puts the buffer in the tab without an ownership warning", async () => {
    const warnings = ownershipWarnings();
    strandBuffer("notes/plan.md", "# Plan\n\nWork that never reached disk.\n");
    const { target, tab } = await inPane(fileTab());

    [...banner(target)!.querySelectorAll("button")].find((b) => b.textContent?.trim() === "Restore copy (may overwrite others' edits)")!.click();
    await settle(2);
    expect(tab.content).toBe("# Plan\n\nWork that never reached disk.\n");
    expect(warnings()).toEqual([]);
  });

  test("typing after a restore does not raise the banner again", async () => {
    // The decision reads the disk content, so it runs per load, not per
    // keystroke; an edit before the restored buffer is re-persisted must not
    // be mistaken for the earlier session's work.
    strandBuffer("notes/plan.md", "# Plan\n\nRecovered.\n");
    const tab = seat(fileTab());
    const { target } = await render(tab);
    [...banner(target)!.querySelectorAll("button")].find((b) => b.textContent?.trim() === "Restore copy (may overwrite others' edits)")!.click();
    await settle(2);

    tab.content = "# Plan\n\nRecovered, then edited.\n";
    await settle(2);
    expect(banner(target)).toBeNull();
  });

  test("Discard drops the stored buffer for the path at once", async () => {
    strandBuffer("notes/plan.md", "stale work");
    const tab = seat(fileTab());
    const { target } = await render(tab);
    // A dirty editor: the persistence effect only queues a debounced write,
    // so what storage holds right after Discard is Discard's own doing.
    tab.content = "# Plan\n\nDirty.\n";
    await settle(2);

    [...banner(target)!.querySelectorAll("button")].find((b) => b.textContent?.trim() === "Discard recovery copy")!.click();
    await tick();
    expect(banner(target)).toBeNull();
    expect(localStorage.getItem(bufferKey("notes/plan.md"))).toBeNull();
  });

  test("an offered buffer survives the clean editor, so a remount offers it again", async () => {
    strandBuffer("notes/plan.md", "stale work");
    const tab = seat(fileTab());
    const first = await render(tab);
    expect(banner(first.target)).not.toBeNull();

    unmount(mounted.pop()!);
    const second = await render(tab);
    expect(banner(second.target), "still offered after a tab switch").not.toBeNull();
  });

  test("nothing is offered or stored while the file is still loading", async () => {
    strandBuffer("notes/plan.md", "stale work");
    const tab = seat(fileTab({ loading: true, saved: undefined, content: "" }));
    const { target } = await render(tab);
    expect(banner(target)).toBeNull();

    tab.saved = DOC;
    tab.content = DOC;
    tab.loading = false;
    await settle(2);
    expect(banner(target), "offered once the disk content is in").not.toBeNull();
  });

  test("an edit is kept under the tab's path, and a close cancels the pending write", async () => {
    const tab = seat(fileTab());
    await render(tab);

    tab.content = "# Plan\n\nUnsaved edit.\n";
    await settle(2);
    await new Promise((r) => setTimeout(r, 650));
    const kept = readEditorBuffer("notes/plan.md");
    expect(kept?.content).toBe("# Plan\n\nUnsaved edit.\n");
    expect(kept?.path).toBe("notes/plan.md");
    expect(kept?.sessionId).toBe(SESSION_ID);

    tab.content = "# Plan\n\nA later edit.\n";
    await settle(2);
    unmount(mounted.pop()!);
    // Write whatever is still queued now, however long its debounce: the
    // close must have left nothing for this tab.
    flushPendingBufferWrites();
    expect(readEditorBuffer("notes/plan.md")?.content, "the write queued before the close was cancelled").toBe(
      "# Plan\n\nUnsaved edit.\n",
    );
  });

  test("a write queued just before a load began is not cancelled when the tab unmounts while the load reads", async () => {
    const tab = seat(fileTab());
    await render(tab);
    tab.content = "# Plan\n\nUnsaved edit.\n";
    await settle(2);
    // A Reload starts inside the write's debounce: the load reads into its
    // own buffer and the tab's text stays the only copy of the edit.
    tab.loading = true;
    await settle(2);
    unmount(mounted.pop()!);
    flushPendingBufferWrites();
    expect(readEditorBuffer("notes/plan.md")?.content).toBe("# Plan\n\nUnsaved edit.\n");
  });

  // When the earlier page load stamped its buffer, and the mtime of a file
  // written a minute after that.
  const STAMPED_MS = 1_700_000_000_000;
  const WRITTEN_AFTER_NS = String((STAMPED_MS + 60_000) * 1_000_000);

  /// A buffer an earlier page load stamped for `tab`'s path, before the file
  /// the tab holds was written.
  function strandBufferBeforeTheWrite(tab: FileTab, content: string): FileTab {
    localStorage.setItem(
      bufferKey(tab.path),
      JSON.stringify({ content, updatedAt: STAMPED_MS, path: tab.path, sessionId: "an-earlier-load", liveness: "lock" }),
    );
    return { ...tab, savedMtimeNs: WRITTEN_AFTER_NS, savedMtime: Number(WRITTEN_AFTER_NS) / 1e9 };
  }

  /// What the tab's open offers and what stays stored for its path.
  const offered = (target: HTMLElement, tab: FileTab) => ({
    banner: banner(target) !== null,
    stored: readEditorBuffer(tab.path)?.content ?? null,
  });

  // A drawing's file as a scene session's authority writes it, holding one
  // stroke, and a board's serialization of the drawing with a second.
  const FIRST_STROKE = { id: "first", isDeleted: false, type: "rectangle", version: 1, versionNonce: 1 };
  const AUTHORITY_FILE = JSON.stringify(
    { type: "excalidraw", version: 2, source: "chan", elements: [FIRST_STROKE], appState: {}, files: {} },
    null,
    2,
  );
  const BOARD_BUFFER = JSON.stringify(
    {
      type: "excalidraw",
      version: 2,
      source: "http://localhost",
      elements: [FIRST_STROKE, { ...FIRST_STROKE, id: "last-stroke", versionNonce: 2 }],
      appState: { gridSize: 20, gridStep: 5, gridModeEnabled: false, viewBackgroundColor: "#ffffff" },
      files: {},
    },
    null,
    2,
  );
  const drawing = (content: string) =>
    fileTab({ path: "boards/b.excalidraw", fileKind: "text", mode: "canvas", content, saved: content });

  test.each([
    ["a text file", () => fileTab(), "# Plan\n\nThe first paragraph.\n\nTyped and never saved.\n"],
    ["a drawing", () => drawing(AUTHORITY_FILE), BOARD_BUFFER],
  ])("%s written after the buffer's stamp without the buffer's last change leaves the buffer offered", async (_kind, open, unsaved) => {
    const tab = seat(strandBufferBeforeTheWrite(open(), unsaved));
    const { target } = await render(tab);
    const atOpen = offered(target, tab);
    banner(target)?.querySelector<HTMLButtonElement>(".recovery-banner-restore")?.click();
    await settle(2);

    expect({ atOpen, restored: tab.content === unsaved }).toEqual({
      atOpen: { banner: true, stored: unsaved },
      restored: true,
    });
  });

  test.each([
    ["a text file", () => fileTab()],
    ["a drawing", () => drawing(BOARD_BUFFER)],
  ])("a buffer whose content %s holds is not offered and is dropped", async (_kind, open) => {
    const held = open();
    const tab = seat(strandBufferBeforeTheWrite(held, held.content));
    const { target } = await render(tab);

    expect(offered(target, tab)).toEqual({ banner: false, stored: null });
  });
});

describe("a recovery copy another window wrote", () => {
  const UNKNOWN_TEXT = "this page cannot tell whether the window that wrote it is still open";
  const UNKNOWN_DRAWING = "the window that left them may still be open";
  const EARLIER_LOAD = "A recovery copy from an earlier page load";
  const live: string[] = [];
  let writers = 0;

  afterEach(() => {
    for (const id of live.splice(0)) lockManager.kill(id);
  });

  function banner(target: HTMLElement): HTMLElement | null {
    return target.querySelector<HTMLElement>(".recovery-banner");
  }

  function button(target: HTMLElement, label: string): HTMLButtonElement | undefined {
    return [...(banner(target)?.querySelectorAll("button") ?? [])].find((b) => b.textContent?.trim() === label);
  }

  /// Another window, open and holding its load lock, whose entry for `path`
  /// holds `content`.
  async function liveWriter(content: string, path = "notes/plan.md"): Promise<{ kill: () => Promise<void> }> {
    writers += 1;
    const id = `writer-${writers}`;
    const sessionId = `${id}-load`;
    live.push(id);
    void lockManager.client(id).request(loadLockName(sessionId), () => new Promise(() => {}));
    await settleLocks();
    localStorage.setItem(
      bufferKey(path),
      JSON.stringify({ content, updatedAt: Date.now(), path, sessionId, liveness: "lock" }),
    );
    return {
      kill: async () => {
        lockManager.kill(id);
        await settle();
      },
    };
  }

  /// An entry with no liveness stamp: a load without Web Locks wrote it, or
  /// a release from before entries carried one.
  function unstampedEntry(content: string, path = "notes/plan.md"): void {
    localStorage.setItem(bufferKey(path), JSON.stringify({ content, updatedAt: Date.now(), path, sessionId: "unstamped-load" }));
  }

  test.each(["mounts", "types and undoes", "saves", "receives a peer update", "closes", "swaps to another path"] as const)(
    "a clean tab that %s while another window holds unsaved text for its file offers nothing and leaves the entry",
    async (action) => {
      // The save below is the classic one, so the tab takes no live session:
      // a document session keeps its tab's saves until it has stopped for
      // good, and this harness's socket never answers one. The reset drops
      // a session an earlier test's tab of the same id left registered.
      if (action === "saves") {
        resetDocSyncForTests();
        localStorage.setItem("chan.docsync", "0");
      }
      // Written before this tab's offer check, or after it, so an empty check
      // is no licence to clear.
      if (action === "mounts") await liveWriter("# Plan\n\nUnsaved in the other window.\n");
      const tab = seat(fileTab());
      const { target, component } = await render(tab);
      if (action !== "mounts") await liveWriter("# Plan\n\nUnsaved in the other window.\n");
      if (action === "types and undoes") {
        flushSync(() => { tab.content = "# Plan\n\nTyped.\n"; });
        flushSync(() => { tab.content = DOC; });
      } else if (action === "saves") {
        // Typed and saved inside the write debounce, so this tab never stores
        // an entry of its own. The clock is the test's: the save is given at
        // most 400 ms of it, so the 500 ms recovery write cannot fire first.
        vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
        try {
          flushSync(() => { tab.content = "# Plan\n\nSaved here.\n"; });
          let done = false;
          const saving = saveTab(tab).finally(() => { done = true; });
          for (let ms = 0; ms < 400 && !done; ms += 10) await vi.advanceTimersByTimeAsync(10);
          expect(done, "the save answered inside the debounce").toBe(true);
          await saving;
          expect(tab.saved).toBe("# Plan\n\nSaved here.\n");
        } finally {
          vi.useRealTimers();
        }
      } else if (action === "receives a peer update") {
        flushSync(() => { tab.content = tab.saved = "# Plan\n\nA peer's text.\n"; });
      } else if (action === "closes") {
        mounted.splice(mounted.indexOf(component), 1);
        unmount(component);
      } else if (action === "swaps to another path") {
        flushSync(() => { tab.path = "notes/another.md"; });
      }
      await settle(2);
      flushPendingBufferWrites();

      expect({ banner: banner(target) !== null, entry: readEditorBuffer("notes/plan.md")?.content }).toEqual({
        banner: false,
        entry: "# Plan\n\nUnsaved in the other window.\n",
      });
    },
  );

  test("a live window's text is not offered, so Restore cannot replay it; once that window goes, the offer appears in place and Restore yields its text", async () => {
    const writer = await liveWriter("# Plan\n\nUnsaved in the other window.\n");
    const tab = seat(fileTab());
    const { target } = await render(tab);
    const whileAlive = { banner: banner(target) !== null, restore: button(target, "Restore copy (may overwrite others' edits)") !== undefined };

    await writer.kill();
    const afterKill = banner(target)?.textContent ?? "";
    button(target, "Restore copy (may overwrite others' edits)")?.click();
    await settle(2);

    expect(whileAlive).toEqual({ banner: false, restore: false });
    expect(afterKill).toContain(EARLIER_LOAD);
    expect(tab.content).toBe("# Plan\n\nUnsaved in the other window.\n");
  });

  test("once the saved text holds the live window's entry, the clean tab clears it", async () => {
    await liveWriter("# Plan\n\nSaved by the other window.\n");
    const tab = seat(fileTab());
    await render(tab);
    const before = readEditorBuffer("notes/plan.md")?.content;
    flushSync(() => { tab.content = tab.saved = "# Plan\n\nSaved by the other window.\n"; });
    await settle(2);

    expect({ before, after: readEditorBuffer("notes/plan.md") }).toEqual({ before: "# Plan\n\nSaved by the other window.\n", after: null });
  });

  test("an entry whose writer's liveness cannot be read is offered in words that say so, not as an earlier page load, and Restore takes it", async () => {
    unstampedEntry("# Plan\n\nWritten by a window this page cannot see.\n");
    const tab = seat(fileTab());
    const { target } = await render(tab);
    const text = banner(target)?.textContent ?? "";
    const labels = [...(banner(target)?.querySelectorAll("button") ?? [])].map((b) => b.textContent?.trim());
    button(target, "Restore copy (may overwrite others' edits)")?.click();
    await settle(2);

    expect({ unknown: text.includes(UNKNOWN_TEXT), earlier: text.includes(EARLIER_LOAD), warns: text.includes("may overwrite other people's edits") }).toEqual({
      unknown: true,
      earlier: false,
      warns: true,
    });
    expect(labels).toEqual(["Restore copy (may overwrite others' edits)", "Discard recovery copy"]);
    expect(tab.content).toBe("# Plan\n\nWritten by a window this page cannot see.\n");
  });

  test("Discard of an entry of unknown liveness removes it, and the clean tab never clears it on its own", async () => {
    unstampedEntry("# Plan\n\nWritten by a window this page cannot see.\n");
    const tab = seat(fileTab());
    const { target } = await render(tab);
    flushSync(() => { tab.content = tab.saved = "# Plan\n\nA peer's text.\n"; });
    await settle(2);
    const keptThroughPeerUpdate = readEditorBuffer("notes/plan.md")?.content;
    button(target, "Discard recovery copy")?.click();
    await settle(2);

    expect({ keptThroughPeerUpdate, banner: banner(target) !== null, after: readEditorBuffer("notes/plan.md") }).toEqual({
      keptThroughPeerUpdate: "# Plan\n\nWritten by a window this page cannot see.\n",
      banner: false,
      after: null,
    });
  });

  test("a drawing's entry of unknown liveness is offered in the drawing's shorter words", async () => {
    const scene = JSON.stringify({ type: "excalidraw", version: 2, source: "chan", elements: [], appState: {}, files: {} });
    unstampedEntry(scene.replace("[]", '[{"id":"x"}]'), "boards/b.excalidraw");
    const tab = seat(fileTab({ path: "boards/b.excalidraw", fileKind: "text", mode: "canvas", content: scene, saved: scene }));
    const { target } = await render(tab);
    const text = banner(target)?.textContent ?? "";

    expect({ unknown: text.includes(UNKNOWN_DRAWING), previous: text.includes("from a previous session") }).toEqual({ unknown: true, previous: false });
    expect([...(banner(target)?.querySelectorAll("button") ?? [])].map((b) => b.textContent?.trim())).toEqual(["Restore", "Discard"]);
  });

  /// The storage event another window's write fires in this page.
  function announce(path = "notes/plan.md"): void {
    window.dispatchEvent(new StorageEvent("storage", { key: bufferKey(path) }));
  }

  test("a tab that looked before another window wrote offers that window's text once it goes, with no reload, and Restore yields it", async () => {
    const tab = seat(fileTab());
    const { target } = await render(tab);
    const writer = await liveWriter("# Plan\n\nWritten after this tab looked.\n");
    announce();
    await settle(2);
    const whileAlive = banner(target) !== null;
    await writer.kill();
    const offer = banner(target)?.textContent ?? "";
    button(target, "Restore copy (may overwrite others' edits)")?.click();
    await settle(2);

    expect({ whileAlive, earlier: offer.includes(EARLIER_LOAD) }).toEqual({ whileAlive: false, earlier: true });
    expect(tab.content).toBe("# Plan\n\nWritten after this tab looked.\n");
  });

  test.each(["discards", "restores"] as const)("the banner goes when another window %s the offered entry", async (how) => {
    localStorage.setItem(
      bufferKey("notes/plan.md"),
      JSON.stringify({ content: "# Plan\n\nLeft by a closed window.\n", updatedAt: Date.now(), path: "notes/plan.md", sessionId: "closed-load", liveness: "lock" }),
    );
    const tab = seat(fileTab());
    const { target } = await render(tab);
    const offered = banner(target) !== null;
    if (how === "discards") {
      localStorage.removeItem(bufferKey("notes/plan.md"));
      announce();
    } else {
      // Restore there stores the text under that window's own live load.
      await liveWriter("# Plan\n\nLeft by a closed window.\n");
      announce();
    }
    await settle(2);

    expect({ offered, now: banner(target) !== null }).toEqual({ offered: true, now: false });
  });

  test("a tab whose path changed withdraws the decision it was waiting on", async () => {
    const writer = await liveWriter("# Plan\n\nUnsaved in the other window.\n");
    const tab = seat(fileTab());
    const { target } = await render(tab);
    flushSync(() => { tab.path = "notes/another.md"; });
    await settle(2);
    await writer.kill();
    button(target, "Restore copy (may overwrite others' edits)")?.click();
    await settle(2);

    expect({ banner: banner(target) !== null, content: tab.content }).toEqual({ banner: false, content: DOC });
  });

  test("Discard while storage holds another entry than the one offered leaves that entry, drops the banner and decides again", async () => {
    localStorage.setItem(
      bufferKey("notes/plan.md"),
      JSON.stringify({ content: "# Plan\n\nLeft by a closed window.\n", updatedAt: Date.now(), path: "notes/plan.md", sessionId: "closed-load", liveness: "lock" }),
    );
    const tab = seat(fileTab());
    const { target } = await render(tab);
    const offered = banner(target) !== null;
    const writer = await liveWriter("# Plan\n\nUnsaved in an open window.\n");

    button(target, "Discard recovery copy")?.click();
    await settle(2);
    const afterDiscard = { banner: banner(target) !== null, entry: readEditorBuffer("notes/plan.md")?.content };
    await writer.kill();
    button(target, "Restore copy (may overwrite others' edits)")?.click();
    await settle(2);

    expect({ offered, afterDiscard }).toEqual({
      offered: true,
      afterDiscard: { banner: false, entry: "# Plan\n\nUnsaved in an open window.\n" },
    });
    expect(tab.content, "the new decision offered the open window's text once it went").toBe("# Plan\n\nUnsaved in an open window.\n");
  });
});

describe("the caret command", () => {
  test("moves the live editor's caret and clears itself", async () => {
    const tab = seat(fileTab());
    const { target } = await render(tab);
    const view = editorView(target);
    const at = view.state.doc.toString().indexOf("paragraph");

    tab.caretCommand = { from: at, to: at + 4 };
    await settle(2);
    expect(view.state.selection.main.from).toBe(at);
    expect(view.state.selection.main.to).toBe(at + 4);
    expect(tab.caretCommand).toBeUndefined();
  });

  // The delayed reset frame reads the host's autoFocus when it runs, not the
  // snapshot from when it was scheduled: with autoFocus true at resetCaret
  // and the tab no longer focused before the frame runs, the caret still
  // moves but takes no focus.
  test("a reset frame that runs after the tab lost focus moves the caret without taking focus", async () => {
    const a = fileTab({ id: "a", path: "notes/a.md", content: DOC, saved: DOC });
    const b = fileTab({ id: "b", path: "notes/b.md", content: "Bee.\n", saved: "Bee.\n" });
    layout.nodes = { [PANE]: { kind: "leaf", id: PANE, tabs: [a, b], activeTabId: a.id } };
    layout.rootId = PANE;
    layout.activePaneId = PANE;
    const live = (layout.nodes[PANE] as LeafNode).tabs as FileTab[];
    const liveA = live[0]!;
    const target = document.createElement("div");
    document.body.append(target);
    mounted.push(mount(Pane, { target, props: { pane: layout.nodes[PANE] as LeafNode } }));
    await settle();
    const editor = target.querySelectorAll<HTMLElement>(".editor-tab .cm-content")[0]!;
    const view = EditorView.findFromDOM(editor)!;
    const focus = vi.spyOn(view, "focus");
    focus.mockClear();
    const realRaf = globalThis.requestAnimationFrame;
    globalThis.requestAnimationFrame = ((cb: FrameRequestCallback) => setTimeout(() => cb(0), 0)) as unknown as typeof requestAnimationFrame;
    try {
      liveA.caretCommand = { from: 1, to: 1 };
      await tick();
      (layout.nodes[PANE] as LeafNode).activeTabId = live[1]!.id;
      await settle();
      expect(view.state.selection.main.from, "the frame ran").toBe(1);
      expect(focus, "the frame took no focus").not.toHaveBeenCalled();
    } finally {
      globalThis.requestAnimationFrame = realRaf;
      focus.mockRestore();
    }
  });
});

describe("the slide chord", () => {
  const DECK = "---\nchan:\n  kind: slides\n---\n\n# One\n\n---\n\n# Two\n";

  function press(el: Element, init: KeyboardEventInit): KeyboardEvent {
    const e = new KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true, ...init });
    el.dispatchEvent(e);
    return e;
  }

  test("Mod+Enter previews a deck and Mod+Shift+Enter presents it, ahead of the editor", async () => {
    const tab = seat(fileTab({ path: "talks/deck.md", content: DECK, saved: DECK }));
    const { target } = await render(tab);
    const content = target.querySelector(".cm-content")!;

    const preview = press(content, { ctrlKey: true });
    await settle(2);
    expect(preview.defaultPrevented).toBe(true);
    expect(h.previews.map((p) => p.mode)).toEqual(["preview"]);
    expect(tab.slidePreview?.open).toBe(true);
    expect(editorView(target).state.doc.toString(), "the editor never saw the Enter").toBe(DECK);

    press(content, { ctrlKey: true, shiftKey: true });
    await settle(2);
    expect(tab.slidePreview?.mode).toBe("play");
  });

  test("Mod+Enter in a fence on a deck leaves the fence and opens no preview", async () => {
    const doc = `${DECK}\n\`\`\`js\nx\n\`\`\`\n`;
    const tab = seat(fileTab({ path: "talks/deck.md", content: doc, saved: doc }));
    const { target } = await render(tab);
    const view = editorView(target);
    const closer = view.state.doc.lineAt(doc.lastIndexOf("```")).number;
    view.dispatch({ selection: { anchor: doc.indexOf("x\n```") } });

    const e = press(target.querySelector(".cm-content")!, { ctrlKey: true });
    await settle(2);
    const caretLine = view.state.doc.lineAt(view.state.selection.main.head).number;
    expect({ claimed: e.defaultPrevented, previews: h.previews.length, belowCloser: caretLine > closer }).toEqual({
      claimed: true, previews: 0, belowCloser: true,
    });
  });

  test("Mod+Enter in a fence on a deck in read mode previews the deck and leaves the text alone", async () => {
    const doc = `${DECK}\n\`\`\`js\nx\n\`\`\`\n`;
    const tab = seat(fileTab({ path: "talks/deck.md", content: doc, saved: doc, readMode: true }));
    const { target } = await render(tab);
    const view = editorView(target);
    view.dispatch({ selection: { anchor: doc.indexOf("x\n```") } });

    const e = press(target.querySelector(".cm-content")!, { ctrlKey: true });
    await settle(2);
    expect({
      claimed: e.defaultPrevented,
      previews: h.previews.map((p) => p.mode),
      text: view.state.doc.toString(),
    }).toEqual({ claimed: true, previews: ["preview"], text: doc });
  });

  test("Mod+Enter on a date on a deck opens its calendar and no preview", async () => {
    const doc = `${DECK}\nDue 2026-09-27 here\n`;
    const tab = seat(fileTab({ path: "talks/deck.md", content: doc, saved: doc }));
    const { target } = await render(tab);
    const view = editorView(target);
    // The calendar anchors at the caret's coordinates, which jsdom cannot lay out.
    vi.spyOn(view, "coordsAtPos").mockReturnValue({ left: 0, right: 1, top: 0, bottom: 10 });
    view.dispatch({ selection: { anchor: doc.indexOf("2026-09-27") + 2 } });

    press(target.querySelector(".cm-content")!, { ctrlKey: true });
    await settle(2);
    const calendars = document.querySelectorAll(".md-date-popover").length;
    document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
    expect({ previews: h.previews.length, calendars }).toEqual({ previews: 0, calendars: 1 });
  });

  test("Mod+Enter with an image ring-selected on a deck goes to the image, not the preview", async () => {
    const doc = `${DECK}\n![a](a.png)\n`;
    const tab = seat(fileTab({ path: "talks/deck.md", content: doc, saved: doc }));
    const { target } = await render(tab);
    const wrap = target.querySelector<HTMLElement>(".cm-md-image-wrap")!;
    wrap.dispatchEvent(new MouseEvent("mousedown", { bubbles: true, cancelable: true, button: 0 }));
    expect(wrap.dataset.selected).toBe("true");

    press(target.querySelector(".cm-content")!, { ctrlKey: true });
    await settle(2);
    const zoomed = document.querySelectorAll(".md-image-zoom").length;
    document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
    expect({ previews: h.previews.length, ring: wrap.dataset.selected, zoomed }).toEqual({
      previews: 0, ring: undefined, zoomed: 1,
    });
    expect(document.querySelector(".md-image-zoom"), "the viewer closes on Escape").toBeNull();
  });

  test("the first preview state handed out is the state the tab holds", () => {
    const tab = seat(fileTab({ path: "talks/deck.md", content: DECK, saved: DECK }));
    const preview = ensureTabSlidePreview(tab);
    expect(preview).toBe(tab.slidePreview);

    // Once the tab has read a field, only a write through its own state
    // reaches that field.
    expect(tab.slidePreview?.index).toBe(0);
    preview.index = 2;
    expect(tab.slidePreview?.index).toBe(2);
  });

  test("a first Mod+Shift+Enter in a pane presents the deck without a stale-assignment warning", async () => {
    const warnings = ownershipWarnings();
    const { target, tab } = await inPane(fileTab({ path: "talks/deck.md", content: DECK, saved: DECK }));

    press(target.querySelector(".cm-content")!, { ctrlKey: true, shiftKey: true });
    await settle(2);
    expect(h.previews.map((p) => p.mode)).toEqual(["play"]);
    expect(tab.slidePreview).toEqual({ open: true, index: 0, mode: "play" });
    expect(warnings()).toEqual([]);
  });

  test("stands down off a deck, while loading, with Alt, or on the other platform's Mod", async () => {
    const plain = seat(fileTab());
    const a = await render(plain);
    press(a.target.querySelector(".cm-content")!, { ctrlKey: true });
    await settle(2);

    const deck = seat(fileTab({ id: "deck", path: "talks/deck.md", content: DECK, saved: DECK }));
    const b = await render(deck);
    const content = b.target.querySelector(".cm-content")!;
    press(content, { ctrlKey: true, altKey: true });
    press(content, { metaKey: true });
    deck.loading = true;
    await settle(2);
    press(content, { ctrlKey: true });
    await settle(2);

    expect(h.previews).toEqual([]);
  });

  test("ignores a form control in the editor host outside the editor", async () => {
    const tab = seat(fileTab({ path: "talks/deck.md", content: DECK, saved: DECK }));
    const { target } = await render(tab);
    const input = document.createElement("input");
    target.querySelector(".editor-host")!.append(input);

    press(input, { ctrlKey: true });
    await settle(2);
    expect(h.previews).toEqual([]);
  });

  test("a user chord for the preview supersedes the built-in one", async () => {
    const tab = seat(fileTab({ path: "talks/deck.md", content: DECK, saved: DECK }));
    const { target } = await render(tab);
    assignOverride("app.slides.preview", "Mod+J");
    try {
      press(target.querySelector(".cm-content")!, { ctrlKey: true });
      await settle(2);
      expect(h.previews).toEqual([]);
    } finally {
      clearOverride("app.slides.preview");
    }
  });

  test("closing the preview gives the editor its focus back", async () => {
    const tab = seat(fileTab({ path: "talks/deck.md", content: DECK, saved: DECK }));
    const { target } = await render(tab, { focused: true });
    press(target.querySelector(".cm-content")!, { ctrlKey: true });
    await settle(2);
    (document.activeElement as HTMLElement | null)?.blur();

    h.previews[0]!.onClose!();
    await settle(2);
    expect(tab.slidePreview?.open).toBe(false);
    expect(target.querySelector(".cm-content")!.contains(document.activeElement)).toBe(true);
  });
});

describe("the side panels' widths", () => {
  /// Drags a panel edge `dx` pixels, as a pointer would.
  function drag(handle: Element, dx: number): void {
    const at = (type: string, clientX: number) =>
      handle.dispatchEvent(
        Object.assign(new MouseEvent(type, { bubbles: true, cancelable: true, clientX }), { pointerId: 1 }),
      );
    at("pointerdown", 500);
    at("pointermove", 500 + dx);
    at("pointerup", 500 + dx);
  }

  test("a draft tab's details name the draft and where it is kept, and show no mark, id or tree error", async () => {
    const tab = seat(fileTab({ path: draftPath("untitled-1"), inspectorOpen: true }));
    const { target } = await render(tab);
    await settle();
    const details = target.querySelector<HTMLElement>("aside.inspector.right")!;
    // What a person can read there: the text, titles and aria labels.
    const readable = [
      details.textContent ?? "",
      ...[...details.querySelectorAll("[title], [aria-label]")].map(
        (el) => `${el.getAttribute("title") ?? ""} ${el.getAttribute("aria-label") ?? ""}`,
      ),
    ].join(" ");

    expect.soft(readable).toContain("Drafts are kept outside the workspace.");
    expect.soft(readable).toContain("Drafts/untitled-1/draft.md");
    expect.soft(readable.includes(String.fromCharCode(0)), "the mark is shown").toBe(false);
    expect.soft(readable).not.toContain("life-untitled-1");
    expect.soft(readable).not.toContain("cannot list");
  });

  test("a tab on a draft that is gone says so by the draft's readable path and offers only Close", async () => {
    const path = draftPath("untitled-1");
    // The tab holds a new draft's seed, which is nothing of its own to show or to save.
    const tab = seat(fileTab({ path, content: "# Draft\n", saved: "# Draft\n", fileMissing: { path, fragment: null } }));
    const { target } = await render(tab);
    await settle();
    const state = target.querySelector<HTMLElement>(".missing-file-state")!;

    expect.soft(state.querySelector(".missing-title")?.textContent).toBe("This draft no longer exists");
    expect.soft(state.querySelector(".missing-path")?.textContent).toBe("Drafts/untitled-1/draft.md");
    expect
      .soft([...state.querySelectorAll("button")].map((button) => button.textContent?.trim()))
      .toEqual(["Close"]);
    expect.soft((state.textContent ?? "").includes(String.fromCharCode(0)), "the mark is shown").toBe(false);
  });

  test("the details and outline panels take the tab's own widths", async () => {
    const tab = seat(fileTab({ inspectorOpen: true, inspectorWidth: 310, outlineOpen: true, outlineWidth: 190 }));
    const { target } = await render(tab);

    expect(target.querySelector<HTMLElement>("aside.inspector.right")!.style.width).toBe("310px");
    expect(target.querySelector<HTMLElement>("aside.inspector.left")!.style.width).toBe("190px");
  });

  test("floating outline keyboard resizing and Escape retain the tab width and restore editor focus", async () => {
    const tab = seat(fileTab({ outlineOpen: true, outlineWidth: 220 }));
    const { target } = await render(tab, { focused: true });
    const handle = target.querySelector<HTMLButtonElement>('[aria-label="Resize Outline"]')!;
    handle.focus();
    handle.dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowRight", bubbles: true, cancelable: true }));
    await settle(2);
    expect(tab.outlineWidth).toBe(230);
    handle.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
    await settle(2);
    expect(tab.outlineOpen).toBe(false);
    expect(tab.outlineWidth).toBe(230);
    expect(target.querySelector(".cm-content")!.contains(document.activeElement)).toBe(true);
  });

  test("without them they use the shared widths, and a drag writes only the tab's", async () => {
    const sharedInspector = paneWidths.inspector;
    const sharedOutline = paneWidths.outline;
    const tab = seat(fileTab({ inspectorOpen: true, outlineOpen: true }));
    const { target } = await render(tab);
    const details = target.querySelector<HTMLElement>("aside.inspector.right")!;
    const outline = target.querySelector<HTMLElement>("aside.inspector.left")!;
    expect(details.style.width).toBe(`${sharedInspector}px`);
    expect(outline.style.width).toBe(`${sharedOutline}px`);

    drag(details.querySelector(".floating-resize")!, -40);
    drag(outline.querySelector(".floating-resize")!, 30);
    await settle(2);
    expect(tab.inspectorWidth).toBe(sharedInspector + 40);
    expect(tab.outlineWidth).toBe(sharedOutline + 30);
    expect(paneWidths.inspector).toBe(sharedInspector);
    expect(paneWidths.outline).toBe(sharedOutline);
  });

  test("a drag in a pane writes the tab's widths without an ownership warning", async () => {
    const warnings = ownershipWarnings();
    const { target, tab } = await inPane(
      fileTab({ inspectorOpen: true, inspectorWidth: 300, outlineOpen: true, outlineWidth: 200 }),
    );

    drag(target.querySelector("aside.inspector.right .floating-resize")!, -40);
    drag(target.querySelector("aside.inspector.left .floating-resize")!, 30);
    await settle(2);
    expect(tab.inspectorWidth).toBe(340);
    expect(tab.outlineWidth).toBe(230);
    expect(warnings()).toEqual([]);
  });
});

describe("the read-mode lamp", () => {
  test("a click in a pane toggles the tab's read mode without an ownership warning", async () => {
    const warnings = ownershipWarnings();
    const { target, tab } = await inPane(fileTab());
    const lamp = target.querySelector<HTMLButtonElement>(".wiki-statusbar button.lamp")!;

    lamp.click();
    await settle(2);
    expect(tab.readMode).toBe(true);
    expect(lamp.textContent?.trim()).toBe("read");
    lamp.click();
    await settle(2);
    expect(tab.readMode).toBe(false);
    expect(warnings()).toEqual([]);
  });
});

describe("the find bar", () => {
  function key(input: HTMLInputElement, init: KeyboardEventInit): void {
    input.dispatchEvent(new KeyboardEvent("keydown", { bubbles: true, cancelable: true, ...init }));
  }

  function type(input: HTMLInputElement, value: string): void {
    input.value = value;
    input.dispatchEvent(new Event("input", { bubbles: true }));
  }

  for (const mode of ["wysiwyg", "source"] as const) {
    test(`in a pane's ${mode} editor, a query, its stepping and the case toggle reach the tab without an ownership warning`, async () => {
      const warnings = ownershipWarnings();
      const { target, tab } = await inPane(fileTab({ mode }));
      openFind(tab.id);
      await settle(2);
      const input = target.querySelector<HTMLInputElement>(".find-input")!;

      // "p" is in "Plan" and twice in "paragraph"; only the last two match case.
      type(input, "p");
      await vi.waitFor(() => expect(tab.find?.matches).toHaveLength(3));
      expect(tab.find?.query).toBe("p");
      expect(tab.find?.currentIndex).toBe(0);
      key(input, { key: "Enter" });
      expect(tab.find?.currentIndex).toBe(1);
      key(input, { key: "Enter", shiftKey: true });
      expect(tab.find?.currentIndex).toBe(0);

      target.querySelector<HTMLButtonElement>('button[aria-label="match case"]')!.click();
      await vi.waitFor(() => expect(tab.find?.matches).toHaveLength(2));
      expect(tab.find?.caseSensitive).toBe(true);

      type(input, "");
      await settle(2);
      expect(tab.find?.matches).toEqual([]);
      expect(tab.find?.currentIndex).toBe(-1);
      expect(warnings()).toEqual([]);
    });
  }
});

describe("focus follows the active pane", () => {
  test("a focus pulse focuses only the editor of a focused tab", async () => {
    const tab = seat(fileTab());
    const { target } = await render(tab, { focused: false });
    (document.activeElement as HTMLElement | null)?.blur();

    bumpTabFocusPulse();
    await settle(2);
    expect(target.querySelector(".cm-content")!.contains(document.activeElement)).toBe(false);
  });

  test("in two panes, the pulse lands in the active pane's editor", async () => {
    const left = fileTab({ id: "left-file" });
    const right = fileTab({ id: "right-file", path: "notes/other.md" });
    layout.nodes = {
      root: { kind: "split", id: "root", direction: "row", ratio: 0.5, a: "pane-left", b: "pane-right" },
      "pane-left": { kind: "leaf", id: "pane-left", tabs: [left], activeTabId: left.id },
      "pane-right": { kind: "leaf", id: "pane-right", tabs: [right], activeTabId: right.id },
    } as typeof layout.nodes;
    layout.rootId = "root";
    layout.activePaneId = "pane-right";
    const hosts: Record<string, HTMLElement> = {};
    for (const id of ["pane-left", "pane-right"]) {
      const target = document.createElement("div");
      document.body.append(target);
      mounted.push(mount(Pane, { target, props: { pane: layout.nodes[id] as LeafNode } }));
      hosts[id] = target;
    }
    await settle();

    bumpTabFocusPulse();
    await settle(2);
    expect(hosts["pane-right"]!.querySelector(".cm-content")!.contains(document.activeElement)).toBe(true);
    expect(hosts["pane-left"]!.querySelector(".cm-content")!.contains(document.activeElement)).toBe(false);

    layout.activePaneId = "pane-left";
    await settle(2);
    expect(hosts["pane-left"]!.querySelector(".cm-content")!.contains(document.activeElement)).toBe(true);
  });

  test("a pane that gains and loses focus in one stack leaves its editor alone", async () => {
    const left = fileTab({ id: "left-file" });
    const right = fileTab({ id: "right-file", path: "notes/other.md" });
    layout.nodes = {
      root: { kind: "split", id: "root", direction: "row", ratio: 0.5, a: "pane-left", b: "pane-right" },
      "pane-left": { kind: "leaf", id: "pane-left", tabs: [left], activeTabId: left.id },
      "pane-right": { kind: "leaf", id: "pane-right", tabs: [right], activeTabId: right.id },
    } as typeof layout.nodes;
    layout.rootId = "root";
    layout.activePaneId = "pane-left";
    const hosts: Record<string, HTMLElement> = {};
    for (const id of ["pane-left", "pane-right"]) {
      const target = document.createElement("div");
      document.body.append(target);
      mounted.push(mount(Pane, { target, props: { pane: layout.nodes[id] as LeafNode } }));
      hosts[id] = target;
    }
    await settle();
    const rightFocused: EventTarget[] = [];
    hosts["pane-right"]!.addEventListener("focusin", (e) => rightFocused.push(e.target!));

    // The right pane becomes focused, and its effect defers the focus call to
    // a microtask; before that microtask runs, focus moves back. The deferred
    // call must see that and do nothing.
    layout.activePaneId = "pane-right";
    flushSync();
    layout.activePaneId = "pane-left";
    flushSync();
    await settle(2);
    expect(rightFocused, "the right editor never took focus").toEqual([]);
    expect(hosts["pane-left"]!.querySelector(".cm-content")!.contains(document.activeElement)).toBe(true);
  });

  for (const mode of ["wysiwyg", "source"] as const) {
    test(`a save mirrored into a ${mode} editor in another pane leaves focus where it was`, async () => {
      // A live doc session carries a save to a sibling as an update and the
      // mirror skips it; with sessions off the save is mirrored.
      localStorage.setItem("chan.docsync", "0");
      const left = fileTab({ id: "left-file" });
      const right = fileTab({ id: "right-file", mode });
      layout.nodes = {
        root: { kind: "split", id: "root", direction: "row", ratio: 0.5, a: "pane-left", b: "pane-right" },
        "pane-left": { kind: "leaf", id: "pane-left", tabs: [left], activeTabId: left.id },
        "pane-right": { kind: "leaf", id: "pane-right", tabs: [right], activeTabId: right.id },
      } as typeof layout.nodes;
      layout.rootId = "root";
      layout.activePaneId = "pane-left";
      const hosts: Record<string, HTMLElement> = {};
      for (const id of ["pane-left", "pane-right"]) {
        const target = document.createElement("div");
        document.body.append(target);
        mounted.push(mount(Pane, { target, props: { pane: layout.nodes[id] as LeafNode } }));
        hosts[id] = target;
      }
      await settle();
      bumpTabFocusPulse();
      await settle(2);
      const typing = editorView(hosts["pane-left"]!);
      const sibling = editorView(hosts["pane-right"]!);
      expect(typing.hasFocus, "the left editor is the one being typed in").toBe(true);

      typing.dispatch({ changes: { from: typing.state.doc.length, insert: "More.\n" } });
      flushSync();
      await saveTab((layout.nodes["pane-left"] as LeafNode).tabs[0]!);
      await settle();

      expect(sibling.state.doc.toString(), "the save reached the sibling").toBe(`${DOC}More.\n`);
      expect(sibling.hasFocus).toBe(false);
      expect(typing.hasFocus).toBe(true);
    });
  }
});

describe("an edit in a pane's editor", () => {
  for (const mode of ["wysiwyg", "source"] as const) {
    test(`reaches the tab from the ${mode} editor`, async () => {
      const warnings = ownershipWarnings();
      const { target, tab } = await inPane(fileTab({ mode }));
      const view = editorView(target);

      view.dispatch({ changes: { from: view.state.doc.length, insert: "More.\n" } });
      flushSync();
      expect(tab.content).toBe(`${DOC}More.\n`);
      expect(warnings()).toEqual([]);
    });
  }

  test("reaches the tab from a table cell", async () => {
    const warnings = ownershipWarnings();
    const csv = "name,count\nfigs,1\n";
    const { target, tab } = await inPane(
      fileTab({ path: "notes/stock.csv", fileKind: "text", mode: "table", content: csv, saved: csv }),
    );

    target.querySelector<HTMLElement>("tbody td > button")!.click();
    await settle(2);
    const input = target.querySelector<HTMLInputElement>("tbody td input")!;
    input.value = "plums";
    input.dispatchEvent(new Event("input", { bubbles: true }));
    input.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true }));
    await settle(2);
    expect(tab.content).toBe("name,count\nplums,1\n");
    expect(warnings()).toEqual([]);
  });
});

describe("a canvas tab", () => {
  const BOARD = '{"type":"excalidraw","elements":[]}';

  function canvasTab(over: Partial<FileTab> = {}): FileTab {
    return fileTab({
      id: "canvas-1",
      path: "notes/board.excalidraw",
      fileKind: "text",
      mode: "canvas",
      content: BOARD,
      saved: BOARD,
      ...over,
    });
  }

  test("reaches the board island only through a dynamic import", async () => {
    // A fresh module graph, with the island counting its evaluations.
    vi.resetModules();
    let loads = 0;
    vi.doMock("../editor/ExcalidrawCanvas.svelte", () => {
      loads += 1;
      return island.module;
    });
    await import("./FileEditorTab.svelte");
    expect(loads, "importing the tab does not evaluate the island").toBe(0);
  });

  test("loads the island the first time the tab is shown, not while it is hidden", async () => {
    const hidden = seat(canvasTab());
    await render(hidden, { active: false });
    expect(island.props).toBeNull();

    const shown = seat(canvasTab({ id: "canvas-2" }));
    await render(shown, { active: true });
    expect(island.props?.content).toBe(BOARD);
    expect(island.props?.active).toBe(true);
  });

  test("hands the island its read-only state and the live scene session", async () => {
    // A class instance: $state keeps it as is, where it would proxy a plain object.
    island.session = new (class LiveSession {
      tabTurnedReadOnly(): void {}
    })();
    const tab = seat(canvasTab({ readMode: true }));
    await render(tab);
    expect(island.props?.readonly).toBe(true);
    expect(island.props?.session).toBe(island.session);

    tab.readMode = false;
    await settle(2);
    expect(island.props?.readonly).toBe(false);
  });

  test("tells the island when its tab is hidden in the pane, and takes its scene into the buffer", async () => {
    const warnings = ownershipWarnings();
    const board = canvasTab();
    layout.nodes = {
      [PANE]: { kind: "leaf", id: PANE, tabs: [board, fileTab({ id: "doc-1" })], activeTabId: board.id },
    };
    layout.rootId = PANE;
    layout.activePaneId = PANE;
    const pane = layout.nodes[PANE] as LeafNode;
    const target = document.createElement("div");
    document.body.append(target);
    mounted.push(mount(Pane, { target, props: { pane } }));
    await settle();
    expect(island.props?.active).toBe(true);

    pane.activeTabId = "doc-1";
    await settle(2);
    expect(island.props?.active).toBe(false);

    const next = '{"type":"excalidraw","elements":[{"id":"a"}]}';
    (island.props?.onSceneChange as (json: string) => void)(next);
    expect((pane.tabs[0] as FileTab).content).toBe(next);
    expect(warnings()).toEqual([]);
  });
});

describe("the editor surface's theme", () => {
  /// Which of the two syntax palettes the editor highlights with.
  function palette(view: EditorView): "dark" | "light" | null {
    const classes = highlightingFor(view.state, [tags.keyword]) ?? "";
    if (classes.includes(githubDarkHighlight.style([tags.keyword])!)) return "dark";
    if (classes.includes(githubLightHighlight.style([tags.keyword])!)) return "light";
    return null;
  }

  for (const mode of ["source", "wysiwyg"] as const) {
    test(`the ${mode} editor highlights with the editor surface's theme, and follows it`, async () => {
      const startTheme = ui.theme;
      ui.theme = "light";
      hybridSurfaceThemes.editor = "dark";
      hybridSurfaceThemes.terminal = "light";
      try {
        const tab = seat(fileTab({ mode }));
        const { target } = await render(tab);
        const view = editorView(target);
        expect(palette(view)).toBe("dark");

        delete hybridSurfaceThemes.editor;
        await settle(2);
        expect(palette(view), "back to the app theme").toBe("light");
      } finally {
        delete hybridSurfaceThemes.editor;
        delete hybridSurfaceThemes.terminal;
        ui.theme = startTheme;
      }
    });
  }
});

describe("the status line after a file action", () => {
  function setClipboard(writeText: (text: string) => Promise<void>): void {
    Object.defineProperty(navigator, "clipboard", { configurable: true, value: { writeText } });
  }

  afterEach(() => {
    Object.defineProperty(navigator, "clipboard", { configurable: true, value: undefined });
    ui.status = null;
    ui.statusKind = null;
  });

  test("Copy file path says so briefly, and a refused clipboard leaves a dismissable error", async () => {
    const tab = seat(fileTab());
    await render(tab);
    setClipboard(async () => {});
    await openMenu(tab);
    row("Copy file path").click();
    await settle(2);
    expect([ui.status, ui.statusKind]).toEqual(["Copied file path", "transient"]);

    setClipboard(async () => {
      throw new Error("denied");
    });
    await openMenu(tab);
    row("Copy file path").click();
    await settle(2);
    expect(ui.status).toMatch(/^copy failed: /);
    expect(ui.statusKind).toBe("persistent");
  });

  test("the launcher's Copy file path reports as the menu row does", async () => {
    const tab = seat(fileTab());
    await render(tab, { focused: true });
    setClipboard(async () => {});
    await allCommands().find((c) => c.id === "app.editor.copyPath")!.run();
    await settle(2);
    expect([ui.status, ui.statusKind]).toEqual(["Copied file path", "transient"]);

    setClipboard(async () => {
      throw new Error("denied");
    });
    await allCommands().find((c) => c.id === "app.editor.copyPath")!.run();
    await settle(2);
    expect(ui.status).toMatch(/^copy failed: /);
    expect(ui.statusKind).toBe("persistent");
  });

  test("re-opening a moved file asks the user to pick it in Files, until the tab goes", async () => {
    const tab = seat(fileTab({ path: "notes/moved.md", fileMissing: { path: "notes/moved.md", fragment: null } }));
    const { target, component } = await render(tab);
    const reopen = [...target.querySelectorAll<HTMLButtonElement>(".missing-actions button")].find(
      (b) => b.textContent?.trim() === "Re-open",
    );
    reopen!.click();
    // The tab holds the file's text, which may be its only copy now: the
    // re-open asks before anything replaces it.
    await vi.waitFor(() => expect(confirmState.open).toBe(true));
    expect(confirmState.message).toBe("Re-open replaces this tab's text, which may be its only copy.");
    resolveConfirm(true);
    await settle();
    expect(ui.status).toBe("Choose the moved file in Files to re-open this tab");

    unmount(component);
    mounted.splice(mounted.indexOf(component), 1);
    expect(ui.status).toBeNull();
  });
});

describe("outline navigation", () => {
  test.each(["wysiwyg", "source"] as const)("jumps to the outline line in %s when an indented heading is omitted", async (mode) => {
    const content = "# A\n\n   # B\n\n# C\n";
    const tab = seat(fileTab({ mode, outlineOpen: true, content, saved: content }));
    const { target } = await render(tab);
    const heading = [...target.querySelectorAll<HTMLButtonElement>(".outline-list button")]
      .find((button) => button.textContent?.trim() === "C");
    expect(heading).toBeDefined();
    heading!.click();
    await settle(2);

    expect(editorView(target).state.selection.main.head).toBe(content.indexOf("# C"));
  });
});

describe("outline scroll tracking", () => {
  async function slideOutline() {
    const body = Array.from({ length: 10 }, (_, index) => `# Slide ${index + 1}\n\nBody ${index + 1}.`)
      .join('\n<hr class="chan-page-break">\n');
    const content = `---\nchan:\n  kind: slides\n---\n\n${body}`;
    const tab = seat(fileTab({ mode: "source", outlineOpen: true, content, saved: content }));
    const { target } = await render(tab);
    const view = editorView(target);
    const scroller = view.scrollDOM;
    Object.defineProperties(scroller, {
      clientHeight: { configurable: true, value: 100 },
      scrollHeight: { configurable: true, value: 1000 },
    });
    expect(target.querySelectorAll(".slide-thumb")).toHaveLength(10);
    const current = () => target.querySelector('.slide-thumb[aria-current="true"]')?.getAttribute("aria-label");
    const jump = async (number: number) => {
      target.querySelector<HTMLButtonElement>(`.slide-thumb[aria-label="Slide ${number}"]`)!.click();
      await settle(2);
      expect(view.state.doc.lineAt(view.state.selection.main.head).text).toBe(`# Slide ${number}`);
    };
    const scrollTo = async (top: number) => {
      scroller.scrollTop = top;
      const measure = vi.spyOn(view, "requestMeasure").mockImplementation((request) => {
        expect(request).toBeDefined();
        if (!request) return;
        const line = request.read?.(view);
        request.write?.(line, view);
      });
      scroller.dispatchEvent(new Event("scroll"));
      expect(measure).toHaveBeenCalled();
      measure.mockRestore();
      await settle(3);
    };
    const bottom = () => scrollTo(900);
    const away = () => scrollTo(250);
    return { content, current, jump, bottom, away, scroller, view };
  }

  test("keeps a jumped slide current when the editor reaches bottom", async () => {
    const { current, jump, bottom } = await slideOutline();
    await jump(8);
    await bottom();
    expect(current()).toBe("Slide 8");
  });

  test("keeps a jumped slide current away from bottom", async () => {
    const { current, jump, away } = await slideOutline();
    await jump(9);
    await away();
    expect(current()).toBe("Slide 9");
  });

  test("a later selection restores the bottom rule", async () => {
    const { content, current, jump, bottom, view } = await slideOutline();
    await jump(9);
    view.dispatch({ selection: { anchor: content.indexOf("# Slide 2") } });
    await settle(2);
    await bottom();
    expect(current()).toBe("Slide 10");
  });

  test("a wheel input restores the bottom rule", async () => {
    const { current, jump, bottom, scroller } = await slideOutline();
    await jump(8);
    scroller.dispatchEvent(new WheelEvent("wheel", { bubbles: true, deltaY: 120 }));
    await bottom();
    expect(current()).toBe("Slide 10");
  });

  test("a touch input restores the bottom rule", async () => {
    const { current, jump, bottom, scroller } = await slideOutline();
    await jump(8);
    scroller.dispatchEvent(new Event("touchstart", { bubbles: true }));
    await bottom();
    expect(current()).toBe("Slide 10");
  });

  test("a scrollbar press restores the bottom rule", async () => {
    const { current, jump, bottom, scroller, view } = await slideOutline();
    await jump(8);
    expect(view.contentDOM.contains(scroller)).toBe(false);
    scroller.dispatchEvent(new Event("pointerdown", { bubbles: true }));
    await bottom();
    expect(current()).toBe("Slide 10");
  });
});

describe("closing the editor find bar", () => {
  test.each(["Escape", "close button"])("returns focus after %s", async (method) => {
    const tab = seat(fileTab());
    const { target } = await render(tab, { focused: true });
    openFind(tab.id);
    await settle();
    const input = target.querySelector<HTMLInputElement>(".find-input")!;
    expect(document.activeElement).toBe(input);
    if (method === "Escape") {
      input.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
    } else {
      const button = target.querySelector<HTMLButtonElement>('[aria-label="close find bar"]')!;
      button.focus();
      button.click();
    }
    await settle();

    expect(tab.find?.open).toBe(false);
    expect(target.querySelector(".cm-content")!.contains(document.activeElement)).toBe(true);
  });

  test("keeps focus taken by another control when find closes", async () => {
    const tab = seat(fileTab());
    await render(tab, { focused: true });
    openFind(tab.id);
    await settle();
    const other = document.createElement("input");
    document.body.append(other);
    other.focus();
    closeFind(tab.id);
    await settle();

    expect(document.activeElement).toBe(other);
  });
});

describe("the source toolbar", () => {
  test("reserves top padding only while its toolbar is mounted", async () => {
    const tab = seat(fileTab({ mode: "source", styleToolbarOpen: true }));
    const { target } = await render(tab);
    const host = target.querySelector<HTMLElement>(".editor-host")!;
    expect(target.querySelector(".md-source")).not.toBeNull();
    expect(host.querySelector(".style-toolbar")).not.toBeNull();
    expect(host.style.getPropertyValue("--editor-top-pad")).toBe("2.5rem");

    tab.styleToolbarOpen = false;
    await settle();
    expect(host.querySelector(".style-toolbar")).toBeNull();
    expect(host.style.getPropertyValue("--editor-top-pad")).toBe("");

    tab.styleToolbarOpen = true;
    await settle();
    expect(host.querySelector(".style-toolbar")).not.toBeNull();
    expect(host.style.getPropertyValue("--editor-top-pad")).toBe("2.5rem");

    tab.fileKind = "text";
    tab.path = "notes/raw.log";
    await settle();
    expect(host.querySelector(".style-toolbar")).toBeNull();
    expect(host.style.getPropertyValue("--editor-top-pad")).toBe("");
  });
});

describe("a right-click in the JSON tree and the table", () => {
  function rightClick(el: Element): MouseEvent {
    const e = new MouseEvent("contextmenu", { bubbles: true, cancelable: true, clientX: 30, clientY: 40 });
    el.dispatchEvent(e);
    return e;
  }

  test("a table cell keeps the browser's menu", async () => {
    const csv = "name,count\nfigs,1\n";
    const tab = seat(fileTab({ path: "notes/stock.csv", fileKind: "text", mode: "table", content: csv, saved: csv }));
    const { target } = await render(tab);

    const e = rightClick(target.querySelector("tbody td")!);
    await settle(2);
    expect({ prevented: e.defaultPrevented, menu: bubble() }).toEqual({ prevented: false, menu: null });
  });

  test("off the JSON tree the browser's menu stays, and a node still copies its path", async () => {
    const writeText = vi.fn(async () => {});
    Object.defineProperty(navigator, "clipboard", { configurable: true, value: { writeText } });
    try {
      const json = '{"a":1}';
      const tab = seat(fileTab({ path: "notes/data.json", fileKind: "text", mode: "pretty", content: json, saved: json }));
      const { target } = await render(tab);

      const off = rightClick(target.querySelector(".json-pretty")!);
      await settle(2);
      const node = [...target.querySelectorAll<HTMLElement>(".node")].find(
        (n) => n.querySelector(":scope > .key")?.textContent === '"a":',
      )!;
      const on = rightClick(node);
      await settle(2);
      expect({ off: off.defaultPrevented, menu: bubble(), on: on.defaultPrevented }).toEqual({
        off: false, menu: null, on: true,
      });
      expect(writeText).toHaveBeenCalledWith(node.title);
    } finally {
      Object.defineProperty(navigator, "clipboard", { configurable: true, value: undefined });
    }
  });
});

describe("the not-saved line", () => {
  // A live session reports what the file on disk lacks through the hook its
  // kind registers; this kind answers for the tab ids a test names and
  // defers on every other question. The real document sessions are off, so
  // it is the only one that answers.
  const unflushedIds = new Set<string>();
  registerLiveSessionKind({
    save: async () => "classic",
    release: () => {},
    savePaused: () => false,
    unflushed: (tabId) => unflushedIds.has(tabId),
    fallbackSaved: () => {},
    tookDisk: () => {},
    tookResolution: () => false,
  });

  beforeEach(() => {
    // No session of an earlier test may answer for this tab.
    resetDocSyncForTests();
    resetSceneSyncForTests();
    localStorage.setItem("chan.docsync", "0");
  });

  afterEach(() => {
    unflushedIds.clear();
    localStorage.removeItem("chan.docsync");
  });

  function line(target: HTMLElement): string | null {
    return target.querySelector(".editor-toolbar .error")?.textContent?.trim() ?? null;
  }

  test("a rejected text autosave keeps the typed editor and its reason", async () => {
    const tab = seat(fileTab({ id: "rejected-text", mode: "source", content: "typed text", saved: "old text" }));
    const { target } = await render(tab);
    vi.spyOn(api, "write").mockRejectedValue(new Error("disk full"));
    vi.useFakeTimers();
    try {
      scheduleAutosave(PANE, tab.id);
      await vi.advanceTimersByTimeAsync(900);
      await tick();
      expect(target.querySelector(".cm-content"), "typed editor stays mounted").not.toBeNull();
      expect(target.querySelector(".cm-content")?.textContent).toContain("typed text");
      expect(target.querySelector(".error-placeholder")).toBeNull();
      expect(line(target)).toBe("Not saved: the save request failed (disk full)");
      expect(tab.refusedUnwritten).toBeFalsy();
    } finally {
      vi.useRealTimers();
    }
  });

  test("a failed first open shows the error in place of the editor", async () => {
    const tab = seat(fileTab({ id: "failed-load", mode: "source", content: "", saved: "", savedMtime: null, loading: true }));
    const { target } = await render(tab);
    vi.spyOn(api, "readStream").mockRejectedValue(new Error("read interrupted"));
    await reloadTabFromDisk(tab.id);
    await settle(2);
    expect(target.querySelector(".error-placeholder")?.textContent).toBe("read interrupted");
    expect(target.querySelector(".cm-content")).toBeNull();
  });

  test("a failed Reload keeps the editor with the tab's text", async () => {
    const tab = seat(fileTab({ id: "failed-reload", mode: "source", content: "typed text", saved: "old text" }));
    const { target } = await render(tab);
    vi.spyOn(api, "readStream").mockRejectedValue(new Error("read interrupted"));
    await reloadTabFromDisk(tab.id);
    await settle(2);
    expect({
      placeholder: target.querySelector(".error-placeholder") !== null,
      editor: target.querySelector(".cm-content") ? editorView(target).state.doc.toString() : null,
      saved: tab.saved,
    }).toEqual({ placeholder: false, editor: "typed text", saved: "old text" });
  });

  test("shows a save error while a live session holds what the file lacks, the tab being clean", async () => {
    const tab = seat(fileTab({ id: "not-saved-1", saveError: "the server could not write it (disk full)" }));
    unflushedIds.add(tab.id);
    const { target } = await render(tab);
    expect({ line: line(target), editor: target.querySelector(".cm-content") !== null }).toEqual({
      line: "Not saved to disk: the server could not write it (disk full)",
      editor: true,
    });
  });

  test("shows none once the file holds the buffer", async () => {
    const tab = seat(fileTab({ id: "not-saved-2", saveError: "the server could not write it (disk full)" }));
    const { target } = await render(tab);
    expect(line(target)).toBeNull();
  });

  test("keeps the editor and unsaved line when a live push has no answer", async () => {
    const tab = seat(fileTab({
      id: "not-saved-3",
      saveError: "Save unconfirmed: checking whether the last sent edits reached the server.",
      unresolvedLivePush: true,
      unresolvedLiveSave: true,
    }));
    const { target } = await render(tab);
    expect({ line: line(target), editor: target.querySelector(".cm-content") !== null }).toEqual({
      line: "Save unconfirmed: checking whether the last sent edits reached the server.",
      editor: true,
    });
  });
});

describe("a drawing whose save is refused", () => {
  const PATH = "notes/board.excalidraw";
  const SAVED = '{"type":"excalidraw","elements":[]}';
  // What a typo in source mode leaves: a trailing comma.
  const BROKEN = '{"type":"excalidraw","elements":[],}';

  function reason(): string {
    try {
      JSON.parse(BROKEN);
    } catch (e) {
      return (e as Error).message;
    }
    throw new Error("the buffer parses");
  }

  /// The drawing on disk and open in source mode with the typo, after the
  /// save the autosave runs has refused it.
  async function refused() {
    disk.write(PATH, SAVED);
    const tab = seat(fileTab({ id: "board-1", path: PATH, fileKind: "text", mode: "source", content: BROKEN, saved: SAVED }));
    const { target } = await render(tab);
    const write = vi.spyOn(api, "write");
    await saveTab(tab);
    await settle();
    return { tab, target, write };
  }

  function toolbarLine(target: HTMLElement): string | undefined {
    return target.querySelector(".editor-toolbar .error")?.textContent?.trim();
  }

  test("keeps the editor with the buffer as typed and says that the file was not saved", async () => {
    const { target, write } = await refused();

    expect({
      line: toolbarLine(target),
      placeholder: target.querySelector(".error-placeholder") !== null,
      editor: target.querySelector(".cm-content") ? editorView(target).state.doc.toString() : null,
      writes: write.mock.calls.length,
      disk: disk.get(PATH)?.content,
    }).toEqual({
      line: `Not saved: the drawing does not parse (${reason()})`,
      placeholder: false,
      editor: BROKEN,
      writes: 0,
      disk: SAVED,
    });
  });

  test("writes the buffer at the next save once it parses, and the line goes", async () => {
    const { tab, target } = await refused();
    const fixed = '{"type":"excalidraw","elements":[] }';
    setTabContent(tab, fixed);
    await saveTab(tab);
    await settle();

    expect({
      line: toolbarLine(target),
      editor: target.querySelector(".cm-content") ? editorView(target).state.doc.toString() : null,
      disk: disk.get(PATH)?.content,
    }).toEqual({ line: undefined, editor: fixed, disk: fixed });
  });

  test("hides the line when the text is undone back to the file's", async () => {
    const { tab, target } = await refused();
    setTabContent(tab, SAVED);
    await settle();

    expect({
      line: toolbarLine(target),
      editor: target.querySelector(".cm-content") ? editorView(target).state.doc.toString() : null,
    }).toEqual({ line: undefined, editor: SAVED });
  });

  test("on the board keeps the board unmounted and points to source", async () => {
    const { tab, target } = await refused();
    setMode(tab, "canvas");
    await settle();

    expect({
      line: toolbarLine(target),
      board: island.props !== null,
      body: target.querySelector(".refused-placeholder")?.textContent?.trim(),
    }).toEqual({
      line: `Not saved: the drawing does not parse (${reason()})`,
      board: false,
      body: `This drawing has not been saved. Use Source mode (${chordFor("app.editor.toggleMode")}) to review it.`,
    });
    setTabContent(tab, SAVED);
    await settle();
    expect({
      line: toolbarLine(target),
      placeholder: target.querySelector(".refused-placeholder") !== null,
      board: island.props !== null,
      held: tab.refusedUnwritten,
    }).toEqual({ line: undefined, placeholder: false, board: true, held: false });
  });

  test("a missing file's state comes before the line", async () => {
    const { tab, target } = await refused();
    markTabFileMissing(tab.id);
    await settle();

    expect({
      toolbar: target.querySelector(".editor-toolbar")?.textContent?.trim(),
      line: toolbarLine(target),
    }).toEqual({ toolbar: "File moved or deleted", line: undefined });
  });

  test("a tab whose first open failed still shows the error in place of the editor", async () => {
    const tab = seat(fileTab({ mode: "source", content: "", saved: "", savedMtime: null, loading: true }));
    const { target } = await render(tab);
    vi.spyOn(api, "readStream").mockRejectedValue(new Error("read failed"));
    await reloadTabFromDisk(tab.id);
    await settle();

    expect({
      line: toolbarLine(target),
      placeholder: target.querySelector(".error-placeholder")?.textContent?.trim(),
      editor: target.querySelector(".cm-content") !== null,
    }).toEqual({ line: "read failed", placeholder: "read failed", editor: false });
  });

  test("a tab whose Reload failed keeps its editor and says nothing on the save line", async () => {
    const tab = seat(fileTab({ mode: "source" }));
    const { target } = await render(tab);
    vi.spyOn(api, "readStream").mockRejectedValue(new Error("read failed"));
    await reloadTabFromDisk(tab.id);
    await settle();

    expect({
      line: toolbarLine(target),
      placeholder: target.querySelector(".error-placeholder") !== null,
      editor: target.querySelector(".cm-content") ? editorView(target).state.doc.toString() : null,
    }).toEqual({ line: undefined, placeholder: false, editor: DOC });
  });

  describe("and the live sessions", () => {
    /// A session socket that answers only what a test feeds it.
    class SessionSocket {
      readyState = 0;
      onopen: (() => void) | null = null;
      onmessage: ((e: { data: string }) => void) | null = null;
      onclose: (() => void) | null = null;
      onerror: (() => void) | null = null;
      constructor(readonly url: string) {
        sessionSockets.push(this);
      }
      send(): void {}
      close(): void {
        this.readyState = 3;
      }
      open(): void {
        this.readyState = 1;
        this.onopen?.();
      }
      frame(f: unknown): void {
        this.onmessage?.({ data: JSON.stringify(f) });
      }
    }
    const sessionSockets: SessionSocket[] = [];
    const dialled = (kind: "scene" | "doc") => sessionSockets.filter((s) => s.url.includes(`/api/${kind}/ws`)).length;
    const FIXED = '{"type":"excalidraw","elements":[] }';

    /// Holds every write until the test lets it land.
    function heldWrites(write: { mockImplementation(fn: typeof api.write): unknown }, realWrite: typeof api.write) {
      const gate: { land?: () => void } = {};
      write.mockImplementation(
        (...args) =>
          new Promise((resolve) => {
            gate.land = () => resolve(realWrite(...args));
          }),
      );
      return gate;
    }

    async function autosaveFires(tabId: string): Promise<void> {
      scheduleAutosave(PANE, tabId);
      await new Promise((r) => setTimeout(r, 900));
      await settle();
    }

    beforeEach(() => {
      sessionSockets.length = 0;
      resetSceneSyncForTests();
      resetDocSyncForTests();
      setSocketFactory((url) =>
        url.includes("/api/scene/ws") || url.includes("/api/doc/ws")
          ? (new SessionSocket(url) as unknown as WebSocket)
          : demoSocketFactory(url),
      );
    });

    afterEach(() => {
      resetSceneSyncForTests();
      resetDocSyncForTests();
      setSocketFactory(demoSocketFactory);
    });

    test("a refused drawing switched to the board dials no scene session", async () => {
      const { tab } = await refused();
      setMode(tab, "canvas");
      await settle();

      expect({ scene: dialled("scene"), held: tab.refusedUnwritten }).toEqual({ scene: 0, held: true });
    });

    test("on the board a fixed text is written by the classic save, and the session comes after it lands", async () => {
      const realWrite = api.write.bind(api);
      const { tab, target, write } = await refused();
      const gate = heldWrites(write, realWrite);
      setTabContent(tab, FIXED);
      setMode(tab, "canvas");
      await settle();
      const pending = {
        held: tab.refusedUnwritten,
        placeholder: target.querySelector(".refused-placeholder") !== null,
        body: target.querySelector(".refused-placeholder")?.textContent?.trim(),
        board: island.props !== null,
      };
      await autosaveFires(tab.id);
      const inFlight = dialled("scene");
      gate.land?.();
      await settle();

      expect({
        pending,
        inFlight,
        scene: dialled("scene"),
        disk: disk.get(PATH)?.content,
        placeholder: target.querySelector(".refused-placeholder") !== null,
        board: island.props !== null,
      }).toEqual({
        pending: {
          held: true,
          placeholder: true,
          body: `This drawing has not been saved. Use Source mode (${chordFor("app.editor.toggleMode")}) to review it.`,
          board: false,
        },
        inFlight: 0, scene: 1, disk: FIXED, placeholder: false, board: true,
      });
    });

    test("a refused text's write carries the tokens of its load, not a snapshot's", async () => {
      const { tab, write } = await refused();
      setMode(tab, "canvas");
      await settle();
      for (const socket of sessionSockets) {
        socket.open();
        socket.frame({ type: "snapshot", version: 9, elements: [], appState: {}, files: {}, dirty: false, mtime_ns: "99000000000", cursors: [] });
      }
      await settle();
      setMode(tab, "source");
      // Back in source mode a session lingers before it lets the tab go.
      await vi.waitFor(() => expect(tab.doc).toBeUndefined());
      setTabContent(tab, FIXED);
      await saveTab(tab);

      expect(write.mock.calls.map((call) => call.slice(2))).toEqual([[null, 1, null]]);
    });

    test("a fixed drawing held by a conflict says it has not been saved", async () => {
      const { tab, target, write } = await refused();
      write.mockRejectedValue(
        new ApiError(409, "file changed on disk since it was read", {
          error: "file changed on disk since it was read",
          code: "write_conflict",
          current_mtime: 5,
          current_mtime_ns: "5",
        }),
      );
      setTabContent(tab, FIXED);
      setMode(tab, "canvas");
      await saveTab(tab);
      await settle();

      try {
        expect({
          conflict: conflictDialog.open,
          held: tab.refusedUnwritten,
          reason: toolbarLine(target),
          body: target.querySelector(".refused-placeholder")?.textContent?.trim(),
          board: island.props !== null,
          disk: disk.get(PATH)?.content,
        }).toEqual({
          conflict: true,
          held: true,
          reason: "Not saved: the file changed before this save.",
          body: `This drawing has not been saved. Use Source mode (${chordFor("app.editor.toggleMode")}) to review it.`,
          board: false,
          disk: SAVED,
        });
      } finally {
        dismissConflict();
      }
    });

    test("a rename out of the check takes the line away and no document session until the write lands", async () => {
      const realWrite = api.write.bind(api);
      const { tab, target, write } = await refused();
      const gate = heldWrites(write, realWrite);
      rekeyTabsForRename(PATH, "notes/board.json");
      await settle();
      const renamed = { line: toolbarLine(target), doc: dialled("doc") };
      await autosaveFires(tab.id);
      const inFlight = dialled("doc");
      gate.land?.();
      await settle();

      expect({ renamed, inFlight, doc: dialled("doc"), disk: disk.get("notes/board.json")?.content }).toEqual({
        renamed: { line: undefined, doc: 0 }, inFlight: 0, doc: 1, disk: BROKEN,
      });
    });

    test("a text undone back to the file's clears both and takes its session again", async () => {
      const { tab } = await refused();
      setTabContent(tab, SAVED);
      setMode(tab, "canvas");
      await settle();

      expect({ reason: tab.saveError, held: tab.refusedUnwritten, scene: dialled("scene") }).toEqual({
        reason: null, held: false, scene: 1,
      });
    });

    test("a new reason while held dials nothing and releases nothing", async () => {
      const { tab } = await refused();
      const first = tab.saveError;
      const releases = island.releases;
      setTabContent(tab, '{"type":"excalidraw",,"elements":[]}');
      await saveTab(tab);
      await settle();

      expect({
        moved: tab.saveError !== first && typeof tab.saveError === "string",
        releases: island.releases - releases,
        scene: dialled("scene"),
        doc: dialled("doc"),
      }).toEqual({ moved: true, releases: 0, scene: 0, doc: 0 });
    });
  });
});

describe("same-page recovery owners", () => {
  async function siblings(mountClean = true) {
    localStorage.setItem("chan.docsync", "0");
    const first = fileTab({ id: "recovery-owner" });
    const second = fileTab({ id: "recovery-sibling" });
    layout.nodes = { [PANE]: { kind: "leaf", id: PANE, tabs: [first, second], activeTabId: first.id } };
    layout.rootId = PANE;
    layout.activePaneId = PANE;
    const [dirty, clean] = (layout.nodes[PANE] as LeafNode).tabs as FileTab[];
    const owner = await render(dirty!);
    const sibling = mountClean ? await render(clean!) : null;
    return { dirty: dirty!, clean: clean!, owner, sibling };
  }

  async function remove(component: Record<string, unknown>): Promise<void> {
    mounted.splice(mounted.indexOf(component), 1);
    await unmount(component);
    await tick();
  }

  function edit(tab: FileTab, content: string): void {
    flushSync(() => { tab.content = content; });
  }

  test("a clean mount preserves a dirty sibling's queued recovery write", async () => {
    const { dirty, clean } = await siblings(false);
    edit(dirty, "unsaved owner");
    await render(clean);
    flushPendingBufferWrites();
    expect(readEditorBuffer(dirty.path)?.content).toBe("unsaved owner");
  });

  test("a clean peer update preserves a dirty sibling's stored recovery entry", async () => {
    const { dirty, clean } = await siblings();
    edit(dirty, "unsaved owner");
    flushPendingBufferWrites();
    expect(readEditorBuffer(dirty.path)?.content).toBe("unsaved owner");
    flushSync(() => { clean.content = clean.saved = "peer saved text"; });
    expect(readEditorBuffer(dirty.path)?.content).toBe("unsaved owner");
  });

  test("a sibling save leaves the other dirty tab's entry and cancels only its own queued write", async () => {
    const { dirty, clean } = await siblings();
    edit(dirty, "unsaved owner");
    flushPendingBufferWrites();
    edit(clean, "sibling saved text");
    await saveTab(clean);
    await settle(2);
    expect(clean.saved).toBe("sibling saved text");
    expect(dirty.content).toBe("unsaved owner");
    flushPendingBufferWrites();
    expect(readEditorBuffer(dirty.path)?.content).toBe("unsaved owner");
  });

  test("closing a clean sibling does not cancel the dirty tab's pending write", async () => {
    const { dirty, sibling } = await siblings();
    edit(dirty, "survives sibling close");
    await remove(sibling!.component);
    flushPendingBufferWrites();
    expect(readEditorBuffer(dirty.path)?.content).toBe("survives sibling close");
  });

  test("swapping a clean sibling to another path does not cancel the old path's writer", async () => {
    const { dirty, clean } = await siblings();
    edit(dirty, "survives sibling swap");
    flushSync(() => { clean.path = "notes/another.md"; });
    flushPendingBufferWrites();
    expect(readEditorBuffer(dirty.path)?.content).toBe("survives sibling swap");
    expect(readEditorBuffer(clean.path)).toBeNull();
  });

  test("a queued write outlives another dirty owner closing and clears when its last owner saves", async () => {
    const { dirty, clean, owner } = await siblings();
    edit(dirty, "first owner's text");
    flushPendingBufferWrites();
    edit(clean, "last writer's text");
    await remove(owner.component);
    flushPendingBufferWrites();
    expect(readEditorBuffer(clean.path)?.content).toBe("last writer's text");
    flushSync(() => { clean.saved = clean.content; });
    expect(readEditorBuffer(clean.path)).toBeNull();
  });

  test("one owner becoming clean cannot clear the other and the last clean transition clears", async () => {
    const { dirty, clean } = await siblings();
    edit(clean, "other unsaved text");
    edit(dirty, "latest unsaved text");
    flushPendingBufferWrites();
    flushSync(() => { clean.saved = clean.content; });
    expect(readEditorBuffer(dirty.path)?.content).toBe("latest unsaved text");
    flushSync(() => { dirty.saved = dirty.content; });
    expect(readEditorBuffer(dirty.path)).toBeNull();
  });

  test.each(["choice", "unresolved-save"] as const)("a %s hold registers even when the editor equals its saved text", async (hold) => {
    const { dirty, clean } = await siblings();
    flushSync(() => {
      if (hold === "choice") dirty.doc = { state: "attached", peers: 0, firstAttachChoice: true };
      else dirty.unresolvedLiveSave = true;
    });
    flushPendingBufferWrites();
    expect(readEditorBuffer(dirty.path)?.content, "the held tab has a recovery entry").toBe(DOC);
    flushSync(() => { clean.content = clean.saved = "peer saved text"; });
    expect(readEditorBuffer(dirty.path)?.content, "the clean sibling cannot clear the hold").toBe(DOC);
    flushSync(() => { dirty.doc = undefined; dirty.unresolvedLiveSave = false; });
    expect(readEditorBuffer(dirty.path), "the last hold ended clean").toBeNull();
  });
  test.each(["clean", "close", "path change"])("the newest remaining owner supplies its latest text after a %s", async leaving => {
    const { dirty, clean, sibling } = await siblings();
    const leaf = layout.nodes[PANE] as LeafNode;
    leaf.tabs.push(fileTab({ id: "third-owner" }));
    const third = leaf.tabs.at(-1) as FileTab;
    const lastOwner = await render(third);
    edit(dirty, "older first text");
    edit(clean, "second text");
    edit(dirty, "updated first text");
    edit(third, "last writer text");
    flushPendingBufferWrites();
    expect(readEditorBuffer(dirty.path)?.content).toBe("last writer text");
    if (leaving === "clean") flushSync(() => { third.saved = third.content; });
    else if (leaving === "close") await remove(lastOwner.component);
    else flushSync(() => { third.path = "notes/moved.md"; });
    flushPendingBufferWrites();
    expect(readEditorBuffer(dirty.path)?.content).toBe("updated first text");
    // Leaving an older owner must still preserve the newest remaining text.
    await remove(sibling!.component);
    flushPendingBufferWrites();
    expect(readEditorBuffer(dirty.path)?.content).toBe("updated first text");
  });

  const NO_COPY = "No recovery copy is available.";
  const entry = (path: string) => readEditorBuffer(path)?.content ?? null;
  const hold = (tab: FileTab) => {
    tab.doc = { state: "attached", peers: 0, firstAttachChoice: true, choiceReason: "unconfirmed" };
  };

  test("a held tab, then the other tab of the file is unsaved long enough to write the entry and becomes clean: the held text becomes the stored copy", async () => {
    const { dirty: a, clean: b, owner } = await siblings();
    vi.useFakeTimers();
    try {
      flushSync(() => { a.content = "held text"; hold(a); });
      await tick();
      await vi.advanceTimersByTimeAsync(600);
      const atHold = { entry: entry(a.path), warned: owner.target.textContent!.includes(NO_COPY) };
      flushSync(() => { b.content = "typed in the other pane"; });
      await tick();
      await vi.advanceTimersByTimeAsync(600);
      const bothUnsaved = entry(a.path);
      flushSync(() => { b.saved = b.content; });
      await tick();
      await vi.advanceTimersByTimeAsync(3000);
      const end = { entry: entry(a.path), warned: owner.target.textContent!.includes(NO_COPY), held: a.doc?.firstAttachChoice === true, text: a.content };
      const covered = end.entry === "held text" || end.warned;
      expect({ atHold, bothUnsaved, end, covered }).toEqual({ atHold: { entry: "held text", warned: false }, bothUnsaved: "typed in the other pane",
        end: { entry: "held text", warned: false, held: true, text: "held text" }, covered: true });
    } finally { vi.useRealTimers(); }
  });

  test("two unsaved tabs of a file, the one that typed last closes inside the debounce: the other tab's text is still to be stored", async () => {
    const { dirty: a, clean: b, sibling } = await siblings();
    flushSync(() => { a.content = "first unsaved text"; });
    flushSync(() => { b.content = "second unsaved text"; });
    await remove(sibling!.component);
    const flushed = flushPendingBufferWrites();
    expect({ flushed, entry: entry(a.path), unsaved: a.content !== a.saved }).toEqual({ flushed: 1, entry: "first unsaved text", unsaved: true });
  });

  test("two unsaved tabs of a file, the one that typed last is saved inside the debounce: the other tab's text is still to be stored", async () => {
    const { dirty: a, clean: b } = await siblings();
    flushSync(() => { a.content = "first unsaved text"; });
    flushSync(() => { b.content = "second text"; });
    flushSync(() => { b.saved = b.content; });
    const flushed = flushPendingBufferWrites();
    expect({ flushed, entry: entry(a.path), unsaved: a.content !== a.saved }).toEqual({ flushed: 1, entry: "first unsaved text", unsaved: true });
  });

  test("an unsaved tab whose path changes: the owner leaves the old path and joins the new one", async () => {
    const { dirty: a, clean: b } = await siblings();
    flushSync(() => { a.content = "unsaved before the rename"; });
    flushPendingBufferWrites();
    const before = entry("notes/plan.md");
    flushSync(() => { a.path = "notes/renamed.md"; });
    flushPendingBufferWrites();
    const renamed = { old: entry("notes/plan.md"), now: entry("notes/renamed.md") };
    flushSync(() => { b.content = b.saved = "the clean tab of the old path moves"; });
    const cleanMoved = { old: entry("notes/plan.md"), now: entry("notes/renamed.md") };
    flushSync(() => { a.saved = a.content; });
    const saved = { old: entry("notes/plan.md"), now: entry("notes/renamed.md") };
    expect({ before, renamed, cleanMoved, saved }).toEqual({ before: "unsaved before the rename",
      renamed: { old: "unsaved before the rename", now: "unsaved before the rename" },
      cleanMoved: { old: null, now: "unsaved before the rename" }, saved: { old: null, now: null } });
  });

  test("a held tab and an unsaved tab of the file; the held one takes the server text: the stored copy is the unsaved tab's", async () => {
    const { dirty: a, clean: b } = await siblings();
    vi.useFakeTimers();
    try {
      flushSync(() => { b.content = "unsaved in the other pane"; });
      await tick(); await vi.advanceTimersByTimeAsync(600);
      flushSync(() => { a.content = "held text"; hold(a); });
      await tick(); await vi.advanceTimersByTimeAsync(600);
      const both = entry(a.path);
      flushSync(() => { a.content = "server"; a.saved = "server"; a.doc = { state: "attached", peers: 0, firstAttachChoice: false }; });
      await tick(); await vi.advanceTimersByTimeAsync(3000);
      expect({ both, end: entry(a.path), stillUnsaved: b.content !== b.saved }).toEqual({ both: "held text", end: "unsaved in the other pane", stillUnsaved: true });
    } finally { vi.useRealTimers(); }
  });

});


describe("document save notices", () => {
  beforeEach(() => { resetDocSyncForTests(); localStorage.setItem("chan.docsync", "0"); });

  test.each([false, true])("a held tab checks its exact recovery text, storage failure=%s", async fail => {
    const tab = seat(fileTab({ content: "base", saved: "base" }));
    const { target } = await render(tab);
    vi.useFakeTimers();
    try {
      if (fail) vi.spyOn(Storage.prototype, "setItem").mockImplementation(() => { throw new DOMException("full", "QuotaExceededError"); });
      flushSync(() => {
        tab.content = "local";
        tab.doc = { state: "attached", peers: 0, firstAttachChoice: true, choiceReason: "first_attach" };
      });
      await tick();
      expect(target.textContent).toContain("Your text differs from the server text. Automatic saving is paused.");
      expect(target.textContent).not.toContain("Save confirmation is missing.");
      expect(target.textContent).toContain("No recovery copy is available.");
      await vi.advanceTimersByTimeAsync(600);
      expect(readEditorBuffer(tab.path)?.content ?? null).toBe(fail ? null : "local");
      expect(target.textContent?.includes("No recovery copy is available.")).toBe(fail);
      flushSync(() => { tab.doc!.firstAttachChoice = false; });
      expect(target.textContent).not.toContain("No recovery copy is available.");
      expect(target.textContent).not.toContain("Your text differs from the server text.");
    } finally {
      vi.useRealTimers();
    }
  });

  test("a slow persistence effect clears both copy warnings after its write", async () => {
    const modal = document.createElement("div");
    document.body.append(modal);
    mounted.push(mount(ConflictModal, { target: modal }));
    const tab = seat(fileTab({ content: "base", saved: "base" }));
    const { target } = await render(tab);
    vi.useFakeTimers();
    try {
      const queueWrite = editorBuffer.queueBufferWrite;
      vi.spyOn(editorBuffer, "queueBufferWrite").mockImplementation((...args) => {
        // Model a busy render between the notice effect and persistence.
        vi.advanceTimersByTime(20);
        queueWrite(...args);
      });
      flushSync(() => {
        tab.content = "local";
        tab.doc = { state: "attached", peers: 0, firstAttachChoice: true, choiceReason: "first_attach" };
        showFirstAttachConflict(tab);
      });
      await tick();
      for (const surface of [target, modal]) expect(surface.textContent).toContain("No recovery copy is available.");
      await vi.advanceTimersByTimeAsync(600);
      expect(readEditorBuffer(tab.path)?.content).toBe("local");
      expect([target, modal].map(surface => surface.textContent?.includes("No recovery copy is available."))).toEqual([false, false]);
    } finally {
      dismissConflict();
      vi.useRealTimers();
    }
  });

  test("the silence banner and complete save sentence disappear with their state", async () => {
    const tab = seat(fileTab({ unresolvedLiveSave: true, saveError: "Save unconfirmed: reconnecting after the server did not answer.", doc: { state: "degraded", peers: 0, answerTimedOut: true } }));
    const { target } = await render(tab);
    expect(target.textContent).toContain("The server has not answered yet. Your text is still in this tab. Reconnecting...");
    expect(target.querySelector(".editor-toolbar .error")?.textContent).toBe("Save unconfirmed: reconnecting after the server did not answer.");
    tab.doc!.answerTimedOut = false; tab.unresolvedLiveSave = false; tab.saveError = null; await settle();
    expect(target.textContent).not.toContain("The server has not answered yet.");
    expect(target.querySelector(".editor-toolbar .error")).toBeNull();
  });
});

describe("the keyboard bar on a touch host", () => {
  const IPHONE_UA =
    "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Mobile/15E148";

  function keyboardBar(target: HTMLElement): HTMLElement | null {
    return target.querySelector<HTMLElement>(".mobile-editor-bar");
  }

  function hideKey(target: HTMLElement): HTMLButtonElement {
    return keyboardBar(target)!.querySelector<HTMLButtonElement>('button[aria-label="Hide keyboard"]')!;
  }

  // jsdom has no visual viewport; a fake one plays the soft keyboard, and
  // the app's shared watcher, which boot starts, watches it.
  let viewport: EventTarget & { height: number; offsetTop: number };
  let stopWatch: () => void;
  beforeEach(() => {
    viewport = Object.assign(new EventTarget(), { height: window.innerHeight, offsetTop: 0 });
    Object.defineProperty(window, "visualViewport", { configurable: true, value: viewport });
    stopWatch = startSoftKeyboardWatch(window);
  });
  afterEach(() => {
    stopWatch();
    Reflect.deleteProperty(window, "visualViewport");
  });

  /// The soft keyboard covers `px` of the visual viewport (0: down).
  async function keyboardCovers(px: number): Promise<void> {
    viewport.height = window.innerHeight - px;
    viewport.dispatchEvent(new Event("resize"));
    await settle(2);
  }

  /// A finger's tap on the text: the touch, the focus it gives, the click.
  async function touchText(target: HTMLElement): Promise<void> {
    const content = target.querySelector<HTMLElement>(".cm-content")!;
    const down = new Event("pointerdown", { bubbles: true, cancelable: true });
    Object.defineProperty(down, "pointerType", { value: "touch" });
    content.dispatchEvent(down);
    editorView(target).focus();
    content.dispatchEvent(new MouseEvent("click", { bubbles: true, cancelable: true }));
    await settle(2);
  }

  /// A tap on the text on a phone: the tap, and the keyboard it raises.
  async function tapText(target: HTMLElement): Promise<void> {
    await touchText(target);
    await keyboardCovers(336);
  }

  test("docks the style toolbar over the keyboard while the text has focus, by default", async () => {
    vi.spyOn(navigator, "userAgent", "get").mockReturnValue(IPHONE_UA);
    const tab = seat(fileTab({ styleToolbarOpen: null }));
    const { target } = await render(tab);
    const host = target.querySelector<HTMLElement>(".editor-host")!;
    expect(target.querySelector(".style-toolbar"), "nothing floats over the text").toBeNull();
    expect(host.style.getPropertyValue("--editor-top-pad")).toBe("0.5rem");
    editorView(target).focus();
    await settle(2);
    expect(keyboardBar(target), "focus the editor takes raises no keyboard").toBeNull();

    const statusPill = target.querySelector<HTMLElement>(".wiki-statusbar")!;
    expect(statusPill.parentElement!.classList.contains("aside")).toBe(false);

    await tapText(target);
    expect(statusPill.isConnected, "the status pill stays mounted").toBe(true);
    expect(statusPill.parentElement!.classList.contains("aside"), "and steps aside for the bar").toBe(true);
    const toolbar = keyboardBar(target)!.querySelector<HTMLElement>(".style-toolbar.docked")!;
    expect(toolbar.querySelector(".pill"), "no Aa pill to open it").toBeNull();
    const bold = toolbar.querySelector<HTMLButtonElement>('button[aria-label="bold"]')!;
    const press = new Event("pointerdown", { bubbles: true, cancelable: true });
    bold.dispatchEvent(press);
    expect(press.defaultPrevented, "a tap keeps the keyboard").toBe(true);
    expect(toolbar.querySelector(".fbtn.mode")?.textContent).toBe("</>");

    hideKey(target).click();
    await settle(2);
    expect(editorView(target).hasFocus).toBe(false);
    expect(keyboardBar(target)).toBeNull();
    expect(statusPill.parentElement!.classList.contains("aside")).toBe(false);
  });

  test("follows the keyboard, not the gesture that raised it", async () => {
    vi.spyOn(navigator, "userAgent", "get").mockReturnValue(IPHONE_UA);
    const tab = seat(fileTab({ styleToolbarOpen: null }));
    const { target } = await render(tab);

    // A long-press selection: focus and a keyboard, no click.
    editorView(target).focus();
    await keyboardCovers(336);
    expect(keyboardBar(target), "bar with the keyboard").not.toBeNull();

    // The keyboard goes down without a blur, as Android's Back does.
    await keyboardCovers(0);
    expect(editorView(target).hasFocus).toBe(true);
    expect(keyboardBar(target), "no bar without a keyboard").toBeNull();

    // A hardware keyboard on an iPad: only the shortcut bar covers the page.
    await keyboardCovers(55);
    expect(keyboardBar(target), "no bar for a hardware keyboard").toBeNull();
    await keyboardCovers(0);

    // A tap raises the keyboard; Back drops it, and the tap with it.
    await tapText(target);
    expect(keyboardBar(target), "bar after a tap").not.toBeNull();
    await keyboardCovers(0);
    expect(editorView(target).hasFocus).toBe(true);
    expect(keyboardBar(target), "no bar once Back drops the keyboard").toBeNull();
  });

  test("a tap raises the bar where no soft keyboard shows, until focus leaves the text", async () => {
    vi.spyOn(navigator, "userAgent", "get").mockReturnValue(IPHONE_UA);
    const tab = seat(fileTab({ styleToolbarOpen: null }));
    const { target } = await render(tab);

    // An iPad with a hardware keyboard: a tap and only the shortcut bar.
    await touchText(target);
    await keyboardCovers(55);
    expect(keyboardBar(target), "the tap shows the bar and its toolbar").not.toBeNull();
    expect(keyboardBar(target)!.querySelector(".style-toolbar.docked")).not.toBeNull();

    const prompt = document.body.appendChild(document.createElement("input"));
    try {
      prompt.focus();
      await settle(2);
      expect(keyboardBar(target), "gone with the text's focus").toBeNull();
      editorView(target).focus();
      await settle(2);
      expect(keyboardBar(target), "focus back without a tap raises nothing").toBeNull();
    } finally {
      prompt.remove();
    }
  });

  test("looks at focus again when the keyboard changes, for a focused node removed unannounced", async () => {
    vi.spyOn(navigator, "userAgent", "get").mockReturnValue(IPHONE_UA);
    const tab = seat(fileTab({ styleToolbarOpen: null }));
    const { target } = await render(tab);
    editorView(target).focus();
    await settle(2);

    // Focus leaves the text with no focusout reaching the tab, as when the
    // focused node is removed; a keyboard then comes up for something else.
    const swallow = (e: Event): void => e.stopPropagation();
    window.addEventListener("focusout", swallow, true);
    const prompt = document.body.appendChild(document.createElement("input"));
    try {
      prompt.focus();
      window.removeEventListener("focusout", swallow, true);
      await keyboardCovers(336);
      expect(keyboardBar(target), "no bar for another element's keyboard").toBeNull();
    } finally {
      window.removeEventListener("focusout", swallow, true);
      prompt.remove();
    }
  });

  test("comes back when focus returns to the text from a prompt, and stays while the bar has focus", async () => {
    vi.spyOn(navigator, "userAgent", "get").mockReturnValue(IPHONE_UA);
    const tab = seat(fileTab({ styleToolbarOpen: null }));
    const { target } = await render(tab);
    await tapText(target);
    expect(keyboardBar(target)).not.toBeNull();

    // Focus in the bar keeps it, even while a picker replaces the keyboard.
    hideKey(target).focus();
    await keyboardCovers(0);
    expect(keyboardBar(target), "the bar keeps itself while it has focus").not.toBeNull();

    // A prompt outside the editor takes focus, then gives it back.
    const prompt = document.body.appendChild(document.createElement("input"));
    try {
      prompt.focus();
      await settle(2);
      expect(keyboardBar(target), "no bar while the prompt has focus").toBeNull();
      editorView(target).focus();
      await keyboardCovers(336);
      expect(keyboardBar(target), "the bar is back with the text's focus").not.toBeNull();
    } finally {
      prompt.remove();
    }
  });

  test("keeps only the hide key when the style toolbar is turned off", async () => {
    vi.spyOn(navigator, "userAgent", "get").mockReturnValue(IPHONE_UA);
    const tab = seat(fileTab({ styleToolbarOpen: false }));
    const { target } = await render(tab);
    await tapText(target);

    expect(keyboardBar(target)!.querySelector(".style-toolbar")).toBeNull();
    expect(hideKey(target)).not.toBeNull();
  });

  test("docks only the mode switch in source mode", async () => {
    vi.spyOn(navigator, "userAgent", "get").mockReturnValue(IPHONE_UA);
    const tab = seat(fileTab({ mode: "source", styleToolbarOpen: null }));
    const { target } = await render(tab);
    await tapText(target);

    const toolbar = keyboardBar(target)!.querySelector<HTMLElement>(".style-toolbar.docked")!;
    expect(toolbar.querySelector(".fbtn-row")).toBeNull();
    expect(toolbar.querySelector(".fbtn.mode")?.textContent).toBe("¶");
  });

  test("is not drawn on a desktop, where a shown toolbar floats", async () => {
    const tab = seat(fileTab({ styleToolbarOpen: true }));
    const { target } = await render(tab);
    await tapText(target);

    expect(keyboardBar(target)).toBeNull();
    expect(target.querySelector(".style-toolbar.floating")).not.toBeNull();
  });
});
