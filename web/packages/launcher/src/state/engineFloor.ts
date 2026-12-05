// The oldest browser engine Chan's pages run on. A workspace page composes
// every request's abort signal with `AbortSignal.any`, which arrived in
// Chromium 116 and Safari 17.4 (iOS 17.4, macOS 14.4); without it a page
// cannot load its data. The launcher reads the engine at start, before
// anything else mounts, and on an older one shows a single screen naming the
// engine's version, the version Chan needs and what to update, rather than
// letting pages fail one by one. The phone and desktop apps declare the same
// minimums, so their systems refuse to install or open them below it.

import { isIOSUserAgent } from "./capabilities";

export const CHROMIUM_FLOOR = 116;
export const IOS_FLOOR = "17.4";
export const MACOS_FLOOR = "14.4";

/// What a person updates to get a newer engine: Android's system WebView
/// (the `wv` token marks an app's WebView, the phone app's included), iOS
/// itself (every iOS WebView is the system's), the desktop app's system
/// WebView (macOS itself, WebKitGTK on Linux, WebView2 on Windows), or the
/// browser.
export type EngineUpdate = "android-webview" | "ios" | "macos" | "webkitgtk" | "webview2" | "browser";

export interface EngineReading {
  /// Whether the engine has what a workspace page needs.
  supported: boolean;
  /// The engine's version as the user agent states it, such as "Chromium
  /// 102" or "iOS 17.2"; null where it states none, as an iPad's desktop
  /// user agent does.
  version: string | null;
  update: EngineUpdate;
}

/// Read the engine from the user agent and probe the feature itself, so a
/// user agent that misstates its version cannot pass or fail the check.
/// `tauri` says the page runs in one of Chan's apps.
export function readEngine(
  ua: string,
  platform: string,
  maxTouchPoints: number,
  abortSignal: unknown,
  tauri = false,
): EngineReading {
  const supported = typeof (abortSignal as { any?: unknown } | undefined)?.any === "function";
  const chromium = /Chrome\/(\d+)/.exec(ua);
  if (/Android/i.test(ua) && /; wv\)/.test(ua)) {
    return { supported, version: chromium ? `Chromium ${chromium[1]}` : null, update: "android-webview" };
  }
  if (isIOSUserAgent(ua, platform, maxTouchPoints)) {
    const os = /OS (\d+)_(\d+)/.exec(ua);
    return { supported, version: os ? `iOS ${os[1]}.${os[2]}` : null, update: "ios" };
  }
  if (tauri) {
    // WebKit's frozen "Mac OS X 10_15_7" and WebKitGTK's agent name no
    // system version; WebView2 names its Chromium.
    if (/Macintosh/.test(ua)) return { supported, version: null, update: "macos" };
    if (/Windows/.test(ua)) {
      return { supported, version: chromium ? `Chromium ${chromium[1]}` : null, update: "webview2" };
    }
    return { supported, version: null, update: "webkitgtk" };
  }
  if (chromium) return { supported, version: `Chromium ${chromium[1]}`, update: "browser" };
  const safari = /Version\/(\d+(?:\.\d+)?)[^)]*Safari/.exec(ua);
  return { supported, version: safari ? `Safari ${safari[1]}` : null, update: "browser" };
}

/// The engine this page runs in.
export function currentEngine(): EngineReading {
  return readEngine(
    navigator.userAgent,
    navigator.platform,
    navigator.maxTouchPoints ?? 0,
    typeof AbortSignal === "undefined" ? undefined : AbortSignal,
    typeof window !== "undefined" && "__TAURI_INTERNALS__" in window,
  );
}
