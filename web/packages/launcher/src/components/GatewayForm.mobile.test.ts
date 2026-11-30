// Real-UA GatewayForm mobile parity: drives GatewayForm through the real
// `isMobileUserAgent` / `isIOSUserAgent` predicates across Android WebView and
// tablet UAs and a desktop Linux touch Chromebook negative control.
import { afterEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import type { GatewayEntry } from "../api/library";

const uaState = vi.hoisted(() => ({
  userAgent: "",
  platform: "",
  maxTouchPoints: 0,
}));

vi.mock("../state/capabilities", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../state/capabilities")>();
  return {
    ...actual,
    get isIOS() {
      return actual.isIOSUserAgent(uaState.userAgent, uaState.platform, uaState.maxTouchPoints);
    },
    get isMobile() {
      return actual.isMobileUserAgent(uaState.userAgent, uaState.platform, uaState.maxTouchPoints);
    },
  };
});

vi.mock("../api/backend", async () => {
  const { mockApi } = await import("../api/mock");
  return { backend: mockApi };
});

import GatewayForm from "./GatewayForm.svelte";

const ANDROID_WEBVIEW_UA =
  "Mozilla/5.0 (Linux; Android 15; Pixel 8 Build/AP3A.241005.015; wv) AppleWebKit/537.36 (KHTML, like Gecko) Version/4.0 Chrome/131.0.6778.200 Mobile Safari/537.36";
const PIXEL_TABLET_UA =
  "Mozilla/5.0 (Linux; Android 15; Pixel Tablet) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.6778.200 Safari/537.36";
const CHROMEBOOK_TOUCH_UA =
  "Mozilla/5.0 (X11; CrOS x86_64 14541.0.0) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

let target: HTMLElement | null = null;
let mountedApp: Record<string, unknown> | null = null;

function setProfile(userAgent: string, platform: string, maxTouchPoints: number): void {
  uaState.userAgent = userAgent;
  uaState.platform = platform;
  uaState.maxTouchPoints = maxTouchPoints;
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
  if (mountedApp) unmount(mountedApp);
  target?.remove();
  target = null;
  mountedApp = null;
  vi.restoreAllMocks();
});

describe("GatewayForm real-UA mobile parity", () => {
  it.each([
    ["Android WebView (; wv)", ANDROID_WEBVIEW_UA, "Linux armv81", 5],
    ["Pixel Tablet", PIXEL_TABLET_UA, "Linux aarch64", 5],
  ] as const)(
    "hides the desktop WireGuard file input and uses device copy on %s",
    (_label, userAgent, platform, maxTouchPoints) => {
      setProfile(userAgent, platform, maxTouchPoints);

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

  it("keeps the desktop WireGuard file input on a desktop Linux touch Chromebook", () => {
    setProfile(CHROMEBOOK_TOUCH_UA, "Linux x86_64", 10);

    target = document.createElement("div");
    document.body.appendChild(target);
    mountedApp = mount(GatewayForm, { target, props: { editing: null, onsaved: vi.fn() } });
    flushSync();

    expect(target.querySelector('input[placeholder="~/.config/chan/gateway.conf"]')).not.toBeNull();
    expect(target.textContent).toContain("WireGuard file");
    expect(target.textContent).toContain("The desktop keeps the private key");
  });
});
