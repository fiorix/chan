// Real-UA mobile launcher verification: drives App and Library through the real
// `isMobileUserAgent` / `isIOSUserAgent` predicates across Android (Pixel phone,
// Pixel Tablet, Samsung, Android WebView `; wv)`), iOS (iPhone, iPadOS desktop
// mode), and a desktop Linux touch Chromebook negative control.
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";

const uaState = vi.hoisted(() => ({
  userAgent: "",
  platform: "",
  maxTouchPoints: 0,
  hasDesktopBridge: true,
  selfManagedWindows: false,
}));

vi.mock("../state/capabilities", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../state/capabilities")>();
  return {
    ...actual,
    get hasDesktopBridge() {
      return uaState.hasDesktopBridge;
    },
    get selfManagedWindows() {
      return uaState.selfManagedWindows;
    },
    get isIOS() {
      return actual.isIOSUserAgent(uaState.userAgent, uaState.platform, uaState.maxTouchPoints);
    },
    get isMobile() {
      return actual.isMobileUserAgent(uaState.userAgent, uaState.platform, uaState.maxTouchPoints);
    },
    get isMobileAppShell() {
      return (
        uaState.hasDesktopBridge &&
        actual.isMobileUserAgent(uaState.userAgent, uaState.platform, uaState.maxTouchPoints)
      );
    },
  };
});

vi.mock("../api/backend", async () => {
  const { mockApi } = await import("../api/mock");
  return { backend: mockApi };
});

import App from "../App.svelte";
import { resetMockRemoteWorkspaces } from "../api/mock";
import * as caps from "../state/capabilities";
import { resetDeck } from "../state/deck.svelte";
import { library, loadLibrary, stopWatching } from "../state/library.svelte";

const PIXEL_PHONE_UA =
  "Mozilla/5.0 (Linux; Android 15; Pixel 9) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.6778.200 Mobile Safari/537.36";
const PIXEL_TABLET_UA =
  "Mozilla/5.0 (Linux; Android 15; Pixel Tablet) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.6778.200 Safari/537.36";
const SAMSUNG_UA =
  "Mozilla/5.0 (Linux; Android 14; SM-S928B) AppleWebKit/537.36 (KHTML, like Gecko) SamsungBrowser/25.0 Chrome/121.0.0.0 Mobile Safari/537.36";
const ANDROID_WEBVIEW_UA =
  "Mozilla/5.0 (Linux; Android 15; Pixel 8 Build/AP3A.241005.015; wv) AppleWebKit/537.36 (KHTML, like Gecko) Version/4.0 Chrome/131.0.6778.200 Mobile Safari/537.36";
const IPHONE_UA =
  "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Mobile/15E148";
const IPAD_DESKTOP_UA =
  "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Safari/605.1.15";
const CHROMEBOOK_TOUCH_UA =
  "Mozilla/5.0 (X11; CrOS x86_64 14541.0.0) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

let target: HTMLElement | null = null;
let mountedApp: Record<string, unknown> | null = null;

function setProfile(
  userAgent: string,
  platform: string,
  maxTouchPoints: number,
  surface: "desktop" | "devserver" = "desktop",
): void {
  uaState.userAgent = userAgent;
  uaState.platform = platform;
  uaState.maxTouchPoints = maxTouchPoints;
  uaState.hasDesktopBridge = surface === "desktop";
  uaState.selfManagedWindows = surface === "devserver";
}

beforeEach(async () => {
  resetDeck();
  library.error = null;
  resetMockRemoteWorkspaces();
  await loadLibrary();
});

afterEach(() => {
  if (mountedApp) unmount(mountedApp);
  stopWatching();
  target?.remove();
  target = null;
  mountedApp = null;
  vi.restoreAllMocks();
});

describe("Library and App real-UA mobile capability parity", () => {
  it.each([
    ["Android WebView (; wv)", ANDROID_WEBVIEW_UA, "Linux armv81", 5, false],
    ["Pixel phone", PIXEL_PHONE_UA, "Linux armv81", 5, false],
    ["Pixel Tablet", PIXEL_TABLET_UA, "Linux aarch64", 5, false],
    ["Samsung", SAMSUNG_UA, "Linux armv81", 5, false],
    ["iPhone", IPHONE_UA, "iPhone", 5, true],
    ["iPadOS desktop mode", IPAD_DESKTOP_UA, "MacIntel", 5, true],
  ] as const)(
    "omits This machine, local controls, and desktop KeyBar on %s",
    (_label, userAgent, platform, maxTouchPoints, expectIOS) => {
      setProfile(userAgent, platform, maxTouchPoints);
      expect(caps.isMobile).toBe(true);
      expect(caps.isIOS).toBe(expectIOS);

      target = document.createElement("div");
      document.body.appendChild(target);
      mountedApp = mount(App, { target, props: { animatedBackground: false } });
      flushSync();

      expect(target.querySelector(".launcher-surface.deck")).not.toBeNull();
      expect(target.querySelector(".key-bar")).toBeNull();
      expect(target.querySelector('.slot[data-key="local"]')).toBeNull();
      expect(target.querySelector('button[aria-label="New local terminal"]')).toBeNull();
      expect(target.querySelector('button[aria-label="New local workspace"]')).toBeNull();
      expect(target.querySelector('button[aria-label="New terminal on prod"]')).not.toBeNull();
    },
  );

  it("keeps This machine, local controls, and KeyBar on a desktop Linux touch Chromebook", () => {
    setProfile(CHROMEBOOK_TOUCH_UA, "Linux x86_64", 10);
    expect(caps.isMobile).toBe(false);
    expect(caps.isIOS).toBe(false);

    target = document.createElement("div");
    document.body.appendChild(target);
    mountedApp = mount(App, { target, props: { animatedBackground: false } });
    flushSync();

    expect(target.querySelector(".key-bar")).not.toBeNull();
    expect(target.querySelector('.slot[data-key="local"]')).not.toBeNull();
    expect(target.querySelector('button[aria-label="New local terminal"]')).not.toBeNull();
    expect(target.querySelector('button[aria-label="New local workspace"]')).not.toBeNull();
  });

  it.each([
    ["Android Chrome", PIXEL_PHONE_UA, "Linux armv81", 5],
    ["iPhone Safari", IPHONE_UA, "iPhone", 5],
  ] as const)(
    "keeps This machine and local devserver controls when %s opens the devserver surface",
    (_label, userAgent, platform, maxTouchPoints) => {
      setProfile(userAgent, platform, maxTouchPoints, "devserver");
      expect(caps.isMobile).toBe(true);
      expect(caps.hasDesktopBridge).toBe(false);

      target = document.createElement("div");
      document.body.appendChild(target);
      mountedApp = mount(App, { target, props: { animatedBackground: false } });
      flushSync();

      expect(target.textContent).toContain("This machine");
      expect(target.querySelector('button[aria-label="New local terminal"]')).not.toBeNull();
      expect(target.querySelector('button[aria-label="New local workspace"]')).not.toBeNull();
      expect(target.querySelector('button[aria-label="New window of notes"]')).not.toBeNull();
    },
  );
});
