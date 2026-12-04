// @vitest-environment jsdom

import { afterEach, beforeEach, expect, test, vi } from "vitest";
import { json, recordRequests, stopRecordingRequests } from "../__tests__/fetch";
import { fileTab, resetLayout, terminalTab } from "../__tests__/tabs";
import { sessionWindowId } from "../api/client";
import { __testResetSessionDiscarded, __testResetSessionWrites, __testSetBootstrapHydrated, __testSetSessionLoad, closeEmptiedWindow, discardWindowSession, discardWindowSessionLocal, installSessionFlushHook, onWatchEvent, scheduleSessionSave, stopSessionSyncRefetch, ui } from "./store.svelte";
import { closeTab, consumeLastMovedOutSession, isTerminalMoving, layout, markTerminalMovingOut, peekLastMovedOutSession, serializeLayout } from "./tabs.svelte";

let stored: unknown;
let requests: ReturnType<typeof recordRequests>;
let holdDelete: (() => void) | null;
let holdPut: (() => void) | null;
let delayDelete: boolean;
let delayPut: boolean;

beforeEach(() => {
  vi.useFakeTimers();
  __testResetSessionDiscarded();
  __testResetSessionWrites();
  __testSetBootstrapHydrated(true);
  __testSetSessionLoad(true);
  resetLayout([fileTab()]);
  stored = null;
  holdDelete = null;
  holdPut = null;
  delayDelete = false;
  delayPut = false;
  Object.defineProperty(window, "__TAURI_INTERNALS__", {
    configurable: true,
    value: { invoke: async () => { throw "  destroy failed  "; } },
  });
  requests = recordRequests((request) => {
    if (request.path !== "/api/session") return json([]);
    if (request.method === "GET") return json(stored);
    if (request.method === "DELETE") {
      const apply = () => { stored = null; return new Response(null, { status: 204 }); };
      if (delayDelete) return new Promise((resolve) => { holdDelete = () => resolve(apply()); });
      return apply();
    }
    const apply = () => { stored = request.body; return new Response(null, { status: 204 }); };
    if (delayPut) return new Promise((resolve) => { holdPut = () => resolve(apply()); });
    return apply();
  });
});

afterEach(async () => {
  holdDelete?.();
  holdPut?.();
  await vi.advanceTimersByTimeAsync(0);
  stopSessionSyncRefetch();
  discardWindowSessionLocal();
  __testResetSessionWrites();
  __testResetSessionDiscarded();
  delete (window as Window & { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
  consumeLastMovedOutSession();
  stopRecordingRequests();
  vi.restoreAllMocks();
  vi.useRealTimers();
});

function count(method: string): number {
  return requests.filter((request) => request.path === "/api/session" && request.method === method).length;
}

async function save(): Promise<void> {
  scheduleSessionSave();
  await vi.advanceTimersByTimeAsync(750);
}

test.each([undefined, "moved-shell"])("legacy failed close consumes the move marker (%s) after protecting its discard", async (session) => {
  const pane = resetLayout([terminalTab({ id: "moving", terminalSessionId: session })]);
  markTerminalMovingOut("moving");
  await closeTab(pane.id, "moving", { force: true });
  isTerminalMoving("moving");
  const movedOut = peekLastMovedOutSession();
  expect(movedOut).toEqual({ session: session ?? null });
  await closeEmptiedWindow({ movedOut });
  expect(ui.status).toContain("saving continues");
  const deletion = requests.find((request) => request.path === "/api/session" && request.method === "DELETE");
  expect(deletion?.query.get("moved")).toBe("1");
  expect(deletion?.query.get("session")).toBe(session ?? null);
  expect(peekLastMovedOutSession()).toBeNull();
});

test("a failed close schedules a real save even without another layout edit", async () => {
  await save();
  expect(count("PUT")).toBe(1);
  await closeEmptiedWindow({ movedOut: null });
  expect(count("DELETE")).toBe(1);
  expect(stored).toBeNull();
  await vi.advanceTimersByTimeAsync(750);
  expect(count("PUT")).toBe(2);
  expect(stored).not.toBeNull();
  expect(ui.status).toContain("saving continues");
});

test("a failed close restores exit saving before the debounce fires", async () => {
  await closeEmptiedWindow({ movedOut: null });
  installSessionFlushHook();
  window.dispatchEvent(new Event("pagehide"));
  expect(count("PUT")).toBe(1);
  expect(stored).not.toBeNull();
});

test("a failed close accepts a later peer layout", async () => {
  await closeEmptiedWindow({ movedOut: null });
  await vi.advanceTimersByTimeAsync(750);
  stored = { layout: { ...serializeLayout(), wc: "g" } };
  onWatchEvent({ kind: "session_changed", w: sessionWindowId(), client: "peer" });
  await vi.advanceTimersByTimeAsync(250);
  expect(count("GET")).toBe(1);
  expect(layout.focusColor).toBe("green");
});

test("a late discard answer schedules another save after the window recovers", async () => {
  delayDelete = true;
  await closeEmptiedWindow({ movedOut: null });
  await save();
  expect(stored).not.toBeNull();
  expect(holdDelete).not.toBeNull();
  holdDelete!();
  await vi.advanceTimersByTimeAsync(750);
  expect(count("DELETE")).toBe(1);
  expect(count("PUT")).toBe(2);
  expect(stored).not.toBeNull();
});

test("a pre-discard write settling after recovery does not repeat the DELETE", async () => {
  delayPut = true;
  await save();
  await closeEmptiedWindow({ movedOut: null });
  delayPut = false;
  expect(holdPut).not.toBeNull();
  holdPut!();
  await vi.advanceTimersByTimeAsync(750);
  expect(count("DELETE")).toBe(1);
  expect(count("PUT")).toBe(2);
  expect(stored).not.toBeNull();
});

test("a library discard during a close's in-flight PUT keeps the repeat DELETE", async () => {
  delayPut = true;
  await save();
  const discarded = discardWindowSession();
  expect(count("DELETE")).toBe(1);
  onWatchEvent({ type: "window_command", window_id: sessionWindowId(), command: "window_discarded" });
  holdPut!();
  await discarded;
  expect(count("DELETE")).toBe(2);
  expect(stored).toBeNull();
});

test("a follower discard cleans up an in-flight PUT without reaping", async () => {
  delete (window as Window & { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
  delayPut = true;
  await save();
  onWatchEvent({ type: "window_command", window_id: sessionWindowId(), command: "window_discarded" });
  holdPut!();
  await vi.advanceTimersByTimeAsync(0);
  expect(stored).toBeNull();
  const deletes = requests.filter((request) => request.path === "/api/session" && request.method === "DELETE");
  expect(deletes.length).toBeGreaterThan(0);
  expect(deletes.every((request) => request.query.get("moved") === "1")).toBe(true);
});

test.each([false, true])("an empty recovered window does not repeat its discard before the next edit (delayed DELETE: %s)", async (delayed) => {
  resetLayout([]);
  delayDelete = delayed;
  await closeEmptiedWindow({ movedOut: null });
  holdDelete?.();
  delayDelete = false;
  await vi.advanceTimersByTimeAsync(750);
  expect(count("DELETE")).toBe(1);
  resetLayout([fileTab()]);
  await save();
  expect(count("PUT")).toBe(1);
  expect(stored).not.toBeNull();
});

test("two failed closes restore the record when the first DELETE answers last", async () => {
  delayDelete = true;
  await closeEmptiedWindow({ movedOut: null });
  const firstDelete = holdDelete!;
  await save();
  await closeEmptiedWindow({ movedOut: null });
  const secondDelete = holdDelete!;
  secondDelete();
  await vi.advanceTimersByTimeAsync(750);
  expect(stored).not.toBeNull();
  firstDelete();
  await vi.advanceTimersByTimeAsync(750);
  expect(count("DELETE")).toBe(2);
  expect(count("PUT")).toBe(3);
  expect(stored).not.toBeNull();
});

test.each([false, true])("a recovered window that empties before saving sends no second DELETE (delayed DELETE: %s)", async (delayed) => {
  delayDelete = delayed;
  await closeEmptiedWindow({ movedOut: null });
  // A late discard can answer before the reaped terminal's closed frame.
  holdDelete?.();
  await vi.advanceTimersByTimeAsync(0);
  resetLayout([]);
  await vi.advanceTimersByTimeAsync(750);
  expect(count("DELETE")).toBe(1);
  expect(count("PUT")).toBe(0);
});

test("a superseded discard does not repeat its reaping DELETE after a write settles", async () => {
  delayPut = true;
  await save();
  const firstDiscard = discardWindowSession();
  const movedDiscard = discardWindowSession({ reap: false, movedSession: "moved-session" });
  expect(count("DELETE")).toBe(2);
  holdPut!();
  await Promise.all([firstDiscard, movedDiscard]);
  const deletes = requests.filter((request) => request.path === "/api/session" && request.method === "DELETE");
  expect(deletes).toHaveLength(3);
  expect(deletes.filter((request) => !request.query.has("moved"))).toHaveLength(1);
  expect(deletes[2]!.query.get("session")).toBe("moved-session");
  expect(stored).toBeNull();
});
