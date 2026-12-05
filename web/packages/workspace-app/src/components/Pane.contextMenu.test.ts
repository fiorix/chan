// @vitest-environment jsdom
//
// The pane's right-click menu. It opens over the strip's empty stretch and
// over the body of a side with no tab, with the strip drawn or auto-hidden,
// in place of the browser's own menu. It lists Command launcher, Reload
// window and, on the desktop only, Open Inspector, each with the chord this
// platform binds: the first two read the shortcut registry, overrides
// included, and Open Inspector the desktop key bridge's chord. A tab's body
// keeps its own menu, and Hybrid Nav's preview is left alone. Command
// launcher opens the launcher through the window's command bus, with focus
// handed back first to what held it as the menu opened. The phone apps, which
// have no right-click on iOS and no address bar, also list Reload window in
// the pane's hamburger, after Search workspace and away from Close pane; a
// phone's browser and the desktop do not. The reload says on the status bar
// that it is under way, and a refusal stays there with its reason.

import { mount, tick, unmount } from "svelte";
import { afterEach, describe, expect, test, vi } from "vitest";

import Pane from "./Pane.svelte";
import { cancelPaneMode, enterPaneMode, flipHybrid, layout, type LeafNode } from "../state/tabs.svelte";
import { persistStateToHash, ui } from "../state/store.svelte";
import { RELOADING_STATUS } from "../state/menuReload";
import { workspace } from "../state/workspace.svelte";
import { assignOverride, clearOverride } from "../state/keymapOverrides.svelte";
import { demoWorkspaceInfo } from "../demo/data";
import { expectWords, wordsOf } from "../__tests__/menuWords";
import { preferences } from "../__tests__/standalone";
import { terminalTab } from "../__tests__/tabs";
import { resetHostVocabularyForTests } from "../api/nativeVocabulary";

const mounted: Array<Record<string, unknown>> = [];
const cleanups: Array<() => void> = [];

class TestResizeObserver {
  observe() {}
  disconnect() {}
}

globalThis.ResizeObserver = TestResizeObserver as unknown as typeof ResizeObserver;
globalThis.matchMedia = ((query: string) => ({
  matches: false,
  media: query,
  onchange: null,
  addEventListener() {},
  removeEventListener() {},
  addListener() {},
  removeListener() {},
  dispatchEvent: () => false,
})) as unknown as typeof matchMedia;
globalThis.requestAnimationFrame ??= ((callback: FrameRequestCallback) =>
  window.setTimeout(() => callback(performance.now()), 0)) as typeof requestAnimationFrame;
globalThis.cancelAnimationFrame ??= ((handle: number) =>
  window.clearTimeout(handle)) as typeof cancelAnimationFrame;
HTMLCanvasElement.prototype.getContext = (() => ({})) as unknown as HTMLCanvasElement["getContext"];

const AGENTS = {
  mac: "Mozilla/5.0 (Macintosh; Intel Mac OS X 14_0)",
  linux: "Mozilla/5.0 (X11; Linux x86_64)",
  windows: "Mozilla/5.0 (Windows NT 10.0; Win64; x64)",
  iphone: "Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Mobile/15E148",
  android: "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Mobile Safari/537.36",
} as const;
type Os = keyof typeof AGENTS;

const tauri = window as unknown as { __TAURI_INTERNALS__?: { invoke: (cmd: string) => Promise<unknown> } };

afterEach(async () => {
  for (const component of mounted.splice(0)) await unmount(component);
  for (const cleanup of cleanups.splice(0)) cleanup();
  document.body.innerHTML = "";
  cancelPaneMode();
  clearOverride("app.launcher.toggle");
  workspace.info = null;
  delete tauri.__TAURI_INTERNALS__;
  vi.restoreAllMocks();
  persistStateToHash();
});

/// Run as this OS's browser, or as chan-desktop on it. Returns the desktop's
/// invoke, which records the commands sent to the host.
function onPlatform(os: Os, desktop: boolean): ReturnType<typeof vi.fn> {
  vi.spyOn(navigator, "userAgent", "get").mockReturnValue(AGENTS[os]);
  const invoke = vi.fn(async () => undefined);
  if (desktop) tauri.__TAURI_INTERNALS__ = { invoke };
  return invoke;
}

function setAutoHide(on: boolean): void {
  workspace.info = demoWorkspaceInfo(
    { metadata: { workspaceRoot: "/ws", label: "ws", generatedAt: 1, fileCount: 0, textCount: 0 }, files: [] },
    preferences({ pane_strip_auto_hide: on }),
  );
}

async function renderPane(pane: LeafNode): Promise<HTMLElement> {
  layout.rootId = pane.id;
  layout.activePaneId = pane.id;
  layout.nodes = { [pane.id]: pane };
  layout.focusColor = "blue";
  cancelPaneMode();
  const target = document.createElement("div");
  document.body.append(target);
  const live = layout.nodes[pane.id];
  if (live?.kind !== "leaf") throw new Error("expected leaf");
  mounted.push(mount(Pane, { target, props: { pane: live } }) as Record<string, unknown>);
  await tick();
  return target;
}

const emptyPane = (id = "pane-empty"): LeafNode => ({ kind: "leaf", id, tabs: [], activeTabId: null });

function rightClick(el: Element): MouseEvent {
  const event = new MouseEvent("contextmenu", { bubbles: true, cancelable: true, clientX: 40, clientY: 40 });
  el.dispatchEvent(event);
  return event;
}

/// The open menu's rows: label and chord.
function rows(): Array<[string, string]> {
  return [...document.body.querySelectorAll(".hamburger-menu button")].map((button) => [
    button.querySelector(".menu-row-label")?.textContent?.trim() ?? "",
    button.querySelector(".menu-row-chord")?.textContent?.trim() ?? "",
  ]);
}

function row(label: string): HTMLButtonElement {
  const found = [...document.body.querySelectorAll<HTMLButtonElement>(".hamburger-menu button")].find(
    (b) => b.querySelector(".menu-row-label")?.textContent?.trim() === label,
  );
  if (!found) throw new Error(`no menu row ${label}: ${JSON.stringify(rows())}`);
  return found;
}

function stripHidden(target: HTMLElement): boolean {
  return target.querySelector(".tabs")!.classList.contains("auto-hidden");
}

describe("the pane menu's rows and chords", () => {
  test.each([
    ["mac", true, [["Command launcher", "Cmd+K"], ["Reload window", "Cmd+R"], ["Open Inspector", "Cmd+Alt+I"]]],
    ["linux", true, [["Command launcher", "Ctrl+Alt+K"], ["Reload window", "Ctrl+Shift+R"], ["Open Inspector", "Ctrl+Alt+I"]]],
    ["windows", true, [["Command launcher", "Ctrl+Alt+K"], ["Reload window", "Ctrl+Shift+R"], ["Open Inspector", "Ctrl+Alt+I"]]],
    ["mac", false, [["Command launcher", "Ctrl+Alt+K"], ["Reload window", "Cmd+R"]]],
    ["linux", false, [["Command launcher", "Ctrl+Alt+K"], ["Reload window", "Ctrl+Shift+R"]]],
  ] as const)("on %s, desktop %s, an empty pane's body lists %j", async (os, desktop, expected) => {
    onPlatform(os, desktop);
    const target = await renderPane(emptyPane());
    const event = rightClick(target.querySelector(".placeholder")!);
    await tick();
    expect(event.defaultPrevented, "chan's menu replaces the browser's").toBe(true);
    expect(rows()).toEqual(expected);
  });

  test("each row is worded by its command, and the launcher's by the shortcut table", async () => {
    onPlatform("linux", true);
    const target = await renderPane(emptyPane());
    rightClick(target.querySelector(".placeholder")!);
    await tick();
    expectWords(rows().map(([label]) => label), [
      { shortcut: "app.launcher.toggle" },
      { command: "app.window.reload" },
      { command: "app.window.devtools" },
    ]);
  });

  test("Command launcher follows an override of the launcher's chord", async () => {
    onPlatform("mac", true);
    assignOverride("app.launcher.toggle", "Mod+Shift+K");
    const target = await renderPane(emptyPane());
    rightClick(target.querySelector(".placeholder")!);
    await tick();
    expect(rows()[0]).toEqual(["Command launcher", "Cmd+Shift+K"]);
  });

  test.each([
    ["iPhone", "Mozilla/5.0 (iPhone; CPU iPhone OS 17_4 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Mobile/15E148"],
    ["Android", "Mozilla/5.0 (Linux; Android 14; Pixel 8; wv) AppleWebKit/537.36 (KHTML, like Gecko) Version/4.0 Chrome/120.0.0.0 Mobile Safari/537.36"],
  ])("the %s app lists no Open Inspector, which it cannot open", async (_phone, agent) => {
    vi.spyOn(navigator, "userAgent", "get").mockReturnValue(agent);
    tauri.__TAURI_INTERNALS__ = { invoke: vi.fn(async () => undefined) };
    const target = await renderPane(emptyPane());
    rightClick(target.querySelector(".placeholder")!);
    await tick();
    expect(rows().map(([label]) => label)).toEqual(["Command launcher", "Reload window"]);
  });

  test("Open Inspector asks the desktop to open its inspector", async () => {
    const invoke = onPlatform("linux", true);
    const target = await renderPane(emptyPane());
    rightClick(target.querySelector(".placeholder")!);
    await tick();
    row("Open Inspector").click();
    await vi.waitFor(() => expect(invoke).toHaveBeenCalledWith("open_devtools", undefined));
  });
});

describe("the hamburger's Reload window on the phone apps", () => {
  afterEach(() => {
    resetHostVocabularyForTests();
    ui.status = null;
    ui.statusKind = null;
    Reflect.deleteProperty(navigator, "platform");
    Reflect.deleteProperty(navigator, "maxTouchPoints");
  });

  const RELOAD = { command: "app.window.reload" } as const;

  /// Open the pane's hamburger and read its rows' labels.
  async function hamburgerRows(target: HTMLElement): Promise<string[]> {
    target.querySelector<HTMLButtonElement>('[aria-label="Menu"]')!.click();
    await tick();
    return rows().map(([label]) => label);
  }

  test.each(["iphone", "android"] as const)("on the %s app it follows Search workspace, away from Close pane", async (os) => {
    onPlatform(os, true);
    const labels = await hamburgerRows(await renderPane(emptyPane()));
    expectWords(labels.slice(0, 4), [
      { shortcut: "app.launcher.toggle" },
      { command: "app.pane.mode" },
      { command: "app.search.toggle" },
      RELOAD,
    ]);
    expectWords(labels.slice(-1), [{ command: "app.pane.kill" }]);
  });

  test("on the iPad app, which reports a Mac with touch, it is listed", async () => {
    onPlatform("mac", true);
    Object.defineProperty(navigator, "platform", { configurable: true, value: "MacIntel" });
    Object.defineProperty(navigator, "maxTouchPoints", { configurable: true, value: 5 });
    const labels = await hamburgerRows(await renderPane(emptyPane()));
    expect(labels).toContain(wordsOf(RELOAD));
  });

  test.each([
    ["iphone", false],
    ["android", false],
    ["mac", true],
    ["linux", false],
  ] as const)("on %s, app %s, it is not listed", async (os, app) => {
    onPlatform(os, app);
    const labels = await hamburgerRows(await renderPane(emptyPane()));
    expect(labels).toContain(wordsOf({ command: "app.pane.kill" }));
    expect(labels).not.toContain(wordsOf(RELOAD));
  });

  test("it runs the phone's recovery, then the native reload, and closes the menu", async () => {
    vi.spyOn(navigator, "userAgent", "get").mockReturnValue(AGENTS.iphone);
    const invoke = vi.fn(async (command: string) =>
      command === "native_vocabulary"
        ? { version: "test", build: "test", commands: ["native_vocabulary", "mobile_recover_connection", "reload_window"] }
        : undefined,
    );
    tauri.__TAURI_INTERNALS__ = { invoke };
    const target = await renderPane(emptyPane());
    await hamburgerRows(target);
    row(wordsOf(RELOAD)).click();
    await vi.waitFor(() => expect(invoke.mock.calls.map(([command]) => command)).toContain("reload_window"));
    const commands = invoke.mock.calls.map(([command]) => command);
    expect(commands.indexOf("mobile_recover_connection")).toBeGreaterThan(-1);
    expect(commands.indexOf("mobile_recover_connection")).toBeLessThan(commands.indexOf("reload_window"));
    expect(document.querySelector(".hamburger-menu")).toBeNull();
  });

  test("says the reload is under way, takes no second press, and keeps a refusal", async () => {
    vi.spyOn(navigator, "userAgent", "get").mockReturnValue(AGENTS.iphone);
    let refuse: (err: Error) => void = () => {};
    const invoke = vi.fn((command: string) => {
      if (command === "native_vocabulary") {
        return Promise.resolve({ version: "test", build: "test", commands: ["native_vocabulary", "mobile_recover_connection", "reload_window"] });
      }
      if (command === "mobile_recover_connection") {
        return new Promise((_, reject) => {
          refuse = reject;
        });
      }
      return Promise.resolve(undefined);
    });
    tauri.__TAURI_INTERNALS__ = { invoke };
    const sent = () => invoke.mock.calls.map(([command]) => command);
    const target = await renderPane(emptyPane());
    await hamburgerRows(target);
    row(wordsOf(RELOAD)).click();
    await vi.waitFor(() => expect(sent()).toContain("mobile_recover_connection"));
    expect(ui.status).toBe(RELOADING_STATUS);
    expect(ui.statusKind).toBe("persistent");

    await hamburgerRows(target);
    row(wordsOf(RELOAD)).click();
    await tick();
    expect(sent().filter((command) => command === "mobile_recover_connection")).toHaveLength(1);

    refuse(new Error("mobile recovery timed out after 30 seconds"));
    await vi.waitFor(() => expect(ui.status).toBe("reload failed: mobile recovery timed out after 30 seconds"));
    expect(ui.statusKind).toBe("persistent");
    expect(sent()).not.toContain("reload_window");
  });
});

describe("where the pane menu opens", () => {
  test.each([false, true])("over an empty pane's body with auto-hide %s", async (autoHide) => {
    onPlatform("linux", false);
    setAutoHide(autoHide);
    const target = await renderPane(emptyPane());
    expect(stripHidden(target)).toBe(autoHide);
    expect(rightClick(target.querySelector(".editor-wrap")!).defaultPrevented).toBe(true);
    await tick();
    expect(rows().map(([label]) => label)).toEqual(["Command launcher", "Reload window"]);
  });

  test("over the empty side B of a pane whose side A holds a terminal, with the strip hidden", async () => {
    onPlatform("linux", false);
    setAutoHide(true);
    const target = await renderPane({ kind: "leaf", id: "pane-flip", tabs: [terminalTab({ id: "a1" })], activeTabId: "a1" });
    flipHybrid("pane-flip");
    await tick();
    expect(target.querySelector(".pane-card-inner")?.getAttribute("data-side-label")).toBe("B");
    expect(stripHidden(target), "an empty side B draws no strip").toBe(true);
    expect(rightClick(target.querySelector(".placeholder")!).defaultPrevented).toBe(true);
    await tick();
    expect(rows().map(([label]) => label)).toEqual(["Command launcher", "Reload window"]);
  });

  test.each([
    ["an empty pane", emptyPane()],
    ["a pane with a tab", { kind: "leaf", id: "pane-full", tabs: [terminalTab({ id: "t1" })], activeTabId: "t1" } as LeafNode],
  ])("over the strip's empty stretch of %s", async (_name, pane) => {
    onPlatform("linux", false);
    const target = await renderPane(pane);
    expect(rightClick(target.querySelector(".tabs .dead-zone")!).defaultPrevented).toBe(true);
    await tick();
    expect(rows().map(([label]) => label)).toEqual(["Command launcher", "Reload window"]);
  });

  test("not over a tab's body, which keeps its own menu or the browser's", async () => {
    onPlatform("linux", false);
    const target = await renderPane({ kind: "leaf", id: "pane-tab", tabs: [terminalTab({ id: "t2" })], activeTabId: "t2" });
    expect(rightClick(target.querySelector(".editor-wrap")!).defaultPrevented).toBe(false);
    await tick();
    expect(document.body.querySelector(".hamburger-menu")).toBeNull();
  });

  test("not over Hybrid Nav's preview", async () => {
    onPlatform("linux", false);
    const target = await renderPane(emptyPane());
    enterPaneMode();
    await tick();
    expect(target.querySelector(".pane-mode-preview")).not.toBeNull();
    expect(rightClick(target.querySelector(".editor-wrap")!).defaultPrevented).toBe(false);
    await tick();
    expect(document.body.querySelector(".hamburger-menu")).toBeNull();
  });
});

describe("Command launcher", () => {
  /// Record each command the window's bus carries and what held focus then.
  function recordCommands(): Array<{ name: string; focus: Element | null }> {
    const seen: Array<{ name: string; focus: Element | null }> = [];
    const listener = (e: Event) =>
      seen.push({ name: (e as CustomEvent<{ name: string }>).detail.name, focus: document.activeElement });
    window.addEventListener("chan:command", listener);
    cleanups.push(() => window.removeEventListener("chan:command", listener));
    return seen;
  }

  test("opens the launcher from what held focus as the menu opened, and closes the menu", async () => {
    onPlatform("mac", true);
    const opener = document.createElement("textarea");
    document.body.append(opener);
    opener.focus();
    const target = await renderPane(emptyPane());
    const seen = recordCommands();
    rightClick(target.querySelector(".placeholder")!);
    await tick();
    // A pointer press on the row moves focus there before its click.
    const commands = row("Command launcher");
    commands.focus();
    commands.click();
    await tick();
    expect(seen.map((s) => s.name)).toEqual(["app.launcher.toggle"]);
    expect(seen[0]!.focus, "the launcher opens with its opener focused").toBe(opener);
    expect(document.body.querySelector(".hamburger-menu")).toBeNull();
  });

  test("in a lone empty pane opens the launcher from the welcome, which holds focus there", async () => {
    onPlatform("linux", false);
    const target = await renderPane(emptyPane());
    await tick();
    const welcome = target.querySelector<HTMLElement>(".welcome");
    expect(document.activeElement, "the welcome takes the keyboard on mount").toBe(welcome);
    const seen = recordCommands();
    rightClick(welcome!);
    await tick();
    const commands = row("Command launcher");
    commands.focus();
    commands.click();
    await tick();
    expect(seen.map((s) => s.name)).toEqual(["app.launcher.toggle"]);
    expect(seen[0]!.focus).toBe(welcome);
  });

  test("lets go of the row when nothing held focus as the menu opened", async () => {
    onPlatform("linux", false);
    // A pane beside another shows no welcome, so nothing takes focus.
    const target = await renderPane(emptyPane("pane-left"));
    layout.nodes["pane-right"] = emptyPane("pane-right");
    layout.nodes["split"] = { kind: "split", id: "split", direction: "row", ratio: 0.5, a: "pane-left", b: "pane-right" };
    layout.rootId = "split";
    await tick();
    expect(target.querySelector(".welcome")).toBeNull();
    (document.activeElement as HTMLElement | null)?.blur();
    const seen = recordCommands();
    rightClick(target.querySelector(".placeholder")!);
    await tick();
    const commands = row("Command launcher");
    commands.focus();
    commands.click();
    await tick();
    expect(seen.map((s) => s.name)).toEqual(["app.launcher.toggle"]);
    expect(seen[0]!.focus, "the launcher never records the row that goes with the menu").toBe(document.body);
  });
});
