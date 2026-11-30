// Real-UA mobile launcher verification: exercises boot-time `capabilities.isMobile`
// without module mocks across Android (Pixel phone, Pixel Tablet, Samsung, WebView),
// iOS (iPhone, iPad), and a desktop Linux touch Chromebook negative control.
import { afterEach, describe, expect, it, vi } from "vitest";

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

const originalUa = Object.getOwnPropertyDescriptor(Navigator.prototype, "userAgent");
const originalPlatform = Object.getOwnPropertyDescriptor(Navigator.prototype, "platform");
const originalTouch = Object.getOwnPropertyDescriptor(Navigator.prototype, "maxTouchPoints");

let target: HTMLElement | null = null;
let mountedApp: Record<string, unknown> | null = null;
let unmountFn: ((app: Record<string, unknown>) => void) | null = null;
let stopWatchingFn: (() => void) | null = null;

function setNavigatorProfile(profile: {
  userAgent: string;
  platform: string;
  maxTouchPoints: number;
}): void {
  Object.defineProperty(Navigator.prototype, "userAgent", {
    configurable: true,
    get: () => profile.userAgent,
  });
  Object.defineProperty(Navigator.prototype, "platform", {
    configurable: true,
    get: () => profile.platform,
  });
  Object.defineProperty(Navigator.prototype, "maxTouchPoints", {
    configurable: true,
    get: () => profile.maxTouchPoints,
  });
}

afterEach(() => {
  if (mountedApp && unmountFn) unmountFn(mountedApp);
  stopWatchingFn?.();
  target?.remove();
  target = null;
  mountedApp = null;
  unmountFn = null;
  stopWatchingFn = null;
  vi.resetModules();
  vi.restoreAllMocks();
  if (originalUa) Object.defineProperty(Navigator.prototype, "userAgent", originalUa);
  if (originalPlatform) Object.defineProperty(Navigator.prototype, "platform", originalPlatform);
  if (originalTouch) Object.defineProperty(Navigator.prototype, "maxTouchPoints", originalTouch);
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
    async (_label, userAgent, platform, maxTouchPoints, expectIOS) => {
      vi.resetModules();
      setNavigatorProfile({ userAgent, platform, maxTouchPoints });
      vi.doMock("../api/backend", async () => {
        const { mockApi } = await import("../api/mock");
        return { backend: mockApi };
      });

      const caps = await import("../state/capabilities");
      expect(caps.isMobile).toBe(true);
      expect(caps.isIOS).toBe(expectIOS);

      const { flushSync, mount, unmount } = await import("svelte");
      unmountFn = unmount;
      const { resetDeck } = await import("../state/deck.svelte");
      const { loadLibrary, stopWatching } = await import("../state/library.svelte");
      stopWatchingFn = stopWatching;
      const { resetMockRemoteWorkspaces } = await import("../api/mock");
      resetDeck();
      resetMockRemoteWorkspaces();
      await loadLibrary();

      const { default: App } = await import("../App.svelte");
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

  it("keeps This machine, local controls, and KeyBar on a desktop Linux touch Chromebook", async () => {
    vi.resetModules();
    setNavigatorProfile({
      userAgent: CHROMEBOOK_TOUCH_UA,
      platform: "Linux x86_64",
      maxTouchPoints: 10,
    });
    vi.doMock("../api/backend", async () => {
      const { mockApi } = await import("../api/mock");
      return { backend: mockApi };
    });

    const caps = await import("../state/capabilities");
    expect(caps.isMobile).toBe(false);
    expect(caps.isIOS).toBe(false);

    const { flushSync, mount, unmount } = await import("svelte");
    unmountFn = unmount;
    const { resetDeck } = await import("../state/deck.svelte");
    const { loadLibrary, stopWatching } = await import("../state/library.svelte");
    stopWatchingFn = stopWatching;
    const { resetMockRemoteWorkspaces } = await import("../api/mock");
    resetDeck();
    resetMockRemoteWorkspaces();
    await loadLibrary();

    const { default: App } = await import("../App.svelte");
    target = document.createElement("div");
    document.body.appendChild(target);
    mountedApp = mount(App, { target, props: { animatedBackground: false } });
    flushSync();

    expect(target.querySelector(".key-bar")).not.toBeNull();
    expect(target.querySelector('.slot[data-key="local"]')).not.toBeNull();
    expect(target.querySelector('button[aria-label="New local terminal"]')).not.toBeNull();
    expect(target.querySelector('button[aria-label="New local workspace"]')).not.toBeNull();
  });
});
