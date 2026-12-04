/// Runtime detection + Tauri IPC dispatch for chan-desktop.
///
/// chan ships as both a browser SPA (served by chan-server over
/// http) and a chan-desktop Tauri webview. Most UX is identical
/// across the two; this module is the bridge where surfaces
/// need to dispatch differently (window reload, DevTools, etc.).

import {
  beginTransfer,
  cancelTransfer,
  dismissTransfer,
  failTransfer,
  finishTransfer,
  setTransferProgress,
  transferFilesPicked,
  type TransferSource,
  uploadTransferName,
  waitForTransferSlot,
} from "../state/transfers.svelte";
import { closeCurrentLibraryWindow, type ScopedWindowKind } from "./libraryCommand";
import { transferSuffix, type TransferRoot } from "./client";
import { errorText } from "./errors";
import {
  setMobileRecoveryEventBridge,
  type MobileRecoveryStatePayload,
} from "./mobileRecovery";
import { hostVocabulary, isAclRefusal, peekHostVocabulary } from "./nativeVocabulary";
import { runBeforeReloadHooks, runPreRecoveryFlushHooks } from "./reloadHooks";
import { hasStoredToken, setGatewayCsrfTokenReader, withTokenQuery } from "./transport";
import { isWindowDiscarded } from "./windowDiscard";

type UnlistenFn = () => void;

/// The global event API chan-desktop exposes through `withGlobalTauri`. The
/// workspace app has no `@tauri-apps/api` dependency, so events are reached
/// through the global the same way invokes are.
interface TauriEventApi {
  listen<T>(
    event: string,
    handler: (e: { payload: T }) => void,
    options?: { target: TauriEventTarget },
  ): Promise<UnlistenFn>;
}

/// The window a listener hears events for. Tauri hands a listener registered
/// without a target every event, including one the desktop sent to another
/// window; a listener naming its own webview window hears only the events
/// sent to it, and broadcasts.
export type TauriEventTarget = { kind: "WebviewWindow"; label: string };

type TauriWindow = Window &
  typeof globalThis & {
    __TAURI_INTERNALS__?: {
      invoke?: (cmd: string, args?: unknown) => Promise<unknown>;
      metadata?: {
        currentWindow?: { label?: string };
        currentWebview?: { label?: string };
      };
    };
    __TAURI__?: {
      invoke?: (cmd: string, args?: unknown) => Promise<unknown>;
      core?: { invoke?: (cmd: string, args?: unknown) => Promise<unknown> };
      event?: TauriEventApi;
    };
  };

/// True when running inside chan-desktop's Tauri webview.
///
/// Tauri 2 injects `window.__TAURI_INTERNALS__`; older Tauri
/// versions injected `window.__TAURI__`. Either global means
/// the SPA is hosted by a Tauri webview.
export function isTauriDesktop(): boolean {
  const w = window as TauriWindow;
  return Boolean(w.__TAURI__ || w.__TAURI_INTERNALS__);
}

/// Thin wrapper over Tauri's invoke. Resolves whichever invoke
/// shape the running Tauri version exposes. Throws when called
/// outside a Tauri webview so callers can branch on
/// `isTauriDesktop()` before dispatching.
export async function tauriInvoke<T = unknown>(
  cmd: string,
  args?: unknown,
): Promise<T> {
  const w = window as TauriWindow;
  const invoke =
    w.__TAURI_INTERNALS__?.invoke ??
    w.__TAURI__?.core?.invoke ??
    w.__TAURI__?.invoke;
  if (!invoke) throw new Error(`tauriInvoke(${cmd}): not running under Tauri`);
  return (await invoke(cmd, args)) as T;
}

/// What a `gateway_csrf_token` refusal looked like from inside the webview.
/// The Tauri ACL rejects the invoke before any command handler runs, so the
/// desktop side never observes the caller: this is the only place the refused
/// window's own origin and label can be recorded.
export type GatewayCsrfRefusal = {
  origin: string;
  windowLabel: string | null;
  webviewLabel: string | null;
  message: string;
};

let lastRefusal: GatewayCsrfRefusal | null = null;
const loggedRefusals = new Set<string>();

/// The most recent unexpected `gateway_csrf_token` refusal in this webview, or
/// `null` if there has not been one.
export function gatewayCsrfRefusal(): GatewayCsrfRefusal | null {
  return lastRefusal;
}

function tauriLabels(): {
  windowLabel: string | null;
  webviewLabel: string | null;
} {
  const meta = (window as TauriWindow).__TAURI_INTERNALS__?.metadata;
  return {
    windowLabel: meta?.currentWindow?.label ?? null,
    webviewLabel: meta?.currentWebview?.label ?? null,
  };
}

/// Read the current gateway connection's CSRF token from chan-desktop. Exact
/// origin and window-label checks live on both the runtime capability and the
/// command handler. Expected denials on browser and loopback windows
/// become `null` so the transport can continue to its readable-cookie source.
///
/// A denial on a `lib-*` window is NOT expected: that window is exactly what the
/// minted capability grants. Record and log it with the origin and label the
/// window presents, so it can be compared against the `exact_origin` the desktop
/// logs at mint time. Equal origins mean the grant is present but not resolving;
/// different origins mean the window is on an origin that was never minted.
export async function readGatewayCsrfToken(): Promise<string | null> {
  if (!isTauriDesktop()) return null;
  try {
    return await tauriInvoke<string>("gateway_csrf_token");
  } catch (error) {
    const { windowLabel, webviewLabel } = tauriLabels();
    lastRefusal = {
      origin: window.location.origin,
      windowLabel,
      webviewLabel,
      message: errorText(error),
    };
    // Deliberately NOT gated on a `lib-*` label. The minted capability matches
    // `windows: ["lib-*"]` on one exact origin, so a window presenting some
    // other label is itself a candidate explanation for the refusal, and
    // filtering on the label would hide exactly that finding. Dedupe instead:
    // the transport calls this on every unsafe request, and a loopback window's
    // expected denial should cost one line, not one per request.
    const record = JSON.stringify(lastRefusal);
    if (!loggedRefusals.has(record)) {
      loggedRefusals.add(record);
      console.error("[chan-desktop] gateway_csrf_token refused", record);
    }
    return null;
  }
}

/// Message for a native window chan-desktop would not create. The popup-blocker
/// wording is right in a browser and always wrong in chan-desktop, which has no
/// popup blocker: `window.open` returns null in every chan-desktop webview,
/// gateway-served or local, so the browser wording sends the user hunting for a
/// setting that does not exist.
///
/// Keyed on `isTauriDesktop()` alone, NOT on a recorded CSRF refusal: live
/// testing showed `gateway_csrf_token` resolves normally through Tauri's
/// postMessage fallback, so a refusal-keyed message never fired.
export function blockedWindowMessage(browserMessage: string): string {
  if (!isTauriDesktop()) return browserMessage;
  return "chan-desktop could not open this Chan window natively. This is a known chan-desktop limitation, not a browser setting.";
}

// Keep the invoke vocabulary in this audited bridge while letting the HTTP
// transport own source ordering and retry behavior. Plain browsers register no
// reader, so their cookie path never pays even the one-time hydration turn.
setGatewayCsrfTokenReader(isTauriDesktop() ? readGatewayCsrfToken : null);
setMobileRecoveryEventBridge((handler) =>
  onTauriEvent<MobileRecoveryStatePayload>("mobile-recovery-state", handler),
);

/// Read clipboard text without tripping WebKit's DOM-paste "Paste" button.
///
/// In chan-desktop's WKWebView, any programmatic clipboard read via
/// `navigator.clipboard.readText()` pops a native "Paste" permission
/// button the user must click (a WebKit privacy feature with no JS
/// opt-out). So on desktop we read it natively in Rust through the
/// `read_clipboard_text` IPC, which goes straight to the OS clipboard
/// and never shows the button. On web `navigator.clipboard.readText()`
/// is fine -- it is gesture-permitted and shows no persistent button in
/// Chrome. The menu treats a refused read as nothing to paste; `cs paste`
/// requests throwing errors so its payload reader can try the web fallback
/// and report a permission hint. Cmd+V rides the terminal's native paste
/// event instead of this reader.
export async function readClipboardText(opts: { throwOnError?: boolean } = {}): Promise<string> {
  if (isTauriDesktop()) {
    try {
      return await tauriInvoke<string>("read_clipboard_text");
    } catch (err) {
      console.warn("readClipboardText: read_clipboard_text IPC failed", err);
    }
  }
  try {
    return (await navigator.clipboard?.readText()) ?? "";
  } catch (err) {
    if (opts.throwOnError) throw err;
    // The menu can give focus back even when clipboard access is refused.
    console.warn("readClipboardText: navigator.clipboard.readText failed", err);
    return "";
  }
}

/// Write clipboard text without needing a user gesture (the OSC 52 path).
///
/// An OSC 52 copy sequence arrives from the PTY with no user gesture, and
/// chan-desktop's WKWebView can reject a gesture-less
/// `navigator.clipboard.writeText()`. So on desktop we write it natively in
/// Rust through the `write_clipboard_text` IPC, which goes straight to the OS
/// clipboard and never needs a gesture. On web `navigator.clipboard.writeText()`
/// is the only option -- it is gesture-permitted in a foreground tab, which is
/// where the terminal lives. Best-effort: a failed native IPC logs and falls
/// back to the web API so the copy still has a chance to land, and fails with
/// the IPC's error when the webview has no web API to fall back on (a plain
/// http origin), so a caller that reports the outcome does not report a copy
/// that never happened. Off the desktop a missing web API writes nothing and
/// resolves; `copyTextToClipboard` reports that case itself.
export async function writeClipboardText(text: string): Promise<void> {
  if (isTauriDesktop()) {
    try {
      await tauriInvoke<void>("write_clipboard_text", { text });
      return;
    } catch (err) {
      console.warn("writeClipboardText: write_clipboard_text IPC failed", err);
      if (!navigator.clipboard) throw err;
    }
  }
  await navigator.clipboard?.writeText(text);
}

/// PRIMARY has no browser fallback: falling back to CLIPBOARD would paste
/// a different selection. Unsupported desktops and compositors do nothing.
export async function readPrimarySelection(): Promise<string | null> {
  if (!isTauriDesktop()) return null;
  try {
    return await tauriInvoke<string | null>("read_primary_selection");
  } catch (err) {
    console.warn("readPrimarySelection: native read failed", err);
    return null;
  }
}

export async function writePrimarySelection(text: string): Promise<void> {
  if (!isTauriDesktop()) return;
  try {
    await tauriInvoke<void>("write_primary_selection", { text });
  } catch (err) {
    console.warn("writePrimarySelection: native write failed", err);
  }
}

/// Write a PNG image onto the OS clipboard on desktop (`cs copy` of an
/// image). chan-desktop's WKWebView rejects a gesture-less
/// `navigator.clipboard.write()`, and `cs copy` arrives from a control
/// command with no user gesture, so on desktop we hand the PNG bytes to the
/// native `write_clipboard_image` IPC (arboard). Only meaningful on desktop;
/// the web path uses `navigator.clipboard.write` directly in the caller.
export async function writeClipboardImage(pngBytes: Uint8Array): Promise<void> {
  // Tauri serializes a Uint8Array to a number[] for a Vec<u8> arg.
  await tauriInvoke<void>("write_clipboard_image", { bytes: Array.from(pngBytes) });
}

/// Read a PNG image off the OS clipboard on desktop (`cs paste` of an image),
/// as raw PNG bytes. Returns `null` when the clipboard holds no image. Native
/// arboard read (`read_clipboard_image`) so it never trips WKWebView's paste
/// button, mirroring `readClipboardText`.
export async function readClipboardImage(): Promise<Uint8Array | null> {
  const bytes = await tauriInvoke<number[] | null>("read_clipboard_image");
  return bytes ? new Uint8Array(bytes) : null;
}

/// Write HTML (with a plain-text fallback) onto the OS clipboard on desktop
/// (`cs copy --html`). Native arboard HTML setter so a real browser reading
/// the OS clipboard (a paste into Gmail) keeps the formatting.
export async function writeClipboardHtml(html: string, altText: string): Promise<void> {
  await tauriInvoke<void>("write_clipboard_html", { html, altText });
}

/// Read HTML off the OS clipboard on desktop (`cs paste --html`). Returns
/// `null` when the clipboard holds no HTML. Native arboard read.
export async function readClipboardHtml(): Promise<string | null> {
  return await tauriInvoke<string | null>("read_clipboard_html");
}

/// Absolute paths of the OS files currently on the macOS drag
/// pasteboard (the `read_dropped_paths` IPC). Only meaningful when
/// called from inside a `drop` event handler -- the drag pasteboard
/// persists until the next drag starts. Returns `[]` in a plain
/// browser, on non-macOS desktops, when the pasteboard holds no file
/// items, or when the ACL refuses the command (devserver-served `lib-*`
/// windows, loopback and gateway, don't get it). Every failure is a no-op, so
/// the drop guard's no-takeover guarantee is all that remains.
export async function readDroppedPaths(): Promise<string[]> {
  if (!isTauriDesktop()) return [];
  try {
    return await tauriInvoke<string[]>("read_dropped_paths");
  } catch {
    // ACL refusal (devserver-served `lib-*`, loopback or gateway) or pre-IPC
    // desktop build.
    return [];
  }
}

/// The base names of the files the user just dropped on this window from
/// another application, in order (the `dropped_files` IPC). WebKitGTK hands
/// such a drop to the page with no Files and keeps its URIs from the page, so
/// the desktop, which saw the drop, says what it held; empty when nothing was
/// dropped there just now, and always off the GTK desktops, where the drop
/// hands the page Files.
export async function listDroppedFiles(): Promise<string[]> {
  return await tauriInvoke<string[]>("dropped_files");
}

/// Read the file at `index` of `listDroppedFiles`' answer (the
/// `read_dropped_file` IPC). The desktop answers each file of the window's
/// latest drop once and rejects anything else.
export async function readDroppedFile(index: number): Promise<Uint8Array> {
  const answer = await tauriInvoke<ArrayBuffer | number[]>("read_dropped_file", { index });
  return answer instanceof ArrayBuffer ? new Uint8Array(answer) : Uint8Array.from(answer);
}

/// This page's own webview window as an event target, or null when the
/// webview does not say its label.
export function ownWebviewWindowTarget(): TauriEventTarget | null {
  const label = tauriLabels().webviewLabel;
  return label ? { kind: "WebviewWindow", label } : null;
}

/// Subscribe to an event chan-desktop emits to its windows, delivering each
/// payload to `handler`. Without `target` the listener hears the event
/// whichever window it was sent to; an event the desktop sends one window
/// passes this page's own `target` (`ownWebviewWindowTarget`). Resolves to an
/// unlisten handle. Best-effort: a missing event bridge (a browser tab) or a
/// refused `listen` (a window whose grant withholds it) degrades to a no-op,
/// so a page that follows an event boots the same everywhere and simply never
/// hears it.
export async function onTauriEvent<T>(
  event: string,
  handler: (payload: T) => void,
  target?: TauriEventTarget,
): Promise<UnlistenFn> {
  const api = (window as TauriWindow).__TAURI__?.event;
  if (!api?.listen) return () => {};
  try {
    const deliver = (e: { payload: T }) => handler(e.payload);
    return await (target ? api.listen<T>(event, deliver, { target }) : api.listen<T>(event, deliver));
  } catch (err) {
    console.warn(`onTauriEvent(${event}) failed:`, err);
    return () => {};
  }
}

/// The desktop's own `terminal.background_opacity`, in percent. It is
/// chan-desktop's setting, not the tenant's: every window the desktop builds
/// paints its terminal tabs with this value, whatever tenant the window
/// shows. Throws off-desktop and on IPC/ACL refusal; the store that follows
/// the value (terminal/desktopTerminalOpacity.svelte.ts) turns that into
/// "paint opaque".
export async function readTerminalBackgroundOpacity(): Promise<number> {
  return await tauriInvoke<number>("terminal_background_opacity");
}

/// Write the desktop's `terminal.background_opacity`. The desktop clamps,
/// writes its own `server.toml` and emits `terminal-background-opacity` to
/// every window; the answer is the value it wrote. Throws off-desktop and
/// on IPC/ACL refusal so the Settings field can show the refusal.
export async function writeTerminalBackgroundOpacity(percent: number): Promise<number> {
  return await tauriInvoke<number>("set_terminal_background_opacity", { percent });
}

/// True when running inside mobile's single-webview Tauri shell (`main`),
/// read directly from Tauri's injected window metadata (available even when
/// `native_vocabulary` IPC is refused or unavailable). Desktop workspace
/// windows always carry `local::*`, `lib-*`, or `terminal-mode` labels, never
/// `main`.
export function isTauriMobileMainWebview(): boolean {
  if (!isTauriDesktop()) return false;
  const { windowLabel, webviewLabel } = tauriLabels();
  return windowLabel === "main" || webviewLabel === "main";
}

/// True on an iOS or Android mobile browser / WebView user agent (including an
/// iPad reporting the desktop MacIntel platform with touch points). Desktop
/// browsers and jsdom read false.
export function isMobileUserAgent(): boolean {
  if (typeof navigator === "undefined") return false;
  const ua = navigator.userAgent ?? "";
  if (/iPhone|iPad|iPod|Android/i.test(ua)) return true;
  return navigator.platform === "MacIntel" && (navigator.maxTouchPoints ?? 0) > 1;
}

/// True in the phone apps' WebView: the Tauri runtime on a mobile user
/// agent. A phone's browser and the desktop app read false.
export function isTauriMobileApp(): boolean {
  return isTauriDesktop() && isMobileUserAgent();
}

/// Outcome returned by `mobile_recover_connection` on resolution. Any
/// resolved outcome (`"recovered"` or `"tooSoon"`) proceeds to reload; only a
/// rejection stops the reload and surfaces its error.
export interface MobileRecoverResult {
  outcome: "recovered" | "tooSoon";
}

/// Reload the chan window. On mobile shells advertising
/// `mobile_recover_connection`, flushes non-destructive editor recovery buffers,
/// invokes core recovery first, and propagates any explicit rejection without
/// running departure hooks or falling through to a doomed
/// `window.location.reload()`. Any resolved recovery result (`recovered` or
/// `tooSoon`) proceeds to the reload boundary, running departure hooks (editor
/// flush, layout hash, and any registered session exit hooks) before invoking
/// `reload_window` IPC with whether the page still holds its token in session
/// storage, falling back to `window.location.reload()` on web or IPC failure.
export async function reloadWindow(): Promise<void> {
  if (isWindowDiscarded()) return;
  if (isTauriDesktop()) {
    const vocab =
      peekHostVocabulary() ??
      (isTauriMobileMainWebview() || isMobileUserAgent() ? await hostVocabulary() : null);
    if (isWindowDiscarded()) return;
    if (vocab?.has("mobile_recover_connection")) {
      runPreRecoveryFlushHooks();
      try {
        await tauriInvoke<MobileRecoverResult | void>("mobile_recover_connection");
      } catch (err) {
        if (isWindowDiscarded()) return;
        console.warn("reloadWindow: mobile_recover_connection IPC failed", err);
        throw err instanceof Error ? err : new Error(errorText(err));
      }
      if (isWindowDiscarded()) return;
    }
    runBeforeReloadHooks();
    try {
      await tauriInvoke("reload_window", { tokenStored: hasStoredToken() });
      return;
    } catch (err) {
      if (isWindowDiscarded()) return;
      console.warn(
        "reloadWindow: reload_window IPC failed, falling back",
        err,
      );
    }
  } else {
    runBeforeReloadHooks();
  }
  window.location.reload();
}

/// Open another window for the invoking desktop window's connection.
/// No-op off-desktop, where the browser owns its own window lifecycle.
/// Best-effort: a failed IPC logs and leaves the current window as-is.
export async function openNewWindow(): Promise<void> {
  if (!isTauriDesktop()) return;
  try {
    await tauriInvoke("open_new_window");
  } catch (err) {
    console.warn("openNewWindow: open_new_window IPC failed", err);
  }
}

/// Create a window in the library that serves THIS window, natively.
///
/// `window.open` returns null in every chan-desktop webview, and the scoped
/// HTTP action mints a browser-origin record the desktop watcher refuses to
/// open as a native twin, so neither half of the browser flow can work here.
/// The desktop mints instead: it resolves the library from the invoking
/// window's own label and mints a native-origin record, which the window
/// watcher reconciles into a real OS window.
///
/// `workspaceId` is the library's opaque workspace id, never a filesystem
/// path: the desktop resolves the path itself, so a caller cannot name an
/// arbitrary directory to open natively. Required for `workspace`, ignored for
/// `terminal`. Throws off-desktop and on IPC/ACL refusal, because a silent
/// failure here is indistinguishable from the orphan-record symptom this
/// command exists to avoid.
export async function createNativeLibraryWindow(
  kind: ScopedWindowKind,
  workspaceId: string | null,
): Promise<void> {
  if (!isTauriDesktop()) throw new Error("not running under Tauri");
  await tauriInvoke("create_library_window", { kind, workspaceId });
}

/// Raise a window of THIS window's library to the front, natively, un-hiding
/// it first if it was hidden.
///
/// The browser path holds a popup handle and calls `focus()` on it; chan-desktop
/// has no popup handle to hold. The desktop resolves the library from the
/// invoking window's label and raises `{library_id}::{windowId}`, so a caller
/// can only reach windows of its own library. The command persists the un-hide
/// itself, which is why the caller does not also send the scoped visibility
/// action. Throws off-desktop and on IPC/ACL refusal.
export async function focusNativeLibraryWindow(windowId: string): Promise<void> {
  if (!isTauriDesktop()) throw new Error("not running under Tauri");
  await tauriInvoke("focus_library_window", { windowId });
}

/// Show the desktop's Computers launcher over THIS window, or hide it when it
/// is shown: the panel that lists every computer, where the window's own
/// launcher reaches its own library alone. It is the command the desktop's
/// key bridge sends for the launcher chord, so the two cannot differ. Throws
/// off-desktop and when the desktop refuses, as it does for a window that
/// cannot host the panel.
export async function toggleLauncherPanel(): Promise<void> {
  if (!isTauriDesktop()) throw new Error("not running under Tauri");
  await tauriInvoke("toggle_launcher_panel");
}

/// What the installed app advertises about itself: the command vocabulary its
/// gateway grant carries and the build it was compiled from. The field names
/// are the desktop-side contract (`native_vocabulary` in main.rs).
export type NativeVocabulary = {
  version: string;
  build: string;
  commands: string[];
};

/// Query the installed app's advertised vocabulary. Throws off-desktop and on
/// an app old enough to lack the query itself; `hostVocabulary` in
/// nativeVocabulary.ts owns turning that absence into "interpret the refusal
/// instead".
export async function readNativeVocabulary(): Promise<NativeVocabulary> {
  if (!isTauriDesktop()) throw new Error("not running under Tauri");
  return await tauriInvoke<NativeVocabulary>("native_vocabulary");
}

/// Return the single-webview mobile host to Computers when the running Tauri
/// shell advertises `mobile_back_to_computers` (chan-ios). No-op on multi-window
/// desktop builds and plain browsers.
export async function returnMobileToComputersIfSupported(): Promise<boolean> {
  if (!isTauriDesktop()) return false;
  const vocab = await hostVocabulary();
  if (!vocab?.has("mobile_back_to_computers")) return false;
  try {
    await tauriInvoke("mobile_back_to_computers");
    return true;
  } catch {
    return false;
  }
}

/// Upper bound on best-effort library discard during the legacy mobile close
/// fallback when `request_close_window` is withheld by ACL.
const MOBILE_FALLBACK_CLOSE_TIMEOUT_MS = 1500;

/// Close the current workspace window and return focus to the
/// launcher (the native-desktop workspace list, or Computers on chan-ios).
/// Called when the last tab or last pane is closed. Reports failure off-desktop,
/// where the browser owns its window/tab lifecycle. An older mobile shell that
/// withholds `request_close_window` discards the library record (bounded so an
/// unresponsive server cannot stall navigation) and returns to Computers. Every
/// failure is returned so callers can resume saving; no error is thrown into
/// the keymap.
export async function requestCloseWindow(): Promise<{ ok: true } | { ok: false; reason: string }> {
  if (!isTauriDesktop()) return { ok: false, reason: "The browser owns this window's lifecycle" };
  try {
    await tauriInvoke("request_close_window");
    return { ok: true };
  } catch (err) {
    let reason = errorText(err).trim();
    if (isAclRefusal("request_close_window", errorText(err))) {
      const vocab = await hostVocabulary();
      if (vocab?.has("mobile_back_to_computers")) {
        try {
          await closeCurrentLibraryWindow({ timeoutMs: MOBILE_FALLBACK_CLOSE_TIMEOUT_MS });
          await tauriInvoke("mobile_back_to_computers");
          return { ok: true };
        } catch (fallbackError) {
          reason = errorText(fallbackError).trim();
        }
      }
    }
    console.warn("requestCloseWindow: window close failed", reason);
    return { ok: false, reason: reason || "Unknown native close error" };
  }
}

export type NativeCloseDecision = {
  id: string;
  last_shown: boolean;
  other_sessions: number;
  terminal_exit: boolean;
};
export type NativeTerminalClaim = {
  native_window: string;
  pending?: { session: string; generation: number };
  kept?: boolean;
};
export type MovedNativeTerminal = { session: string | null };

/// Only managed multi-window desktop surfaces use the decision protocol.
/// Vocabulary absence preserves older desktop and single-webview mobile behavior.
export function isManagedNativeCloseSurface(): boolean {
  if (!isTauriDesktop()) return false;
  const label = tauriLabels().windowLabel;
  return !!label && (label.startsWith("local::") || label.startsWith("lib-") || label.startsWith("control-terminal-"));
}

export async function supportsNativeWindowClose(): Promise<boolean> {
  if (!isManagedNativeCloseSurface()) return false;
  return (await hostVocabulary())?.has("prepare_window_close") ?? false;
}

export async function prepareNativeWindowClose(occupancy: string, terminalExit = false): Promise<NativeCloseDecision | null> {
  if (!(await supportsNativeWindowClose())) return null;
  return tauriInvoke<NativeCloseDecision | null>("prepare_window_close", { occupancy, terminalExit });
}

export async function answerNativeWindowClose(
  decision: string,
  occupancy: string,
  close: boolean,
  moved: MovedNativeTerminal | null = null,
): Promise<"closed" | "kept" | "stale"> {
  return tauriInvoke("answer_window_close", { decision, occupancy, close, moved });
}

/// Read the owning host before restoring terminal tabs. An unavailable owner
/// is an error, not permission to seed a replacement shell.
export async function nativeTerminalState(): Promise<NativeTerminalClaim | null> {
  if (!(await supportsNativeWindowClose())) return null;
  return tauriInvoke<NativeTerminalClaim | null>("native_terminal_state");
}

/// Bury (hide, don't destroy) THIS workspace window: the Hide answer to the
/// desktop close-confirm overlay. The OS red-dot already fired and the host
/// prevented the close and asked the SPA; picking Hide invokes the
/// `hide_window_from_close_confirm` command, which buries the window (its
/// sessions stay warm, reopenable from the Window menu) instead of destroying
/// it. No-op off-desktop (the overlay is desktop-only by construction).
/// Resolves with why the window stayed shown when the desktop did not hide it
/// (its last shown window guard refused, or the ACL withholds the command),
/// and with `null` once the hide went ahead; it never throws into the overlay.
export async function hideWindowFromCloseConfirm(): Promise<string | null> {
  if (!isTauriDesktop()) return null;
  try {
    await tauriInvoke("hide_window_from_close_confirm");
    return null;
  } catch (err) {
    return err instanceof Error ? err.message : String(err);
  }
}

/// Ask the desktop whether it would refuse to close THIS window: the
/// sentence its last shown window guard refuses with, or `null`. The
/// close-confirm overlay asks before its Close discards the window's
/// session, since the discard reaps the window's terminals. `null` off the
/// desktop and from a desktop that cannot answer, which has no such guard.
export async function closeWindowRefusal(): Promise<string | null> {
  if (!isTauriDesktop()) return null;
  try {
    return (await tauriInvoke<string | null>("close_window_refusal")) ?? null;
  } catch (err) {
    console.warn("closeWindowRefusal: close_window_refusal IPC failed", err);
    return null;
  }
}

/// Abandon the devserver backing THIS workspace window: tell the desktop to
/// disconnect it. Called by the disconnect overlay's Abandon button on a
/// devserver-backed desktop window whose watcher channel has dropped. The desktop
/// resolves which devserver this window belongs to (from its window label), shows
/// the launcher, and drives the disconnect; the window then closes async via the
/// watcher. Throws on IPC/ACL failure so the reconnect overlay can surface a
/// visible error instead of leaving the action silent.
export async function abandonDevserverForWindow(): Promise<void> {
  if (!isTauriDesktop()) throw new Error("not running under Tauri");
  try {
    await tauriInvoke("abandon_devserver_for_window");
  } catch (err) {
    console.warn(
      "abandonDevserverForWindow: abandon_devserver_for_window IPC failed",
      err,
    );
    throw err;
  }
}

/// Reconnect the devserver backing THIS workspace window: tell the desktop to
/// force-close the (dead) control terminal and re-run the connect flow. Called
/// by the disconnect overlay's Reconnect button on a devserver-backed desktop
/// window. The desktop resolves which devserver this window belongs to (from
/// its window label). Throws on IPC/ACL failure so the reconnect overlay can
/// surface a visible error instead of leaving the action silent.
export async function reconnectDevserverForWindow(): Promise<void> {
  if (!isTauriDesktop()) throw new Error("not running under Tauri");
  try {
    await tauriInvoke("reconnect_devserver_for_window");
  } catch (err) {
    console.warn(
      "reconnectDevserverForWindow: reconnect_devserver_for_window IPC failed",
      err,
    );
    throw err;
  }
}

/// Show the desktop's Computers screen over THIS devserver window with its
/// devserver's card in front and the keyboard on it: the disconnect overlay's
/// Show in Computers. The desktop resolves the devserver from the window's
/// label and opens the screen at its first card when the devserver has left
/// the registry. Throws off-desktop and on IPC/ACL failure, so the overlay can
/// show why the screen did not come.
export async function showComputersForWindow(): Promise<void> {
  if (!isTauriDesktop()) throw new Error("not running under Tauri");
  try {
    await tauriInvoke("show_computers_for_window");
  } catch (err) {
    console.warn(
      "showComputersForWindow: show_computers_for_window IPC failed",
      err,
    );
    throw err;
  }
}

/// Payload of the `tunnel_open` window_command (`cs tunnel`), forwarded to
/// the native host verbatim. Field names stay snake_case: this is the
/// devserver's wire shape and Rust deserializes it as such.
export interface TunnelOpenPayload {
  tunnel_id: string;
  proto: string;
  bind_addr: string;
  desktop_port: number;
  devserver_port: number;
  half_close: boolean;
}

/// Ask the native host to open the reverse tunnel a devserver's `cs tunnel`
/// requested: bind the listener and answer the devserver over a desktop-dialed
/// control socket. The payload contains the tunnel request and whether the
/// devserver advertises half-close; it does not name the devserver. The desktop
/// resolves WHICH devserver to dial from the invoking window's own connection
/// record, so a page can only ask its own devserver for what that devserver
/// could already ask. Throws off-desktop and on IPC/ACL refusal so the caller
/// can surface a visible failure instead of leaving the blocked `cs tunnel` to
/// time out in silence.
export async function openReverseTunnel(payload: TunnelOpenPayload): Promise<void> {
  if (!isTauriDesktop()) throw new Error("not running under Tauri");
  await tauriInvoke("open_reverse_tunnel", { payload });
}

/// One `cs tunnel` listener the phone app holds for this page's devserver:
/// its id, the phone's address for it, and the devserver port it reaches.
export interface PhoneTunnel {
  id: string;
  url: string;
  devserverPort: number;
}

/// The `cs tunnel` listeners the phone app holds for this page's devserver.
/// Empty where the host offers no tunnel list: the desktop app, a browser,
/// and a phone build that predates tunnels.
export async function listPhoneTunnels(): Promise<PhoneTunnel[]> {
  const vocab = await hostVocabulary();
  if (!vocab?.has("list_reverse_tunnels")) return [];
  return await tauriInvoke<PhoneTunnel[]>("list_reverse_tunnels");
}

/// Open one of this page's devserver's tunnels in the phone app's native
/// view, which keeps the app in the foreground and has no access to the
/// app's commands.
export async function openPhoneTunnel(tunnelId: string): Promise<void> {
  await tauriInvoke("open_reverse_tunnel_view", { tunnelId });
}

/// Drive the chan-desktop native window in or out of fullscreen. WKWebView
/// on macOS disables the HTML element Fullscreen API (`element.requestFullscreen()`
/// rejects), so the slide player's "play" mode cannot go fullscreen through the
/// DOM there. Instead it drives the native window through Tauri's built-in
/// `core:window` `set_fullscreen` command (the `plugin:window|set_fullscreen`
/// channel, `value` = the desired state, no `label` so it targets the calling
/// window). The `workspace` capability grants `core:window:allow-set-fullscreen`.
/// No-op off-desktop: the browser slide player keeps `element.requestFullscreen()`.
/// Best-effort: a failed IPC (e.g. a tunnel-origin devserver window whose remote
/// ACL withholds the command) logs and leaves the window as-is, so the player
/// still opens in-window rather than throwing into the slide keymap.
export async function setWindowFullscreen(on: boolean): Promise<void> {
  if (!isTauriDesktop()) return;
  try {
    await tauriInvoke("plugin:window|set_fullscreen", { value: on });
  } catch (err) {
    console.warn("setWindowFullscreen: set_fullscreen IPC failed", err);
  }
}

/// What chan-desktop reports about the title bar a window tab bar draws
/// into. Every length is in CSS px of the calling page: the desktop converts
/// through the webview zoom it tracks. `insetLeft` and `insetRight` are the
/// edges the bar keeps free for the window controls, `controlsCenterY` is the
/// controls' vertical centre measured from the top of the page, and all three
/// are 0 while the overlay title bar is not in effect or the window is
/// fullscreen. `drawControls` says the page draws the window's minimize,
/// maximize or restore, and close buttons in `insetRight` (Windows, where the
/// window has no frame in the mode; macOS draws its own traffic lights), and
/// `maximized` whether the window is maximized, which picks the maximize or
/// restore button. `menus` lists, in order, the menus the bar draws at its
/// left while the window's Computers launcher covers the page: the launcher
/// menubar's File, Edit and View on Windows in the mode, where the window
/// wears no menubar, and none elsewhere. Field names are the desktop-side
/// contract (serde camelCase).
export type TitlebarChrome = {
  active: boolean;
  insetLeft: number;
  insetRight: number;
  controlsCenterY: number;
  fullscreen: boolean;
  drawControls: boolean;
  maximized: boolean;
  menus: TitlebarMenu[];
};

/// A menu the window tab bar draws in place of a menubar: the id the desktop
/// pops it up by and the title the bar shows.
export type TitlebarMenu = {
  id: string;
  label: string;
};

/// What a window control drawn by the page asks of its window.
export type TitlebarWindowAction = "minimize" | "toggleMaximize" | "close";

/// Turn this window's overlay title bar on or off for the window tab bar,
/// telling the desktop how tall the bar is (`bandHeight`, CSS px) so it can
/// keep its own panels below it. Answers the chrome now in effect. The
/// desktop never forces the overlay on a page: only this call turns it on.
/// Throws off-desktop and on IPC/ACL refusal.
export async function setTitlebarTabs(enabled: boolean, bandHeight: number): Promise<TitlebarChrome> {
  if (!isTauriDesktop()) throw new Error("not running under Tauri");
  return await tauriInvoke<TitlebarChrome>("set_titlebar_tabs", { enabled, bandHeight });
}

/// The title bar chrome now in effect for this window. There is no event for
/// a change: fullscreen transitions and zoom both resize the page, so the
/// caller asks again on `resize`. Throws off-desktop and on IPC/ACL refusal.
export async function readTitlebarChrome(): Promise<TitlebarChrome> {
  if (!isTauriDesktop()) throw new Error("not running under Tauri");
  return await tauriInvoke<TitlebarChrome>("titlebar_chrome");
}

/// Minimize, maximize or restore, or close the calling window, for the window
/// controls the page draws while the chrome reports `drawControls`. `close`
/// goes the way the native close button goes, confirm and all. Throws
/// off-desktop and on IPC/ACL refusal.
export async function titlebarWindowControl(action: TitlebarWindowAction): Promise<void> {
  if (!isTauriDesktop()) throw new Error("not running under Tauri");
  await tauriInvoke("titlebar_window_control", { action });
}

/// Pop up the title bar menu `menu`, an id the chrome's `menus` lists, with
/// its top-left corner at `x`, `y` in this page's CSS px. The menu is the
/// launcher menubar's own, so a pick in it does what the menubar item does.
/// Settles once the menu has closed. Throws off-desktop and on IPC/ACL
/// refusal.
export async function titlebarMenuPopup(menu: string, x: number, y: number): Promise<void> {
  if (!isTauriDesktop()) throw new Error("not running under Tauri");
  await tauriInvoke("titlebar_menu_popup", { menu, x, y });
}

/// Whether chan-desktop's windows put their tabs in the title bar: the
/// desktop's own preference, the same for every window whatever tenant it
/// shows. Throws off-desktop and on IPC/ACL refusal.
export async function readTitlebarTabsPreference(): Promise<boolean> {
  if (!isTauriDesktop()) throw new Error("not running under Tauri");
  return await tauriInvoke<boolean>("titlebar_tabs_preference");
}

/// Store the desktop's title bar tabs preference. The desktop answers the
/// stored value and emits `titlebar-tabs-preference` (`{ on }`) to every
/// window, this one included. Throws off-desktop and on IPC/ACL refusal.
export async function writeTitlebarTabsPreference(on: boolean): Promise<boolean> {
  if (!isTauriDesktop()) throw new Error("not running under Tauri");
  return await tauriInvoke<boolean>("set_titlebar_tabs_preference", { on });
}

/// Open the platform's web inspector. On chan-desktop calls the
/// `open_devtools` IPC. On web returns false so the caller can
/// surface a hint pointing the user at the browser's built-in
/// DevTools.
export async function openWebInspector(): Promise<boolean> {
  if (!isTauriDesktop()) return false;
  try {
    await tauriInvoke("open_devtools");
    return true;
  } catch (err) {
    console.warn("openWebInspector: open_devtools IPC failed", err);
    return false;
  }
}

interface NativeTransferStatus {
  loaded: number;
  /// The byte count the transfer is measured against, once the desktop knows
  /// it. For an upload that is when it has validated the picked files, so a
  /// total also says the picker has closed.
  total: number | null;
  /// An upload's selection once the picker has returned it: the first file's
  /// base name and how many files were picked. Absent while the picker is
  /// open, for a download, and from a desktop that does not report it; the
  /// status then gives the transfer's row no name.
  picked?: { name: string; count: number } | null;
}

function nativeTransferId(): string {
  const random = globalThis.crypto?.randomUUID?.();
  return random ? `native-${random}` : `native-${Date.now()}-${Math.random().toString(16).slice(2)}`;
}

/// The row name a selection gives, or null when it names none. A selection
/// of any other shape reads as absent, so a change on the wire leaves the row
/// unnamed instead of naming it wrongly.
function pickedUploadName(picked: NativeTransferStatus["picked"]): string | null {
  if (!picked || typeof picked.name !== "string") return null;
  if (!Number.isInteger(picked.count) || picked.count < 1) return null;
  return uploadTransferName(picked.name, picked.count);
}

/// Poll the desktop's status of `nativeId` into the progress of `transferId`
/// until the returned stop runs. `onStatus` sees each status the desktop
/// answers; it answers none once the transfer has ended.
function pollNativeProgress(
  nativeId: string,
  transferId: string,
  onStatus?: (status: NativeTransferStatus) => void,
): () => void {
  let stopped = false;
  let polling = false;
  const poll = async (): Promise<void> => {
    if (stopped || polling) return;
    polling = true;
    try {
      const status = await tauriInvoke<NativeTransferStatus | null>(
        "native_transfer_status",
        { transferId: nativeId },
      );
      if (status) {
        const fraction =
          status.total !== null && status.total > 0
            ? Math.min(1, status.loaded / status.total)
            : null;
        setTransferProgress(transferId, fraction);
        onStatus?.(status);
      }
    } catch {
      // The main invoke owns the error surface. A missed progress poll is
      // harmless and must not fail an otherwise healthy transfer.
    } finally {
      polling = false;
    }
  };
  void poll();
  const timer = window.setInterval(() => void poll(), 100);
  return () => {
    stopped = true;
    window.clearInterval(timer);
  };
}

/// Desktop-native download for the inspector's Download button. Rust performs
/// the authenticated same-origin request and streams it to a temp file; the
/// webview sees only bounded progress snapshots and the final saved path.
///
/// `url` is the absolute tokenized download URL (the caller computes it
/// from `api.downloadUrl(path)` resolved against `window.location`).
/// `filename` is the suggested name (the FileTree `downloadFilename`).
/// Resolves to the saved absolute path on success; rejects on error.
/// The store carries progress / cancel / savedPath / error so the
/// inspector can render the indicator without re-deriving anything.
export async function runDesktopDownload(
  url: string,
  filename: string,
  source: TransferSource | null = null,
): Promise<string> {
  if (!isTauriDesktop()) {
    throw new Error("runDesktopDownload called outside chan-desktop");
  }
  const nativeId = nativeTransferId();
  const cancel = (): void => {
    void tauriInvoke<boolean>("cancel_native_transfer", { transferId: nativeId });
  };
  const xferId = beginTransfer({
    kind: "download",
    filename,
    cancel,
    source,
  });
  let stopProgress: (() => void) | null = null;
  try {
    if (!(await waitForTransferSlot(xferId))) {
      throw new Error("download cancelled");
    }
    stopProgress = pollNativeProgress(nativeId, xferId);
    const saved = await tauriInvoke<{ path: string }>("download_file_native", {
      transferId: nativeId,
      url,
      filename,
    });
    finishTransfer(xferId, saved.path);
    return saved.path;
  } catch (err) {
    const message = errorText(err);
    if (message.includes("download cancelled")) cancelTransfer(xferId);
    else {
      const retry = source
        ? () => {
            void runDesktopDownload(url, filename, source).catch(() => {});
          }
        : null;
      failTransfer(xferId, message, retry);
    }
    throw err instanceof Error ? err : new Error(message);
  } finally {
    stopProgress?.();
  }
}

export interface NativeUploadedFile {
  path: string;
  size: number;
}

/// The name a stored upload has, read off the path the server answers for
/// it: a workspace path, or a host path, which a Windows server spells with
/// `\`. The server stores an upload under a name that holds neither
/// separator, so the text after the last of either is that name.
function storedUploadName(path: string): string {
  return path.slice(Math.max(path.lastIndexOf("/"), path.lastIndexOf("\\")) + 1);
}

/// What a desktop upload's refusal says: its reason, the row name of what was
/// picked when the desktop says so, and whether it is a cancel. Asked for a
/// named failure, the desktop answers `{ message, cancelled?, picked? }` once
/// the transfer is registered, and only its own cancel sets `cancelled`, so a
/// server reason that mentions a cancel stays a failure. A desktop that
/// predates the request, and any failure before the registration, answer the
/// bare reason, and an older desktop says a cancel by that reason alone.
function nativeUploadFailure(error: unknown): {
  message: string;
  picked: string | null;
  cancelled: boolean;
} {
  if (error !== null && typeof error === "object" && !(error instanceof Error)) {
    const failure = error as {
      message?: unknown;
      cancelled?: unknown;
      picked?: NativeTransferStatus["picked"];
    };
    if (typeof failure.message === "string") {
      return {
        message: failure.message,
        picked: pickedUploadName(failure.picked),
        cancelled: failure.cancelled === true,
      };
    }
  }
  const message = errorText(error);
  return { message, picked: null, cancelled: message.includes("upload cancelled") };
}

/// The error a cancelled desktop upload rejects with, named as a browser
/// upload's abort is, so a caller tells a cancel from a failure the same way
/// on both.
function desktopUploadCancelled(): Error {
  const error = new Error("upload cancelled");
  error.name = "AbortError";
  return error;
}

/// Desktop-native upload: Rust raises the native picker and streams the picked
/// files to the server, so the page never holds their paths or bytes.
///
/// The transfer row exists from the call on, while the picker is still open,
/// so the window's close guard covers the whole operation. The row offers its
/// Cancel once the picker has returned: the desktop cannot close an open
/// native dialog, and a file picked in one after a cancel would be dropped
/// without a word.
/// `name` is the row's display name when the caller knows it beforehand, as
/// a replace knows its target; it is a file's name and never a sentence. With
/// null the picked files name the row: the desktop's status says what they
/// are once it has validated them, and the upload's own answer, or its
/// failure, names a row that ended before a status reached the page.
///
/// Resolves to the files the server stored, empty when the picker was
/// dismissed, which leaves no row; rejects with an `AbortError` for a cancel
/// and with the desktop's reason for a failure.
export async function runDesktopUpload(
  target: { dir?: string; path?: string; multiple: boolean },
  name: string | null,
  root?: TransferRoot,
  filesApp = true,
): Promise<NativeUploadedFile[]> {
  if (!isTauriDesktop()) {
    throw new Error("runDesktopUpload called outside chan-desktop");
  }
  const nativeId = nativeTransferId();
  const cancel = (): void => {
    void tauriInvoke<boolean>("cancel_native_transfer", { transferId: nativeId });
  };
  const xferId = beginTransfer({ kind: "upload", filename: name, cancel, picking: true });
  let stopProgress: (() => void) | null = null;
  try {
    if (!(await waitForTransferSlot(xferId))) return [];
    stopProgress = pollNativeProgress(nativeId, xferId, (status) => {
      const picked = pickedUploadName(status.picked);
      if (picked !== null || status.total !== null) transferFilesPicked(xferId, picked);
    });
    // Files pickers need the route that supports Replace and rejects links.
    // Terminal uploads retain the transfer route's linked-directory support.
    const url = new URL(
      withTokenQuery(`/api/fs/upload${transferSuffix(root, filesApp)}`),
      window.location.href,
    ).toString();
    const uploaded = await tauriInvoke<NativeUploadedFile[]>("upload_files_native", {
      transferId: nativeId,
      url,
      target: root === "filesystem" ? { ...target, root } : target,
      namedFailure: true,
    });
    if (uploaded.length === 0) {
      // A picker closed without a choice transferred nothing, and a browser
      // picker's dismissal leaves no row either.
      dismissTransfer(xferId);
      return [];
    }
    // A short upload ends between two polls, before any status named it.
    transferFilesPicked(
      xferId,
      uploadTransferName(storedUploadName(uploaded[0]!.path), uploaded.length),
    );
    finishTransfer(xferId);
    return uploaded;
  } catch (err) {
    const failure = nativeUploadFailure(err);
    // A failure soon after the pick can end the upload before a status poll
    // read the selection; the failure names the row then.
    if (failure.picked !== null) transferFilesPicked(xferId, failure.picked);
    if (failure.cancelled) {
      cancelTransfer(xferId);
      throw desktopUploadCancelled();
    }
    failTransfer(xferId, failure.message);
    throw err instanceof Error ? err : new Error(failure.message);
  } finally {
    stopProgress?.();
  }
}

/// Save SPA-generated bytes (for example, a rendered PDF) through a bounded
/// 64 KiB IPC chunk sink. The full byte array never becomes one IPC payload.
export async function saveBytesToDownloads(
  bytes: Uint8Array,
  filename: string,
): Promise<string> {
  if (!isTauriDesktop()) {
    throw new Error("saveBytesToDownloads called outside chan-desktop");
  }
  let handle: string | null = null;
  let cancelled = false;
  const cancel = (): void => {
    cancelled = true;
    if (handle) void tauriInvoke<boolean>("cancel_generated_download", { handle });
  };
  const xferId = beginTransfer({ kind: "download", filename, cancel });
  try {
    if (!(await waitForTransferSlot(xferId))) {
      throw new Error("download cancelled");
    }
    const begun = await tauriInvoke<{ handle: string }>("begin_generated_download", {
      filename,
    });
    handle = begun.handle;
    for (let offset = 0; offset < bytes.length; offset += 64 * 1024) {
      if (cancelled) throw new Error("download cancelled");
      const chunk = bytes.subarray(offset, Math.min(bytes.length, offset + 64 * 1024));
      await tauriInvoke<void>("append_generated_download", {
        handle,
        bytes: [...chunk],
      });
      setTransferProgress(xferId, bytes.length > 0 ? (offset + chunk.length) / bytes.length : 1);
    }
    if (cancelled) throw new Error("download cancelled");
    const saved = await tauriInvoke<{ path: string }>("finish_generated_download", {
      handle,
    });
    handle = null;
    finishTransfer(xferId, saved.path);
    return saved.path;
  } catch (err) {
    if (handle) await tauriInvoke<boolean>("cancel_generated_download", { handle }).catch(() => {});
    const message = errorText(err);
    if (message.includes("download cancelled")) cancelTransfer(xferId);
    else failTransfer(xferId, message);
    throw err instanceof Error ? err : new Error(message);
  }
}
