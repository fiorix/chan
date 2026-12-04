// @vitest-environment jsdom
//
// The window tab bar: the tree button draws the window's pane layout with
// the active pane filled and badges a program status the bar does not show,
// and toggles the pane tree; the bar offers its slot for the active pane's
// strip, keeps its insets clear for the window controls, centres its row on
// them, and on the desktop marks its empty stretches as the window's drag
// space. Where the desktop asks for it the right inset holds the window's
// minimize, maximize or restore, and close buttons, which drive the window
// and never drag it. While the window's Computers launcher covers the page,
// the band shows neither the tree button nor the strip, and where the
// desktop lists menus (Windows, whose frameless window wears no menubar) it
// draws them at its left, each popping up the desktop's menu under it, with
// the window's title after them. A tmux pane has no strip, so while one is
// active the bar marks the window with a tmux badge at its right end,
// display only, and names no pane, since the window's title names the
// window. The bar shows the window's
// title, display only: after the tree button while the window has no tabs,
// and at the bar's end, left of the strip's actions, once it has one.

import { flushSync, mount, tick, unmount } from "svelte";
import { afterEach, describe, expect, test, vi } from "vitest";

const tree = vi.hoisted(() => ({ status: null as "working" | "done" | "blocked" | "error" | null }));

vi.mock("../state/paneTree.svelte", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../state/paneTree.svelte")>()),
  hiddenTabStatus: () => tree.status,
}));
vi.mock("../api/libraryCommand", () => ({ loadScopedLibrarySnapshot: vi.fn() }));

import Pane from "./Pane.svelte";
import WindowTabBar from "./WindowTabBar.svelte";
import { expectWords, wordsOf } from "../__tests__/menuWords";
import { resetHostVocabularyForTests } from "../api/nativeVocabulary";
import { preferences } from "../__tests__/standalone";
import { demoWorkspaceInfo } from "../demo/data";
import { LAUNCHER_SHOWN_ATTR } from "../state/keyboardOwner.svelte";
import {
  closePaneTree,
  PANE_TREE_ANCHOR_ATTR,
  paneTree,
  openPaneTree,
} from "../state/paneTree.svelte";
import {
  applyTerminalRoster,
  cancelPaneMode,
  enterPaneMode,
  layout,
  paneModeMoveFocus,
  paneModeSplit,
  setActivePane,
  type LeafNode,
} from "../state/tabs.svelte";
import {
  NO_TITLEBAR_CHROME,
  WINDOW_TAB_BAR_MIN_HEIGHT,
  WINDOW_TITLE_READ_RETRIES,
  WINDOW_TITLE_READ_RETRY_MS,
  WINDOW_TITLE_REFERENCE_TAB_PX,
  WINDOW_TITLE_RESERVE_PX,
  WINDOW_TITLE_ROLL,
  WINDOW_TITLE_SLIDE_MS,
  windowTabBar,
} from "../state/windowTabBar.svelte";
import {
  applyWindowLabel,
  initWindowTitle,
  loadWindowTitle,
  windowName,
  __resetWindowTitle,
} from "../state/windowTitle.svelte";
import { workspace } from "../state/workspace.svelte";
import { privacy } from "@chan/web-shared/privacy";
import { loadScopedLibrarySnapshot, type ScopedLibrarySnapshot } from "../api/libraryCommand";
import { sessionWindowId } from "../api/client";
import { ui } from "../state/store.svelte";
import { resetLayout, terminalTab } from "../__tests__/tabs";

type W = Window & typeof globalThis & { __TAURI_INTERNALS__?: unknown };
type Animated = { animate?: unknown };
type MediaWindow = { matchMedia?: unknown };

let component: Record<string, unknown> | null = null;
let extraComponent: Record<string, unknown> | null = null;

afterEach(async () => {
  if (extraComponent) await unmount(extraComponent);
  extraComponent = null;
  if (component) await unmount(component);
  component = null;
  tree.status = null;
  closePaneTree();
  windowTabBar.on = false;
  windowTabBar.chrome = NO_TITLEBAR_CHROME;
  windowTabBar.height = WINDOW_TAB_BAR_MIN_HEIGHT;
  windowTabBar.slot = null;
  windowTabBar.titleSlot = null;
  windowTabBar.title = "";
  windowTabBar.available = false;
  workspace.info = null;
  privacy.enabled = false;
  ui.ws = "connecting";
  vi.useRealTimers();
  __resetWindowTitle();
  vi.mocked(loadScopedLibrarySnapshot).mockReset();
  delete (HTMLElement.prototype as Animated).animate;
  delete (window as MediaWindow).matchMedia;
  delete (window as W).__TAURI_INTERNALS__;
  Reflect.deleteProperty(globalThis, "ResizeObserver");
  Reflect.deleteProperty(navigator, "platform");
  Reflect.deleteProperty(navigator, "maxTouchPoints");
  document.documentElement.removeAttribute(LAUNCHER_SHOWN_ATTR);
  document.body.innerHTML = "";
  cancelPaneMode();
  applyTerminalRoster([]);
  resetLayout();
  vi.restoreAllMocks();
});

async function renderBar(props: { restored?: boolean } = {}): Promise<HTMLElement> {
  const target = document.createElement("div");
  document.body.append(target);
  component = mount(WindowTabBar, { target, props }) as Record<string, unknown>;
  await tick();
  const bar = target.querySelector<HTMLElement>(".window-tab-bar");
  if (!bar) throw new Error("no bar");
  return bar;
}

function threePanes(): void {
  layout.nodes = {
    root: { kind: "split", id: "root", direction: "row", ratio: 0.5, a: "left", b: "stack" },
    stack: { kind: "split", id: "stack", direction: "column", ratio: 0.5, a: "top", b: "bottom" },
    left: { kind: "leaf", id: "left", tabs: [], activeTabId: null },
    top: { kind: "leaf", id: "top", tabs: [], activeTabId: null },
    bottom: { kind: "leaf", id: "bottom", tabs: [], activeTabId: null },
  };
  layout.rootId = "root";
  layout.activePaneId = "left";
}

function minis(bar: HTMLElement): SVGRectElement[] {
  return [...bar.querySelectorAll<SVGRectElement>(".tree-button rect")];
}

describe("the tree button", () => {
  test("draws one tile per pane, laid out as the panes are, with the active one filled", async () => {
    threePanes();
    const bar = await renderBar();
    const tiles = minis(bar);
    expect(tiles.map((t) => t.dataset.paneId).sort()).toEqual(["bottom", "left", "top"]);
    const at = (id: string) => tiles.find((t) => t.dataset.paneId === id)!;
    expect(Number(at("left").getAttribute("x"))).toBeLessThan(Number(at("top").getAttribute("x")));
    expect(Number(at("top").getAttribute("y"))).toBeLessThan(Number(at("bottom").getAttribute("y")));
    expect(tiles.filter((t) => t.classList.contains("active")).map((t) => t.dataset.paneId)).toEqual(["left"]);

    setActivePane("bottom");
    await tick();
    expect(minis(bar).filter((t) => t.classList.contains("active")).map((t) => t.dataset.paneId)).toEqual(["bottom"]);
  });

  test("toggles the pane tree, which hangs under it", async () => {
    const bar = await renderBar();
    const button = bar.querySelector<HTMLButtonElement>(".tree-button")!;
    expect(button.hasAttribute(PANE_TREE_ANCHOR_ATTR)).toBe(true);
    expect(button.getAttribute("aria-expanded")).toBe("false");
    button.click();
    await tick();
    expect(paneTree.open).toBe(true);
    expect(button.getAttribute("aria-expanded")).toBe("true");
    button.click();
    await tick();
    expect(paneTree.open).toBe(false);
  });

  test("is named by its command, with the command's chord in its tooltip", async () => {
    const bar = await renderBar();
    const button = bar.querySelector<HTMLButtonElement>(".tree-button")!;
    expectWords([button.getAttribute("aria-label")!], [{ command: "app.pane.tree" }]);
    expect(button.title).toBe("Show panes and tabs (Ctrl+Shift+A)");
  });

  test("badges a program status on a tab the bar does not show", async () => {
    let bar = await renderBar();
    expect(bar.querySelector(".badge")).toBeNull();
    if (component) await unmount(component);
    document.body.innerHTML = "";

    tree.status = "blocked";
    bar = await renderBar();
    expect(bar.querySelector(".badge")?.getAttribute("data-status")).toBe("blocked");
    expect(bar.querySelector(".tree-button")?.getAttribute("aria-label")).toBe(
      "Show panes and tabs: a tab out of view is blocked",
    );
  });
});

describe("under the Computers launcher", () => {
  /// The desktop's mark lands as a mutation, which the bar reads after it.
  async function marked(on: boolean): Promise<void> {
    if (on) document.documentElement.setAttribute(LAUNCHER_SHOWN_ATTR, "");
    else document.documentElement.removeAttribute(LAUNCHER_SHOWN_ATTR);
    await new Promise((resolve) => setTimeout(resolve, 0));
    await tick();
  }

  test("a window whose controls the bar draws shows its title at the left, clear of the controls, only while covered", async () => {
    windowTabBar.chrome = { ...NO_TITLEBAR_CHROME, active: true, insetRight: 138, drawControls: true };
    windowTabBar.title = "Work Window 2";
    const bar = await renderBar();
    expect(bar.querySelector(".window-title"), "no title over the tabs").toBeNull();

    await marked(true);
    const title = bar.querySelector<HTMLElement>(".window-title");
    expect(title?.textContent?.trim()).toBe("Work Window 2");
    expect(bar.querySelector<HTMLElement>(".covered-band")?.style.right).toBe("146px");
    expect(title?.hasAttribute("data-tauri-drag-region")).toBe(false);
    expect(bar.querySelector(".window-menu"), "a desktop that lists no menus").toBeNull();

    windowTabBar.title = "Work Window 2 [deploy]";
    await tick();
    expect(bar.querySelector(".window-title")?.textContent?.trim(), "a rename shows").toBe("Work Window 2 [deploy]");

    await marked(false);
    expect(bar.querySelector(".window-title")).toBeNull();
  });

  test("the covered title is the bar's own, so privacy mode masks it before the desktop's mask arrives", async () => {
    vi.mocked(loadScopedLibrarySnapshot).mockResolvedValue({
      library_id: "local",
      workspaces: [],
      windows: [{
        window_id: sessionWindowId(), kind: "workspace", ordinal: 2,
        label: "deploy", title: "", control: false, tmux: false, workspace_path: "/work",
        connected: true, hidden: false, launch_path: "/",
      }],
    });
    windowTabBar.chrome = { ...NO_TITLEBAR_CHROME, active: true, insetRight: 138, drawControls: true };
    windowTabBar.title = "\u2191\uFE0E geekom / work Window 2 [deploy]";
    const bar = await renderBar();
    await marked(true);
    const covered = (): string | undefined => bar.querySelector(".window-title")?.textContent?.trim();
    expect(covered()).toBe("\u2191\uFE0E geekom / work Window 2 [deploy]");

    // The page hears privacy mode turn on while it still holds the full title.
    privacy.enabled = true;
    await tick();
    expect(covered() ?? "", "the full title is gone at once").not.toContain("geekom");
    await vi.waitFor(() => expect(covered()).toBe("Window 2"));
  });

  test("a window with native controls leaves its title to the desktop", async () => {
    windowTabBar.chrome = { ...NO_TITLEBAR_CHROME, active: true, insetLeft: 78, controlsCenterY: 14 };
    windowTabBar.title = "Work Window 2";
    const bar = await renderBar();
    await marked(true);
    expect(bar.querySelector(".window-title")).toBeNull();
  });

  describe("the menus a window without a menubar draws", () => {
    const MENUS = [
      { id: "chan-file-submenu", label: "File" },
      { id: "chan-edit-submenu", label: "Edit" },
      { id: "chan-view-submenu", label: "View" },
    ];
    /// What a Windows desktop reports in the mode.
    const WINDOWS_CHROME = { ...NO_TITLEBAR_CHROME, active: true, insetRight: 138, drawControls: true, menus: MENUS };

    const invokes: Array<{ cmd: string; args?: unknown }> = [];
    let settle: Array<(error?: Error) => void> = [];

    /// A chan-desktop webview whose popups stay up until the test settles
    /// them, as the desktop answers only once the menu has closed.
    function asDesktop(): void {
      invokes.length = 0;
      settle = [];
      Object.defineProperty(window, "__TAURI_INTERNALS__", {
        configurable: true,
        value: {
          invoke: (cmd: string, args?: unknown) => {
            invokes.push({ cmd, args });
            return new Promise((resolve, reject) => {
              settle.push((error) => (error ? reject(error) : resolve(null)));
            });
          },
        },
      });
    }

    function menuButtons(bar: HTMLElement): HTMLButtonElement[] {
      return [...bar.querySelectorAll<HTMLButtonElement>(".window-menu")];
    }

    function press(target: Element, button = 0): MouseEvent {
      const event = new MouseEvent("mousedown", { bubbles: true, cancelable: true, button, detail: 1 });
      target.dispatchEvent(event);
      return event;
    }

    /// Place `button` in the page as the bar would lay it out.
    function at(button: HTMLElement, left: number, bottom: number): void {
      vi.spyOn(button, "getBoundingClientRect").mockReturnValue(
        new DOMRect(left, bottom - 28, 40, 28),
      );
    }

    test("are drawn only while covered, in the desktop's order and words", async () => {
      windowTabBar.chrome = WINDOWS_CHROME;
      const bar = await renderBar();
      expect(menuButtons(bar), "the tabs own the band").toEqual([]);

      await marked(true);
      expect(menuButtons(bar).map((b) => b.textContent?.trim())).toEqual(["File", "Edit", "View"]);
      expect(menuButtons(bar).map((b) => b.dataset.menu)).toEqual(MENUS.map((m) => m.id));
      for (const button of menuButtons(bar)) {
        expect(button.tabIndex, "the launcher holds the keyboard").toBe(-1);
        expect(button.getAttribute("aria-haspopup")).toBe("menu");
        expect(button.getAttribute("aria-expanded")).toBe("false");
      }

      windowTabBar.chrome = { ...WINDOWS_CHROME, menus: [{ id: "chan-edit-submenu", label: "Bearbeiten" }] };
      flushSync();
      expect(menuButtons(bar).map((b) => b.textContent?.trim()), "the labels are the desktop's").toEqual([
        "Bearbeiten",
      ]);

      windowTabBar.chrome = { ...WINDOWS_CHROME, menus: [] };
      flushSync();
      expect(menuButtons(bar), "a window wearing a menubar lists none").toEqual([]);

      windowTabBar.chrome = WINDOWS_CHROME;
      await marked(false);
      expect(menuButtons(bar)).toEqual([]);
    });

    test("come before the window's title, all clear of the window controls", async () => {
      windowTabBar.chrome = WINDOWS_CHROME;
      windowTabBar.title = "Work Window 2";
      const bar = await renderBar();
      await marked(true);
      const band = bar.querySelector<HTMLElement>(".covered-band")!;
      expect(band.style.right).toBe("146px");
      const title = band.querySelector<HTMLElement>(".window-title")!;
      expect(title.textContent?.trim()).toBe("Work Window 2");
      for (const button of menuButtons(bar)) {
        expect(button.compareDocumentPosition(title) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
      }
      expect(band.querySelector(".window-controls"), "the controls are not in the band").toBeNull();
    });

    test("a press pops the desktop's menu up under its button, held pressed until the menu closes", async () => {
      asDesktop();
      windowTabBar.chrome = WINDOWS_CHROME;
      const bar = await renderBar();
      await marked(true);
      const [file, edit] = menuButtons(bar);
      at(edit!, 52, 34);
      at(file!, 10, 34);

      press(edit!);
      await vi.waitFor(() => expect(invokes).toHaveLength(1));
      expect(invokes[0]).toEqual({ cmd: "titlebar_menu_popup", args: { menu: "chan-edit-submenu", x: 52, y: 34 } });
      flushSync();
      expect(edit!.classList.contains("open")).toBe(true);
      expect(edit!.getAttribute("aria-expanded")).toBe("true");

      press(file!);
      await tick();
      expect(invokes, "one menu at a time").toHaveLength(1);

      settle[0]!();
      await vi.waitFor(() => expect(edit!.classList.contains("open")).toBe(false));
      expect(edit!.getAttribute("aria-expanded")).toBe("false");

      press(file!);
      await vi.waitFor(() => expect(invokes).toHaveLength(2));
      expect(invokes[1]).toEqual({ cmd: "titlebar_menu_popup", args: { menu: "chan-file-submenu", x: 10, y: 34 } });
    });

    test("a refused popup is logged and lets the button go", async () => {
      asDesktop();
      const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
      windowTabBar.chrome = WINDOWS_CHROME;
      const bar = await renderBar();
      await marked(true);
      const view = menuButtons(bar)[2]!;
      press(view);
      await vi.waitFor(() => expect(settle).toHaveLength(1));
      settle[0]!(new Error("Command titlebar_menu_popup not allowed by ACL"));
      await vi.waitFor(() => expect(warn).toHaveBeenCalledTimes(1));
      expect(String(warn.mock.calls[0]?.[1])).toContain("not allowed by ACL");
      await vi.waitFor(() => expect(view.classList.contains("open")).toBe(false));
    });

    test("never drag the window, keep the focus, and open on the primary button only", async () => {
      asDesktop();
      windowTabBar.chrome = WINDOWS_CHROME;
      windowTabBar.title = "Work Window 2";
      const bar = await renderBar();
      await marked(true);
      expect(bar.getAttribute("data-tauri-drag-region"), "the band still drags").toBe("");
      const band = bar.querySelector<HTMLElement>(".covered-band")!;
      expect(band.hasAttribute("data-tauri-drag-region")).toBe(false);
      expect(band.querySelector("[data-tauri-drag-region]")).toBeNull();

      const seen: string[] = [];
      const record = (e: Event) => seen.push(e.type);
      bar.addEventListener("mousedown", record);
      document.addEventListener("mousedown", record);
      try {
        for (const button of menuButtons(bar)) {
          expect(press(button, 2).defaultPrevented, "the press keeps the focus where it is").toBe(true);
        }
      } finally {
        bar.removeEventListener("mousedown", record);
        document.removeEventListener("mousedown", record);
      }
      expect(seen, "neither the bar nor the document's drag handler hears it").toEqual([]);
      await tick();
      expect(invokes, "a secondary press opens nothing").toEqual([]);
    });
  });

  test("hides the tree button and the strip in place, closes the tree, and shows them again after", async () => {
    const bar = await renderBar();
    const button = bar.querySelector<HTMLElement>(".tree-button")!;
    const slot = bar.querySelector<HTMLElement>(".slot")!;
    openPaneTree();
    await tick();
    expect(paneTree.open).toBe(true);

    await marked(true);
    expect(button.classList.contains("covered")).toBe(true);
    expect(slot.classList.contains("covered")).toBe(true);
    expect(paneTree.open, "an open tree closes").toBe(false);
    expect(windowTabBar.slot, "the strip keeps its slot").toBe(slot);

    await marked(false);
    expect(button.classList.contains("covered")).toBe(false);
    expect(slot.classList.contains("covered")).toBe(false);
  });

  test("a bar mounted under a shown launcher starts hidden", async () => {
    document.documentElement.setAttribute(LAUNCHER_SHOWN_ATTR, "");
    const bar = await renderBar();
    expect(bar.querySelector(".tree-button")?.classList.contains("covered")).toBe(true);
    expect(bar.querySelector(".slot")?.classList.contains("covered")).toBe(true);
  });
});

describe("the bar", () => {
  test("offers its slot while mounted", async () => {
    const bar = await renderBar();
    expect(windowTabBar.slot).toBe(bar.querySelector(".slot"));
    if (component) await unmount(component);
    component = null;
    expect(windowTabBar.slot).toBeNull();
  });

  test("keeps its insets clear and centres its row on the window controls", async () => {
    windowTabBar.chrome = { ...NO_TITLEBAR_CHROME, active: true, insetLeft: 78, controlsCenterY: 16 };
    windowTabBar.height = 34;
    const bar = await renderBar();
    const [left, right] = [...bar.querySelectorAll<HTMLElement>(".inset")];
    expect(left?.style.width).toBe("78px");
    expect(right?.style.width).toBe("0px");
    expect(bar.style.height).toBe("34px");
    expect(bar.style.paddingBottom, "the 32px row above the pad centres on y=16").toBe("2px");

    windowTabBar.chrome = { ...NO_TITLEBAR_CHROME, fullscreen: true };
    await tick();
    expect(left?.style.width).toBe("0px");
    expect(bar.style.paddingBottom).toBe("0px");
  });

  test("on the desktop its empty stretches drag the window and its button does not", async () => {
    Object.defineProperty(window, "__TAURI_INTERNALS__", { configurable: true, value: { invoke: async () => null } });
    const bar = await renderBar();
    expect(bar.getAttribute("data-tauri-drag-region")).toBe("");
    for (const part of bar.querySelectorAll(".inset, .slot")) {
      expect(part.getAttribute("data-tauri-drag-region")).toBe("");
    }
    expect(bar.querySelector(".tree-button")?.hasAttribute("data-tauri-drag-region")).toBe(false);
  });

  test("in a browser nothing is marked for dragging", async () => {
    const bar = await renderBar();
    expect(bar.querySelector("[data-tauri-drag-region]")).toBeNull();
    expect(bar.hasAttribute("data-tauri-drag-region")).toBe(false);
  });
});

describe("the window controls", () => {
  /// What a Windows desktop reports in the mode.
  const WINDOWS_CHROME = { ...NO_TITLEBAR_CHROME, active: true, insetRight: 138, drawControls: true };

  const invokes: Array<{ cmd: string; args?: unknown }> = [];

  /// A chan-desktop webview whose `titlebar_window_control` answers `answer`.
  function asDesktop(answer: () => unknown = () => null): void {
    invokes.length = 0;
    Object.defineProperty(window, "__TAURI_INTERNALS__", {
      configurable: true,
      value: {
        invoke: async (cmd: string, args?: unknown) => {
          invokes.push({ cmd, args });
          return answer();
        },
      },
    });
  }

  /// The window controls' layer, which the bar draws after itself.
  function layer(): HTMLElement | null {
    return document.querySelector<HTMLElement>(".window-controls");
  }

  function controls(): HTMLButtonElement[] {
    return [...document.querySelectorAll<HTMLButtonElement>(".window-control")];
  }

  test("are drawn only when the desktop asks for them, and the right inset stays an empty spacer otherwise", async () => {
    windowTabBar.chrome = { ...NO_TITLEBAR_CHROME, active: true, insetLeft: 78, controlsCenterY: 14 };
    const bar = await renderBar();
    expect(controls(), "macOS draws its own").toEqual([]);
    const right = [...bar.querySelectorAll<HTMLElement>(".inset")].at(-1)!;
    expect(right.children).toHaveLength(0);

    windowTabBar.chrome = WINDOWS_CHROME;
    flushSync();
    expect(controls()).toHaveLength(3);

    windowTabBar.chrome = { ...WINDOWS_CHROME, insetRight: 0, drawControls: false, fullscreen: true };
    flushSync();
    expect(controls(), "fullscreen draws none").toEqual([]);
    expect([...bar.querySelectorAll<HTMLElement>(".inset")].at(-1)?.style.width).toBe("0px");
  });

  test("fill the right inset as three equal buttons: minimize, maximize, close", async () => {
    windowTabBar.chrome = WINDOWS_CHROME;
    await renderBar();
    const inset = layer()!;
    expect(inset.style.width).toBe("138px");
    expect([...inset.children]).toEqual(controls());
    expect(controls().map((b) => b.dataset.action)).toEqual(["minimize", "toggleMaximize", "close"]);
    expect(controls().map((b) => b.getAttribute("aria-label"))).toEqual(["Minimize", "Maximize", "Close"]);
    expect(controls().map((b) => b.title)).toEqual(["Minimize", "Maximize", "Close"]);
    for (const button of controls()) {
      expect(button.style.width, "each takes an equal share").toBe("46px");
      expect(button.querySelector("svg"), "an inline glyph").not.toBeNull();
      expect(button.tabIndex, "out of the tab order").toBe(-1);
    }
  });

  test("sit in a layer of their own above every overlay, the bar keeping their room clear", async () => {
    asDesktop();
    windowTabBar.chrome = WINDOWS_CHROME;
    const bar = await renderBar();
    expect(bar.getAttribute("data-tauri-drag-region"), "the bar drags the window").toBe("");
    const controlsLayer = layer()!;
    expect(bar.contains(controlsLayer), "outside the bar's stacking context").toBe(false);
    // The highest full-window overlays, the missing-token and preflight pages,
    // stack at 40000.
    expect(Number(controlsLayer.style.zIndex)).toBeGreaterThan(40000);
    expect(controlsLayer.style.width).toBe("138px");
    expect(controlsLayer.style.height, "the bar's full height").toBe(`${windowTabBar.height}px`);
    const room = bar.lastElementChild as HTMLElement;
    expect(room.classList.contains("inset"), "the bar ends in the controls' room").toBe(true);
    expect(room.style.width).toBe("138px");
    expect(room.children).toHaveLength(0);
    expect(room.hasAttribute("data-tauri-drag-region"), "nothing under the controls drags").toBe(false);

    windowTabBar.chrome = { ...WINDOWS_CHROME, insetRight: 0, drawControls: false, fullscreen: true };
    flushSync();
    expect(layer(), "no controls, no layer").toBeNull();
  });

  test("the middle button maximizes or restores as the window is", async () => {
    windowTabBar.chrome = WINDOWS_CHROME;
    await renderBar();
    const middle = () => controls()[1]!;
    expect(middle().getAttribute("aria-label")).toBe("Maximize");
    expect(middle().title).toBe("Maximize");
    expect(middle().querySelector("svg")?.getAttribute("data-glyph")).toBe("maximize");

    windowTabBar.chrome = { ...WINDOWS_CHROME, maximized: true };
    flushSync();
    expect(middle().getAttribute("aria-label")).toBe("Restore");
    expect(middle().title).toBe("Restore");
    expect(middle().querySelector("svg")?.getAttribute("data-glyph")).toBe("restore");
  });

  test("each button asks the desktop for its own action", async () => {
    asDesktop();
    windowTabBar.chrome = WINDOWS_CHROME;
    await renderBar();
    for (const button of controls()) button.click();
    await vi.waitFor(() => expect(invokes).toHaveLength(3));
    expect(invokes).toEqual([
      { cmd: "titlebar_window_control", args: { action: "minimize" } },
      { cmd: "titlebar_window_control", args: { action: "toggleMaximize" } },
      { cmd: "titlebar_window_control", args: { action: "close" } },
    ]);
  });

  test("a refused action is logged, not thrown", async () => {
    asDesktop(() => {
      throw new Error("Command titlebar_window_control not allowed by ACL");
    });
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    windowTabBar.chrome = WINDOWS_CHROME;
    await renderBar();
    controls()[2]!.click();
    await vi.waitFor(() => expect(warn).toHaveBeenCalledTimes(1));
    expect(String(warn.mock.calls[0]?.[1])).toContain("not allowed by ACL");
  });

  test("never drag the window: no drag attribute, and a press goes no further than the button", async () => {
    asDesktop();
    windowTabBar.chrome = WINDOWS_CHROME;
    const bar = await renderBar();
    expect(bar.getAttribute("data-tauri-drag-region"), "the bar still drags").toBe("");
    const inset = layer()!;
    expect(inset.hasAttribute("data-tauri-drag-region")).toBe(false);
    expect(inset.querySelector("[data-tauri-drag-region]")).toBeNull();

    const seen: string[] = [];
    const record = (e: Event) => seen.push(e.type);
    bar.addEventListener("mousedown", record);
    document.addEventListener("mousedown", record);
    try {
      for (const button of controls()) {
        const press = new MouseEvent("mousedown", { bubbles: true, cancelable: true, button: 0, detail: 1 });
        button.querySelector("svg")!.dispatchEvent(press);
        expect(press.defaultPrevented, "the press keeps the focus where it is").toBe(true);
      }
    } finally {
      bar.removeEventListener("mousedown", record);
      document.removeEventListener("mousedown", record);
    }
    expect(seen, "neither the bar nor the document's drag handler hears it").toEqual([]);
  });
});

describe("the window's title", () => {
  const LOCAL = "\u2193\uFE0E local / chan Window 1 [my own title]";
  const REMOTE = "\u2191\uFE0E geekom / chan Window 1 [label]";

  function titleBox(): HTMLElement {
    const box = document.querySelector<HTMLElement>(".bar-title");
    if (!box) throw new Error("no title");
    return box;
  }

  function shown(): string | null {
    const box = titleBox();
    return box.hidden ? null : (box.textContent?.trim() ?? "");
  }

  /// What a strip in the bar offers the title: a place between its dead zone
  /// and its actions (Pane.svelte renders the real one).
  function stripWithTitleSlot(host: Element): HTMLElement {
    const strip = document.createElement("div");
    strip.innerHTML = '<div class="dead-zone"></div><div class="place"></div><div class="actions"></div>';
    host.append(strip);
    const place = strip.querySelector<HTMLElement>(".place")!;
    windowTabBar.titleSlot = place;
    return place;
  }

  function ownSnapshot(): ScopedLibrarySnapshot {
    return {
      library_id: "local",
      workspaces: [],
      windows: [{
        window_id: sessionWindowId(), kind: "terminal", ordinal: 2,
        label: "deploy shell", title: "Unrelated terminal title",
        control: false, tmux: false, workspace_path: null,
        connected: true, hidden: false, launch_path: "/terminal/",
      }],
    };
  }

  test("with no tab in the window it sits after the tree button, whole as a tooltip", async () => {
    windowTabBar.title = LOCAL;
    const bar = await renderBar();
    const box = titleBox();
    expect(box.parentElement).toBe(bar);
    expect(box.previousElementSibling).toBe(bar.querySelector(".tree-button"));
    expect(box.dataset.place).toBe("start");
    expect(shown()).toBe(LOCAL);
    expect(box.getAttribute("title")).toBe(LOCAL);
    expect(bar.querySelector(".slot")?.classList.contains("beside-title"), "the strip keeps its actions' room").toBe(true);

    windowTabBar.title = REMOTE;
    await tick();
    expect(shown(), "a retitle shows").toBe(REMOTE);
    expect(box.getAttribute("title")).toBe(REMOTE);
  });

  test("the first tab sends it to the bar's end, left of the strip's actions, and the last one closing brings it back", async () => {
    windowTabBar.title = LOCAL;
    const bar = await renderBar();
    const place = stripWithTitleSlot(bar.querySelector(".slot")!);
    await tick();
    expect(titleBox().parentElement, "no tabs yet").toBe(bar);

    resetLayout([terminalTab()]);
    await tick();
    const box = titleBox();
    expect(box.parentElement).toBe(place);
    expect(box.dataset.place).toBe("end");
    expect(place.previousElementSibling?.className).toBe("dead-zone");
    expect(place.nextElementSibling?.className).toBe("actions");
    expect(shown()).toBe(LOCAL);
    expect(bar.querySelector(".slot")?.classList.contains("beside-title")).toBe(false);

    resetLayout([]);
    await tick();
    expect(box.parentElement).toBe(bar);
    expect(box.previousElementSibling).toBe(bar.querySelector(".tree-button"));
    expect(box.dataset.place).toBe("start");
  });

  test("a tab on a side the pane does not show counts as a tab", async () => {
    windowTabBar.title = LOCAL;
    resetLayout([], { bTabs: [terminalTab({ id: "b1" })], bActiveTabId: "b1" });
    await renderBar();
    expect(titleBox().dataset.place).toBe("end");
  });

  test("with tabs and no strip in the bar to take it, it sits at the bar's own end", async () => {
    windowTabBar.title = LOCAL;
    resetLayout([terminalTab()]);
    const bar = await renderBar();
    const box = titleBox();
    expect(box.parentElement?.classList.contains("title-end")).toBe(true);
    expect(box.parentElement?.previousElementSibling).toBe(bar.querySelector(".slot"));
  });

  test("slides from one place to the other, and cuts under reduced motion", async () => {
    const animate = vi.fn();
    (HTMLElement.prototype as Animated).animate = animate;
    windowTabBar.title = LOCAL;
    const bar = await renderBar();
    stripWithTitleSlot(bar.querySelector(".slot")!);
    await tick();
    const box = titleBox();
    // jsdom lays nothing out: the title is 40 px in at the start and 600 px
    // in at the end.
    box.getBoundingClientRect = () =>
      ({ left: box.parentElement === bar ? 40 : 600, width: 120 }) as DOMRect;

    resetLayout([terminalTab()]);
    await tick();
    expect(animate).toHaveBeenCalledTimes(1);
    expect(animate.mock.calls[0]![0]).toEqual([{ transform: "translateX(-560px)" }, { transform: "translateX(0)" }]);
    expect(animate.mock.calls[0]![1]).toMatchObject({ duration: WINDOW_TITLE_SLIDE_MS });

    resetLayout([]);
    await tick();
    expect(animate).toHaveBeenCalledTimes(2);
    expect(animate.mock.calls[1]![0]).toEqual([{ transform: "translateX(560px)" }, { transform: "translateX(0)" }]);

    (window as MediaWindow).matchMedia = (query: string) => ({ matches: query.includes("reduce") });
    resetLayout([terminalTab()]);
    await tick();
    expect(box.dataset.place).toBe("end");
    expect(animate, "reduced motion cuts").toHaveBeenCalledTimes(2);
  });

  test("tabs the boot's layout restore brings cut the title to the end, and a tab opened after it slides", async () => {
    const animate = vi.fn();
    (HTMLElement.prototype as Animated).animate = animate;
    windowTabBar.title = LOCAL;
    const target = document.createElement("div");
    document.body.append(target);
    // The prop follows a reactive flag, as the app's own boot flag is; the
    // bar itself reads nothing of the flag borrowed here.
    windowTabBar.available = false;
    const props = {
      get restored() {
        return windowTabBar.available;
      },
    };
    component = mount(WindowTabBar, { target, props }) as Record<string, unknown>;
    await tick();
    const bar = target.querySelector<HTMLElement>(".window-tab-bar")!;
    stripWithTitleSlot(bar.querySelector(".slot")!);
    await tick();
    const box = titleBox();
    box.getBoundingClientRect = () =>
      ({ left: box.parentElement === bar ? 40 : 600, width: 120 }) as DOMRect;

    // The restore lays out the window's tabs, then the boot says so.
    resetLayout([terminalTab()]);
    await tick();
    expect(box.dataset.place).toBe("end");
    windowTabBar.available = true;
    await tick();
    expect(animate, "the restored tabs are not a first tab opening").not.toHaveBeenCalled();

    resetLayout([]);
    await tick();
    resetLayout([terminalTab()]);
    await tick();
    expect(animate, "closing the last tab and opening a first one slide").toHaveBeenCalledTimes(2);
  });

  test("a strip changing under a title that stays at the end does not slide it", async () => {
    const animate = vi.fn();
    (HTMLElement.prototype as Animated).animate = animate;
    windowTabBar.title = LOCAL;
    resetLayout([terminalTab()]);
    const bar = await renderBar();
    const box = titleBox();
    box.getBoundingClientRect = () =>
      ({ left: box.parentElement?.classList.contains("title-end") ? 700 : 600, width: 120 }) as DOMRect;
    const place = stripWithTitleSlot(bar.querySelector(".slot")!);
    await tick();
    expect(box.parentElement).toBe(place);
    expect(animate).not.toHaveBeenCalled();
  });

  test("keeps two reference tabs for it at the end, and marks its place for the layout", async () => {
    expect(WINDOW_TITLE_RESERVE_PX).toBe(2 * WINDOW_TITLE_REFERENCE_TAB_PX + 2);
    windowTabBar.title = LOCAL;
    resetLayout([terminalTab()]);
    const bar = await renderBar();
    expect(bar.style.getPropertyValue("--window-title-reserve")).toBe(`${WINDOW_TITLE_RESERVE_PX}px`);
    expect(titleBox().dataset.place).toBe("end");
  });

  test("a title wider than its room is marked to roll by the width it runs past, and one that fits is not", async () => {
    windowTabBar.title = LOCAL;
    await renderBar();
    const box = titleBox();
    const text = box.querySelector<HTMLElement>(".bar-title-text")!;
    expect(box.dataset.roll).toBe(WINDOW_TITLE_ROLL);
    expect(box.hasAttribute("data-overflow"), "jsdom measures nothing: it fits").toBe(false);
    expect(box.style.getPropertyValue("--window-title-natural"), "and no width is known yet").toBe("");
    expect(box.style.padding).toBe("0px 8px");

    // jsdom lays nothing out: the text is 429.4 px wide in a 250 px box.
    let textWidth = 429.4;
    let boxWidth = 250;
    const run = text.firstElementChild as HTMLElement;
    run.getBoundingClientRect = () => ({ width: textWidth }) as DOMRect;
    Object.defineProperty(text, "clientWidth", { configurable: true, get: () => boxWidth });
    Object.defineProperty(text, "scrollWidth", { configurable: true, get: () => Math.max(boxWidth, Math.round(textWidth)) });
    windowTabBar.title = `${LOCAL} and then some`;
    await tick();
    expect(box.hasAttribute("data-overflow")).toBe(true);
    expect(box.style.getPropertyValue("--window-title-roll-distance")).toBe("-180px");
    // The width that shows the text whole: the text, rounded up, and the
    // box's 8 px padding at each end.
    expect(box.style.getPropertyValue("--window-title-natural")).toBe("446px");
    expect(box.style.getPropertyValue("--window-title-roll-duration")).toMatch(/^\d+(\.\d+)?s$/);
    expect(box.getAttribute("title"), "the whole title stays a tooltip").toBe(`${LOCAL} and then some`);

    // A retitle to a short name while the box is still as wide as the long
    // one left it: the floor comes down to the short text.
    textWidth = 60;
    windowTabBar.title = "Window 1";
    await tick();
    expect(box.hasAttribute("data-overflow")).toBe(false);
    expect(box.style.getPropertyValue("--window-title-natural"), "a short title's floor is its own width").toBe("76px");
    expect(box.style.getPropertyValue("--window-title-roll-distance")).toBe("0px");
  });

  test("its own width is the text's, whatever the width of the box around it", async () => {
    windowTabBar.title = LOCAL;
    resetLayout([terminalTab()]);
    await renderBar();
    const box = titleBox();
    const text = box.querySelector<HTMLElement>(".bar-title-text")!;
    const run = text.firstElementChild as HTMLElement;
    // A browser's scroll width is never less than the box, so a box wider
    // than its text reports its own width there.
    let boxWidth = 400;
    run.getBoundingClientRect = () => ({ width: 164.2 }) as DOMRect;
    Object.defineProperty(text, "clientWidth", { configurable: true, get: () => boxWidth });
    Object.defineProperty(text, "scrollWidth", { configurable: true, get: () => boxWidth });
    windowTabBar.title = "\u2193\uFE0E local Terminal Window 1";
    await tick();
    expect(box.style.getPropertyValue("--window-title-natural")).toBe("181px");
    expect(box.hasAttribute("data-overflow")).toBe(false);

    // The box changes width under the same text: the floor stays the text's.
    for (boxWidth of [234, 250, 181, 600]) {
      windowTabBar.title = `\u2193\uFE0E local Terminal Window 1 [${boxWidth}]`;
      await tick();
      expect(box.style.getPropertyValue("--window-title-natural"), `in a ${boxWidth} px box`).toBe("181px");
    }
  });

  test("privacy mode shows the generated name alone, and the full title once it is off", async () => {
    vi.mocked(loadScopedLibrarySnapshot).mockResolvedValue(ownSnapshot());
    windowTabBar.title = "\u2191\uFE0E geekom Terminal Window 2 [deploy shell]";
    await renderBar();
    expect(shown()).toBe("\u2191\uFE0E geekom Terminal Window 2 [deploy shell]");
    expect(loadScopedLibrarySnapshot, "the desktop's title needs no read").not.toHaveBeenCalled();

    // The page still holds the full title when it hears privacy mode turn on.
    privacy.enabled = true;
    await vi.waitFor(() => expect(shown()).toBe("Terminal Window 2"));
    expect(titleBox().getAttribute("title")).toBe("Terminal Window 2");
    // The desktop masks every window's title while privacy mode is on.
    windowTabBar.title = "Chan (privacy mode)";
    await tick();
    expect(shown()).toBe("Terminal Window 2");
    applyWindowLabel("private.example");
    await tick();
    expect(shown()).toBe("Terminal Window 2");
    // Turning it off retitles every window before the setting is announced.
    windowTabBar.title = "\u2191\uFE0E geekom Terminal Window 2 [private.example]";
    await tick();
    expect(shown()).toBe("Terminal Window 2");
    privacy.enabled = false;
    await tick();
    expect(shown()).toBe("\u2191\uFE0E geekom Terminal Window 2 [private.example]");
  });

  test("a window no title has reached is named as Computers names it, read at a pane tree open and again after a failed read", async () => {
    vi.mocked(loadScopedLibrarySnapshot).mockRejectedValueOnce(new Error("offline"));
    vi.mocked(loadScopedLibrarySnapshot).mockResolvedValue(ownSnapshot());
    windowTabBar.available = true;
    const bar = await renderBar();
    expect(shown(), "nothing to show yet").toBeNull();
    expect(bar.querySelector(".slot")?.classList.contains("beside-title")).toBe(false);
    expect(loadScopedLibrarySnapshot).not.toHaveBeenCalled();

    openPaneTree();
    await vi.waitFor(() => expect(loadScopedLibrarySnapshot).toHaveBeenCalledTimes(1));
    await tick();
    expect(shown()).toBeNull();
    closePaneTree();
    await tick();
    openPaneTree();
    await vi.waitFor(() => expect(shown()).toBe("Terminal Window 2 [deploy shell]"));

    applyWindowLabel("release checks");
    await tick();
    expect(shown(), "a rename shows").toBe("Terminal Window 2 [release checks]");
  });

  test("a window booted in privacy mode reads its name again until the read succeeds", async () => {
    vi.useFakeTimers();
    // The window has no live presence yet, so the first reads are refused.
    vi.mocked(loadScopedLibrarySnapshot)
      .mockRejectedValueOnce(new Error("no presence"))
      .mockRejectedValueOnce(new Error("no presence"))
      .mockResolvedValue(ownSnapshot());
    privacy.enabled = true;
    windowTabBar.title = "Chan (privacy mode)";
    await renderBar();
    await vi.advanceTimersByTimeAsync(0);
    expect(loadScopedLibrarySnapshot).toHaveBeenCalledTimes(1);
    expect(shown()).toBeNull();

    await vi.advanceTimersByTimeAsync(WINDOW_TITLE_READ_RETRY_MS);
    expect(loadScopedLibrarySnapshot).toHaveBeenCalledTimes(2);
    expect(shown()).toBeNull();
    await vi.advanceTimersByTimeAsync(WINDOW_TITLE_READ_RETRY_MS);
    expect(loadScopedLibrarySnapshot).toHaveBeenCalledTimes(3);
    expect(shown()).toBe("Terminal Window 2");

    await vi.advanceTimersByTimeAsync(WINDOW_TITLE_READ_RETRY_MS * 3);
    expect(loadScopedLibrarySnapshot, "a named window reads no more").toHaveBeenCalledTimes(3);
  });

  test("the retries are bounded, and the window's socket opening reads again at once", async () => {
    vi.useFakeTimers();
    vi.mocked(loadScopedLibrarySnapshot).mockRejectedValue(new Error("no presence"));
    privacy.enabled = true;
    await renderBar();
    await vi.advanceTimersByTimeAsync(WINDOW_TITLE_READ_RETRY_MS * (WINDOW_TITLE_READ_RETRIES + 5));
    expect(loadScopedLibrarySnapshot).toHaveBeenCalledTimes(1 + WINDOW_TITLE_READ_RETRIES);
    expect(shown()).toBeNull();

    vi.mocked(loadScopedLibrarySnapshot).mockResolvedValue(ownSnapshot());
    ui.ws = "open";
    await vi.advanceTimersByTimeAsync(0);
    expect(loadScopedLibrarySnapshot).toHaveBeenCalledTimes(2 + WINDOW_TITLE_READ_RETRIES);
    expect(shown()).toBe("Terminal Window 2");
  });

  test("a browser's bar, which no title reaches, shows the name its boot read", async () => {
    vi.mocked(loadScopedLibrarySnapshot).mockResolvedValue(ownSnapshot());
    await loadWindowTitle();
    await renderBar();
    expect(shown()).toBe("Terminal Window 2 [deploy shell]");
  });

  test("is display only, and on the desktop a press on the box, its text or the run inside drags the window", async () => {
    Object.defineProperty(window, "__TAURI_INTERNALS__", { configurable: true, value: { invoke: async () => null } });
    windowTabBar.title = LOCAL;
    await renderBar();
    const box = titleBox();
    const text = box.querySelector<HTMLElement>(".bar-title-text")!;
    const run = text.firstElementChild as HTMLElement;
    for (const part of [box, text, run]) {
      expect(part.getAttribute("data-tauri-drag-region"), part.className).toBe("");
      expect(part.closest("button, [role], [tabindex]"), "nothing to press or focus").toBeNull();
      part.click();
    }
    expect(run.querySelector("*"), "a press lands on the run itself").toBeNull();
    expect(text.children, "the text holds the run alone").toHaveLength(1);
    await tick();
    expect(paneTree.open, "a press opens nothing").toBe(false);
  });

  test("hides with the tree button while the Computers launcher covers the window", async () => {
    windowTabBar.title = LOCAL;
    await renderBar();
    expect(titleBox().classList.contains("covered")).toBe(false);
    document.documentElement.setAttribute(LAUNCHER_SHOWN_ATTR, "");
    await new Promise((resolve) => setTimeout(resolve, 0));
    await tick();
    expect(titleBox().classList.contains("covered")).toBe(true);
  });

  test("leaves with the bar from wherever it sits", async () => {
    windowTabBar.title = LOCAL;
    resetLayout([terminalTab()]);
    await renderBar();
    // A place outside the bar, as a pane's strip is once the bar has gone.
    const place = stripWithTitleSlot(document.body);
    await tick();
    expect(titleBox().parentElement).toBe(place);
    if (component) await unmount(component);
    component = null;
    expect(document.querySelector(".bar-title")).toBeNull();
  });
});

describe("a tmux window", () => {
  /// Two tmux panes side by side, as the server's tmux_layout lays them
  /// out: each pane one terminal tab marked with its tmux pane and titled
  /// with its session's tab name. The left one is active.
  function tmuxPanes(left = "editor", right = "logs"): void {
    const tab = (id: string, title: string, session: string, pane: string) =>
      terminalTab({ id, title, terminalSessionId: session, tmuxPane: { connection: 1, pane } });
    layout.nodes = {
      root: { kind: "split", id: "root", direction: "row", ratio: 0.5, a: "left", b: "right" },
      left: { kind: "leaf", id: "left", tabs: [tab("t0", left, "s0", "%0")], activeTabId: "t0" },
      right: { kind: "leaf", id: "right", tabs: [tab("t1", right, "s1", "%1")], activeTabId: "t1" },
    };
    layout.rootId = "root";
    layout.activePaneId = "left";
  }

  /// The bar's parts in order, by their first class.
  function parts(bar: HTMLElement): string[] {
    return [...bar.children].map((part) => part.classList[0] ?? "");
  }

  /// The text the bar shows, in order, with the hidden title box left out.
  function shown(bar: HTMLElement): string[] {
    const texts: string[] = [];
    const walker = document.createTreeWalker(bar, NodeFilter.SHOW_TEXT);
    for (let node = walker.nextNode(); node; node = walker.nextNode()) {
      const text = node.textContent?.trim();
      if (text && !node.parentElement?.closest("[hidden]")) texts.push(text);
    }
    return texts;
  }

  // The title the owner's local tmux window wears, active pane running htop:
  // the caption is tmux's name for the window.
  const TITLE = "\u2193\uFE0E local Terminal Window 3 [htop]";

  test("shows the window's title at the bar's end and the badge after it, and names no pane", async () => {
    tmuxPanes("top", "htop");
    windowTabBar.title = TITLE;
    const bar = await renderBar();
    expect(shown(bar)).toEqual([TITLE, "tmux"]);
    expect(parts(bar)).toEqual(["inset", "tree-button", "slot", "title-end", "tmux-badge", "inset"]);
    const title = bar.querySelector<HTMLElement>(".bar-title")!;
    expect(title.dataset.place).toBe("end");
    expect(title.parentElement?.classList.contains("title-end")).toBe(true);
    expect(title.parentElement?.nextElementSibling?.classList.contains("tmux-badge")).toBe(true);
  });

  test("reads the same through a pane switch, a pane's new name, a pane with no active tab and a pane Hybrid Nav stages", async () => {
    tmuxPanes("top", "htop");
    windowTabBar.title = TITLE;
    const bar = await renderBar();

    setActivePane("right");
    await tick();
    expect(shown(bar), "another active pane").toEqual([TITLE, "tmux"]);

    // tmux names a pane through the roster.
    applyTerminalRoster([
      { id: "s1", tab_name: "bash", tmux_name: "bash", tab_group: "tmux", window_id: null, broadcast: false },
    ]);
    await tick();
    expect(shown(bar), "a pane tmux renamed").toEqual([TITLE, "tmux"]);

    const right = layout.nodes.right;
    if (right?.kind !== "leaf") throw new Error("fixture: the right pane is a leaf");
    right.activeTabId = null;
    await tick();
    expect(shown(bar), "a pane with no active tab").toEqual([TITLE, "tmux"]);
    right.activeTabId = "t1";

    enterPaneMode();
    paneModeMoveFocus("left");
    await tick();
    expect(shown(bar), "Hybrid Nav's staged focus").toEqual([TITLE, "tmux"]);
    paneModeSplit("column");
    await tick();
    expect(shown(bar), "a pane Hybrid Nav stages").toEqual([TITLE, "tmux"]);
  });

  test("follows a rename of the window, which reaches the bar as its title", async () => {
    tmuxPanes("top", "htop");
    windowTabBar.title = TITLE;
    const bar = await renderBar();
    // tmux renames the window after its new active pane's command, and the
    // desktop retitles the window.
    windowTabBar.title = "\u2193\uFE0E local Terminal Window 3 [top]";
    await tick();
    expect(shown(bar)).toEqual(["\u2193\uFE0E local Terminal Window 3 [top]", "tmux"]);
  });

  test("the badge says what it marks", async () => {
    tmuxPanes();
    const bar = await renderBar();
    expect(bar.querySelector(".tmux-badge")?.getAttribute("title")).toBe("tmux window");
  });

  test("the badge is display only, and on the desktop drags the window", async () => {
    Object.defineProperty(window, "__TAURI_INTERNALS__", { configurable: true, value: { invoke: async () => null } });
    tmuxPanes();
    const bar = await renderBar();
    const badge = bar.querySelector<HTMLElement>(".tmux-badge");
    if (!badge) throw new Error("no badge");
    expect(badge.getAttribute("data-tauri-drag-region")).toBe("");
    expect(badge.querySelector("*"), "a press lands on the badge itself").toBeNull();
    expect(badge.closest("button, [role], [tabindex]"), "nothing to press or focus").toBeNull();
    badge.click();
    await tick();
    expect(paneTree.open, "a press opens nothing").toBe(false);
    expect(layout.activePaneId).toBe("left");
  });

  test("hides with the tree button while the Computers launcher covers the window", async () => {
    tmuxPanes();
    const bar = await renderBar();
    document.documentElement.setAttribute(LAUNCHER_SHOWN_ATTR, "");
    await new Promise((resolve) => setTimeout(resolve, 0));
    await tick();
    expect(bar.querySelector(".tmux-badge")?.classList.contains("covered")).toBe(true);
  });

  test("a window without tmux has no badge", async () => {
    resetLayout([terminalTab({ id: "plain", title: "shell", terminalSessionId: "s9" })]);
    const bar = await renderBar();
    expect(bar.querySelector(".tmux-badge")).toBeNull();
    expect(parts(bar)).toEqual(["inset", "tree-button", "slot", "title-end", "inset"]);
  });
});

describe("a tmux window in the phone apps", () => {
  const IPHONE_UA =
    "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Mobile/15E148";
  const IPAD_DESKTOP_UA =
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Safari/605.1.15";
  const ANDROID_WEBVIEW_UA =
    "Mozilla/5.0 (Linux; Android 15; Pixel 8 Build/AP3A.241005.015; wv) AppleWebKit/537.36 (KHTML, like Gecko) Version/4.0 Chrome/131.0.6778.200 Mobile Safari/537.36";
  const LAUNCHER = { shortcut: "app.launcher.toggle" } as const;
  const RELOAD = { command: "app.window.reload" } as const;

  afterEach(() => {
    resetHostVocabularyForTests();
    ui.disconnectBlocking = false;
    ui.status = null;
    ui.statusKind = null;
  });

  /// Run as the phone app on this user agent; the invoke records the
  /// commands sent to the host.
  function onPhoneApp(
    ua: string,
    platform: string,
    invoke: (command: string) => Promise<unknown> = async () => null,
  ): ReturnType<typeof vi.fn> {
    const recorded = vi.fn(invoke);
    vi.spyOn(navigator, "userAgent", "get").mockReturnValue(ua);
    Object.defineProperty(navigator, "platform", { configurable: true, value: platform });
    Object.defineProperty(navigator, "maxTouchPoints", { configurable: true, value: 5 });
    Object.defineProperty(window, "__TAURI_INTERNALS__", { configurable: true, value: { invoke: recorded } });
    return recorded;
  }

  function tmuxPane(): void {
    resetLayout([terminalTab({ id: "t0", title: "top", terminalSessionId: "s0", tmuxPane: { connection: 1, pane: "%0" } })]);
  }

  function menuLabels(): string[] {
    return [...document.querySelectorAll(".hamburger-menu .menu-row-label")].map((label) => label.textContent!.trim());
  }

  function menuRow(label: string): HTMLButtonElement {
    const found = [...document.querySelectorAll<HTMLButtonElement>(".hamburger-menu button")].find(
      (button) => button.querySelector(".menu-row-label")?.textContent?.trim() === label,
    );
    if (!found) throw new Error(`no row ${label}`);
    return found;
  }

  async function openBadge(bar: HTMLElement): Promise<HTMLButtonElement> {
    const badge = bar.querySelector<HTMLButtonElement>("button.tmux-badge");
    if (!badge) throw new Error("the badge is not a button");
    badge.click();
    await tick();
    return badge;
  }

  test.each([
    ["iPhone", IPHONE_UA, "iPhone"],
    ["Android", ANDROID_WEBVIEW_UA, "Linux armv81"],
    ["iPad", IPAD_DESKTOP_UA, "MacIntel"],
  ])("on the %s app the badge opens Command launcher and Reload window, and closes again", async (_name, ua, platform) => {
    onPhoneApp(ua, platform);
    tmuxPane();
    const bar = await renderBar();
    const badge = await openBadge(bar);
    expectWords(menuLabels(), [LAUNCHER, RELOAD]);
    expect(badge.getAttribute("aria-expanded")).toBe("true");
    expect(badge.textContent).toBe("tmux");
    badge.click();
    await tick();
    expect(document.querySelector(".hamburger-menu")).toBeNull();
  });

  test("Command launcher asks the window's command bus for the launcher", async () => {
    onPhoneApp(IPHONE_UA, "iPhone");
    tmuxPane();
    const bar = await renderBar();
    const names: string[] = [];
    const listen = (event: Event) => names.push((event as CustomEvent<{ name: string }>).detail.name);
    window.addEventListener("chan:command", listen);
    try {
      await openBadge(bar);
      menuRow(wordsOf(LAUNCHER)).click();
      await tick();
      expect(names).toEqual(["app.launcher.toggle"]);
      expect(document.querySelector(".hamburger-menu")).toBeNull();
    } finally {
      window.removeEventListener("chan:command", listen);
    }
  });

  test("Reload window runs the phone's recovery, then the native reload", async () => {
    const invoke = onPhoneApp(IPHONE_UA, "iPhone", async (command) =>
      command === "native_vocabulary"
        ? { version: "test", build: "test", commands: ["native_vocabulary", "mobile_recover_connection", "reload_window"] }
        : undefined,
    );
    tmuxPane();
    const bar = await renderBar();
    await openBadge(bar);
    menuRow(wordsOf(RELOAD)).click();
    const sent = () => invoke.mock.calls.map(([command]) => command as string);
    await vi.waitFor(() => expect(sent()).toContain("reload_window"));
    expect(sent().indexOf("mobile_recover_connection")).toBeGreaterThan(-1);
    expect(sent().indexOf("mobile_recover_connection")).toBeLessThan(sent().indexOf("reload_window"));
    expect(document.querySelector(".hamburger-menu")).toBeNull();
  });

  test("the reconnecting cover closes an open menu", async () => {
    onPhoneApp(IPHONE_UA, "iPhone");
    tmuxPane();
    const bar = await renderBar();
    await openBadge(bar);
    expect(document.querySelector(".hamburger-menu")).not.toBeNull();
    ui.disconnectBlocking = true;
    await tick();
    expect(document.querySelector(".hamburger-menu")).toBeNull();
  });

  test("in a phone's browser the badge stays display only", async () => {
    vi.spyOn(navigator, "userAgent", "get").mockReturnValue(IPHONE_UA);
    tmuxPane();
    const bar = await renderBar();
    expect(bar.querySelector("button.tmux-badge")).toBeNull();
    expect(bar.querySelector("div.tmux-badge")?.textContent).toBe("tmux");
  });
});

describe("on mobile (iOS and Android) under Tauri", () => {
  const IPHONE_UA =
    "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Mobile/15E148";
  const IPAD_DESKTOP_UA =
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Safari/605.1.15";
  const ANDROID_WEBVIEW_UA =
    "Mozilla/5.0 (Linux; Android 15; Pixel 8 Build/AP3A.241005.015; wv) AppleWebKit/537.36 (KHTML, like Gecko) Version/4.0 Chrome/131.0.6778.200 Mobile Safari/537.36";
  const PIXEL_TABLET_UA =
    "Mozilla/5.0 (Linux; Android 15; Pixel Tablet) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.6778.200 Safari/537.36";
  const CHROMEBOOK_TOUCH_UA =
    "Mozilla/5.0 (X11; CrOS x86_64 14541.0.0) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

  function asMobileTauri(ua: string, platform: string, maxTouchPoints: number): void {
    vi.spyOn(navigator, "userAgent", "get").mockReturnValue(ua);
    Object.defineProperty(navigator, "platform", { configurable: true, value: platform });
    Object.defineProperty(navigator, "maxTouchPoints", {
      configurable: true,
      value: maxTouchPoints,
    });
    Object.defineProperty(window, "__TAURI_INTERNALS__", {
      configurable: true,
      value: { invoke: vi.fn(async () => null) },
    });
  }

  function ownSnapshot(): ScopedLibrarySnapshot {
    return {
      library_id: "local",
      workspaces: [],
      windows: [{
        window_id: sessionWindowId(),
        kind: "terminal",
        ordinal: 2,
        label: "deploy shell",
        title: "Unrelated terminal title",
        control: false,
        tmux: false,
        workspace_path: null,
        connected: true,
        hidden: false,
        launch_path: "/terminal/",
      }],
    };
  }

  test("initWindowTitle loads the window name on iOS and Android while keeping the static document title, and skips on touch Chromebook", async () => {
    for (const [ua, platform] of [
      [IPHONE_UA, "iPhone"],
      [IPAD_DESKTOP_UA, "MacIntel"],
      [ANDROID_WEBVIEW_UA, "Linux armv81"],
      [PIXEL_TABLET_UA, "Linux aarch64"],
    ] as const) {
      __resetWindowTitle();
      document.title = "Chan";
      asMobileTauri(ua, platform, 5);
      vi.mocked(loadScopedLibrarySnapshot).mockResolvedValue(ownSnapshot());

      await initWindowTitle();
      expect(windowName()).toBe("Terminal Window 2 [deploy shell]");
      expect(document.title).toBe("Chan");
    }

    __resetWindowTitle();
    vi.mocked(loadScopedLibrarySnapshot).mockClear();
    document.title = "Chan";
    asMobileTauri(CHROMEBOOK_TOUCH_UA, "Linux x86_64", 10);
    await initWindowTitle();
    expect(loadScopedLibrarySnapshot).not.toHaveBeenCalled();
    expect(windowName()).toBeNull();
    expect(document.title).toBe("Chan");
  });

  test.each([
    ["iPhone", IPHONE_UA, "iPhone"],
    ["Android WebView (; wv)", ANDROID_WEBVIEW_UA, "Linux armv81"],
  ] as const)(
    "loads and renders the window title, omits drag regions, and hosts a lone tab strip on %s even with auto-hide on",
    async (_label, ua, platform) => {
      globalThis.ResizeObserver = class {
        observe() {}
        unobserve() {}
        disconnect() {}
      } as unknown as typeof ResizeObserver;
      asMobileTauri(ua, platform, 5);
      vi.mocked(loadScopedLibrarySnapshot).mockResolvedValue(ownSnapshot());
      workspace.info = demoWorkspaceInfo(
        { metadata: { workspaceRoot: "/ws", label: "ws", generatedAt: 1, fileCount: 0, textCount: 0 }, files: [] },
        preferences({ pane_strip_auto_hide: true }),
      );
      resetLayout([terminalTab({ id: "lone", title: "shell" })]);
      windowTabBar.on = true;
      windowTabBar.available = false;

      const bar = await renderBar();
      expect(bar.hasAttribute("data-tauri-drag-region")).toBe(false);
      expect(bar.querySelector("[data-tauri-drag-region]")).toBeNull();
      await vi.waitFor(() =>
        expect(bar.querySelector(".bar-title")?.textContent?.trim()).toBe("Terminal Window 2 [deploy shell]"),
      );
      expect(bar.querySelector<HTMLElement>(".bar-title")?.hidden).toBe(false);
      expect(bar.querySelector("[data-tauri-drag-region]")).toBeNull();

      const paneNode = layout.nodes[layout.activePaneId];
      if (paneNode?.kind !== "leaf") throw new Error("expected active leaf pane");
      const paneTarget = document.createElement("div");
      document.body.append(paneTarget);
      extraComponent = mount(Pane, {
        target: paneTarget,
        props: { pane: paneNode as LeafNode },
      }) as Record<string, unknown>;
      await tick();

      const strip = bar.querySelector<HTMLElement>(".slot > .tabs");
      expect(strip, "the active pane's strip is hosted in the bar").not.toBeNull();
      expect(strip?.classList.contains("in-bar")).toBe(true);
      expect(strip?.classList.contains("auto-hidden")).toBe(false);
      expect(
        [...(strip?.querySelectorAll(".tab .path") ?? [])].map((el) => el.textContent),
      ).toEqual(["shell"]);
      expect(strip?.querySelector(".side-toggle")).not.toBeNull();
      expect(strip?.querySelector(".actions .hamburger, .actions button")).not.toBeNull();
      expect(strip?.querySelector(".bar-title")?.textContent?.trim()).toBe(
        "Terminal Window 2 [deploy shell]",
      );
      expect(paneTarget.querySelector(".pane-card-face > .tabs"), "not drawn in place").toBeNull();
    },
  );

  test("keeps drag regions on a desktop Linux touch Chromebook under Tauri", async () => {
    asMobileTauri(CHROMEBOOK_TOUCH_UA, "Linux x86_64", 10);
    windowTabBar.on = true;
    windowTabBar.available = false;
    const bar = await renderBar();
    expect(bar.getAttribute("data-tauri-drag-region")).toBe("");
  });

  test("retries loading the window title in plain top bar mode when cold boot precedes live presence", async () => {
    vi.useFakeTimers();
    asMobileTauri(IPAD_DESKTOP_UA, "MacIntel", 5);
    vi.mocked(loadScopedLibrarySnapshot)
      .mockRejectedValueOnce(new Error("no live presence"))
      .mockResolvedValue(ownSnapshot());
    windowTabBar.on = true;
    windowTabBar.available = false;

    const bar = await renderBar();
    await vi.advanceTimersByTimeAsync(0);
    expect(loadScopedLibrarySnapshot).toHaveBeenCalledTimes(1);
    expect(bar.querySelector<HTMLElement>(".bar-title")?.hidden).toBe(true);

    await vi.advanceTimersByTimeAsync(WINDOW_TITLE_READ_RETRY_MS);
    expect(loadScopedLibrarySnapshot).toHaveBeenCalledTimes(2);
    expect(bar.querySelector<HTMLElement>(".bar-title")?.hidden).toBe(false);
    expect(bar.querySelector(".bar-title")?.textContent?.trim()).toBe(
      "Terminal Window 2 [deploy shell]",
    );
    expect(bar.hasAttribute("data-tauri-drag-region")).toBe(false);
    expect(bar.querySelector("[data-tauri-drag-region]")).toBeNull();
  });
});
