// Real-UA GatewayForm mobile parity: verifies boot-time `capabilities.isMobile`
// hides the desktop wg-quick file path input on Android WebView/browser UAs and
// keeps it visible on a desktop Linux touch Chromebook negative control.
import { afterEach, describe, expect, it, vi } from "vitest";
import type { GatewayEntry } from "../api/library";

const ANDROID_WEBVIEW_UA =
  "Mozilla/5.0 (Linux; Android 15; Pixel 8 Build/AP3A.241005.015; wv) AppleWebKit/537.36 (KHTML, like Gecko) Version/4.0 Chrome/131.0.6778.200 Mobile Safari/537.36";
const PIXEL_TABLET_UA =
  "Mozilla/5.0 (Linux; Android 15; Pixel Tablet) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.6778.200 Safari/537.36";
const CHROMEBOOK_TOUCH_UA =
  "Mozilla/5.0 (X11; CrOS x86_64 14541.0.0) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

const originalUa = Object.getOwnPropertyDescriptor(Navigator.prototype, "userAgent");
const originalPlatform = Object.getOwnPropertyDescriptor(Navigator.prototype, "platform");
const originalTouch = Object.getOwnPropertyDescriptor(Navigator.prototype, "maxTouchPoints");

let target: HTMLElement | null = null;
let mountedApp: Record<string, unknown> | null = null;
let unmountFn: ((app: Record<string, unknown>) => void) | null = null;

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

function sampleGateway(): GatewayEntry {
  return {
    id: "gw-android-1",
    url: "https://gw.chan.app",
    label: "prod",
    enabled: true,
    status: "disconnected",
    pending_signin: false,
    devserver_count: 0,
    last_error: null,
    wireguard: null,
  };
}

afterEach(() => {
  if (mountedApp && unmountFn) unmountFn(mountedApp);
  target?.remove();
  target = null;
  mountedApp = null;
  unmountFn = null;
  vi.resetModules();
  vi.restoreAllMocks();
  if (originalUa) Object.defineProperty(Navigator.prototype, "userAgent", originalUa);
  if (originalPlatform) Object.defineProperty(Navigator.prototype, "platform", originalPlatform);
  if (originalTouch) Object.defineProperty(Navigator.prototype, "maxTouchPoints", originalTouch);
});

describe("GatewayForm real-UA mobile parity", () => {
  it.each([
    ["Android WebView (; wv)", ANDROID_WEBVIEW_UA, "Linux armv81", 5],
    ["Pixel Tablet", PIXEL_TABLET_UA, "Linux aarch64", 5],
  ] as const)(
    "hides the desktop WireGuard file input and uses device copy on %s",
    async (_label, userAgent, platform, maxTouchPoints) => {
      vi.resetModules();
      setNavigatorProfile({ userAgent, platform, maxTouchPoints });
      vi.doMock("../api/backend", async () => {
        const { mockApi } = await import("../api/mock");
        return { backend: mockApi };
      });

      const { flushSync, mount, unmount } = await import("svelte");
      unmountFn = unmount;
      const { default: GatewayForm } = await import("./GatewayForm.svelte");

      target = document.createElement("div");
      document.body.appendChild(target);
      mountedApp = mount(GatewayForm, { target, props: { editing: null, onsaved: vi.fn() } });
      flushSync();

      expect(target.querySelector('input[placeholder="~/.config/chan/gateway.conf"]')).toBeNull();
      expect(target.textContent).not.toContain("WireGuard file");
      expect(target.textContent).toContain("The device keeps the private key");

      unmount(mountedApp);
      mountedApp = mount(GatewayForm, {
        target,
        props: { editing: sampleGateway(), onsaved: vi.fn() },
      });
      flushSync();

      expect(target.querySelector('input[placeholder="~/.config/chan/gateway.conf"]')).toBeNull();
      expect(target.querySelector(".intro")?.textContent).not.toContain("WireGuard file");
    },
  );

  it("keeps the desktop WireGuard file input on a desktop Linux touch Chromebook", async () => {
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

    const { flushSync, mount, unmount } = await import("svelte");
    unmountFn = unmount;
    const { default: GatewayForm } = await import("./GatewayForm.svelte");

    target = document.createElement("div");
    document.body.appendChild(target);
    mountedApp = mount(GatewayForm, { target, props: { editing: null, onsaved: vi.fn() } });
    flushSync();

    expect(target.querySelector('input[placeholder="~/.config/chan/gateway.conf"]')).not.toBeNull();
    expect(target.textContent).toContain("WireGuard file");
    expect(target.textContent).toContain("The desktop keeps the private key");
  });
});
