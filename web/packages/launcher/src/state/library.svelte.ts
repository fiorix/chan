// The launcher's reactive view of the library: the workspace registry, the
// devserver registry, and the live window feed. Mutations go through the
// backend and re-list the affected registry so the UI matches the server of
// record; the window feed updates from the watch subscription.

import { backend } from "../api/backend";
import { recoverMobileConnection } from "../api/desktop";
import { ApiError } from "../api/library";
import type {
  DevserverEntry,
  DevserverInput,
  GatewayEntry,
  GatewayInput,
  TmuxConnectionEntry,
  TmuxRequest,
  WindowRecord,
  WorkspaceEntry,
} from "../api/library";
import { selfManagedWindows } from "./capabilities";
import { demoState } from "./demo.svelte";
import { coalescedLiveRefresh } from "./liveRefresh";
import { pushLocalError } from "./notices.svelte";
import { beginPending, clearPending, dsKey, reconcile, servedKey, wsKey } from "./pending.svelte";
import { closeWindowRecord, reconcileWindows } from "./windowManager.svelte";

interface LibraryState {
  workspaces: WorkspaceEntry[];
  devservers: DevserverEntry[];
  gateways: GatewayEntry[];
  windows: WindowRecord[];
  // The live tmux control-mode connections from the watch feed, one record
  // each; the Computers deck deals each as a card over the rows it owns.
  tmuxConnections: TmuxConnectionEntry[];
  // Per-tenant leadership from the watch feed: prefix -> leader window_id. Empty
  // (leaderless) when the tenant has no live leader. Correlated against this
  // launcher's window handles to gate leader-only create controls.
  leaders: Record<string, string>;
  loading: boolean;
  // Whether the library has been read once: the registries have answered a
  // load, with rows or with an error, and the window feed has delivered a
  // frame or could not start. Until then an empty list means not read yet,
  // not empty, so what names an object waits before it concludes the object
  // is gone.
  loaded: boolean;
  error: string | null;
  // True once a loopback/network fetch failed to reach the server (WebKit
  // "Load failed", Chromium "Failed to fetch", Firefox NetworkError). Drives a
  // single disconnected banner with Retry and Reload instead of popping one
  // raw error bubble per click.
  disconnected: boolean;
  retrying: boolean;
  disconnectError: string | null;
}

export const library = $state<LibraryState>({
  workspaces: [],
  devservers: [],
  gateways: [],
  windows: [],
  tmuxConnections: [],
  leaders: {},
  loading: false,
  loaded: false,
  error: null,
  disconnected: false,
  retrying: false,
  disconnectError: null,
});

// The two answers `library.loaded` waits for. `stopWatching` ends a reading,
// so the load that follows it starts another.
let registriesAnswered = false;
let feedAnswered = false;

function noteAnswered(): void {
  library.loaded = registriesAnswered && feedAnswered;
}

let unwatch: (() => void) | null = null;
let removeVisibilityResync: (() => void) | null = null;
let workspacePoll: ReturnType<typeof setInterval> | null = null;
// Foreign writer locks can change without a window-feed event. Listing probes
// them again; two seconds is the refresh budget for those external changes
// while visible, alongside immediate feed refreshes for host-owned transitions.
const WORKSPACE_POLL_MS = 2000;

const TRANSPORT_DISCONNECT_PATTERN =
  /^(?:load failed|failed to fetch|networkerror\b|network request failed|the internet connection appears to be offline)/i;

function errorText(e: unknown): string {
  return e instanceof Error ? e.message : String(e);
}

/** True when `e` represents a rejected `fetch` that never reached the server
 *  (WebKit "Load failed", Chromium "Failed to fetch", Firefox NetworkError, or
 *  a command wrapper carrying one). HTTP `ApiError` responses from a live
 *  server always return false. */
export function isTransportDisconnectError(e: unknown): boolean {
  if (e instanceof ApiError) return false;
  if (e instanceof Error && "cause" in e && isTransportDisconnectError((e as { cause?: unknown }).cause)) {
    return true;
  }
  const text = errorText(e).trim();
  if (!text) return false;
  if (TRANSPORT_DISCONNECT_PATTERN.test(text)) return true;
  const wrapped = text.indexOf(": ");
  if (wrapped >= 0 && TRANSPORT_DISCONNECT_PATTERN.test(text.slice(wrapped + 2).trim())) {
    return true;
  }
  return false;
}

export function clearDisconnected(): void {
  library.disconnected = false;
  library.disconnectError = null;
}

/** Surface a failed action as a corner notice bubble, except transport-level
 *  fetch failures while disconnected, which enter the single disconnected
 *  state instead of popping one raw "Load failed" / "Failed to fetch" dialog
 *  on every click. The real error is always kept in the console log. */
export function reportError(e: unknown): void {
  if (isTransportDisconnectError(e)) {
    console.error("[chan-launcher] connection lost:", e);
    library.disconnected = true;
    return;
  }
  library.error = errorText(e);
  pushLocalError(errorText(e));
}

export function clearError(): void {
  library.error = null;
}

/** Attempt recovery from the disconnected state. On mobile, invokes the core's
 *  idempotent `mobile_recover_connection` IPC first (which does not use the
 *  loopback HTTP socket), then reloads the registries. */
export async function retryConnection(): Promise<void> {
  if (library.retrying) return;
  library.retrying = true;
  library.disconnectError = null;
  try {
    try {
      await recoverMobileConnection();
    } catch (e) {
      console.error("[chan-launcher] mobile recovery failed:", e);
      library.disconnected = true;
      library.disconnectError = errorText(e);
      return;
    }
    await loadLibrary();
  } finally {
    library.retrying = false;
  }
}

// Build the per-row status map the pending bridge reconciles against (the same
// keys the action handlers + the spinner UI use), then drop any bridge marker
// whose row's status has moved off its pre-click state (the backend transition
// landed), is gone, or has backstopped. Called after every registry refresh +
// on loadLibrary, so once the backend `status` arrives it drives the spinner.
// A devserver waiting on a browser sign-in reports the synthetic
// "pending_signin" state: its wire status stays `disconnected` (waiting is a
// row state, not a connection state), but the bridge must read the hand-off
// as a state move so the click marker clears the moment the waiting row
// appears instead of spinning out its backstop.
function reconcilePending(): void {
  const current: Record<string, string> = {};
  for (const w of library.workspaces) {
    const key = w.devserver_id === null ? wsKey(w.workspace_id) : servedKey(w.devserver_id, w.prefix);
    current[key] = w.status;
  }
  for (const d of library.devservers) {
    current[dsKey(d.id)] = d.pending_signin ? "pending_signin" : d.status;
  }
  reconcile(current);
}

function ensureWindowFeed(): void {
  if (unwatch) return;
  try {
    unwatch = backend.watchWindows((set) => {
      library.windows = set.windows;
      library.tmuxConnections = set.tmux_connections ?? [];
      library.leaders = set.leaders ?? {};
      clearDisconnected();
      feedAnswered = true;
      noteAnswered();
      // On a self-managed surface, reconcile the window.open handle map against
      // the feed (close handles for discarded records, flag orphans). Inert on
      // desktop (bridge-driven, no browser-origin records) and in the demo.
      if (selfManagedWindows) reconcileWindows(set);
      // The feed also fires on workspace mount/unmount (chan serve / on / off),
      // on a devserver connect/disconnect (its windows enter/leave + its
      // served-workspace rows merge in/out, and its `connected` flag flips),
      // and on every gateway mutation (the desktop signals the library change
      // on add/remove/connect/cascade/roster diff), so re-fetch all three
      // registries to reflect the new state live.
      void refreshWorkspacesLive();
      void refreshDevserversLive();
      void refreshGatewaysLive();
    });
  } catch {
    // The window feed is best-effort: a host without WebSocket or a failed
    // connection must not break loading the registries. No frame will come,
    // so nothing waits for one.
    feedAnswered = true;
    noteAnswered();
  }
  installVisibilityResync();
  startWorkspacePolling();
}

/** Load both registries and subscribe to the window feed (idempotent watch). */
export async function loadLibrary(): Promise<void> {
  library.loading = true;
  library.error = null;
  // Start the window feed before registry restoration. Local terminal creation
  // uses the window API and should remain responsive while workspace listing is
  // slow or rebuilding.
  ensureWindowFeed();
  try {
    const [workspaces, devservers, gateways] = await Promise.all([
      backend.listWorkspaces(),
      backend.listDevservers(),
      backend.listGateways(),
    ]);
    library.workspaces = workspaces;
    library.devservers = devservers;
    library.gateways = gateways;
    clearDisconnected();
    // On mount/reload: clear any persisted marker the real state already
    // satisfies (the op finished while we were away), so the spinner picks up
    // the latest state and only survives for rows still genuinely in-flight.
    reconcilePending();
  } catch (e) {
    reportError(e);
  } finally {
    library.loading = false;
    registriesAnswered = true;
    noteAnswered();
  }
}

export function stopWatching(): void {
  unwatch?.();
  unwatch = null;
  registriesAnswered = false;
  feedAnswered = false;
  noteAnswered();
  clearDisconnected();
  library.retrying = false;
  removeVisibilityResync?.();
  removeVisibilityResync = null;
  stopWorkspacePolling();
}

/** Re-read the authoritative registries (best-effort, coalesced). The launcher
 * runs this when it regains visibility/focus so a change missed while the window
 * was hidden (the desktop hides, not destroys, the launcher) or the feed socket
 * blipped is corrected without user action or an additional server endpoint. */
export function resync(): void {
  void refreshWorkspacesLive();
  void refreshDevserversLive();
  void refreshGatewaysLive();
}

// Resync whenever the launcher becomes visible / focused again. The window feed's
// reconnect already heals a dropped socket; this additionally covers a frame
// missed while the socket was alive and the time the launcher spent hidden.
function installVisibilityResync(): void {
  if (removeVisibilityResync || typeof document === "undefined") return;
  const onVisible = (): void => {
    if (document.visibilityState === "visible") resync();
  };
  document.addEventListener("visibilitychange", onVisible);
  window.addEventListener("focus", resync);
  removeVisibilityResync = () => {
    document.removeEventListener("visibilitychange", onVisible);
    window.removeEventListener("focus", resync);
  };
}

function startWorkspacePolling(): void {
  if (demoState.enabled || workspacePoll !== null || typeof document === "undefined") return;
  workspacePoll = setInterval(() => {
    if (document.visibilityState !== "visible") return;
    void refreshWorkspacesLive();
    // Tunnel state changes without a registry mutation or window-feed push.
    if (library.gateways.some((gateway) => gateway.wireguard || gateway.wireguard_status || gateway.wireguard_enrolled || gateway.wireguard_ingresses?.length)) {
      void refreshGatewaysLive();
    }
    // A devserver's change of face reaches the window feed as a library
    // change, but its reply times, samples, last contact and the start of
    // a wait change with no push, so the rows are re-listed while one has
    // a reading.
    if (library.devservers.some((ds) => (ds.connection_health ?? null) !== null)) {
      void refreshDevserversLive();
    }
  }, WORKSPACE_POLL_MS);
  (workspacePoll as { unref?: () => void }).unref?.();
}

function stopWorkspacePolling(): void {
  if (workspacePoll === null) return;
  clearInterval(workspacePoll);
  workspacePoll = null;
}

/// Replace one workspace row in place, or append it when the list has not
/// caught up yet.
///
/// Identity is the same pair `reconcilePending` keys on, and `workspace_id`
/// alone is not it: a served row's id is its mount prefix without the slash
/// (the desktop's `to_launcher_workspace`), so the same checkout served by two
/// devservers gives two rows one id, and only `devserver_id` tells them apart.
/// A local row carries `devserver_id: null`, so the pair is total.
function sameRow(a: WorkspaceEntry, b: WorkspaceEntry): boolean {
  return a.devserver_id === b.devserver_id && a.workspace_id === b.workspace_id;
}

function applyWorkspaceRow(row: WorkspaceEntry): void {
  const at = library.workspaces.findIndex((w) => sameRow(w, row));
  if (at < 0) {
    library.workspaces = [...library.workspaces, row];
    return;
  }
  const next = [...library.workspaces];
  next[at] = row;
  library.workspaces = next;
}

// Feed events and mutation completions share one ordered refresh. A request
// during a fetch queues a fresh snapshot, and mutation callers await it so
// their completion and pending markers reflect the updated registry.
let workspaceRefresh: Promise<void> | null = null;
let workspaceRefreshPending = false;

async function refreshWorkspaces(): Promise<void> {
  if (workspaceRefresh) {
    workspaceRefreshPending = true;
    return workspaceRefresh;
  }
  workspaceRefresh = (async () => {
    try {
      do {
        workspaceRefreshPending = false;
        library.workspaces = await backend.listWorkspaces();
      } while (workspaceRefreshPending);
      reconcilePending();
    } finally {
      workspaceRefresh = null;
    }
  })();
  return workspaceRefresh;
}

async function refreshWorkspacesLive(): Promise<void> {
  try {
    await refreshWorkspaces();
  } catch {
    // Best-effort: a failed live re-fetch must not tear down the feed.
  }
}

async function refreshDevservers(): Promise<void> {
  library.devservers = await backend.listDevservers();
  reconcilePending();
}

// The live devserver re-fetch the window-watch feed drives, mirroring
// refreshWorkspacesLive: a connect/disconnect flips `connected` (Connect vs
// Disconnect) and changes which devservers' workspaces merge into the feed.
// Coalesced + best-effort for the same reasons (no leaked timer; a transient
// list error heals on the next push).
const refreshDevserversLive = coalescedLiveRefresh(async () => {
  library.devservers = await backend.listDevservers();
}, reconcilePending);

async function refreshGateways(): Promise<void> {
  library.gateways = await backend.listGateways();
}

// The live gateway re-fetch the window-watch feed drives, mirroring
// refreshWorkspacesLive/refreshDevserversLive: the desktop signals the library
// change on every gateway mutation (add/remove/connect/cascade/roster diff).
// Coalesced + best-effort for the same reasons.
export const refreshGatewaysLive = coalescedLiveRefresh(async () => {
  library.gateways = await backend.listGateways();
});

export async function addLocalWorkspace(path: string, label?: string): Promise<void> {
  await backend.addLocalWorkspace(path, label);
  await refreshWorkspaces();
}

export async function toggleWorkspace(id: string, on: boolean, force?: boolean): Promise<void> {
  const key = wsKey(id);
  beginPending(key, on ? "on" : "off");
  try {
    await backend.setWorkspaceOn(id, on, force);
  } catch (e) {
    clearPending(key); // stop the spinner; the error surfaces / the confirm opens
    // A refusal can be the first thing that reveals the row was stale: the
    // mount may have been taken by another Chan process, or the workspace
    // unregistered, since the list was fetched. Re-list before the error
    // surfaces so the row behind the bubble is the live one. Best-effort, so a
    // failed re-list cannot replace the error the caller is about to see.
    try {
      await refreshWorkspaces();
    } catch {
      // The next feed push or poll heals the list.
    }
    throw e;
  }
  await refreshWorkspaces(); // reconcile clears the marker once on/off has landed
}

export async function removeWorkspace(id: string, force?: boolean): Promise<void> {
  await backend.removeWorkspace(id, force);
  await refreshWorkspaces();
}

/** Open the desktop's native folder picker for the New-Workspace Folder field;
 * returns the chosen absolute path, or null on cancel / a non-desktop surface.
 * Throws on a real error so the dialog can surface it. */
export async function pickFolder(): Promise<string | null> {
  return (await backend.pickFolder()) ?? null;
}

/** Add (no id) or edit (id) a devserver; an empty `token` on edit is unchanged unless cleared. */
/** Add a devserver, or update `id`, and re-list the registry. Resolves with
 * the saved devserver's id once the re-listed registry holds it. */
export async function saveDevserver(input: DevserverInput, id?: string): Promise<string> {
  const saved = id ? await backend.updateDevserver(id, input) : await backend.addDevserver(input);
  await refreshDevservers();
  return saved.id;
}

export async function removeDevserver(id: string): Promise<void> {
  await backend.removeDevserver(id);
  await refreshDevservers();
}

// The devserver bridge actions are desktop actions: a surface with no desktop
// bridge answers 409. They throw on failure (uniform with the workspace actions,
// so the bulk loop can count per-item failures); the per-row callers catch and
// route the error to the banner via reportError. Connect/disconnect re-list the
// devserver registry so the acting client's Connect/Disconnect flips at once
// (the watch push keeps it live for out-of-band changes); the window-minting
// actions (terminal / open) rely on the watch push alone.

/** Connect a devserver: the desktop runs its connect command and dials the URL.
 * Its windows + served workspaces then appear in the feed via the watch push. */
export async function connectDevserver(id: string): Promise<void> {
  const key = dsKey(id);
  beginPending(key, "connected");
  try {
    await backend.connectDevserver(id);
  } catch (e) {
    clearPending(key);
    throw e;
  }
  await refreshDevservers(); // reconcile clears the marker once connected
}

/** Grant a shared row native access, re-read the authoritative projection, then
 * connect. The ordering is security-sensitive: no pending/connect transition
 * begins until PUT succeeded and the row confirms consent persisted. */
export async function grantNativeTrustAndConnect(id: string): Promise<void> {
  await backend.grantDevserverNativeTrust(id);
  await refreshDevservers();
  const row = library.devservers.find((devserver) => devserver.id === id);
  if (!row || row.native_trust_required) {
    throw new Error("native trust did not persist for this devserver");
  }
  await connectDevserver(id);
}

/** Revoke a shared row's native access. DELETE waits for desktop teardown; the
 * re-list then restores the trust-required state and removes live content. */
export async function revokeDevserverNativeTrust(id: string): Promise<void> {
  await backend.revokeDevserverNativeTrust(id);
  await refreshDevservers();
}

/** Disconnect a devserver: its windows + served-workspace rows leave the feed;
 * the registry entry stays so Connect can redial. */
export async function disconnectDevserver(id: string): Promise<void> {
  const key = dsKey(id);
  beginPending(key, "disconnected");
  try {
    await backend.disconnectDevserver(id);
  } catch (e) {
    clearPending(key);
    throw e;
  }
  await refreshDevservers(); // reconcile clears the marker once disconnected
}

// The gateway actions mirror the devserver ones: uniform throws (bulk loops
// count per-item failures; per-row callers route errors to reportError), and
// an explicit re-list after each op so the acting client flips at once -- the
// watch push keeps it live for desktop-driven changes (sign-in landing,
// roster diffs, cascades).

/** Register a gateway by URL. Save just adds; the first Connect discovers,
 * signs in, and starts the roster poll. */
/** Add a gateway and re-list the registry. Resolves with the new gateway's id
 * once the re-listed registry holds it. */
export async function addGateway(input: GatewayInput): Promise<string> {
  const added = await backend.addGateway(input);
  await refreshGateways();
  return added.id;
}

/** Rename a gateway (label only; the URL is identity and stays fixed --
 * remove + re-add changes the origin). The re-list also refreshes the
 * Computers rows' "via <gateway>" text, which derives from this registry. */
export async function updateGateway(id: string, input: GatewayInput): Promise<string> {
  const updated = await backend.updateGateway(id, input);
  await refreshGateways();
  return updated.id;
}

/** A gateway's row as the registry holds it now, re-listed; undefined when
 * no row has the id. */
export async function currentGateway(id: string): Promise<GatewayEntry | undefined> {
  await refreshGateways();
  return library.gateways.find((gateway) => gateway.id === id);
}

/** Remove a gateway: the desktop cascades its live connections and its
 * synthesized rows leave the feed. */
export async function removeGateway(id: string): Promise<void> {
  await backend.removeGateway(id);
  await refreshGateways();
}

// Keep duplicate activations out until the server's resulting row is visible.
const gatewayConnectsInFlight = new Set<string>();

/** Connect a gateway (desktop action, 409 with no bridge): discovery, the
 * account sign-in when needed, then the roster poll. An activation for an
 * in-flight id resolves immediately without another request. */
export async function connectGateway(id: string): Promise<void> {
  if (gatewayConnectsInFlight.has(id)) return;
  gatewayConnectsInFlight.add(id);
  try {
    await backend.connectGateway(id);
    await refreshGateways();
  } finally {
    gatewayConnectsInFlight.delete(id);
  }
}

/** Disconnect a gateway (desktop action, 409 with no bridge): stops the poll
 * and cascades its roster devservers' connections. */
export async function disconnectGateway(id: string): Promise<void> {
  await backend.disconnectGateway(id);
  await refreshGateways();
}

/** Generate a gateway's WireGuard key (desktop action): resolves with the
 * row, its public key set, after the registry is re-listed. */
export async function generateWireguardKey(id: string): Promise<GatewayEntry> {
  const entry = await backend.generateWireguardKey(id);
  await refreshGateways();
  return entry;
}

/** Open a terminal window on a connected devserver. The window feed updates
 * through the watch subscription, so nothing to refresh here. */
export async function openDevserverTerminal(id: string): Promise<void> {
  await backend.openDevserverTerminal(id);
}

/** Open a window onto a connected devserver's served workspace by its remote
 * path. The window feed updates through the watch subscription. */
export async function openDevserverWorkspace(id: string, path: string, startTerminal = false): Promise<void> {
  await backend.openDevserverWorkspace(id, path, startTerminal);
}

/** Turn a connected devserver's served workspace on/off by its mounted prefix.
 * The merged workspace rows refresh through the watch push (the desktop bridges
 * its workspace-cache change into the library change-signal). An unforced off of
 * a workspace with live terminals throws an `ApiError` the caller maps to a
 * confirm dialog (see `liveTerminalsCount`); `force` retries past it. */
export async function setDevserverWorkspaceOn(
  id: string,
  prefix: string,
  on: boolean,
  force?: boolean,
): Promise<void> {
  const key = servedKey(id, prefix);
  beginPending(key, on ? "on" : "off");
  let answered: WorkspaceEntry | undefined;
  try {
    answered = await backend.setDevserverWorkspaceOn(id, prefix, on, force);
  } catch (e) {
    clearPending(key); // stop the spinner; a 409 live-terminal opens the confirm
    throw e;
  }
  // An `on` answers with the workspace's row, so the mount's state is known
  // here. Apply it before the re-list, so the row updates without waiting on
  // another round trip, and again after, because the list can still be
  // carrying the pre-toggle row and would otherwise regress what the answer
  // already settled. An `off`, and an `on` the desktop could not report a row
  // for, answer 204 and leave the row to the re-list alone.
  if (answered) applyWorkspaceRow(answered);
  // Re-list now rather than wait on the watch push alone: a dropped feed would
  // otherwise strand the served row's marker until the 10s backstop. reconcile
  // clears it once the served row flips; the watch push keeps it live thereafter.
  await refreshWorkspaces();
  if (answered) applyWorkspaceRow(answered);
}

/** Forget (unmount + drop) a connected devserver's served workspace by prefix. */
export async function forgetDevserverWorkspace(
  id: string,
  prefix: string,
  force?: boolean,
): Promise<void> {
  await backend.forgetDevserverWorkspace(id, prefix, force);
}

/** Mint a new terminal window of the local library. The window feed updates
 * itself through the watch subscription, so there is nothing to refresh here. */
export async function openTerminal(): Promise<void> {
  await backend.createWindow("terminal");
}

/** Open a window onto an on workspace: mint a workspace window of the local
 * library (the desktop embed focuses an existing one for the same path). The
 * window feed updates through the watch subscription, so nothing to refresh. */
export async function openWorkspaceWindow(path: string, startTerminal = false): Promise<void> {
  await backend.createWindow("workspace", { workspacePath: path, startTerminal });
}

/** Toggle a window's visibility (the feed's SHOW/HIDE Eye): hide it if it is
 * visible, otherwise open (un-hide/focus) it. Keyed on the server-persisted
 * `hidden`, not socket liveness -- the toggle stays a bridge op
 * (`hideWindow`/`openWindow`); the desktop persists `hidden` at the bury/unbury
 * chokepoint, so the row moves between Open/Hidden on the feed round-trip. No
 * optimistic flip here -- the feed reflects the live state after the watch push. */
export async function toggleWindow(w: WindowRecord): Promise<void> {
  if (w.hidden) await backend.openWindow(w.window_id);
  else await backend.hideWindow(w.window_id);
}

/** Focus a window (the feed's FOCUS action): openWindow focuses a live window
 * and un-hides + focuses a buried one (it is the only un-hide op), matching the
 * desired focus behavior either way. The feed updates through the watch push, so
 * there is nothing to refresh here. */
export async function focusWindow(w: WindowRecord): Promise<void> {
  await backend.openWindow(w.window_id);
}

/** Persist the optional user caption shown after a non-control window's
 * generated label. The watch feed supplies the canonical trimmed value. */
export async function saveWindowLabel(
  w: WindowRecord,
  label: string,
  actingWindowId?: string,
): Promise<void> {
  await backend.setWindowLabel(w.window_id, label, actingWindowId);
}

/** Read the live-terminal count used to prepare the launcher's one close
 * confirmation. A failed query degrades to the existing generic warning, the
 * same safe wording used for a remote row whose count is explicitly unknown. */
export async function windowLiveTerminalCount(w: WindowRecord): Promise<number | null> {
  try {
    return await backend.liveTerminalCount(w.window_id);
  } catch {
    return null;
  }
}

/** Permanently close one window after the Computers command launcher has shown
 * its informed confirmation. Desktop surfaces use the forced bridge route;
 * self-managed surfaces discard through the leader-gated web operation. */
export async function closeWindow(w: WindowRecord, actingWindowId?: string): Promise<void> {
  if (selfManagedWindows) {
    await closeWindowRecord(w, { actingWindowId });
    return;
  }
  await backend.closeWindow(w.window_id);
}

/** Ask a tmux control-mode connection for a window, a detach, an end, or to
 * open a window past its cap. The outcome rides the feed (a new row, the card
 * leaving with its connection), so there is nothing to refresh here. */
export async function requestTmux(connection: string, request: TmuxRequest): Promise<void> {
  await backend.tmuxRequest(connection, request);
}
