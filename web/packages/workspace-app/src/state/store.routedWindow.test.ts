// @vitest-environment jsdom
//
// A window minted BY a routed `cs open` carries `seed=0` in its URL and must
// not seed itself with a default terminal: the tab it is about to be handed
// IS its content. Everything else, `cs window new` included, keeps seeding
// one, because that is what those mean. Delivery of the routed tab is
// take-once and unacknowledged (`ws.rs` removes every parked frame before
// sending any), so the window falls back to a terminal if nothing arrives.
// A browser surface mints such windows itself, as tabs, and marks them the
// same way.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import type { GlobalConfig } from "../api/types";
import { ApiError } from "../api/errors";
import { preferences, serveMeta } from "../__tests__/standalone";

const apiConfig = vi.fn<() => Promise<GlobalConfig>>();

vi.mock("../api/client", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../api/client")>();
  return {
    ...actual,
    api: {
      config: () => apiConfig(),
      workspace: () => Promise.reject(new ApiError(404, "not found")),
      getSession: () => Promise.resolve(null),
      putSession: () => Promise.resolve(),
    },
    openWatchSocket: () => () => {},
  };
});

let store: typeof import("./store.svelte");
let tabs: typeof import("./tabs.svelte");

/// Boot a standalone terminal window served at `query`.
async function boot(query: string): Promise<void> {
  window.history.replaceState({}, "", `/?${query}`);
  serveMeta("chan-files", false);
  serveMeta("chan-drafts", false);
  store = await import("./store.svelte");
  tabs = await import("./tabs.svelte");
  await store.bootstrap();
}

function openKinds(): string[] {
  const kinds: string[] = [];
  for (const node of Object.values(tabs.layout.nodes)) {
    if (node.kind !== "leaf") continue;
    for (const tab of tabs.allPaneTabs(node)) kinds.push(tab.kind);
  }
  return kinds;
}

beforeEach(() => {
  vi.resetModules();
  apiConfig.mockResolvedValue({ revision: 1, preferences: preferences(), workspaces: [] });
  sessionStorage.clear();
  localStorage.clear();
});

afterEach(() => {
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe("a window a routed open minted", () => {
  test("boots with no tab, waiting for the one it was minted for", async () => {
    await boot("kind=terminal&w=w-routed&seed=0");

    expect(openKinds()).toEqual([]);
  });

  test("any other standalone window boots on a terminal", async () => {
    await boot("kind=terminal&w=w-plain");

    expect(openKinds()).toEqual(["terminal"]);
  });

  test("falls back to a terminal when nothing arrives within ten seconds", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    await boot("kind=terminal&w=w-routed&seed=0");

    await vi.advanceTimersByTimeAsync(9_999);
    expect(openKinds()).toEqual([]);
    await vi.advanceTimersByTimeAsync(1);
    expect(openKinds()).toEqual(["terminal"]);
  });

  test("adds nothing once its tab has arrived", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    await boot("kind=terminal&w=w-routed&seed=0");
    tabs.openTerminalInActivePane({});

    await vi.advanceTimersByTimeAsync(10_000);
    expect(openKinds()).toEqual(["terminal"]);
  });
});

describe("a window its opener tagged", () => {
  test("keeps the tag in its URL through boot, so a reload presents it again", async () => {
    await boot("kind=terminal&w=w-tagged&fresh=1&h=tag_1");
    store.persistStateToHash();

    const url = new URL(window.location.href);
    // The store's two rewrites ran: the fresh marker is consumed and the
    // layout is in the hash.
    expect(url.searchParams.has("fresh")).toBe(false);
    expect(url.hash).not.toBe("");
    expect(url.searchParams.get("h")).toBe("tag_1");
    expect(url.searchParams.get("w")).toBe("w-tagged");
  });
});

describe("a browser offered a routed window", () => {
  test("a blocked background open leaves a persistent notice naming its window", async () => {
    await boot("kind=terminal&w=w-source");
    const open = vi.spyOn(window, "open").mockReturnValue(null);
    store.onWatchEvent({
      type: "window_command", window_id: "w-source", command: "open_window",
      focus: false, window: "w-routed", prefix: "/lib/x", token: "secret", path: "notes/a.md",
    });

    await vi.waitFor(() => expect(store.ui.status).toContain("w-routed"));
    expect(store.ui.statusKind).toBe("persistent");
    expect(open).toHaveBeenCalledTimes(1);
  });

  test("opens it as a tab marked seed=0", async () => {
    await boot("kind=terminal&w=w-source");
    const open = vi.spyOn(window, "open").mockReturnValue({} as Window);
    store.onWatchEvent({
      type: "window_command",
      window_id: "w-source",
      command: "open_window",
      window: "w-routed",
      prefix: "/lib/x",
      token: "secret",
      path: "notes/a.md",
    });

    // The store opens the tab before it first yields, so nothing is waited for.
    expect(open).toHaveBeenCalledTimes(1);
    const [target, name] = open.mock.calls[0]!;
    const url = new URL(String(target));
    expect(name).toBe("w-routed");
    expect(url.pathname).toBe("/lib/x/");
    expect(url.searchParams.get("w")).toBe("w-routed");
    expect(url.searchParams.get("kind")).toBe("terminal");
    expect(url.searchParams.get("seed")).toBe("0");
  });

  test.each([
    ["tagged", "kind=terminal&w=w-source&h=parent-holder", "parent-holder"],
    ["reloaded direct", "kind=terminal&w=w-source", "persisted-holder"],
  ])("opens a routed child with its %s opener's client holder", async (_kind, query, holder) => {
    if (!query.includes("&h=")) sessionStorage.setItem("chan-client-holder", holder);
    await boot(query);
    const { clientHolder } = await import("../api/clientSession");
    expect(clientHolder()).toBe(holder);
    const open = vi.spyOn(window, "open").mockReturnValue({} as Window);
    store.onWatchEvent({
      type: "window_command",
      window_id: "w-source",
      command: "open_window",
      window: "w-routed",
      prefix: "/lib/x",
      token: "secret",
      path: "notes/a.md",
    });

    // The store opens the tab before it first yields, so nothing is waited for.
    expect(open).toHaveBeenCalledTimes(1);
    const url = new URL(String(open.mock.calls[0]![0]));
    expect(url.searchParams.getAll("h")).toEqual([holder]);
  });

  test("a routed child opens its own child with the same client holder", async () => {
    await boot("kind=terminal&w=w-source&h=parent-holder");
    const open = vi.spyOn(window, "open").mockReturnValue({} as Window);
    store.onWatchEvent({
      type: "window_command", window_id: "w-source", command: "open_window",
      window: "w-child", prefix: "/lib/x", token: "secret", path: "notes/a.md",
    });
    const child = new URL(String(open.mock.calls[0]![0]));

    vi.resetModules();
    await boot(`${child.searchParams.toString()}`);
    open.mockClear();
    store.onWatchEvent({
      type: "window_command", window_id: "w-child", command: "open_window",
      window: "w-grandchild", prefix: "/lib/x", token: "secret", path: "notes/b.md",
    });
    expect(open).toHaveBeenCalledTimes(1);
    const grandchild = new URL(String(open.mock.calls[0]![0]));
    expect(grandchild.searchParams.getAll("h")).toEqual(["parent-holder"]);
  });
});
