// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import {
  __testApplyTreeExpandedReloadSnapshot,
  __testReadLayoutReloadSnapshot,
  __testSetBootstrapHydrated,
  __testResetSessionDiscarded,
  __testApplyOverlaysFromHash,
  browserSelection,
  closeEmptiedWindow,
  discardWindowSession,
  fileOps,
  graphReloadSignal,
  onWatchEvent,
  raiseUploadPicker,
  raiseReplacePicker,
  openFsGraphForDirectory,
  openFsGraphForFile,
  persistStateToHash,
  persistTreeExpanded,
  resolveSpawnContext,
  revealPathInBrowser,
  scheduleSessionSave,
  searchPanel,
  tree,
  treeExpanded,
  fbTreeInstances,
  ensureFbTreeInstance,
  fbTreeInstance,
  fbActivateInstance,
  fbActiveInstanceId,
  disposeFbTreeInstance,
  fbDirSubscriberCount,
  expandAllFoldersForInstance,
  collapseAllFoldersForInstance,
  revealAndSelect,
} from "./store.svelte";
import {
  activePane,
  layout,
  tabFocusPulse,
  paneMode,
  closeFileTabAfterMove,
  closeTab,
  consumeLastMovedOutSession,
  isTerminalMoving,
  markTerminalMovingOut,
  removeExplicitlyClosedTerminalTab,
  reproveRestoredPrompt,
  resolvePromptCancelled,
  type BrowserTab,
  type DashboardTab,
  type FileTab,
  type GraphTab,
  type LeafNode,
  type Tab,
  type TerminalTab,
} from "./tabs.svelte";
import { richPrompt } from "./richPrompt.svelte";
import {
  surveyFor,
  surveyState,
} from "./survey.svelte";
import type { TreeEntry } from "../api/types";
import * as desktopApi from "../api/desktop";
import * as mediaOpen from "./mediaOpen";
import { fileTab } from "../__tests__/tabs";
import { disposeUploadRequests, uploadRequestState } from "./uploadRequest.svelte";
import { draftPath } from "../__tests__/drafts";
import { resetHostVocabularyForTests } from "../api/nativeVocabulary";

describe("command upload activation", () => {
  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
    document.querySelectorAll('input[type="file"]').forEach((input) => input.remove());
  });

  test.each([false, undefined])("an inactive or absent activation (%s) never attempts a chooser", (active) => {
    window.history.replaceState(null, "", "/?w=window-a");
    vi.stubGlobal("navigator", Object.create(navigator, {
      userActivation: { value: active === undefined ? undefined : { isActive: active } },
    }));
    const click = vi.spyOn(HTMLInputElement.prototype, "click").mockImplementation(() => {});
    const upload = vi.spyOn(fileOps, "uploadFilesTo").mockResolvedValue();

    onWatchEvent({ type: "window_command", window_id: "window-a", command: "upload", path: "notes", root: "workspace" });

    expect(click, "an unattended command must wait for Choose files").not.toHaveBeenCalled();
    expect(upload).not.toHaveBeenCalled();
  });

  test("reads live activation and clicks synchronously in the same dispatch", () => {
    window.history.replaceState(null, "", "/?w=window-a");
    const events: string[] = [];
    vi.stubGlobal("navigator", Object.create(navigator, {
      userActivation: { value: { get isActive() { events.push("read"); return true; } } },
    }));
    vi.spyOn(HTMLInputElement.prototype, "click").mockImplementation(() => { events.push("click"); });

    onWatchEvent({ type: "window_command", window_id: "window-a", command: "upload", path: "notes", root: "workspace" });

    expect(events).toEqual(["read", "click"]);
  });
});

function setTerminalLayout(tab: Partial<TerminalTab> = {}): void {
  const terminal: TerminalTab = {
    kind: "terminal",
    id: "term-1",
    title: "Terminal",
    createdAt: 1,
    broadcastEnabled: false,
    broadcastTargetIds: [],
    ...tab,
  };
  const pane: LeafNode = {
    kind: "leaf",
    id: "pane-test",
    tabs: [terminal],
    activeTabId: terminal.id,
  };
  layout.rootId = pane.id;
  layout.activePaneId = pane.id;
  layout.nodes = { [pane.id]: pane };
}

/// Add a durable (non-terminal) tab to the active pane so the window persists
/// even when its terminal carries no reattachable session. A terminal-only
/// window persists only when its terminal has a live tsid to reattach; a
/// tsid-less terminal-only window serializes to null (deleted, not saved), so
/// tests that expect a PUT without a tsid need this.
function addDashboardTab(id = "dash-1"): void {
  const dashboard: DashboardTab = { kind: "dashboard", id, title: "Dashboard" };
  activePane().tabs.push(dashboard);
}

afterEach(() => {
  disposeUploadRequests();
  __testSetBootstrapHydrated(true);
  __testResetSessionDiscarded();
  const pane: LeafNode = {
    kind: "leaf",
    id: "pane-reset",
    tabs: [],
    activeTabId: null,
  };
  layout.rootId = pane.id;
  layout.activePaneId = pane.id;
  layout.nodes = { [pane.id]: pane };
  searchPanel.open = false;
  searchPanel.inspectorOpen = false;
  searchPanel.query = "";
  graphReloadSignal.nonce = 0;
  browserSelection.path = null;
  browserSelection.showWorkspace = false;
  tree.loadedDirs = {};
  tree.loadingDirs = {};
  tree.dirErrors = {};
  tree.entries = [];
  tree.error = null;
  tree.rootUnavailable = false;
  treeExpanded.map = { "": true };
  fbTreeInstances.byId = {};
  richPrompt.byTab = {};
  surveyState.byTab = {};
  surveyState.windowWide = null;
  window.sessionStorage.clear();
  window.history.replaceState(null, "", "/");
});

test("tunnel triggers forward the half-close advertisement by behavior", async () => {
  window.history.replaceState(null, "", "/?w=window-a");
  const tauriWindow = window as unknown as {
    __TAURI__?: { core: { invoke: ReturnType<typeof vi.fn> } };
  };
  tauriWindow.__TAURI__ = { core: { invoke: vi.fn() } };
  const openSpy = vi
    .spyOn(desktopApi, "openReverseTunnel")
    .mockResolvedValue();
  const fields = {
    tunnel_id: "tun-test",
    proto: "tcp",
    bind_addr: "127.0.0.1",
    desktop_port: 4100,
    devserver_port: 4200,
  };

  try {
    onWatchEvent({
      type: "window_command",
      window_id: "window-a",
      command: "tunnel_open",
      ...fields,
      half_close: true,
    });
    onWatchEvent({
      type: "window_command",
      window_id: "window-a",
      command: "tunnel_open",
      ...fields,
      half_close: false,
    });
    onWatchEvent({
      type: "window_command",
      window_id: "window-a",
      command: "tunnel_open",
      ...fields,
    });

    await vi.waitFor(() => expect(openSpy).toHaveBeenCalledTimes(3));
    expect(openSpy.mock.calls.map(([payload]) => payload)).toEqual([
      { ...fields, half_close: true },
      { ...fields, half_close: false },
      { ...fields, half_close: false },
    ]);
  } finally {
    openSpy.mockRestore();
    delete tauriWindow.__TAURI__;
  }
});

describe("session persistence bootstrap guard", () => {
  test("does not save a tsid-less layout while bootstrap hydration is pending", async () => {
    vi.useFakeTimers();
    const fetchSpy = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(null, {
        status: 204,
      }),
    );
    setTerminalLayout({ terminalSessionId: undefined });
    // Pair the terminal with a durable tab so the window persists (a
    // terminal-only window is ephemeral and would DELETE rather than PUT).
    addDashboardTab();

    __testSetBootstrapHydrated(false);
    scheduleSessionSave();
    await vi.runAllTimersAsync();
    expect(fetchSpy).not.toHaveBeenCalled();

    activeTerminal().terminalSessionId = "term_after_hydrate";
    __testSetBootstrapHydrated(true);
    scheduleSessionSave();
    await vi.runAllTimersAsync();

    expect(fetchSpy).toHaveBeenCalledTimes(1);
    const [, init] = fetchSpy.mock.calls[0]!;
    expect(init?.method).toBe("PUT");
    expect(String(init?.body)).toContain("term_after_hydrate");

    fetchSpy.mockRestore();
    vi.useRealTimers();
  });

  test("deletes the session blob when the window empties out instead of saving null", async () => {
    vi.useFakeTimers();
    const fetchSpy = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(null, { status: 204 }),
    );
    __testSetBootstrapHydrated(true);

    // 1) Window has durable content (a dashboard tab) plus a toggled folder:
    //    persists a layout payload via PUT.
    setTerminalLayout({ terminalSessionId: "term_alive" });
    addDashboardTab();
    treeExpanded.map = { "": true, docs: true };
    scheduleSessionSave();
    await vi.runAllTimersAsync();
    expect(fetchSpy).toHaveBeenCalledTimes(1);
    expect(fetchSpy.mock.calls[0]![1]?.method).toBe("PUT");

    // 2) User closes all tabs -- layout serializes to null. Even though a
    //    folder is still expanded, the now-empty window must DELETE its
    //    blob (not write a treeExpanded-only / null payload) so it stops
    //    appearing as a saved window.
    const empty: LeafNode = { kind: "leaf", id: "p-empty", tabs: [], activeTabId: null };
    layout.rootId = empty.id;
    layout.activePaneId = empty.id;
    layout.nodes = { [empty.id]: empty };
    scheduleSessionSave();
    await vi.runAllTimersAsync();

    expect(fetchSpy).toHaveBeenCalledTimes(2);
    const [url, init] = fetchSpy.mock.calls[1]!;
    expect(init?.method).toBe("DELETE");
    expect(String(url)).toContain("/api/session");

    fetchSpy.mockRestore();
    vi.useRealTimers();
  });

  test("a terminal-only window persists its blob (live tsid reattaches; tsid-less keeps the structure for fresh shells)", async () => {
    vi.useFakeTimers();
    const fetchSpy = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(null, { status: 204 }),
    );
    __testSetBootstrapHydrated(true);

    // 1) Durable window (a terminal alongside a dashboard) persists via PUT.
    setTerminalLayout({ terminalSessionId: "term_live" });
    addDashboardTab();
    treeExpanded.map = { "": true, docs: true };
    scheduleSessionSave();
    await vi.runAllTimersAsync();
    expect(fetchSpy.mock.calls.at(-1)?.[1]?.method).toBe("PUT");

    // 2) Remove the durable tab, leaving only the LIVE terminal. Its tsid
    //    reattaches the surviving PTY on a close->reopen, so a terminal-only
    //    window IS durable now: it PUTs the on-disk blob (carrying the tsid)
    //    instead of deleting it. This is the standalone-terminal reconnect fix
    //    -- the old code deleted here, which is why reconnect spawned fresh shells.
    const pane = activePane();
    pane.tabs = pane.tabs.filter((t) => t.kind === "terminal");
    pane.activeTabId = pane.tabs[0]?.id ?? null;
    scheduleSessionSave();
    await vi.runAllTimersAsync();
    {
      const [url, init] = fetchSpy.mock.calls.at(-1)!;
      expect(init?.method).toBe("PUT");
      expect(String(url)).toContain("/api/session");
    }

    // 3) The terminal's session ends (tsid cleared): nothing to reattach, but
    //    the pane STRUCTURE is still worth keeping, so the window PUTs its blob
    //    (without session ids) and restores with a FRESH shell instead of coming
    //    back empty. A truly empty window (no panes/tabs) still deletes -- covered
    //    by the empty-window test above.
    const term = activePane().tabs[0] as TerminalTab;
    term.terminalSessionId = undefined;
    scheduleSessionSave();
    await vi.runAllTimersAsync();
    {
      const [url, init] = fetchSpy.mock.calls.at(-1)!;
      expect(init?.method).toBe("PUT");
      expect(String(url)).toContain("/api/session");
    }

    fetchSpy.mockRestore();
    vi.useRealTimers();
  });

  test("discardWindowSession deletes the blob synchronously and suppresses later saves", async () => {
    vi.useFakeTimers();
    const fetchSpy = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(null, { status: 204 }),
    );
    __testSetBootstrapHydrated(true);

    // A live terminal window that would otherwise persist (PUT + snapshot).
    setTerminalLayout({ terminalSessionId: "term_live" });
    scheduleSessionSave();
    await vi.runAllTimersAsync();
    expect(JSON.stringify(__testReadLayoutReloadSnapshot())).toContain("term_live");
    fetchSpy.mockClear();

    // Discard intent: an immediate keepalive DELETE (the server's reap trigger)
    // and the sessionStorage mirror cleared -- no waiting on the debounce or a
    // `pagehide` a buried window may never fire.
    discardWindowSession();
    const [url, init] = fetchSpy.mock.calls.at(-1)!;
    expect(init?.method).toBe("DELETE");
    expect((init as RequestInit)?.keepalive).toBe(true);
    expect(String(url)).toContain("/api/session");
    expect(__testReadLayoutReloadSnapshot()).toBeNull();

    // A later save is suppressed: the window stays discarded, no PUT resurrects
    // the blob.
    fetchSpy.mockClear();
    scheduleSessionSave();
    await vi.runAllTimersAsync();
    expect(fetchSpy).not.toHaveBeenCalled();

    fetchSpy.mockRestore();
    vi.useRealTimers();
  });

  test("discardWindowSession({reap:false}) marks the DELETE &moved=1; default reaps", async () => {
    const fetchSpy = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(null, { status: 204 }),
    );
    __testSetBootstrapHydrated(true);
    setTerminalLayout({ terminalSessionId: "term_live" });

    // Default discard: a plain DELETE -- the server reaps the window's sessions.
    discardWindowSession();
    expect(String(fetchSpy.mock.calls.at(-1)![0])).not.toContain("moved=1");
    expect(fetchSpy.mock.calls.at(-1)![1]?.method).toBe("DELETE");
    __testResetSessionDiscarded();
    fetchSpy.mockClear();

    // Move-out discard: still DELETE the blob, but `&moved=1` tells the server
    // NOT to reap -- the terminal moved to another window and stays live there.
    discardWindowSession({ reap: false });
    const [url, init] = fetchSpy.mock.calls.at(-1)!;
    expect(init?.method).toBe("DELETE");
    expect(String(url)).toContain("/api/session");
    expect(String(url)).toContain("moved=1");

    fetchSpy.mockRestore();
  });

  describe("closing a desktop window that emptied", () => {
    let events: string[];
    afterEach(() => {
      delete (window as unknown as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
      __testResetSessionDiscarded();
      vi.restoreAllMocks();
    });
    beforeEach(() => {
      events = [];
      (window as unknown as { __TAURI_INTERNALS__: unknown }).__TAURI_INTERNALS__ = {
        invoke: (cmd: string) => {
          events.push(cmd);
          return Promise.resolve();
        },
      };
      __testSetBootstrapHydrated(true);
      setTerminalLayout({ terminalSessionId: "term_live" });
    });

    /// A DELETE that stays in flight until the test ends it, recording both.
    function holdDeletes(outcome: "ok" | "fail" = "ok"): () => void {
      let finish = () => {};
      vi.spyOn(globalThis, "fetch").mockImplementation((input, init) => {
        const moved = String(input).includes("moved=1") ? "moved" : "reap";
        events.push(`${init?.method} ${moved}`);
        return new Promise<Response>((resolve, reject) => {
          finish = () => {
            events.push("DELETE settled");
            if (outcome === "ok") resolve(new Response(null, { status: 204 }));
            else reject(new TypeError("network down"));
          };
        });
      });
      return () => finish();
    }

    test("after a move-out, the window closes only once the server has the move-out", async () => {
      // The host's close discards the window and reaps every session still
      // bound to it. The moved terminal stays bound to this window until the
      // target attaches, so the close must follow the move-out DELETE that
      // exempts it, not race it.
      const settle = holdDeletes();
      const closing = closeEmptiedWindow({ movedOut: { session: "term_live" } });
      await vi.waitFor(() => expect(events).toEqual(["DELETE moved"]));
      await new Promise((resolve) => setTimeout(resolve, 10));
      expect(events).toEqual(["DELETE moved"]);
      settle();
      await closing;
      expect(events).toEqual(["DELETE moved", "DELETE settled", "request_close_window"]);
    });

    test("a failed move-out DELETE still closes the window", async () => {
      // A window never sits empty; the move-out exemption is lost with the
      // DELETE, which is no worse than the close racing it.
      const settle = holdDeletes("fail");
      const closing = closeEmptiedWindow({ movedOut: { session: "term_live" } });
      await vi.waitFor(() => expect(events).toEqual(["DELETE moved"]));
      settle();
      await closing;
      expect(events).toEqual(["DELETE moved", "DELETE settled", "request_close_window"]);
    });

    test("a move-out DELETE that never settles still closes the window within a few seconds", async () => {
      // A hung local request must not hold an empty window open: past the
      // bound the window closes, at worst reaping a move the target has not
      // attached yet, which is what a DELETE that failed outright does too.
      vi.useFakeTimers();
      try {
        holdDeletes();
        void closeEmptiedWindow({ movedOut: { session: "term_live" } });
        await vi.advanceTimersByTimeAsync(0);
        expect(events).toEqual(["DELETE moved"]);
        await vi.advanceTimersByTimeAsync(5_000);
        expect(events).toEqual(["DELETE moved", "request_close_window"]);
      } finally {
        vi.useRealTimers();
      }
    });

    /// Empty the window by moving its only tab out, the way the drag-end does,
    /// then close it as App does; returns the query of the one session DELETE.
    async function emptyByMove(tab: Tab): Promise<URLSearchParams> {
      const deletes: string[] = [];
      vi.spyOn(globalThis, "fetch").mockImplementation((input, init) => {
        if (init?.method === "DELETE" && String(input).includes("/api/session")) {
          deletes.push(String(input));
        }
        return Promise.resolve(new Response(null, { status: 204 }));
      });
      const pane: LeafNode = { kind: "leaf", id: "pane-move", tabs: [tab], activeTabId: tab.id };
      layout.rootId = pane.id;
      layout.activePaneId = pane.id;
      layout.nodes = { [pane.id]: pane };
      if (tab.kind === "terminal") {
        markTerminalMovingOut(tab.id);
        await closeTab(pane.id, tab.id, { force: true });
        isTerminalMoving(tab.id);
      } else {
        await closeFileTabAfterMove(pane.id, tab.id);
      }
      await closeEmptiedWindow({ movedOut: consumeLastMovedOutSession() });
      expect(deletes).toHaveLength(1);
      expect(events).toContain("request_close_window");
      return new URL(deletes[0], "http://localhost").searchParams;
    }

    const movedTerminal = (terminalSessionId?: string): TerminalTab => ({
      kind: "terminal",
      id: "term-moving",
      title: "Terminal",
      createdAt: 1,
      broadcastEnabled: false,
      broadcastTargetIds: [],
      terminalSessionId,
    });

    test("the move-out DELETE names the session that moved", async () => {
      // The server spares only the named session from the close's reap; any
      // other terminal still bound to this window is detached and goes with it.
      const params = await emptyByMove(movedTerminal("term_moved"));
      expect(params.get("moved")).toBe("1");
      expect(params.get("session")).toBe("term_moved");
    });

    test("a terminal moved before its session id arrived still sends a move-out", async () => {
      // The server cannot tell which session moved, so it spares the window's
      // bound sessions rather than reap the one the target is about to attach.
      const params = await emptyByMove(movedTerminal(undefined));
      expect(params.get("moved")).toBe("1");
      expect(params.has("session")).toBe(false);
    });

    test("a non-terminal tab moved out closes its window as a plain discard", async () => {
      const file: FileTab = fileTab({ id: "file-moving" });
      const params = await emptyByMove(file);
      expect(params.has("moved")).toBe(false);
      expect(params.has("session")).toBe(false);
    });

    test("a discard closes without waiting for its DELETE", async () => {
      // Nothing moved, so nothing needs the server first: the reaping DELETE
      // and the host's own discard agree, and the window closes at once.
      holdDeletes();
      await closeEmptiedWindow({ movedOut: null });
      await vi.waitFor(() => expect(events).toContain("DELETE reap"));
      expect(events).toContain("request_close_window");
      expect(events).not.toContain("DELETE settled");
    });
  });
});

describe("all-terminal reload reattach snapshot", () => {
  test("a reattachable-terminal window mirrors to sessionStorage too; a terminal-free durable window clears it", async () => {
    vi.useFakeTimers();
    const fetchSpy = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(null, { status: 204 }),
    );
    __testSetBootstrapHydrated(true);

    // 1) Terminal (live tsid) + dashboard. The on-disk blob is PUT (durable),
    //    AND because a reattachable terminal is present the layout is also
    //    mirrored into sessionStorage (with the tsid) as the race-free same-tab
    //    Cmd+R fast path -- the blob's keepalive PUT can race a fast reload's GET.
    setTerminalLayout({ terminalSessionId: "tsid-keepalive" });
    addDashboardTab();
    scheduleSessionSave();
    await vi.runAllTimersAsync();
    expect(fetchSpy.mock.calls.at(-1)?.[1]?.method).toBe("PUT");
    expect(JSON.stringify(__testReadLayoutReloadSnapshot())).toContain("tsid-keepalive");

    // 2) Remove the durable tab → terminal-only window. Still reattachable, so
    //    it PUTs the on-disk blob (the close->reopen source) and keeps the
    //    sessionStorage mirror.
    const pane = activePane();
    pane.tabs = pane.tabs.filter((t) => t.kind === "terminal");
    pane.activeTabId = pane.tabs[0]?.id ?? null;
    scheduleSessionSave();
    await vi.runAllTimersAsync();
    expect(fetchSpy.mock.calls.at(-1)?.[1]?.method).toBe("PUT");
    expect(JSON.stringify(__testReadLayoutReloadSnapshot())).toContain("tsid-keepalive");

    // 3) Replace with a durable window that has NO terminal (dashboard only).
    //    It reloads from the on-disk blob alone, so the sessionStorage mirror
    //    is cleared -- there is nothing to reattach race-free.
    const dashOnly: LeafNode = {
      kind: "leaf",
      id: "pane-dash-only",
      tabs: [{ kind: "dashboard", id: "dash-only", title: "Dashboard" }],
      activeTabId: "dash-only",
    };
    layout.rootId = dashOnly.id;
    layout.activePaneId = dashOnly.id;
    layout.nodes = { [dashOnly.id]: dashOnly };
    scheduleSessionSave();
    await vi.runAllTimersAsync();
    expect(fetchSpy.mock.calls.at(-1)?.[1]?.method).toBe("PUT");
    expect(__testReadLayoutReloadSnapshot()).toBeNull();

    fetchSpy.mockRestore();
    vi.useRealTimers();
  });

  test("a tsid-less terminal (not yet connected) is NOT snapshotted: no stray PTY on restore", async () => {
    vi.useFakeTimers();
    const fetchSpy = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(null, { status: 204 }),
    );
    __testSetBootstrapHydrated(true);

    // A terminal with NO session id -- it hasn't connected / been assigned a
    // tsid yet. Nothing to reattach, so the reload snapshot must stay empty;
    // otherwise a reload would restore a tsid-less terminal and spawn a stray
    // fresh PTY.
    setTerminalLayout({ terminalSessionId: undefined });
    scheduleSessionSave();
    await vi.runAllTimersAsync();
    expect(__testReadLayoutReloadSnapshot()).toBeNull();

    fetchSpy.mockRestore();
    vi.useRealTimers();
  });
});

describe("rich prompt recall + reload re-prove", () => {
  test("resolvePromptCancelled: removed→recalled, drained, and stale ids no-op", () => {
    setTerminalLayout({ terminalSessionId: "t1" });
    const term = activeTerminal();

    // removed:true → the message was pulled before the PTY → recalled.
    term.pendingPrompt = { id: "m1", phase: "queued", depth: 2 };
    resolvePromptCancelled(term, "m1", true);
    expect(term.pendingPrompt?.phase).toBe("recalled");

    // removed:false → it raced a drain (already delivered) → drained.
    term.pendingPrompt = { id: "m2", phase: "queued" };
    resolvePromptCancelled(term, "m2", false);
    expect(term.pendingPrompt?.phase).toBe("drained");

    // A foreign/stale id never flips a message it doesn't own.
    term.pendingPrompt = { id: "m3", phase: "queued" };
    resolvePromptCancelled(term, "not-mine", true);
    expect(term.pendingPrompt?.phase).toBe("queued");
  });

  test("reproveRestoredPrompt: still-queued keeps + positions; drained clears; non-pending left alone", () => {
    setTerminalLayout({ terminalSessionId: "t1" });
    const term = activeTerminal();

    // Restored id still in the FIFO at index 1 → queued at position 2.
    term.pendingPrompt = { id: "m1", phase: "queued" };
    reproveRestoredPrompt(term, ["m0", "m1", "m2"]);
    expect(term.pendingPrompt?.phase).toBe("queued");
    expect(term.pendingPrompt?.depth).toBe(2);

    // Restored id no longer queued (drained before the reload) → cleared.
    term.pendingPrompt = { id: "gone", phase: "queued" };
    reproveRestoredPrompt(term, ["m0", "m1"]);
    expect(term.pendingPrompt).toBeUndefined();

    // No pending → no-op (and no throw).
    term.pendingPrompt = undefined;
    reproveRestoredPrompt(term, ["m0"]);
    expect(term.pendingPrompt).toBeUndefined();

    // A terminal phase is the bubble's to resolve -- reprove leaves it.
    term.pendingPrompt = { id: "d1", phase: "delivered" };
    reproveRestoredPrompt(term, []);
    expect(term.pendingPrompt?.phase).toBe("delivered");
  });

  test("a queued message is persisted (pp) in the session PUT so it survives reload", async () => {
    vi.useFakeTimers();
    const fetchSpy = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(null, { status: 204 }),
    );
    __testSetBootstrapHydrated(true);

    setTerminalLayout({ terminalSessionId: "t1" });
    addDashboardTab(); // durable, so the window persists (PUT, not DELETE)
    activeTerminal().pendingPrompt = { id: "msg-xyz", phase: "queued", depth: 2 };
    scheduleSessionSave();
    await vi.runAllTimersAsync();

    const [, init] = fetchSpy.mock.calls.at(-1)!;
    expect(init?.method).toBe("PUT");
    const body = String(init?.body);
    expect(body).toContain('"pp"');
    expect(body).toContain("msg-xyz");

    fetchSpy.mockRestore();
    vi.useRealTimers();
  });
});

describe("explicitly-closed terminal tab self-clean", () => {
  test("removes the dead terminal tab and moves the active tab to the survivor", () => {
    setTerminalLayout({ terminalSessionId: "t1" });
    addDashboardTab();
    const pane = activePane();
    const terminalId = pane.tabs[0]!.id;
    pane.activeTabId = terminalId;

    removeExplicitlyClosedTerminalTab(terminalId);

    expect(pane.tabs.map((t) => t.kind)).toEqual(["dashboard"]);
    expect(pane.activeTabId).toBe(pane.tabs[0]!.id);
  });

  test("removing the only terminal empties the pane (the window then self-cleans)", () => {
    setTerminalLayout({ terminalSessionId: "t1" });
    const pane = activePane();
    const terminalId = pane.tabs[0]!.id;

    removeExplicitlyClosedTerminalTab(terminalId);

    // Empty terminal-only window: serializeSession returns null for this
    // layout (see the ephemeral test above), so the debounced save deletes
    // the blob.
    expect(pane.tabs).toEqual([]);
    expect(pane.activeTabId).toBeNull();
  });

  test("is a no-op for an unknown tab id", () => {
    setTerminalLayout({ terminalSessionId: "t1" });
    const pane = activePane();
    const before = pane.tabs.length;
    removeExplicitlyClosedTerminalTab("no-such-tab");
    expect(pane.tabs.length).toBe(before);
  });
});

describe("file browser expansion reload persistence", () => {
  test("mirrors expanded directories into sessionStorage for same-screen reload", () => {
    vi.useFakeTimers();
    window.history.replaceState(null, "", "/");
    treeExpanded.map = {
      "": true,
      docs: true,
      "docs/api": true,
      collapsed: false,
    };

    persistTreeExpanded();
    treeExpanded.map = { "": true };

    expect(__testApplyTreeExpandedReloadSnapshot()).toBe(true);
    expect(treeExpanded.map).toEqual({
      "": true,
      docs: true,
      "docs/api": true,
    });

    vi.clearAllTimers();
    vi.useRealTimers();
  });

  test("reload restore mutates the existing expansion map in place", () => {
    window.history.replaceState(null, "", "/");
    treeExpanded.map = { "": true, docs: true };
    persistTreeExpanded();

    const captured = treeExpanded.map;
    delete captured.docs;
    captured[""] = true;

    expect(__testApplyTreeExpandedReloadSnapshot()).toBe(true);
    expect(treeExpanded.map).toBe(captured);
    expect(captured[""]).toBe(true);
    expect(captured.docs).toBe(true);
  });
});

function activeTerminal(): TerminalTab {
  const node = layout.nodes[layout.activePaneId];
  if (!node || node.kind !== "leaf") throw new Error("expected active leaf");
  const tab = node.tabs[0];
  if (!tab || tab.kind !== "terminal") throw new Error("expected terminal tab");
  return tab;
}

describe("graph watcher reload signal", () => {
  test("increments only while a graph tab is open", async () => {
    vi.useFakeTimers();
    const fetchSpy = vi.spyOn(globalThis, "fetch").mockImplementation(async (input) => {
      const url = input instanceof Request ? input.url : String(input);
      const body = url.includes("/api/graph")
        ? { nodes: [], edges: [] }
        : url.includes("/api/workspace")
          ? { name: "test", root: "/tmp/test", preferences: {} }
          : [];
      return new Response(JSON.stringify(body), {
        status: 200,
        headers: { "content-type": "application/json" },
      });
    });

    // No graph tab open: the watcher signal stays put. The reload
    // gate is `hasGraphTab()`, not a graphOverlay flag.
    const empty: LeafNode = { kind: "leaf", id: "p", tabs: [], activeTabId: null };
    layout.rootId = "p";
    layout.activePaneId = "p";
    layout.nodes = { p: empty };
    onWatchEvent({ kind: "modified", event: { path: "notes/a.md" } });
    await Promise.resolve();
    expect(graphReloadSignal.nonce).toBe(0);

    // Open a graph tab: now watcher events bump the reload signal.
    openFsGraphForDirectory("");
    onWatchEvent({ kind: "modified", event: { path: "notes/a.md" } });
    await Promise.resolve();
    expect(graphReloadSignal.nonce).toBe(1);

    vi.clearAllTimers();
    fetchSpy.mockRestore();
    vi.useRealTimers();
  });
});

describe("workspace root loss", () => {
  test("clears the tree and marks open files missing without discarding dirty buffers", async () => {
    const dirty = "unsaved words stay in memory";
    const file: FileTab = fileTab({
      id: "file-root-loss",
      path: "notes/large.md",
      content: dirty,
      saved: "disk version",
      savedMtimeNs: "1",
      mode: "source",
    });
    const pane: LeafNode = {
      kind: "leaf",
      id: "pane-root-loss",
      tabs: [file],
      activeTabId: file.id,
    };
    layout.rootId = pane.id;
    layout.activePaneId = pane.id;
    layout.nodes = { [pane.id]: pane };
    tree.entries = [
      { path: "notes", is_dir: true, size: 0, mtime: 1 },
      {
        path: "notes/large.md",
        is_dir: false,
        size: dirty.length,
        mtime: 1,
      },
    ];
    tree.loadedDirs = { "": true, notes: true };

    const fetchSpy = vi.spyOn(globalThis, "fetch").mockImplementation(async (input) => {
      const url = input instanceof Request ? input.url : String(input);
      if (url.includes("/api/fs")) {
        return new Response(
          JSON.stringify({
            error: "workspace root does not exist: /tmp/gone",
            code: "workspace_root_missing",
          }),
          { status: 404, headers: { "content-type": "application/json" } },
        );
      }
      if (url.includes("/api/search")) {
        return new Response(JSON.stringify({ hits: [] }), {
          status: 200,
          headers: { "content-type": "application/json" },
        });
      }
      return new Response(JSON.stringify({ name: "test", root: "/tmp/gone", preferences: {} }), {
        status: 200,
        headers: { "content-type": "application/json" },
      });
    });

    onWatchEvent({
      type: "watch",
      event: { kind: "Removed", path: "", is_dir: true },
    });

    await vi.waitFor(() => expect(tree.rootUnavailable).toBe(true));
    const live = (layout.nodes[pane.id] as LeafNode).tabs[0] as FileTab;
    expect(tree.entries).toEqual([]);
    expect(live.fileMissing?.path).toBe("notes/large.md");
    expect(live.content).toBe(dirty);
    expect(live.saved).toBe("disk version");

    fetchSpy.mockRestore();
  });

  test("provider loss probes the root without treating its message as a file path", async () => {
    tree.entries = [
      { path: "still-here.md", is_dir: false, size: 1, mtime: 1 },
    ];
    tree.loadedDirs = { "": true };
    const fetchSpy = vi.spyOn(globalThis, "fetch").mockImplementation(async (input) => {
      const url = input instanceof Request ? input.url : String(input);
      if (url.includes("/api/fs")) {
        return new Response(JSON.stringify([]), {
          status: 200,
          headers: { "content-type": "application/json" },
        });
      }
      return new Response(JSON.stringify({ name: "test", root: "/tmp/test", preferences: {} }), {
        status: 200,
        headers: { "content-type": "application/json" },
      });
    });

    onWatchEvent({
      type: "watch",
      event: { kind: "ProviderError", path: "watch backend lost scope", is_dir: false },
    });

    await vi.waitFor(() => expect(tree.entries).toEqual([]));
    expect(tree.rootUnavailable).toBe(false);
    expect(
      fetchSpy.mock.calls.some(([input]) =>
        String(input instanceof Request ? input.url : input).includes("watch%20backend"),
      ),
    ).toBe(false);

    fetchSpy.mockRestore();
  });
});

describe("window commands", () => {
  const terminal = (id: string): TerminalTab => ({
    kind: "terminal", id, title: id, createdAt: 1,
    broadcastEnabled: false, broadcastTargetIds: [],
  });

  function setTwoPaneFocusLayout(): void {
    const caller: LeafNode = {
      kind: "leaf", id: "pane-caller", tabs: [terminal("caller")],
      activeTabId: "caller", side: "a",
    };
    const target: LeafNode = {
      kind: "leaf", id: "pane-target", tabs: [terminal("target-a")],
      activeTabId: "target-a", bTabs: [terminal("target-b")],
      bActiveTabId: "target-b", side: "a",
    };
    layout.rootId = "root";
    layout.activePaneId = caller.id;
    layout.nodes = {
      root: { kind: "split", id: "root", direction: "row", a: caller.id, b: target.id, ratio: 0.5 },
      [caller.id]: caller,
      [target.id]: target,
    };
    paneMode.active = false;
    window.history.replaceState(null, "", "/?w=window-a");
  }

  const backgroundOpenCases = [
    ["open_file", { path: "notes.md" }],
    ["open_browser", { path: "notes" }],
    ["open_graph", {}],
    ["open_graph_link", { link: "chan://graph?s=dir%3Anotes&m=s&f=2ltmaifds" }],
    ["open_term_new", {}],
    ["open_dashboard", {}],
    ["team_spawned", { group: "agents", members: [{ session_id: "session-1", tab_name: "@@Lead" }] }],
  ] as const;

  test.each(backgroundOpenCases)("%s keeps the pane, tab and visible side with focus omitted", async (command, fields) => {
    setTwoPaneFocusLayout();
    const pulse = tabFocusPulse.value;
    onWatchEvent({
      type: "window_command", window_id: "window-a", command, ...fields,
      destination: { pane_id: "pane-target", side: "b" },
    });
    await vi.waitFor(() => expect((layout.nodes["pane-target"] as LeafNode).bTabs).toHaveLength(2));
    const caller = layout.nodes["pane-caller"] as LeafNode;
    const target = layout.nodes["pane-target"] as LeafNode;
    expect(layout.activePaneId).toBe(caller.id);
    expect(caller.activeTabId).toBe("caller");
    expect(caller.side).toBe("a");
    expect(target.activeTabId).toBe("target-a");
    expect(target.bActiveTabId).toBe("target-b");
    expect(target.side).toBe("a");
    expect(tabFocusPulse.value).toBe(pulse);
  });

  test("a background tab on an empty side is shown there without taking pane focus", async () => {
    setTwoPaneFocusLayout();
    const target = layout.nodes["pane-target"] as LeafNode;
    target.bTabs = [];
    target.bActiveTabId = null;
    onWatchEvent({
      type: "window_command", window_id: "window-a", command: "open_term_new",
      destination: { pane_id: target.id, side: "b" },
    });
    await vi.waitFor(() => expect(target.bTabs).toHaveLength(1));
    expect(target.bActiveTabId).toBe(target.bTabs?.[0]?.id);
    expect(target.side).toBe("a");
    expect(layout.activePaneId).toBe("pane-caller");
  });

  test("a background tab becomes visible when the pane's shown side is empty", async () => {
    setTwoPaneFocusLayout();
    const target = layout.nodes["pane-target"] as LeafNode;
    target.tabs = [];
    target.activeTabId = null;
    target.bTabs = [];
    target.bActiveTabId = null;
    onWatchEvent({
      type: "window_command", window_id: "window-a", command: "open_term_new",
      destination: { pane_id: target.id, side: "b" },
    });
    await vi.waitFor(() => expect(target.bTabs).toHaveLength(1));
    expect(target.side).toBe("b");
    expect(target.bActiveTabId).toBe(target.bTabs?.[0]?.id);
    expect(layout.activePaneId).toBe("pane-caller");
  });

  test.each(backgroundOpenCases)("%s activates the new tab when focus is true", async (command, fields) => {
    setTwoPaneFocusLayout();
    onWatchEvent({
      type: "window_command", window_id: "window-a", command, ...fields,
      destination: { pane_id: "pane-target", side: "b" }, focus: true,
    });
    await vi.waitFor(() => expect((layout.nodes["pane-target"] as LeafNode).bTabs).toHaveLength(2));
    const target = layout.nodes["pane-target"] as LeafNode;
    expect(layout.activePaneId).toBe(target.id);
    expect(target.side).toBe("b");
    expect(target.bActiveTabId).toBe(target.bTabs?.[1]?.id);
  });

  test("pane split keeps the caller focused with focus omitted", async () => {
    setTwoPaneFocusLayout();
    onWatchEvent({
      type: "window_command", window_id: "window-a", command: "pane_exec",
      request_id: "split-1", op: { kind: "split", pane_id: "pane-target", dir: "right" },
    });
    await vi.waitFor(() => expect(Object.values(layout.nodes).filter((node) => node.kind === "leaf")).toHaveLength(3));
    expect(layout.activePaneId).toBe("pane-caller");
    expect((layout.nodes["pane-target"] as LeafNode).side).toBe("a");
  });

  test("pane split focuses its new pane when focus is true", async () => {
    setTwoPaneFocusLayout();
    onWatchEvent({
      type: "window_command", window_id: "window-a", command: "pane_exec",
      request_id: "split-1", op: { kind: "split", pane_id: "pane-target", dir: "right", focus: true },
    });
    await vi.waitFor(() => expect(Object.values(layout.nodes).filter((node) => node.kind === "leaf")).toHaveLength(3));
    expect(layout.activePaneId).not.toBe("pane-caller");
  });

  test("open_browser enter expands the target directory", () => {
    window.history.replaceState(null, "", "/?w=window-a");
    tree.loadedDirs = { "notes/sub": true };

    onWatchEvent({
      type: "window_command",
      window_id: "window-a",
      command: "open_browser",
      path: "notes/sub",
      enter: true,
      focus: true,
    });

    expect(browserSelection.path).toBe("notes/sub");
    expect(activePane().tabs.some((tab) => tab.kind === "browser")).toBe(true);
    expect(treeExpanded.map[""]).toBe(true);
    expect(treeExpanded.map["notes"]).toBe(true);
    expect(treeExpanded.map["notes/sub"]).toBe(true);
  });

  test.each(["photo.png", "track.wav", "clip.mp4", "paper.pdf"])("focused open_browser reveals %s before routing it to a viewer", (name) => {
    window.history.replaceState(null, "", "/?w=window-a");
    const viewerSpy = vi.spyOn(mediaOpen, "openMediaViewer").mockImplementation((path) => {
      expect(browserSelection.path).toBe(path);
      const tab = activePane().tabs.at(-1) as BrowserTab;
      expect(tab.kind).toBe("browser");
      expect(tab.inspectorOpen).toBe(true);
      return false;
    });

    onWatchEvent({
      type: "window_command",
      window_id: "window-a",
      command: "open_browser",
      path: "notes",
      select: `notes/${name}`,
      focus: true,
    });

    expect(viewerSpy).toHaveBeenCalledOnce();
    expect(viewerSpy).toHaveBeenCalledWith(`notes/${name}`);
    expect(browserSelection.path).toBe(`notes/${name}`);
    expect(activePane().tabs.some((tab) => tab.kind === "browser")).toBe(true);
    expect(treeExpanded.map[""]).toBe(true);
    expect(treeExpanded.map["notes"]).toBe(true);
    viewerSpy.mockRestore();
  });

  test.each(["photo.png", "track.wav", "clip.mp4", "paper.pdf"])("background %s selects its Files tab without opening a viewer or taking Files focus", async (name) => {
    setTwoPaneFocusLayout();
    fbActivateInstance("caller-files");
    const viewer = vi.spyOn(mediaOpen, "openMediaViewer");
    onWatchEvent({
      type: "window_command", window_id: "window-a", command: "open_browser",
      path: "media", select: `media/${name}`, focus: false,
      destination: { pane_id: "pane-target", side: "b" },
    });
    const target = layout.nodes["pane-target"] as LeafNode;
    await vi.waitFor(() => expect(target.bTabs).toHaveLength(2));
    const browser = target.bTabs?.[1] as BrowserTab;
    expect(browser.kind).toBe("browser");
    expect(fbTreeInstance(`fb-tab-${browser.id}`)?.selection.path).toBe(`media/${name}`);
    expect(viewer).not.toHaveBeenCalled();
    expect(fbActiveInstanceId()).toBe("caller-files");
    expect(layout.activePaneId).toBe("pane-caller");
    expect(target.bActiveTabId).toBe("target-b");
    viewer.mockRestore();
  });

  test("a background team grid keeps focus with the caller terminal it moves", async () => {
    setTwoPaneFocusLayout();
    const source = layout.nodes["pane-caller"] as LeafNode;
    onWatchEvent({
      type: "window_command", window_id: "window-a", command: "team_spawned",
      group: "agents", focus: false,
      destination: { pane_id: source.id, side: "a" },
      members: [
        { session_id: "session-lead", tab_name: "lead", position: { row: 0, col: 0 } },
        { session_id: "session-worker", tab_name: "worker", position: { row: 1, col: 1 } },
      ],
    });
    await vi.waitFor(() => expect(Object.values(layout.nodes).filter((node) => node.kind === "leaf")).toHaveLength(5));
    const focused = layout.nodes[layout.activePaneId] as LeafNode;
    expect(focused.tabs.some((tab) => tab.id === "caller")).toBe(true);
    expect(focused.id).not.toBe(source.id);
  });

  test("a focused team in tabs mode selects the lead instead of its last member", async () => {
    setTwoPaneFocusLayout();
    onWatchEvent({
      type: "window_command", window_id: "window-a", command: "team_spawned",
      group: "agents", focus: true,
      destination: { pane_id: "pane-target", side: "b" },
      members: [
        { session_id: "session-lead", tab_name: "lead" },
        { session_id: "session-worker", tab_name: "worker" },
      ],
    });
    const target = layout.nodes["pane-target"] as LeafNode;
    await vi.waitFor(() => expect(target.bTabs).toHaveLength(3));
    const active = target.bTabs?.find(
      (tab): tab is TerminalTab => tab.kind === "terminal" && tab.id === target.bActiveTabId,
    );
    expect(active?.title).toBe("lead");
    expect(layout.activePaneId).toBe(target.id);
  });

  test("open_graph_link opens a graph tab through the existing link parser", () => {
    window.history.replaceState(null, "", "/?w=window-a");
    const link =
      "chan://graph?s=dir%3Acrates%2Fchan-tunnel-proto%2Fsrc&m=s&f=2ltmaifds&n=crates%2Fchan-tunnel-proto%2Fsrc%2Fh2_duplex.rs";

    onWatchEvent({
      type: "window_command",
      window_id: "window-a",
      command: "open_graph_link",
      link,
      focus: true,
    });

    const tab = activePane().tabs.at(-1);
    expect(tab?.kind).toBe("graph");
    const graph = tab as GraphTab;
    // A link made when a directory was a scope of its own: the graph, with
    // the link's node selected and that directory opened.
    expect(graph.pendingSelectId).toBe("crates/chan-tunnel-proto/src/h2_duplex.rs");
    expect(graph.expanded).toEqual({
      "": true,
      crates: true,
      "crates/chan-tunnel-proto": true,
      "crates/chan-tunnel-proto/src": true,
    });
  });

  test("revealPathInBrowser always OPENS a File Browser tab (never focuses the dock / an existing tab)", () => {
    // With a docked File Browser, reveal-in-browser must never focus
    // the dock (or silently reuse another pane's browser tab) - it
    // always OPENS a File Browser tab in the active pane. Reusing an
    // existing tab was the root cause where a reveal from a graph tab
    // produced no visible tab.
    const leftBrowser: BrowserTab = {
      kind: "browser",
      id: "browser-left",
      title: "Files",
      inspectorOpen: false,
    };
    const left: LeafNode = {
      kind: "leaf",
      id: "pane-left",
      tabs: [leftBrowser],
      activeTabId: leftBrowser.id,
    };
    const rightTerminal: TerminalTab = {
      kind: "terminal",
      id: "term-right",
      title: "Terminal",
      createdAt: 1,
      broadcastEnabled: false,
      broadcastTargetIds: [],
    };
    const right: LeafNode = {
      kind: "leaf",
      id: "pane-right",
      tabs: [rightTerminal],
      activeTabId: rightTerminal.id,
    };
    layout.rootId = "root";
    layout.activePaneId = right.id;
    layout.nodes = {
      root: { kind: "split", id: "root", direction: "row", a: left.id, b: right.id, ratio: 0.5 },
      [left.id]: left,
      [right.id]: right,
    };
    // openBrowserInActivePane resolves the active pane via activeLayout();
    // ensure pane-mode isn't active so it reads this layout, not a draft.
    paneMode.active = false;

    const tab = revealPathInBrowser("notes/today.md", { inspectorOpen: true });

    // A NEW browser tab opens in the ACTIVE pane (right); the existing
    // leftBrowser is left untouched (not reused/focused). Read panes back
    // from `layout.nodes` (the $state proxy) - assigning `layout.nodes`
    // deep-proxies the panes, so the push lands on the proxy, not the raw
    // local consts.
    const leftAfter = layout.nodes[left.id] as LeafNode;
    const rightAfter = layout.nodes[right.id] as LeafNode;
    expect(tab.kind).toBe("browser");
    expect(tab.id).not.toBe(leftBrowser.id);
    expect(layout.activePaneId).toBe(right.id);
    expect(leftAfter.tabs).toHaveLength(1);
    expect(rightAfter.tabs).toHaveLength(2);
    expect(rightAfter.activeTabId).toBe(tab.id);
    expect(tab.selected).toBe("notes/today.md");
    expect(tab.expanded).toEqual(["notes"]);
    expect(tab.inspectorOpen).toBe(true);
    expect(browserSelection.path).toBe("notes/today.md");
  });

  test("download routes to fileOps.downloadPathWithProgress with the server-resolved is_dir", () => {
    window.history.replaceState(null, "", "/?w=window-a");
    const spy = vi
      .spyOn(fileOps, "downloadPathWithProgress")
      .mockImplementation(() => {});

    onWatchEvent({
      type: "window_command",
      window_id: "window-a",
      command: "download",
      path: "notes/a.md",
      is_dir: false,
      root: "workspace",
    });
    expect(spy).toHaveBeenCalledWith("notes/a.md", false, "workspace");

    // The workspace root downloads as a dir (zip), mirroring the root pill.
    onWatchEvent({
      type: "window_command",
      window_id: "window-a",
      command: "download",
      path: "",
      is_dir: true,
      root: "workspace",
    });
    expect(spy).toHaveBeenCalledWith("", true, "workspace");
    spy.mockRestore();
  });

  test("the Files app's direct upload picker needs no command request", () => {
    window.history.replaceState(null, "", "/?w=window-a");
    const clickSpy = vi
      .spyOn(HTMLInputElement.prototype, "click")
      .mockImplementation(() => {});
    const uploadSpy = vi
      .spyOn(fileOps, "uploadFilesTo")
      .mockImplementation(async () => {});

    raiseUploadPicker("notes", "workspace");

    expect(clickSpy).toHaveBeenCalledTimes(1);
    expect(uploadSpy).not.toHaveBeenCalled();
    expect(uploadRequestState.pending).toBeNull();
    clickSpy.mockRestore();
    uploadSpy.mockRestore();
  });

  test("upload (desktop) streams through Rust without returning picked bytes", async () => {
    window.history.replaceState(null, "", "/?w=window-a");
    const invokeSpy = vi.fn(async (cmd: string) => {
      if (cmd === "native_transfer_status") return null;
      if (cmd === "upload_files_native") return [];
      throw new Error(`unexpected ${cmd}`);
    });
    const tauriWindow = window as unknown as {
      __TAURI__?: { core: { invoke: typeof invokeSpy } };
    };
    tauriWindow.__TAURI__ = { core: { invoke: invokeSpy } };
    const clickSpy = vi
      .spyOn(HTMLInputElement.prototype, "click")
      .mockImplementation(() => {});
    const uploadSpy = vi.spyOn(fileOps, "uploadFilesTo").mockImplementation(async () => {});
    try {
      onWatchEvent({
        type: "window_command",
        window_id: "window-a",
        command: "upload",
        path: "notes",
        root: "filesystem",
      });
      await vi.waitFor(() =>
        expect(invokeSpy).toHaveBeenCalledWith(
          "upload_files_native",
          expect.objectContaining({
            url: expect.stringContaining("/api/fs/upload?w=window-a&root=filesystem"),
            target: { dir: "notes", multiple: true, root: "filesystem" },
          }),
        ),
      );
      expect(clickSpy).not.toHaveBeenCalled();
      expect(uploadSpy).not.toHaveBeenCalled();
    } finally {
      delete tauriWindow.__TAURI__;
      clickSpy.mockRestore();
      uploadSpy.mockRestore();
    }
  });

  test("upload / download for a DIFFERENT window are ignored", () => {
    window.history.replaceState(null, "", "/?w=window-a");
    const dl = vi.spyOn(fileOps, "downloadPathWithProgress").mockImplementation(() => {});
    const clickSpy = vi
      .spyOn(HTMLInputElement.prototype, "click")
      .mockImplementation(() => {});

    onWatchEvent({
      type: "window_command",
      window_id: "window-OTHER",
      command: "download",
      path: "notes/a.md",
      is_dir: false,
      root: "workspace",
    });
    onWatchEvent({
      type: "window_command",
      window_id: "window-OTHER",
      command: "upload",
      path: "notes",
      root: "workspace",
    });
    expect(dl).not.toHaveBeenCalled();
    expect(clickSpy).not.toHaveBeenCalled();
    dl.mockRestore();
    clickSpy.mockRestore();
  });

  test("close_survey for a tab target closes the survey and leaves the composer visible", async () => {
    window.history.replaceState(null, "", "/?w=window-a");
    setTerminalLayout({
      title: "@@Target",
      richPromptDraftPath: draftPath("rich-target"),
    });
    richPrompt.byTab["term-1"] = true;

    onWatchEvent({
      type: "window_command",
      window_id: "window-a",
      command: "open_survey",
      tabName: "@@Target",
      survey: {
        surveyId: "survey-1",
        title: null,
        bodyMarkdown: "Pick one",
        options: ["A"],
      },
    });
    await Promise.resolve();
    expect(surveyFor("term-1")?.surveyId).toBe("survey-1");

    onWatchEvent({
      type: "window_command",
      window_id: "window-a",
      command: "close_survey",
      surveyId: "survey-1",
      reason: "timed_out",
      tabName: "@@Target",
    });
    await Promise.resolve();

    expect(surveyFor("term-1")).toBeNull();
    // The Rich Prompt composer is independent of the survey, so it stays open.
    expect(richPrompt.byTab["term-1"]).toBe(true);
  });

  test("survey targeting matches only the settled live terminal name", async () => {
    window.history.replaceState(null, "", "/?w=window-a");
    setTerminalLayout({
      title: "LiveTarget",
      terminalEnvTabName: "SpawnTarget",
    });

    onWatchEvent({
      type: "window_command",
      window_id: "window-a",
      command: "open_survey",
      tabName: "SpawnTarget",
      survey: {
        surveyId: "survey-spawn-alias",
        title: null,
        bodyMarkdown: "Must not target the terminal",
        options: ["A"],
      },
    });
    await Promise.resolve();
    expect(surveyFor("term-1")).toBeNull();
    expect(surveyFor(null)?.surveyId).toBe("survey-spawn-alias");

    onWatchEvent({
      type: "window_command",
      window_id: "window-a",
      command: "open_survey",
      tabName: "LiveTarget",
      survey: {
        surveyId: "survey-live-name",
        title: null,
        bodyMarkdown: "Target the live terminal",
        options: ["B"],
      },
    });
    await Promise.resolve();
    expect(surveyFor("term-1")?.surveyId).toBe("survey-live-name");
  });

  test("close_survey without tabName closes only the window-wide group survey", async () => {
    window.history.replaceState(null, "", "/?w=window-a");
    setTerminalLayout({ title: "@@Target" });

    onWatchEvent({
      type: "window_command",
      window_id: "window-a",
      command: "open_survey",
      survey: {
        surveyId: "survey-group",
        title: null,
        bodyMarkdown: "Group pick",
        options: ["A"],
      },
    });
    onWatchEvent({
      type: "window_command",
      window_id: "window-a",
      command: "open_survey",
      tabName: "@@Target",
      survey: {
        surveyId: "survey-tab",
        title: null,
        bodyMarkdown: "Tab pick",
        options: ["B"],
      },
    });
    await Promise.resolve();
    expect(surveyFor(null)?.surveyId).toBe("survey-group");
    expect(surveyFor("term-1")?.surveyId).toBe("survey-tab");

    onWatchEvent({
      type: "window_command",
      window_id: "window-a",
      command: "close_survey",
      surveyId: "survey-group",
      reason: "answered_elsewhere",
    });
    await Promise.resolve();

    expect(surveyFor(null)).toBeNull();
    expect(surveyFor("term-1")?.surveyId).toBe("survey-tab");
  });

  test("a group close_survey does NOT force-hide independent composers", async () => {
    window.history.replaceState(null, "", "/?w=window-a");
    setTerminalLayout({
      title: "@@GroupMember",
      richPromptDraftPath: draftPath("group-draft"),
    });
    // An independent Rich Prompt composer is open, unrelated to any survey.
    richPrompt.byTab["term-1"] = true;

    onWatchEvent({
      type: "window_command",
      window_id: "window-a",
      command: "open_survey",
      survey: {
        surveyId: "survey-group",
        title: null,
        bodyMarkdown: "Group pick",
        options: ["A"],
      },
    });
    await Promise.resolve();

    onWatchEvent({
      type: "window_command",
      window_id: "window-a",
      command: "close_survey",
      surveyId: "survey-group",
      reason: "answered_elsewhere",
    });
    await Promise.resolve();

    // The survey overlay closes, but the composer is not the survey's reply
    // surface, so it is left open (no over-reach, no saved-draft dialog).
    expect(surveyFor(null)).toBeNull();
    expect(richPrompt.byTab["term-1"]).toBe(true);
  });
});

describe("legacy overlay hash retirement", () => {
  test("legacy graph= / files= bookmarks are ignored on restore", () => {
    // Graph + browser surfaces are first-class tabs restored via the
    // layout `s` key. Old `graph=` / `files=` bookmarks must degrade
    // gracefully: never reopen the dead overlays, never crash.
    window.history.replaceState(
      null,
      "",
      "/#graph=file:README.md|3|||fs&files=1:notes.md",
    );
    // Must not throw and must not open any graph/browser surface: the
    // legacy keys are no longer in HASH_KEYS, so they're ignored (and
    // the overlay state they used to workspace is gone entirely).
    expect(() => __testApplyOverlaysFromHash()).not.toThrow();
    expect(
      activePane().tabs.some((t) => t.kind === "graph" || t.kind === "browser"),
    ).toBe(false);
  });

  test("persistence strips retired + unknown legacy hash keys, keeps live keys", () => {
    // Unknown keys (`assistant`, `scopes`) and retired overlay keys
    // (`graph`, `files`, `settings`) all fall out of HASH_KEYS so
    // dropUnknownHashKeys strips them. The live `search` key survives.
    const removedOverlayKey = "assist" + "ant";
    window.history.replaceState(
      null,
      "",
      `/#${removedOverlayKey}=open&scopes=2&graph=workspace&files=1:notes.md&settings=1&search=1:hello`,
    );
    searchPanel.open = true;
    searchPanel.query = "hello";
    searchPanel.inspectorOpen = true;

    persistStateToHash();

    expect(window.location.hash).toBe("#search=1%3Ahello");
  });
});

describe("graph from here", () => {
  function activeGraphTab(): GraphTab {
    const tab = activePane().tabs.find((candidate) => candidate.id === activePane().activeTabId);
    expect(tab?.kind).toBe("graph");
    return tab as GraphTab;
  }

  test("on a file opens the one graph with the file selected", () => {
    openFsGraphForFile("notes/a.md");

    const graph = activeGraphTab();
    expect(graph).toMatchObject({
      pendingSelectId: "notes/a.md",
      // The selection reveals the file with its directories; no directory
      // is opened for it.
      expanded: { "": true },
    });
  });

  test("on a directory opens the one graph with the directory selected and opened", () => {
    openFsGraphForDirectory("notes/sub");

    const graph = activeGraphTab();
    expect(graph).toMatchObject({
      pendingSelectId: "notes/sub",
      expanded: { "": true, notes: true, "notes/sub": true },
    });
  });

  test("on the workspace root selects the workspace's own node", () => {
    openFsGraphForDirectory("");

    const graph = activeGraphTab();
    expect(graph).toMatchObject({
      pendingSelectId: "",
      expanded: { "": true },
    });
  });
});

describe("external-change banner", () => {
  function placeFileTab(path: string, content: string): FileTab {
    const tab: FileTab = fileTab({ id: `file-${path}`, path, content, saved: content });
    const pane: LeafNode = {
      kind: "leaf",
      id: "pane-ext",
      tabs: [tab],
      activeTabId: tab.id,
    };
    layout.rootId = pane.id;
    layout.activePaneId = pane.id;
    layout.nodes = { [pane.id]: pane };
    // Return the LIVE (proxied) tab from the layout $state, not the raw
    // literal - flagExternalChange mutates through the proxy.
    return (layout.nodes[pane.id] as LeafNode).tabs[0] as FileTab;
  }

  test("a watch event flags the open tab but never reloads or clears its content", () => {
    // Regression guard: the watcher used to silently reload a clean
    // buffer, which replaced the doc and snapped the caret to line 1
    // mid-edit. The watch path now only raises the dismissable banner
    // (externalChange) and leaves the buffer untouched.
    const fetchSpy = vi.spyOn(globalThis, "fetch").mockImplementation(async (input) => {
      const url = input instanceof Request ? input.url : String(input);
      const body = url.includes("/api/workspace")
        ? { name: "test", root: "/tmp/test", preferences: {} }
        : [];
      return new Response(JSON.stringify(body), {
        status: 200,
        headers: { "content-type": "application/json" },
      });
    });
    const tab = placeFileTab("notes/a.md", "hello, still typing");

    onWatchEvent({ kind: "modified", event: { path: "notes/a.md" } });

    // flagExternalChange runs synchronously in the watch loop.
    expect(tab.externalChange).toBe(true);
    // The buffer is untouched: no silent reload, the caret stays put.
    expect(tab.content).toBe("hello, still typing");

    fetchSpy.mockRestore();
  });

  test("a watch frame's writable bit updates the open tab's fsWritable", () => {
    // chmod flips no mtime, so nothing else (reconciler, banner)
    // surfaces a permission change on an open tab: the server-stats
    // bit on the watch frame is what drives the locked lamp.
    const fetchSpy = vi.spyOn(globalThis, "fetch").mockImplementation(async (input) => {
      const url = input instanceof Request ? input.url : String(input);
      const body = url.includes("/api/workspace")
        ? { name: "test", root: "/tmp/test", preferences: {} }
        : [];
      return new Response(JSON.stringify(body), {
        status: 200,
        headers: { "content-type": "application/json" },
      });
    });
    const tab = placeFileTab("notes/a.md", "hello");
    expect(tab.fsWritable).toBe(true);

    onWatchEvent({ kind: "modified", event: { path: "notes/a.md" }, writable: false });
    expect(tab.fsWritable).toBe(false);

    onWatchEvent({ kind: "modified", event: { path: "notes/a.md" }, writable: true });
    expect(tab.fsWritable).toBe(true);

    fetchSpy.mockRestore();
  });
});

describe("resolveSpawnContext", () => {
  function placeTabs(tabs: Array<FileTab | TerminalTab | GraphTab | BrowserTab>): void {
    const pane: LeafNode = {
      kind: "leaf",
      id: "pane-spawn",
      tabs,
      activeTabId: tabs[0]?.id ?? null,
    };
    layout.rootId = pane.id;
    layout.activePaneId = pane.id;
    layout.nodes = { [pane.id]: pane };
  }

  function makeFileTab(path: string): FileTab {
    return fileTab({ id: `file-${path}`, path, content: "", saved: "" });
  }

  test("empty pane falls back to workspace root", () => {
    placeTabs([]);
    expect(resolveSpawnContext()).toEqual({ dir: "" });
  });

  test("file editor source -> parent dir + file", () => {
    placeTabs([makeFileTab("notes/sub/a.md")]);
    expect(resolveSpawnContext()).toEqual({
      dir: "notes/sub",
      file: "notes/sub/a.md",
    });
  });

  test("root-level file -> workspace root + file", () => {
    placeTabs([makeFileTab("README.md")]);
    expect(resolveSpawnContext()).toEqual({ dir: "", file: "README.md" });
  });

  test("terminal with cwd -> cwd as dir", () => {
    const terminal: TerminalTab = {
      kind: "terminal",
      id: "term-1",
      title: "Terminal",
      createdAt: 1,
      broadcastEnabled: false,
      broadcastTargetIds: [],
      cwd: "notes/sub",
    };
    placeTabs([terminal]);
    expect(resolveSpawnContext()).toEqual({ dir: "notes/sub" });
  });

  test("terminal without cwd -> workspace root", () => {
    const terminal: TerminalTab = {
      kind: "terminal",
      id: "term-1",
      title: "Terminal",
      createdAt: 1,
      broadcastEnabled: false,
      broadcastTargetIds: [],
    };
    placeTabs([terminal]);
    expect(resolveSpawnContext()).toEqual({ dir: "" });
  });

  test("browser selection of a file -> parent + file", () => {
    placeTabs([
      { kind: "browser", id: "br-1", title: "Files", inspectorOpen: false },
    ]);
    tree.entries = [
      { path: "notes/a.md", is_dir: false, mtime: 1, size: 0 } as TreeEntry,
    ];
    browserSelection.path = "notes/a.md";
    expect(resolveSpawnContext()).toEqual({
      dir: "notes",
      file: "notes/a.md",
    });
  });

  test("browser selection of a directory -> dir only", () => {
    placeTabs([
      { kind: "browser", id: "br-1", title: "Files", inspectorOpen: false },
    ]);
    tree.entries = [
      { path: "notes", is_dir: true, mtime: null, size: 0 } as TreeEntry,
    ];
    browserSelection.path = "notes";
    expect(resolveSpawnContext()).toEqual({ dir: "notes" });
  });

  test("browser with no selection -> workspace root", () => {
    placeTabs([
      { kind: "browser", id: "br-1", title: "Files", inspectorOpen: false },
    ]);
    browserSelection.path = null;
    expect(resolveSpawnContext()).toEqual({ dir: "" });
  });

  test("graph with a file selected -> parent + file", () => {
    placeTabs([
      {
        kind: "graph",
        id: "g-1",
        title: "File Graph",
        selectedNodeId: "notes/a.md",
        depth: 1,
        expanded: { "": true },
        filters: {
          link: true,
          tag: true,
          mention: true,
          language: true,
          img: true,
          folder: true,
          markdown: true,
          source: true,
        },
        inspectorOpen: false,
        pendingSelectId: null,
      },
    ]);
    expect(resolveSpawnContext()).toEqual({
      dir: "notes",
      file: "notes/a.md",
    });
  });

  test("graph with a directory selected -> dir only", () => {
    placeTabs([
      {
        kind: "graph",
        id: "g-1",
        title: "Dir Graph",
        selectedNodeId: "directory:notes/sub",
        depth: 1,
        expanded: { "": true },
        filters: {
          link: true,
          tag: true,
          mention: true,
          language: true,
          img: true,
          folder: true,
          markdown: true,
          source: true,
        },
        inspectorOpen: false,
        pendingSelectId: null,
      },
    ]);
    expect(resolveSpawnContext()).toEqual({ dir: "notes/sub" });
  });

  test("graph with nothing selected -> workspace root", () => {
    placeTabs([
      {
        kind: "graph",
        id: "g-1",
        title: "Graph",
        depth: 1,
        expanded: { "": true },
        filters: {
          link: true,
          tag: true,
          mention: true,
          language: true,
          img: true,
          folder: true,
          markdown: true,
          source: true,
        },
        inspectorOpen: false,
        pendingSelectId: null,
      },
    ]);
    expect(resolveSpawnContext()).toEqual({ dir: "" });
  });

  test("graph with a tag selected -> workspace root (no useful path anchor)", () => {
    placeTabs([
      {
        kind: "graph",
        id: "g-1",
        title: "Tag Graph",
        selectedNodeId: "#foo",
        depth: 1,
        expanded: { "": true },
        filters: {
          link: true,
          tag: true,
          mention: true,
          language: true,
          img: true,
          folder: true,
          markdown: true,
          source: true,
        },
        inspectorOpen: false,
        pendingSelectId: null,
      },
    ]);
    expect(resolveSpawnContext()).toEqual({ dir: "" });
  });

  // An opener names its node by path and the graph resolves it once loaded;
  // a spawn before then reads the path the opener left.
  test("graph opened on a directory, before it loads -> dir only", () => {
    placeTabs([]);
    openFsGraphForDirectory("notes/sub");
    expect(resolveSpawnContext()).toEqual({ dir: "notes/sub" });
  });

  test("graph opened on a file, before it loads -> parent + file", () => {
    placeTabs([]);
    openFsGraphForFile("notes/a.md");
    expect(resolveSpawnContext()).toEqual({ dir: "notes", file: "notes/a.md" });
  });
});

// Per-File-Browser-instance tree metadata. The registry is the keyed
// structure that lets two simultaneously-visible instances keep
// independent expand/collapse state. These tests pin the
// create/read/dispose contract and the cross-instance subscription refcount.
describe("per-instance file browser tree registry", () => {
  test("ensureFbTreeInstance creates a root-expanded record, idempotent", () => {
    const a = ensureFbTreeInstance("pane-1");
    expect(a.expanded).toEqual({ "": true });
    expect(a.subscribedDirs).toEqual({ "": true });
    expect(a.selected).toBeNull();

    a.expanded["notes"] = true;
    // Re-ensure returns the SAME record (no clobber on remount).
    const again = ensureFbTreeInstance("pane-1");
    expect(again).toBe(a);
    expect(again.expanded["notes"]).toBe(true);
  });

  test("instances are independent: expanding one does not touch another", () => {
    const a = ensureFbTreeInstance("pane-1");
    const b = ensureFbTreeInstance("pane-2");
    a.expanded["docs"] = true;
    expect(b.expanded["docs"]).toBeUndefined();
    expect(fbTreeInstance("pane-2")?.expanded).toEqual({ "": true });
  });

  test("fbTreeInstance returns null for an unknown id", () => {
    expect(fbTreeInstance("nope")).toBeNull();
  });

  test("disposeFbTreeInstance forgets the record", () => {
    ensureFbTreeInstance("pane-1");
    expect(fbTreeInstance("pane-1")).not.toBeNull();
    disposeFbTreeInstance("pane-1");
    expect(fbTreeInstance("pane-1")).toBeNull();
    // Disposing an unknown id is a safe no-op.
    expect(() => disposeFbTreeInstance("pane-1")).not.toThrow();
  });

  test("fbDirSubscriberCount is the cross-instance refcount", () => {
    const a = ensureFbTreeInstance("pane-1");
    const b = ensureFbTreeInstance("pane-2");
    // Both implicitly subscribe to the root scope.
    expect(fbDirSubscriberCount("")).toBe(2);
    expect(fbDirSubscriberCount("notes")).toBe(0);

    a.subscribedDirs["notes"] = true;
    expect(fbDirSubscriberCount("notes")).toBe(1);
    b.subscribedDirs["notes"] = true;
    expect(fbDirSubscriberCount("notes")).toBe(2);

    // Last instance to drop the dir takes the count back to zero (the
    // transition that maps to an `unsub` frame).
    delete a.subscribedDirs["notes"];
    delete b.subscribedDirs["notes"];
    expect(fbDirSubscriberCount("notes")).toBe(0);

    disposeFbTreeInstance("pane-2");
    expect(fbDirSubscriberCount("")).toBe(1);
  });
});

// FileTree renders + toggles off the per-instance map, so the expand-all /
// collapse-all helpers target one instance. A dock side and a tab (two
// instances) must not toggle each other; a programmatic reveal fans out to
// every live surface.
describe("per-instance expansion helpers", () => {
  function seedTree(): void {
    const dirs = ["docs", "docs/api", "notes"];
    tree.entries = dirs.map(
      (path): TreeEntry => ({
        path,
        is_dir: true,
        size: 0,
        mtime: null,
      }),
    );
  }

  test("expand-all / collapse-all target only the named instance", () => {
    seedTree();
    const dock = ensureFbTreeInstance("fb-dock-left");
    const tab = ensureFbTreeInstance("fb-tab-1");

    expandAllFoldersForInstance("fb-dock-left");
    expect(dock.expanded).toEqual({
      "": true,
      docs: true,
      "docs/api": true,
      notes: true,
    });
    // The sibling instance is untouched: per-instance independence.
    expect(tab.expanded).toEqual({ "": true });

    collapseAllFoldersForInstance("fb-dock-left");
    expect(dock.expanded).toEqual({ "": true });
  });

  test("revealAndSelect fans ancestor expansion across all live instances", () => {
    const dock = ensureFbTreeInstance("fb-dock-left");
    const tab = ensureFbTreeInstance("fb-tab-1");

    revealAndSelect("docs/api/spec.md");

    // Both surfaces reveal the new entry's ancestor chain (not the file),
    // matching the pre-migration "all surfaces share a reveal" behavior.
    expect(dock.expanded).toEqual({ "": true, docs: true, "docs/api": true });
    expect(tab.expanded).toEqual({ "": true, docs: true, "docs/api": true });
    expect(browserSelection.path).toBe("docs/api/spec.md");
  });
});


for (const standalone of [true, false]) {
  test(`native upload callers keep their own lane in a ${standalone ? "standalone" : "workspace"} window`, async () => {
    const meta = document.createElement("meta");
    meta.name = "chan-files";
    meta.content = "1";
    document.head.append(meta);
    window.history.replaceState(null, "", standalone ? "/?w=window-a&kind=terminal" : "/?w=window-a");
    const urls: string[] = [];
    const invoke = vi.fn(async (cmd: string, args?: unknown) => {
      if (cmd === "native_transfer_status") return null;
      if (cmd === "upload_files_native") {
        urls.push((args as { url: string }).url);
        return [];
      }
      throw new Error(`unexpected ${cmd}`);
    });
    const nativeWindow = window as unknown as { __TAURI__?: unknown };
    nativeWindow.__TAURI__ = { core: { invoke } };
    try {
      raiseUploadPicker("notes");
      await vi.waitFor(() => expect(urls).toHaveLength(1));
      raiseReplacePicker("notes/a.md");
      await vi.waitFor(() => expect(urls).toHaveLength(2));
      onWatchEvent({ type: "window_command", window_id: "window-a", command: "upload", path: "/tmp/in", root: "filesystem" });
      await vi.waitFor(() => expect(urls).toHaveLength(3));
      const params = urls.map((url) => new URL(url).searchParams);
      expect(params.map((q) => [q.get("app"), q.get("root")]), "Files pickers opt in; cs upload keeps its transfer route").toEqual([
        [standalone ? "files" : null, null],
        [standalone ? "files" : null, null],
        [null, "filesystem"],
      ]);
    } finally {
      delete nativeWindow.__TAURI__;
      meta.remove();
      window.history.replaceState(null, "", "/");
    }
  });
}

// The phone apps carry the Tauri runtime but not the desktop's transfer
// commands, so every transfer there takes the browser's path: the WebView
// hands an `<a download>` to the app and raises its own picker for a file
// input.
describe("on a phone app", () => {
  const IPHONE = "Mozilla/5.0 (iPhone; CPU iPhone OS 26_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Mobile/15E148";
  let invoke: ReturnType<typeof vi.fn>;
  const phone = window as unknown as { __TAURI__?: unknown };

  beforeEach(() => {
    window.history.replaceState(null, "", "/?w=window-a");
    invoke = vi.fn(async (cmd: string) => {
      if (cmd === "native_transfer_status") return null;
      throw new Error(`${cmd} not allowed. Command not found`);
    });
    phone.__TAURI__ = { core: { invoke } };
    vi.spyOn(navigator, "userAgent", "get").mockReturnValue(IPHONE);
  });

  afterEach(() => {
    delete phone.__TAURI__;
    resetHostVocabularyForTests();
    disposeUploadRequests();
    vi.restoreAllMocks();
    document.querySelectorAll('input[type="file"]').forEach((input) => input.remove());
    window.history.replaceState(null, "", "/");
  });

  async function settled(): Promise<void> {
    await new Promise((resolve) => setTimeout(resolve, 0));
  }

  function nativeCalls(): string[] {
    return invoke.mock.calls
      .map(([cmd]) => cmd as string)
      .filter((cmd) => cmd === "download_file_native" || cmd === "upload_files_native");
  }

  test("cs download hands the file to the WebView's own download", async () => {
    const plain = vi.spyOn(fileOps, "downloadPath").mockImplementation(() => {});

    onWatchEvent({ type: "window_command", window_id: "window-a", command: "download", path: "notes/a.md", is_dir: false, root: "workspace" });
    await settled();

    expect(plain.mock.calls).toEqual([["notes/a.md", false, "workspace"]]);
    expect(nativeCalls()).toEqual([]);
  });

  test("cs upload asks with the Choose files card, whose input the WebView answers", async () => {
    const click = vi.spyOn(HTMLInputElement.prototype, "click").mockImplementation(() => {});

    onWatchEvent({ type: "window_command", window_id: "window-a", command: "upload", path: "notes", root: "workspace" });
    await settled();

    expect(uploadRequestState.pending?.path).toBe("notes");
    expect(click, "no live activation, so the card waits for a tap").not.toHaveBeenCalled();
    expect(nativeCalls()).toEqual([]);
  });

  test("the Files app's upload and replace pickers are file inputs", async () => {
    const click = vi.spyOn(HTMLInputElement.prototype, "click").mockImplementation(() => {});

    raiseUploadPicker("notes", "workspace");
    raiseReplacePicker("notes/a.md");
    await settled();

    expect(click).toHaveBeenCalledTimes(2);
    expect(nativeCalls()).toEqual([]);
  });
});
