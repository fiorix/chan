// The engine floor: the launcher reads whether the engine has
// `AbortSignal.any`, which every workspace page's requests need, by probing
// the feature itself, and names the engine and what to update from the user
// agent.

import { readFileSync } from "node:fs";
import { afterEach, describe, expect, test, vi } from "vitest";
import { currentEngine, MACOS_FLOOR, readEngine, type EngineReading } from "./engineFloor";

const OLD_ANDROID_WEBVIEW =
  "Mozilla/5.0 (Linux; Android 10; K; wv) AppleWebKit/537.36 (KHTML, like Gecko) Version/4.0 Chrome/102.0.5005.125 Mobile Safari/537.36";
const ANDROID_WEBVIEW =
  "Mozilla/5.0 (Linux; Android 15; Pixel 8 Build/AP3A.241005.015; wv) AppleWebKit/537.36 (KHTML, like Gecko) Version/4.0 Chrome/131.0.6778.200 Mobile Safari/537.36";
const IPHONE_17_2 =
  "Mozilla/5.0 (iPhone; CPU iPhone OS 17_2 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Mobile/15E148";
const IPAD_APP = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko)";
const MAC_SAFARI_17_3 =
  "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.3 Safari/605.1.15";
const ANDROID_CHROME_110 =
  "Mozilla/5.0 (Linux; Android 10; K) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/110.0.0.0 Mobile Safari/537.36";
const DESKTOP_CHROME_110 =
  "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/110.0.0.0 Safari/537.36";

const MAC_APP = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko)";
const LINUX_APP = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.0 Safari/605.1.15";
const WINDOWS_APP =
  "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/110.0.0.0 Safari/537.36 Edg/110.0.1587.57";

const HAS_ANY = { any: () => new AbortController().signal };
const NO_ANY = {};

describe("readEngine", () => {
  test.each<[string, string, string, number, unknown, EngineReading]>([
    ["an old Android WebView", OLD_ANDROID_WEBVIEW, "Linux armv8l", 5, NO_ANY, { supported: false, version: "Chromium 102", update: "android-webview" }],
    ["a current Android WebView", ANDROID_WEBVIEW, "Linux armv8l", 5, HAS_ANY, { supported: true, version: "Chromium 131", update: "android-webview" }],
    ["Chrome on an Android phone, a browser and not the WebView", ANDROID_CHROME_110, "Linux armv8l", 5, NO_ANY, { supported: false, version: "Chromium 110", update: "browser" }],
    ["an iPhone on iOS 17.2", IPHONE_17_2, "iPhone", 5, NO_ANY, { supported: false, version: "iOS 17.2", update: "ios" }],
    ["the iPad app, whose user agent names no version", IPAD_APP, "MacIntel", 5, NO_ANY, { supported: false, version: null, update: "ios" }],
    ["Safari 17.3 on a Mac", MAC_SAFARI_17_3, "MacIntel", 0, NO_ANY, { supported: false, version: "Safari 17.3", update: "browser" }],
    ["Chrome 110 on a desktop", DESKTOP_CHROME_110, "Linux x86_64", 0, NO_ANY, { supported: false, version: "Chromium 110", update: "browser" }],
  ])("reads %s", (_name, ua, platform, touch, abortSignal, expected) => {
    expect(readEngine(ua, platform, touch, abortSignal)).toEqual(expected);
  });

  test.each<[string, string, string, number, EngineReading]>([
    ["the desktop app on a Mac", MAC_APP, "MacIntel", 0, { supported: false, version: null, update: "macos" }],
    ["the desktop app on Linux", LINUX_APP, "Linux x86_64", 0, { supported: false, version: null, update: "webkitgtk" }],
    ["the desktop app on Windows", WINDOWS_APP, "Win32", 0, { supported: false, version: "Chromium 110", update: "webview2" }],
    ["the iPad app, which also runs the Tauri runtime", IPAD_APP, "MacIntel", 5, { supported: false, version: null, update: "ios" }],
    ["the Android app", OLD_ANDROID_WEBVIEW, "Linux armv8l", 5, { supported: false, version: "Chromium 102", update: "android-webview" }],
  ])("reads %s from its own runtime", (_name, ua, platform, touch, expected) => {
    expect(readEngine(ua, platform, touch, NO_ANY, true)).toEqual(expected);
  });

  test("the probe decides, not the version the user agent states", () => {
    expect(readEngine(ANDROID_WEBVIEW, "Linux armv8l", 5, NO_ANY).supported).toBe(false);
    expect(readEngine(OLD_ANDROID_WEBVIEW, "Linux armv8l", 5, HAS_ANY).supported).toBe(true);
    expect(readEngine(ANDROID_WEBVIEW, "Linux armv8l", 5, undefined).supported).toBe(false);
  });
});

describe("currentEngine", () => {
  afterEach(() => {
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  test("probes this page's own AbortSignal", () => {
    expect(typeof AbortSignal.any).toBe("function");
    expect(currentEngine().supported).toBe(true);
    vi.stubGlobal("AbortSignal", class {});
    expect(currentEngine().supported).toBe(false);
  });

  test("reads the app's own runtime from Tauri's injected globals", () => {
    vi.spyOn(navigator, "userAgent", "get").mockReturnValue(MAC_APP);
    expect(currentEngine().update).toBe("browser");
    vi.stubGlobal("__TAURI_INTERNALS__", {});
    expect(currentEngine().update).toBe("macos");
  });
});

test("the macOS floor is the desktop app's declared minimum", () => {
  // Read from disk relative to the vitest cwd (packages/launcher).
  const conf = JSON.parse(readFileSync("../../../desktop/src-tauri/tauri.conf.json", "utf8"));
  expect(conf.bundle.macOS.minimumSystemVersion).toBe(MACOS_FLOOR);
});
