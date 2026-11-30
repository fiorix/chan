// Per-surface launcher capabilities, read once at boot from the index <meta>
// tags the server injects.
//
// The server emits `<meta name="chan-launcher-surface">` with one of three
// values, which splits into three independent capabilities the launcher gates
// on. The three surfaces are the only valid combos (illegal combos are
// unrepresentable):
//
//   desktop    a loopback with a desktop window bridge: full registry mutation
//              and native focus/hide/connect ops.
//   devserver  a bridgeless devserver, over its loopback or the gateway tunnel
//              (the browser-leader surface): full registry mutation, but windows
//              are self-managed client-side (window.open + the leader story)
//              instead of a native bridge. The owner and a grantee get it alike:
//              a grant carries the owner's authority over the devserver.
//   readonly   a surface with nowhere to mount a workspace: the server 403s
//              registry mutation and the SPA hides the mutation controls behind
//              a "manage elsewhere" hint.

export type LauncherSurface = "desktop" | "devserver" | "readonly";

export interface Capabilities {
  /** Registry mutation (add / on-off / remove workspaces + devservers). */
  canMutateRegistry: boolean;
  /** A desktop window bridge is attached (native focus / hide / connect). */
  hasDesktopBridge: boolean;
  /** Windows are managed client-side via window.open (the leader story), not a
   * native bridge. */
  selfManagedWindows: boolean;
}

/** The 3-row capability table. Exactly the three surfaces map to the three
 * valid capability combos. */
export function capabilitiesFor(surface: LauncherSurface): Capabilities {
  return {
    canMutateRegistry: surface !== "readonly",
    hasDesktopBridge: surface === "desktop",
    selfManagedWindows: surface === "devserver",
  };
}

/** Resolve the injected surface descriptor. Unknown or absent values default
 * to desktop, today's mutable-loopback default. */
export function parseSurface(surfaceMeta: string | null): LauncherSurface {
  if (surfaceMeta === "desktop" || surfaceMeta === "devserver" || surfaceMeta === "readonly") {
    return surfaceMeta;
  }
  return "desktop";
}

function readSurface(): LauncherSurface {
  if (typeof document === "undefined") return "desktop";
  const meta =
    document.querySelector('meta[name="chan-launcher-surface"]')?.getAttribute("content") ?? null;
  return parseSurface(meta);
}

export const surface: LauncherSurface = readSurface();

const caps = capabilitiesFor(surface);
export const canMutateRegistry = caps.canMutateRegistry;
export const hasDesktopBridge = caps.hasDesktopBridge;
export const selfManagedWindows = caps.selfManagedWindows;

/** The readonly surface. Equivalent to `!canMutateRegistry`; registry-mutation
 * controls gate on this. */
export const readOnly = surface === "readonly";

// The launcher host's OS family, injected by the server as a <meta> tag so the
// LOCAL machine card shows the same OS icon as a remote devserver does. One of
// `macos | windows | linux | other`, or "" when the tag is absent (no icon).
export const hostOs =
  typeof document === "undefined"
    ? ""
    : (document
        .querySelector('meta[name="chan-launcher-host-os"]')
        ?.getAttribute("content") ?? "");

/** True for an iOS WebView user agent: the iPhone/iPad/iPod tokens, or an
 * iPad reporting the desktop UA (MacIntel platform with touch points).
 * Desktop Safari/Chrome/Firefox, Android, and jsdom read false. */
export function isIOSUserAgent(
  ua: string | null | undefined,
  platform = "",
  maxTouchPoints = 0,
): boolean {
  if (typeof ua === "string" && /iPhone|iPad|iPod/.test(ua)) return true;
  return platform === "MacIntel" && maxTouchPoints > 1;
}

/** True for a mobile WebView or browser user agent: iOS (iPhone/iPad/iPod or
 * an iPad reporting the desktop MacIntel UA with touch points) or Android.
 * Desktop browsers (including touch Chromebooks) and jsdom read false. */
export function isMobileUserAgent(
  ua: string | null | undefined,
  platform = "",
  maxTouchPoints = 0,
): boolean {
  if (isIOSUserAgent(ua, platform, maxTouchPoints)) return true;
  return typeof ua === "string" && /Android/i.test(ua);
}

/** iOS WebView flag kept for iOS-specific assertions. Read once at boot like
 * the injected metas. */
export const isIOS: boolean =
  typeof navigator === "undefined"
    ? false
    : isIOSUserAgent(navigator.userAgent, navigator.platform, navigator.maxTouchPoints);

/** Mobile WebView or browser user agent (iOS or Android). Read once at boot
 * like the injected metas. */
export const isMobile: boolean =
  typeof navigator === "undefined"
    ? false
    : isMobileUserAgent(navigator.userAgent, navigator.platform, navigator.maxTouchPoints);

/** Native single-webview mobile app shell (iOS or Android with the desktop
 * bridge): has no local Chan host, so "This machine" and local create controls
 * are omitted. A mobile browser opening a devserver's own launcher has no
 * bridge (`hasDesktopBridge === false`) and sees that devserver as "This
 * machine". */
export const isMobileAppShell: boolean = isMobile && hasDesktopBridge;
