// @vitest-environment jsdom
//
// The phone apps' Tunnels rows in the pane menu: read when the menu opens,
// one row per tunnel the app holds for this page's devserver, and a row
// opens its tunnel in the native view. Nothing shows with no tunnel.

import { flushSync, mount, tick, unmount } from "svelte";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

vi.mock("../api/desktop", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../api/desktop")>()),
  listPhoneTunnels: vi.fn(async () => []),
  openPhoneTunnel: vi.fn(async () => {}),
}));

import { listPhoneTunnels, openPhoneTunnel } from "../api/desktop";
import { ui } from "../state/store.svelte";
import TunnelMenuRows from "./TunnelMenuRows.svelte";

const TUNNELS = [
  { id: "tun-1", url: "http://127.0.0.1:8080/", devserverPort: 3000 },
  { id: "tun-2", url: "http://127.0.0.1:5173/", devserverPort: 5173 },
];

let view: Record<string, unknown> | null = null;
let target: HTMLElement;
let props: { open: boolean; onPicked: () => void };
const picked = vi.fn();

async function settle(): Promise<void> {
  for (let i = 0; i < 4; i += 1) await tick();
}

function mountRows(open: boolean): void {
  const state = $state({ open, onPicked: picked });
  props = state;
  view = mount(TunnelMenuRows, { target, props });
  flushSync();
}

beforeEach(() => {
  target = document.createElement("ul");
  document.body.append(target);
  vi.mocked(listPhoneTunnels).mockReset();
  vi.mocked(openPhoneTunnel).mockReset();
  picked.mockReset();
});

afterEach(() => {
  if (view) unmount(view);
  view = null;
  document.body.innerHTML = "";
  ui.status = "";
});

describe("TunnelMenuRows", () => {
  test("lists the page's tunnels when the menu opens", async () => {
    vi.mocked(listPhoneTunnels).mockResolvedValue(TUNNELS);
    mountRows(false);
    await settle();
    expect(listPhoneTunnels).not.toHaveBeenCalled();
    expect(target.querySelector("li")).toBeNull();

    props.open = true;
    flushSync();
    await settle();
    expect(listPhoneTunnels).toHaveBeenCalledTimes(1);
    expect(target.querySelector(".menu-label")?.textContent?.trim()).toBe("Tunnels");
    expect([...target.querySelectorAll("button")].map((b) => b.textContent?.trim())).toEqual([
      "127.0.0.1:8080 → devserver :3000",
      "127.0.0.1:5173 → devserver :5173",
    ]);
  });

  test("reads the list again each time the menu opens", async () => {
    vi.mocked(listPhoneTunnels).mockResolvedValueOnce(TUNNELS).mockResolvedValueOnce([]);
    mountRows(true);
    await settle();
    expect(target.querySelectorAll("button")).toHaveLength(2);
    props.open = false;
    flushSync();
    expect(target.querySelector("li"), "a closed menu keeps no rows").toBeNull();
    props.open = true;
    flushSync();
    await settle();
    expect(listPhoneTunnels).toHaveBeenCalledTimes(2);
    expect(target.querySelector("li"), "no tunnel, no rows").toBeNull();
  });

  test("a row closes the menu and opens its tunnel in the native view", async () => {
    vi.mocked(listPhoneTunnels).mockResolvedValue(TUNNELS);
    mountRows(true);
    await settle();
    target.querySelectorAll("button")[1].click();
    await settle();
    expect(picked).toHaveBeenCalledTimes(1);
    expect(openPhoneTunnel).toHaveBeenCalledWith("tun-2");
  });

  test("a view the app refuses says why on the status line", async () => {
    vi.mocked(listPhoneTunnels).mockResolvedValue(TUNNELS);
    vi.mocked(openPhoneTunnel).mockRejectedValue(new Error("that tunnel is not open"));
    mountRows(true);
    await settle();
    target.querySelectorAll("button")[0].click();
    await settle();
    expect(ui.status).toBe("tunnel view failed: that tunnel is not open");
  });

  test("a list the host refuses shows nothing", async () => {
    vi.mocked(listPhoneTunnels).mockRejectedValue(new Error("not allowed"));
    mountRows(true);
    await settle();
    expect(target.querySelector("li")).toBeNull();
  });
});
