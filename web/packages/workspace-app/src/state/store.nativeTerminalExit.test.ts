// @vitest-environment jsdom
import { afterEach, beforeEach, expect, test, vi } from "vitest";
import { preferences, serveMeta } from "../__tests__/standalone";

vi.mock("../api/desktop", async (original) => ({
  ...(await original<typeof import("../api/desktop")>()),
  supportsNativeWindowClose: async () => true,
  nativeTerminalState: vi.fn(),
}));

let store: typeof import("./store.svelte");
let client: typeof import("../api/client");
let desktop: typeof import("../api/desktop");
const saved = { layout: { k: "l" as const, t: [{ k: "t" as const, n: "exited shell", tsid: "old-shell" }] } };

beforeEach(async () => {
  vi.resetModules();
  localStorage.clear();
  sessionStorage.clear();
  window.history.replaceState({}, "", "/?kind=terminal&lib=local&w=native");
  serveMeta("chan-files", false);
  serveMeta("chan-drafts", false);
  client = await import("../api/client");
  desktop = await import("../api/desktop");
  vi.mocked(desktop.nativeTerminalState).mockResolvedValue({ native_window: "surface", pending: { session: "old-shell", generation: 7 }, kept: true });
  vi.spyOn(client.api, "config").mockResolvedValue({ revision: 1, preferences: preferences(), workspaces: [] });
  vi.spyOn(client.api, "getSession").mockResolvedValue(saved);
  vi.spyOn(client.api, "putSession").mockResolvedValue(undefined);
  vi.spyOn(client.api, "deleteSession").mockResolvedValue(undefined);
  vi.spyOn(client.api, "terminalRoster").mockResolvedValue([]);
  vi.spyOn(client, "openWatchSocket").mockReturnValue(Object.assign(() => {}, { subscribeDir() {}, unsubscribeDir() {}, reportTransfers() {}, probe() {}, close() {} }));
  store = await import("./store.svelte");
});

afterEach(() => {
  store.teardown();
  vi.useRealTimers();
  vi.restoreAllMocks();
});

async function terminalCount(): Promise<number> {
  const { layout, allPaneTabs } = await import("./tabs.svelte");
  return Object.values(layout.nodes).flatMap((node) => node.kind === "leaf" ? allPaneTabs(node) : []).filter((tab) => tab.kind === "terminal").length;
}

test("a kept exit restores an empty pane without reviving its saved terminal or seeding a shell", async () => {
  await store.bootstrap();
  expect(await terminalCount()).toBe(0);
  expect(client.api.getSession).toHaveBeenCalledOnce();
  vi.useFakeTimers();
  store.scheduleSessionSave();
  await vi.advanceTimersByTimeAsync(750);
  expect(client.api.deleteSession).not.toHaveBeenCalled();
  expect(client.api.putSession).not.toHaveBeenCalled();
});

test("unavailable native ownership cannot seed or overwrite the saved layout", async () => {
  vi.mocked(desktop.nativeTerminalState).mockRejectedValue(new Error("owner unavailable"));
  await store.bootstrap();
  expect(await terminalCount()).toBe(0);
  expect(store.ui.status).toContain("owner unavailable");
  vi.useFakeTimers();
  store.scheduleSessionSave();
  store.flushSessionSaveOnExit();
  await vi.advanceTimersByTimeAsync(1000);
  expect(client.api.getSession).not.toHaveBeenCalled();
  expect(client.api.putSession).not.toHaveBeenCalled();
  expect(client.api.deleteSession).not.toHaveBeenCalled();
});

test("an unclaimed legacy owner restores its saved terminal", async () => {
  vi.mocked(desktop.nativeTerminalState).mockResolvedValue(null);
  await store.bootstrap();
  expect(await terminalCount()).toBe(1);
});
