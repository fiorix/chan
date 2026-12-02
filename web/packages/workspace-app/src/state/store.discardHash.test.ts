// @vitest-environment jsdom

import { afterEach, beforeEach, expect, test, vi } from "vitest";
import { preferences, serveMeta } from "../__tests__/standalone";

vi.mock("../api/client", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../api/client")>();
  return {
    ...actual,
    api: {
      ...actual.api,
      config: async () => ({ revision: 1, preferences: preferences(), workspaces: [] }),
      health: async () => ({ instance: "a" }),
      terminalRoster: async () => ({ sessions: [] }),
      getSession: async () => null,
      putSession: async () => {},
      deleteSession: async () => {},
    },
    openWatchSocket: () => Object.assign(() => {}, {
      subscribeDir() {}, unsubscribeDir() {}, reportTransfers() {},
    }),
  };
});

let store: typeof import("./store.svelte");
let tabs: typeof import("./tabs.svelte");
let fixtures: typeof import("../__tests__/tabs");

beforeEach(async () => {
  vi.resetModules();
  window.history.replaceState({}, "", "/?kind=terminal&w=discard-hash&seed=0");
  sessionStorage.clear();
  localStorage.clear();
  serveMeta("chan-files", false);
  serveMeta("chan-drafts", false);
  store = await import("./store.svelte");
  tabs = await import("./tabs.svelte");
  fixtures = await import("../__tests__/tabs");
  vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
  vi.spyOn(globalThis, "fetch").mockResolvedValue(new Response(null, { status: 204 }));
  fixtures.resetLayout([fixtures.terminalTab({ id: "first", terminalSessionId: "session-first" })]);
  tabs.splitActive("row");
  tabs.activePane().tabs.push(fixtures.terminalTab({ id: "second", terminalSessionId: "session-second" }));
  store.searchPanel.open = true;
  store.searchPanel.query = "find me";
  store.persistStateToHash();
  expect(new URLSearchParams(window.location.hash.slice(1)).has("s")).toBe(true);
  expect(new URLSearchParams(window.location.hash.slice(1)).has("search")).toBe(true);
});

afterEach(() => {
  store.__testResetSessionWrites();
  store.stopSessionSyncRefetch();
  store.__testResetSessionDiscarded();
  delete (window as Window & { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
  vi.restoreAllMocks();
  vi.useRealTimers();
});

function pagehide(): void {
  const add = vi.spyOn(window, "addEventListener");
  store.installSessionFlushHook();
  const listener = add.mock.calls.find(([type]) => type === "pagehide")?.[1];
  if (typeof listener !== "function") throw new Error("exit flush was not installed");
  window.removeEventListener("pagehide", listener);
  listener(new Event("pagehide"));
}

async function reload(): Promise<void> {
  store.__testResetSessionWrites();
  store.__testResetSessionDiscarded();
  fixtures.resetLayout();
  await store.bootstrap();
}

test.each([false, true])("discard removes the layout and search before reload (own reload already marked: %s)", async (marked) => {
  if (marked) {
    pagehide();
    expect(sessionStorage.getItem("chan.layout.ownReload:discard-hash")).toBe("1");
  }
  store.discardWindowSessionLocal();
  const hash = new URLSearchParams(window.location.hash.slice(1));
  expect(hash.has("s")).toBe(false);
  expect(hash.has("search")).toBe(false);
  store.persistStateToHash();
  expect(window.location.hash).toBe("");
  await reload();
  expect(tabs.hasAnyTab()).toBe(false);
  expect(Object.values(tabs.layout.nodes).filter((node) => node.kind === "leaf")).toHaveLength(1);
});

test("discard removes the hash when the history write budget is full", () => {
  const now = performance.now();
  vi.spyOn(performance, "now").mockReturnValue(now);
  for (let i = 0; i < 90; i++) {
    tabs.layout.focusColor = i % 2 === 0 ? "green" : "blue";
    store.persistStateToHash();
  }
  expect(new URLSearchParams(window.location.hash.slice(1)).has("s")).toBe(true);
  store.discardWindowSessionLocal();
  const hash = new URLSearchParams(window.location.hash.slice(1));
  expect(hash.has("s")).toBe(false);
  expect(hash.has("search")).toBe(false);
});

test("a failed close immediately restores the hash so reload keeps the layout", async () => {
  const before = tabs.serializeLayout();
  Object.defineProperty(window, "__TAURI_INTERNALS__", {
    configurable: true,
    value: { invoke: async () => { throw "destroy failed"; } },
  });
  await store.closeEmptiedWindow({ movedOut: null });
  expect(store.__testReadLayoutReloadSnapshot()).toBeNull();
  expect(new URLSearchParams(window.location.hash.slice(1)).has("search")).toBe(true);
  await reload();
  expect(tabs.serializeLayout()).toEqual(before);
});

test("an undiscarded window keeps its hash and split layout on reload", async () => {
  const hash = window.location.hash;
  const before = tabs.serializeLayout();
  store.persistStateToHash();
  expect(window.location.hash).toBe(hash);
  await reload();
  expect(tabs.serializeLayout()).toEqual(before);
});

test.each(["queued save", "retry"])("a discarded window keeps its reload snapshot empty through a %s", async (pending) => {
  const { api } = await import("../api/client");
  let resolveWrite!: () => void;
  let rejectWrite!: (error: Error) => void;
  const put = vi.spyOn(api, "putSession").mockImplementationOnce(() => new Promise<void>((resolve, reject) => {
    resolveWrite = resolve;
    rejectWrite = reject;
  }));
  store.scheduleSessionSave();
  await vi.advanceTimersByTimeAsync(750);
  expect(put).toHaveBeenCalledTimes(1);
  store.scheduleSessionSave();
  await vi.advanceTimersByTimeAsync(750);
  store.discardWindowSessionLocal();
  expect(store.__testReadLayoutReloadSnapshot()).toBeNull();
  if (pending === "retry") rejectWrite(new Error("write failed"));
  else resolveWrite();
  await vi.advanceTimersByTimeAsync(1_000);
  expect(store.__testReadLayoutReloadSnapshot()).toBeNull();
  expect(put).toHaveBeenCalledTimes(1);
  await reload();
  expect(tabs.hasAnyTab()).toBe(false);
});

test("discard followed by pagehide leaves no layout to restore on reload", async () => {
  store.discardWindowSessionLocal();
  const writes = vi.spyOn(sessionStorage.__proto__, "setItem");
  pagehide();
  expect(store.__testReadLayoutReloadSnapshot()).toBeNull();
  expect(writes.mock.calls.filter(([key]) => key === "chan.layout.reload:discard-hash")).toHaveLength(0);
  expect(fetch).not.toHaveBeenCalled();
  await reload();
  expect(tabs.hasAnyTab()).toBe(false);
});
