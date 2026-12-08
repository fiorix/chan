// @vitest-environment jsdom
//
// The Dashboard tab. It opens on its pane's visible side and is labelled
// Dashboard; the indexing pill opens one on the Search slide with rotation
// off. A session saves its slide, its switched-off slides and a paused
// rotation, each only when it differs from the default, and a restore moves
// off a switched-off slide. Its right-click menu, also reached from the tab
// title, switches each slide on or off (never the last one) through the
// options of the launcher's Shown slides, then offers Reload window, the tail
// every tab menu ends with (Flip pane, Close tab) and the launcher row, each
// worded by the catalog; Flip pane turns the pane the dashboard is in,
// whichever pane holds the focus. Its carousel shows the workspace,
// the index graph and an About slide with the version, the build, the links,
// the donation QR and the free-software line; its dots and rotation skip a
// switched-off slide, and its index graph draws only while the carousel is
// active; a directory picked on that graph opens an inspector that offers no
// upload, and a double-click on one opens it on the tab, which its layout
// saves. A lone pane with no tabs shows the welcome surface
// instead, and the pane menu's Apps rows, in title order, spawn every tab
// kind, the dashboard included.

import { flushSync, mount, tick, unmount } from "svelte";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

// The real GraphCanvas, keeping the last one mounted so a test can find where
// the layout placed a node and click it.
type Circle = { x: number; y: number; r: number };
const graphCanvas = vi.hoisted(() => ({ last: null as { nodeScreenCircle(id: string): Circle | null } | null }));
vi.mock("./GraphCanvas.svelte", async (importOriginal) => {
  const real = (await importOriginal<typeof import("./GraphCanvas.svelte")>()).default as unknown as (
    anchor: unknown,
    props: unknown,
  ) => typeof graphCanvas.last;
  return { default: (anchor: unknown, props: unknown) => (graphCanvas.last = real(anchor, props)) };
});

import { api } from "../api/client";
import { demoData, mountApp, settle, stubAppEnvironment, unmountApp } from "../__tests__/app";
import { boardLoaded } from "../__tests__/excalidraw";
import { expectWords } from "../__tests__/menuWords";
import { fileTab, resetLayout } from "../__tests__/tabs";
import { commandById, commandContext } from "../state/commands";
import { indexingCache } from "../state/indexingStatus.svelte";
import { resetHostVocabularyForTests } from "../api/nativeVocabulary";
import { launcherPanel, tree, ui } from "../state/store.svelte";
import { openTabMenu } from "../state/tabMenu.svelte";
import {
  DASHBOARD_SLOT_COUNT,
  layout,
  nextEnabledSlot,
  openDashboardInActivePane,
  openIndexingDashboard,
  reconcileLayout,
  serializeLayout,
  splitPane,
  tabLabel,
  toggleDashboardSlot,
  type DashboardTab as Dashboard,
  type LeafNode,
  type SerNode,
} from "../state/tabs.svelte";
import EmptyPaneCarousel from "./EmptyPaneCarousel.svelte";

stubAppEnvironment();

function dashboard(partial: Partial<Dashboard> = {}): Dashboard {
  return { kind: "dashboard", id: "dash", title: "Dashboard", ...partial };
}

function pane(): LeafNode {
  return layout.nodes[layout.activePaneId] as LeafNode;
}

describe("a dashboard tab in the layout", () => {
  test("opens on the pane's visible side, active, labelled Dashboard", () => {
    resetLayout([fileTab()], { side: "b" });

    openDashboardInActivePane();

    const opened = pane().bTabs!.at(-1)!;
    expect(opened.kind).toBe("dashboard");
    expect(pane().bActiveTabId).toBe(opened.id);
    expect(pane().side).toBe("b");
    expect(tabLabel(opened)).toBe("Dashboard");
  });

  test("opens from the indexing pill on the Search slide with rotation off", () => {
    resetLayout([]);

    openIndexingDashboard();

    expect(pane().tabs[0]).toMatchObject({ kind: "dashboard", carouselSlide: 1, autoRotate: false });
  });

  test("saves its slide, off slides and paused rotation only when they differ from the defaults", () => {
    resetLayout([dashboard({ id: "plain" }), dashboard({ id: "tuned", carouselSlide: 2, disabledSlots: [0], autoRotate: false })]);

    const saved = serializeLayout() as Extract<SerNode, { k: "l" }>;

    expect(saved.t.map((tab) => ({ ...tab, a: undefined }))).toEqual([
      { k: "d", a: undefined },
      { k: "d", cs: 2, ds: [0], ar: false, a: undefined },
    ]);
  });

  test("restores them, moving off a switched-off slide and ignoring a set that switches every slide off", () => {
    resetLayout([]);

    reconcileLayout({
      k: "l",
      id: "pane-test",
      t: [
        { k: "d", cs: 1, ds: [1], ar: false },
        { k: "d", cs: 2, ds: [0, 1, 2, 3] },
      ],
    } as SerNode);

    const [first, second] = pane().tabs as Dashboard[];
    expect(first).toMatchObject({ carouselSlide: 3, disabledSlots: [1], autoRotate: false });
    expect(second.carouselSlide).toBe(2);
    expect(second.disabledSlots).toBeUndefined();
  });

  test("keeps at least one slide on, forgets the set once all are back on, and steps past an off slide", () => {
    const tab = dashboard();
    expect(DASHBOARD_SLOT_COUNT).toBe(4);

    toggleDashboardSlot(tab, 0);
    toggleDashboardSlot(tab, 1);
    toggleDashboardSlot(tab, 2);
    toggleDashboardSlot(tab, 3);
    expect(tab.disabledSlots).toEqual([0, 1, 2]);
    expect(nextEnabledSlot({ ...tab, disabledSlots: [1] }, 0)).toBe(2);

    toggleDashboardSlot(tab, 0);
    toggleDashboardSlot(tab, 1);
    toggleDashboardSlot(tab, 2);
    expect(tab.disabledSlots).toBeUndefined();
  });
});

describe("the dashboard's menu", () => {
  beforeEach(async () => {
    vi.spyOn(api, "buildInfo").mockResolvedValue({ version: "1.2.3", build: "abc", features: { embeddings: false } });
    await mountApp();
    resetLayout([dashboard()]);
    await settle();
  });

  afterEach(async () => {
    vi.restoreAllMocks();
    await unmountApp();
  });

  function rows(): Array<[string, string | null]> {
    return [...document.querySelectorAll<HTMLButtonElement>(".hamburger-menu button")].map((button) => [
      button.querySelector(".menu-row-label")!.textContent!.trim(),
      button.getAttribute("aria-checked"),
    ]);
  }

  async function rightClick(): Promise<void> {
    document
      .querySelector('.dashboard[aria-label="Dashboard"]')!
      .dispatchEvent(new MouseEvent("contextmenu", { bubbles: true, cancelable: true, clientX: 10, clientY: 10 }));
    await settle();
  }

  function row(label: string): HTMLButtonElement {
    const found = [...document.querySelectorAll<HTMLButtonElement>(".hamburger-menu button")].find(
      (button) => button.querySelector(".menu-row-label")?.textContent?.trim() === label,
    );
    if (!found) throw new Error(`no menu row ${label}: ${JSON.stringify(rows())}`);
    return found;
  }

  test("switches each slide on or off, then offers Reload window, the tab tail and the launcher", async () => {
    await rightClick();

    expect(rows()).toEqual([
      ["Metrics", "true"],
      ["Workspace", "true"],
      ["Search", "true"],
      ["About", "true"],
      ["Reload window", null],
      ["Flip pane", null],
      ["Close tab", null],
      ["Command launcher", null],
    ]);
  });

  test("words every row by the catalog: the slides are the options of Shown slides", async () => {
    await rightClick();

    expectWords(rows().map(([label]) => label), [
      { choice: "app.dashboard.slides", option: "3" },
      { choice: "app.dashboard.slides", option: "0" },
      { choice: "app.dashboard.slides", option: "1" },
      { choice: "app.dashboard.slides", option: "2" },
      { command: "app.window.reload" },
      { command: "app.pane.flip" },
      { command: "app.tab.close" },
      { shortcut: "app.launcher.toggle" },
    ]);
  });

  test("a slide row and the launcher's option are one switch", async () => {
    const options = () => commandById("app.dashboard.slides")!.options!(commandContext());
    await rightClick();
    row("Search").click();
    await settle();

    expect(options().find((option) => option.label === "Search")?.checked).toBe(false);

    // The launcher's option switches the row's check back on.
    await options().find((option) => option.label === "Search")!.run();
    await settle();
    expect(row("Search").getAttribute("aria-checked")).toBe("true");
  });

  test("Close tab closes the dashboard", async () => {
    await rightClick();
    row("Close tab").click();
    await settle();

    expect(pane().tabs).toEqual([]);
  });

  test("Flip pane turns the pane to its other side", async () => {
    await rightClick();
    row("Flip pane").click();
    await settle();

    expect(pane().side).toBe("b");
    expect(document.querySelector(".hamburger-menu")).toBeNull();
  });

  test("notifies the user when Reload window rejects during mobile recovery", async () => {
    resetHostVocabularyForTests();
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    const invoke = vi.fn(async (cmd: string) => {
      if (cmd === "native_vocabulary") {
        return {
          version: "0.137.0",
          build: "mobile-test",
          commands: ["native_vocabulary", "mobile_recover_connection", "reload_window"],
        };
      }
      if (cmd === "mobile_recover_connection") {
        throw new Error("gateway recovery failed");
      }
      return undefined;
    });
    Object.defineProperty(window, "__TAURI_INTERNALS__", {
      configurable: true,
      value: { invoke, metadata: { currentWindow: { label: "main" }, currentWebview: { label: "main" } } },
    });
    try {
      await rightClick();
      row("Reload window").click();
      await vi.waitFor(() => expect(ui.status).toContain("gateway recovery failed"));
    } finally {
      delete (window as unknown as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
      resetHostVocabularyForTests();
      warn.mockRestore();
    }
  });

  test("Flip pane turns the dashboard's own pane while another pane holds the focus", async () => {
    const other = splitPane("pane-test", "row")!;
    await settle();
    await rightClick();
    expect(layout.activePaneId, "the focus stays in the other pane").toBe(other);

    row("Flip pane").click();
    await settle();

    expect((layout.nodes["pane-test"] as LeafNode).side, "the dashboard's pane").toBe("b");
    expect((layout.nodes[other] as LeafNode).side ?? "a", "the focused pane").toBe("a");
  });

  test("Command launcher opens the launcher and closes the menu", async () => {
    await rightClick();
    row("Command launcher").click();
    await settle();

    expect(launcherPanel.open).toBe(true);
    expect(document.querySelector(".hamburger-menu")).toBeNull();
    launcherPanel.open = false;
  });

  test("switching a slide off drops its dot", async () => {
    await rightClick();
    [...document.querySelectorAll<HTMLButtonElement>(".hamburger-menu button")]
      .find((button) => button.textContent?.includes("Search"))!
      .click();
    await settle();

    expect((pane().tabs[0] as Dashboard).disabledSlots).toEqual([1]);
    expect([...document.querySelectorAll(".dots .dot-btn")].map((dot) => dot.getAttribute("aria-label"))).toEqual([
      "Metrics",
      "Workspace",
      "About",
    ]);
  });

  test("opens from the tab title's menu request too", async () => {
    openTabMenu("dash", { left: 10, top: 10, right: 10, bottom: 10 });
    await settle();

    expect(rows().map(([label]) => label)).toContain("Reload window");
  });
});

describe("the carousel's slides", () => {
  let view: Record<string, unknown> | null = null;
  let target: HTMLElement;

  beforeEach(() => {
    vi.spyOn(api, "buildInfo").mockResolvedValue({ version: "1.2.3", build: "abc", features: { embeddings: false } });
    vi.spyOn(api, "indexingState").mockResolvedValue(null as never);
  });

  afterEach(() => {
    if (view) unmount(view);
    view = null;
    document.body.innerHTML = "";
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  function show(props: Record<string, unknown>): void {
    target = document.createElement("div");
    document.body.append(target);
    view = mount(EmptyPaneCarousel, { target, props });
    flushSync();
  }

  test("About shows the version and build, the links, the donation QR and the free-software line", async () => {
    show({ slide: 2 });
    await vi.waitFor(() => expect(target.querySelector(".about-grid")?.textContent).toContain("1.2.3"));

    const about = target.querySelector<HTMLElement>('.slide-about[aria-label="About"]')!;
    expect([...about.querySelectorAll(".about-grid span")].map((span) => span.textContent)).toEqual([
      "chan version",
      "1.2.3",
      "build",
      "abc",
    ]);
    expect([...about.querySelectorAll("a")].map((link) => link.getAttribute("href"))).toEqual([
      "https://chan.app",
      "https://github.com/hexcroft/chan",
    ]);
    expect(about.querySelector(".fund-title")?.textContent).toBe("Fund the work");
    expect(about.querySelector<HTMLImageElement>('img[alt="Donation QR code"]')!.getAttribute("src")).toContain(
      "/qr-donate.png",
    );
    expect(about.textContent!.replace(/\s+/g, " ")).toContain("Chan is free and open-source software.");
  });

  test("Workspace shows the workspace's own details", () => {
    show({ slide: 0 });

    expect(target.querySelector('.slide-workspace[aria-label="Workspace info"]')).not.toBeNull();
  });

  test("offers a dot for each slide that is on, and lands on the first one on for an off slide", () => {
    show({ slide: 1, disabledSlots: [1] });

    expect(
      [...target.querySelectorAll<HTMLButtonElement>(".dots .dot-btn")].map((dot) => [
        dot.getAttribute("aria-label"),
        dot.getAttribute("aria-selected"),
      ]),
    ).toEqual([
      ["Metrics", "true"],
      ["Workspace", "false"],
      ["About", "false"],
    ]);
  });

  test("rotates past a slide that is off, and not at all when rotation is paused", () => {
    vi.useFakeTimers();
    const moves: number[] = [];
    show({ slide: 0, disabledSlots: [1], onSlideChange: (i: number) => moves.push(i) });
    vi.advanceTimersByTime(5_000);
    expect(moves).toEqual([2]);

    unmount(view!);
    const paused: number[] = [];
    show({ slide: 0, autoRotate: false, onSlideChange: (i: number) => paused.push(i) });
    vi.advanceTimersByTime(11_000);
    expect(paused).toEqual([]);
  });

  test("draws the index graph while it is active and stops drawing while it is not", async () => {
    const state = {
      root: "",
      nodes: [
        { path: "", state: "indexed" as const, children_count: 1 },
        { path: "docs", state: "indexed" as const, children_count: 0 },
      ],
    };
    vi.mocked(api.indexingState).mockResolvedValue(state);
    // An inactive carousel does not poll; it draws what the last poll left.
    indexingCache.last = state;
    const frames = vi.spyOn(globalThis, "requestAnimationFrame");
    async function framesDrawn(active: boolean): Promise<number> {
      show({ slide: 1, active });
      await vi.waitFor(() => expect(target.querySelector(".indexing-graph-host canvas")).not.toBeNull());
      await new Promise((resolve) => setTimeout(resolve, 20));
      const before = frames.mock.calls.length;
      await new Promise((resolve) => setTimeout(resolve, 50));
      unmount(view!);
      view = null;
      return frames.mock.calls.length - before;
    }

    try {
      expect(await framesDrawn(true)).toBeGreaterThan(0);
      expect(await framesDrawn(false)).toBe(0);
    } finally {
      indexingCache.last = null;
    }
  });

  test("opens a directory the index graph shows in an inspector that offers no upload", async () => {
    vi.mocked(api.indexingState).mockResolvedValue({
      root: "",
      nodes: [
        { path: "", state: "indexed", children_count: 1 },
        { path: "docs", state: "indexed", children_count: 0 },
      ],
    });
    tree.entries = [{ path: "docs", is_dir: true, size: 0, mtime: null }];
    try {
      show({ slide: 1, active: true });
      await vi.waitFor(() => expect(graphCanvas.last?.nodeScreenCircle("directory:docs")).toBeTruthy());
      const docs = graphCanvas.last!.nodeScreenCircle("directory:docs")!;
      const canvas = target.querySelector<HTMLCanvasElement>(".indexing-graph-host canvas")!;
      for (const type of ["mousedown", "mouseup"]) {
        canvas.dispatchEvent(
          new MouseEvent(type, { bubbles: true, cancelable: true, button: 0, clientX: docs.x, clientY: docs.y }),
        );
      }

      const inspector = await vi.waitFor(() => {
        const found = target.querySelector<HTMLElement>("aside.inspector.right");
        expect(found, "the directory inspector").not.toBeNull();
        expect(found!.querySelector(".pill-main"), "its actions").not.toBeNull();
        return found!;
      });
      inspector.querySelector<HTMLButtonElement>(".pill-caret")?.click();
      await tick();
      const actions = [
        inspector.querySelector(".pill-main")!.textContent!.trim(),
        ...[...inspector.querySelectorAll(".action-menu-item")].map((item) => item.textContent!.trim()),
      ];

      expect(actions).toContain("Download");
      expect(actions).not.toContain("Upload");
    } finally {
      tree.entries = [];
      indexingCache.last = null;
    }
  });
});

describe("the Search slide of a dashboard tab in a pane", () => {
  beforeEach(async () => {
    vi.spyOn(api, "buildInfo").mockResolvedValue({ version: "1.2.3", build: "abc", features: { embeddings: false } });
    // The route's answer: the root's level, and the level of each directory
    // the request names as open.
    vi.spyOn(api, "indexingState").mockImplementation(async (open = []) => ({
      root: "",
      nodes: [
        { path: "", state: "indexed", children_count: 1 },
        { path: "docs", state: "indexed", children_count: 1 },
        ...(open.includes("docs") ? [{ path: "docs/api", state: "indexed" as const, children_count: 0 }] : []),
      ],
    }));
    await mountApp(
      demoData([
        { path: "docs/a.md", kind: "document", size: 5, mtime: 100, content: "hello" },
        { path: "docs/api/b.md", kind: "document", size: 5, mtime: 100, content: "hello" },
      ]),
    );
    resetLayout([dashboard({ carouselSlide: 1, autoRotate: false })]);
    await settle();
  });

  afterEach(async () => {
    indexingCache.last = null;
    vi.restoreAllMocks();
    await unmountApp();
  });

  test("a double-click on a directory opens it on the tab, which its layout saves", async () => {
    await vi.waitFor(() => expect(graphCanvas.last?.nodeScreenCircle("directory:docs")).toBeTruthy());
    expect(graphCanvas.last!.nodeScreenCircle("directory:docs/api"), "a closed directory's level").toBeNull();
    const docs = graphCanvas.last!.nodeScreenCircle("directory:docs")!;
    const canvas = document.querySelector<HTMLCanvasElement>(".indexing-graph-host canvas")!;
    for (const type of ["mousedown", "mouseup", "mousedown", "mouseup", "dblclick"]) {
      canvas.dispatchEvent(
        new MouseEvent(type, { bubbles: true, cancelable: true, button: 0, clientX: docs.x, clientY: docs.y }),
      );
    }

    const tab = pane().tabs[0] as Dashboard;
    await vi.waitFor(() => expect(tab.indexingExpanded).toEqual(["docs"]));
    await vi.waitFor(() => expect(graphCanvas.last?.nodeScreenCircle("directory:docs/api")).toBeTruthy());
    expect(api.indexingState).toHaveBeenLastCalledWith(["docs"]);
    expect((serializeLayout() as Extract<SerNode, { k: "l" }>).t[0]).toMatchObject({ k: "d", de: ["docs"] });
  });
});

describe("the empty pane", () => {
  afterEach(async () => {
    vi.restoreAllMocks();
    await unmountApp();
  });

  test("shows the welcome surface only in a lone pane with no tabs", async () => {
    await mountApp();
    resetLayout([]);
    await settle();
    expect(document.querySelector(".welcome")).not.toBeNull();

    resetLayout([fileTab({ id: "doc", path: "README.md", content: "hello", saved: "hello" })]);
    await settle();
    expect(document.querySelector(".welcome")).toBeNull();

    resetLayout([]);
    splitPane("pane-test", "row");
    await settle();
    expect(document.querySelector(".welcome")).toBeNull();
  });

  test("lists the pane menu's Apps rows in title order, and they spawn a dashboard, a diagram and a slide deck", async () => {
    await mountApp(
      demoData([
        { path: "README.md", kind: "document", size: 5, mtime: 100, content: "hello" },
        { path: "board.excalidraw", kind: "document", size: 2, mtime: 100, content: "{}" },
      ]),
    );
    const createDiagram = vi.spyOn(api, "createDiagram").mockResolvedValue({ path: "board.excalidraw", name: "board" });
    const createDraft = vi.spyOn(api, "createDraft");
    resetLayout([]);
    await settle();

    async function run(title: string): Promise<string[]> {
      document.querySelector<HTMLButtonElement>('.pane [aria-label="Menu"]')!.click();
      await settle();
      const apps = [...document.querySelectorAll<HTMLButtonElement>(".hamburger-menu button")]
        .map((button) => button.querySelector(".menu-row-label")?.textContent?.trim() ?? "")
        .filter((label) => label.startsWith("New "));
      [...document.querySelectorAll<HTMLButtonElement>(".hamburger-menu button")]
        .find((button) => button.querySelector(".menu-row-label")?.textContent?.trim() === title)!
        .click();
      await settle();
      return apps;
    }

    const apps = await run("New dashboard");
    expect(apps).toEqual([...apps].sort((a, b) => a.localeCompare(b)));
    expect(pane().tabs.at(-1)?.kind).toBe("dashboard");

    await run("New slide deck");
    await vi.waitFor(() => expect(createDraft).toHaveBeenCalledWith("slides"));

    await run("New diagram");
    await vi.waitFor(() => expect(createDiagram).toHaveBeenCalledTimes(1));
    await boardLoaded();
  });
});
