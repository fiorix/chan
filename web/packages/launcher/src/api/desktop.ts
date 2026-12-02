/// Runtime detection + Tauri event and IPC bridge for the launcher SPA.
///
/// The launcher ships as a browser SPA (served by chan-server over HTTP) and, on
/// desktop and mobile loopback surfaces, inside a Tauri webview. It uses the
/// global Tauri API (`window.__TAURI__` / `window.__TAURI_INTERNALS__`); the
/// launcher has no `@tauri-apps/api` dependency.

import type { WindowRecord } from "./library";

type UnlistenFn = () => void;

interface TauriEvent<T> {
  payload: T;
}

interface TauriEventApi {
  listen<T>(event: string, handler: (e: TauriEvent<T>) => void): Promise<UnlistenFn>;
}

interface TauriCoreApi {
  invoke<T = unknown>(cmd: string, args?: unknown): Promise<T>;
}

type TauriWindow = Window &
  typeof globalThis & {
    __CHAN_LAUNCHER_WINDOW__?: { windowId: string; libraryId: string | null };
    __TAURI__?: { event?: TauriEventApi; core?: TauriCoreApi; invoke?: TauriCoreApi["invoke"] };
    __TAURI_INTERNALS__?: { invoke?: TauriCoreApi["invoke"] };
  };

interface NativeVocabulary {
  version: string;
  build: string;
  commands: string[];
}

function resolveTauriInvoke(): TauriCoreApi["invoke"] | null {
  const w = window as TauriWindow;
  return w.__TAURI_INTERNALS__?.invoke ?? w.__TAURI__?.core?.invoke ?? w.__TAURI__?.invoke ?? null;
}

/** True when a Tauri IPC invoke bridge is exposed on the window. */
export function hasTauriInvoke(): boolean {
  return resolveTauriInvoke() !== null;
}

/** The native panel's host, independent of focus and of the displayed card. */
export function isLauncherHost(record: WindowRecord): boolean {
  const host = (window as TauriWindow).__CHAN_LAUNCHER_WINDOW__;
  return !!host && host.windowId === record.window_id &&
    (host.libraryId === null ? record.control === true : host.libraryId === record.library_id);
}

/// True only when running inside chan-desktop's Tauri webview WITH the global
/// event API available. The launcher needs the event bridge specifically, so
/// this gates on `__TAURI__.event.listen` (a plain browser has neither).
export function hasTauriEvents(): boolean {
  return typeof (window as TauriWindow).__TAURI__?.event?.listen === "function";
}

/** Return from a native Computers/Gateways panel to its host pane. */
export async function hideLauncherPanel(): Promise<void> {
  await tauriInvoke("toggle_launcher_panel");
}

/// Subscribe to a Tauri backend event, delivering its payload to `handler`.
/// Resolves to an unlisten handle (a no-op off-desktop). Best-effort: a missing
/// bridge or a failed `listen` degrades to a no-op so the launcher boot path
/// never breaks on a non-desktop surface.
export async function onTauriEvent<T>(
  event: string,
  handler: (payload: T) => void,
): Promise<UnlistenFn> {
  const api = (window as TauriWindow).__TAURI__?.event;
  if (!api?.listen) return () => {};
  try {
    return await api.listen<T>(event, (e) => handler(e.payload));
  } catch (err) {
    console.warn(`onTauriEvent(${event}) failed:`, err);
    return () => {};
  }
}

async function tauriInvoke<T>(cmd: string, args?: unknown): Promise<T> {
  const invoke = resolveTauriInvoke();
  if (!invoke) throw new Error(`tauriInvoke(${cmd}): not running under Tauri`);
  return (await invoke(cmd, args)) as T;
}

let cachedVocabInvoke: TauriCoreApi["invoke"] | null = null;
let cachedVocab: Promise<Set<string> | null> | null = null;

/** Query the host's advertised IPC command set once per invoke bridge.
 *  A desktop panel or older build that does not expose `native_vocabulary`
 *  resolves to `null` (and does not cache failures so a later retry can probe
 *  again). */
async function launcherVocabulary(): Promise<Set<string> | null> {
  const invoke = resolveTauriInvoke();
  if (!invoke) return null;
  if (cachedVocabInvoke === invoke && cachedVocab !== null) return cachedVocab;
  cachedVocabInvoke = invoke;
  const pending = (async (): Promise<Set<string> | null> => {
    try {
      const vocab = await tauriInvoke<NativeVocabulary>("native_vocabulary");
      if (!vocab || !Array.isArray(vocab.commands)) return null;
      return new Set(vocab.commands);
    } catch {
      if (cachedVocabInvoke === invoke) cachedVocab = null;
      return null;
    }
  })();
  cachedVocab = pending;
  return pending;
}

export function resetLauncherVocabularyForTests(): void {
  cachedVocabInvoke = null;
  cachedVocab = null;
}

/** True when the hosting Tauri shell advertises `mobile_recover_connection`. */
export async function hasMobileRecovery(): Promise<boolean> {
  const vocab = await launcherVocabulary();
  return vocab?.has("mobile_recover_connection") === true;
}

/** Outcome returned by `mobile_recover_connection` on resolution. Any resolved
 *  outcome (`"recovered"` or `"tooSoon"`) proceeds; only a rejection stops the
 *  caller and surfaces why. */
export interface MobileRecoverResult {
  outcome: "recovered" | "tooSoon";
}

/** Ask the mobile core to recover local listeners, proxy, and gateways via
 *  Tauri IPC (which does not depend on the loopback HTTP listener). Returns
 *  `true` when invoked and resolved (`recovered` or `tooSoon`), `false` when
 *  the host does not advertise it, and throws only when recovery rejects. */
export async function recoverMobileConnection(): Promise<boolean> {
  if (!(await hasMobileRecovery())) return false;
  await tauriInvoke<MobileRecoverResult | void>("mobile_recover_connection");
  return true;
}

/** Reload the Computers screen. On mobile, runs `mobile_recover_connection`
 *  first and propagates any explicit recovery failure without falling through
 *  to a doomed `window.location.reload()`. Under Tauri, invokes `reload_window`
 *  with a `window.location.reload()` fallback for browsers or older hosts. */
export async function reloadLauncher(): Promise<void> {
  if (hasTauriInvoke()) {
    await recoverMobileConnection();
    try {
      await tauriInvoke("reload_window");
      return;
    } catch (err) {
      console.warn("reloadLauncher: reload_window IPC failed, falling back", err);
    }
  }
  window.location.reload();
}

/// Restart chan-desktop after an updater install. The narrow app command is
/// granted through `launcher-update.json`, not through the broad process plugin.
export async function restartDesktopAfterUpdate(): Promise<void> {
  await tauriInvoke("restart_desktop_after_update");
}

/// Ask chan-desktop to run its normal confirm-then-quit path. Exposed only to
/// the loopback launcher capability, never to an untrusted browser origin.
export async function requestDesktopQuit(): Promise<void> {
  await tauriInvoke("request_app_quit");
}
