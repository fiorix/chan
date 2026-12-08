// @vitest-environment jsdom
//
// A tab whose live session ended before the server confirmed that its text
// was written keeps the unsaved mark while its buffer equals its saved text:
// the saved text is what the session's authority confirmed, and the file may
// lack it. Everything that decides whether to save the tab, whether a close
// asks, or whether its text may be replaced reads such a tab as unsaved, and
// an accepted save over the files route is what clears the mark.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import { api, sessionWindowId } from "../api/client";
import { draftClientPath } from "../api/fileIdentity";
import { fileTab, readTab, resetLayout } from "../__tests__/tabs";
import { confirmState, resolveConfirm } from "./confirm.svelte";
import { onWatchEvent } from "./store.svelte";
import {
  cancelPaneMode, dirtyPaths, dismissConflict, enterPaneMode, forceReloadFromDisk, isDirty, paneMode, reconcileLayout,
  forgetFileChecksForTests, refreshTabFromDisk, saveTab, scheduleAutosave, scheduleMissingFileCheck, type FileTab, type LeafNode, type SerNode,
} from "./tabs.svelte";

const PATH = "notes/a.md";
const REASON = "the server could not write it (disk full)";
/// The tab as a session that ended over a held save leaves it.
const left = (over: Record<string, unknown> = {}) => fileTab({
  id: "left", path: PATH, mode: "source", content: "helloY", saved: "helloY", unresolvedLiveSave: true,
  saveError: REASON, ...over,
});
const tab = () => readTab("left")!;

async function windowCommand(command: "pane_exec" | "pane_query", op?: Record<string, unknown>) {
  const reply = vi.spyOn(api, "windowReply").mockResolvedValue(undefined);
  reply.mockClear();
  onWatchEvent({ type: "window_command", window_id: sessionWindowId(), command, request_id: "request", op });
  for (let i = 0; i < 20 && reply.mock.calls.length === 0; i++) await vi.advanceTimersByTimeAsync(0);
  expect(reply).toHaveBeenCalledTimes(1);
  return reply.mock.calls[0]![0].payload as Record<string, unknown>;
}

beforeEach(() => {
  vi.useFakeTimers();
  localStorage.setItem("chan.docsync", "0");
  resetLayout([left()]);
});
afterEach(() => {
  dismissConflict();
  if (confirmState.open) resolveConfirm(false);
  resetLayout();
  forgetFileChecksForTests();
  localStorage.clear();
  vi.restoreAllMocks();
  vi.useRealTimers();
});

describe("a tab left unsaved by a session that ended, its buffer equal to its saved text", () => {
  test("it reads unsaved, and the file tree marks its path", () => {
    expect({ unsaved: isDirty(tab()), tree: [...dirtyPaths()] }).toEqual({ unsaved: true, tree: [PATH] });
  });

  test("the autosave timer writes it, and the accepted write clears the mark and the reason", async () => {
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2000000000" });
    scheduleAutosave("pane-test", "left");
    await vi.advanceTimersByTimeAsync(801);
    expect({ bodies: write.mock.calls.map(call => call[1]), unsaved: isDirty(tab()), mark: tab().unresolvedLiveSave,
      line: tab().saveError }).toEqual({ bodies: ["helloY"], unsaved: false, mark: false, line: null });
  });

  test("a write the server does not accept leaves the mark", async () => {
    vi.spyOn(api, "write").mockRejectedValue(new Error("the disk flush failed"));
    await saveTab(tab()).catch(() => {});
    expect({ unsaved: isDirty(tab()), mark: tab().unresolvedLiveSave }).toEqual({ unsaved: true, mark: true });
  });

  test("the accepted save of another tab of the file does not write its text into this one", async () => {
    resetLayout([left(), fileTab({ id: "other", path: PATH, mode: "source", content: "other text", saved: "hello" })]);
    vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2000000000" });
    await saveTab(readTab("other")!);
    expect({ other: readTab("other")!.saved, content: tab().content, mark: tab().unresolvedLiveSave }).toEqual({
      other: "other text", content: "helloY", mark: true,
    });
  });

  test("an unforced pane close is blocked for it, and a pane query reports it dirty", async () => {
    const closed = await windowCommand("pane_exec", { kind: "close_tab", pane_id: "pane-test", tab_id: "left" });
    const queried = await windowCommand("pane_query") as { panes: { sides: { a: { tabs: { id: string; dirty?: boolean }[] } } }[] };
    expect({ ok: closed.ok, blocked: closed.blocked, open: readTab("left") !== undefined,
      dirty: queried.panes[0]!.sides.a.tabs.find(t => t.id === "left")?.dirty }).toEqual({
      ok: false, blocked: [{ tab: "a.md", reason: "unsaved changes" }], open: true, dirty: true,
    });
  });

  // A tab whose file went, or whose draft is gone, may hold the only copy of
  // its text however it reads: an unforced close from the CLI, of the tab,
  // its pane or every pane, is refused for it as for an unsaved one, and the
  // reason says why.
  test.each([
    ["a missing file's tab that reads saved", PATH, "may hold the only copy of a missing file"],
    ["a gone draft's tab that reads saved", draftClientPath({ path: "untitled/draft.md", draft_id: "v1:gone" }),
      "may hold the only copy of a draft that is gone"],
  ] as const)("%s: an unforced pane close is blocked for it, and a pane query reports it dirty", async (_what, path, reason) => {
    resetLayout([fileTab({ id: "left", path, mode: "source", content: "mine", saved: "mine", savedMtime: 1,
      savedMtimeNs: "1000000000", fileMissing: { path, fragment: null } })]);
    const closes = [];
    for (const op of [{ kind: "close_tab", pane_id: "pane-test", tab_id: "left" }, { kind: "close_pane", pane_id: "pane-test" },
      { kind: "close_all" }]) {
      const closed = await windowCommand("pane_exec", op);
      closes.push({ ok: closed.ok, reasons: (closed.blocked as { reason: string }[]).map(b => b.reason) });
    }
    const queried = await windowCommand("pane_query") as { panes: { sides: { a: { tabs: { id: string; dirty?: boolean }[] } } }[] };
    expect({ closes, open: readTab("left")?.content, asked: confirmState.open,
      dirty: queried.panes[0]!.sides.a.tabs.find(t => t.id === "left")?.dirty }).toEqual({
      closes: [{ ok: false, reasons: [reason] }, { ok: false, reasons: [reason] }, { ok: false, reasons: [reason] }],
      open: "mine", asked: false, dirty: true,
    });
  });

  // A clean tab whose file check has had no answer may hold the only copy of
  // its text, its file perhaps gone: an unforced close from the CLI is
  // refused for it, saying so, and a pane query reports it dirty.
  test.each([
    ["the check's read failed in transport and is asked again", "retry"],
    ["a removal waits for the live session that holds it", "held"],
  ] as const)("%s: an unforced pane close is blocked for it, and a pane query reports it dirty", async (_what, how) => {
    resetLayout([fileTab({ id: "left", path: PATH, mode: "source", content: "mine", saved: "mine",
      ...(how === "held" ? { doc: { state: "attached" as const, peers: 0 } } : {}) })]);
    vi.spyOn(api, "readStream").mockRejectedValue(new TypeError("Failed to fetch"));
    scheduleMissingFileCheck("left", PATH);
    await vi.advanceTimersByTimeAsync(200);
    const closed = await windowCommand("pane_exec", { kind: "close_tab", pane_id: "pane-test", tab_id: "left" });
    const queried = await windowCommand("pane_query") as { panes: { sides: { a: { tabs: { id: string; dirty?: boolean }[] } } }[] };
    expect({ ok: closed.ok, reasons: (closed.blocked as { reason: string }[]).map(b => b.reason), open: readTab("left")?.content,
      dirty: queried.panes[0]!.sides.a.tabs.find(t => t.id === "left")?.dirty }).toEqual({
      ok: false, reasons: ["its file may be gone; the check could not read it"], open: "mine", dirty: true,
    });
  });

  // A guard: a missing file's tab that holds no text has nothing to lose.
  test("an unforced pane close of a missing file's tab that holds no text closes it", async () => {
    resetLayout([fileTab({ id: "left", path: PATH, mode: "source", content: "", saved: "", fileMissing: { path: PATH, fragment: null } })]);
    const closed = await windowCommand("pane_exec", { kind: "close_tab", pane_id: "pane-test", tab_id: "left" });
    expect({ ok: closed.ok, blocked: closed.blocked, open: readTab("left") !== undefined }).toEqual({ ok: true, blocked: [], open: false });
  });

  test("a layout from another window that no longer holds it does not drop it", () => {
    const remote: SerNode = { k: "l", t: [] };
    expect({ result: reconcileLayout(remote), kept: readTab("left")?.content }).toEqual({ result: "diverged", kept: "helloY" });
  });

  test("a watcher's missing-file check probes the path and does not reload over it", async () => {
    const read = vi.spyOn(api, "read").mockResolvedValue({ path: PATH, content: "hello", mtime: 1, mtime_ns: "1000000000", writable: true } as never);
    scheduleMissingFileCheck("left", PATH);
    await vi.advanceTimersByTimeAsync(200);
    expect({ probes: read.mock.calls.length, content: tab().content, mark: tab().unresolvedLiveSave, loading: tab().loading }).toEqual({
      probes: 1, content: "helloY", mark: true, loading: false,
    });
  });

  test("a refresh from disk leaves it alone", async () => {
    const read = vi.spyOn(api, "read").mockResolvedValue({ path: PATH, content: "hello", mtime: 1, mtime_ns: "1000000000", writable: true } as never);
    await refreshTabFromDisk("left");
    expect({ reads: read.mock.calls.length, content: tab().content, mark: tab().unresolvedLiveSave }).toEqual({
      reads: 0, content: "helloY", mark: true,
    });
  });

  test("Reload from disk asks before it replaces the text", async () => {
    const read = vi.spyOn(api, "read").mockResolvedValue({ path: PATH, content: "hello", mtime: 1, mtime_ns: "1000000000", writable: true } as never);
    const reloading = forceReloadFromDisk("left");
    await vi.advanceTimersByTimeAsync(0);
    const asked = { open: confirmState.open, title: confirmState.title, reads: read.mock.calls.length };
    resolveConfirm(false);
    await reloading;
    expect({ asked, content: tab().content }).toEqual({
      asked: { open: true, title: "Reload from disk?", reads: 0 }, content: "helloY",
    });
  });
});

describe("text typed while Hybrid Nav is up, into the tab its draft's pane holds", () => {
  test("an unforced pane close is blocked for the typed text, and a pane query reports the tab dirty", async () => {
    resetLayout([left({ content: "hello", saved: "hello", unresolvedLiveSave: false, saveError: null })]);
    enterPaneMode();
    try {
      const shown = (paneMode.draft!.nodes["pane-test"] as LeafNode).tabs.find((t) => t.id === "left") as FileTab;
      shown.content = "hello plus mine";
      const closed = await windowCommand("pane_exec", { kind: "close_tab", pane_id: "pane-test", tab_id: "left" });
      const queried = await windowCommand("pane_query") as { panes: { sides: { a: { tabs: { id: string; dirty?: boolean }[] } } }[] };
      expect({ ok: closed.ok, blocked: closed.blocked, open: readTab("left") !== undefined,
        dirty: queried.panes[0]!.sides.a.tabs.find(t => t.id === "left")?.dirty }).toEqual({
        ok: false, blocked: [{ tab: "a.md", reason: "unsaved changes" }], open: true, dirty: true,
      });
    } finally {
      cancelPaneMode();
    }
  });
});
