// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

vi.mock("./terminal/backend", async (importOriginal) =>
  (await import("./__tests__/ghosttyTab")).ghosttyBackendModule(importOriginal));
const caps = vi.hoisted(() => ({ workspace: true }));
vi.mock("./state/windowCaps", async (importOriginal) => {
  const actual = await importOriginal<typeof import("./state/windowCaps")>();
  Object.assign(caps, actual.windowCaps);
  return { ...actual, windowCaps: caps };
});
vi.mock("./api/libraryCommand", async (importOriginal) => ({
  ...(await importOriginal<typeof import("./api/libraryCommand")>()),
  closeCurrentLibraryWindow: vi.fn(async () => {}),
}));

import { hostCommand, mountApp, press, settle, stubAppEnvironment, unmountApp } from "./__tests__/app";
import { json, recordRequests } from "./__tests__/fetch";
import { seatedGhostty } from "./__tests__/ghosttyTab";
import { fileTab, resetLayout, terminalTab } from "./__tests__/tabs";
import { sessionWindowId } from "./api/client";
import { resetHostVocabularyForTests } from "./api/nativeVocabulary";
import { allCommands } from "./state/commands";
import { closeConfirmState, resolveCloseConfirm } from "./state/closeConfirm.svelte";
import { resolveConfirm } from "./state/confirm.svelte";
import { assignOverride, hydrateOverrides } from "./state/keymapOverrides.svelte";
import { __testResetHashWriteBudget, __testResetSessionDiscarded, __testResetSessionWrites, __testSetBootstrapHydrated, clearRemoteApplyEmptyWindow, flushSessionSaveOnExit, isWindowDiscardedByLibrary, onWatchEvent, persistStateToHash, scheduleSessionSave, searchPanel, ui } from "./state/store.svelte";
import { closeTab, hasAnyTab, layout, removeExplicitlyClosedTerminalTab } from "./state/tabs.svelte";
import { resetConnectionHealthForTests } from "./state/connectionHealth.svelte";
import { __resetWindowLifecycle, windowLifecycle } from "./state/windowLifecycle.svelte";

stubAppEnvironment();
let failure = true;
let nativeCloses = 0;
let mobileReturns = 0;
let stored: unknown = null;
let requests: ReturnType<typeof recordRequests>;
let mode: string;
let navigationAnswer: Promise<void> | null;

async function drain(): Promise<void> {
  for (let i = 0; i < 15; i++) await settle();
}

beforeEach(() => {
  failure = true;
  navigationAnswer = null;
  __testResetHashWriteBudget();
  __testResetSessionDiscarded();
  __testResetSessionWrites();
  nativeCloses = 0;
  mobileReturns = 0;
  stored = null;
  caps.workspace = true;
  resetHostVocabularyForTests();
  Object.defineProperty(window, "__TAURI_INTERNALS__", {
    configurable: true,
    value: { invoke: async (cmd: string) => {
      if (cmd === "native_vocabulary") return { commands: mode.startsWith("mobile") ? ["mobile_back_to_computers"] : [] };
      if (cmd === "close_window_refusal") return null;
      if (cmd === "request_close_window") {
        nativeCloses += 1;
        if (mode === "mobile fallback") throw "Command request_close_window not allowed by ACL";
        if (failure) throw "  destroy failed  ";
      }
      if (cmd === "mobile_back_to_computers") {
        mobileReturns += 1;
        const answer = navigationAnswer;
        navigationAnswer = null;
        await answer;
        if (failure) throw "  navigation failed  ";
      }
    } },
  });
});

afterEach(async () => {
  vi.useRealTimers();
  hydrateOverrides(undefined);
  resolveCloseConfirm("cancel");
  resolveConfirm(false);
  ui.disconnectBlocking = false;
  ui.terminalArmed = false;
  __resetWindowLifecycle();
  resetConnectionHealthForTests();
  await unmountApp();
  delete (window as Window & { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
  __testResetSessionDiscarded();
  __testResetSessionWrites();
  clearRemoteApplyEmptyWindow();
  vi.restoreAllMocks();
});

const callers = [
  "empty tab close", "empty window close", "Ctrl+D", "last pane close",
  "standalone empty effect", "cancelled pane prompt", "window command",
  "command deck", "assigned chord", "red dot empty", "red dot covered", "close prompt",
] as const;

describe.each(["desktop", "mobile non-ACL", "mobile fallback"])("failed close on %s", (surface) => {
  test.each(callers)("%s resumes saving and can be closed again", async (caller) => {
    mode = surface;
    caps.workspace = caller !== "standalone empty effect" && caller !== "cancelled pane prompt";
    ui.terminalArmed = false;
    await mountApp();
    const pane = resetLayout(caller === "cancelled pane prompt"
      ? [terminalTab({ id: "live-term", terminalSessionId: "sess-1" })]
      : [fileTab({ id: "first", path: "README.md", content: "hello", saved: "hello" })]);
    await drain();
    if (caller === "cancelled pane prompt") await seatedGhostty();
    requests = recordRequests((request) => {
      if (request.path === "/api/session") {
        if (request.method === "DELETE") stored = null;
        if (request.method === "PUT") stored = request.body;
        if (request.method === "GET") return stored ? json(stored) : new Response(null, { status: 204 });
      }
      return json({});
    });
    if (caller.startsWith("empty") || caller === "Ctrl+D" || caller === "red dot empty") resetLayout([]);
    if (caller === "red dot covered") ui.disconnectBlocking = true;
    switch (caller) {
      case "empty tab close": hostCommand("app.tab.close"); break;
      case "empty window close":
      case "window command": hostCommand("app.window.close"); break;
      case "Ctrl+D": press({ key: "d", code: "KeyD", ctrlKey: true }); break;
      case "last pane close": hostCommand("app.pane.kill"); break;
      case "standalone empty effect": await closeTab(pane.id, "first", { force: true }); break;
      case "cancelled pane prompt":
        hostCommand("app.pane.kill");
        await vi.waitFor(() => expect(document.querySelector(".modal .title")?.textContent).toContain("Close"));
        removeExplicitlyClosedTerminalTab("live-term");
        await drain();
        resolveConfirm(false);
        break;
      case "command deck": allCommands().find((command) => command.id === "app.window.close")!.run(); break;
      case "assigned chord":
        assignOverride("app.window.close", "Ctrl+Alt+J");
        press({ key: "j", code: "KeyJ", ctrlKey: true, altKey: true });
        break;
      case "red dot empty":
      case "red dot covered": hostCommand("app.window.confirmClose"); break;
      case "close prompt":
        hostCommand("app.window.confirmClose");
        await drain();
        expect(closeConfirmState.open).toBe(true);
        document.querySelector<HTMLButtonElement>(".actions button.close")!.click();
        break;
    }
    await drain();
    expect(nativeCloses).toBe(1);
    expect(requests.filter((r) => r.path === "/api/session" && r.method === "DELETE")).toHaveLength(1);
    expect(stored).toBeNull();
    expect(ui.status).toBe(`Window could not be closed: ${surface === "mobile fallback" ? "navigation failed" : "destroy failed"}; its terminals may have ended; saving continues.`);
    expect(closeConfirmState.open).toBe(false);
    expect(windowLifecycle.ended).toBeNull();
    expect(mobileReturns).toBe(surface === "mobile fallback" ? 1 : 0);

    ui.disconnectBlocking = false;
    resetLayout([fileTab({ id: "after-failure", path: "after-failure.md" })]);
    await drain();
    vi.useFakeTimers();
    __testSetBootstrapHydrated(true);
    layout.focusColor = "green";
    scheduleSessionSave();
    await vi.advanceTimersByTimeAsync(750);
    expect(requests.filter((r) => r.path === "/api/session" && r.method === "PUT")).toHaveLength(1);
    expect(JSON.stringify(stored)).toContain("after-failure.md");
    expect(requests.filter((r) => r.path === "/api/session" && r.method === "DELETE")).toHaveLength(1);
    expect(hasAnyTab()).toBe(true);

    failure = false;
    hostCommand("app.window.close");
    await drain();
    expect(nativeCloses).toBe(2);
    expect(stored).toBeNull();
    expect(requests.filter((r) => r.path === "/api/session" && r.method === "DELETE")).toHaveLength(2);
    layout.focusColor = "orange";
    scheduleSessionSave();
    await vi.advanceTimersByTimeAsync(750);
    expect(requests.filter((r) => r.path === "/api/session" && r.method === "PUT")).toHaveLength(1);
  });
});

describe("discard and failed-close ordering", () => {
  async function mountRecordedWindow(standalone = false): Promise<ReturnType<typeof resetLayout>> {
    mode = standalone ? "desktop" : "mobile fallback";
    caps.workspace = !standalone;
    ui.terminalArmed = false;
    await mountApp();
    const pane = resetLayout([fileTab({ id: "first", path: "README.md", content: "hello", saved: "hello" })]);
    await drain();
    if (standalone) expect(ui.terminalArmed).toBe(true);
    requests = recordRequests((request) => {
      if (request.path === "/api/session") {
        if (request.method === "DELETE") stored = null;
        if (request.method === "PUT") stored = request.body;
        if (request.method === "GET") return json(stored);
      }
      return json({});
    });
    return pane;
  }

  test.each(["before", "after"])("a library discard %s the failed close answer permanently stops saving", async (order) => {
    await mountRecordedWindow();
    // A busy tab can use the history budget before its close; cleanup must
    // still remove the old layout immediately even while time is stopped.
    const now = performance.now();
    vi.spyOn(performance, "now").mockReturnValue(now);
    for (let i = 0; i < 90; i++) {
      layout.focusColor = i % 2 === 0 ? "green" : "blue";
      persistStateToHash();
    }
    expect(new URLSearchParams(window.location.hash.slice(1)).has("s")).toBe(true);
    let answer!: () => void;
    navigationAnswer = new Promise((resolve) => { answer = resolve; });
    hostCommand("app.window.close");
    await drain();
    expect(nativeCloses).toBe(1);
    expect(mobileReturns).toBe(1);
    const discardFrame = () => onWatchEvent({ type: "window_command", window_id: sessionWindowId(), command: "window_discarded" });
    if (order === "before") {
      discardFrame();
      await drain();
    }
    answer();
    await drain();
    if (order === "after") {
      expect(ui.status).toContain("saving continues");
      discardFrame();
      await drain();
    }
    expect(ui.status).toBe("Window could not be closed: navigation failed; its terminals may have ended; this window was discarded.");
    expect(isWindowDiscardedByLibrary()).toBe(true);
    vi.useFakeTimers();
    __testSetBootstrapHydrated(true);
    layout.focusColor = "green";
    scheduleSessionSave();
    await vi.advanceTimersByTimeAsync(750);
    const writes = vi.spyOn(Storage.prototype, "setItem");
    flushSessionSaveOnExit();
    expect(writes).not.toHaveBeenCalled();
    expect(requests.filter((r) => r.path === "/api/session" && r.method === "PUT")).toHaveLength(0);
    expect(requests.filter((r) => r.path === "/api/session" && r.method === "DELETE")).toHaveLength(1);
    expect(new URLSearchParams(window.location.hash.slice(1)).has("s")).toBe(false);
    expect(stored).toBeNull();
  });

  test("search details do not close a recovered standalone window again", async () => {
    const pane = await mountRecordedWindow(true);
    await closeTab(pane.id, "first", { force: true });
    await drain();
    expect(nativeCloses).toBe(1);
    expect(ui.status).toContain("saving continues");
    searchPanel.inspectorOpen = !searchPanel.inspectorOpen;
    await drain();
    expect(nativeCloses).toBe(1);
    expect(requests.filter((r) => r.path === "/api/session" && r.method === "DELETE")).toHaveLength(1);
  });
});
