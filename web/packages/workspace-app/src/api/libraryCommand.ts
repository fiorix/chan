// Browser command-launcher access to the ONE chan-library that serves this
// window. The tenant bearer may mint only a short-lived capability bound to the
// invoking window's live /ws presence. The capability and its snapshots stay in
// module memory: launcher drafts persist across reload, authority does not.

import type { WindowPageCheck } from "@chan/web-shared/window-page";
import { sessionWindowId } from "./client";
import { ApiError, readApiError } from "./errors";
import { chanFetch, requestRoot, rootPath } from "./transport";
import type { ScopedWorkspaceStatus } from "./workspaceStatus";

export type ScopedWindowKind = "terminal" | "workspace";

export interface ScopedLibraryWindow {
  window_id: string;
  kind: ScopedWindowKind;
  title: string;
  ordinal: number;
  label: string;
  workspace_path: string | null;
  connected: boolean;
  /** The holder tags that have a live socket for this window, sorted and
   * distinct. A library that does not count holders leaves it out. */
  holders?: string[];
  hidden: boolean;
  control: boolean;
  /** A window of a tmux control-mode connection: minted buried, never saved. */
  tmux: boolean;
  /** Mint affinity. An older scoped server omits this, leaving it unknown. */
  origin?: "native" | "browser";
  /** False when this host sees the window through a devserver feed alone. */
  managed?: boolean;
  /** Same-origin redirect that revalidates the capability before attaching. */
  launch_path: string;
}

export interface ScopedLibraryWorkspace {
  workspace_id: string;
  path: string;
  label: string;
  on: boolean;
  status: ScopedWorkspaceStatus;
  /** Short human reason behind `status`, present only for `error` and
   * `unavailable`. */
  error?: string;
  library_id: string | null;
  devserver_id: string | null;
  prefix: string;
}

export interface ScopedLibrarySnapshot {
  library_id: string;
  windows: ScopedLibraryWindow[];
  workspaces: ScopedLibraryWorkspace[];
}

export type ScopedLibraryAction =
  | { action: "new_terminal" }
  | { action: "new_workspace_window"; workspace_id: string }
  | { action: "set_window_visibility"; window_id: string; hidden: boolean }
  | { action: "close_window"; window_id: string };

interface MintedLibraryCommandCapability {
  token: string;
  expires_in_seconds: number;
}

export interface ScopedLibraryActionResult {
  window?: ScopedLibraryWindow;
}

let capability: MintedLibraryCommandCapability | null = null;
let mintInFlight: Promise<MintedLibraryCommandCapability> | null = null;

function tenantPrefix(): string {
  if (typeof document === "undefined") return "";
  return document.querySelector('meta[name="chan-prefix"]')?.getAttribute("content")?.trim() ?? "";
}

function pause(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

async function mintCapability(): Promise<MintedLibraryCommandCapability> {
  // The app's main /ws may still be opening when the user invokes the launcher
  // immediately after load. Retry only that expected liveness race.
  const delays = [0, 100, 300, 800];
  let lastError: unknown;
  for (const delay of delays) {
    if (delay) await pause(delay);
    try {
      return await requestRoot<MintedLibraryCommandCapability>(
        "POST",
        "/api/library/command-capabilities",
        { window_id: sessionWindowId(), tenant_prefix: tenantPrefix() },
      );
    } catch (error) {
      lastError = error;
      if (!(error instanceof ApiError) || error.status !== 403) throw error;
    }
  }
  throw lastError;
}

async function ensureCapability(): Promise<MintedLibraryCommandCapability> {
  if (capability) return capability;
  if (!mintInFlight) {
    mintInFlight = mintCapability()
      .then((minted) => {
        capability = minted;
        return minted;
      })
      .finally(() => {
        mintInFlight = null;
      });
  }
  return mintInFlight;
}

function capabilityPath(token: string, suffix = ""): string {
  return `/api/library/command-capabilities/${encodeURIComponent(token)}${suffix}`;
}

function capabilityRejected(error: unknown): boolean {
  return error instanceof ApiError && (error.status === 401 || error.status === 410);
}

async function withCapability<T>(
  use: (minted: MintedLibraryCommandCapability) => Promise<T>,
): Promise<T> {
  let minted = await ensureCapability();
  try {
    return await use(minted);
  } catch (error) {
    if (!capabilityRejected(error)) throw error;
    capability = null;
    minted = await ensureCapability();
    return use(minted);
  }
}

export function loadScopedLibrarySnapshot(signal?: AbortSignal): Promise<ScopedLibrarySnapshot> {
  return withCapability((minted) =>
    requestRoot<ScopedLibrarySnapshot>("GET", capabilityPath(minted.token), undefined, signal),
  );
}

/** How many live terminal sessions a window of this library owns, or `null`
 * when the server states no figure. Read at confirm time rather than off the
 * polled snapshot, so a close confirmation names the count as it is when the
 * user is asked. The capability may ask only about windows it may also close,
 * so a control terminal or a window of another library answers an error. */
export async function loadScopedWindowLiveTerminals(
  windowId: string,
): Promise<number | null> {
  return withCapability(async (minted) => {
    const body = await requestRoot<{ count: number | null }>(
      "GET",
      capabilityPath(minted.token, `/windows/${encodeURIComponent(windowId)}/live-terminals`),
    );
    return body.count;
  });
}

export function runScopedLibraryAction(
  action: ScopedLibraryAction,
): Promise<ScopedLibraryActionResult | undefined> {
  return withCapability((minted) =>
    requestRoot<ScopedLibraryActionResult | undefined>(
      "POST",
      capabilityPath(minted.token, "/actions"),
      action,
    ),
  );
}

/** Best-effort discard of THIS window's library record without liveness-backoff
 * delays, for a browser or fallback mobile close that is tearing down now.
 * When `timeoutMs` is given, the whole mint + close sequence shares that single
 * deadline so an offline server cannot stall the caller. */
export async function closeCurrentLibraryWindow(options?: { timeoutMs?: number }): Promise<void> {
  const windowId = sessionWindowId();
  if (!windowId) return;
  const timeoutMs = options?.timeoutMs;
  const bounded = typeof timeoutMs === "number" && Number.isFinite(timeoutMs) && timeoutMs > 0;
  const controller = bounded ? new AbortController() : null;
  let timer: ReturnType<typeof setTimeout> | null = null;
  const deadline = controller
    ? new Promise<void>((resolve) => {
        timer = setTimeout(() => {
          controller.abort();
          resolve();
        }, timeoutMs);
      })
    : null;
  const action: ScopedLibraryAction = { action: "close_window", window_id: windowId };
  const postRoot = <T>(path: string, body: unknown): Promise<T> =>
    controller
      ? requestRoot<T>("POST", path, body, controller.signal, timeoutMs)
      : requestRoot<T>("POST", path, body);
  const mintOnce = (): Promise<MintedLibraryCommandCapability> =>
    postRoot<MintedLibraryCommandCapability>(
      "/api/library/command-capabilities",
      { window_id: windowId, tenant_prefix: tenantPrefix() },
    );
  const run = (async () => {
    try {
      let minted = capability;
      if (!minted) {
        minted = await mintOnce();
        capability = minted;
      }
      try {
        await postRoot(capabilityPath(minted.token, "/actions"), action);
      } catch (error) {
        if (controller?.signal.aborted || !capabilityRejected(error)) return;
        capability = null;
        minted = await mintOnce();
        capability = minted;
        await postRoot(capabilityPath(minted.token, "/actions"), action);
      }
    } catch {
      /* Unregistered browser tabs or standalone servers without a library ignore. */
    }
  })();
  try {
    if (deadline) {
      await Promise.race([run, deadline]);
    } else {
      await run;
    }
  } finally {
    if (timer !== null) clearTimeout(timer);
  }
}

/** A launch path carries its own capability. Follow its redirect to check the
 * tenant page without minting another capability or consuming the HTML body. */
export const checkScopedWindowPage: WindowPageCheck = async (url, signal) => {
  const response = await chanFetch(rootPath(url), {
    method: "GET", cache: "no-store", redirect: "follow", signal,
  });
  return { response, readRefusal: () => readApiError(response) };
};

/** Drop authority after a definitive liveness/auth failure or in tests. */
export function resetScopedLibraryCapability(): void {
  capability = null;
  mintInFlight = null;
}
