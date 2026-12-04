// The screen the launcher shows on an engine older than Chan's floor: what
// Chan needs, what the engine is when the user agent says, and what to
// update, for Android's WebView, iOS and a browser.

import { afterEach, describe, expect, test } from "vitest";
import { mount, unmount } from "svelte";
import UnsupportedEngine from "./UnsupportedEngine.svelte";
import type { EngineReading } from "../state/engineFloor";

let app: Record<string, unknown> | null = null;

afterEach(() => {
  if (app) unmount(app);
  app = null;
  document.body.innerHTML = "";
});

function screenText(engine: EngineReading): string {
  const target = document.createElement("div");
  document.body.append(target);
  app = mount(UnsupportedEngine, { target, props: { engine } });
  return target.querySelector("[data-unsupported-engine]")?.textContent?.replace(/\s+/g, " ").trim() ?? "";
}

describe("the unsupported engine screen", () => {
  test("on Android it names the WebView, the floor and how to update it", () => {
    const text = screenText({ supported: false, version: "Chromium 102", update: "android-webview" });
    expect(text).toContain("Chan needs a newer WebView");
    expect(text).toContain("Chan needs Android System WebView 116 or later. This device's WebView is Chromium 102.");
    expect(text).toContain("Update Android System WebView from Google Play (on Android 9, update Chrome)");
    expect(text).toContain("Some devices cannot update their WebView, and Chan does not run on them.");
  });

  test("on iOS it names the system, the floor and Software Update", () => {
    const text = screenText({ supported: false, version: "iOS 17.2", update: "ios" });
    expect(text).toContain("Chan needs a newer iOS");
    expect(text).toContain("Chan needs iOS 17.4 or later. This device runs iOS 17.2.");
    expect(text).toContain("Settings, General, Software Update");
  });

  test("in a browser it names the browsers' floors", () => {
    const text = screenText({ supported: false, version: "Chromium 110", update: "browser" });
    expect(text).toContain("Chan needs a newer browser");
    expect(text).toContain("Chan needs Chrome or Edge 116, Safari 17.4, Firefox 124 or later. This browser is Chromium 110.");
    expect(text).toContain("Update this browser");
  });

  test.each<[EngineReading, string, string, string]>([
    [{ supported: false, version: null, update: "macos" }, "Chan needs a newer macOS", "Chan needs macOS 14.4 or later.", "System Settings, General, Software Update"],
    [{ supported: false, version: null, update: "webkitgtk" }, "Chan needs a newer WebKitGTK", "Chan needs a newer WebKitGTK, the system WebView it runs in.", "Update this system's WebKitGTK packages"],
    [{ supported: false, version: "Chromium 110", update: "webview2" }, "Chan needs a newer WebView", "Chan needs the Microsoft Edge WebView2 Runtime 116 or later. This app's WebView is Chromium 110.", "through Windows Update"],
    [{ supported: false, version: null, update: "browser" }, "Chan needs a newer browser", "Chan needs Chrome or Edge 116, Safari 17.4, Firefox 124 or later. Update this browser", "Update this browser"],
  ])("in the desktop app or a browser %j it says what to update", (engine, heading, needs, update) => {
    const text = screenText(engine);
    expect(text).toContain(heading);
    expect(text).toContain(needs);
    expect(text).toContain(update);
    expect(text).not.toMatch(/This (Mac|system|browser) is|This Mac runs/);
  });

  test("with no version stated it says only what Chan needs", () => {
    const text = screenText({ supported: false, version: null, update: "ios" });
    expect(text).toContain("Chan needs iOS 17.4 or later.");
    expect(text).not.toContain("This device");
  });
});
