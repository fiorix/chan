// @vitest-environment jsdom
import { afterEach, beforeEach, expect, test, vi } from "vitest";
import { preferences, serveMeta } from "../__tests__/standalone";

const host = vi.hoisted(() => ({ managed: true, exited: false }));
vi.mock("../api/desktop", async (original) => ({
  ...(await original<typeof import("../api/desktop")>()),
  supportsNativeWindowClose: async () => host.managed,
  isManagedNativeCloseSurface: () => host.managed,
  nativeTerminalState: async () => host.exited ? { native_window: "term-empty", pending: { session: "ended", generation: 1 } } : null,
  prepareNativeWindowClose: async () => ({ id: "empty", last_shown: false, other_sessions: 0, terminal_exit: false }),
  answerNativeWindowClose: async () => "kept",
}));

let client: typeof import("../api/client");
let store: typeof import("./store.svelte");
let tabs: typeof import("./tabs.svelte");
let fixtures: typeof import("../__tests__/tabs");

beforeEach(async () => {
  vi.resetModules();
  host.managed = true;
  host.exited = false;
  window.history.replaceState({}, "", "/?kind=terminal&w=term-empty&seed=0");
  sessionStorage.clear();
  localStorage.clear();
  serveMeta("chan-files", false);
  serveMeta("chan-drafts", false);
  client = await import("../api/client");
  vi.spyOn(client, "openWatchSocket").mockImplementation(() => Object.assign(() => {}, {
    subscribeDir() {}, unsubscribeDir() {}, reportTransfers() {}, probe() {}, close() {},
  }));
  vi.spyOn(client.api, "config").mockResolvedValue({ revision: 1, preferences: preferences(), workspaces: [] });
  vi.spyOn(client.api, "getSession").mockResolvedValue(null);
  vi.spyOn(client.api, "putSession").mockResolvedValue();
  vi.spyOn(client.api, "deleteSession").mockResolvedValue();
  vi.spyOn(client.api, "terminalRoster").mockResolvedValue([]);
  vi.spyOn(globalThis, "fetch").mockResolvedValue(new Response(null, { status: 204 }));
  store = await import("./store.svelte");
  tabs = await import("./tabs.svelte");
  fixtures = await import("../__tests__/tabs");
  vi.useFakeTimers();
});

afterEach(() => {
  store.discardWindowSessionLocal();
  store.stopSessionSyncRefetch();
  vi.clearAllTimers();
  vi.useRealTimers();
  vi.restoreAllMocks();
});

async function save(): Promise<void> {
  store.scheduleSessionSave();
  await vi.advanceTimersByTimeAsync(750);
}

test.each(["debounce", "exit"].flatMap((trigger) =>
  (["blue", "green"] as const).map((color) => ({ trigger, color }))))("a never-occupied $color native window makes no session mutation on $trigger", async ({ trigger, color }) => {
  await store.bootstrap();
  expect(tabs.hasAnyTab()).toBe(false);
  tabs.layout.focusColor = color;
  if (trigger === "debounce") {
    await save();
    await save();
    store.flushSessionSaveOnExit();
  }
  else store.flushSessionSaveOnExit();
  expect(client.api.putSession).not.toHaveBeenCalled();
  expect(client.api.deleteSession).not.toHaveBeenCalled();
  expect(fetch).not.toHaveBeenCalled();
});

test.each(["debounce", "exit"].flatMap((trigger) =>
  (["blue", "green"] as const).flatMap((color) =>
    [true, false].map((native) => ({ trigger, color, native })))))(
  "retained empty $color layout uses $trigger persistence (native: $native)", async ({ trigger, color, native }) => {
    host.managed = native;
    await store.bootstrap();
    fixtures.resetLayout([fixtures.terminalTab({ terminalSessionId: "live" })]);
    tabs.layout.focusColor = color;
    await save();
    expect(client.api.putSession).toHaveBeenCalledOnce();
    vi.mocked(client.api.putSession).mockClear();
    fixtures.resetLayout([]);
    tabs.layout.focusColor = color;
    const expected = { layout: { k: "l", t: [], ...(color === "green" ? { f: 1, wc: "g" } : {}) } };
    if (trigger === "debounce") {
      await save();
      if (native) {
        expect(client.api.putSession).toHaveBeenCalledWith(expected);
        expect(client.api.deleteSession).not.toHaveBeenCalled();
      } else {
        expect(client.api.putSession).not.toHaveBeenCalled();
        expect(client.api.deleteSession).toHaveBeenCalledOnce();
      }
      expect(fetch).not.toHaveBeenCalled();
    } else {
      store.flushSessionSaveOnExit();
      expect(fetch).toHaveBeenCalledOnce();
      const init = vi.mocked(fetch).mock.calls[0]![1]!;
      expect(init.method).toBe(native ? "PUT" : "DELETE");
      if (native) expect(JSON.parse(init.body as string)).toEqual(expected);
      expect(client.api.putSession).not.toHaveBeenCalled();
      expect(client.api.deleteSession).not.toHaveBeenCalled();
    }
  },
);

test.each(["debounce", "exit"])("a loaded green empty native layout survives %s without spawning or deleting", async (trigger) => {
  vi.mocked(client.api.getSession).mockResolvedValue({ layout: { k: "l", t: [], wc: "g" } });
  await store.bootstrap();
  expect(tabs.hasAnyTab()).toBe(false);
  expect(tabs.layout.focusColor).toBe("green");
  if (trigger === "debounce") await save();
  else store.flushSessionSaveOnExit();
  expect(client.api.putSession).not.toHaveBeenCalled();
  expect(client.api.deleteSession).not.toHaveBeenCalled();
  expect(fetch).not.toHaveBeenCalled();
});

test.each(["loaded", "saved", "exited", "emptied"])("a %s native window persists its retained empty layout", async (history) => {
  if (history === "loaded") vi.mocked(client.api.getSession).mockResolvedValue({ layout: { k: "l", t: [] } });
  if (history === "exited") host.exited = true;
  await store.bootstrap();
  if (history === "saved") {
    fixtures.resetLayout([fixtures.terminalTab({ terminalSessionId: "live" })]);
    await save();
    vi.mocked(client.api.putSession).mockClear();
  }
  fixtures.resetLayout([]);
  if (history === "emptied") await store.closeEmptiedWindow({ movedOut: null });
  await save();
  if (history === "loaded") {
    // An unchanged loaded empty blob needs no write; exit must not delete it.
    store.flushSessionSaveOnExit();
    expect(client.api.deleteSession).not.toHaveBeenCalled();
    expect(fetch).not.toHaveBeenCalled();
  } else {
    expect(client.api.putSession).toHaveBeenCalledWith({ layout: { k: "l", t: [] } });
  }
});

test.each([true, false])("restored empty split seeds only on the legacy surface (native: %s)", async (native) => {
  host.managed = native;
  window.history.replaceState({}, "", "/?kind=terminal&w=term-empty");
  vi.mocked(client.api.getSession).mockResolvedValue({ layout: { k: "s", d: "r", r: 0.5, a: { k: "l", t: [] }, b: { k: "l", t: [] } } });
  await store.bootstrap();
  expect(tabs.hasAnyTab()).toBe(!native);
});
