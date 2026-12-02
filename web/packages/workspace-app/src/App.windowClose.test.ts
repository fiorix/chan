// @vitest-environment jsdom
//
// Closing a window. The desktop host prevents an OS close (the red dot) and
// sends `app.window.confirmClose`: while the reconnect overlay is up with no open watcher, or when
// the window holds no tab, the window closes straight away, discarding its
// session so nothing is left recorded; any other window asks Hide / Close /
// Cancel. A full-window cover drops every host command except this one, since
// the host is already waiting on the answer. A terminal-only window accepts
// it too. On the web, closing the browser tab is a hide: it flushes buffers
// and the layout and discards nothing, while the explicit close-window
// command clears the window and asks the desktop to close it, and so do the
// command deck's Close window and a chord assigned to it. A hide discards
// nothing. Every way the
// page asks the desktop to hide or close its window, and an unload, first
// writes what its tabs hold and have not saved, a drawing's stroke still
// waiting for its serialize included, to the recovery buffer the next open
// of the file reads. A hide or close the desktop makes with no page code,
// and a webview destroyed with no unload event, write nothing.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

vi.mock("./terminal/backend", async (importOriginal) =>
  (await import("./__tests__/ghosttyTab")).ghosttyBackendModule(importOriginal));

const caps = vi.hoisted(() => ({ workspace: true }));

vi.mock("./state/windowCaps", async (importOriginal) => {
  const actual = await importOriginal<typeof import("./state/windowCaps")>();
  Object.assign(caps, actual.windowCaps);
  return { ...actual, windowCaps: caps };
});

const host = vi.hoisted(() => ({ desktop: true }));

vi.mock("./api/desktop", async (importOriginal) => ({
  ...(await importOriginal<typeof import("./api/desktop")>()),
  isTauriDesktop: () => host.desktop,
  requestCloseWindow: vi.fn(async () => ({ ok: true as const })),
  hideWindowFromCloseConfirm: vi.fn(async () => {}),
  closeWindowRefusal: vi.fn(async (): Promise<string | null> => null),
  reloadWindow: vi.fn(async () => {}),
}));

vi.mock("./api/libraryCommand", async (importOriginal) => ({
  ...(await importOriginal<typeof import("./api/libraryCommand")>()),
  closeCurrentLibraryWindow: vi.fn(async () => {}),
}));

vi.mock("./state/store.svelte", async (importOriginal) => ({
  ...(await importOriginal<typeof import("./state/store.svelte")>()),
  discardWindowSession: vi.fn(async () => {}),
  persistLayoutToHash: vi.fn(),
}));

import { closeWindowRefusal, hideWindowFromCloseConfirm, reloadWindow, requestCloseWindow } from "./api/desktop";
import { api, sessionWindowId } from "./api/client";
import { closeCurrentLibraryWindow, resetScopedLibraryCapability } from "./api/libraryCommand";
import { hostCommand, mountApp, press, settle, stubAppEnvironment, unmountApp } from "./__tests__/app";
import { json, recordRequests } from "./__tests__/fetch";
import { drawableBoard, drawableBoards } from "./__tests__/excalidraw";
import { seatedGhostty } from "./__tests__/ghosttyTab";
import { fileTab, readTab, resetLayout, terminalTab } from "./__tests__/tabs";
import { allCommands } from "./state/commands";
import { bufferKey, divergentBufferOrNull } from "./state/editorBuffer";
import { assignOverride, hydrateOverrides } from "./state/keymapOverrides.svelte";
import { closeTab, consumeLastMovedOutSession, hasAnyTab, isTerminalMoving, layout, markTerminalMovingOut, removeExplicitlyClosedTerminalTab, setTabContent, splitActive, type FileTab } from "./state/tabs.svelte";
import { resolveCloseConfirm } from "./state/closeConfirm.svelte";
import { resolveConfirm } from "./state/confirm.svelte";
import { lockNow, screensaver } from "./state/screensaver.svelte";
import {
  __testResetSessionDiscarded,
  __testResetSessionWrites,
  __testSetSessionLoad,
  __testSetBootstrapHydrated,
  clearRemoteApplyEmptyWindow,
  discardWindowSession,
  onWatchEvent,
  persistLayoutToHash,
  scheduleSessionSave,
  stopSessionSyncRefetch,
  ui,
} from "./state/store.svelte";
import { connectionHealth, resetConnectionHealthForTests, setConnectionWatchStatus } from "./state/connectionHealth.svelte";
import { __resetWindowLifecycle, windowLifecycle } from "./state/windowLifecycle.svelte";
import { TERMINAL_ONLY_COMMANDS } from "./state/windowMode";

stubAppEnvironment();

function prompt(): HTMLElement | null {
  return document.querySelector(".actions button.cancel")?.closest<HTMLElement>(".card") ?? null;
}

async function mountStandalone(
  tabs: Parameters<typeof resetLayout>[0],
  opts: { armed?: boolean } = {},
) {
  await unmountApp();
  caps.workspace = false;
  ui.terminalArmed = false;
  await mountApp();
  if (opts.armed === false) ui.terminalArmed = false;
  const pane = resetLayout(tabs);
  await settle();
  vi.clearAllMocks();
  return pane;
}

beforeEach(async () => {
  host.desktop = true;
  __testResetSessionDiscarded();
  __testResetSessionWrites();
  __testSetSessionLoad(false);
  await mountApp();
  resetLayout([fileTab({ id: "a-file", path: "README.md", content: "hello", saved: "hello" })]);
  await settle();
  vi.clearAllMocks();
});

afterEach(async () => {
  vi.useRealTimers();
  caps.workspace = true;
  resolveCloseConfirm("cancel");
  resolveConfirm(false);
  __resetWindowLifecycle();
  resetScopedLibraryCapability();
  ui.disconnectBlocking = false;
  ui.terminalArmed = false;
  screensaver.locked = false;
  await settle();
  // Keep any active request recorder installed through the teardown drains;
  // unmountApp() always replaces the transport fetch with the post-teardown
  // leak guard via uninstallDemoWorkspace().
  await unmountApp();
  clearRemoteApplyEmptyWindow();
  __testResetSessionDiscarded();
  __testResetSessionWrites();
});

describe("the desktop's close request", () => {
  test("asks Hide / Close / Cancel on a live window with tabs", async () => {
    hostCommand("app.window.confirmClose");
    await settle();

    expect(prompt()?.textContent).toContain("close this window?");
    expect(discardWindowSession).not.toHaveBeenCalled();
    expect(requestCloseWindow).not.toHaveBeenCalled();
  });

  test("closes at once while the reconnect overlay is up", async () => {
    resetConnectionHealthForTests();
    ui.disconnectBlocking = true;
    await settle();
    hostCommand("app.window.confirmClose");
    await settle();

    expect(prompt()).toBeNull();
    expect(discardWindowSession).toHaveBeenCalledWith({ reap: true });
    expect(requestCloseWindow).toHaveBeenCalledTimes(1);
  });

  test("opens and keeps the prompt while the watcher is down but uncovered", async () => {
    resetConnectionHealthForTests();
    setConnectionWatchStatus("open");
    ui.ws = "open";
    await settle();
    setConnectionWatchStatus("reconnecting");
    ui.ws = "reconnecting";
    ui.disconnectBlocking = false;
    hostCommand("app.window.confirmClose");
    await settle();
    expect(connectionHealth.outage).not.toBeNull();
    expect(prompt()).not.toBeNull();
    expect(requestCloseWindow).not.toHaveBeenCalled();
    resetConnectionHealthForTests();
  });

  test("opens a prompt under the cover while a redialed socket is open but unanswered", async () => {
    resetConnectionHealthForTests();
    setConnectionWatchStatus("open");
    setConnectionWatchStatus("reconnecting");
    setConnectionWatchStatus("open");
    ui.ws = "open";
    ui.disconnectBlocking = true;
    await settle();
    expect(connectionHealth.outage).not.toBeNull();
    hostCommand("app.window.confirmClose");
    await settle();
    expect(prompt()).not.toBeNull();
    expect(discardWindowSession).not.toHaveBeenCalled();
    expect(requestCloseWindow).not.toHaveBeenCalled();
    resetConnectionHealthForTests();
  });

  test("closes at once when the window holds no tab", async () => {
    resetLayout([]);
    await settle();
    hostCommand("app.window.confirmClose");
    await settle();

    expect(prompt()).toBeNull();
    expect(discardWindowSession).toHaveBeenCalledWith({ reap: true });
    expect(requestCloseWindow).toHaveBeenCalledTimes(1);
  });

  test("gets through a full-window cover that drops every other command", async () => {
    await vi.waitFor(() => expect(screensaver.loaded).toBe(true));
    lockNow();
    await settle();
    hostCommand("app.window.reload");
    hostCommand("app.window.confirmClose");
    await settle();

    expect(reloadWindow).not.toHaveBeenCalled();
    expect(prompt()).not.toBeNull();
  });

  test("is accepted by a terminal-only window", () => {
    expect(TERMINAL_ONLY_COMMANDS.has("app.window.confirmClose")).toBe(true);
  });
});

describe("closing a web window", () => {
  test("closing the browser tab flushes the layout and discards nothing", async () => {
    window.dispatchEvent(new Event("beforeunload"));
    window.dispatchEvent(new Event("pagehide"));

    expect(persistLayoutToHash).toHaveBeenCalledTimes(2);
    expect(discardWindowSession).not.toHaveBeenCalled();
  });

  test("the close-window command discards the window, and asks the desktop only there", async () => {
    hostCommand("app.window.close");
    await settle();
    expect(discardWindowSession).toHaveBeenCalledTimes(1);
    expect(requestCloseWindow).toHaveBeenCalledTimes(1);

    host.desktop = false;
    vi.clearAllMocks();
    resetLayout([fileTab({ id: "b-file", path: "README.md", content: "hello", saved: "hello" })]);
    await settle();
    hostCommand("app.window.close");
    await settle();
    expect(discardWindowSession).toHaveBeenCalledTimes(1);
    expect(requestCloseWindow).not.toHaveBeenCalled();
  });
});

describe("what a window that goes leaves for the next open", () => {
  const BOARD = "notes/board.excalidraw";
  const EMPTY = '{"type":"excalidraw","version":2,"source":"chan","elements":[],"appState":{},"files":{}}';
  // The files' mtime on disk, well before any recovery write's stamp.
  const DISK_MTIME_NS = "1000000000";

  afterEach(() => {
    vi.useRealTimers();
    localStorage.clear();
    hydrateOverrides(null);
  });

  /// A drawing open on a board a test can draw on, with a stroke drawn and
  /// its serialize still waiting on a clock that does not move, and `beside`
  /// open after it in the pane.
  async function strokeInDebounce(beside: FileTab[] = []): Promise<void> {
    drawableBoards();
    resetLayout([
      fileTab({
        id: "board", path: BOARD, fileKind: "text", mode: "canvas",
        content: EMPTY, saved: EMPTY, savedMtimeNs: DISK_MTIME_NS,
      }),
      ...beside,
    ]);
    const board = await drawableBoard();
    await board.start();
    await settle();
    vi.useFakeTimers();
    board.stroke({ id: "last-stroke", version: 1 });
    expect(readTab("board")?.content).toBe(EMPTY);
  }

  /// What the next page load's open of `path` offers from the recovery
  /// buffer, over the file as it is on disk. A load's id is fixed when the
  /// load starts, so the entry this one wrote is relabelled as an earlier
  /// load's, which is how the next load reads it.
  function nextOpenOffers(path: string, disk: string): string {
    const raw = localStorage.getItem(bufferKey(path));
    if (raw === null) return "nothing stored";
    localStorage.setItem(bufferKey(path), JSON.stringify({ ...JSON.parse(raw), sessionId: "an-earlier-load" }));
    return divergentBufferOrNull(path, path, disk)?.content ?? "nothing offered";
  }

  const WAYS: [string, () => Promise<void>][] = [
    ["the close-window command", async () => hostCommand("app.window.close")],
    ["the red dot while reconnecting", async () => {
      resetConnectionHealthForTests();
      ui.disconnectBlocking = true;
      hostCommand("app.window.confirmClose");
    }],
    ["the red dot's Close", async () => {
      hostCommand("app.window.confirmClose");
      await settle();
      document.querySelector<HTMLButtonElement>(".actions button.close")!.click();
    }],
    ["a pagehide", async () => void window.dispatchEvent(new Event("pagehide"))],
    ["a beforeunload", async () => void window.dispatchEvent(new Event("beforeunload"))],
  ];

  test.each(WAYS)("%s leaves a drawing's pending stroke for the next open", async (_way, go) => {
    await strokeInDebounce();
    await go();

    expect(nextOpenOffers(BOARD, EMPTY)).toContain("last-stroke");
  });

  /// A stroke waiting as `strokeInDebounce` leaves it, beside a text tab
  /// whose edit waits on its recovery write's debounce.
  async function strokeAndEditInWait(): Promise<void> {
    await strokeInDebounce([fileTab({ id: "a-file", path: "README.md", content: "hello", saved: "hello" })]);
    setTabContent(readTab("a-file")!, "hello, edited");
    await settle();
  }

  const HIDE_CHORD = { key: "H", code: "KeyH", ctrlKey: true, shiftKey: true } as const;

  function runDeckRow(id: string): void {
    allCommands().find((command) => command.id === id)!.run();
  }

  /// A close asks the desktop whether it refuses before it discards; let the
  /// stand-in's answer land. Microtasks only, so a test's fake timers stay put.
  async function desktopAnswered(): Promise<void> {
    for (let i = 0; i < 20; i++) await Promise.resolve();
  }

  function pressAssignedChord(id: string): void {
    assignOverride(id, "Ctrl+Alt+J", "web");
    press({ key: "j", code: "KeyJ", ctrlKey: true, altKey: true });
  }

  const HIDES_AND_CLOSES: [way: string, go: () => Promise<void>, asks: "hide" | "close"][] = [
    ["the red dot's Hide", async () => {
      hostCommand("app.window.confirmClose");
      await settle();
      document.querySelector<HTMLButtonElement>(".actions button.hide")!.click();
    }, "hide"],
    ["the hide chord", async () => void press(HIDE_CHORD), "hide"],
    ["the host's hide command", async () => hostCommand("app.window.hide"), "hide"],
    ["the command deck's Hide window", async () => runDeckRow("app.window.hide"), "hide"],
    ["a chord assigned to Hide window", async () => pressAssignedChord("app.window.hide"), "hide"],
    ["the command deck's Close window", async () => runDeckRow("app.window.close"), "close"],
    ["a chord assigned to Close window", async () => pressAssignedChord("app.window.close"), "close"],
  ];

  test.each(HIDES_AND_CLOSES)(
    "%s leaves a drawing's pending stroke and a text tab's queued edit for the next open",
    async (_way, go, asks) => {
      await strokeAndEditInWait();
      await go();
      await desktopAnswered();

      expect({
        asked: {
          hide: vi.mocked(hideWindowFromCloseConfirm).mock.calls.length,
          close: vi.mocked(requestCloseWindow).mock.calls.length,
        },
        drawing: nextOpenOffers(BOARD, EMPTY),
        text: nextOpenOffers("README.md", "hello"),
      }).toEqual({
        asked: asks === "hide" ? { hide: 1, close: 0 } : { hide: 0, close: 1 },
        drawing: expect.stringContaining("last-stroke"),
        text: "hello, edited",
      });
    },
  );

  test.each(HIDES_AND_CLOSES)(
    "%s discards the window's session before it asks the desktop only where it closes",
    async (_way, go, asks) => {
      await go();
      await desktopAnswered();

      const discard = vi.mocked(discardWindowSession).mock;
      const ask = vi.mocked(requestCloseWindow).mock;
      expect({
        discards: discard.calls,
        // The order the two calls were made in, read where both were made.
        discardedFirst:
          asks === "close" ? (discard.invocationCallOrder[0] ?? Infinity) < ask.invocationCallOrder[0]! : null,
      }).toEqual(asks === "close" ? { discards: [[]], discardedFirst: true } : { discards: [], discardedFirst: null });
    },
  );

  test("the close-window command leaves a text tab's edit whose recovery write is queued", async () => {
    vi.useFakeTimers();
    setTabContent(readTab("a-file")!, "hello, edited");
    await settle();
    hostCommand("app.window.close");

    expect(nextOpenOffers("README.md", "hello")).toBe("hello, edited");
  });
});

describe("a close the desktop refuses on chan's last shown window", () => {
  const REFUSAL =
    "this is chan's last shown window: closing it would quit chan and end 2 other running terminal session(s); show or open another window first";

  const CLOSES: [way: string, go: () => void][] = [
    ["the close-window command", () => hostCommand("app.window.close")],
    ["the command deck's Close window", () => allCommands().find((command) => command.id === "app.window.close")!.run()],
    ["a chord assigned to Close window", () => {
      assignOverride("app.window.close", "Ctrl+Alt+J", "web");
      press({ key: "j", code: "KeyJ", ctrlKey: true, altKey: true });
    }],
  ];

  test.each(CLOSES)("%s discards nothing, closes nothing and shows why", async (_way, go) => {
    vi.mocked(closeWindowRefusal).mockResolvedValueOnce(REFUSAL);
    go();
    await settle();

    expect(closeWindowRefusal).toHaveBeenCalledTimes(1);
    expect(discardWindowSession).not.toHaveBeenCalled();
    expect(requestCloseWindow).not.toHaveBeenCalled();
    expect(ui.status).toBe(REFUSAL);
  });

  test.each(CLOSES)("%s asks first and, with no refusal, discards and closes", async (_way, go) => {
    go();
    await settle();

    const ask = vi.mocked(closeWindowRefusal).mock;
    const discard = vi.mocked(discardWindowSession).mock;
    expect(ask.calls).toHaveLength(1);
    expect(discard.calls).toEqual([[]]);
    expect(requestCloseWindow).toHaveBeenCalledTimes(1);
    expect(ask.invocationCallOrder[0]).toBeLessThan(discard.invocationCallOrder[0]!);
  });
});

describe("closing the last empty pane", () => {
  const REFUSAL = "Show another window before closing chan's last shown window.";
  const CLOSES: [way: string, go: () => void][] = [
    ["Cmd+W", () => hostCommand("app.tab.close")],
    ["Cmd+Shift+W", () => hostCommand("app.window.close")],
    ["Ctrl+D keydown", () => { expect(press({ key: "d", code: "KeyD", ctrlKey: true }).defaultPrevented).toBe(true); }],
  ];

  async function drain(): Promise<void> {
    for (let i = 0; i < 10; i++) await settle();
  }

  afterEach(() => {
    vi.mocked(closeWindowRefusal).mockReset().mockResolvedValue(null);
    consumeLastMovedOutSession();
  });

  test.each(CLOSES)("%s waits for a refusal, keeps the empty window open and can still save", async (_way, go) => {
    await mountStandalone([fileTab()]);
    expect(ui.terminalArmed).toBe(true);
    let answer!: (value: string | null) => void;
    vi.mocked(closeWindowRefusal).mockImplementationOnce(() => new Promise((resolve) => { answer = resolve; }));
    const requests = recordRequests();
    // Queue the empty-window effect in the same turn as the explicit close.
    // It must stay out while the native guard is pending and after refusal.
    resetLayout([]);
    go();
    await drain();

    expect(closeWindowRefusal).toHaveBeenCalledTimes(1);
    expect(requests.filter((r) => r.method === "DELETE" && r.path === "/api/session")).toEqual([]);
    expect(requestCloseWindow).not.toHaveBeenCalled();
    answer(REFUSAL);
    await drain();

    expect(ui.status).toBe(REFUSAL);
    expect(requests.filter((r) => r.method === "DELETE" && r.path === "/api/session")).toEqual([]);
    expect(requestCloseWindow).not.toHaveBeenCalled();
    vi.useFakeTimers();
    const pane = resetLayout([fileTab({ id: "after-refusal", path: "after-refusal.md" })]);
    await settle();
    scheduleSessionSave();
    await vi.advanceTimersByTimeAsync(2_000);
    expect(requests.some((r) => r.method === "PUT" && r.path === "/api/session")).toBe(true);

    await closeTab(pane.id, "after-refusal", { force: true });
    await drain();
    expect(requests.filter((r) => r.method === "DELETE" && r.path === "/api/session")).toHaveLength(1);
    expect(requestCloseWindow).toHaveBeenCalledTimes(1);
  });

  test.each(CLOSES)("%s asks once and discards before closing when allowed", async (_way, go) => {
    await mountStandalone([fileTab()]);
    expect(ui.terminalArmed).toBe(true);
    const events: string[] = [];
    let answer!: (value: string | null) => void;
    vi.mocked(closeWindowRefusal).mockImplementationOnce(() => {
      events.push("guard");
      return new Promise((resolve) => { answer = resolve; });
    });
    vi.mocked(requestCloseWindow).mockImplementationOnce(async () => { events.push("close"); return { ok: true }; });
    const requests = recordRequests((request) => {
      if (request.method === "DELETE" && request.path === "/api/session") events.push("discard");
      return json({});
    });
    resetLayout([]);
    go();
    await drain();

    expect(closeWindowRefusal).toHaveBeenCalledTimes(1);
    expect(events).toEqual(["guard"]);
    expect(requests.filter((r) => r.method === "DELETE" && r.path === "/api/session")).toEqual([]);
    expect(requestCloseWindow).not.toHaveBeenCalled();
    answer(null);
    await drain();
    expect(events).toEqual(["guard", "discard", "close"]);
    expect(requests.filter((r) => r.method === "DELETE" && r.path === "/api/session")).toHaveLength(1);
    expect(requests.find((r) => r.method === "DELETE")?.query.has("moved")).toBe(false);
    expect(requestCloseWindow).toHaveBeenCalledTimes(1);
  });

  test.each([
    ["with a session id", "sess-moved"],
    ["without a session id", undefined],
  ])("preserves a move-out %s and waits for its DELETE", async (_label, session) => {
    const pane = resetLayout([terminalTab({ id: "moving", terminalSessionId: session })]);
    markTerminalMovingOut("moving");
    await closeTab(pane.id, "moving", { force: true });
    isTerminalMoving("moving");
    await settle();
    let answer!: (value: string | null) => void;
    let deleted!: () => void;
    vi.mocked(closeWindowRefusal).mockImplementationOnce(() => new Promise((resolve) => { answer = resolve; }));
    const requests = recordRequests((request) => {
      if (request.method === "DELETE" && request.path === "/api/session") {
        return new Promise((resolve) => { deleted = () => resolve(json({})); });
      }
      return json({});
    });
    try {
      hostCommand("app.tab.close");
      await drain();
      expect(closeWindowRefusal).toHaveBeenCalledTimes(1);
      expect(requests.filter((r) => r.method === "DELETE")).toEqual([]);
      answer(null);
      await drain();
      const deletes = requests.filter((r) => r.method === "DELETE" && r.path === "/api/session");
      expect(deletes).toHaveLength(1);
      expect(deletes[0]!.query.get("moved")).toBe("1");
      expect(deletes[0]!.query.get("session")).toBe(session ?? null);
      expect(requestCloseWindow).not.toHaveBeenCalled();
      deleted();
      await drain();
      expect(requestCloseWindow).toHaveBeenCalledTimes(1);
    } finally {
      answer?.(null);
      await drain();
      deleted?.();
      await drain();
    }
  });

  test("a refused Close pane keeps an already empty armed window open", async () => {
    await mountStandalone([fileTab()]);
    expect(ui.terminalArmed).toBe(true);
    vi.mocked(closeWindowRefusal).mockResolvedValueOnce(REFUSAL);
    const requests = recordRequests();
    resetLayout([]);
    hostCommand("app.pane.kill");
    await drain();

    expect(closeWindowRefusal).toHaveBeenCalledTimes(1);
    expect(ui.status).toBe(REFUSAL);
    expect(discardWindowSession).not.toHaveBeenCalled();
    expect(requests.filter((r) => r.method === "DELETE" && r.path === "/api/session")).toEqual([]);
    expect(requestCloseWindow).not.toHaveBeenCalled();
    vi.useFakeTimers();
    resetLayout([fileTab({ id: "after-refusal", path: "after-refusal.md" })]);
    await settle();
    scheduleSessionSave();
    await vi.advanceTimersByTimeAsync(2_000);
    expect(requests.some((r) => r.method === "PUT" && r.path === "/api/session")).toBe(true);
  });

  test("a refused close preserves the move-out for the next allowed close", async () => {
    const pane = resetLayout([terminalTab({ id: "moving", terminalSessionId: "sess-moved" })]);
    markTerminalMovingOut("moving");
    await closeTab(pane.id, "moving", { force: true });
    isTerminalMoving("moving");
    await settle();
    vi.mocked(closeWindowRefusal).mockResolvedValueOnce(REFUSAL);
    const requests = recordRequests();
    hostCommand("app.tab.close");
    await drain();
    expect(ui.status).toBe(REFUSAL);
    expect(requests.filter((r) => r.method === "DELETE" && r.path === "/api/session")).toEqual([]);
    expect(requestCloseWindow).not.toHaveBeenCalled();

    hostCommand("app.tab.close");
    await drain();
    expect(closeWindowRefusal).toHaveBeenCalledTimes(2);
    const deletes = requests.filter((r) => r.method === "DELETE" && r.path === "/api/session");
    expect(deletes).toHaveLength(1);
    expect(deletes[0]!.query.get("moved")).toBe("1");
    expect(deletes[0]!.query.get("session")).toBe("sess-moved");
    expect(requestCloseWindow).toHaveBeenCalledTimes(1);
  });

  test.each(["tab", "pane"])("a %s arriving while the guard answers keeps the window open", async (arrival) => {
    let answer!: (value: string | null) => void;
    vi.mocked(closeWindowRefusal).mockImplementationOnce(() => new Promise((resolve) => { answer = resolve; }));
    const requests = recordRequests();
    const pane = resetLayout([]);
    await settle();
    hostCommand("app.tab.close");
    await drain();
    expect(closeWindowRefusal).toHaveBeenCalledTimes(1);
    if (arrival === "tab") pane.tabs.push(fileTab({ id: "arrived" }));
    else splitActive("row");
    await settle();
    answer(null);
    await drain();
    expect(hasAnyTab()).toBe(arrival === "tab");
    expect(Object.values(layout.nodes).filter((node) => node.kind === "leaf")).toHaveLength(arrival === "pane" ? 2 : 1);
    expect(requests.filter((r) => r.method === "DELETE" && r.path === "/api/session")).toEqual([]);
    expect(requestCloseWindow).not.toHaveBeenCalled();
  });

  test("browser empty-pane tab close and Ctrl+D remain unhandled", async () => {
    host.desktop = false;
    resetLayout([]);
    await settle();
    const requests = recordRequests();
    hostCommand("app.tab.close");
    expect(press({ key: "d", code: "KeyD", ctrlKey: true }).defaultPrevented).toBe(false);
    await drain();
    expect(closeWindowRefusal).not.toHaveBeenCalled();
    expect(discardWindowSession).not.toHaveBeenCalled();
    expect(requests.filter((r) => r.method === "DELETE")).toEqual([]);
    expect(requestCloseWindow).not.toHaveBeenCalled();
  });
});

describe("Close pane on the window's last pane", () => {
  const REFUSAL =
    "this is chan's last shown window: closing it would quit chan and end 1 other running terminal session(s); show or open another window first";

  // `killActivePaneAsync` chains `closeWindowRefusal`, `closePane` (plus
  // `runTerminalCloseSinks`), and either `closeWindowFromLastPane` or the
  // `finally` empty-window re-check. Each `settle()` is two ticks, so
  // draining several turns ensures an ignored Cancel or an unintended close
  // has surfaced before asserting that nothing closed.
  async function drainPaneClose(turns = 10): Promise<void> {
    for (let i = 0; i < turns; i++) await settle();
  }

  function sessionDeletes(requests: Array<{ method: string; path: string }>): number {
    return requests.filter((request) => request.method === "DELETE" && request.path === "/api/session").length;
  }

  test("collapses a split pane without closing the window when another pane remains", async () => {
    resetLayout([]);
    splitActive("row");
    await settle();
    expect(Object.values(layout.nodes).filter((n) => n.kind === "leaf")).toHaveLength(2);

    hostCommand("app.pane.kill");
    await vi.waitFor(() =>
      expect(Object.values(layout.nodes).filter((n) => n.kind === "leaf")).toHaveLength(1),
    );

    expect(closeWindowRefusal).not.toHaveBeenCalled();
    expect(discardWindowSession).not.toHaveBeenCalled();
    expect(requestCloseWindow).not.toHaveBeenCalled();
  });

  test("closes the window on desktop and mobile when closing the last pane with tabs or empty", async () => {
    hostCommand("app.pane.kill");
    await vi.waitFor(() => expect(requestCloseWindow).toHaveBeenCalledTimes(1));

    expect(hasAnyTab()).toBe(false);
    expect(closeWindowRefusal).toHaveBeenCalledTimes(1);
    expect(discardWindowSession).toHaveBeenCalledWith({ reap: true, movedSession: undefined });

    vi.clearAllMocks();
    resetLayout([]);
    await settle();

    hostCommand("app.pane.kill");
    await vi.waitFor(() => expect(requestCloseWindow).toHaveBeenCalledTimes(1));

    expect(closeWindowRefusal).toHaveBeenCalledTimes(1);
    expect(discardWindowSession).toHaveBeenCalledWith({ reap: true, movedSession: undefined });
  });

  test("refuses before closing any tab when the desktop's last-shown-window guard refuses", async () => {
    vi.mocked(closeWindowRefusal).mockResolvedValueOnce(REFUSAL);

    hostCommand("app.pane.kill");
    await vi.waitFor(() => expect(ui.status).toBe(REFUSAL));

    expect(readTab("a-file")).not.toBeUndefined();
    expect(discardWindowSession).not.toHaveBeenCalled();
    expect(requestCloseWindow).not.toHaveBeenCalled();
  });

  test("keeps the window open when the user cancels a terminal close prompt on the last pane", async () => {
    resetLayout([terminalTab({ id: "live-term", terminalSessionId: "sess-1" })]);
    await settle();
    await seatedGhostty();

    hostCommand("app.pane.kill");
    await vi.waitFor(() =>
      expect(document.querySelector(".modal .title")?.textContent).toContain("Close"),
    );
    document.querySelector<HTMLButtonElement>(".modal .actions button.cancel")!.click();
    await vi.waitFor(() => expect(document.querySelector(".modal .title")).toBeNull());
    await drainPaneClose();

    expect(hasAnyTab()).toBe(true);
    expect(discardWindowSession).not.toHaveBeenCalled();
    expect(requestCloseWindow).not.toHaveBeenCalled();
  });

  test("discards the session and library window, closes the tab, and raises the closed cover on the web", async () => {
    host.desktop = false;
    const closeSpy = vi.spyOn(window, "close").mockImplementation(() => {});

    try {
      hostCommand("app.pane.kill");
      await vi.waitFor(() => expect(windowLifecycle.ended).toBe("closed"));
      await settle();

      expect(hasAnyTab()).toBe(false);
      expect(discardWindowSession).toHaveBeenCalledWith({ reap: true, movedSession: undefined });
      expect(closeCurrentLibraryWindow).toHaveBeenCalledTimes(1);
      expect(requestCloseWindow).not.toHaveBeenCalled();
      expect(closeSpy).toHaveBeenCalledTimes(1);
      expect(document.querySelector('[data-cover="session-ended"] .title')?.textContent).toBe(
        "window closed",
      );
    } finally {
      closeSpy.mockRestore();
    }
  });

  test("still discards an emptied standalone window after a pane close was cancelled while tabs changed", async () => {
    await unmountApp();
    caps.workspace = false;
    ui.terminalArmed = false;
    await mountApp();
    const pane = resetLayout([terminalTab({ id: "live-term", terminalSessionId: "sess-1" })]);
    await settle();
    await seatedGhostty();
    expect(ui.terminalArmed).toBe(true);

    hostCommand("app.pane.kill");
    await vi.waitFor(() =>
      expect(document.querySelector(".modal .title")?.textContent).toContain("Close"),
    );
    // A tab can arrive while the confirmation is open, as from a routed open.
    pane.tabs.push(fileTab({ id: "arrived", path: "README.md", content: "hello", saved: "hello" }));
    await settle();
    document.querySelector<HTMLButtonElement>(".modal .actions button.cancel")!.click();
    await vi.waitFor(() => expect(document.querySelector(".modal .title")).toBeNull());
    await drainPaneClose();
    expect(pane.tabs.map((tab) => tab.id)).toEqual(["live-term", "arrived"]);
    expect(requestCloseWindow).not.toHaveBeenCalled();

    // Hold the save debounce: only the empty-window effect may discard here.
    vi.useFakeTimers();
    const saved = { layout: { k: "l", t: [{ k: "t", n: "Terminal" }] } };
    await api.putSession(saved);
    expect(await api.getSession()).toEqual(saved);

    await closeTab(pane.id, "live-term", { force: true });
    await settle();
    expect(await api.getSession()).toEqual(saved);
    await closeTab(pane.id, "arrived");
    await settle();

    expect(hasAnyTab()).toBe(false);
    expect(await api.getSession(), "the emptied window no longer has a saved session").toBeNull();
    expect(requestCloseWindow).toHaveBeenCalledTimes(1);
  });

  test("closes a standalone desktop window exactly once after its last pane closes", async () => {
    await unmountApp();
    caps.workspace = false;
    ui.terminalArmed = false;
    await mountApp();
    resetLayout([fileTab({ id: "a-file", path: "README.md", content: "hello", saved: "hello" })]);
    await settle();
    expect(ui.terminalArmed).toBe(true);
    vi.clearAllMocks();
    const requests = recordRequests(() => json({}));

    hostCommand("app.pane.kill");
    await vi.waitFor(() => expect(requestCloseWindow).toHaveBeenCalled());
    for (let i = 0; i < 6; i++) await settle();

    expect(hasAnyTab()).toBe(false);
    expect(discardWindowSession).toHaveBeenCalledTimes(1);
    expect(discardWindowSession).toHaveBeenCalledWith({ reap: true, movedSession: undefined });
    expect(requests.filter((request) => request.method === "DELETE" && request.path === "/api/session")).toHaveLength(0);
    expect(requestCloseWindow).toHaveBeenCalledTimes(1);
  });

  test("closes an emptied standalone desktop window after its pane-close prompt is cancelled", async () => {
    await unmountApp();
    caps.workspace = false;
    ui.terminalArmed = false;
    await mountApp();
    resetLayout([terminalTab({ id: "live-term", terminalSessionId: "sess-1" })]);
    await settle();
    await seatedGhostty();
    expect(ui.terminalArmed).toBe(true);
    vi.clearAllMocks();
    const requests = recordRequests(() => json({}));

    hostCommand("app.pane.kill");
    await vi.waitFor(() =>
      expect(document.querySelector(".modal .title")?.textContent).toContain("Close"),
    );
    removeExplicitlyClosedTerminalTab("live-term");
    for (let i = 0; i < 3; i++) await settle();
    expect(hasAnyTab()).toBe(false);
    expect(requestCloseWindow).not.toHaveBeenCalled();

    document.querySelector<HTMLButtonElement>(".modal .actions button.cancel")!.click();
    await vi.waitFor(() => expect(document.querySelector(".modal .title")).toBeNull());
    for (let i = 0; i < 6; i++) await settle();

    expect(discardWindowSession).not.toHaveBeenCalled();
    expect(requests.filter((request) => request.method === "DELETE" && request.path === "/api/session")).toHaveLength(1);
    expect(requestCloseWindow).toHaveBeenCalledTimes(1);
  });

  test("closes an emptied standalone desktop window once when two pane closes were in flight", async () => {
    await mountStandalone([terminalTab({ id: "live-term", terminalSessionId: "sess-1" })]);
    await seatedGhostty();
    expect(ui.terminalArmed).toBe(true);
    const requests = recordRequests(() => json({}));

    hostCommand("app.pane.kill");
    hostCommand("app.pane.kill");
    await vi.waitFor(() => expect(closeWindowRefusal).toHaveBeenCalledTimes(2));
    await vi.waitFor(() =>
      expect(document.querySelector(".modal .title")?.textContent).toContain("Close"),
    );
    await drainPaneClose();

    removeExplicitlyClosedTerminalTab("live-term");
    await drainPaneClose(4);
    expect(hasAnyTab()).toBe(false);
    expect(sessionDeletes(requests)).toBe(0);
    expect(requestCloseWindow).not.toHaveBeenCalled();

    document.querySelector<HTMLButtonElement>(".modal .actions button.cancel")!.click();
    await vi.waitFor(() => expect(document.querySelector(".modal .title")).toBeNull());
    await drainPaneClose();

    expect(discardWindowSession).not.toHaveBeenCalled();
    expect(sessionDeletes(requests)).toBe(1);
    expect(requestCloseWindow).toHaveBeenCalledTimes(1);
  });

  test("keeps an emptied workspace desktop window open after its pane-close prompt is cancelled", async () => {
    resetLayout([terminalTab({ id: "live-term", terminalSessionId: "sess-1" })]);
    await settle();
    await seatedGhostty();
    expect(caps.workspace).toBe(true);
    expect(ui.terminalArmed).toBe(false);
    // The workspace guard must still hold if a stale arming flag is present.
    ui.terminalArmed = true;
    vi.clearAllMocks();
    const requests = recordRequests(() => json({}));

    hostCommand("app.pane.kill");
    await vi.waitFor(() =>
      expect(document.querySelector(".modal .title")?.textContent).toContain("Close"),
    );
    removeExplicitlyClosedTerminalTab("live-term");
    await drainPaneClose(4);
    expect(hasAnyTab()).toBe(false);

    document.querySelector<HTMLButtonElement>(".modal .actions button.cancel")!.click();
    await vi.waitFor(() => expect(document.querySelector(".modal .title")).toBeNull());
    await drainPaneClose();

    expect(discardWindowSession).not.toHaveBeenCalled();
    expect(sessionDeletes(requests)).toBe(0);
    expect(requestCloseWindow).not.toHaveBeenCalled();
  });

  test("does not close twice when a second pane close refuses after the first closes", async () => {
    await mountStandalone([fileTab({ id: "local", path: "README.md", content: "hello", saved: "hello" })]);
    const requests = recordRequests(() => json({}));
    let refuseSecond!: (value: string) => void;
    vi.mocked(closeWindowRefusal)
      .mockResolvedValueOnce(null)
      .mockImplementationOnce(() => new Promise((resolve) => { refuseSecond = resolve; }));

    hostCommand("app.pane.kill");
    hostCommand("app.pane.kill");
    await vi.waitFor(() => expect(closeWindowRefusal).toHaveBeenCalledTimes(2));
    await vi.waitFor(() => expect(requestCloseWindow).toHaveBeenCalledTimes(1));
    refuseSecond(REFUSAL);
    await drainPaneClose();

    expect(discardWindowSession).toHaveBeenCalledTimes(1);
    expect(sessionDeletes(requests)).toBe(0);
    expect(requestCloseWindow).toHaveBeenCalledTimes(1);
  });

  test("closes an emptied window in a later pane-close wave on the same mount", async () => {
    await mountStandalone([fileTab({ id: "first", path: "README.md", content: "hello", saved: "hello" })]);
    const requests = recordRequests(() => json({}));

    hostCommand("app.pane.kill");
    await vi.waitFor(() => expect(requestCloseWindow).toHaveBeenCalledTimes(1));
    await drainPaneClose();
    expect(discardWindowSession).toHaveBeenCalledTimes(1);

    resetLayout([terminalTab({ id: "second", terminalSessionId: "sess-2" })]);
    await settle();
    await seatedGhostty();
    vi.clearAllMocks();

    hostCommand("app.pane.kill");
    await vi.waitFor(() =>
      expect(document.querySelector(".modal .title")?.textContent).toContain("Close"),
    );
    removeExplicitlyClosedTerminalTab("second");
    await drainPaneClose(4);
    expect(hasAnyTab()).toBe(false);
    expect(sessionDeletes(requests)).toBe(0);

    document.querySelector<HTMLButtonElement>(".modal .actions button.cancel")!.click();
    await vi.waitFor(() => expect(document.querySelector(".modal .title")).toBeNull());
    await drainPaneClose();

    expect(discardWindowSession).not.toHaveBeenCalled();
    expect(sessionDeletes(requests)).toBe(1);
    expect(requestCloseWindow).toHaveBeenCalledTimes(1);
  });

  test("keeps a standalone desktop window emptied by a remote apply open after a refused pane close", async () => {
    await mountStandalone([fileTab({ id: "local", path: "README.md", content: "hello", saved: "hello" })]);
    expect(ui.terminalArmed).toBe(true);
    const requests = recordRequests(() => json({}));
    const getSession = vi.spyOn(api, "getSession").mockResolvedValue({
      layout: { k: "l", t: [{ k: "t", n: "not yet connected" }] },
    });
    try {
      __testSetBootstrapHydrated(true);
      stopSessionSyncRefetch();
      vi.useFakeTimers();
      onWatchEvent({ kind: "session_changed", w: sessionWindowId(), client: "peer-client" });
      await vi.advanceTimersByTimeAsync(500);
      await settle();
      await vi.advanceTimersByTimeAsync(1_000);
      await settle();
      vi.useRealTimers();
      expect(getSession).toHaveBeenCalled();
      expect(hasAnyTab()).toBe(false);
      expect(sessionDeletes(requests)).toBe(0);
      expect(requestCloseWindow).not.toHaveBeenCalled();

      vi.mocked(closeWindowRefusal).mockResolvedValueOnce(REFUSAL);
      hostCommand("app.pane.kill");
      await vi.waitFor(() => expect(ui.status).toBe(REFUSAL));
      await drainPaneClose();

      expect(discardWindowSession).not.toHaveBeenCalled();
      expect(sessionDeletes(requests)).toBe(0);
      expect(requestCloseWindow).not.toHaveBeenCalled();
    } finally {
      vi.useRealTimers();
      getSession.mockRestore();
    }
  });

  test("keeps an unarmed empty standalone desktop window open after a refused pane close", async () => {
    await mountStandalone([], { armed: false });
    expect(ui.terminalArmed).toBe(false);
    expect(hasAnyTab()).toBe(false);
    const requests = recordRequests(() => json({}));
    vi.mocked(closeWindowRefusal).mockResolvedValueOnce(REFUSAL);

    hostCommand("app.pane.kill");
    await vi.waitFor(() => expect(ui.status).toBe(REFUSAL));
    await drainPaneClose();

    expect(discardWindowSession).not.toHaveBeenCalled();
    expect(sessionDeletes(requests)).toBe(0);
    expect(requestCloseWindow).not.toHaveBeenCalled();
  });

  test("keeps an emptied browser standalone window open after its pane-close prompt is cancelled", async () => {
    host.desktop = false;
    const closeSpy = vi.spyOn(window, "close").mockImplementation(() => {});
    try {
      await mountStandalone([terminalTab({ id: "live-term", terminalSessionId: "sess-1" })]);
      await seatedGhostty();
      expect(ui.terminalArmed).toBe(true);
      const requests = recordRequests(() => json({}));

      hostCommand("app.pane.kill");
      await vi.waitFor(() =>
        expect(document.querySelector(".modal .title")?.textContent).toContain("Close"),
      );
      removeExplicitlyClosedTerminalTab("live-term");
      await drainPaneClose(4);
      expect(hasAnyTab()).toBe(false);

      document.querySelector<HTMLButtonElement>(".modal .actions button.cancel")!.click();
      await vi.waitFor(() => expect(document.querySelector(".modal .title")).toBeNull());
      await drainPaneClose();

      expect(discardWindowSession).not.toHaveBeenCalled();
      expect(sessionDeletes(requests)).toBe(0);
      expect(requestCloseWindow).not.toHaveBeenCalled();
      expect(closeCurrentLibraryWindow).not.toHaveBeenCalled();
      expect(closeSpy).not.toHaveBeenCalled();
      expect(windowLifecycle.ended).toBeNull();
    } finally {
      closeSpy.mockRestore();
    }
  });
});

