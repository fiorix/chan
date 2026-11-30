import { afterEach, describe, it, expect, vi } from "vitest";
import { capabilitiesFor, isIOSUserAgent, isMobileUserAgent, parseSurface } from "./capabilities";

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
const IPAD_UA =
  "Mozilla/5.0 (iPad; CPU OS 17_4 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.4 Mobile/15E148 Safari/604.1";
const MAC_UA =
  "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Safari/605.1.15";
const CHROMEBOOK_TOUCH_UA =
  "Mozilla/5.0 (X11; CrOS x86_64 14541.0.0) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const LINUX_DESKTOP_UA =
  "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const WINDOWS_TOUCH_UA =
  "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

const originalUa = Object.getOwnPropertyDescriptor(Navigator.prototype, "userAgent");
const originalPlatform = Object.getOwnPropertyDescriptor(Navigator.prototype, "platform");
const originalTouch = Object.getOwnPropertyDescriptor(Navigator.prototype, "maxTouchPoints");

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

function setSurfaceMeta(content: string | null): void {
  document.head.querySelectorAll('meta[name="chan-launcher-surface"]').forEach((el) => el.remove());
  if (content !== null) {
    const meta = document.createElement("meta");
    meta.name = "chan-launcher-surface";
    meta.content = content;
    document.head.appendChild(meta);
  }
}

afterEach(() => {
  vi.resetModules();
  setSurfaceMeta(null);
  if (originalUa) Object.defineProperty(Navigator.prototype, "userAgent", originalUa);
  if (originalPlatform) Object.defineProperty(Navigator.prototype, "platform", originalPlatform);
  if (originalTouch) Object.defineProperty(Navigator.prototype, "maxTouchPoints", originalTouch);
});

describe("capabilitiesFor", () => {
  it("desktop can mutate and has a bridge, not self-managed", () => {
    expect(capabilitiesFor("desktop")).toEqual({
      canMutateRegistry: true,
      hasDesktopBridge: true,
      selfManagedWindows: false,
    });
  });

  it("devserver can mutate and self-manages, no bridge", () => {
    expect(capabilitiesFor("devserver")).toEqual({
      canMutateRegistry: true,
      hasDesktopBridge: false,
      selfManagedWindows: true,
    });
  });

  it("readonly has no capability", () => {
    expect(capabilitiesFor("readonly")).toEqual({
      canMutateRegistry: false,
      hasDesktopBridge: false,
      selfManagedWindows: false,
    });
  });
});

describe("parseSurface", () => {
  it("takes the descriptor value when valid", () => {
    expect(parseSurface("desktop")).toBe("desktop");
    expect(parseSurface("devserver")).toBe("devserver");
    expect(parseSurface("readonly")).toBe("readonly");
  });

  it("defaults to desktop with no descriptor", () => {
    expect(parseSurface(null)).toBe("desktop");
  });

  it("defaults an unrecognized descriptor value to desktop", () => {
    expect(parseSurface("bogus")).toBe("desktop");
  });
});

describe("isMobileUserAgent and isIOSUserAgent", () => {
  it.each([
    ["Pixel phone", PIXEL_PHONE_UA, "Linux armv81", 5],
    ["Pixel Tablet", PIXEL_TABLET_UA, "Linux aarch64", 5],
    ["Samsung mobile", SAMSUNG_UA, "Linux armv81", 5],
    ["Android WebView (; wv)", ANDROID_WEBVIEW_UA, "Linux armv81", 5],
  ] as const)("recognizes %s as mobile and not iOS", (_name, ua, platform, touch) => {
    expect(isMobileUserAgent(ua, platform, touch)).toBe(true);
    expect(isIOSUserAgent(ua, platform, touch)).toBe(false);
  });

  it.each([
    ["iPhone", IPHONE_UA, "iPhone", 5],
    ["iPad", IPAD_UA, "iPad", 5],
    ["iPadOS desktop mode", MAC_UA, "MacIntel", 5],
  ] as const)("recognizes %s as both iOS and mobile", (_name, ua, platform, touch) => {
    expect(isIOSUserAgent(ua, platform, touch)).toBe(true);
    expect(isMobileUserAgent(ua, platform, touch)).toBe(true);
  });

  it.each([
    ["desktop Linux touch Chromebook", CHROMEBOOK_TOUCH_UA, "Linux x86_64", 10],
    ["desktop Linux touch browser", LINUX_DESKTOP_UA, "Linux x86_64", 5],
    ["desktop macOS (0 touch)", MAC_UA, "MacIntel", 0],
    ["desktop macOS (1 touch)", MAC_UA, "MacIntel", 1],
    ["desktop Windows touch", WINDOWS_TOUCH_UA, "Win32", 10],
    ["null UA", null, "", 0],
    ["undefined UA", undefined, "", 0],
  ] as const)("keeps %s false for mobile and iOS", (_name, ua, platform, touch) => {
    expect(isMobileUserAgent(ua, platform, touch)).toBe(false);
    expect(isIOSUserAgent(ua, platform, touch)).toBe(false);
  });

  it("evaluates boot-time isMobile, isIOS, and isMobileAppShell from navigator and surface", async () => {
    vi.resetModules();
    setSurfaceMeta("desktop");
    setNavigatorProfile({ userAgent: ANDROID_WEBVIEW_UA, platform: "Linux armv81", maxTouchPoints: 5 });
    const androidShell = await import("./capabilities");
    expect(androidShell.isMobile).toBe(true);
    expect(androidShell.isIOS).toBe(false);
    expect(androidShell.isMobileAppShell).toBe(true);

    vi.resetModules();
    setSurfaceMeta("devserver");
    setNavigatorProfile({ userAgent: PIXEL_PHONE_UA, platform: "Linux armv81", maxTouchPoints: 5 });
    const androidBrowser = await import("./capabilities");
    expect(androidBrowser.isMobile).toBe(true);
    expect(androidBrowser.hasDesktopBridge).toBe(false);
    expect(androidBrowser.isMobileAppShell).toBe(false);

    vi.resetModules();
    setSurfaceMeta("devserver");
    setNavigatorProfile({ userAgent: IPHONE_UA, platform: "iPhone", maxTouchPoints: 5 });
    const iphoneBrowser = await import("./capabilities");
    expect(iphoneBrowser.isMobile).toBe(true);
    expect(iphoneBrowser.isIOS).toBe(true);
    expect(iphoneBrowser.isMobileAppShell).toBe(false);

    vi.resetModules();
    setSurfaceMeta("desktop");
    setNavigatorProfile({ userAgent: CHROMEBOOK_TOUCH_UA, platform: "Linux x86_64", maxTouchPoints: 10 });
    const chromebookCaps = await import("./capabilities");
    expect(chromebookCaps.isMobile).toBe(false);
    expect(chromebookCaps.isIOS).toBe(false);
    expect(chromebookCaps.isMobileAppShell).toBe(false);
  });
});
