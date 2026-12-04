// The launcher's start: on an engine with what workspace pages need it mounts
// the launcher, and on an older one only the screen that says so.

import { afterEach, describe, expect, test, vi } from "vitest";
import { unmount } from "svelte";
import { startLauncher } from "./start";
import { stopWatching } from "./state/library.svelte";

vi.mock("./api/backend", async () => {
  const { mockApi } = await import("./api/mock");
  return { backend: mockApi };
});

let app: Record<string, unknown> | null = null;

afterEach(() => {
  if (app) unmount(app);
  app = null;
  stopWatching();
  vi.unstubAllGlobals();
  document.body.innerHTML = "";
  document.documentElement.removeAttribute("data-theme");
});

function start(supported: boolean): HTMLElement {
  const target = document.createElement("div");
  document.body.append(target);
  app = startLauncher(target, { supported, version: "Chromium 102", update: "android-webview" });
  return target;
}

describe("startLauncher", () => {
  test("mounts the launcher on a supported engine", () => {
    const target = start(true);
    expect(target.querySelector(".launcher-surface")).not.toBeNull();
    expect(target.querySelector("[data-unsupported-engine]")).toBeNull();
  });

  test("mounts only the screen on an older engine, in the launcher's theme", () => {
    const target = start(false);
    expect(target.querySelector("[data-unsupported-engine]")).not.toBeNull();
    expect(target.querySelector(".launcher-surface")).toBeNull();
    expect(document.documentElement.getAttribute("data-theme")).not.toBeNull();
  });

  test("reads this page's engine when given no reading", () => {
    const target = document.createElement("div");
    document.body.append(target);
    app = startLauncher(target);
    expect(target.querySelector(".launcher-surface")).not.toBeNull();
    unmount(app);
    vi.stubGlobal("AbortSignal", class {});
    app = startLauncher(target);
    expect(target.querySelector("[data-unsupported-engine]")).not.toBeNull();
  });
});
