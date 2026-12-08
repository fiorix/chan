import { clientSession, identifyClient, endClientIdentification, syncClientIdentifications } from "./clientSession.svelte";
// Global app state, written with Svelte 5 runes ($state).
// One module-level singleton per concern; components import them directly.

import type {
  Preferences,
  WorkspaceInfo,
  WorkspaceWarning,
  HybridSurfaceKind,
  HybridSurfaceThemes,
  IndexStatus,
  SurfaceThemeChoice,
  TerminalRosterEntry,
  TransferOp,
  TransferResponse,
  TreeEntry,
} from "../api/types";
import {
  createDeckDraft,
  loadSessionDeckDraft,
  saveSessionDeckDraft,
  SESSION_DECK_DRAFT_KEY,
  type DeckDraft,
} from "@chan/web-shared/command-deck";
import { clientHolder } from "../api/clientSession";
import {
  ApiError,
  api,
  authToken,
  clientNonce,
  openWatchSocket,
  sessionPath,
  sessionWindowId,
  UploadAbortError,
  usesStandaloneFiles,
  type SurveySpec,
  type TransferRoot,
  type WatchSubscription,
  type WsStatus,
} from "../api/client";
import {
  apiErrorCode,
  errorText,
  isTransientApiError,
  isUncertainOutcome,
  isWorkspaceRootMissingError,
  readApiError,
} from "../api/errors";
import { clientPathOf, isDraftClientPath, type FileIdentity } from "../api/fileIdentity";
import { openedForPath } from "../graph/selectionView";
import {
  closeSurveyFromRemote,
  showSurvey,
  surveyFor,
  syncSurveys,
  type SurveyCloseReason,
} from "./survey.svelte";
import { applySessionRoster, isFollower, sessionState, showHandover, type SessionParticipant } from "./session.svelte";
import { docSyncRosterChanged } from "./docSync.svelte";
import { refreshExtensions } from "./extensions.svelte";
import { sceneSyncRosterChanged } from "./sceneSync.svelte";
import { clearWindowHidden, isWindowEnded, markWindowClosed, markWindowClosePending, markWindowDiscarded, markWindowHidden } from "./windowLifecycle.svelte";
import { applyWindowLabel } from "./windowTitle.svelte";
import { connectionIsRemote, setConnectionWatchStatus, watchConnectionProbe } from "./connectionHealth.svelte";
import {
  activeLayout,
  activeTabInPane,
  allPaneTabs,
  buildSplitGrid,
  cancelMissingFileCheck,
  closePane,
  closeTab,
  conflictDialog,
  consumeLastMovedOutSession,
  draftCloseState,
  equalizePane,
  flushTabEdits,
  focusPane,
  hasAnyTab,
  hasBrowserTab,
  hasGraphTab,
  holdsGoneDraftText,
  holdsOnlyCopyText,
  holdsUncheckedFileText,
  holdsUnsavedText,
  layout,
  layoutHasDurableContent,
  layoutHasPersistableStructure,
  layoutHasReattachableTerminal,
  markTabFileMissing,
  markTerminalMovingOut,
  openBrowserInActivePane,
  openBrowserInPane,
  openDashboardInPane,
  openGraphInActivePane,
  openGraphInPane,
  openInActivePane,
  openInPane,
  openTerminalInActivePane,
  openTerminalInPane,
  paneActiveTabId,
  paneMode,
  paneModeDeferRemoteLayout,
  paneModeLayoutsSemanticallyEqual,
  paneSide,
  paneTabs,
  parseGraphLink,
  reconcileLayout,
  registerDraftPromotionSink,
  registerPaneModeSettledSink,
  registerSavedStatSink,
  resizePane,
  resolveTabDestination,
  restoreLayout,
  scheduleMissingFileCheck,
  selectTabInPane,
  serializeLayout,
  setTerminalPendingGlobalName,
  setWindowFocusColor,
  splitPane,
  swapPanes,
  type BrowserTab,
  type FocusColor,
  type LeafNode,
  type GraphTab,
  type OpenGraphOptions,
  type PaneSide,
  type ResolvedTabDestination,
  type SerNode,
  type SpawnContext,
  type Tab,
  type TerminalGraft,
  type TerminalTab,
} from "./tabs.svelte";
import { isTmuxLayoutNode, tmuxLayoutToSer } from "./tmuxLayout";
import { setTmuxLayout } from "./tmuxWindowSize.svelte";
import { isEditableText } from "./fileTypes";
import { openMediaViewer } from "./mediaOpen";
import {
  activeTransferCount,
  applyTransferQueueFrame,
  beginTransfer,
  cancelTransfer,
  failTransfer,
  finishTransfer,
  restoreTransfers,
  setTransferProgress,
  setTransferSignalSink,
  transferFinishedBeforeCancel,
  type TransferSource,
  uploadTransferName,
  waitForTransferSlot,
} from "./transfers.svelte";
import {
  isTauriDesktop,
  nativeTerminalState,
  isManagedNativeCloseSurface,
  supportsNativeWindowClose,
  openReverseTunnel,
  requestCloseWindow,
  returnMobileToComputersIfSupported,
  runDesktopDownload,
  runDesktopUpload,
  writeClipboardText,
} from "../api/desktop";
import { retainedTerminalLayout } from "./nativeTerminalLayout";
import { closeCurrentLibraryWindow } from "../api/libraryCommand";
import { hostRunsTransfer } from "../api/nativeVocabulary";
import {
  base64ToBytes,
  hintClipboardError,
  writeClipboardPayload,
} from "../api/clipboard";
import { respondClipboardRead, warnUnlessStaleReply } from "./pasteRequest.svelte";
import { requestUpload } from "./uploadRequest.svelte";
import {
  appendDefaultMd,
  backslashReason,
  backslashRuleSubject,
  preserveExtension,
  proposeDefaultFilename,
} from "./pathValidate";
import { basename, parentDir } from "./format";
import { COVER_ROOT_ATTR, paintLevel } from "./paintLevel";
import { canTakeFocus } from "@chan/web-shared/modal-focus";
import { setNotifyHandler, setStatusReader } from "./notify.svelte";
import { applyGraphColorPrefs } from "./graphPalette.svelte";
import {
  allTerminalTabs,
  applyFsWritable,
  applyTerminalRoster,
  bumpTabFocusPulse,
  clearMovedTabMissing,
  findTeamWorkPendingLead,
  flagExternalChange,
  followPromotedDraft,
  hasWorkspaceDraftTab,
  ownMoveIsOut,
  refreshTabFromDisk,
  type RefreshEnd,
  rekeyTabsForRename,
  setTerminalBroadcastBySession,
  tabsForPath,
  type MovedOutTerminal,
} from "./tabs.svelte";
import { openTeamDialog, teamDialogState } from "./teamDialog.svelte";
import { cancelGraphRefresh, graphData, noteGraphChanged, reloadGraph } from "./graphData.svelte";
import { forgetLinkKinds, forgetLinkKindsAtFrame } from "../editor/widgets/wikilink";
import { chanFetch, withTokenQuery } from "../api/transport";
import { closeConfirmState } from "./closeConfirm.svelte";
import { confirmState, uiConfirm } from "./confirm.svelte";
import { applyEditorToolPreferences } from "./editorTools.svelte";
import {
  beginPreferenceWrite,
  preferenceWriteGeneration,
  updateGlobalConfigSerial,
  waitForPreferenceWrites,
} from "./configWrite";
import {
  hydrateOverrides,
  registerOverridePersist,
} from "./keymapOverrides.svelte";
import { cancelPageWidthPersist, hydratePageWidthFromPrefs } from "./pageWidth.svelte";
import { fbWatchResyncAll } from "./fbWatch.svelte";
import { drafts, noteDraftBorn, onDraftsListed, refreshDrafts } from "./drafts.svelte";
import { reportUncertainOutcome, uncertainOutcomeText } from "./mutationReport";
// `workspace` + the draft-path helpers live in a side-effect-free leaf
// module so `tabs.svelte.ts` can read `draftsDir()` without dragging in
// store's eager draft-promotion-sink registration (init-order cycle).
// Re-export `workspace` here so existing `from "./store.svelte"`
// importers keep working unchanged.
export {
  workspace,
  draftsDir,
  isDraftPath,
} from "./workspace.svelte";
import {
  workspace,
  isDraftPath,
  standaloneDrafts,
} from "./workspace.svelte";
import { clearCaretsUnder } from "./caretIndex";
import { windowCaps, windowMode } from "./windowCaps";
import { filesContext, filesContextFrom } from "./fileContext.svelte";

/// Display name for the active workspace. The server computes this from
/// the path; it is not user-managed registry metadata.
export function workspaceDisplayName(): string {
  const info = workspace.info;
  if (!info) return "";
  const label = info.label?.trim();
  if (label) return label;
  const root = info.root ?? "";
  if (!root) return "";
  const stripped = root.replace(/[/\\]+$/, "");
  if (!stripped) return "";
  const slash = Math.max(stripped.lastIndexOf("/"), stripped.lastIndexOf("\\"));
  return slash < 0 ? stripped : stripped.slice(slash + 1);
}

export const tree = $state<{
  entries: TreeEntry[];
  loading: boolean;
  error: string | null;
  rootUnavailable: boolean;
  loadedDirs: Record<string, true>;
  loadingDirs: Record<string, true>;
  dirErrors: Record<string, string>;
}>({
  entries: [],
  loading: true,
  error: null,
  rootUnavailable: false,
  loadedDirs: {},
  loadingDirs: {},
  dirErrors: {},
});

/**
 * Theme model.
 *
 *   - `themeChoice` is what the user picked: "system" follows the OS
 *     prefers-color-scheme media query live, "light" / "dark" lock
 *     the editor to that mode regardless of OS.
 *   - `theme` is the resolved value applied to the DOM (always one of
 *     "light" | "dark"). Components read this for variant styling.
 *
 * Persisted in the global config (`~/.chan/config.toml`), not in
 * localStorage. PATCH /api/config emits a `config_changed` WS event
 * so a flip in one window propagates to every other open window
 * live; that channel also survives WebView storage wipes.
 */
export type ThemeChoice = "system" | "light" | "dark";

function systemTheme(): "light" | "dark" {
  if (typeof window !== "undefined" && window.matchMedia) {
    if (window.matchMedia("(prefers-color-scheme: dark)").matches) return "dark";
    if (window.matchMedia("(prefers-color-scheme: light)").matches) return "light";
    // Neither query matches: the OS appearance is undeterminable (e.g.
    // headless linux with no desktop colour-scheme signal). Default to
    // dark, same as when matchMedia itself is unavailable.
    return "dark";
  }
  return "dark";
}

/** Test seam: resolve the OS system theme from the current `matchMedia`.
 *  Lets the headless-fallback regression test stub `matchMedia` and assert
 *  the resolution without driving the persisted-choice path. */
export function __testSystemTheme(): "light" | "dark" {
  return systemTheme();
}

function effectiveTheme(choice: ThemeChoice): "light" | "dark" {
  return choice === "system" ? systemTheme() : choice;
}

export const ui = $state<{
  status: string | null;
  /// Writer metadata. Bare status writes leave this unchanged; transient
  /// ownership also requires the live timer's message to match the text.
  statusKind: "transient" | "persistent" | null;
  statusAction: { kind: "workspace-warnings"; label: string } | null;
  /// Used to nudge tabs to reload on external changes.
  lastWatch: number;
  ws: WsStatus;
  /// Reconnect attempt count from the watcher transport: 0 while open or on
  /// the first connect, then 1, 2, ... on each reconnect. Drives the "attempt
  /// N" counter the DisconnectOverlay shows, matching the desktop connecting
  /// screen.
  wsAttempt: number;
  /// User's pick. Mirrored from the global config; written through
  /// `setThemeChoice`.
  themeChoice: ThemeChoice;
  /// Resolved value applied to `document.documentElement[data-theme]`.
  theme: "light" | "dark";
  /// Set when the SPA shell loaded but bootstrap's first API call
  /// returned 401 and there was no token in the URL or sessionStorage.
  /// Workspaces `MissingTokenOverlay`. Users land here when they copy the
  /// loopback URL out of the address bar but lose the `?t=...` token
  /// the server prints at launch.
  authMissing: boolean;
  /// True while the DisconnectOverlay is actively blocking the UI (the
  /// watcher closed under the page past its grace, or stayed silent past its
  /// read deadline). The overlay greys out the app, but global keyboard shortcuts are
  /// document-level and fire regardless of focus, so App.svelte's key
  /// handlers consult this to suppress pane/tab shortcuts (e.g. Ctrl+D
  /// closing a tab) behind the overlay. Owned by DisconnectOverlay, which
  /// mirrors its `visible` here.
  disconnectBlocking: boolean;
  /// True when this window holds terminals and NOTHING else: no workspace and
  /// no filesystem surface either, so there is no file tree, no editor,
  /// graph, file-browser or dashboard surface, no rich prompt, no team work.
  /// A standalone window whose tenant serves a filesystem is more than this
  /// and reads false. Derived from the window's capabilities at boot; what a
  /// surface may show is a capability question (`windowCaps`), and this flag
  /// answers only the narrow one. In this mode `app.terminal.toggle` (Cmd+T)
  /// adds a terminal tab to the focused pane.
  terminalOnly: boolean;
  /// A window with no workspace closes when its last TAB is closed (it never
  /// sits empty; a window that still shows a browser is not empty). Set true
  /// by `bootstrapStandalone` AFTER the first tab exists, so the transient
  /// empty layout during boot can't trip the close-when-empty watcher in
  /// App.svelte. Always false in workspace mode.
  terminalArmed: boolean;
  /// The control-terminal sub-mode (`kind=control`): a terminal-only window
  /// holding one PTY, a devserver's connect script or the control terminal
  /// of a tmux connection. Stricter than `terminalOnly` -- the tab strip /
  /// pane chrome are hidden and Cmd+T / pane splits are disabled so it stays
  /// one PTY. Set at bootstrap from the URL; the `control_release` window
  /// command clears it (`releaseControlMode`) when the connection ends, and
  /// the window is a plain terminal window from then on. Implies
  /// `terminalOnly`.
  terminalControl: boolean;
}>({
  status: null,
  statusKind: null,
  statusAction: null,
  lastWatch: 0,
  ws: "connecting",
  wsAttempt: 0,
  themeChoice: "system",
  theme: effectiveTheme("system"),
  authMissing: false,
  disconnectBlocking: false,
  terminalOnly: isTerminalOnlyWindow(),
  terminalArmed: false,
  terminalControl: isControlTerminalWindow(),
});

/// The full-window covers, by the key each registers under while it is up.
///
/// A cover hides the app behind an opaque surface, and the app's global
/// keyboard handlers are document-level: they fire whatever has focus, so
/// without a block a chord closes a tab or spawns a terminal the user cannot
/// see. One registration serves every guard, so a cover that forgets it is
/// wrong in one place rather than absent from each guard in turn, and the
/// parity test walks this list.
export const FULL_WINDOW_COVERS = [
  "reconnect",
  "session-ended",
  "missing-token",
  "preflight",
  "screensaver",
] as const;

export type FullWindowCover = (typeof FULL_WINDOW_COVERS)[number];

const raisedCovers = $state<Record<string, boolean>>({});

/// Raise or drop the input block for one cover. Each cover calls this from an
/// effect keyed on its own visibility and again on destroy, so a cover that
/// unmounts while raised cannot leave the app blocked.
export function setCoverBlocking(cover: FullWindowCover, blocking: boolean): void {
  if (blocking) raisedCovers[cover] = true;
  else delete raisedCovers[cover];
}

/// True while any cover is up. Read by the window key handler, the Ctrl+D
/// capture and the host-command bridge.
export function appInputBlocked(): boolean {
  return Object.keys(raisedCovers).length > 0;
}

/// Which covers are up, for tests and for anything that needs to name one.
export function raisedCoverKeys(): string[] {
  return Object.keys(raisedCovers);
}

export { COVER_ROOT_ATTR };

/// True when `target` is a text-entry control on the surface of the cover
/// that holds the keyboard: an input that takes text, a textarea or an
/// editable element whose nearest marked cover root is the raised cover that
/// paints on top. A control on a cover that marks no root, on a cover that
/// is not raised, or on one painted under another raised cover reads false,
/// so the guard fails closed.
export function coverOwnsTextEntry(target: EventTarget | null): boolean {
  if (!(target instanceof Element)) return false;
  if (!isTextEntry(target)) return false;
  return onTopCover(target);
}

/// Whether `target` sits on the raised cover that paints on top.
function onTopCover(target: Element): boolean {
  const root = target.closest(`[${COVER_ROOT_ATTR}]`);
  return root !== null && root === topCoverRoot();
}

/// The root of the raised cover that paints on top, the later one in the
/// document when two paint at one level; null while no raised cover has a
/// root in the page.
export function topCoverRoot(): Element | null {
  if (typeof document === "undefined") return null;
  let top: Element | null = null;
  let topLevel = -Infinity;
  for (const root of document.querySelectorAll(`[${COVER_ROOT_ATTR}]`)) {
    if (raisedCovers[root.getAttribute(COVER_ROOT_ATTR) ?? ""] !== true) continue;
    const level = paintLevel(root);
    if (level >= topLevel) {
      top = root;
      topLevel = level;
    }
  }
  return top;
}

/// Native activation belongs only to an enabled button on the raised cover
/// that paints on top: under the screen lock, the reconnect and
/// session-ended covers' buttons act on no key.
export function coverOwnsButton(target: EventTarget | null): boolean {
  if (!(target instanceof HTMLButtonElement) || target.matches(":disabled")) return false;
  return onTopCover(target);
}

/// Input types that act on a click or a pointer rather than on typed text.
const NON_TEXT_INPUT_TYPES = new Set([
  "button",
  "checkbox",
  "color",
  "file",
  "image",
  "radio",
  "range",
  "reset",
  "submit",
]);

function isTextEntry(el: Element): boolean {
  if (el instanceof HTMLTextAreaElement) return true;
  if (el instanceof HTMLInputElement) return !NON_TEXT_INPUT_TYPES.has(el.type);
  return (
    el.closest('[contenteditable=""], [contenteditable="true"], [contenteditable="plaintext-only"]') !==
    null
  );
}

/// Detect terminal-only mode: a window with no workspace AND no filesystem
/// surface, so terminal panes are all it can hold. Both `kind=terminal` (a
/// regular standalone terminal) and `kind=control` (the singleton control
/// terminal that runs a devserver's connect script) boot without a workspace
/// fetch; the standalone terminal is more than terminal-only whenever its
/// tenant serves files, because then the same window also browses and edits
/// them.
export function isTerminalOnlyWindow(): boolean {
  return !windowCaps.workspace && !windowCaps.files;
}

/// The control terminal is a stricter sub-mode of terminal-only (`kind=control`,
/// set by the shell's `spawn_control_terminal_window` and by the launcher for
/// a window row marked `control`): a window that hosts exactly one PTY (the
/// connect script, or a tmux connection's control terminal), hides the tab
/// strip / pane chrome, and disables Cmd+T + pane splits so it can never
/// replicate into Terminal 1/2/3. This is the URL's reading at boot;
/// `ui.terminalControl` is the live bit, which `releaseControlMode` clears.
export function isControlTerminalWindow(): boolean {
  return windowMode === "control";
}

/// Leave the control sub-mode while the page lives: the tmux connection the
/// window's terminal controlled ended, and the library made the window a
/// plain terminal window. `ui.terminalControl` is the bit every chrome and
/// command gate reads, so clearing it shows the pane chrome and lifts the
/// one-PTY rules; the URL's `kind` is rewritten to the plain spelling so a
/// reload opens the plain window too. The terminal and its session stay.
export function releaseControlMode(): void {
  if (!ui.terminalControl) return;
  ui.terminalControl = false;
  try {
    const url = new URL(window.location.href);
    url.searchParams.set("kind", "terminal");
    window.history.replaceState({}, "", url.toString());
  } catch {
    // The live flip stands, and the launcher opens the row with the plain
    // kind once the library cleared its `control` mark.
  }
}

export const HYBRID_SURFACE_KINDS: readonly HybridSurfaceKind[] = [
  "editor",
  "terminal",
  "browser",
  "graph",
  "dashboard",
];

export const workspaceWarningsDialog = $state<{
  open: boolean;
  warnings: WorkspaceWarning[];
  busyKey: string | null;
  error: string | null;
  notice: string | null;
}>({
  open: false,
  warnings: [],
  busyKey: null,
  error: null,
  notice: null,
});

export const hybridSurfaceThemes = $state<HybridSurfaceThemes>({});

function normalizeHybridSurfaceThemes(
  raw: HybridSurfaceThemes | null | undefined,
): HybridSurfaceThemes {
  const next: HybridSurfaceThemes = {};
  for (const kind of HYBRID_SURFACE_KINDS) {
    const value = raw?.[kind];
    if (value === "light" || value === "dark") next[kind] = value;
  }
  return next;
}

function applyHybridSurfaceThemes(raw: HybridSurfaceThemes | null | undefined): void {
  const next = normalizeHybridSurfaceThemes(raw);
  for (const kind of HYBRID_SURFACE_KINDS) {
    const value = next[kind];
    if (value) hybridSurfaceThemes[kind] = value;
    else delete hybridSurfaceThemes[kind];
  }
}

export function surfaceThemeOverride(
  kind: HybridSurfaceKind,
): SurfaceThemeChoice | undefined {
  return hybridSurfaceThemes[kind];
}

export function effectiveHybridSurfaceTheme(kind: HybridSurfaceKind): SurfaceThemeChoice {
  return hybridSurfaceThemes[kind] ?? ui.theme;
}

/// The one merge-versus-delete for a surface's body-theme override:
/// light/dark sets the key, anything else (the Settings control's
/// "Inherit") drops it so the surface follows the global theme again.
/// The store setters apply it to the live state, their write applies it
/// to the table the server holds, and the Settings buffer applies it to
/// its optimistic slice, so all three take the same shape.
export function withHybridSurfaceTheme(
  current: HybridSurfaceThemes | undefined,
  kind: HybridSurfaceKind,
  choice: string,
): HybridSurfaceThemes {
  const next: HybridSurfaceThemes = { ...(current ?? {}) };
  if (choice === "light" || choice === "dark") next[kind] = choice;
  else delete next[kind];
  return next;
}

const surfaceThemeWrites = new Map<HybridSurfaceKind, {
  confirmed: SurfaceThemeChoice | "inherit";
  revision: number;
}>();

// Writes share a serial server chain, but each choice paints immediately.
// Only the latest choice may roll back, to the last successful write rather
// than an earlier optimistic choice that the server may also have refused.
function writeHybridSurfaceTheme(
  kind: HybridSurfaceKind,
  choice: SurfaceThemeChoice | "inherit",
): Promise<void> {
  const pending = surfaceThemeWrites.get(kind) ?? {
    confirmed: hybridSurfaceThemes[kind] ?? "inherit",
    revision: 0,
  };
  const revision = ++pending.revision;
  surfaceThemeWrites.set(kind, pending);
  applyHybridSurfaceThemes(withHybridSurfaceTheme(hybridSurfaceThemes, kind, choice));
  return persistHybridSurfaceTheme(kind, choice).then(() => {
    pending.confirmed = choice;
  }, (error: unknown) => {
    if (pending.revision === revision) {
      applyHybridSurfaceThemes(withHybridSurfaceTheme(hybridSurfaceThemes, kind, pending.confirmed));
    }
    throw error;
  }).finally(() => {
    if (pending.revision === revision) surfaceThemeWrites.delete(kind);
  });
}

export function setHybridSurfaceTheme(
  kind: HybridSurfaceKind,
  choice: SurfaceThemeChoice,
): Promise<void> {
  return writeHybridSurfaceTheme(kind, choice);
}

/// Drop a surface's body-theme override so it falls back to the global
/// `theme`. The settings surface's per-surface control offers this as
/// "Inherit".
export function clearHybridSurfaceTheme(kind: HybridSurfaceKind): Promise<void> {
  return writeHybridSurfaceTheme(kind, "inherit");
}

// updateGlobalConfigSerial lives in ./configWrite (a leaf module with no store
// dependency) so editorTools.svelte.ts can share the SAME write chain without
// an import cycle -- store imports editorTools, so editorTools must not import
// store back. Re-exported here so existing call sites keep importing it from
// the store barrel.
export { updateGlobalConfigSerial };

// The server stores the table it is sent whole, so the write sends the
// table the write chain's GET returned with this one surface changed, and
// never this window's own table: a window that has not taken the served
// table, or one behind another window's write, would drop the surfaces it
// does not hold, and a value the server refused would ride along with the
// next write. The mutation runs after the GET and again on a conflict, so
// the merge is always over what the server holds then.
function persistHybridSurfaceTheme(kind: HybridSurfaceKind, choice: string): Promise<void> {
  return updateGlobalConfigSerial((prefs) => ({
    hybrid_surface_themes: withHybridSurfaceTheme(
      normalizeHybridSurfaceThemes(prefs.hybrid_surface_themes),
      kind,
      choice,
    ),
  }));
}

// A window can miss another window's assignment. Merge only the edited
// binding over the server's table, including on every revision-conflict retry.
registerOverridePersist(({ id, slot, chord }) => {
  void updateGlobalConfigSerial((prefs) => {
    if ((prefs.shortcuts?.[id]?.[slot] ?? null) === chord) return null;
    const shortcuts = { ...prefs.shortcuts };
    const binding = { ...shortcuts[id] };
    if (chord === null) delete binding[slot];
    else binding[slot] = chord;
    if (Object.keys(binding).length === 0) delete shortcuts[id];
    else shortcuts[id] = binding;
    return { shortcuts };
  });
});

const TRANSIENT_STATUS_DEFAULT_MS = 3000;
let transientStatusOwner = $state.raw<{
  message: string;
  timer: ReturnType<typeof setTimeout> | null;
} | null>(null);

/// Whether the displayed text belongs to the live transient timer.
export function isTransientStatus(): boolean {
  return transientStatusOwner !== null &&
    ui.status === transientStatusOwner.message && ui.statusKind === "transient";
}

/// Set an auto-dismissing status pill. Used for action
/// confirmations (Copied, Saved, etc.) - anything where the user
/// doesn't need to dismiss it manually. Re-entry cancels the
/// prior timer so the latest message wins.
export function setTransientStatus(
  msg: string,
  ms: number = TRANSIENT_STATUS_DEFAULT_MS,
): void {
  if (transientStatusOwner && transientStatusOwner.timer !== null) {
    clearTimeout(transientStatusOwner.timer);
  }
  const owner = { message: msg, timer: null as ReturnType<typeof setTimeout> | null };
  transientStatusOwner = owner;
  ui.status = msg;
  ui.statusKind = "transient";
  ui.statusAction = null;
  owner.timer = setTimeout(() => {
    if (transientStatusOwner !== owner) return;
    const ownsText = isTransientStatus();
    transientStatusOwner = null;
    if (ownsText) {
      ui.status = null;
      ui.statusKind = null;
      ui.statusAction = null;
    }
  }, ms);
}

/// Explicitly clear the status pill. This is the "explicitly cleared" half
/// of the persistent-status contract: the one-shot error setters
/// (create / rename / upload / paste / copy / delete failures) have no
/// lifecycle owner, so without an explicit clear a persistent error sits
/// forever, even behind the collapse chevron. Clearing is safe for every
/// kind: a "Moving..." progress status re-clears when the move settles, and
/// a workspace-warnings status re-asserts itself on the next info pass.
export function dismissStatus(): void {
  if (transientStatusOwner && transientStatusOwner.timer !== null) {
    clearTimeout(transientStatusOwner.timer);
  }
  transientStatusOwner = null;
  ui.status = null;
  ui.statusKind = null;
  ui.statusAction = null;
}

// Route leaf-module notify() calls through the transient writer
// so short action-confirmation pings auto-dismiss instead of
// piling up on the status bar.
setNotifyHandler((msg) => {
  setTransientStatus(msg);
});
setStatusReader(() => ui.status);

const dismissedWorkspaceWarningKeys = new Set<string>();

export function workspaceWarningKey(warning: WorkspaceWarning): string {
  return `${warning.kind}\u0000${warning.path}\u0000${warning.message}`;
}

function activeWorkspaceWarnings(info: WorkspaceInfo): WorkspaceWarning[] {
  let warnings = info.warnings ?? [];
  if (drafts.loaded) {
    warnings = [
      ...warnings.filter((warning) =>
        warning.kind !== "broken_draft" && warning.kind !== "draft_preflight_failed"),
      ...drafts.broken,
      ...(drafts.preflight === null ? [] : [drafts.preflight]),
    ];
  }
  return warnings.filter(
    (warning) => !dismissedWorkspaceWarningKeys.has(workspaceWarningKey(warning)),
  );
}

function workspaceWarningStatusLabel(warnings: WorkspaceWarning[]): string {
  if (warnings.length === 1) return workspaceWarningLabel(warnings[0]!);
  return `${warnings.length} workspace warnings found`;
}

/// What a warning is about, as a person reads it: the draft's name when the
/// server names the draft, otherwise the warning's own path. A draft's path
/// is where the server keeps it, outside the workspace.
function workspaceWarningSubject(warning: WorkspaceWarning): string {
  return warning.source?.root === "draft" ? warning.source.path : warning.path;
}

export function workspaceWarningLabel(warning: WorkspaceWarning): string {
  const prefix =
    warning.kind === "broken_draft" ? "Broken draft" : "Workspace warning";
  return `${prefix} ${workspaceWarningSubject(warning)}: ${warning.message}`;
}

/// A broken draft can be discarded when the server names it: the warning's
/// `source` is what the discard request carries. An entry of the draft store
/// that is not a real directory has none.
export function canDiscardWorkspaceWarning(warning: WorkspaceWarning): boolean {
  return warning.kind === "broken_draft" && warning.source?.root === "draft";
}

function surfaceWorkspaceWarnings(info: WorkspaceInfo): void {
  const warnings = activeWorkspaceWarnings(info);
  workspaceWarningsDialog.warnings = warnings;
  if (warnings.length === 0) {
    if (
      ui.statusAction?.kind === "workspace-warnings" &&
      ui.statusAction.label === ui.status
    ) {
      ui.status = null;
      ui.statusKind = null;
    }
    ui.statusAction = null;
    if (workspaceWarningsDialog.open) {
      workspaceWarningsDialog.open = false;
    }
    return;
  }
  const label = workspaceWarningStatusLabel(warnings);
  ui.status = label;
  ui.statusKind = "persistent";
  ui.statusAction = { kind: "workspace-warnings", label };
}

onDraftsListed(() => {
  if (windowCaps.workspace && workspace.info) surfaceWorkspaceWarnings(workspace.info);
});

export function openWorkspaceWarningsDialog(): void {
  workspaceWarningsDialog.error = null;
  workspaceWarningsDialog.notice = null;
  workspaceWarningsDialog.open = true;
}

export function closeWorkspaceWarningsDialog(): void {
  if (workspaceWarningsDialog.busyKey !== null) return;
  workspaceWarningsDialog.open = false;
}

/// Shared clipboard helper for the UI's Copy actions. Writes `text`
/// through `writeClipboardText` (native on desktop, so a copy needs no
/// user gesture there) and reports the result through the caller's
/// callbacks, never by throwing. Each caller shows the outcome its own
/// way: the workspace-warnings dialog in its own state, the code block's
/// copy button as a flash on the button, and the rest in the status line.
/// Keeping the plumbing in one place means every Copy shares the same
/// fallback and error shape.
export async function copyTextToClipboard(
  text: string,
  opts: {
    onSuccess?: () => void;
    onError?: (msg: string) => void;
  } = {},
): Promise<void> {
  try {
    // writeClipboardText resolves without writing when a browser has no
    // Clipboard API (an insecure context), so the report is made here.
    if (!isTauriDesktop() && !navigator.clipboard) {
      throw new Error("Clipboard unavailable");
    }
    await writeClipboardText(text);
    opts.onSuccess?.();
  } catch (e) {
    const msg = e instanceof Error ? e.message : "Failed to copy to clipboard";
    opts.onError?.(msg);
  }
}

export async function copyWorkspaceWarningPath(warning: WorkspaceWarning): Promise<void> {
  await copyTextToClipboard(warning.path, {
    onSuccess: () => {
      workspaceWarningsDialog.error = null;
      workspaceWarningsDialog.notice = "Copied path";
    },
    onError: (msg) => {
      workspaceWarningsDialog.notice = null;
      workspaceWarningsDialog.error = msg;
    },
  });
}

export function dismissWorkspaceWarning(warning: WorkspaceWarning): void {
  dismissedWorkspaceWarningKeys.add(workspaceWarningKey(warning));
  workspaceWarningsDialog.error = null;
  workspaceWarningsDialog.notice = "Dismissed for this session";
  if (workspace.info) {
    surfaceWorkspaceWarnings(workspace.info);
  }
}

/// Answers what the server refused the discard with, for a caller that
/// shows it where the warnings dialog is not open; null when the draft was
/// discarded or nothing was asked. A discard that landed is not a refusal
/// when only the refresh after it failed.
export async function discardWorkspaceWarning(warning: WorkspaceWarning): Promise<string | null> {
  const source = warning.source;
  if (!source || !canDiscardWorkspaceWarning(warning)) return null;
  const subject = workspaceWarningSubject(warning);
  const confirmed = await uiConfirm({
    title: "Discard broken draft?",
    message: `Move ${subject} to trash?`,
    confirmLabel: "Discard",
    destructive: true,
  });
  if (!confirmed) return null;

  const key = workspaceWarningKey(warning);
  workspaceWarningsDialog.busyKey = key;
  workspaceWarningsDialog.error = null;
  workspaceWarningsDialog.notice = null;
  let discarded = false;
  try {
    await api.discardDraft(source);
    discarded = true;
    await refreshDrafts();
    if (workspace.info) surfaceWorkspaceWarnings(workspace.info);
    if (workspaceWarningsDialog.warnings.length === 0) {
      setTransientStatus(`Discarded ${subject}`);
    } else {
      workspaceWarningsDialog.notice = `Discarded ${subject}`;
    }
    return null;
  } catch (e) {
    const uncertain = reportUncertainOutcome(`Discarding ${subject}`, e, () =>
      Promise.all([refreshDrafts(), refreshWorkspace()]),
    );
    const refusal = uncertain ?? (e instanceof Error ? e.message : `Failed to discard ${subject}`);
    workspaceWarningsDialog.error = refusal;
    return discarded ? null : refusal;
  } finally {
    workspaceWarningsDialog.busyKey = null;
  }
}

/** Apply the resolved theme to the DOM. Idempotent; safe to call
 *  before mount (used as the App's first-paint sync). */
function applyResolvedTheme(): void {
  document.documentElement.setAttribute("data-theme", ui.theme);
}

/** Reflect a server-sourced choice locally. No write-back; used by
 *  the boot path and the config_changed WS handler. */
function setThemeLocal(choice: ThemeChoice): void {
  ui.themeChoice = choice;
  ui.theme = effectiveTheme(choice);
  applyResolvedTheme();
}

/** Pick a theme. Optimistic local apply, then PATCH the global config
 *  so every other open window picks up the change over the WS
 *  `config_changed` event. */
export function setThemeChoice(choice: ThemeChoice): Promise<void> {
  const confirmed = ui.themeChoice;
  setThemeLocal(choice);
  return persistThemeChoice(choice).catch((error: unknown) => {
    setThemeLocal(confirmed);
    throw error;
  });
}

/** Apply the launcher's local-theme choice to a standalone terminal window.
 *  `"dark"` / `"light"` lock that mode; `null` restores OS-follow. Reuses
 *  `setThemeLocal` (no write-back), driven by the `local-theme` watch. Only
 *  terminal-only windows subscribe; workspace windows keep the config theme. */
export function applyLocalTheme(theme: string | null): void {
  setThemeLocal(theme === "dark" || theme === "light" ? theme : "system");
}

function persistThemeChoice(choice: ThemeChoice): Promise<void> {
  // Serialized with every other config write (shared chain) so a rapid
  // theme flip can't clobber, or be clobbered by, a parallel config write.
  // Skips the PATCH when the value already matches.
  return updateGlobalConfigSerial((prefs) =>
    prefs.theme === choice ? null : { theme: choice },
  );
}

/** First-paint DOM sync, before any component mounts. The actual
 *  theme value comes in via the bootstrap `/api/workspace` fetch. */
export function applyInitialTheme(): void {
  applyResolvedTheme();
}

/// Preferences for a window that has no workspace to carry them. A
/// terminal-only window is served by the slim tenant, which mounts no
/// `/api/workspace`, so its settings arrive from `/api/config` instead.
/// The payload is the same `Preferences` either way: the server builds
/// one `PreferencesView` for both routes.
const standalonePreferences = $state<{ current: Preferences | null }>({
  current: null,
});

/// The effective global preferences for this window, whichever kind it is.
/// Read this rather than `workspace.info?.preferences` from any surface a
/// terminal-only window also renders, or that surface silently falls back
/// to its defaults in a standalone terminal.
export function currentPreferences(): Preferences | null {
  return workspace.info?.preferences ?? standalonePreferences.current;
}

export function __testSetStandalonePreferences(prefs: Preferences | null): void {
  standalonePreferences.current = prefs;
}

/// Load the global preferences for a workspace-less window from /api/config.
/// Best-effort: a window that cannot read its settings still runs its
/// terminal on defaults, which is what it did before it asked at all.
/// Deliberately does NOT run `applyServerPreferences`. That mirror is for a
/// workspace window: it would switch the docked file browsers back on from the
/// persisted value, and this window has just forced them off because the slim
/// tenant serves no `/api/fs`, and it would fight the launcher's
/// `local-theme` choice that a standalone terminal follows instead of the
/// config theme. The terminal reads what it needs through `currentPreferences`.
/// Two parts of that mirror are applied here, because what reads them reads a
/// live table rather than the preferences. The per-surface body themes: each
/// is an override over the window's theme, whichever source that has, and the
/// surfaces this window draws (a terminal, a Dashboard, an editor and a file
/// browser where the tenant serves files) read them from the store. And the
/// saved shortcuts, which the chord resolver and the key dispatch read from
/// the override table, dropping a retired command's row as they load.
async function refreshStandalonePreferences(): Promise<void> {
  const epoch = workspaceReadEpoch;
  try {
    for (;;) {
      const generation = await waitForPreferenceWrites();
      if (epoch !== workspaceReadEpoch) return;
      const prefs = (await api.config()).preferences;
      if (epoch !== workspaceReadEpoch) return;
      // Hydrating an old table can erase an optimistic binding before its
      // reset is clicked. A no-op write may emit no frame to refresh again.
      if (generation !== preferenceWriteGeneration()) continue;
      standalonePreferences.current = prefs;
      applyHybridSurfaceThemes(prefs.hybrid_surface_themes);
      hydrateOverrides(prefs.shortcuts);
      return;
    }
  } catch {
    // Left as-is rather than cleared: a failed refresh should not throw away
    // preferences that are already applied and still correct.
  }
}

/** Mirror server preferences (theme, pane widths) into local state.
 *  Called on boot once `workspace.info` is set, and after a refresh from
 *  `config_changed` or a watch-socket connection. */
export function applyServerPreferences(): void {
  const prefs = workspace.info?.preferences;
  if (!prefs) return;
  if (prefs.theme && prefs.theme !== ui.themeChoice) {
    setThemeLocal(prefs.theme);
  }
  applyHybridSurfaceThemes(prefs.hybrid_surface_themes);
  if (prefs.pane_widths) {
    paneWidths.inspector = prefs.pane_widths.inspector;
    paneWidths.graph = prefs.pane_widths.graph;
    paneWidths.browser = prefs.pane_widths.browser;
    // Server hands back PaneWidths.search via #[serde(default)], so
    // older preferences.toml without the field still arrives with a
    // valid number rather than `undefined`.
    paneWidths.search = prefs.pane_widths.search ?? DEFAULT_PANE_WIDTHS.search;
    // Older servers don't ship `outline`; fall back to the default
    // so the file-editor outline pane has a sane width on first use.
    paneWidths.outline = prefs.pane_widths.outline ?? DEFAULT_PANE_WIDTHS.outline;
  }
  if (prefs.browser_side_panes) {
    browserSidePanes.left = prefs.browser_side_panes.left;
    browserSidePanes.right = prefs.browser_side_panes.right;
  }
  applyGraphColorPrefs(prefs.graph_colors);
  applyEditorToolPreferences(prefs);
  hydratePageWidthFromPrefs(prefs.page_width_ratio, prefs.overlay_maximized);
  // Load the keymap overrides so chordFor + the dispatch resolve the user's
  // assignments; re-runs on every config_changed for cross-window refresh.
  hydrateOverrides(prefs.shortcuts);
}

/** Subscribe to OS-level color-scheme changes. While the user is in
 *  "system" mode, OS toggles flip the editor live; for explicit
 *  "light"/"dark" the listener is a no-op. */
export function watchSystemTheme(): () => void {
  if (typeof window === "undefined" || !window.matchMedia) return () => {};
  const mq = window.matchMedia("(prefers-color-scheme: dark)");
  const handler = () => {
    if (ui.themeChoice !== "system") return;
    ui.theme = systemTheme();
    applyResolvedTheme();
  };
  mq.addEventListener("change", handler);
  return () => mq.removeEventListener("change", handler);
}

/// The live watcher socket handle. Callable as the disposer (the
/// existing reconnect/teardown call sites use `unwatch()`); the
/// `subscribeDir` / `unsubscribeDir` methods are the per-directory
/// scope-subscription path the File Browser and Graph surfaces use.
/// `watchSubscription()` exposes it to those surfaces
/// without re-opening a second socket.
let unwatch: WatchSubscription | null = null;

// Push the per-window active-transfer count to the server over the window `/ws`
// whenever the transfer model's count changes. The sink reads the live
// `unwatch` each call, so it always targets the current (reconnecting) socket;
// `onWatchReady` re-announces the count on every (re)connect.
setTransferSignalSink((active) => unwatch?.reportTransfers(active));

/// Accessor for the live watcher subscription so File Browser / Graph
/// instances can push `sub` / `unsub` frames for the directories they
/// have expanded. Returns null before bootstrap opens the socket and
/// after teardown. The per-instance subscription bookkeeping (refcount
/// across instances) lives client-side in the FB instance registry
/// (`fbTreeInstances`) and is mirrored to the server, which keeps its
/// own per-socket refcount.
export function watchSubscription(): WatchSubscription | null {
  return unwatch;
}

/// Paths currently mid-rename. The watcher fires "Renamed" events
/// while `api.move` is still awaiting, which races with our own
/// `rekeyTabsForRename` call: `tabsForPath(oldPath)` still matches
/// (tabs haven't been rekeyed yet), the resulting `refreshTabFromDisk`
/// tries to load the now-gone old path and stamps a stale "io error:
/// No such file" onto the tab. Adding both endpoints to this Set
/// before `api.move` and clearing them after the rekey lets the
/// watcher handler skip the refresh for paths it would have raced.
const movingPaths = new Set<string>();

function markOpenFileTabsMissing(): void {
  for (const node of Object.values(layout.nodes)) {
    if (node.kind !== "leaf") continue;
    for (const tab of allPaneTabs(node)) {
      if (tab.kind === "file" && !tab.fileMissing) {
        // markTabFileMissing retains both `content` and `saved`; a dirty
        // editor therefore remains recoverable while its backing path is gone.
        markTabFileMissing(tab.id);
      }
    }
  }
}

let rootReconciliation: Promise<void> | null = null;
let rootReconcileGeneration = 0;
let rootReconcileRerun = false;
let rootRetryTimer: ReturnType<typeof setTimeout> | null = null;
let rootRetryWake: (() => void) | null = null;

function waitRootRetry(delay: number): Promise<void> {
  return new Promise((resolve) => {
    rootRetryWake = resolve;
    rootRetryTimer = setTimeout(() => {
      rootRetryTimer = null;
      rootRetryWake = null;
      resolve();
    }, delay);
  });
}

/// One root-availability listing chain shared by reconnect, resume and lag
/// cues. The coded missing-root refusal is terminal; transient transport and
/// gateway failures retry at 250, 500, 750 and 1000 ms, with up to five total
/// requests whose own durations add to those waits. A second
/// cue while a list is in flight asks for at most one follow-up list, since
/// the first result may describe the root just before that cue. All lists and
/// retries share the same five-attempt budget.
export function reconcileWorkspaceRootAvailability(): Promise<void> {
  if (!windowCaps.workspace) return Promise.resolve();
  if (rootReconciliation) {
    rootReconcileRerun = true;
    return rootReconciliation;
  }
  const generation = rootReconcileGeneration;
  const run = async () => {
    let followedUp = false;
    for (let attempt = 1; attempt <= 5; attempt += 1) {
      if (generation !== rootReconcileGeneration) return;
      try {
        await refreshTree();
        if (rootReconcileRerun && !followedUp && attempt < 5) {
          rootReconcileRerun = false;
          followedUp = true;
          continue;
        }
        return;
      } catch (error) {
        if (generation !== rootReconcileGeneration) return;
        if (isWorkspaceRootMissingError(error)) {
          markOpenFileTabsMissing();
          return;
        }
        // refreshTree keeps the File Browser's persistent error. A real
        // refusal, or an exhausted transient, waits for a later cue.
        if (attempt === 5 || !isTransientApiError(error)) return;
        // The next retry also serves any cue that arrived during this list.
        rootReconcileRerun = false;
        await waitRootRetry(250 * attempt);
      }
    }
  };
  const pending = run();
  rootReconciliation = pending;
  void pending.finally(() => {
    if (rootReconciliation === pending) {
      rootReconciliation = null;
      rootReconcileRerun = false;
    }
  });
  return pending;
}

/// Whether this window shows or holds a draft, so that the drafts list is
/// worth asking for: a list was answered before, a tab is on a draft, or
/// workspace warnings are displayed.
function draftsInUse(): boolean {
  return drafts.loaded || hasWorkspaceDraftTab() ||
    ui.statusAction?.kind === "workspace-warnings" || workspaceWarningsDialog.open;
}

/// Fetch the drafts list again after a gap in what this window heard (a
/// reconnect, skipped frames, a return from the background), where it has a
/// use for it. The tabs of a lifetime the list no longer has are marked
/// missing as the answer lands.
export function resyncDrafts(): void {
  if (windowCaps.workspace && draftsInUse()) void refreshDrafts();
}

/// A draft event: a hint that a draft changed, here or in another window.
/// Every one refetches the list, which is what says which drafts exist. A
/// file written by another window raises the tab's changed-on-disk banner,
/// as a workspace file's frame does. A promotion moves the tab on the
/// draft's primary to the file it became; the lifetime's other tabs, and
/// the tabs of a discarded draft, are marked missing by the list. The
/// frame's window only spares this window its own banner.
function onDraftFrame(e: unknown): void {
  const frame = e as {
    event?: unknown;
    source?: FileIdentity | null;
    destination?: FileIdentity | null;
    source_w?: unknown;
  };
  const source =
    frame.source?.root === "draft" && frame.source.draft_id ? clientPathOf(frame.source) : null;
  if (source !== null) {
    if (frame.event === "promoted" && frame.destination?.root === "workspace") {
      followPromotedDraft(source, frame.destination.path);
    } else if (frame.event === "modified") {
      const ownEcho = typeof frame.source_w === "string" && frame.source_w === sessionWindowId();
      if (!ownEcho) {
        for (const { tabId } of tabsForPath(source)) flagExternalChange(tabId);
      }
    }
  }
  void refreshDrafts();
}

/// Whether a surface that shows the shared graph is open: a File Browser
/// (its inspector's references) or a graph tab.
function graphSurfaceOpen(): boolean {
  return hasBrowserTab() || hasGraphTab();
}

/// The workspace-relative file paths a `graph_applied` frame names; anything
/// but a non-empty string is dropped.
function graphAppliedPaths(e: unknown): string[] {
  const paths = (e as { paths?: unknown } | null)?.paths;
  if (!Array.isArray(paths)) return [];
  return paths.filter((p): p is string => typeof p === "string" && p.length > 0);
}

/// Watcher event handler shared by bootstrap and subsequent socket opens.
export function onWatchEvent(e: unknown): void {
  ui.lastWatch = Date.now();
  // The /ws stream carries multiple frame types under different
  // `type` discriminators (see chan-server/src/bus.rs). Watch
  // events fall through to the watch-event path below; progress events
  // route to the indexer-status sink so the bottom-left status pill
  // animates live as `Workspace::reindex_with` walks the workspace.
  const frameType = (e as { type?: string } | null)?.type;
  if (frameType === "watch_resync" && windowCaps.workspace) {
    // The broadcast receiver skipped frames. Older pages fall through to
    // their ordinary workspace refresh; this page also checks the root so
    // one missed Removed frame cannot leave stale File Browser rows.
    void reconcileWorkspaceRootAvailability();
    // A draft's frame may be among the skipped ones.
    resyncDrafts();
  }
  if (frameType === "draft") {
    onDraftFrame(e);
    return;
  }
  if (frameType === "window_command") {
    void handleWindowCommand(e);
    return;
  }
  if (frameType === "progress") {
    applyProgressEvent(
      (e as { event?: ProgressFrame } | null)?.event ?? null,
    );
    return;
  }
  if (frameType === "transfer_queue") {
    // Server-authoritative admission state for one of THIS window's transfers.
    // Routing is server-side by window id, so the frame is not re-checked here;
    // it is matched to a local record by transfer id alone, and an id we do not
    // know is dropped.
    applyTransferQueueFrame(
      e as { transfer_id: string; state: "waiting" | "active"; position?: number },
    );
    return;
  }
  if (frameType === "terminal_roster") {
    // Cross-window terminal roster snapshot. Full snapshot, so
    // apply wholesale; feeds the broadcast menu + indicator for terminals
    // in other windows of this tenant.
    applyTerminalRoster(
      (e as { sessions?: TerminalRosterEntry[] } | null)?.sessions ?? [],
    );
    return;
  }
  if (frameType === "session_client") {
    const { id, name_error } = e as { id?: unknown; name_error?: unknown };
    if (typeof id === "string") clientSession.id = id;
    if (typeof name_error === "string") setTransientStatus(name_error);
    return;
  }
  if (frameType === "session_identify_sync") {
    const ids = (e as { request_ids?: unknown }).request_ids;
    if (Array.isArray(ids)) syncClientIdentifications(ids.filter((id): id is string => typeof id === "string"));
    return;
  }
  if (frameType === "session_roster") {
    // Leader/followers snapshot for this tenant. Full snapshot, applied
    // wholesale; drives the handover overlay's leader/self awareness.
    applySessionRoster(
      (e as { participants?: SessionParticipant[]; leader?: string | null } | null) ?? {},
    );
    // Peer caret name flags resolve through this roster; restamp any
    // bound editors so a rename swaps flag text without flashing it.
    docSyncRosterChanged();
    // Scene collaborator labels resolve through the same roster.
    sceneSyncRosterChanged();
    return;
  }
  if (frameType === "graph_applied") {
    // The indexer wrote these files into the graph after their watch frames.
    // The cached graph is stale only now, so the frame is one more change of
    // the graph's quiet window. It is a cue for graph views alone: the files
    // changed earlier, so nothing relists, refreshes the workspace payload or
    // flags a tab.
    if (!windowCaps.workspace) return;
    noteGraphChanged(graphSurfaceOpen);
    if (hasGraphTab()) {
      // An empty list reads as a change to every scope, as for a watch
      // frame with no path.
      graphReloadSignal.paths = graphAppliedPaths(e);
      graphReloadSignal.nonce += 1;
    }
    return;
  }
  if (frameType === "fs_reset") {
    // A scope needs one authoritative one-level relist: its OS watch just
    // attached, failed, lost events, or the directory was replaced. Only
    // the standalone filesystem watcher emits these.
    const dir = (e as { dir?: string } | null)?.dir;
    if (typeof dir === "string") {
      void relistTreeDir(dir);
    }
    return;
  }
  const kind = (e as { kind?: string } | null)?.kind;
  if (kind === "config_changed") {
    // A sibling window flipped a setting (theme, fonts,
    // pane widths). Re-fetch and reflect.
    scheduleWorkspaceRefresh();
    return;
  }
  if (kind === "session_changed") {
    // A co-viewer of this `?w=` wrote the shared session blob. Filter +
    // refetch + reconcile live in the session-sync section below.
    onSessionChangedFrame(
      e as { w?: string; client?: string; deleted?: boolean },
    );
    return;
  }
  // Filesystem event from chan-server's WatchBroadcast. In a workspace
  // window, the server drops an echo of a write that named no window,
  // including a save of an existing file. A create, move or delete that
  // named a window reaches every window with its writer. In standalone
  // Files, every served mutation names its writer, including a text save.
  // A frame without a writer is an outside-server change or a served
  // write's echo that arrived after its note expired.
  //
  // Two reactions:
  //   1. Refresh the tree + workspace payload (file set / preferences
  //      may have changed).
  //   2. Flag the external change on any open tab pointing at the
  //      changed path (the dismissable "changed on disk" banner).
  //      The buffer is never silently reloaded: that would replace
  //      the doc and snap the caret mid-edit, and the next save's CAS
  //      check surfaces real conflicts via ConflictModal anyway.
  // Each watch path relists its exact loaded parent, even without a visible
  // File Browser. Frames during a first load request one follow-up listing;
  // a failed first load waits for the person's retry. Each parent has at most
  // one watch listing in flight and one start per 250 ms. A listing drops the
  // cached rows below a child it no longer holds as a directory, so a removed
  // or renamed directory leaves the tree.
  const innerForScope = (e as { event?: { kind?: string; path?: string; to?: string } } | null)
    ?.event;
  const providerLost = innerForScope?.kind === "ProviderError";
  const rootRemoved =
    innerForScope?.kind === "Removed" &&
    innerForScope.path === "" &&
    (innerForScope as { is_dir?: unknown }).is_dir === true;
  const watchedPaths = providerLost
    ? []
    : [innerForScope?.path, innerForScope?.to].filter(
        (p): p is string => typeof p === "string" && p.length > 0,
      );
  if ((rootRemoved || providerLost) && windowCaps.workspace) {
    void reconcileWorkspaceRootAvailability();
  }
  const loadedParents = new Set<string>();
  for (const path of watchedPaths) {
    if (isDraftPath(path)) continue;
    const parent = parentDir(path);
    if (tree.loadedDirs[parent] || tree.loadingDirs[parent]) loadedParents.add(parent);
  }
  for (const parent of loadedParents) queueWatchedParent(parent);
  // A standalone window has no workspace payload, graph, or index behind its
  // filesystem events: the sparse tree refresh and the per-tab external
  // flagging above/below are the whole reaction.
  if (windowCaps.workspace) {
    scheduleWorkspaceRefresh();
    // Tags / wiki-links / mentions may have changed. The cached graph
    // stays on screen through the burst and is fetched once after it.
    noteGraphChanged(graphSurfaceOpen);
    // A created, removed or moved path can change what any link resolves
    // to. An edit changes no path, so it keeps the kinds the pills hold.
    // Frames come in bursts, so the drop is one a burst shares.
    const changed = innerForScope?.kind;
    if (changed === "Created" || changed === "Removed" || changed === "Renamed") {
      forgetLinkKindsAtFrame();
    }
    if (hasGraphTab()) {
      // The cue for the open graph tabs, with the touched path(s); an
      // empty set means the event carried no path.
      graphReloadSignal.paths = watchedPaths;
      graphReloadSignal.nonce += 1;
    }
  }
  const inner = (e as { event?: { kind?: string; path?: string; to?: string } } | null)?.event;
  const paths = [inner?.path, inner?.to].filter(
    (p): p is string => typeof p === "string" && p.length > 0,
  );
  // The server stats the live user-write bit onto every watch frame:
  // chmod flips no mtime, so the reconciler and the banner path both
  // ignore it, and this is the only channel that keeps fsWritable (the
  // locked lamp, the editor's readOnly) in step with OS permissions.
  const frameWritable = (e as { writable?: unknown } | null)?.writable;
  // Both file surfaces attribute mutations to their writer. A frame may
  // name this window when `cs open` creates a file here, without a request
  // from this page. Every reaction still runs; only this window's tab
  // banner is skipped. Other writers and unattributed frames keep it.
  const sourceW = (e as { source_w?: unknown } | null)?.source_w;
  const ownEcho = typeof sourceW === "string" && sourceW === sessionWindowId();
  for (const p of paths) {
    // Skip watcher echoes for paths we're actively renaming: the
    // tab still holds the old path during the move's `await`, and a
    // refresh would read a vanished file and stamp a stale error.
    if (movingPaths.has(p)) continue;
    for (const { tabId } of tabsForPath(p)) {
      if (typeof frameWritable === "boolean") applyFsWritable(tabId, frameWritable);
      if (
        (inner?.kind === "Removed" || inner?.kind === "Renamed") &&
        p === inner.path
      ) {
        // Atomic-write patterns (temp + rename) make the file
        // vanish for a few ms before reappearing under the same
        // name; chan-server's self-write dedupe usually suppresses
        // the echo but races leak through, and external editors
        // skip the dedupe entirely. Debounce the missing check so
        // the panel doesn't flash for files that come right back.
        scheduleMissingFileCheck(tabId, p);
        continue;
      }
      // A Created / Modified frame after a missing-check was
      // scheduled means the file is back; cancel the pending check.
      // Do NOT silently reload the open doc: that replaces the buffer
      // and snaps the caret to line 1, col 1 mid-edit. Flag the
      // external change so the editor shows the dismissable "changed on
      // disk" banner instead.
      cancelMissingFileCheck(tabId);
      if (!ownEcho) flagExternalChange(tabId);
    }
  }
}

type WindowCommandDestination = {
  pane_id?: string | null;
  side?: PaneSide | null;
};

type DestinationWindowCommand = {
  destination?: WindowCommandDestination | null;
  focus?: boolean;
};

type WindowCommandFrame =
  | {
      // Open a WINDOW, not a tab: a file this window asked for landed in a
      // standalone window the server had to create, and on a browser surface
      // the page is what creates windows. chan-desktop never receives it --
      // its watcher opens the row natively.
      type: "window_command";
      window_id: string;
      command: "open_window";
      focus?: boolean;
      /// The target window, newly minted or reused while unheld, which also
      /// names the tab so a later routed open can reuse it.
      window: string;
      prefix: string;
      token?: string | null;
      path?: string | null;
    }
  | ({
      type: "window_command";
      window_id: string;
      command: "open_file";
      path: string;
    } & DestinationWindowCommand)
  | ({
      type: "window_command";
      window_id: string;
      command: "open_browser";
      path: string;
      select?: string | null;
      enter?: boolean | null;
    } & DestinationWindowCommand)
  | ({
      type: "window_command";
      window_id: string;
      command: "open_graph";
      path?: string | null;
      is_dir?: boolean | null;
    } & DestinationWindowCommand)
  | ({
      type: "window_command";
      window_id: string;
      command: "open_graph_link";
      link: string;
    } & DestinationWindowCommand)
  | ({
      type: "window_command";
      window_id: string;
      command: "open_term_new";
      cwd?: string | null;
      tab_name?: string | null;
      tab_group?: string | null;
      spawn_command?: string | null;
      env?: Record<string, string> | null;
    } & DestinationWindowCommand)
  | ({
      type: "window_command";
      window_id: string;
      // Open a terminal tab bound to an existing session: a tmux pane
      // session the connection bound to this window. A tab that already
      // shows the session is focused instead.
      command: "open_term_attach";
      session_id: string;
    } & DestinationWindowCommand)
  | {
      type: "window_command";
      window_id: string;
      // The desktop releases the tab without ending its session; a browser keeps it because the hidden control window has no page.
      command: "release_term";
      session_id: string;
      window: string;
    }
  | {
      type: "window_command";
      window_id: string;
      // The tmux connection this control window's terminal controlled ended
      // and the library made the window a plain terminal window: the page
      // leaves control mode and keeps the shell, which draws again.
      command: "control_release";
    }
  | {
      type: "window_command";
      window_id: string;
      // A tmux window's layout: the pane tree this window shows, with a
      // terminal tab per pane bound to the pane's session. Applied through
      // the layout reconciler, so tabs already attached move rather than
      // remount, a pane with no tab yet gets one, and a pane tmux closed
      // goes.
      command: "tmux_layout";
      layout: unknown;
    }
  | ({
      type: "window_command";
      window_id: string;
      command: "open_dashboard";
      carousel_index?: number | null;
      carousel_off?: boolean;
    } & DestinationWindowCommand)
  | {
      type: "window_command";
      window_id: string;
      command: "upload";
      path: string;
      root: TransferRoot;
    }
  | {
      type: "window_command";
      window_id: string;
      command: "download";
      path: string;
      // Server-resolved (the SPA names the download / a dir downloads as a zip).
      is_dir: boolean;
      root: TransferRoot;
    }
  | {
      type: "window_command";
      window_id: string;
      // `cs tunnel`: forwarded to the native host, which resolves the
      // devserver to dial from this window's own connection record.
      command: "tunnel_open";
      tunnel_id: string;
      proto: string;
      bind_addr: string;
      desktop_port: number;
      devserver_port: number;
      half_close?: boolean;
    }
  | {
      type: "window_command";
      window_id: string;
      command: "open_survey";
      survey: SurveySpec;
      // The target terminal's name (the survey's `--tab-name`), camelCase
      // per the survey contract. Present => attach to that
      // terminal only; absent/null => the window-wide fallback.
      tabName?: string | null;
    }
  | {
      type: "window_command";
      window_id: string;
      command: "close_survey";
      surveyId: string;
      reason: SurveyCloseReason;
      // Present for tab-targeted surveys. Omitted for tab-group surveys, which
      // render as the window-wide slot in each targeted window.
      tabName?: string | null;
    }
  | {
      type: "window_command";
      window_id: string;
      command: "survey_sync";
      // Every survey still open in this window, oldest first, each in the
      // `open_survey` shape; empty when none is.
      surveys: Array<{ survey: SurveySpec; tabName?: string | null }>;
    }
  | {
      type: "window_command";
      window_id: string;
      command: "pane_query";
      request_id: string;
    }
  | {
      type: "window_command";
      window_id: string;
      command: "pane_exec";
      request_id: string;
      op: PaneExecOp;
    }
  | ({
      type: "window_command";
      window_id: string;
      command: "team_spawned";
      group: string;
      members: SpawnedTeamMember[];
    } & DestinationWindowCommand)
  | {
      type: "window_command";
      window_id: string;
      command: "terminal_broadcast";
      session_id: string;
      on: boolean;
    }
  | { type: "window_command"; command: "session_identify" | "session_identify_end"; window_id: string; request_id: string }
  | {
      type: "window_command";
      window_id: string;
      command: "handover_prompt";
      request_id: string;
      from_window_id: string;
      from_name?: string | null;
    }
  | {
      type: "window_command";
      window_id: string;
      command: "clipboard_write";
      request_id: string;
      // The clipboard MIME (text/plain;charset=utf-8, text/html, image/png).
      mime: string;
      // base64 of the raw bytes to write.
      data_b64: string;
    }
  | {
      type: "window_command";
      window_id: string;
      command: "clipboard_read";
      request_id: string;
      // Which representation to emit: auto (image-first) | text | html | image.
      prefer: "auto" | "text" | "html" | "image";
    }
  | {
      type: "window_command";
      window_id: string;
      // `cs export` (Contract B): render `path` with the exporter for
      // `format`, upload to `out`, reply via /api/window/reply with `id`.
      command: "export-job";
      id: string;
      path: string;
      format: string;
      out: string;
      // True from a server that guards the job's uploads: each upload
      // names the job by `id` and writes `out` alone.
      guarded_upload?: boolean;
    }
  // The server ended the export job `id`, at its bound or because its
  // caller went: the window stops rendering it.
  | { type: "window_command"; window_id: string; command: "export-stop"; id: string }
  // The session leader discarded, hid, or showed this window; the
  // server targets the affected window's own socket. No payload.
  | { type: "window_command"; window_id: string; command: "window_discarded" }
  | { type: "window_command"; window_id: string; command: "window_hidden" }
  | { type: "window_command"; window_id: string; command: "window_shown" }
  // The caption on this window's library record changed. `label` is the new
  // text, empty when the user cleared it.
  | { type: "window_command"; window_id: string; command: "window_labeled"; label: string };

function resolveWindowCommandDestination(
  frame: DestinationWindowCommand,
): ResolvedTabDestination | null {
  const raw = (frame as { destination?: unknown }).destination;
  if (
    raw !== undefined &&
    raw !== null &&
    (typeof raw !== "object" || Array.isArray(raw))
  ) {
    setTransientStatus("placement failed: invalid destination");
    return null;
  }
  const destination = raw as WindowCommandDestination | null | undefined;
  const paneId = destination?.pane_id;
  if (paneId !== undefined && paneId !== null && (typeof paneId !== "string" || !paneId)) {
    setTransientStatus("placement failed: invalid pane");
    return null;
  }
  const side = destination?.side;
  if (side !== undefined && side !== null && side !== "a" && side !== "b") {
    setTransientStatus("placement failed: side must be a or b");
    return null;
  }
  const resolved = resolveTabDestination({
    paneId: paneId ?? undefined,
    side: side ?? undefined,
  });
  if (!resolved) {
    const requestedPane = paneId ?? layout.activePaneId;
    setTransientStatus(`placement failed: no such pane ${requestedPane}`);
  }
  return resolved;
}

/// A tab's display title for `cs pane`: a file tab's basename, else its
/// explicit `title`.
function paneTabTitle(tab: Tab): string {
  return tab.kind === "file" ? basename(tab.path) : tab.title;
}

/// The close-blocker for a tab, or null when it closes freely. A non-null
/// reason means `cs pane close*` needs `--force`: a file tab that holds text
/// that may be its only copy, or a live terminal. Mirrors the query's
/// `dirty` / `live` flags from public fields. For a tab attached to a live
/// doc session, `content !== saved` means "local edits the authority has not
/// confirmed yet" (tab.saved tracks the confirmed shadow), which is exactly
/// what should block an unforced close. A tab whose file went, or whose
/// draft is gone, may hold the only copy of its text however it reads
/// (`holdsOnlyCopyText`), and so may one whose file a check has not
/// answered for, which may be gone (`holdsUncheckedFileText`): the UI close
/// asks before it drops that text, and an unforced close from the CLI is
/// refused, saying so.
function paneCloseBlock(tab: Tab): string | null {
  if (tab.kind === "file") {
    if (holdsUnsavedText(tab)) return "unsaved changes";
    if (holdsGoneDraftText(tab)) return "may hold the only copy of a draft that is gone";
    if (holdsUncheckedFileText(tab)) return "its file may be gone; the check could not read it";
    if (holdsOnlyCopyText(tab)) return "may hold the only copy of a missing file";
  }
  if (tab.kind === "terminal" && tab.terminalSessionId) return "live terminal";
  return null;
}

/// Build a `cs pane` snapshot of one tab: its kind + title, whether it is
/// the pane's active tab, and the close-blocker flags the CLI surfaces
/// (`dirty` for an unsaved file, `live` for a running terminal).
function paneQueryTab(
  tab: Tab,
  activeTabId: string | null,
): { id: string; kind: string; title: string; active: boolean; dirty?: boolean; live?: boolean } {
  const snap: {
    id: string;
    kind: string;
    title: string;
    active: boolean;
    dirty?: boolean;
    live?: boolean;
  } = {
    id: tab.id,
    kind: tab.kind,
    title: paneTabTitle(tab),
    active: tab.id === activeTabId,
  };
  // For attached tabs `saved` is the doc session's confirmed shadow, so
  // `dirty` reads as "unconfirmed local edits" (sub-second transient);
  // for classic tabs it stays "unsaved against disk". A missing file's or a
  // gone draft's text reads dirty too: it may be the only copy.
  if (tab.kind === "file") snap.dirty = holdsOnlyCopyText(tab);
  if (tab.kind === "terminal") snap.live = !!tab.terminalSessionId;
  return snap;
}

/// All leaf (real, non-split) panes in the live layout.
function paneLeaves(): LeafNode[] {
  return Object.values(layout.nodes).filter((n): n is LeafNode => n.kind === "leaf");
}

/// Resolve a `cs pane` op's target pane: `paneId` when given, else the
/// active pane. Null when it does not resolve to a leaf pane.
function paneByIdOrActive(paneId: string | null | undefined): LeafNode | null {
  const id = paneId ?? layout.activePaneId;
  const node = layout.nodes[id];
  return node && node.kind === "leaf" ? node : null;
}

/// The `op` payload of a `pane_exec` window_command (internally tagged on
/// `kind`, mirroring the wire `PaneOp`).
type PaneExecOp =
  | { kind: "focus"; pane_id: string; side?: PaneSide | null }
  | { kind: "split"; pane_id?: string | null; dir: "right" | "bottom"; focus?: boolean }
  | { kind: "resize"; pane_id?: string | null; delta: number }
  | { kind: "equalize"; pane_id?: string | null }
  | { kind: "swap"; pane_id?: string | null; other_pane_id: string }
  | { kind: "close_tab"; pane_id?: string | null; tab_id?: string | null; force?: boolean }
  | { kind: "close_pane"; pane_id?: string | null; force?: boolean }
  | { kind: "close_all"; force?: boolean };

type PaneExecResult = {
  ok: boolean;
  summary: string;
  blocked: { tab: string; reason: string }[];
  paneId?: string;
  activeSide?: PaneSide;
};

/// Apply a `cs pane` exec op to the live `layout` and return the result the
/// CLI prints. Focus / split / resize mutate the layout directly; close ops
/// pre-check the dirty/live blocker on PUBLIC fields and, without `force`,
/// report the blocked tabs instead of closing (no UI dialog, since this is
/// a scripted command). Without `force` they first commit each tab's
/// buffered input, so a drawing's stroke still waiting for its serialize is
/// counted as unsaved. Once nothing blocks them, `closeTab`/`closePane` run
/// with `{ force: true }` either way, so the SPA's own confirm is bypassed.
/// A pane's close releases its tabs' live sessions at once only when the
/// command itself carries `force`: without it the sessions linger, so what
/// a live board takes after the check still reaches its authority.
async function applyPaneExec(op: PaneExecOp): Promise<PaneExecResult> {
  const blocked: { tab: string; reason: string }[] = [];
  switch (op.kind) {
    case "focus": {
      const p = paneByIdOrActive(op.pane_id);
      if (!p) return { ok: false, summary: `no such pane ${op.pane_id}`, blocked };
      focusPane(p.id, op.side ?? undefined);
      return {
        ok: true,
        summary: `focused pane ${p.id}`,
        blocked,
        paneId: p.id,
        activeSide: paneSide(p),
      };
    }
    case "split": {
      const p = paneByIdOrActive(op.pane_id);
      if (!p)
        return { ok: false, summary: `no such pane ${op.pane_id ?? layout.activePaneId}`, blocked };
      const paneId = splitPane(
        p.id,
        op.dir === "right" ? "row" : "column",
        "after",
        op.focus === true,
      );
      if (!paneId) return { ok: false, summary: "split limit reached", blocked };
      // Same rule as the Hybrid Nav split: a window with no workspace has no
      // welcome surface, so the new pane gets a terminal rather than sitting
      // blank.
      if (!windowCaps.workspace) openTerminalInPane(paneId, { focus: op.focus === true });
      return {
        ok: true,
        summary: `split pane ${p.id} ${op.dir}`,
        blocked,
        paneId,
        activeSide: "a",
      };
    }
    case "resize": {
      const p = paneByIdOrActive(op.pane_id);
      if (!p)
        return { ok: false, summary: `no such pane ${op.pane_id ?? layout.activePaneId}`, blocked };
      const ratio = resizePane(p.id, op.delta);
      if (ratio === null)
        return { ok: false, summary: `no such pane ${p.id}`, blocked };
      if (layout.rootId === p.id)
        return { ok: true, summary: "single pane, nothing to resize", blocked };
      return { ok: true, summary: `resized pane ${p.id} (ratio ${ratio.toFixed(2)})`, blocked };
    }
    case "equalize": {
      const p = paneByIdOrActive(op.pane_id);
      if (!p)
        return { ok: false, summary: `no such pane ${op.pane_id ?? layout.activePaneId}`, blocked };
      equalizePane(p.id);
      return {
        ok: true,
        summary: layout.rootId === p.id
          ? "single pane, nothing to equalize"
          : `equalized pane ${p.id}`,
        blocked,
      };
    }
    case "swap": {
      const source = paneByIdOrActive(op.pane_id);
      if (!source)
        return { ok: false, summary: `no such pane ${op.pane_id ?? layout.activePaneId}`, blocked };
      const other = paneByIdOrActive(op.other_pane_id);
      if (!other)
        return { ok: false, summary: `no such pane ${op.other_pane_id}`, blocked };
      if (!swapPanes(source.id, other.id)) {
        return { ok: false, summary: "source and destination panes must differ", blocked };
      }
      return {
        ok: true,
        summary: `swapped panes ${source.id} and ${other.id}`,
        blocked,
        paneId: other.id,
        activeSide: paneSide(other),
      };
    }
    case "close_tab": {
      const p = paneByIdOrActive(op.pane_id);
      if (!p)
        return { ok: false, summary: `no such pane ${op.pane_id ?? layout.activePaneId}`, blocked };
      const tabId = op.tab_id ?? paneActiveTabId(p);
      const tab = tabId ? allPaneTabs(p).find((t) => t.id === tabId) : undefined;
      if (!tab) return { ok: false, summary: "no tab to close", blocked };
      if (!op.force) flushTabEdits([tab]);
      const reason = paneCloseBlock(tab);
      if (reason && !op.force) {
        blocked.push({ tab: paneTabTitle(tab), reason });
        return { ok: false, summary: "blocked 1 tab", blocked };
      }
      await closeTab(p.id, tab.id, { force: true });
      return { ok: true, summary: "closed 1 tab", blocked };
    }
    case "close_pane": {
      const p = paneByIdOrActive(op.pane_id);
      if (!p)
        return { ok: false, summary: `no such pane ${op.pane_id ?? layout.activePaneId}`, blocked };
      if (!op.force) flushTabEdits(allPaneTabs(p));
      collectBlocks(allPaneTabs(p), op.force, blocked);
      if (blocked.length)
        return { ok: false, summary: `blocked ${blocked.length} tab(s)`, blocked };
      await closePane(p.id, { force: true, linger: !op.force });
      return { ok: true, summary: `closed pane ${p.id}`, blocked };
    }
    case "close_all": {
      const panes = paneLeaves();
      if (!op.force) flushTabEdits(panes.flatMap((p) => allPaneTabs(p)));
      for (const p of panes) collectBlocks(allPaneTabs(p), op.force, blocked);
      if (blocked.length)
        return { ok: false, summary: `blocked ${blocked.length} tab(s)`, blocked };
      let closed = 0;
      for (const id of panes.map((p) => p.id)) {
        const node = layout.nodes[id];
        if (node && node.kind === "leaf") {
          closed += allPaneTabs(node).length;
          await closePane(id, { force: true, linger: !op.force });
        }
      }
      return { ok: true, summary: `closed ${closed} tab(s)`, blocked };
    }
  }
}

/// Append each blocked tab in `tabs` (a dirty/live tab without `force`) to
/// `blocked`. A no-op when `force` is set.
function collectBlocks(
  tabs: Tab[],
  force: boolean | undefined,
  blocked: { tab: string; reason: string }[],
): void {
  if (force) return;
  for (const tab of tabs) {
    const reason = paneCloseBlock(tab);
    if (reason) blocked.push({ tab: paneTabTitle(tab), reason });
  }
}

/// Answer a `cs pane <exec>` request: apply the op to the live layout and
/// POST the result to `/api/window/reply`, unblocking the waiting CLI. A
/// thrown error is reported as a failed result rather than dropped, so the
/// CLI always gets a reply (or times out).
async function respondPaneExec(requestId: string, op: PaneExecOp): Promise<void> {
  let result: PaneExecResult;
  try {
    result = await applyPaneExec(op);
  } catch (e) {
    result = {
      ok: false,
      summary: `error: ${errorText(e)}`,
      blocked: [],
    };
  }
  if (result.ok) scheduleSessionSave();
  try {
    await api.windowReply({ requestId, payload: result });
  } catch {
    // Stale/timed-out request id -> the route 404s; nothing to do.
  }
}

/// Answer a `cs pane` layout query: serialize the live `layout` (every leaf
/// pane, its tabs, which pane/tab is selected) and POST it to
/// `/api/window/reply`, which unblocks the waiting CLI. Read-only - no tab
/// or pane mutation, so no session save. The CLI may have already timed out
/// (5s) or disconnected, in which case the reply route 404s the stale id;
/// there is nothing to surface in the UI for a query, so swallow it.
async function respondPaneQuery(requestId: string): Promise<void> {
  const panes = Object.values(layout.nodes)
    .filter((n): n is LeafNode => n.kind === "leaf")
    .map((pane) => {
      const sideSnapshot = (side: PaneSide) => {
        const activeTabId = paneActiveTabId(pane, side);
        return {
          activeTabId,
          tabs: paneTabs(pane, side).map((tab) => paneQueryTab(tab, activeTabId)),
        };
      };
      return {
        id: pane.id,
        active: pane.id === layout.activePaneId,
        activeSide: paneSide(pane),
        sides: {
          a: sideSnapshot("a"),
          b: sideSnapshot("b"),
        },
      };
    });
  try {
    await api.windowReply({
      requestId,
      payload: {
        windowId: sessionWindowId(),
        activePaneId: layout.activePaneId,
        panes,
      },
    });
  } catch {
    // Stale/timed-out request id -> the route 404s; nothing to do.
  }
}

/// Answer a `cs copy`: write the pushed bytes onto the clipboard and POST an
/// `{ ok }` / `{ error }` ack to `/api/window/reply`, unblocking the waiting
/// CLI. A browser clipboard write can fail on a missing user gesture or
/// permission, so the error is reported (not swallowed) and the CLI exits
/// non-zero. Transient, no session save.
async function respondClipboardWrite(
  requestId: string,
  mime: string,
  dataB64: string,
): Promise<void> {
  let payload: { ok: true } | { ok: false; error: string };
  try {
    await writeClipboardPayload(mime, base64ToBytes(dataB64));
    payload = { ok: true };
  } catch (e) {
    payload = { ok: false, error: hintClipboardError(e) };
  }
  try {
    await api.windowReply({ requestId, payload });
  } catch (e) {
    warnUnlessStaleReply(e);
  }
}

/// Resolve a survey's target `tabName` (a terminal's `--tab-name`) to the SPA
/// tab id its per-terminal overlay renders on, or null when no terminal matches
/// (the survey then uses the window-wide fallback). The display title is the
/// server-settled live name used by every by-name operation.
function terminalSlotForName(name: string): string | null {
  const t = allTerminalTabs().find((tab) => tab.title === name);
  return t?.id ?? null;
}

function isSurveyCloseReason(value: unknown): value is SurveyCloseReason {
  return (
    value === "cancelled" ||
    value === "timed_out" ||
    value === "answered_elsewhere"
  );
}

/// Open the Files app's gesture-driven picker. chan-desktop streams paths through Rust; a browser's or a phone app's selection uses the shared transfer queue.
export function raiseUploadPicker(destDir: string, root?: TransferRoot, filesApp = true): void {
  if (hostRunsTransfer("upload_files_native")) {
    void raiseDesktopUploadPicker(destDir, root, filesApp);
    return;
  }
  const input = document.createElement("input");
  input.type = "file";
  input.multiple = true;
  input.style.display = "none";
  input.addEventListener(
    "change",
    () => {
      const files = input.files;
      input.remove();
      if (files && files.length > 0) void fileOps.uploadFilesTo(destDir, files, root);
    },
    { once: true },
  );
  // Reclaim the detached input when the picker is dismissed without a pick
  // (the `change` event never fires on cancel).
  input.addEventListener("cancel", () => input.remove(), { once: true });
  document.body.appendChild(input);
  input.click();
}

export function raiseReplacePicker(targetPath: string): void {
  if (hostRunsTransfer("upload_files_native")) {
    void raiseDesktopReplacePicker(targetPath);
    return;
  }
  const input = document.createElement("input");
  input.type = "file";
  input.style.display = "none";
  input.addEventListener(
    "change",
    () => {
      const file = input.files?.[0];
      input.remove();
      if (file) void fileOps.replaceFileAt(targetPath, file);
    },
    { once: true },
  );
  input.addEventListener("cancel", () => input.remove(), { once: true });
  document.body.appendChild(input);
  input.click();
}

async function raiseDesktopUploadPicker(destDir: string, root: TransferRoot | undefined, filesApp: boolean): Promise<void> {
  const selection = activeBrowserSelection();
  try {
    // The picked files name the transfer's row, as a browser upload's do.
    const uploaded = await runDesktopUpload(
      { dir: destDir, multiple: true },
      null,
      root,
      filesApp,
    );
    if (uploaded.length === 0) return;
    if (uploadShowsInTree(root)) {
      // One listing for the batch; the watch relists show its rows meanwhile.
      await refreshTreeForPath(uploaded[uploaded.length - 1]!.path);
      revealAndSelect(uploaded[uploaded.length - 1]!.path, selection);
    }
    setTransientStatus(
      uploaded.length === 1
        ? `Uploaded '${uploaded[0]!.path}'`
        : `Uploaded ${uploaded.length} files`,
    );
  } catch (err) {
    // A failed or cancelled native batch cannot say which of its files
    // landed first.
    if (uploadShowsInTree(root)) await refreshTreeAtOrAbove(destDir);
    reportDesktopUploadError(err);
  }
}

async function raiseDesktopReplacePicker(targetPath: string): Promise<void> {
  const selection = activeBrowserSelection();
  try {
    const uploaded = await runDesktopUpload(
      { path: targetPath, multiple: false },
      targetPath.split("/").pop() || targetPath,
    );
    if (uploaded.length === 0) return;
    await refreshTreeForPath(targetPath);
    const ends = await refreshReplacedTabs(targetPath);
    revealAndSelect(targetPath, selection);
    setTransientStatus(replacedStatus(targetPath, ends));
  } catch (err) {
    reportDesktopUploadError(err);
  }
}

/// Reload every clean tab open on a replaced file, one after another, and
/// answer how each one ended.
async function refreshReplacedTabs(targetPath: string): Promise<(RefreshEnd | null)[]> {
  const ends: (RefreshEnd | null)[] = [];
  for (const tab of tabsForPath(targetPath)) ends.push(await refreshTabFromDisk(tab.tabId));
  return ends;
}

/// What a replace says once its open tabs reloaded: each tab that did not
/// take the new text keeps the text it had, and the line counts them by
/// why, out of the tabs open on the file. A load another load or a close
/// ended says nothing, and nor does a tab that closed meanwhile.
function replacedStatus(targetPath: string, ends: readonly (RefreshEnd | null)[], how = ""): string {
  const open = ends.filter((end): end is RefreshEnd => end !== null);
  const count = (...why: RefreshEnd[]): number => open.filter((end) => why.includes(end)).length;
  const tabs = (n: number): string =>
    n < open.length ? `${n} of its ${open.length} open tabs` : n === 1 ? "its open tab" : `its ${n} open tabs`;
  const parts: string[] = [];
  const unsaved = count("unsaved");
  if (unsaved > 0) {
    parts.push(`${tabs(unsaved)} ${unsaved === 1 ? "has" : "have"} unsaved changes and ${unsaved === 1 ? "was" : "were"} not reloaded`);
  }
  const failed = count("failed", "missing");
  if (failed > 0) {
    parts.push(`reloading ${tabs(failed)} failed, and ${failed === 1 ? "the tab keeps the text it had" : "they keep the text they had"}`);
  }
  const edited = count("edited");
  if (edited > 0) {
    parts.push(`${tabs(edited)} ${edited === 1 ? "was" : "were"} edited during the reload and ${edited === 1 ? "keeps its" : "keep their"} text`);
  }
  const kept = count("kept");
  if (kept > 0) {
    parts.push(`${tabs(kept)} ${kept === 1 ? "keeps text that may be its only copy" : "keep text that may be their only copy"}, unsaved`);
  }
  const replaced = `Replaced '${targetPath}'${how}`;
  return parts.length === 0 ? replaced : `${replaced}; ${parts.join("; ")}`;
}

/// A desktop upload's cancel reads as a browser upload's: the transient
/// "Upload cancelled" and no failure line. A failure keeps its line.
function reportDesktopUploadError(err: unknown): void {
  if (err instanceof Error && err.name === "AbortError") {
    setTransientStatus("Upload cancelled");
    return;
  }
  ui.status = `upload failed: ${errorText(err)}`;
  ui.statusKind = "persistent";
}

/// The terminal tab of this window attached to `sessionId`, with its pane.
function locateTerminalBySession(sessionId: string): { paneId: string; tab: TerminalTab } | null {
  for (const node of Object.values(layout.nodes)) {
    if (node.kind !== "leaf") continue;
    for (const tab of allPaneTabs(node)) {
      if (tab.kind === "terminal" && tab.terminalSessionId === sessionId) {
        return { paneId: node.id, tab };
      }
    }
  }
  return null;
}

/// A direct attach notice, broadcast or terminal PUT refusal all retire the
/// same window. A failed native close cannot make this identity writable again.
function handleLibraryWindowDiscard(): void {
  windowDiscardedByLibrary = true;
  // A late notice must not leave a failed-close message promising more saves.
  if (failedWindowCloseReason !== null && ui.status === windowCloseFailureMessage(failedWindowCloseReason, false)) {
    setTransientStatus(windowCloseFailureMessage(failedWindowCloseReason, true));
  }
  // A PUT already in flight can land after the leader's DELETE. If no
  // follow-up DELETE is armed for that write, clean it up without reaping.
  if (sessionWrite && discardAfterWrite !== sessionWrite) {
    void discardWindowSession({ reap: false });
  } else {
    discardWindowSessionLocal();
  }
  // The native desktop follows its window watcher; the phone returns to
  // Computers and a plain browser raises the leader-close cover.
  if (isTauriDesktop()) {
    void returnMobileToComputersIfSupported();
    return;
  }
  markWindowDiscarded();
}

async function handleWindowCommand(raw: unknown): Promise<void> {
  const frame = raw as Partial<WindowCommandFrame> | null;
  if (!frame || frame.window_id !== sessionWindowId()) return;
  if (frame.command === "window_discarded") {
    handleLibraryWindowDiscard();
    return;
  }
  if (frame.command === "window_hidden") {
    // The leader hid this window (its record persists, hidden). Raise the
    // "hidden by the leader" overlay on the web, or return chan-ios's single
    // webview to Computers; multi-window desktop follows its watcher.
    if (isTauriDesktop()) {
      void returnMobileToComputersIfSupported();
      return;
    }
    markWindowHidden();
    return;
  }
  if (frame.command === "window_shown") {
    // The record is visible again, so remove its hidden cover. Native desktop
    // windows follow the watcher and do not use this cover. Check the server
    // instance here because a hidden page cannot reload at a reconnect.
    if (isTauriDesktop()) return;
    clearWindowHidden();
    void checkServerInstance();
    return;
  }
  if (frame.command === "window_labeled" && typeof frame.label === "string") {
    // The caption changed from the launcher. Every surface keeps it for the
    // window tab bar's title; only a browser retitles its document, since a
    // desktop window's name is its OS titlebar, which the window watcher
    // retitles.
    applyWindowLabel(frame.label);
    return;
  }
  if (frame.command === "open_window") {
    // A file routed out of this window landed in a standalone window with no
    // live page. On this surface, this page offers the window as a tab.
    await openRoutedWindowTab(frame);
    return;
  }
  if (frame.command === "open_file" && typeof frame.path === "string") {
    // A path from outside the page is a workspace path. One that holds a
    // draft's mark is refused: a draft's client path is built by the
    // identity module alone.
    if (isDraftClientPath(frame.path)) return;
    const destination = resolveWindowCommandDestination(frame);
    if (!destination) return;
    // `cs open {path}` is an explicit CLI open: land at document top.
    await openInPane(destination.paneId, frame.path, {
      landAtTop: true,
      side: destination.side,
      focus: frame.focus === true,
    });
    setTransientStatus(`opened ${frame.path}`);
    return;
  }
  if (frame.command === "open_browser" && typeof frame.path === "string") {
    if (isDraftClientPath(frame.path)) return;
    if (typeof frame.select === "string" && isDraftClientPath(frame.select)) return;
    const destination = resolveWindowCommandDestination(frame);
    if (!destination) return;
    if (frame.enter === true) {
      revealPathInBrowser(frame.path, {
        enter: true,
        inspectorOpen: true,
        destination,
        focus: frame.focus === true,
      });
    } else {
      const selected = typeof frame.select === "string" ? frame.select : frame.path;
      revealPathInBrowser(selected, {
        inspectorOpen: true,
        destination,
        focus: frame.focus === true,
      });
      if (typeof frame.select === "string" && frame.focus === true) openMediaViewer(frame.select);
    }
    setTransientStatus(
      frame.select ? `selected ${frame.select}` : `opened ${frame.path || "/"}`,
    );
    scheduleSessionSave();
    return;
  }
  if (frame.command === "open_graph") {
    const destination = resolveWindowCommandDestination(frame);
    if (!destination) return;
    if (typeof frame.path === "string" && frame.path) {
      if (frame.is_dir) openGraphForDirectory(frame.path, destination, frame.focus === true);
      else openGraphForFile(frame.path, destination, frame.focus === true);
      setTransientStatus(`graph: ${frame.path}`);
    } else {
      openGraphForWorkspace(destination, frame.focus === true);
      setTransientStatus("opened graph");
    }
    scheduleSessionSave();
    return;
  }
  if (frame.command === "open_graph_link" && typeof frame.link === "string") {
    const destination = resolveWindowCommandDestination(frame);
    if (!destination) return;
    if (openGraphFromLink(frame.link, destination, frame.focus === true)) {
      setTransientStatus("opened graph link");
    } else {
      setTransientStatus("could not open graph link");
    }
    return;
  }
  if (frame.command === "open_term_new") {
    const destination = resolveWindowCommandDestination(frame);
    if (!destination) return;
    const tab = openTerminalInPane(destination.paneId, {
      cwd: typeof frame.cwd === "string" ? frame.cwd : undefined,
      title: typeof frame.tab_name === "string" ? frame.tab_name : undefined,
      group: typeof frame.tab_group === "string" ? frame.tab_group : undefined,
      spawnCommand:
        typeof frame.spawn_command === "string" ? frame.spawn_command : undefined,
      spawnEnv:
        frame.env && typeof frame.env === "object" && !Array.isArray(frame.env)
          ? { ...frame.env }
          : undefined,
      side: destination.side,
      focus: frame.focus === true,
    });
    if (tab?.spawnCommand) tab.cliCommandPending = true;
    // A CLI-opened tab can be reloaded before the debounced layout write runs.
    persistStateToHash();
    setTransientStatus("opened terminal");
    scheduleSessionSave();
    return;
  }
  if (frame.command === "open_term_attach") {
    const sessionId = typeof frame.session_id === "string" ? frame.session_id : "";
    if (!sessionId) return;
    const existing = locateTerminalBySession(sessionId);
    if (existing) {
      selectTabInPane(existing.paneId, existing.tab.id);
      return;
    }
    const destination = resolveWindowCommandDestination(frame);
    if (!destination) return;
    const tab = openTerminalInPane(destination.paneId, { sessionId, side: destination.side });
    // A bound tab takes its name from the session's frame; it waits for no
    // minted one.
    if (tab) setTerminalPendingGlobalName(tab, false);
    scheduleSessionSave();
    return;
  }
  if (frame.command === "release_term") {
    // A hidden control window has no browser page; its source tab holds the session until tmux detaches.
    if (!isTauriDesktop()) return;
    const sessionId = typeof frame.session_id === "string" ? frame.session_id : "";
    if (!sessionId) return;
    const found = locateTerminalBySession(sessionId);
    if (!found) return;
    // The desktop's target window holds the session, so releasing the source tab must not kill it.
    markTerminalMovingOut(found.tab.id);
    void closeTab(found.paneId, found.tab.id, { force: true });
    return;
  }
  if (frame.command === "control_release") {
    releaseControlMode();
    return;
  }
  if (frame.command === "tmux_layout") {
    if (!isTmuxLayoutNode(frame.layout)) return;
    setTmuxLayout(frame.layout);
    reconcileLayout(tmuxLayoutToSer(frame.layout));
    scheduleSessionSave();
    return;
  }
  if (frame.command === "open_dashboard") {
    // A control window and a pane showing a tmux pane draw no tab strip, so
    // a Dashboard there would hide the terminal with no strip to switch back.
    if (ui.terminalControl) {
      setTransientStatus("no dashboard in a control window");
      return;
    }
    const destination = resolveWindowCommandDestination(frame);
    if (!destination) return;
    // Apply the server's carousel_index and/or carousel_off to the freshly
    // spawned dashboard tab. carouselSlide + autoRotate are stable
    // DashboardTab fields; --carousel-off maps to autoRotate=false.
    const slide =
      typeof frame.carousel_index === "number" && frame.carousel_index >= 0
        ? Math.floor(frame.carousel_index)
        : undefined;
    const opened = openDashboardInPane(destination.paneId, {
      slide,
      autoRotate: frame.carousel_off === true ? false : undefined,
      side: destination.side,
      focus: frame.focus === true,
    });
    if (!opened) {
      setTransientStatus("no dashboard in a tmux pane");
      return;
    }
    setTransientStatus("opened dashboard");
    scheduleSessionSave();
    return;
  }
  if (frame.command === "upload" && typeof frame.path === "string") {
    if (hostRunsTransfer("upload_files_native")) raiseUploadPicker(frame.path, frame.root, false);
    else requestUpload(frame.path, frame.root, (path, files, root) => {
      void fileOps.uploadFilesTo(path, files, root);
    });
    setTransientStatus(`upload to ${frame.path || "/"}`);
    return;
  }
  if (frame.command === "download" && typeof frame.path === "string") {
    // `cs download`: reuse the Inspector's download-with-progress action.
    fileOps.downloadPathWithProgress(frame.path, frame.is_dir === true, frame.root);
    setTransientStatus(`downloading ${frame.path || "/"}`);
    return;
  }
  if (
    frame.command === "tunnel_open" &&
    typeof frame.tunnel_id === "string" &&
    typeof frame.proto === "string" &&
    typeof frame.bind_addr === "string" &&
    typeof frame.desktop_port === "number" &&
    typeof frame.devserver_port === "number"
  ) {
    // `cs tunnel`: only a native app, the desktop or a phone, can bind the
    // listener and answer the devserver over its own control socket. A
    // browser tab has no way to answer, so say so visibly instead of letting
    // the blocked CLI time out in silence.
    if (!isTauriDesktop()) {
      setTransientStatus("cs tunnel needs this window open in the desktop or phone app");
      return;
    }
    try {
      await openReverseTunnel({
        tunnel_id: frame.tunnel_id,
        proto: frame.proto,
        bind_addr: frame.bind_addr,
        desktop_port: frame.desktop_port,
        devserver_port: frame.devserver_port,
        half_close: frame.half_close === true,
      });
    } catch (err) {
      // The app refused (udp, gateway attach, no live connection, a phone's
      // limits) or the ACL denied. Bind failures, and a phone's refusals once
      // it knows the devserver, are reported to the devserver by the native
      // side; everything else only surfaces here.
      console.warn("openReverseTunnel: open_reverse_tunnel IPC failed", err);
      setTransientStatus(`tunnel failed: ${errorText(err)}`);
    }
    return;
  }
  if (frame.command === "open_survey" && frame.survey) {
    // `cs terminal survey` raised a survey on this window. When the frame
    // names a target terminal (`tabName`, the survey's --tab-name), attach the
    // survey to THAT terminal only; otherwise (a --tab-group broadcast, an
    // unmatched name, or a frame without tabName) fall back
    // to the window-wide overlay. Resolve the name to
    // the SPA tab id (the slot the per-terminal overlay renders on). The reply
    // round-trip (POST /api/survey/reply) unblocks the waiting CLI. No session
    // save: a survey is transient, not layout.
    const slot = frame.tabName ? terminalSlotForName(frame.tabName) : null;
    showSurvey(frame.survey, slot);
    return;
  }
  if (
    frame.command === "close_survey" &&
    typeof frame.surveyId === "string" &&
    isSurveyCloseReason(frame.reason)
  ) {
    // The server-side survey request is gone: another window answered first,
    // the timeout elapsed, or the control side cancelled. Close only the
    // matching survey overlay. A tabName keeps tab-targeted surveys per-terminal;
    // group surveys omit it and close the window-wide slot. A visible Rich
    // Prompt composer is an independent overlay, not the survey's reply surface,
    // so it is left untouched.
    const slotHint = frame.tabName ? terminalSlotForName(frame.tabName) : undefined;
    closeSurveyFromRemote(frame.surveyId, slotHint ?? undefined);
    return;
  }
  if (frame.command === "survey_sync" && Array.isArray(frame.surveys)) {
    // The surveys the server still waits on in this window, sent to this
    // socket on every attach and after it lagged, since `open_survey` and
    // `close_survey` go out once and a socket that was down or behind misses
    // them. The overlays converge on the list: one whose close never arrived
    // goes, and one whose open never arrived is raised, on the slot its
    // `tabName` resolves to as the open arm resolves it. Both of those frames
    // still apply in arrival order around a sync, and the Rich Prompt
    // composers are untouched.
    syncSurveys(
      frame.surveys
        .filter((listed) => typeof listed?.survey?.surveyId === "string")
        .map((listed) => ({
          spec: listed.survey,
          slot: listed.tabName ? terminalSlotForName(listed.tabName) : null,
        })),
    );
    return;
  }
  if (frame.command === "session_identify" && typeof frame.request_id === "string") {
    identifyClient(frame.request_id);
    return;
  }
  if (frame.command === "session_identify_end" && typeof frame.request_id === "string") {
    endClientIdentification(frame.request_id);
    return;
  }
  if (
    frame.command === "handover_prompt" &&
    typeof frame.request_id === "string" &&
    typeof frame.from_window_id === "string"
  ) {
    // `cs session handover`: a follower asked to take leadership and this
    // window is the leader. Raise the handover prompt; accept/reject POSTs the
    // reply that unblocks the requester. Transient, no session save.
    showHandover({
      requestId: frame.request_id,
      fromWindowId: frame.from_window_id,
      fromName: typeof frame.from_name === "string" ? frame.from_name : null,
    });
    return;
  }
  if (frame.command === "pane_query" && typeof frame.request_id === "string") {
    // `cs pane` asked this window for its tab/pane layout; serialize it and
    // POST it back to unblock the waiting CLI. Read-only, no session save.
    await respondPaneQuery(frame.request_id);
    return;
  }
  if (frame.command === "pane_exec" && typeof frame.request_id === "string" && frame.op) {
    // `cs pane <exec>` asked this window to mutate its layout; apply the op
    // and POST the result back to unblock the waiting CLI.
    await respondPaneExec(frame.request_id, frame.op);
    return;
  }
  if (frame.command === "team_spawned" && Array.isArray(frame.members)) {
    // A CLI `cs terminal team new|load` spawned a team in this window;
    // surface each member by opening a terminal tab attached to its live
    // session.
    const destination = resolveWindowCommandDestination(frame);
    if (!destination) return;
    surfaceTeamSpawn(
      typeof frame.group === "string" ? frame.group : "",
      frame.members,
      destination,
      frame.focus === true,
    );
    return;
  }
  if (
    frame.command === "terminal_broadcast" &&
    typeof frame.session_id === "string" &&
    typeof frame.on === "boolean"
  ) {
    // Another window's broadcast menu toggled one of THIS window's terminals
    // (group-wide Select All / per-row). Flip the local tab so the existing
    // `set-broadcast` sync + sign + fan all run unchanged.
    setTerminalBroadcastBySession(frame.session_id, frame.on);
    return;
  }
  if (
    frame.command === "clipboard_write" &&
    typeof frame.request_id === "string" &&
    typeof frame.mime === "string" &&
    typeof frame.data_b64 === "string"
  ) {
    // `cs copy` pushed bytes to write onto this window's clipboard; write them
    // and POST the ack back to unblock the CLI.
    await respondClipboardWrite(frame.request_id, frame.mime, frame.data_b64);
    return;
  }
  if (
    frame.command === "clipboard_read" &&
    typeof frame.request_id === "string" &&
    typeof frame.prefer === "string"
  ) {
    // `cs paste` asked this window for its clipboard; read it and POST the
    // bytes back to unblock the CLI.
    await respondClipboardRead(frame.request_id, frame.prefer);
    return;
  }
  if (
    frame.command === "export-job" &&
    typeof frame.id === "string" &&
    typeof frame.path === "string" &&
    typeof frame.format === "string" &&
    typeof frame.out === "string"
  ) {
    // `cs export` pushed a render job to this window; the export engine
    // (dynamic import: pdf machinery loads only when a job arrives) does
    // render -> upload -> reply. An engine that cannot be loaded is the
    // job's failure and is answered here, so the command ends with the
    // error and not at its bound. The job is held by its id from this
    // frame to its end, for an export-stop to find.
    const job = new AbortController();
    exportJobs.set(frame.id, job);
    let engine: typeof import("../editor/pdf_export");
    try {
      engine = await import("../editor/pdf_export");
    } catch (e) {
      exportJobs.delete(frame.id);
      const error = errorText(e);
      try {
        await api.windowReply({ requestId: frame.id, payload: { ok: false, error } });
      } catch (replyError) {
        // 404: the command has ended already. Anything else leaves it
        // waiting blind, so it is said.
        if ((replyError as { status?: number } | null)?.status !== 404) {
          console.warn("export-job reply POST failed", replyError);
        }
      }
      return;
    }
    try {
      await engine.respondExportJob(
        {
          id: frame.id,
          path: frame.path,
          format: frame.format,
          out: frame.out,
          guarded_upload: frame.guarded_upload === true,
        },
        effectiveHybridSurfaceTheme("editor") === "dark" ? "dark" : "light",
        {},
        job.signal,
      );
    } finally {
      exportJobs.delete(frame.id);
    }
    return;
  }
  if (frame.command === "export-stop" && typeof frame.id === "string") {
    // A stop for a job this window is not running finds nothing.
    exportJobs.get(frame.id)?.abort();
    return;
  }
}

/// The export jobs this window is running, each with what stops it.
const exportJobs = new Map<string, AbortController>();

/// One member of a `team_spawned` push: the registry-settled tab name, the
/// live session id to attach, and the config's grid coordinate when the CLI
/// spawn honors a positioned layout (absent in tabs mode and under `--tabs`).
type SpawnedTeamMember = {
  tab_name: string;
  session_id: string;
  position?: { row: number; col: number };
};

/// A member's validated grid coordinate, or null for a tabs-mode member (or
/// a malformed one, which degrades to the cell-0 fallback rather than
/// refusing the whole team).
function memberPosition(m: SpawnedTeamMember): { row: number; col: number } | null {
  const pos = m?.position;
  if (!pos || typeof pos !== "object") return null;
  const { row, col } = pos as { row?: unknown; col?: unknown };
  if (!Number.isInteger(row) || !Number.isInteger(col)) return null;
  if ((row as number) < 0 || (col as number) < 0) return null;
  return { row: row as number, col: col as number };
}

/// Carve the destination pane into the members' R x C grid and return a
/// cell resolver, mirroring the Team Work dialog's split path
/// (`resolveWorkerPanes`): the seed pane is cell 0 and unpositioned members
/// fall back to it. Returns null in tabs mode (no member positioned) and
/// for an implausible derived grid (past the server's 9-pane cap, e.g. a
/// frame from a drifted server): stacking beats carving a bad grid.
///
/// When the grid has a member-free cell and the seed pane already holds
/// tabs (the host terminal driving `cs terminal team`), the seed's content
/// moves to the first free cell so the host keeps a pane of its own
/// instead of hiding behind the member in cell 0.
function carveTeamGrid(
  members: SpawnedTeamMember[],
  seedPaneId: string,
  focus: boolean,
): ((position: { row: number; col: number } | null) => string) | null {
  const positioned = members
    .map(memberPosition)
    .filter((p): p is { row: number; col: number } => p !== null);
  if (positioned.length === 0) return null;
  const rows = Math.max(...positioned.map((p) => p.row)) + 1;
  const cols = Math.max(...positioned.map((p) => p.col)) + 1;
  if (rows * cols > 9) return null;
  const seed = layout.nodes[seedPaneId];
  const seedHadTabs =
    seed?.kind === "leaf" && paneTabs(seed, "a").length + paneTabs(seed, "b").length > 0;
  const focusedPaneId = layout.activePaneId;
  const cells = buildSplitGrid(seedPaneId, rows, cols);
  if (!focus) layout.activePaneId = focusedPaneId;
  const occupied = new Set(positioned.map((p) => p.row * cols + p.col));
  // An unpositioned member in a positioned team shares cell 0 (the
  // dialog's fallback), so cell 0 counts as occupied for the host move.
  if (members.some((m) => memberPosition(m) === null)) occupied.add(0);
  if (seedHadTabs && occupied.has(0)) {
    const free = cells.findIndex((_, idx) => !occupied.has(idx));
    if (free > 0) swapPanes(cells[0]!, cells[free]!);
  }
  return (position) => cells[position ? position.row * cols + position.col : 0] ?? cells[0]!;
}

/// Surface a CLI-spawned team. The server already started each PTY; open
/// a terminal tab ATTACHED to each live `session_id` (not a fresh session),
/// grouped under the team's group, so a `cs terminal team new|load` from the
/// CLI shows up in this window instead of only on the next attach. Members
/// carrying grid positions carve the destination pane into the config's
/// pane grid (the same layout the Team Work dialog builds); the rest stack
/// in the destination pane.
function surfaceTeamSpawn(
  group: string,
  members: SpawnedTeamMember[],
  destination: ResolvedTabDestination,
  focus: boolean,
): void {
  const paneForPosition = carveTeamGrid(members, destination.paneId, focus);
  let opened = 0;
  let leadPaneId: string | null = null;
  let leadTabId: string | null = null;
  for (const m of members) {
    if (!m || typeof m.session_id !== "string" || !m.session_id) continue;
    const paneId = paneForPosition
      ? paneForPosition(memberPosition(m))
      : destination.paneId;
    const tab = openTerminalInPane(paneId, {
      sessionId: m.session_id,
      title: typeof m.tab_name === "string" && m.tab_name ? m.tab_name : undefined,
      group: group || undefined,
      side: destination.side,
      focus,
    });
    if (!tab) continue;
    leadPaneId ??= paneId;
    leadTabId ??= tab.id;
    opened += 1;
  }
  if (opened > 0) {
    // The server pushes lead-first; a grid build walks the active pane to
    // the bottom-right cell, so land focus back on the lead's pane (the
    // dialog restores focus to the lead the same way).
    if (focus && leadPaneId && leadTabId) selectTabInPane(leadPaneId, leadTabId);
    setTransientStatus(`team: opened ${opened} terminal(s)`);
    scheduleSessionSave();
  }
}

function onWatchStatus(status: WsStatus, attempt: number, drop?: import("../api/transport").WatchDrop): void {
  ui.ws = status;
  ui.wsAttempt = attempt;
  setConnectionWatchStatus(status, drop);
}

/// A fresh socket has none of the old socket's scopes or transfer count, so
/// every ready restores them, the terminal roster, the server instance check
/// and, in workspace windows, the extension catalog. Later opens drop cached
/// link kinds. The page's first open arms a session read because a frame sent
/// before the socket subscribed reached no socket of this page. The reference
/// into `fbWatch` resolves at call time because both modules import each
/// other.
function onWatchReady(): void {
  // Settings can change before the socket subscribes or while it is down.
  // The shared refresh uses the preference route this window's tenant serves.
  scheduleWorkspaceRefresh();
  // A note created, moved or deleted while the socket was down sent this
  // page no frame, so every open after the page's first drops the link
  // pills' kinds as a frame of such a change does.
  if (watchOpenedBefore) forgetLinkKinds();
  // A peer's save made meanwhile sent no frame either, so a later open counts
  // one as unread.
  if (watchOpenedBefore) sessionPeerSaveUnread = true;
  // A frame before the first subscription reached no socket of this page.
  // Later opens do not read: the server blob can lag this page's local saves.
  if (!watchOpenedBefore) scheduleSessionSyncRefetch();
  watchOpenedBefore = true;
  // Re-announce this window's active-transfer count: the server registry is
  // per-socket and a fresh socket starts at zero, so a reconnect mid-transfer
  // must re-assert the count or the close guard would think the window is idle.
  unwatch?.reportTransfers(activeTransferCount());
  fbWatchResyncAll();
  // The server may have broadcast a root removal before this socket was
  // subscribed. This HTTP check runs alongside, without delaying, the
  // server's per-socket survey_sync and the remaining ready work.
  void reconcileWorkspaceRootAvailability();
  // A draft's frame sent while no socket was open reached no one.
  resyncDrafts();
  // Seed the cross-window terminal roster on every (re)connect. Live updates
  // ride `terminal_roster` `/ws` frames; this closes the window where a
  // reconnecting client would miss the last push until the next change.
  void seedTerminalRoster();
  // A reconnect may mean the server PROCESS was restarted (a remote
  // `chan devserver run` bounced); detect that and reload rather than go stale.
  void checkServerInstance();
  // Independently of the reload decision (a tunnel can answer the socket
  // while /api/health still lags), re-resolve the extension catalog: a
  // restart re-mints every per-process entry capability, and the refresh
  // flows fresh paths into mounted extension frames. A workspace-less tenant
  // serves no /api/extensions (bootstrap skips the catalog the same way).
  if (windowCaps.workspace) void refreshExtensions();
}

/// Whether the page's watch socket has opened before.
let watchOpenedBefore = false;

/// The server instance id seen on the first watch-socket connect.
/// `null` until the first successful health read.
let serverInstance: string | null = null;

/// Monotonic id per checkServerInstance call. A reconnect can fire while
/// an older call is still inside its retry backoff; the older call drops
/// its (possibly pre-restart) result instead of racing the newer one.
let instanceCheckGeneration = 0;

/// `/api/health`'s `instance`, with a short bounded retry on transient
/// failures. Same shape as `workspaceWithRetry` (5 attempts, 250ms
/// linear step): a devserver coming back behind a tunnel can accept the
/// watch socket while its HTTP routes still answer 502/504, which is
/// exactly the moment the caller needs the read to decide a reload.
/// A non-transient response throws immediately.
async function healthInstanceWithRetry(): Promise<string | undefined> {
  const maxAttempts = 5;
  for (let attempt = 1; ; attempt += 1) {
    try {
      return (await api.health()).instance?.trim();
    } catch (e) {
      if (attempt >= maxAttempts || !isTransientApiError(e)) throw e;
      await new Promise((r) => setTimeout(r, 250 * attempt));
    }
  }
}

/// Reload the window when the server process behind it changed.
///
/// Every watch-socket (re)connect, and a `window_shown` for this window on a
/// web page, reads `/api/health`'s `instance` (a random id minted at tenant
/// build). Same id = a transient network
/// blip; nothing to do. Different id = the process restarted: its PTYs
/// and in-memory state are gone, and without a reload the window sits
/// on a stale view with stuck terminals until a manual Cmd+R -- the
/// reload is that Cmd+R, automated. Health answers on every tenant
/// (terminal-only included), so the check applies everywhere.
/// Best-effort: a read that still fails after the bounded retry waits
/// for the next reconnect or show.
async function checkServerInstance(): Promise<void> {
  const generation = ++instanceCheckGeneration;
  try {
    const instance = await healthInstanceWithRetry();
    if (generation !== instanceCheckGeneration) return;
    if (!instance) return;
    if (serverInstance === null) {
      serverInstance = instance;
      return;
    }
    if (serverInstance !== instance) {
      // A discard's cover is terminal, while a hidden page checks again when
      // shown. A reload boots the page without its cover: an empty layout for
      // a discard, the saved layout for a record that is still hidden.
      if (isWindowEnded() || windowDiscardedByLibrary) return;
      window.location.reload();
    }
  } catch {
    // No health answer (workspace-less tenant or persistent failure):
    // try again on the next reconnect or show.
  }
}

/// Fetch the current roster snapshot and apply it. Best-effort: a missing
/// route (older server) or transient error leaves broadcast targets as
/// local-only until the next push.
async function seedTerminalRoster(): Promise<void> {
  try {
    applyTerminalRoster(await api.terminalRoster());
  } catch {
    // Local-only broadcast targets until the next `terminal_roster` push.
  }
}

/// Keep the window's probe and remote scope on every watcher opening path.
function openWindowWatcher(): WatchSubscription {
  return openWatchSocket(onWatchEvent, onWatchStatus, onWatchReady, watchConnectionProbe, { remote: connectionIsRemote() });
}

/// Nudge the live event socket after wake or visibility return. A healthy
/// socket keeps its subscription; a missing socket opens immediately.
export function resumeWatcher(): void {
  if (unwatch) {
    unwatch.probe();
  } else {
    unwatch = openWindowWatcher();
  }
}

/// Initial `api.workspace()` with a short bounded retry on transient
/// loopback failures (`isTransientApiError`). Caps at 5 attempts with
/// linear backoff (250ms step, ~3.75s total) so a wedged-but-recovering
/// server heals the window without an indefinite spinner, while a
/// genuine error (401, 404, malformed workspace) still throws out to
/// the bootstrap catch on the first non-transient response. This
/// matters on chan-desktop: WKWebView can recycle a workspace window's
/// web-content process under memory or file-descriptor pressure, which
/// reloads the SPA; if that reload races the embedded server
/// recovering, a single-shot bootstrap sticks on "loading..." forever.
async function workspaceWithRetry(): ReturnType<typeof api.workspace> {
  const maxAttempts = 5;
  for (let attempt = 1; ; attempt += 1) {
    try {
      return await api.workspace();
    } catch (e) {
      if (attempt >= maxAttempts || !isTransientApiError(e)) throw e;
      await new Promise((r) => setTimeout(r, 250 * attempt));
    }
  }
}

/// Restore the layout a page loads with, from the first of: the URL hash, when
/// it is this page's own (a reload in its tab) or the window has no saved
/// session; the window's saved session on the server, the window as it is,
/// which a copied URL opens, since its hash restored over the window would
/// write the copy-time layout back and drop every tab the window gained since;
/// the tab's all-terminal reload snapshot, which holds the session ids of a
/// window with no blob. Terminal ids come by name from the tab's reload
/// snapshot, the blob and this window's roster, which is read beside the
/// session read, so it has answered before a restored terminal mounts and
/// attaches. A boot that stops before its session read leaves
/// `sessionLoadFoundBlob` false.
async function restoreBootLayout(
  fresh: boolean,
  fromHash: SerNode | null,
  cliReloadBits: number[] | null,
  retainedExit = false,
): Promise<{ source: "hash" | "blob" | "snapshot" | null; remote: SessionPayload | null }> {
  sessionLoadFoundBlob = false;
  const ownReload = !fresh && readAndConsumeOwnReload();
  const rosterRead = fresh ? Promise.resolve([]) : readWindowRoster();
  let remote = fresh ? null : ((await api.getSession()) as SessionPayload | null);
  const roster = await rosterRead;
  sessionLoadFoundBlob = remote !== null;
  let reloadLayout = fresh ? null : readLayoutReloadSnapshot();
  if (retainedExit) {
    if (fromHash) fromHash = retainedTerminalLayout(fromHash, true);
    if (remote?.layout) remote = { ...remote, layout: retainedTerminalLayout(remote.layout, true) };
    if (reloadLayout) reloadLayout = retainedTerminalLayout(reloadLayout, true);
  }
  if (fromHash && (ownReload || !remote)) {
    const restoring = restoreLayout(fromHash, { layouts: [reloadLayout, remote?.layout ?? null], roster }, cliReloadBits);
    if (cliReloadBits) persistRestoredCliReloadBits();
    await restoring;
    return { source: "hash", remote };
  }
  if (remote) {
    await restoreSession(remote, { layouts: [], roster });
    return { source: "blob", remote };
  }
  if (reloadLayout) {
    await restoreLayout(reloadLayout, { layouts: [], roster });
    return { source: "snapshot", remote };
  }
  return { source: null, remote };
}

/// Standalone-window bootstrap. Runs when the window loaded with
/// `?kind=terminal` or `?kind=control`: the tenant is the shared
/// workspace-less one, which serves the terminal / session / build-info
/// routes and -- where the host could mount it -- the filesystem surface,
/// but never `/api/workspace`, the index, the graph, or the doc/scene
/// authorities. Hitting a workspace-content endpoint here would 404 the SPA
/// into an error, so the boot reaches for exactly what this tenant serves.
///
/// The window is a terminal window either way: it restores its persisted
/// layout (`/api/session`, keyed by the desktop window label), opens the
/// watcher socket (`/ws`) the broadcast / pane bus needs, and lands on a
/// terminal. What the filesystem surface adds is reach, not a different
/// window: the file context that translates paths without a workspace, the
/// sparse tree the File Browser renders, and the transfer restore -- so the
/// user can open a browser or an editor tab in the same window as their
/// shells. A local standalone terminal follows the launcher's light/dark
/// choice via the `local-theme` watch (App.svelte subscribes only in
/// terminal-only windows), falling back to the OS media query wired by
/// `watchSystemTheme()` when the launcher has set none (or on a devserver /
/// remote terminal, whose host installs no theme store).
/// How long a `seed=0` window waits for its parked frame before falling back
/// to a terminal. Generous on purpose: the frame is already requested when the
/// socket comes up, so this only ever elapses when delivery failed, and a
/// too-eager fallback would race a slow-but-working open and leave the user
/// with both a terminal and their tab -- the very thing `seed=0` prevents.
const ROUTED_SEED_FALLBACK_MS = 10_000;

/// Whether this window was minted by a routed `cs open` (`seed=0`) and should
/// therefore not seed itself with a default terminal. Read from the URL, like
/// `kind` and `lib`, so the answer is available before any request.
function mintedWithoutSeed(): boolean {
  if (typeof window === "undefined") return false;
  try {
    return new URL(window.location.href).searchParams.get("seed") === "0";
  } catch {
    return false;
  }
}

// Reactive because App's auto-empty effect evaluates `usesNativeWindowClose()`
// on mount before `bootstrap()` resolves `supportsNativeWindowClose()`; a plain
// boolean would let a workspace window short-circuit and never subscribe.
let nativeCloseManaged = $state(false);
export function usesNativeWindowClose(): boolean { return nativeCloseManaged; }
let nativeExitRetained = false;
let nativeEmptyRetained = false;
export function retainNativeTerminalExit(): void { nativeExitRetained = true; }

async function bootstrapStandalone(): Promise<void> {
  // Until the owner answers, an empty boot must not replace its saved layout.
  bootstrapHydrated = false;
  try {
    nativeExitRetained = !!(await nativeTerminalState())?.pending;
  } catch (error) {
    ui.status = `terminal state unavailable: ${String(error)}`;
    ui.statusKind = "persistent";
    // Keep the page and saved layout intact. Reload/reconnect may retry once
    // the owner can say whether its previous shell still exists.
    return;
  }
  // `terminalOnly` means terminals and nothing else -- the narrow command
  // set, the Control chrome, the close-when-empty rule. A window whose
  // tenant serves files is not that: it also browses and edits.
  ui.terminalOnly = !windowCaps.files;
  if (!windowCaps.files) {
    // Force the docked file browsers off: a user may have toggled one on,
    // and it would fetch `/api/fs`, which this tenant does not serve.
    browserSidePanes.left = false;
    browserSidePanes.right = false;
  }
  // Settings still apply here: the terminal this window renders reads the same
  // preferences a workspace window's terminal does. The slim tenant serves
  // them from /api/config, since it mounts no /api/workspace. Failure is
  // non-fatal; the terminal falls back to its defaults rather than the window
  // refusing to boot over a settings fetch.
  await refreshStandalonePreferences();
  if (windowCaps.files) {
    try {
      const context = await api.fsContext();
      filesContext.current = filesContextFrom(context.home);
      // The drafts wire dir lands BEFORE the layout/session restore below
      // so restored draft tabs and rich-prompt `rpd` bindings classify as
      // drafts from their first render. ANDed with the frozen capability:
      // the meta tag is what gates commands, so a context field without
      // the tag must not half-enable the feature.
      standaloneDrafts.dir = windowCaps.drafts ? (context.drafts_dir ?? null) : null;
    } catch (e) {
      if (e instanceof ApiError && e.status === 401 && authToken() === null) {
        ui.authMissing = true;
        return;
      }
      // The tenant advertised a filesystem it then could not describe. Boot
      // anyway -- shells are what this window is for and they need nothing
      // from this call -- and say so persistently rather than revoking the
      // capability: the tenant's answer is what the layout blob namespace and
      // every request marker are keyed on, so a window that quietly disagreed
      // with its own tenant would read its layout from one namespace and
      // write it to another. The file surfaces report their own failures.
      ui.status = `files context failed: ${(e as Error).message}`;
      ui.statusKind = "persistent";
    }
  }
  let restoredLayout = false;
  try {
    // The fresh-window marker and the layout hash both apply here: a
    // standalone window may be opened fresh (empty pane) or restored from
    // its label-scoped session blob.
    const fresh = readAndConsumeFreshFlag();
    const fromHash = fresh ? null : readLayoutHash();
    const cliReloadBits = readAndConsumeCliReloadBits(fresh);
    try {
      const { source } = await restoreBootLayout(fresh, fromHash, cliReloadBits, nativeExitRetained);
      restoredLayout = source !== null;
      if (windowCaps.files && !fresh) {
        applyTreeExpandedReloadSnapshot();
        restoreTransfers(fileOps.downloadRetry);
      }
      if (source === "blob") seedRestoredSession();
    } catch (e) {
      ui.status = `restore failed: ${(e as Error).message}`;
    }
  } finally {
    bootstrapHydrated = true;
  }
  if (windowCaps.files) {
    // Load the sparse tree the File Browser renders: the root level plus the
    // chain down to home, so the first browser tab opens with home in place
    // under `/` instead of a bare root the user has to walk.
    try {
      await refreshTree();
      let acc = "";
      for (const part of (filesContext.current?.homeWire ?? "").split("/").filter(Boolean)) {
        acc = acc ? `${acc}/${part}` : part;
        await loadTreeDir(acc);
      }
    } catch (e) {
      ui.status = `listing failed: ${(e as Error).message}`;
    }
  }
  // Watcher socket drives the broadcast / pane event bus terminals rely on,
  // and the scoped filesystem watch a File Browser subscribes to.
  if (!unwatch) {
    unwatch = openWindowWatcher();
  }
  // No index-status poller (no `/api/index/status` route in this tenant).

  // A standalone window is a terminal window: if nothing was restored (a
  // fresh window), open the first tab so an empty pane never shows. A Cmd+R
  // reload restores the saved layout instead and re-attaches to the surviving
  // server-side PTYs, so this only fires on a genuinely fresh window.
  //
  // `seed=0` is the exception: the window was minted BY a routed `cs open` and
  // its content is the frame parked for its first `/ws` attach, so seeding a
  // terminal here would put one beside a tab the user never asked to sit next
  // to it. The frame has already been requested by the time the socket is up.
  if (!hasAnyTab() && !mintedWithoutSeed() && !nativeExitRetained && !(nativeCloseManaged && restoredLayout)) {
    openTerminalInActivePane({});
  }
  // Self-heal. Delivery is take-once and unacknowledged: `ws.rs` removes every
  // parked frame from the map before sending any of them, so a socket that
  // dies mid-delivery loses them with nobody told. A `seed=0` window would
  // then sit empty forever -- and it cannot even close itself, because arming
  // waits for a first tab. If nothing has arrived shortly after the socket is
  // up, fall back to the terminal, which is exactly what this window would
  // have done before. Never fires on the happy path: by then a tab exists.
  if (mintedWithoutSeed() && !nativeExitRetained && !(nativeCloseManaged && restoredLayout)) {
    window.setTimeout(() => {
      if (!hasAnyTab()) openTerminalInActivePane({});
    }, ROUTED_SEED_FALLBACK_MS);
  }
}

/// Offer a browser tab for a routed `cs open` whose target has no page.
///
/// The URL is composed against THIS page's origin: behind a gateway the server
/// does not know the origin the user reached it on, and the tenant prefix plus
/// bearer are all a window needs. `window.open` without a user gesture is
/// blocked by default, and there is no gesture behind a command that arrived
/// over a socket. A background block leaves a status naming the window; a
/// focused block asks for a gesture. Named windows let later offers reuse it.
async function openRoutedWindowTab(frame: {
  focus?: unknown;
  window?: unknown;
  prefix?: unknown;
  token?: unknown;
  path?: unknown;
}): Promise<void> {
  if (isTauriDesktop()) return;
  const windowId = typeof frame.window === "string" ? frame.window : "";
  const prefix = typeof frame.prefix === "string" ? frame.prefix : "";
  const token = typeof frame.token === "string" ? frame.token : "";
  const path = typeof frame.path === "string" ? frame.path : "";
  if (!windowId || !prefix) return;
  const url = new URL(`${prefix.replace(/\/$/, "")}/`, window.location.origin);
  url.searchParams.set("w", windowId);
  if (token) url.searchParams.set("t", token);
  url.searchParams.set("kind", "terminal");
  // An older or bookmarked browser page may have no library identity. Do
  // not turn its default "local" value into an asserted registry owner.
  const library = new URLSearchParams(window.location.search).get("lib")?.trim();
  if (library) url.searchParams.set("lib", library);
  // Same contract as the desktop watcher: a newly minted or reused unheld
  // window must not seed a default terminal; the handed tab is its content.
  url.searchParams.set("seed", "0");
  // The child presents this client's holder on its socket, so Focus can find
  // its page among the holders of this window's record.
  url.searchParams.set("h", clientHolder());
  const target = url.toString();
  if (window.open(target, windowId)) return;
  if (frame.focus !== true) {
    ui.status = `the browser blocked window ${windowId}; open it from the window list or allow pop-ups for this site`;
    ui.statusKind = "persistent";
    return;
  }
  const confirmed = await uiConfirm({
    title: "Open in a new window?",
    message: `${path || "The file"} opened in another chan window, and this browser blocked the tab.`,
    confirmLabel: "Open",
  });
  // The click IS the gesture the first attempt lacked.
  if (confirmed && !window.open(target, windowId)) {
    ui.status = "the browser blocked the new window; allow pop-ups for this site to open it";
    ui.statusKind = "persistent";
  }
}

export async function bootstrap(): Promise<void> {
  nativeCloseManaged = await supportsNativeWindowClose();
  if (!windowCaps.workspace) {
    await bootstrapStandalone();
    return;
  }
  try {
    const epoch = workspaceReadEpoch;
    let info: WorkspaceInfo;
    for (;;) {
      const generation = await waitForPreferenceWrites();
      if (epoch !== workspaceReadEpoch) return;
      info = await workspaceWithRetry();
      if (epoch !== workspaceReadEpoch) return;
      // Bootstrap has no served preferences to retain. Read again rather
      // than publish a snapshot invalidated by a local write during boot.
      if (generation === preferenceWriteGeneration()) break;
    }
    workspace.info = info;
    applyServerPreferences();
    surfaceWorkspaceWarnings(info);
    await refreshTree();
    // Restore prior layout (`restoreBootLayout` names the sources in order);
    // with none, nothing is opened and a lone empty pane shows the welcome
    // surface (Pane.svelte). Must happen before the watcher starts so we
    // don't fire spurious refreshes mid-restore. Errors are non-fatal.
    //
    // A page whose URL carries `?fresh=1` starts with an empty pane
    // instead of the layout hash, saved blob, or reload snapshot. It
    // counts as no blob for its first empty save. The marker is consumed
    // and stripped so a reload follows the usual restore path. The socket's
    // first ready reads and applies the blob as it does for any page.
    const fresh = readAndConsumeFreshFlag();
    const fromHash = fresh ? null : readLayoutHash();
    const cliReloadBits = readAndConsumeCliReloadBits(fresh);
    bootstrapHydrated = false;
    try {
      const { source, remote } = await restoreBootLayout(fresh, fromHash, cliReloadBits);
      const startTerminal = readAndConsumeTerminalStart();
      if (startTerminal && source === null) openTerminalInActivePane({});
      // The hash wins on layout, but personal UI prefs like tree expansion
      // still come from session.json. The hash deliberately doesn't carry
      // these so a shared link doesn't leak the recipient's directory state
      // into the sender's session.
      if (source === "hash" && remote) applySessionSidecars(remote);
      if (!fresh) applyTreeExpandedReloadSnapshot();
      // Restore the transfer bubble: terminal rows as-is; an in-flight transfer
      // (its XHR died with the reload) becomes "interrupted", with a Retry that
      // re-runs a download from its source (uploads cannot retry -- the File is
      // gone). Fresh windows start with no transfers.
      if (!fresh) {
        restoreTransfers(fileOps.downloadRetry);
      }
      // Search overlay state follows the restored layout. Fresh windows
      // skip the hash so they start without its search panel.
      if (!fresh) applyOverlaysFromHash();
      if (source === "blob") seedRestoredSession();
    } catch (e) {
      ui.status = `restore failed: ${(e as Error).message}`;
    } finally {
      bootstrapHydrated = true;
    }
    // Reopen the Team Work spawn-agents dialog if the restored layout carried a
    // pending lead terminal (#4 reload-survival). The tab ids regenerated on
    // restore, so we relocate the lead by its `teamWorkPending` flag; the dialog
    // reseeds its form from that tab's config draft. Skipped in fresh windows
    // (no restore ran). `twk` is session-only, so a shared URL never reopens it.
    if (!fresh) {
      const pendingLead = findTeamWorkPendingLead();
      if (pendingLead) openTeamDialog(pendingLead);
    }
    if (!unwatch) {
      unwatch = openWindowWatcher();
    }
    startIndexStatusPoller();
  } catch (e) {
    // Friendly path for the common "copied the URL without the token"
    // case: the SPA shell is static and loads fine, but the first
    // /api call comes back 401. Surface the missing-token overlay
    // instead of a terse status-bar message buried in the corner.
    if (e instanceof ApiError && e.status === 401 && authToken() === null) {
      ui.authMissing = true;
      return;
    }
    ui.status = `bootstrap failed: ${(e as Error).message}`;
  }
}

export async function refreshTree(): Promise<void> {
  invalidateWatchRelists();
  tree.loading = true;
  tree.error = null;
  const stamp = noteTreeListingStart("");
  try {
    const entries = await api.list("");
    tree.entries = sortTreeEntries(entries);
    tree.rootUnavailable = false;
    tree.loadedDirs = { "": true };
    tree.loadingDirs = {};
    tree.dirErrors = {};
    // Every row is replaced, so a listing that started before this one is
    // discarded when it answers, as a drop at the root.
    recordTreeDrop("", stamp);
    seedTreeExpansionIfFresh();
  } catch (e) {
    tree.error = (e as Error).message;
    if (isWorkspaceRootMissingError(e)) {
      // A capability directory can read as empty after its path is unlinked.
      // The server distinguishes that case; clear every cached row here so a
      // new File Browser cannot display stale files or "No files".
      tree.entries = [];
      tree.rootUnavailable = true;
      tree.loadedDirs = { "": true };
      tree.loadingDirs = {};
      tree.dirErrors = {};
      recordTreeDrop("", stamp);
    }
    throw e;
  } finally {
    tree.loading = false;
    settleTreeListing(stamp);
    resumeWatchRelists();
  }
}

/// The listing in flight for each directory, so that a caller which needs a
/// listing another caller asked for can wait for it (`treeDirListed`).
const treeDirLoads = new Map<string, Promise<void>>();

export function loadTreeDir(dir: string): Promise<void> {
  if (tree.loadedDirs[dir] || tree.loadingDirs[dir]) return Promise.resolve();
  const load = listTreeDir(dir).finally(() => {
    if (treeDirLoads.get(dir) === load) treeDirLoads.delete(dir);
  });
  treeDirLoads.set(dir, load);
  return load;
}

/// Whether the tree holds `dir`'s listing, after waiting for one in flight or
/// asking for one that is missing. False when the listing failed.
async function treeDirListed(dir: string): Promise<boolean> {
  try {
    await (treeDirLoads.get(dir) ?? loadTreeDir(dir));
  } catch {
    return false;
  }
  return tree.loadedDirs[dir] === true;
}

async function listTreeDir(dir: string): Promise<void> {
  tree.loadingDirs = { ...tree.loadingDirs, [dir]: true };
  const { [dir]: _oldError, ...restErrors } = tree.dirErrors;
  tree.dirErrors = restErrors;
  const stamp = noteTreeListingStart(dir);
  try {
    const entries = await api.list(dir);
    if (applyTreeListing(dir, entries, stamp)) tree.loadedDirs = { ...tree.loadedDirs, [dir]: true };
  } catch (e) {
    // A directory dropped while its listing was out keeps no error either.
    if (!treeListingOvertaken(dir, stamp)) tree.dirErrors = { ...tree.dirErrors, [dir]: (e as Error).message };
    throw e;
  } finally {
    const { [dir]: _done, ...rest } = tree.loadingDirs;
    tree.loadingDirs = rest;
    settleTreeListing(stamp);
    resumeWatchRelist(dir);
  }
}

/// Forget a directory's recorded listing failure, so the tree's load effect
/// will attempt it again. The effect deliberately skips errored directories
/// (a failed load leaves the directory neither loaded nor loading, which would
/// otherwise requeue it immediately and spin), so clearing the error is what
/// makes a retry possible.
export function clearTreeDirError(path: string): void {
  if (!(path in tree.dirErrors)) return;
  const { [path]: _gone, ...rest } = tree.dirErrors;
  tree.dirErrors = rest;
}

/// Take a save's or a live session's disk state into the saved file's tree
/// entry, so the Details card follows the session's saves without a listing:
/// a save through a session sends no watch frame, and only a listing writes
/// the tree otherwise. A window whose tree has no entry for the path takes
/// the values at its next listing. A token that is not a decimal count, null
/// and absent among them, is a disk state nobody knows and changes nothing;
/// an absent size leaves the entry's. The seconds are the token's whole
/// seconds, as the listing's are.
function patchSavedEntry(
  path: string,
  mtimeNs: string | null | undefined,
  size: number | undefined,
): void {
  const token = mtimeNs?.match(/^\d+$/)?.[0];
  if (token === undefined) return;
  const entry = tree.entries.find((e) => e.path === path);
  if (!entry) return;
  entry.mtime = Number(BigInt(token) / 1_000_000_000n);
  if (size !== undefined) entry.size = size;
}

registerSavedStatSink(patchSavedEntry);

function sortTreeEntries(entries: TreeEntry[]): TreeEntry[] {
  return [...entries].sort((a, b) => {
    if (a.is_dir !== b.is_dir) return a.is_dir ? -1 : 1;
    return a.path.localeCompare(b.path);
  });
}

/// Whether `path` is `dir` or below it, by whole segments. The root, `""`,
/// holds every path.
function pathAtOrBelow(path: string, dir: string): boolean {
  return dir === "" || path === dir || path.startsWith(`${dir}/`);
}

/// The child of `dir` that is or holds `path`; null for `dir` itself and for a
/// path outside it.
function childHolding(dir: string, path: string): string | null {
  if (path === dir || !pathAtOrBelow(path, dir)) return null;
  const slash = path.indexOf("/", dir ? dir.length + 1 : 0);
  return slash < 0 ? path : path.slice(0, slash);
}

/// A directory's listing over the cached rows. The listing is the truth for
/// one level: it replaces the directory's children, and a deeper row survives
/// only below a child the listing holds as a directory.
function mergeDirEntries(
  current: TreeEntry[],
  dir: string,
  entries: TreeEntry[],
): TreeEntry[] {
  const listedDirs = new Set(entries.filter((e) => e.is_dir).map((e) => e.path));
  const next = current.filter((e) => {
    const child = childHolding(dir, e.path);
    return child === null || (child !== e.path && listedDirs.has(child));
  });
  const byPath = new Map(next.map((e) => [e.path, e]));
  for (const e of entries) byPath.set(e.path, e);
  return [...byPath.values()];
}

// Every listing of the tree takes a stamp when it starts and settles it when
// it ends, answered or not. A directory's applied listing is recorded with its
// stamp, and so is a directory a listing drops: a listing that started before
// another listing of its directory applied, or before a drop at or above its
// directory, does not apply. A record is kept while a listing older than the
// one that made it is out.
let treeListingSeq = 0;
const treeListingsOut = new Set<number>();
const treeListed = new Map<string, number>();
const treeDrops = new Map<string, number>();

function recordTreeDrop(path: string, stamp: number): void {
  treeDrops.set(path, stamp);
}

function settleTreeListing(stamp: number): void {
  treeListingsOut.delete(stamp);
  let oldest = Infinity;
  for (const out of treeListingsOut) oldest = Math.min(oldest, out);
  for (const [path, by] of treeListed) if (by <= oldest) treeListed.delete(path);
  for (const [path, by] of treeDrops) if (by <= oldest) treeDrops.delete(path);
}

/// Whether a listing of `dir` stamped `stamp` started before a newer listing
/// of `dir` applied, or before a listing dropped `dir` or a directory above it.
function treeListingOvertaken(dir: string, stamp: number): boolean {
  if ((treeListed.get(dir) ?? 0) > stamp) return true;
  for (const [path, by] of treeDrops) if (by > stamp && pathAtOrBelow(dir, path)) return true;
  return false;
}

/// Merge a listing of `dir` into the tree, unless it is overtaken. A child the
/// listing does not hold as a directory that holds a loaded, loading or error
/// key goes with the loaded and error keys at or below it, and the drop is
/// recorded; the merge takes its rows. Every listing at or below a child holds
/// a loaded or loading key there while it is out, so the record reaches it.
/// Answers whether the listing applied.
function applyTreeListing(dir: string, entries: TreeEntry[], stamp: number): boolean {
  if (treeListingOvertaken(dir, stamp)) return false;
  treeListed.set(dir, stamp);
  const listedDirs = new Set(entries.filter((e) => e.is_dir).map((e) => e.path));
  const held = new Set<string>();
  for (const key of [...Object.keys(tree.loadedDirs), ...Object.keys(tree.loadingDirs), ...Object.keys(tree.dirErrors)]) {
    const child = childHolding(dir, key);
    if (child !== null) held.add(child);
  }
  const gone = [...held].filter((child) => !listedDirs.has(child));
  tree.entries = sortTreeEntries(mergeDirEntries(tree.entries, dir, entries));
  if (gone.length > 0) {
    const kept = ([key]: [string, unknown]) => !gone.some((child) => pathAtOrBelow(key, child));
    tree.loadedDirs = Object.fromEntries(Object.entries(tree.loadedDirs).filter(kept));
    tree.dirErrors = Object.fromEntries(Object.entries(tree.dirErrors).filter(kept));
    for (const child of gone) recordTreeDrop(child, stamp);
  }
  return true;
}

export function __testTreeListingRecordCount(): number {
  return treeListed.size + treeDrops.size;
}

type WatchRelist = {
  generation: number;
  listingVersion: number;
  dirty: boolean;
  firstDirtyAt: number | null;
  lastDirtyAt: number | null;
  lastStartedAt: number | null;
  inFlight: boolean;
  timer: ReturnType<typeof setTimeout> | null;
};

const watchRelists = new Map<string, WatchRelist>();
let treeGeneration = 0;
const WATCH_QUIET_MS = 100;
const WATCH_MAX_WAIT_MS = 250;
const WATCH_START_SPACING_MS = 250;

/// Note a listing of `dir` starting and answer its stamp, which the listing
/// settles when it ends.
function noteTreeListingStart(dir: string): number {
  const state = watchRelists.get(dir);
  if (state) state.listingVersion += 1;
  treeListingSeq += 1;
  treeListingsOut.add(treeListingSeq);
  return treeListingSeq;
}

function clearWatchRelistTimer(state: WatchRelist): void {
  if (state.timer !== null) clearTimeout(state.timer);
  state.timer = null;
}

function invalidateWatchRelists(): void {
  treeGeneration += 1;
  for (const state of watchRelists.values()) clearWatchRelistTimer(state);
  watchRelists.clear();
}

function markWatchDirty(state: WatchRelist): void {
  const now = Date.now();
  if (!state.dirty) state.firstDirtyAt = now;
  state.lastDirtyAt = now;
  state.dirty = true;
}

function releaseIdleWatchRelist(parent: string, state: WatchRelist): void {
  if (state.dirty || state.inFlight || watchRelists.get(parent) !== state) return;
  const remaining = (state.lastStartedAt ?? Date.now()) + WATCH_START_SPACING_MS - Date.now();
  clearWatchRelistTimer(state);
  if (remaining <= 0) {
    watchRelists.delete(parent);
  } else {
    state.timer = setTimeout(() => {
      state.timer = null;
      releaseIdleWatchRelist(parent, state);
    }, remaining);
  }
}

function resumeWatchRelist(parent: string): void {
  const state = watchRelists.get(parent);
  if (!state || state.generation !== treeGeneration) return;
  if (!tree.loadedDirs[parent]) {
    if (!tree.loadingDirs[parent]) {
      clearWatchRelistTimer(state);
      watchRelists.delete(parent);
    }
    return;
  }
  if ((parent === "" && tree.loading) || state.inFlight) return;
  if (!state.dirty) {
    releaseIdleWatchRelist(parent, state);
    return;
  }
  const due = Math.max(
    Math.min(state.lastDirtyAt! + WATCH_QUIET_MS, state.firstDirtyAt! + WATCH_MAX_WAIT_MS),
    (state.lastStartedAt ?? -Infinity) + WATCH_START_SPACING_MS,
  );
  clearWatchRelistTimer(state);
  state.timer = setTimeout(() => {
    state.timer = null;
    if (watchRelists.get(parent) !== state || state.generation !== treeGeneration) return;
    if (!tree.loadedDirs[parent]) {
      resumeWatchRelist(parent);
      return;
    }
    if ((parent === "" && tree.loading) || state.inFlight) return;
    void runWatchRelist(parent, state);
  }, Math.max(0, due - Date.now()));
}

function resumeWatchRelists(): void {
  for (const parent of watchRelists.keys()) resumeWatchRelist(parent);
}

function queueWatchedParent(parent: string): void {
  let state = watchRelists.get(parent);
  if (!state) {
    state = {
      generation: treeGeneration,
      listingVersion: 0,
      dirty: false,
      firstDirtyAt: null,
      lastDirtyAt: null,
      lastStartedAt: null,
      inFlight: false,
      timer: null,
    };
    watchRelists.set(parent, state);
  }
  markWatchDirty(state);
  resumeWatchRelist(parent);
}

async function runWatchRelist(parent: string, state: WatchRelist): Promise<void> {
  state.dirty = false;
  state.firstDirtyAt = null;
  state.lastDirtyAt = null;
  state.inFlight = true;
  state.lastStartedAt = Date.now();
  const stamp = noteTreeListingStart(parent);
  const listingVersion = state.listingVersion;
  try {
    const entries = await api.list(parent);
    if (watchRelists.get(parent) !== state || state.generation !== treeGeneration || !tree.loadedDirs[parent]) return;
    if (state.listingVersion === listingVersion) {
      applyTreeListing(parent, entries, stamp);
    } else {
      markWatchDirty(state);
    }
  } catch {
    // A later frame retries a failed listing.
  } finally {
    settleTreeListing(stamp);
    if (watchRelists.get(parent) === state && state.generation === treeGeneration) {
      state.inFlight = false;
      resumeWatchRelist(parent);
    }
  }
}

/// Re-fetch the nearest loaded ancestor of `path`'s parent and merge its
/// immediate children into `tree.entries`. Direct file operations use this
/// climb; watch frames relist only their exact loaded parent.
export async function refreshTreeForPath(path: string): Promise<void> {
  if (isDraftPath(path)) return;
  await relistLoadedDir(nearestLoadedParentDir(path));
}

/// Re-fetch the nearest loaded directory at or above `dir`, for an upload that
/// cannot name a file it landed there.
async function refreshTreeAtOrAbove(dir: string): Promise<void> {
  if (isDraftPath(dir)) return;
  await relistLoadedDir(nearestLoadedDirAtOrAbove(dir));
}

async function relistLoadedDir(parent: string | null): Promise<void> {
  if (parent === null) return;
  const stamp = noteTreeListingStart(parent);
  try {
    const entries = await api.list(parent);
    applyTreeListing(parent, entries, stamp);
  } catch {
    // Best-effort: a transient list error doesn't surface as toast;
    // the user retries on next interaction.
  } finally {
    settleTreeListing(stamp);
  }
}

/// Authoritatively relist ONE directory (the `fs_reset` reaction): the
/// watcher's coverage of `dir` had a gap, so its listing is refetched
/// wholesale and merged. A reset can land before the first listing
/// resolves (the subscribe and the list race by design, which is exactly
/// what the reset exists to settle), so a directory that is not loaded yet
/// is loaded here rather than skipped: dropping the reset would leave the
/// gap the reset was sent to close.
export async function relistTreeDir(dir: string): Promise<void> {
  // A listing already in flight may have been served before the watch went
  // live, and its response would land after ours and reinstate the stale
  // view, so wait for it to settle before refetching. Bounded: a wedged
  // request must not park this handler forever.
  for (let waited = 0; tree.loadingDirs[dir] && waited < 2000; waited += 100) {
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
  try {
    if (!tree.loadedDirs[dir]) {
      await loadTreeDir(dir);
      return;
    }
    const stamp = noteTreeListingStart(dir);
    try {
      applyTreeListing(dir, await api.list(dir), stamp);
    } finally {
      settleTreeListing(stamp);
    }
  } catch {
    // Best-effort: the next reset or expansion retries.
  }
}

/// The directories above `path`, outermost first. A workspace's draft has
/// none: it is kept outside the tree, and its marked directory is no
/// directory anything can list, expand or scope to.
function treeAncestorDirs(path: string): string[] {
  if (isDraftClientPath(path)) return [];
  const parts = path.split("/").filter(Boolean);
  const dirs: string[] = [];
  let acc = "";
  for (let i = 0; i < parts.length - 1; i++) {
    acc = acc ? `${acc}/${parts[i]}` : parts[i]!;
    dirs.push(acc);
  }
  return dirs;
}

/// Surface a freshly created draft in the file tree. Re-lists every
/// currently-loaded ancestor dir of `path` (root included) and merges the
/// result, so the drafts dir (and any visible draft subdir) appears without
/// a reload. Unlike the watch relist, this does NOT bail on draft paths:
/// creating a draft is exactly when the drafts dir first becomes a real
/// tree entry. Draft edits still skip the tree through the watch path's
/// draft bail, so autosave doesn't shake it.
async function surfaceDraftInTree(path: string): Promise<void> {
  // A workspace's draft is no entry of the tree.
  if (isDraftClientPath(path)) return;
  for (const dir of ["", ...treeAncestorDirs(path)]) {
    if (!tree.loadedDirs[dir]) continue;
    const stamp = noteTreeListingStart(dir);
    try {
      applyTreeListing(dir, await api.list(dir), stamp);
    } catch {
      // Best effort; a transient list error self-heals on the next event.
    } finally {
      settleTreeListing(stamp);
    }
  }
}

export async function handleDraftPromoted(path: string): Promise<void> {
  if (isDraftPath(path)) return;
  await refreshTreeForPath(path);
  for (const dir of treeAncestorDirs(path)) {
    try {
      await loadTreeDir(dir);
    } catch {
      // Best effort; the explicit parent refresh below will retry
      // the visible directory if it is already loaded.
    }
  }
  await refreshTreeForPath(path);
  revealAndSelect(path);
  scheduleWorkspaceRefresh();
  forgetLinkKinds();
  // The graph is a workspace surface; a standalone window has no
  // /api/graph to invalidate or load and must not fetch a 404.
  if (windowCaps.workspace) {
    // The promotion's own watch frame joins the same burst.
    noteGraphChanged(graphSurfaceOpen);
    if (hasGraphTab()) {
      // A promoted draft becomes a real file at `path`: the cue for the
      // open graph tabs.
      graphReloadSignal.paths = [path];
      graphReloadSignal.nonce += 1;
    }
  }
}

registerDraftPromotionSink((path) => {
  void handleDraftPromoted(path);
});

// File-Browser operations (rename/move/delete/create) are blocked on
// draft paths on purpose: drafts are saved or discarded from editor
// tabs, not the tree. Keyed off `draftsDir()` via the shared helper.
function fileBrowserDraftsPathReason(path: string): string | null {
  if (!isDraftPath(path)) return null;
  return "Drafts are saved or discarded from editor tabs";
}

function nearestLoadedParentDir(path: string): string | null {
  // Above a workspace draft's directory there is only the empty string,
  // which names the workspace root for every other path.
  if (isDraftClientPath(path)) return null;
  return nearestLoadedDirAtOrAbove(parentDir(path));
}

function nearestLoadedDirAtOrAbove(dir: string): string | null {
  for (;;) {
    if (tree.loadedDirs[dir]) return dir;
    if (dir === "") return null;
    dir = parentDir(dir);
  }
}

/// Whether an upload to `root` lands in the file tree this window shows: a
/// workspace window's tree holds the workspace, the Files app's holds its
/// filesystem.
function uploadShowsInTree(root: TransferRoot | undefined): boolean {
  return root !== "filesystem" || usesStandaloneFiles();
}

export async function noteDraftCreated(path: string): Promise<void> {
  // A workspace's draft is listed, not shown in the tree: record that this
  // window knows of it before any list is read, then ask for the list.
  if (isDraftClientPath(path)) {
    noteDraftBorn(path);
    void refreshDrafts();
  }
  await surfaceDraftInTree(path);
  scheduleWorkspaceRefresh();
  // The graph is a workspace surface; a standalone window has no
  // /api/graph to invalidate or load and must not fetch a 404.
  if (windowCaps.workspace) {
    noteGraphChanged(graphSurfaceOpen);
    if (hasGraphTab()) {
      // New draft at `path`: the cue for the open graph tabs.
      graphReloadSignal.paths = [path];
      graphReloadSignal.nonce += 1;
    }
  }
}

let workspaceReadEpoch = 0;

export async function refreshWorkspace(): Promise<void> {
  const epoch = workspaceReadEpoch;
  const generation = await waitForPreferenceWrites();
  if (epoch !== workspaceReadEpoch) return;
  const info = await api.workspace();
  if (epoch !== workspaceReadEpoch) return;
  if (generation === preferenceWriteGeneration()) {
    workspace.info = info;
    applyServerPreferences();
  } else {
    // Keep the served object's identity: Settings holds optimistic writes
    // over it until a fresh server record replaces it. Metadata still moves.
    if (workspace.info) {
      workspace.info = { ...info, preferences: workspace.info.preferences };
    }
    // No-op writes emit no watcher frame to request the fresh record.
    scheduleWorkspaceRefresh();
  }
  surfaceWorkspaceWarnings(info);
}

/// Debounced refresh of the workspace payload (preferences + name).
/// The watcher fires a burst of events on file save; we don't want
/// to hammer the server with one /api/workspace call per event.
let workspaceRefreshTimer: ReturnType<typeof setTimeout> | null = null;
export function scheduleWorkspaceRefresh(): void {
  // A terminal-only window has no workspace payload to refresh, and asking
  // the slim tenant for one is a guaranteed 404. Its settings still change,
  // though, and a `config_changed` frame arrives here, so refresh the same
  // preferences from the route that tenant does serve. Undebounced: this
  // path is driven by settings writes, not by a watcher-event burst.
  if (!windowCaps.workspace) {
    void refreshStandalonePreferences();
    return;
  }
  if (workspaceRefreshTimer) return;
  workspaceRefreshTimer = setTimeout(() => {
    workspaceRefreshTimer = null;
    // Best-effort background refresh fired from a watcher-event burst: swallow
    // a transient failure (the next event reschedules) so a rejected
    // api.workspace() never escapes as an unhandled promise rejection.
    refreshWorkspace().catch(() => {});
  }, 250);
}

export function stopWorkspaceRefresh(): void {
  workspaceReadEpoch += 1;
  if (workspaceRefreshTimer !== null) clearTimeout(workspaceRefreshTimer);
  workspaceRefreshTimer = null;
}

// ---- URL hash bridge for layout + UI persistence ------------------------
//
// The `s` key carries the pane/tab layout, including graph and browser
// tabs. The `search` key opens Search with its inspector bit and query.
// Other overlays, including Settings, have no URL-hash state.

const HASH_LAYOUT = "s";
const CLI_RELOAD_BITS_KEY = "chan-cli-reload-bits";
const HASH_SIDEBAR = "c"; // "1" if collapsed, absent if expanded
const HASH_SEARCH = "search";
// Hash writes retain only the layout and workspace-wide Search state.
const HASH_KEYS = new Set([
  HASH_LAYOUT,
  HASH_SEARCH,
]);

function hashParams(): URLSearchParams {
  const h = window.location.hash;
  return new URLSearchParams(h.startsWith("#") ? h.slice(1) : h);
}

function dropUnknownHashKeys(params: URLSearchParams): void {
  for (const key of [...params.keys()]) {
    if (!HASH_KEYS.has(key)) params.delete(key);
  }
}

/// Read and strip `?fresh=1` from the page URL. Return true when present so
/// this boot skips saved state; a reload follows the usual restore path.
/// The socket's first ready still reads and applies the saved blob.
function readAndConsumeFreshFlag(): boolean {
  const url = new URL(window.location.href);
  const fresh = url.searchParams.get("fresh") === "1";
  if (fresh) {
    url.searchParams.delete("fresh");
    window.history.replaceState({}, "", url.toString());
  }
  return fresh;
}

function readAndConsumeTerminalStart(): boolean {
  const url = new URL(window.location.href);
  const start = url.searchParams.get("start") === "terminal";
  if (start) {
    url.searchParams.delete("start");
    window.history.replaceState({}, "", url.toString());
  }
  return start;
}

/// Parse the layout encoding from `location.hash` (if any). Tolerant of
/// missing/malformed input.
function readLayoutHash(): ReturnType<typeof serializeLayout> {
  const raw = hashParams().get(HASH_LAYOUT);
  if (!raw) return null;
  try {
    return JSON.parse(raw);
  } catch {
    return null;
  }
}

/// The private marker belongs to this window and this exact layout hash.
/// Read it before the session GET. A valid value stays until the restored
/// tabs' markers replace it, unless this page unloads during the GET: that
/// flushes its still-empty layout and can lose the notice on another reload.
function readAndConsumeCliReloadBits(fresh: boolean): number[] | null {
  try {
    const raw = window.sessionStorage.getItem(CLI_RELOAD_BITS_KEY);
    if (raw === null) return null;
    if (fresh) {
      window.sessionStorage.removeItem(CLI_RELOAD_BITS_KEY);
      return null;
    }
    const value: unknown = JSON.parse(raw);
    const carrier = value && typeof value === "object" && !Array.isArray(value)
      ? value as Record<string, unknown>
      : null;
    if (
      !carrier ||
      carrier.windowId !== sessionWindowId() ||
      carrier.hash !== (hashParams().get(HASH_LAYOUT) ?? "") ||
      !Array.isArray(carrier.bits) ||
      !carrier.bits.every((bit) => bit === 0 || bit === 1 || bit === 2)
    ) {
      window.sessionStorage.removeItem(CLI_RELOAD_BITS_KEY);
      return null;
    }
    return carrier.bits;
  } catch {
    // Unavailable storage cannot assert a notice on a restored tab.
    try { window.sessionStorage.removeItem(CLI_RELOAD_BITS_KEY); } catch { /* unavailable */ }
    return null;
  }
}

function writeCliReloadBits(hash: string, bits: number[]): void {
  try {
    if (isSessionDiscarded()) {
      window.sessionStorage.removeItem(CLI_RELOAD_BITS_KEY);
      return;
    }
    const value = JSON.stringify({ windowId: sessionWindowId(), hash, bits });
    if (window.sessionStorage.getItem(CLI_RELOAD_BITS_KEY) !== value) {
      window.sessionStorage.setItem(CLI_RELOAD_BITS_KEY, value);
    }
  } catch {
    // The URL still restores the layout when private storage is unavailable.
  }
}

/// Keep a restored command's private reload marker current without rewriting
/// the URL before its Search overlay has been restored from that URL.
function persistRestoredCliReloadBits(): void {
  const bits: number[] = [];
  serializeLayout({ cliReloadBits: bits });
  if (bits.some((bit) => bit !== 0)) {
    writeCliReloadBits(hashParams().get(HASH_LAYOUT) ?? "", bits);
  }
}

/// Split `<flag>:<rest>` where flag is a single `0`/`1` for an
/// inspector-open bit. Returns `[bit, rest]`; if no leading flag
/// is present the bit comes back as null and the original string
/// is returned as the rest (legacy hash format).
function splitInspectorBit(raw: string): [boolean | null, string] {
  if (raw.length >= 2 && raw[1] === ":" && (raw[0] === "0" || raw[0] === "1")) {
    return [raw[0] === "1", raw.slice(2)];
  }
  return [null, raw];
}

/// Apply optional search overlay state from `location.hash` after the layout
/// has been restored. Its key opens search and restores the inspector flag
/// and query; without the key this function leaves search unchanged.
function applyOverlaysFromHash(): void {
  const params = hashParams();
  // Graph and browser surfaces are first-class tabs restored via the
  // layout `s` key; only search reads its hash key here. Old `files=`
  // and `graph=` bookmarks are ignored and stripped on next write.
  if (params.has(HASH_SEARCH)) {
    // Encoding: `<inspectorBit>:<query>`. Both fields optional.
    const [ins, query] = splitInspectorBit(params.get(HASH_SEARCH) ?? "");
    if (ins !== null) searchPanel.inspectorOpen = ins;
    searchPanel.query = query;
    searchPanel.open = true;
  }
}

/// Trailing-debounce window for the hash write. Lighter than the
/// session save (it never touches disk) but long enough to collapse a
/// burst of layout mutations into one `history.replaceState`.
const HASH_DEBOUNCE_MS = 150;
// All layout writers share this rolling budget. The headroom covers the
// infrequent URL rewrites outside layout persistence, with two slots kept
// for discard or final unload. No-op writes use no slot.
const HASH_WRITE_WINDOW_MS = 10_250;
const HASH_WRITE_BUDGET = 80;
const HASH_EXIT_RESERVE = 2;
let hashDebounceTimer: ReturnType<typeof setTimeout> | null = null;
let hashFocusTask: object | null = null;
const hashWriteTimes: number[] = [];
let hashRetryAfter = 0;

export function __testResetHashWriteBudget(): void {
  hashWriteTimes.length = 0;
  hashRetryAfter = 0;
  if (hashDebounceTimer !== null) clearTimeout(hashDebounceTimer);
  hashDebounceTimer = null;
  hashFocusTask = null;
}

function hashWriteDelay(now: number, exiting: boolean): number {
  while (hashWriteTimes.length && hashWriteTimes[0] <= now - HASH_WRITE_WINDOW_MS) {
    hashWriteTimes.shift();
  }
  const limit = HASH_WRITE_BUDGET + (exiting ? HASH_EXIT_RESERVE : 0);
  const capacityAt = hashWriteTimes.length >= limit
    ? hashWriteTimes[hashWriteTimes.length - limit] + HASH_WRITE_WINDOW_MS
    : now;
  return Math.max(0, capacityAt - now, hashRetryAfter - now);
}

function queueHashWrite(delay = HASH_DEBOUNCE_MS): void {
  if (hashDebounceTimer !== null) clearTimeout(hashDebounceTimer);
  hashDebounceTimer = setTimeout(() => {
    hashDebounceTimer = null;
    persistStateToHash();
  }, Math.max(HASH_DEBOUNCE_MS, delay));
}

/// Write the current layout + overlay state to `location.hash` via
/// `history.replaceState` (so reloads are silent and the browser
/// back/forward stack stays clean). Empty values strip their key
/// entirely so a hash never grows orphans.
///
/// Synchronous while the shared write budget has capacity. The unload
/// and discard callers can use the reserved slots; other callers defer until
/// capacity returns. Hot reactive callers use
/// `schedulePersistStateToHash` instead.
/// An explicit flush supersedes queued work; discarded windows omit layout
/// and search state.
export function persistStateToHash({ exiting = false, discard = false }: { exiting?: boolean; discard?: boolean } = {}): void {
  hashFocusTask = null;
  if (hashDebounceTimer !== null) {
    clearTimeout(hashDebounceTimer);
    hashDebounceTimer = null;
  }
  const cliReloadBits: number[] = [];
  const ser = isSessionDiscarded() ? null : serializeLayout({ cliReloadBits });
  const url = new URL(window.location.href);
  const params = hashParams();
  // Keep shared links limited to the state this app restores.
  dropUnknownHashKeys(params);
  if (!ser) {
    params.delete(HASH_LAYOUT);
  } else {
    params.set(HASH_LAYOUT, JSON.stringify(ser));
  }
  // Sidebar visibility is not part of the shared URL state.
  params.delete(HASH_SIDEBAR);
  saveSearchDetailsVisibility();
  // ---- overlay keys: presence = open ------------------------
  // Search is the only overlay persisted here; graph and browser tabs
  // persist via the layout `s` key above.
  if (!isSessionDiscarded() && searchPanel.open) {
    const ins = searchPanel.inspectorOpen ? "1" : "0";
    params.set(HASH_SEARCH, `${ins}:${searchPanel.query ?? ""}`);
  } else {
    params.delete(HASH_SEARCH);
  }
  const next = params.toString();
  url.hash = next ? `#${next}` : "";
  const href = url.toString();
  // Dedup: a replaceState that wouldn't change the URL still counts
  // toward WebKit's >100-calls / 10s throttle (the SecurityError that
  // hangs the file browser on "Loading"), so skip the no-op. The
  // file-browser expansion effect re-runs on every `fbTreeInstances`
  // registry churn and recomputes the same hash each time; this
  // collapses that storm to zero writes.
  if (href !== window.location.href) {
    const delay = hashWriteDelay(performance.now(), exiting || discard);
    if (delay > 0) {
      queueHashWrite(delay);
      return;
    }
    try {
      history.replaceState(null, "", href);
    } catch (error) {
      if (!(error instanceof DOMException) || error.name !== "SecurityError") throw error;
      hashRetryAfter = performance.now() + HASH_WRITE_WINDOW_MS;
      queueHashWrite(HASH_WRITE_WINDOW_MS);
      return;
    }
    // Chromium may refuse a flooded history call without throwing. Keep the
    // reload metadata paired with the URL that actually took the write.
    if (window.location.href !== href) {
      hashRetryAfter = performance.now() + HASH_WRITE_WINDOW_MS;
      queueHashWrite(HASH_WRITE_WINDOW_MS);
      return;
    }
    hashWriteTimes.push(performance.now());
  }
  writeCliReloadBits(params.get(HASH_LAYOUT) ?? "", cliReloadBits);
}

export function dismissCliReloadNotice(tab: TerminalTab): void {
  tab.cliReloadNotice = false;
  persistStateToHash();
}

/// Hash-persistence alias, including the unload flush that uses reserved
/// write capacity by passing `exiting: true`.
export const persistLayoutToHash = persistStateToHash;

/// Focus changes coalesce until the event ends, so an ordinary reload sees
/// the focused pane. Other layout changes use the trailing debounce. Both
/// paths share the writer's budget; an exhausted budget defers the latest
/// state until capacity returns, including focus beyond that limit.
export function schedulePersistStateToHash({ focus = false }: { focus?: boolean } = {}): void {
  if (focus) {
    if (hashFocusTask !== null) return;
    const task = {};
    hashFocusTask = task;
    queueMicrotask(() => {
      if (hashFocusTask !== task) return;
      hashFocusTask = null;
      persistStateToHash();
    });
  } else if (hashFocusTask === null) {
    queueHashWrite();
  }
}

/// Test hook for URL-hash overlay restore. The public bootstrap path
/// mixes hash, remote session, auth, and websocket startup; keeping
/// this narrow lets regression tests cover hash parsing without
/// faking the whole app lifecycle.
export const __testApplyOverlaysFromHash = applyOverlaysFromHash;

// ---- session persistence (per-window, server-side) ---------------------
//
// PUT/GET `/api/session?w=<window-id>`, which a workspace server keeps at
// `~/.chan/workspaces/<metadata_key>/sessions/<window-id>`. The
// payload is the layout shape from `serializeLayout()` plus a
// `treeExpanded` map (file browser directory state). Debounced more
// than the URL-hash write since this hits the disk.
const SESSION_DEBOUNCE_MS = 750;
let sessionTimer: ReturnType<typeof setTimeout> | null = null;
// The last snapshot sent or seeded: a fetched blob equal to it applies
// nothing, and while it is null no save has been sent or seeded.
let lastSessionSnapshot: string | null = null;
// The snapshot the server is known to hold: a save's successful answer, or a
// seed from an apply or a peer's frame; null while a save is unanswered or
// after it failed, since either the earlier blob or the new one can be stored
// then. A save of the snapshot it holds sends nothing, and the exit flush
// compares against it too, because the browser cancels an ordinary request
// with its page: a save still unanswered when the page goes may never land.
let savedSessionSnapshot: string | null = null;
// Bumped by every save sent and every seed. An answer records its snapshot as
// saved only while its save is the latest, so a slow answer never stands for a
// seed taken while its write is out.
let sessionSaveSeq = 0;
// The window's one session write in flight. A save asked for while it is out
// waits for it, then serializes the layout as it is, so a burst of saves
// reaches the server as one write after it, in order.
let sessionWrite: Promise<void> | null = null;
let sessionSaveQueued = false;
// After a failed write the window backs off before it writes again, 1 s
// doubling to 30 s, and a success resets it. A save asked for meanwhile waits
// for the retry, which serializes the layout as it is when it fires.
const SESSION_RETRY_MIN_MS = 1_000;
const SESSION_RETRY_MAX_MS = 30_000;
let sessionRetryTimer: ReturnType<typeof setTimeout> | null = null;
let sessionWriteFailures = 0;
// The status set for two failed writes in a row. A success clears the status
// only while it still holds this text, so a later message survives.
let sessionSaveReport: string | null = null;
// A peer's frame whose read waited for a write that failed: the next write
// that lands reads the blob.
let sessionReadOwed = false;
// A peer's save this page has heard of, or may have missed, and not taken in.
// The page's hash can lack it, so the page leaves no own-reload mark at exit
// and its next load in this tab opens the window as the server holds it. A
// peer's frame or a socket open after the page's first sets it. A read that
// takes the blob in clears it when no peer frame arrived while its GET was
// out; a read that finds no blob, or whose blob Hybrid Nav defers, leaves it
// set.
let sessionPeerSaveUnread = false;
let sessionPeerFrames = 0;
// A boot that stops before its session read must not delete a blob it
// never saw.
// Both boot paths set this if their read finds a blob.
// A diverged peer apply also sets it, for the life of the page, when this
// window holds a layout after it. While false, an empty layout with no sent
// or applied snapshot sends no DELETE.
let sessionLoadFoundBlob = false;
let bootstrapHydrated = true;
let layoutPersistenceReady = false;
// Explicit window-discard intent. Once a window is discarded (^W/^D to empty,
// the close-window action when a devserver is not connected, or an empty
// window), its saved blob is deleted and never re-written, so the window
// disappears from `cs window list` and the server reaps its terminal sessions
// (it keys the reap on the window label, which is both the WS `window_id` and
// the blob `?w=` key). Distinct from a BURY, which keeps the blob so the
// window can be re-surfaced. A failed native close resumes saving unless the
// library has already removed the window itself.
let sessionDiscarded = false;
let sessionDiscardGeneration = 0;
// The in-flight PUT whose post-write DELETE has already been armed.
let discardAfterWrite: Promise<void> | null = null;
// The library owns window identity; a session PUT cannot restore its row.
// Once told the row is gone, this page must never persist it again.
let windowDiscardedByLibrary = false;
let failedWindowCloseReason: string | null = null;

/// Whether the library has told this page its window was discarded. A failed
/// native close cannot undo this, including for a reload initiated by the page.
export function isWindowDiscardedByLibrary(): boolean {
  return windowDiscardedByLibrary;
}

function isSessionDiscarded(): boolean {
  return sessionDiscarded || windowDiscardedByLibrary;
}

function windowCloseFailureMessage(reason: string, discardedByLibrary: boolean): string {
  const saving = discardedByLibrary ? "this window was discarded" : "saving continues";
  return `Window could not be closed: ${reason}; its terminals may have ended; ${saving}.`;
}

/// Wrapped session payload. Missing fields use defaults on restore so a field
/// added to this payload does not invalidate old session.json files.
type SessionPayload = {
  /// Pane / tab tree (output of `serializeLayout()`).
  layout?: ReturnType<typeof serializeLayout>;
  /// File browser tree-expansion map.
  treeExpanded?: Record<string, boolean>;
};

function serializeSession(): SessionPayload | null {
  // An explicit window discard suppresses every save so the blob stays
  // deleted and the window leaves nothing in `cs window list`.
  if (isSessionDiscarded()) return null;
  const layout = serializeLayout({ terminalSessions: true });
  const retained = sessionLoadFoundBlob || !!lastSessionSnapshot || nativeExitRetained || nativeEmptyRetained;
  if (!layout) {
    return nativeCloseManaged && retained ? { layout: { k: "l", t: [] } } : null;
  }
  // Durable (file / graph / browser) content OR a terminal carrying a live
  // server session to RE-ATTACH (a `tsid`): persist WITH the session ids, so a
  // close->reopen, or a chan-desktop disconnect->reconnect that re-creates the
  // WKWebView, re-attaches the live PTYs from the on-disk blob instead of
  // spawning fresh shells. (sessionStorage, the same-tab reattach channel, is
  // gone on a fresh load.) `treeExpanded` rides along only here, where there is
  // durable content to restore it into.
  //
  // An open Team Work spawn-agents dialog also forces the full session save: its
  // lead terminal may be the window's only tab and may not have connected (no
  // `tsid`) yet, which would otherwise fall to the structure-only branch below
  // and drop the dialog's `twk` config draft. Persisting the full session keeps
  // the dialog reload-survivable (#4).
  if (
    layoutHasDurableContent(layout) ||
    layoutHasReattachableTerminal(layout) ||
    teamDialogState.request !== null
  ) {
    const treeMap: Record<string, boolean> = {};
    for (const [k, v] of Object.entries(treeExpanded.map)) {
      if (v) treeMap[k] = true;
    }
    return {
      layout,
      ...(Object.keys(treeMap).length > 0 ? { treeExpanded: treeMap } : {}),
    };
  }
  // No durable content and no live PTY -- a terminal-only or empty-split window
  // (e.g. after a restart, or a workspace off->on that killed its PTYs).
  // Persist the pane STRUCTURE so the layout survives, and recreate it with
  // FRESH shells: serialize WITHOUT session ids so restore spawns fresh PTYs
  // rather than chasing dead tsids. A single empty pane persists only when
  // native close retains it.
  if (layoutHasPersistableStructure(layout)) {
    const structure = serializeLayout({ terminalSessions: false });
    if (structure) return { layout: structure };
  }
  if (nativeCloseManaged && retained) return { layout: serializeLayout({ terminalSessions: false }) ?? { k: "l", t: [] } };
  return null;
}

async function restoreSession(p: SessionPayload, graft: TerminalGraft): Promise<void> {
  // Apply tree expansion before layout restore so both slices agree.
  applySessionSidecars(p);
  if (p.layout) {
    await restoreLayout(p.layout, graft);
  }
}

/// Apply the non-layout slices of a session payload: file-browser
/// tree-expansion. Pulled out of `restoreSession` so the URL-hash
/// bootstrap path (which owns the layout but not the personal UI
/// prefs) can still load these from session.json. The hash is meant
/// to be shareable; directory open/closed state stays in session.json
/// regardless of where the layout came from. Graph + browser surfaces
/// are tabs persisted in the layout, not overlay-scope fields.
function applySessionSidecars(p: SessionPayload): void {
  if (p.treeExpanded && typeof p.treeExpanded === "object") {
    restoreTreeExpandedMap(p.treeExpanded);
    markTreeExpansionRestored();
  }
}

/// Whether an emptied web window leaves its layout-blob DELETE unsent, at the
/// debounced save and at the exit flush. That DELETE also drops the window
/// from the persisted set, which is the leader's to manage, so a gateway window
/// (its own row's origin role is follower) leaves it while another window
/// holds the leader slot. A window on the serving machine never suppresses,
/// leading or not: the blob is its own, and an unsent DELETE would keep its
/// closed tabs on the server for the next open to restore. A gateway window
/// that leads deletes too, and so does one that sees the slot vacant: with no
/// other leader nobody else owns the window, and the unsent DELETE would only
/// strand it. A window with no row of its own is no follower, and desktop
/// windows always manage their own blob.
///
/// The decision is made once, by the first save that finds the view empty
/// (the debounced save, else the exit flush), from the roster this page last
/// received. A suppressed debounced save records the empty view as saved, so
/// no later save of that view and no exit flush sends the DELETE, even after
/// this window gains the slot. The roster is not cleared when the socket
/// drops, so during a reconnect the page decides on its last roster even if
/// the server has moved the slot since: a gateway window deletes its own blob
/// when that roster named it leader, and keeps it when it named another.
function followerSuppressesSessionDelete(): boolean {
  if (isTauriDesktop() || !isFollower()) return false;
  return sessionState.leader !== null && sessionState.leader !== sessionWindowId();
}

/// The layout of the snapshot this window last sent or seeded, or null where
/// it sent none or that of a window with no layout.
function lastSentSessionLayout(): SerNode | null {
  if (!lastSessionSnapshot) return null;
  return (JSON.parse(lastSessionSnapshot) as SessionPayload).layout ?? null;
}

/// Record `snapshot` as sent and as held by the server, where no answer is
/// due: an apply, a peer's DELETE, a discard, an empty window that saves
/// nothing, or a gateway window's empty view while another window leads.
function seedSessionSnapshot(snapshot: string | null): void {
  lastSessionSnapshot = snapshot;
  savedSessionSnapshot = snapshot;
  sessionSaveSeq += 1;
  // Nothing is owed after a seed: the server holds the applied blob, or a
  // peer deleted the blob and the page does not write it back, so a back-off
  // armed before the seed has nothing to send.
  if (snapshot !== null && sessionRetryTimer) endSessionWriteSeries();
}

/// Record `snapshot` as sent by `write`, the window's write in flight until it
/// settles, and as saved once `write` succeeds unless a seed has superseded
/// it.
function sendSessionSnapshot(snapshot: string, write: Promise<void>): Promise<void> {
  lastSessionSnapshot = snapshot;
  savedSessionSnapshot = null;
  const seq = ++sessionSaveSeq;
  const settled = write.then(
    () => {
      sessionWrite = null;
      if (seq === sessionSaveSeq) savedSessionSnapshot = snapshot;
      sessionWriteSucceeded();
    },
    (e: unknown) => {
      sessionWrite = null;
      sessionWriteFailed(e);
      throw e;
    },
  );
  sessionWrite = settled;
  return settled;
}

/// End a series of failed writes: the next failure is the first of a new one,
/// and the report clears while it still shows.
function endSessionWriteSeries(): void {
  sessionWriteFailures = 0;
  if (sessionSaveReport !== null) {
    if (ui.status === sessionSaveReport) {
      ui.status = null;
      ui.statusKind = null;
    }
    sessionSaveReport = null;
  }
}

/// A write landed: the back-off and the report end, a save that waited for
/// the write goes out if the layout still differs from what the server holds,
/// and a read the write held back is armed.
function sessionWriteSucceeded(): void {
  endSessionWriteSeries();
  if (sessionSaveQueued) {
    sessionSaveQueued = false;
    void commitSessionSave()?.catch(() => {});
  }
  if (sessionReadOwed) {
    sessionReadOwed = false;
    scheduleSessionSyncRefetch();
  }
}

/// Ordinary and keepalive layout PUTs share the exact terminal refusal.
function discardForSessionPutError(e: unknown): boolean {
  if (e instanceof ApiError && e.status === 410 && apiErrorCode(e) === "window_discarded") {
    handleLibraryWindowDiscard();
    return true;
  }
  return false;
}

/// A write failed: the retry carries the layout as it is when it fires, so a
/// save that waited for the write waits for the retry; the second failure in
/// a row is reported until a write lands, and a later failure updates the
/// report only while it shows, so a newer message stays.
function sessionWriteFailed(e: unknown): void {
  if (discardForSessionPutError(e)) return;
  if (isSessionDiscarded()) return;
  sessionSaveQueued = false;
  sessionWriteFailures += 1;
  if (sessionWriteFailures >= 2) {
    const shown = sessionWriteFailures === 2 || ui.status === sessionSaveReport;
    sessionSaveReport = `layout not saved: ${e instanceof Error ? e.message : String(e)}`;
    if (shown) {
      ui.status = sessionSaveReport;
      ui.statusKind = "persistent";
    }
  }
  const delay = Math.min(SESSION_RETRY_MIN_MS * 2 ** (sessionWriteFailures - 1), SESSION_RETRY_MAX_MS);
  sessionRetryTimer = setTimeout(() => {
    sessionRetryTimer = null;
    void commitSessionSave()?.catch(() => {});
  }, delay);
}

/// Wait until the window has no session write out. True when the last write
/// landed, false when it failed and its retry is armed.
async function settleSessionWrites(): Promise<boolean> {
  while (sessionWrite) {
    try {
      await sessionWrite;
    } catch {
      return false;
    }
  }
  return true;
}

export function scheduleSessionSave(): void {
  if (!bootstrapHydrated || isSessionDiscarded()) return;
  if (sessionTimer) clearTimeout(sessionTimer);
  sessionTimer = setTimeout(() => {
    sessionTimer = null;
    void commitSessionSave()?.catch(() => {});
  }, SESSION_DEBOUNCE_MS);
}

/// The app enables colour-choice persistence with its layout effect after its
/// initial load, including extensions, has finished.
export function markLayoutPersistenceReady(): void {
  layoutPersistenceReady = true;
}

/// A person's focus-colour choice writes the loaded layout to the address
/// immediately and schedules the ordinary session save.
export function chooseWindowFocusColor(color: FocusColor): void {
  setWindowFocusColor(color);
  if (!layoutPersistenceReady) return;
  persistStateToHash();
  scheduleSessionSave();
}

/// Serialize + persist the session now. The debounce body of
/// `scheduleSessionSave`, also fired early by the co-view sync path when
/// an inbound notify races a pending local save. Return the write it started
/// or waits behind, so the caller can await it before it reads the session
/// back; undefined when it sent nothing.
function commitSessionSave(): Promise<void> | undefined {
  if (!bootstrapHydrated || isSessionDiscarded()) return;
  const payload = serializeSession();
  // Keep the all-terminal reload-reattach snapshot current (incl. a changed
  // tsid) before the on-disk dedup short-circuits below.
  syncLayoutReloadSnapshot(payload);
  if (sessionWrite) {
    sessionSaveQueued = true;
    return sessionWrite;
  }
  if (sessionRetryTimer) return;
  const next = payload ? JSON.stringify(payload) : "";
  if (!payload && lastSessionSnapshot === null && !sessionLoadFoundBlob) {
    seedSessionSnapshot("");
    return;
  }
  if (next === savedSessionSnapshot) return;
  if (!payload) {
    // A no-blob load with no sent or applied layout is silent above: a
    // DELETE could erase a co-viewer's new blob. An emptied saved window
    // deletes its blob so it leaves the saved-window list. A gateway window
    // skips this while another window leads (followerSuppressesSessionDelete).
    if (followerSuppressesSessionDelete()) {
      // Seeded, not sent: neither a later save nor the exit flush sends the
      // DELETE, even once this window gains the leader slot.
      seedSessionSnapshot(next);
      return;
    }
    return sendSessionSnapshot(next, api.deleteSession());
  }
  return sendSessionSnapshot(next, api.putSession(payload));
}

/// Send a save waiting in the debounce or the back-off now. Return the write
/// it started, or undefined when it sent nothing, so the co-view fetch can
/// wait for it.
function flushPendingSessionSave(): Promise<void> | undefined {
  if (!sessionTimer && !sessionRetryTimer) return;
  if (sessionTimer) clearTimeout(sessionTimer);
  if (sessionRetryTimer) clearTimeout(sessionRetryTimer);
  sessionTimer = null;
  sessionRetryTimer = null;
  return commitSessionSave();
}

// ---- live co-view session sync ------------------------------------------
//
// Two clients on one `?w=` share a session blob. After every successful
// blob write the server broadcasts `{"kind":"session_changed","w":...,
// "client":...}` on the tenant `/ws` bus (`"deleted":true` for a blob
// DELETE); the receiver refetches the blob and reconciles it onto the
// live tree via `reconcileLayout` (structure only; per-client view state
// never syncs). The page's first socket ready arms the same refetch to
// recover a write made before its subscription; later readies arm none.
// Frames echoing this window's own `client` nonce are dropped; a missing
// `client` means the writer sent no nonce and is treated as foreign.
const SESSION_SYNC_REFETCH_MS = 250;
let sessionSyncTimer: ReturnType<typeof setTimeout> | null = null;
// App's standalone empty-window effect reads this mark. Its arming effect
// clears the mark while a tab exists, so plain module state is enough: an
// empty window stays marked until a tab makes that effect run again.
let remoteApplyEmptiedWindow = false;

export function clearRemoteApplyEmptyWindow(): void {
  remoteApplyEmptiedWindow = false;
}

export function wasWindowEmptiedByRemoteApply(): boolean {
  return remoteApplyEmptiedWindow;
}

function onSessionChangedFrame(frame: {
  w?: string;
  client?: string;
  deleted?: boolean;
}): void {
  // Pre-hydration frames: bootstrap fetches the freshest blob itself. A
  // discarded window is closing and must not resurrect state.
  if (!bootstrapHydrated || isSessionDiscarded()) return;
  if (frame.w !== sessionWindowId()) return;
  if (frame.client && frame.client === clientNonce()) return;
  if (frame.deleted) {
    // A peer deleted the blob (window discard, empty-out, or a
    // cross-window move-out). Seed the save dedupe with the CURRENT
    // serialization so a pending or trailing save of this same state
    // does not immediately re-persist the blob the peer removed (the
    // follower-resurrects-a-discarded-window quirk). Deliberately NOT a
    // hard stop: a genuinely new local mutation still saves (the user
    // is actively using this window); a peer's DELETE must not latch
    // the pair into a never-syncing state.
    const local = serializeSession();
    seedSessionSnapshot(local ? JSON.stringify(local) : "");
    return;
  }
  sessionPeerSaveUnread = true;
  sessionPeerFrames += 1;
  scheduleSessionSyncRefetch();
}

/// Burst-coalesced refetch, mirroring `scheduleWorkspaceRefresh`: the
/// first frame or the page's first socket ready arms the timer; the rest of
/// the burst rides it out.
function scheduleSessionSyncRefetch(): void {
  if (sessionSyncTimer) return;
  sessionSyncTimer = setTimeout(() => {
    sessionSyncTimer = null;
    // Best-effort: a transient fetch failure is repaired by the next
    // frame (every PUT notifies) or by the local save-back loop.
    void applyRemoteSessionBlob().catch(() => {});
  }, SESSION_SYNC_REFETCH_MS);
}

export function stopSessionSyncRefetch(): void {
  if (sessionSyncTimer) clearTimeout(sessionSyncTimer);
  sessionSyncTimer = null;
}

async function applyRemoteSessionBlob(): Promise<void> {
  if (!bootstrapHydrated || isSessionDiscarded()) return;
  // An inbound apply must never revert a local edit, nor read a blob older
  // than this window's own save. A save waiting in the debounce or the
  // back-off goes out FIRST (our PUT re-notifies the peer, which reconciles
  // toward it), a write in flight is waited for, and the refetch is re-armed
  // behind the write, so it observes post-write state: either our own blob
  // (content compare no-ops) or a genuinely newer peer write (applied; last
  // writer wins inside a debounce window). A write that fails leaves the
  // read owed to the next write that lands. Hybrid Nav keeps a waiting save
  // in place and screens the blob itself, below.
  const write = sessionWrite ?? (paneMode.active ? undefined : flushPendingSessionSave());
  if (write) {
    if (!(await settleSessionWrites())) {
      sessionReadOwed = true;
      return;
    }
    scheduleSessionSyncRefetch();
    return;
  }
  const asked = sessionSaveSeq;
  const framesAsked = sessionPeerFrames;
  const askedLayout = JSON.stringify(serializeSession());
  const fetched = await api.getSession();
  if (nativeExitRetained) {
    nativeExitRetained = !!(await nativeTerminalState())?.pending;
    if (nativeExitRetained && (fetched as SessionPayload | null)?.layout) {
      const payload = fetched as SessionPayload;
      payload.layout = retainedTerminalLayout(payload.layout!, false);
    }
  }
  // A write or a local change made while the GET is out is newer than the
  // blob it answers with, so the blob is dropped and the read taken again.
  if (sessionWrite || sessionSaveSeq !== asked || JSON.stringify(serializeSession()) !== askedLayout) {
    scheduleSessionSyncRefetch();
    return;
  }
  if (!fetched) return;
  const remoteLayout = (fetched as SessionPayload).layout;
  if (!remoteLayout) return;
  // A blob equal to the snapshot this window last sent or seeded is the
  // layout the window knows the server to hold: no other window has changed
  // it. Hybrid Nav keeps a waiting save in place, so a read during the mode
  // can find that earlier save, which lacks a change the mode began from,
  // and screening it would call the window's own unsent change another
  // window's. A stale transaction screens it all the same: once stale, even
  // a newer snapshot that resembles its entry baseline must replace the
  // pending one.
  //
  // The layout is what makes a blob the window's own there, not its bytes.
  // Another page of this window saves the layout it shows, the one this
  // window last sent, with a tree expansion or another volatile field of its
  // own, and that blob lacks the waiting change just the same.
  const own = JSON.stringify(fetched) === lastSessionSnapshot;
  const ownLayout =
    own || (paneMode.active && paneModeLayoutsSemanticallyEqual(lastSentSessionLayout(), remoteLayout));
  if ((paneMode.stale || !ownLayout) && paneModeDeferRemoteLayout(remoteLayout)) {
    // A reactive save armed before the conflict must not write the local
    // baseline back over the authoritative peer snapshot.
    if (sessionTimer) {
      clearTimeout(sessionTimer);
      sessionTimer = null;
    }
    return;
  }
  // A peer's frame that arrived while the GET was out can name a later save.
  if (sessionPeerFrames === framesAsked) sessionPeerSaveUnread = false;
  // An echo of a blob this window already carries needs no apply.
  if (own) return;
  // The layout this window last sent, read in the mode under a save that
  // waits in the debounce or the back-off: the waiting save is the newer
  // word, as it is outside the mode, where it goes out before the read.
  // Applied, the blob would undo the change that save waits to send.
  if (ownLayout && (sessionTimer !== null || sessionRetryTimer !== null)) return;
  applyRemoteSessionLayout(remoteLayout);
}

function applyRemoteSessionLayout(remoteLayout: SerNode): void {
  const hadTabs = hasAnyTab();
  const result = reconcileLayout(remoteLayout);
  if (hadTabs && !hasAnyTab()) remoteApplyEmptiedWindow = true;
  if (result === "applied") {
    // Pre-seed the save dedupe with OUR serialization of the just-applied
    // state so the trailing reactive save no-ops instead of echoing the
    // apply back to the peer.
    const local = serializeSession();
    seedSessionSnapshot(local ? JSON.stringify(local) : "");
  } else if (result === "diverged") {
    // A peer terminal without a session id can be skipped with nothing local
    // kept. There is nothing to push back, and a save would delete the blob
    // the peer just wrote. Record the empty layout as already sent.
    if (serializeSession() === null) {
      seedSessionSnapshot("");
      return;
    }
    // This window holds a layout the peer's blob lacks. Null the dedupe
    // snapshot: a retained tab can serialize identically to the last save.
    // The armed save pushes it back; a later empty save deletes this window.
    seedSessionSnapshot(null);
    sessionLoadFoundBlob = true;
    scheduleSessionSave();
  }
}

registerPaneModeSettledSink((pendingRemoteLayout) => {
  if (pendingRemoteLayout) applyRemoteSessionLayout(pendingRemoteLayout);
});

/// Discard this window's saved session: delete the blob NOW (by default the
/// server also reaps the window's live terminal sessions, keyed on the window
/// label) and stop any pending or future save from re-persisting it. The caller
/// closes the window afterward. Idempotent; fires a `keepalive` DELETE so the
/// reap survives an immediate window destroy/unload -- this is the explicit,
/// synchronous discard signal, not a reliance on a `pagehide`
/// flush (which a hidden/buried WKWebView may never fire).
///
/// `reap: false` (a cross-window terminal MOVE that emptied this window): still
/// DELETE the blob so the window leaves `cs window list`, but mark it
/// (`&moved=1`) so the server does NOT reap, and name the moved session
/// (`&session=`) so the window's later close spares it and nothing else -- the
/// moved PTY lives on, re-bound to the target window. Without a session the
/// close spares every session bound to the window. Without this the source's
/// synchronous DELETE can beat the target's async re-attach and kill the
/// just-moved terminal.
///
/// A save in flight at the discard can be stored after the DELETE and write the
/// blob back, so the same DELETE goes again once that write settles, if the
/// page still lives and this discard still owns it; the server takes a repeat
/// (a missing blob answers 204, and the forget or unpersist runs again). If a
/// close failed and saving resumed, any late DELETE schedules a fresh save so
/// the live window keeps its record.
///
/// The returned promise settles when the DELETE does, and its repeat when one
/// is due, successfully or not; `closeEmptiedWindow` waits on it after a
/// move-out.
export function discardWindowSession(opts?: {
  reap?: boolean;
  movedSession?: string;
}): Promise<void> {
  const inFlight = sessionWrite;
  discardWindowSessionLocal();
  sessionDiscardGeneration += 1;
  const generation = sessionDiscardGeneration;
  discardAfterWrite = inFlight;
  // sessionPath() always carries `?w=`, so `&moved=1` is always a valid append.
  let url = withTokenQuery(sessionPath());
  if (opts?.reap === false) {
    url += "&moved=1";
    if (opts.movedSession) url += `&session=${encodeURIComponent(opts.movedSession)}`;
  }
  const discard = (): Promise<void> => {
    try {
      return chanFetch(url, {
        method: "DELETE",
        keepalive: true,
      }).then(
        () => {},
        () => {},
      );
    } catch {
      /* page is going away; nothing useful we can do */
      return Promise.resolve();
    }
  };
  const sent = discard();
  const discardAgain = (): Promise<void> | undefined => {
    if (isSessionDiscarded() && sessionDiscardGeneration === generation) return discard();
  };
  const settled = inFlight
    ? Promise.all([sent, inFlight.then(discardAgain, discardAgain)]).then(() => {})
    : sent;
  return settled.then(() => {
    // Any discard can land after a failed close resumed saving. The server
    // holds no blob then, even if a later close has also failed.
    if (!isSessionDiscarded()) {
      seedSessionSnapshot("");
      scheduleSessionSave();
    }
  });
}

/// How long an emptied window waits for its move-out DELETE before it closes
/// anyway. A local DELETE answers in milliseconds; one still out after this
/// is hung, and an empty window must not stay open on it.
const MOVE_OUT_DELETE_WAIT_MS = 3_000;

/// Ask native admission before discarding an emptied desktop window.
///
/// The host's close discards the window and reaps every terminal session still
/// bound to it. After a cross-window move the moved session is bound here
/// until the target window's attach rebinds it, so the close must not reach
/// the host before the move-out DELETE has told the server which session
/// moved out; racing it killed the shell the user had just dropped elsewhere.
/// Older hosts wait at most `MOVE_OUT_DELETE_WAIT_MS` for that DELETE; modern
/// native admission keeps its pending question and performs owner cleanup
/// only after acceptance. A Cancel retains the empty pane and move marker.
export async function closeEmptiedWindow(opts: {
  movedOut: MovedOutTerminal | null;
  discard?: typeof discardWindowSession;
}): Promise<void> {
  if (isManagedNativeCloseSurface()) {
    nativeEmptyRetained = true;
    const { requestNativeWindowClose } = await import("./closeConfirm.svelte");
    if (await requestNativeWindowClose({ moved: opts.movedOut ? { session: opts.movedOut.session ?? null } : null })) return;
  }
  consumeLastMovedOutSession();
  const runDiscard = opts.discard ?? discardWindowSession;
  const discarded = runDiscard({
    reap: opts.movedOut === null,
    movedSession: opts.movedOut?.session ?? undefined,
  });
  if (opts.movedOut) {
    let timer: ReturnType<typeof setTimeout> | undefined;
    await Promise.race([
      discarded,
      new Promise<void>((resolve) => {
        timer = setTimeout(resolve, MOVE_OUT_DELETE_WAIT_MS);
      }),
    ]);
    clearTimeout(timer);
  }
  const result = await requestCloseWindow();
  if (!result.ok) recoverFailedWindowClose(result.reason);
}

/// Close this window after its last pane was explicitly closed (`app.pane.kill`),
/// on every surface: native desktop and mobile shells close via
/// `closeEmptiedWindow` (`request_close_window`), and browser windows discard
/// their session and library record, then raise the closed-window cover for
/// tabs that ignore `window.close()` and ask the browser to close the tab.
export async function closeWindowFromLastPane(opts: {
  movedOut: MovedOutTerminal | null;
  discard?: typeof discardWindowSession;
}): Promise<void> {
  if (isTauriDesktop()) {
    await closeEmptiedWindow(opts);
    return;
  }
  const runDiscard = opts.discard ?? discardWindowSession;
  const discarded = runDiscard({
    reap: opts.movedOut === null,
    movedSession: opts.movedOut?.session ?? undefined,
  });
  const libraryDiscard = ui.terminalControl
    ? Promise.resolve()
    : closeCurrentLibraryWindow();
  let timer: ReturnType<typeof setTimeout> | undefined;
  const settled = Promise.race([
    Promise.allSettled([discarded, libraryDiscard]),
    new Promise<void>((resolve) => {
      timer = setTimeout(resolve, MOVE_OUT_DELETE_WAIT_MS);
    }),
  ]);
  // Mark pending after starting the requests and before yielding, so a
  // synchronous throw cannot strand the mark while a server echo still lands
  // under it.
  markWindowClosePending();
  try {
    await settled;
  } finally {
    clearTimeout(timer);
    markWindowClosed();
  }
  try {
    window.close();
  } catch {
    /* not script-closable; SessionEndedOverlay covers the closed tab */
  }
}

/// Local half of a window discard: stop this window from persisting or
/// resurrecting its session (clear the debounce, drop the reload snapshot, set
/// the discarded guard and remove the layout and search from the hash). No
/// server call. A follower with an in-flight PUT gets a non-reaping cleanup
/// DELETE from the window command handler.
export function discardWindowSessionLocal(): void {
  sessionDiscarded = true;
  if (sessionTimer) {
    clearTimeout(sessionTimer);
    sessionTimer = null;
  }
  if (sessionRetryTimer) {
    clearTimeout(sessionRetryTimer);
    sessionRetryTimer = null;
  }
  sessionSaveQueued = false;
  endSessionWriteSeries();
  // No Cmd+R resurrection from the sessionStorage reload snapshot either.
  writeLayoutReloadSnapshot(null);
  writeCliReloadBits("", []);
  seedSessionSnapshot("");
  persistStateToHash({ discard: true });
}

/// Keep a window whose native close failed usable; ended terminals stay ended.
export function recoverFailedWindowClose(reason: string): void {
  // PUT can recreate the session blob, but cannot restore a library row.
  // Keep the discard's empty snapshot: an empty window owes no further DELETE.
  sessionDiscarded = false;
  failedWindowCloseReason = reason;
  persistStateToHash();
  scheduleSessionSave();
  setTransientStatus(windowCloseFailureMessage(reason, windowDiscardedByLibrary));
}

export function __testSetBootstrapHydrated(value: boolean): void {
  bootstrapHydrated = value;
}

/// Place a test at the post-load, pre-save boundary and return the prior flag
/// so the test can restore it.
export function __testSetSessionLoad(foundBlob: boolean): boolean {
  const previous = sessionLoadFoundBlob;
  seedSessionSnapshot(null);
  sessionLoadFoundBlob = foundBlob;
  return previous;
}

export function __testResetNativeCloseManaged(): void {
  nativeCloseManaged = false;
  nativeExitRetained = false;
  nativeEmptyRetained = false;
}

export function __testResetSessionDiscarded(): void {
  sessionDiscarded = false;
  windowDiscardedByLibrary = false;
  failedWindowCloseReason = null;
}

/// Forget the debounced save, the write in flight, the waiting save, the retry
/// and the report, for tests that share one store and leave a save armed or a
/// write held.
export function __testResetSessionWrites(): void {
  if (sessionTimer) clearTimeout(sessionTimer);
  sessionTimer = null;
  sessionWrite = null;
  discardAfterWrite = null;
  sessionSaveQueued = false;
  if (sessionRetryTimer) clearTimeout(sessionRetryTimer);
  sessionRetryTimer = null;
  sessionWriteFailures = 0;
  sessionSaveReport = null;
  sessionReadOwed = false;
  sessionPeerSaveUnread = false;
}

export const __testApplyTreeExpandedReloadSnapshot = applyTreeExpandedReloadSnapshot;

export const __testHealthInstanceWithRetry = healthInstanceWithRetry;

/// Fire any pending session save synchronously via `fetch({ keepalive:
/// true })` so the request survives the page unload. Without this,
/// quick "expand directory; Cmd-R" cycles lose the toggle: the 750 ms
/// debounce hasn't elapsed, the page reloads, the in-flight payload
/// is discarded. Registered on `pagehide` (which also fires on bfcache
/// suspends, unlike `beforeunload`). A save still unanswered when the page
/// goes rides on a request the browser cancels with the page, so the flush
/// sends again unless `savedSessionSnapshot` already holds this snapshot; the
/// same blob can then reach the server twice. The page also marks its tab, so
/// its next load there restores its own hash, unless it has heard of a peer's
/// save it has not taken in.
export function flushSessionSaveOnExit(): void {
  // A discarded window must leave neither a blob nor a reload snapshot.
  if (isSessionDiscarded()) return;
  if (!sessionPeerSaveUnread) markOwnReload();
  if (!bootstrapHydrated) return;
  if (sessionTimer) {
    clearTimeout(sessionTimer);
    sessionTimer = null;
  }
  const payload = serializeSession();
  // Persist the all-terminal reattach snapshot on exit too: a Cmd+R reload
  // reads it back; a real window close clears sessionStorage (no phantom).
  syncLayoutReloadSnapshot(payload);
  const next = payload ? JSON.stringify(payload) : "";
  if (!payload && lastSessionSnapshot === null && !sessionLoadFoundBlob) {
    seedSessionSnapshot("");
    return;
  }
  if (next === savedSessionSnapshot) return;
  lastSessionSnapshot = next;
  const url = withTokenQuery(sessionPath());
  try {
    if (payload === null) {
      // A no-blob load with no sent or applied layout is silent above: a
      // DELETE could erase a co-viewer's new blob. An emptied saved window
      // deletes on exit; keepalive outlives the unload. A gateway window
      // skips this while another window leads.
      if (!followerSuppressesSessionDelete()) {
        chanFetch(url, { method: "DELETE", keepalive: true }).catch(() => {});
      }
    } else {
      chanFetch(url, {
        method: "PUT",
        headers: { "content-type": "application/json" },
        body: next,
        keepalive: true,
      }).then(async (response) => {
        // pagehide may retain this page in the back-forward cache. Its final
        // PUT can therefore retire the same still-live page as an ordinary save.
        if (response.status === 410) discardForSessionPutError(await readApiError(response));
      }).catch(() => {});
    }
  } catch {
    /* page is going away; nothing useful we can do */
  }
}

/// Register the pagehide flush once. Idempotent so HMR re-evaluations
/// don't stack listeners.
let pagehideHooked = false;
export function installSessionFlushHook(): void {
  if (pagehideHooked || typeof window === "undefined") return;
  pagehideHooked = true;
  window.addEventListener("pagehide", flushSessionSaveOnExit);
  // A page restored from the back-forward cache runs no boot to consume the
  // mark its pagehide left, so the restore consumes it: a live page holds none.
  window.addEventListener("pageshow", (event) => {
    if (event.persisted) readAndConsumeOwnReload();
  });
}

export function teardown(): void {
  stopWorkspaceRefresh();
  cancelPaneWidthPersist();
  cancelPageWidthPersist();
  invalidateWatchRelists();
  cancelGraphRefresh();
  treeListingsOut.clear();
  treeListed.clear();
  treeDrops.clear();
  unwatch?.();
  unwatch = null;
  rootReconcileGeneration += 1;
  if (rootRetryTimer !== null) clearTimeout(rootRetryTimer);
  rootRetryTimer = null;
  rootRetryWake?.();
  rootRetryWake = null;
  rootReconciliation = null;
  rootReconcileRerun = false;
  stopIndexStatusPoller();
}

// ---- search-index status poller -----------------------------------------

/// Latest snapshot of the indexer state. `null` until the first
/// poll completes (or if the endpoint is unreachable).
export const indexStatus = $state<{ value: IndexStatus | null }>({
  value: null,
});

/// Wire shape of a chan-workspace `ProgressEvent`, mirrored from
/// chan-workspace's `progress::ProgressEvent`. Pinned here because the
/// frontend doesn't import a generated type; the chan-server WS
/// bus.rs renders the same shape and we read it verbatim.
type ProgressFrame = {
  stage:
    | "GraphRebuild"
    | "IndexFile"
    | "EmbedBatch"
    | "RenameRewrite"
    | "Import"
    | "Reset"
    | "ModelLoad"
    | "Heartbeat";
  current: number;
  total: number;
  label: string | null;
};

/// Apply a single progress event to the live indexer status pill.
/// Two stages workspace the Building animation:
///   - GraphRebuild: per-file walk during the graph pass.
///   - IndexFile: per-file step of the BM25 + dense build.
/// Other stages (EmbedBatch, Reset, ModelLoad, Heartbeat, Import,
/// RenameRewrite) don't override the indexer status today - they
/// live in their own surfaces (import wizard, etc.). The poller
/// continues to run; on the next idle tick it resets the pill to
/// the Idle counts.
function applyProgressEvent(ev: ProgressFrame | null): void {
  if (!ev) return;
  if (ev.stage === "GraphRebuild" || ev.stage === "IndexFile") {
    indexStatus.value = {
      state: "building",
      current: ev.current,
      total: ev.total,
      file: ev.label ?? "",
    };
  }
}

/// Long-running import progress surfaced in the bottom-left status
/// bar. Set by import wizards (currently just `ImportContactsModal`)
/// while a blocking request is in flight; cleared on completion.
/// Detail (counts, errors) stays in the modal's "done" step; the
/// bar's job is to be the always-visible ambient signal that
/// something is happening, even after the user has dismissed the
/// modal or moved to another overlay.
///
/// Same pattern is intended to host other long-running surfaces
/// once they want a global "in-flight" pill.
export const importStatus = $state<{ value: { label: string } | null }>({
  value: null,
});

/// Window-level contacts import wizard state. File Browser menus and the
/// command launcher both open the same modal with a chosen default
/// directory; the wizard owns the import flow once visible.
export const importContactsPanel = $state<{
  open: boolean;
  defaultDir: string;
}>({
  open: false,
  defaultDir: "Contacts",
});

export function openImportContacts(defaultDir = "Contacts"): void {
  importContactsPanel.defaultDir = defaultDir;
  importContactsPanel.open = true;
}

export function closeImportContacts(): void {
  importContactsPanel.open = false;
}

// Search can be closed when the window reloads, so its Details choice also
// lives outside the overlay's presence-only URL key.
function searchDetailsKey(): string {
  return `chan.search-details:${sessionWindowId()}:${window.location.pathname}`;
}

function loadSearchDetailsVisibility(): boolean {
  try {
    return sessionStorage.getItem(searchDetailsKey()) !== "0";
  } catch {
    return true;
  }
}

function saveSearchDetailsVisibility(): void {
  try {
    sessionStorage.setItem(searchDetailsKey(), searchPanel.inspectorOpen ? "1" : "0");
  } catch {
    // An open Search overlay still restores its Details choice from the URL.
  }
}

/// Open/closed state of the content-search command palette
/// (`SearchPanel.svelte`). Toggled by Cmd/Ctrl+K and by the
/// search button in the toolbar.
export const searchPanel = $state<{
  open: boolean;
  inspectorOpen: boolean;
  /// Live query bound to the SearchPanel input. Lifted out of the
  /// component so it round-trips through the URL hash: copy-paste of
  /// a chan URL with `search=foo` lands on the same query.
  query: string;
}>({
  open: false,
  inspectorOpen: loadSearchDetailsVisibility(),
  query: "",
});

// ---- command launcher overlay ------------------------------------------
//
// The inline browser launcher keeps one per-tab draft in sessionStorage. The
// accessors preserve the long-standing `.open` / `.query` API used by the
// overlay stack while the shared deck receives the complete serializable draft.
// A reload recreates this module and restores visibility, query, scope, path,
// selection, and recoverable operation state, so a launcher that was open
// comes back as it stood. Opening it from closed starts over at the root and
// keeps only the query. Closing the browser tab drops the draft.
const LAUNCHER_DRAFT_KEY = SESSION_DECK_DRAFT_KEY;
export const launcherDraft = $state<DeckDraft>(
  loadSessionDeckDraft(LAUNCHER_DRAFT_KEY),
);

export const launcherPanel: { open: boolean; query: string } = {
  get open(): boolean {
    return launcherDraft.visible;
  },
  set open(value: boolean) {
    launcherDraft.visible = value;
    persistLauncherDraft();
  },
  get query(): string {
    return launcherDraft.query;
  },
  set query(value: string) {
    launcherDraft.query = value;
    persistLauncherDraft();
  },
};

export function persistLauncherDraft(): void {
  saveSessionDeckDraft(LAUNCHER_DRAFT_KEY, launcherDraft);
}

export function clearLauncherDraft(): void {
  const visible = launcherDraft.visible;
  Object.assign(launcherDraft, createDeckDraft());
  launcherDraft.visible = visible;
  persistLauncherDraft();
}

/// Open this window's launcher. From closed it starts at the root with no
/// scope, the first row selected and the last query kept, so the chord never
/// lands in the branch or scope of an earlier visit. With `path` it opens
/// inside that branch instead, on an empty query, whether or not it was
/// already open. Idempotent when already open with no `path`.
export function openCommandLauncher(path: readonly string[] = []): void {
  if (!launcherDraft.visible || path.length > 0) {
    launcherDraft.path = [...path];
    launcherDraft.selectedId = null;
    launcherDraft.operation = null;
  }
  if (!launcherDraft.visible) {
    launcherDraft.scope = null;
    launcherDraft.contextChanged = false;
  }
  if (path.length > 0) launcherDraft.query = "";
  launcherPanel.open = true;
}

/// Close the launcher. Same effect as `closeOverlay("launcher")`, so a
/// direct close and the Escape/stack route agree.
export function closeCommandLauncher(): void {
  launcherPanel.open = false;
  syncOverlayStack();
}

/// Toggle the launcher. Bound to `app.launcher.toggle`; a second
/// press closes it, matching the search chord's toggle feel.
export function toggleCommandLauncher(): void {
  if (launcherPanel.open) closeCommandLauncher();
  else openCommandLauncher();
}

/// Open the command launcher from a context menu's Commands row, through
/// the window's command bus as its chord does. The launcher hands focus
/// back, when it closes, to the element that held focus as it opened, and
/// the row holding focus now goes away with its menu. So `refocus` first
/// puts focus back on what the menu was opened over, and focus still left
/// in the menu is let go, so the launcher records that surface, or the page
/// itself when the surface takes no focus, and never the row.
export function openCommandLauncherFromMenu(row: Element, refocus?: () => void): void {
  const menu = row.closest('[role="menu"]') ?? row;
  refocus?.();
  const held = document.activeElement;
  if (held instanceof HTMLElement && menu.contains(held)) held.blur();
  window.dispatchEvent(new CustomEvent("chan:command", { detail: { name: "app.launcher.toggle" } }));
}

// ---- settings overlay --------------------------------------------------
//
// The configuration surface: a web form over the split-store
// PreferencesView, launcher-reachable through `app.settings.open`. Its
// `.open` flag is the single source of truth for "is it on screen", so
// the shared overlay stack tracks it exactly like the launcher and
// search palettes. The form re-reads on the `config_changed` WS event,
// so a change in one window reflects in every other.
export const settingsPanel = $state<{
  open: boolean;
  /// Where an open should land: a rail section id and, inside it, a field id
  /// from the settings index. The overlay shows it and clears it.
  target: SettingsTarget | null;
}>({
  open: false,
  target: null,
});

export type SettingsTarget = { section: string; field?: string };

/// Open the settings surface, on `target` when one is given. Idempotent when
/// already open; a target then moves the open overlay to it.
export function openSettings(target?: SettingsTarget): void {
  if (target) settingsPanel.target = target;
  settingsPanel.open = true;
}

/// Close the settings surface. Same effect as `closeOverlay("settings")`,
/// so a direct close and the Escape/stack route agree.
export function closeSettings(): void {
  settingsPanel.open = false;
}

// ---- graph overlay -----------------------------------------------------
//
// Open + scope picker state, plus a `depth` knob for how far the
// file/group scopes expand into their neighbors in the link graph.

/// Incremented by watcher events while a graph tab is open. A shown
/// GraphPanel takes it as the cue to fetch its filesystem spine again,
/// debounced locally, and a hidden one to do so when next shown. The
/// `/api/graph` fetch is not the panel's: the shared graph has its own
/// quiet window (`noteGraphChanged`, called beside every bump). `paths`
/// carries the workspace-relative path(s) the event touched; a graph tab
/// spans the workspace, so it reloads whatever they are. Empty `paths`
/// means the event named none.
export const graphReloadSignal = $state<{ nonce: number; paths: string[] }>({
  nonce: 0,
  paths: [],
});

function openGraphAtDestination(
  opts: OpenGraphOptions,
  destination?: ResolvedTabDestination,
  focus = true,
): void {
  if (destination) {
    openGraphInPane(destination.paneId, { ...opts, side: destination.side, focus });
  } else {
    openGraphInActivePane({ ...opts, focus });
  }
}

// Every opener below opens the graph: the whole workspace, rooted at its
// own node, with the node the caller is about selected. A directory
// comes with the path down to it opened, so its children show; a file, a
// tag, a mention, a contact or a language is revealed by its selection.

/** The graph with the directory at `path` selected and opened; the
 *  workspace's own node for the root. */
function directorySelection(path: string): OpenGraphOptions {
  return { depth: 1, pendingSelectId: path, expanded: openedForPath(path) };
}

/** The graph with the node `select` names selected: a file's path, or a
 *  tag's, mention's or language's node id. */
function nodeSelection(select: string): OpenGraphOptions {
  return { depth: 1, pendingSelectId: select };
}

/** Spawn a graph tab on the focused surface's context: the focused file
 *  or directory selected, the workspace's own node when there is none.
 *  Mirrors `paneModeOpenGraph` (which targets the Hybrid Nav draft); this
 *  variant spawns in the live layout for top-level chords
 *  (`Cmd+Shift+M`, `chan:command app.graph.toggle`). */
export function openGraphWithContext(ctx: SpawnContext): void {
  openGraphInActivePane(
    ctx.file ? nodeSelection(ctx.file) : directorySelection(ctx.dir ?? ""),
  );
  scheduleSessionSave();
}

/** Open the graph on the workspace's own node. */
export function openGraphForWorkspace(
  destination?: ResolvedTabDestination,
  focus = true,
): void {
  openGraphAtDestination(directorySelection(""), destination, focus);
  scheduleSessionSave();
}

/** Open the graph with the given node selected, so its connections show
 *  on the canvas and in the inspector at once. Used by the tag, mention
 *  and date chips outside the graph. */
export function openGraphAtNode(nodeId: string): void {
  openGraphInActivePane(nodeSelection(nodeId));
  scheduleSessionSave();
}

/** Open the graph with a file selected: its node, what it refers to and
 *  what refers to it, on the workspace's tree. */
export function openGraphForFile(
  path: string,
  destination?: ResolvedTabDestination,
  focus = true,
): void {
  openGraphAtDestination(nodeSelection(path), destination, focus);
  scheduleSessionSave();
}

/** "Graph from here" on a file. */
export function openFsGraphForFile(path: string): void {
  // A workspace's draft is outside the graph and has no node to select.
  if (isDraftClientPath(path)) return;
  openGraphInActivePane(nodeSelection(path));
  scheduleSessionSave();
}

/** Open the graph with a directory selected and opened. */
export function openGraphForDirectory(
  path: string,
  destination?: ResolvedTabDestination,
  focus = true,
): void {
  openGraphAtDestination(directorySelection(path), destination, focus);
  scheduleSessionSave();
}

/** "Graph from here" on a directory; the workspace's own node for "". */
export function openFsGraphForDirectory(path: string): void {
  openGraphInActivePane(directorySelection(path));
  scheduleSessionSave();
}

/** Open the graph with a tag selected: the notes that carry it show with
 *  their directories. Called from every "click a tag chip" surface:
 *  editor tag pills, FileInfoBody's tag list, search overlay tag hits,
 *  TagInfoBody's Open-in-Graph button. */
export function openGraphForTag(nodeId: string, _label: string): void {
  openGraphInActivePane(nodeSelection(nodeId));
  scheduleSessionSave();
}

/** Open the graph with a `@@mention` selected. Called from the surfaces
 *  that click a standalone `@@name`: the inspector's unresolved-mention
 *  pill, the editor mention click on a name with no contact file, and
 *  search mention hits. The `nodeId` is the `@@Name` graph node id. */
export function openGraphForMention(nodeId: string, _label: string): void {
  openGraphInActivePane(nodeSelection(nodeId));
  scheduleSessionSave();
}

/** Open the graph with a contact's file selected (a Contact-kind note or
 *  a workspace file referenced by a mention). */
export function openGraphForContact(relPath: string): void {
  openGraphInActivePane(nodeSelection(relPath));
  scheduleSessionSave();
}

/** Open the graph with a language selected: its files show with their
 *  directories. */
export function openGraphForLanguage(language: string): void {
  openGraphInActivePane(nodeSelection(`language:${language}`));
  scheduleSessionSave();
}

/** "Copy link to graph": open a graph tab from a
 *  `chan://graph?...` link (produced by the graph command). Returns true
 *  when the link parsed and a tab was opened so
 *  the editor's link-click handler can fall through to normal handling
 *  on a non-graph href. The serialized selection rides in as
 *  `pendingSelectId` so the re-opened graph lands on the same node. */
export function openGraphFromLink(
  link: string,
  destination?: ResolvedTabDestination,
  focus = true,
): boolean {
  const parsed = parseGraphLink(link);
  if (!parsed) return false;
  openGraphAtDestination({
    depth: parsed.depth,
    filters: parsed.filters,
    pendingSelectId: parsed.selectedNodeId,
    expanded: parsed.expanded,
  }, destination, focus);
  scheduleSessionSave();
  return true;
}

// ---- file browser reveal -----------------------------------------------

/// Reveal a path by OPENING a File Browser TAB: a tab in the active
/// pane, with the path selected and its ancestor chain expanded;
/// `enter` (a directory) also expands the directory ITSELF so the
/// browser opens AT it. The per-instance `tab.expanded` is what the new
/// tab renders; the `treeExpanded` singleton is also primed so a dock
/// instance landing on the same scope agrees.
///
/// Always opens a TAB. It never focuses/targets the docked File Browser,
/// because the docked pane is not a valid reveal target (a reveal from a
/// graph tab would produce no visible tab). Uses the same
/// `openBrowserInActivePane` primitive the File Browser's own "Open
/// in File Browser" uses.
export function revealPathInBrowser(
  path: string,
  opts: {
    enter?: boolean;
    inspectorOpen?: boolean;
    destination?: ResolvedTabDestination;
    focus?: boolean;
  } = {},
): BrowserTab {
  // A workspace's draft has no row to land on: the browser opens on the
  // workspace, with nothing selected and nothing expanded for it.
  if (isDraftClientPath(path)) path = "";
  const parts = path.split("/").filter(Boolean);
  // Directory (`enter`): expand itself + ancestors. File: ancestors only
  // (select the file inside its already-expanded parent).
  const upto = opts.enter ? parts.length : parts.length - 1;
  const expanded: string[] = [];
  let acc = "";
  for (let i = 0; i < upto; i++) {
    acc = acc ? `${acc}/${parts[i]}` : parts[i];
    if (acc) expanded.push(acc);
  }
  const isRoot = path === "";
  const browserOpts = {
    ...(isRoot ? {} : { select: path }),
    ...(opts.destination ? { side: opts.destination.side } : {}),
    focus: opts.focus,
  };
  const tab = opts.destination
    ? openBrowserInPane(opts.destination.paneId, browserOpts)
    : openBrowserInActivePane(browserOpts);
  tab.directory = opts.enter ? path : parentDir(path);
  tab.inspectorOpen = opts.inspectorOpen ?? true;
  tab.showWorkspace = isRoot;
  tab.expanded = expanded.length > 0 ? expanded : undefined;
  const instanceId = `fb-tab-${tab.id}`;
  const instance = fbActivateInstance(instanceId, opts.focus);
  fbSelectSingle(isRoot ? null : path, instance.selection);
  instance.selection.showWorkspace = isRoot;
  const map = treeExpanded.map;
  map[""] = true;
  for (const e of expanded) map[e] = true;
  persistTreeExpanded();
  scheduleSessionSave();
  return tab;
}

/// Derive the spawn anchor from the focused tab. The returned shape
/// (parent dir + optional
/// file) is what `paneModeOpenTerminal/Browser/Graph` consume so a
/// new terminal lands on the source doc's parent directory and a
/// new Graph tab can pre-select the source node.
///
/// Reads from `activeLayout()` so it sees the draft mid-Pane Mode,
/// not the committed layout - once the user moves focus to a
/// freshly-split empty pane inside the same transaction, that
/// empty pane has no context and the fallback (workspace root) kicks
/// in.
///
/// The browser branch consults the module-level `browserSelection`
/// (shared across browser tabs by design); the graph branch parses
/// `scopeId` since per-tab graph selection lives inside
/// `GraphPanel.svelte` and isn't exposed at the layout level.
export function resolveSpawnContext(): SpawnContext {
  const snapshot = activeLayout();
  const node = snapshot.nodes[snapshot.activePaneId];
  if (!node || node.kind !== "leaf") return { dir: "" };
  const tab = activeTabInPane(node);
  if (!tab) return { dir: "" };
  switch (tab.kind) {
    case "terminal":
      return { dir: tab.cwd?.trim() ?? "" };
    case "file":
      // A workspace's draft has no directory in the workspace to spawn
      // from, so it gives the same answer as a tab with no path.
      if (isDraftClientPath(tab.path)) return { dir: "" };
      return { dir: parentDir(tab.path), file: tab.path };
    case "browser":
      return resolveBrowserSpawnContext();
    case "graph":
      return resolveGraphSpawnContext(tab);
    case "dashboard":
      // Dashboard carries no path context; spawn from here lands at
      // workspace root.
      return { dir: "" };
    case "extension":
      // Extensions are external surfaces and carry no workspace path
      // context. Spawn from the workspace root.
      return { dir: "" };
  }
}

function resolveBrowserSpawnContext(): SpawnContext {
  const sel = browserSelection.path;
  if (!sel) return { dir: "" };
  // We need is_dir to know whether the selection is a file or
  // directory. The tree snapshot is authoritative; missing entries
  // (e.g. a stale selection pointing at a moved path) fall back to
  // treating it as a file so we still get a useful parent dir.
  const entry = tree.entries.find((e) => e.path === sel);
  if (entry?.is_dir) return { dir: sel };
  return { dir: parentDir(sel), file: sel };
}

function resolveGraphSpawnContext(tab: GraphTab): SpawnContext {
  // The graph is the whole workspace; what anchors a spawn from it is the
  // selected node: a directory, or a file with its directory. A tag, a
  // mention, a language and the workspace's own node have no path, so
  // they anchor at the workspace root.
  const id = tab.selectedNodeId ?? tab.pendingSelectId ?? "";
  if (id.startsWith("directory:")) return { dir: id.slice("directory:".length) };
  if (id === "" || id.startsWith("#") || id.startsWith("@@") || id.startsWith("language:")) {
    return { dir: "" };
  }
  // A selection still waiting on the graph names a directory by its bare
  // path, and its opener opened that directory; no opener opens a file.
  if (tab.expanded[id]) return { dir: id };
  return { dir: parentDir(id), file: id };
}

// ---- overlay z-order stack ----------------------------------------------
//
// Window-level overlays can stack: opening a second overlay while another
// is up puts the newcomer on top; Escape pops only the topmost.
//
// `overlayStack.ids` is the active z-order (last = top). App.svelte owns
// a single $effect that watches each overlay's `.open` flag and diffs
// against the stack: closed ids drop out, newly-opened ids get appended
// (so the most-recently-opened sits on top). OverlayShell renders with
// `z-index = 25000 + depth * 10` so paint order matches the stack.
//
// Escape lives in App.svelte and only closes `topOverlay()`. The
// per-shell click-on-scrim closes that shell directly; since only
// the topmost overlay is visually accessible, the scrim target is
// naturally the same as the stack top.

export type OverlayId = "search" | "launcher" | "settings";

export const overlayStack = $state<{ ids: OverlayId[] }>({ ids: [] });

/// Index of `id` in the stack, or -1 when closed. Components pass the
/// index through to OverlayShell's z-index so newer overlays paint
/// above older ones.
export function overlayDepth(id: OverlayId): number {
  return overlayStack.ids.indexOf(id);
}

/// The layer an open overlay paints at: a step over the overlays' base per
/// place in the stack, so a newer overlay paints over the one it was opened
/// from. The 10-step gap leaves an overlay's own sub-layers (popovers,
/// dropdowns) room above it without reaching the next overlay's.
export function overlayLayer(id: OverlayId): number {
  return 25000 + Math.max(0, overlayDepth(id)) * 10;
}

/// The layer the command deck paints at in this window. While it is the
/// top overlay and no dialog or window-wide survey is up, it holds the
/// keyboard and paints over the status bar (28000), the pane tree (28500)
/// and the menus (29000), under the window-wide survey (29900) and the
/// covers over the window (30000 and up). Under a dialog, the survey or an
/// overlay opened over it, it paints at its place in the overlays' stack,
/// so what holds the keyboard over it paints over it too.
export function commandDeckLayer(): number {
  return topOverlay() === "launcher" && !modalDialogOpen() ? 29800 : overlayLayer("launcher");
}

/// Id of the topmost open overlay, or `null` when nothing is up. Used
/// by the window-level Escape handler to close one overlay at a time.
export function topOverlay(): OverlayId | null {
  const n = overlayStack.ids.length;
  return n === 0 ? null : overlayStack.ids[n - 1];
}

/// True while a modal dialog is open: an app-root dialog (the prompt, path
/// prompt and confirm dialogs, the draft close and file conflict dialogs, the
/// Team Work setup, the workspace warnings, the contacts import and the
/// desktop's close prompt) or the window-wide survey. The window key handler,
/// the host-command bridge and the pane's reopen-closed-tab listener read it
/// and act on nothing under the dialog. The shared refocus guard also reads
/// it so terminals and the command launcher's focus return yield the keyboard.
/// An overlay does not block its own closing chord. The window-wide slot
/// counts whatever survey shows there, a terminal's
/// survey whose `tabName` no terminal here carries included, since it covers
/// the whole window until answered. A survey over one terminal does not
/// count: it covers only that terminal and leaves the rest of the window
/// usable.
export function modalDialogOpen(): boolean {
  return (
    surveyFor(null) !== null ||
    promptState.open ||
    pathPromptState.open ||
    confirmState.open ||
    draftCloseState.open ||
    teamDialogState.request !== null ||
    conflictDialog.open ||
    workspaceWarningsDialog.open ||
    importContactsPanel.open ||
    closeConfirmState.open
  );
}

/// Close one overlay by id. Mirrors the per-shell `close()` callbacks
/// and reconciles the stack before synchronous callers can observe it.
export function closeOverlay(id: OverlayId): void {
  switch (id) {
    case "search":
      searchPanel.open = false;
      break;
    case "launcher":
      launcherPanel.open = false;
      break;
    case "settings":
      settingsPanel.open = false;
      break;
  }
  syncOverlayStack();
}

/// Diff the overlay `.open` flags into `overlayStack.ids`:
/// remove ids whose overlay is closed, append ids that opened since
/// the last run. Append-only for newcomers means the most-recently
/// opened overlay always lands on top, which matches user intent
/// when they hit a chord to surface a new tool over the current one.
/// Called by close helpers at mutation time and from the App.svelte effect as
/// a backstop for direct `.open` writes.
export function syncOverlayStack(): void {
  const open = new Set<OverlayId>();
  if (searchPanel.open) open.add("search");
  if (launcherPanel.open) open.add("launcher");
  if (settingsPanel.open) open.add("settings");
  // Drop closed entries while preserving the existing relative
  // order of those that remain.
  const kept = overlayStack.ids.filter((id) => open.has(id));
  // Append any open id that wasn't already in the stack.
  for (const id of open) {
    if (!kept.includes(id)) kept.push(id);
  }
  // Mutate only when something changed; otherwise the assignment
  // would still trigger consumers of `overlayStack.ids` even for
  // no-op runs (the effect runs on every store mutation).
  if (
    kept.length !== overlayStack.ids.length ||
    kept.some((id, i) => id !== overlayStack.ids[i])
  ) {
    overlayStack.ids = kept;
  }
}

// ---- side-panel widths --------------------------------------------------
//
// Widths of the file editor inspector, graph details, and file
// browser panels. Per-machine global preferences (mirrored from
// the global config). The right comfortable width tracks screen
// real estate rather than content, so it stays out of session.json.
// Cross-window sync rides the `config_changed` WS event.

const PANE_WIDTH_MIN = 140;
const PANE_WIDTH_MAX = 600;
const DEFAULT_PANE_WIDTHS = {
  inspector: 220,
  graph: 260,
  browser: 240,
  search: 280,
  outline: 220,
};

export const paneWidths = $state<{
  inspector: number;
  graph: number;
  browser: number;
  search: number;
  outline: number;
}>({ ...DEFAULT_PANE_WIDTHS });

export const browserSidePanes = $state<{
  left: boolean;
  right: boolean;
}>({
  // No docked File Browser by default: a new workspace opens with
  // just the empty pane.
  // chan-server's `BrowserSidePanes::default()` matches this
  // shape, so a fresh preferences.toml lands here cleanly.
  left: false,
  right: false,
});

export interface BrowserSelectionState {
  path: string | null;
  paths: string[];
  anchor: string | null;
  showWorkspace: boolean;
}

const detachedBrowserSelection = $state<BrowserSelectionState>({
  path: null, paths: [], anchor: null, showWorkspace: false,
});
const browserFocus = $state<{ instanceId: string | null }>({ instanceId: null });

/// The recorded surface's selection, or null when no surface is recorded or remains.
export function fbActiveSelection(): BrowserSelectionState | null {
  const id = browserFocus.instanceId;
  return id ? fbTreeInstance(id)?.selection ?? null : null;
}

function activeBrowserSelection(): BrowserSelectionState {
  return fbActiveSelection() ?? detachedBrowserSelection;
}

/// Commands target the last focused Files surface; each surface renders its own selection.
export const browserSelection: BrowserSelectionState = {
  get path() { return activeBrowserSelection().path; },
  set path(value) { activeBrowserSelection().path = value; },
  get paths() { return activeBrowserSelection().paths; },
  set paths(value) { activeBrowserSelection().paths = value; },
  get anchor() { return activeBrowserSelection().anchor; },
  set anchor(value) { activeBrowserSelection().anchor = value; },
  get showWorkspace() { return activeBrowserSelection().showWorkspace; },
  set showWorkspace(value) { activeBrowserSelection().showWorkspace = value; },
};

export function fbActivateInstance(id: string, focus = true): FbTreeInstance {
  const instance = ensureFbTreeInstance(id);
  if (focus) browserFocus.instanceId = id;
  return instance;
}

export function fbActiveInstanceId(): string | null {
  return browserFocus.instanceId;
}

/// Set the selection to a single entry (a plain click / programmatic
/// reveal). Resets the multi-set and the range anchor to that entry so a
/// subsequent shift+click ranges from here. `null` clears the selection.
export function fbSelectSingle(path: string | null, selection: BrowserSelectionState = browserSelection): void {
  selection.path = path;
  selection.paths = path ? [path] : [];
  selection.anchor = path;
}

/// Toggle one entry in the multi-selection (cmd/ctrl+click). The toggled
/// entry becomes the active cursor + the new range anchor; removing the
/// active entry promotes the last remaining member (or null) to active.
export function fbToggle(path: string, selection: BrowserSelectionState = browserSelection): void {
  const set = selection.paths;
  const at = set.indexOf(path);
  if (at === -1) {
    selection.paths = [...set, path];
    selection.path = path;
    selection.anchor = path;
  } else {
    const next = set.filter((p) => p !== path);
    selection.paths = next;
    // Keep a coherent cursor: if we just deselected the active entry,
    // fall back to the last remaining member.
    if (selection.path === path) {
      selection.path = next.length ? next[next.length - 1] : null;
    }
    selection.anchor = selection.path;
  }
}

/// Select the inclusive range of `ordered` (the visible-row paths, in
/// display order) between the current anchor and `path` (shift+click /
/// shift+arrow). The anchor is preserved so successive shift gestures
/// pivot from the SAME origin (desktop range semantics); `path` becomes
/// the active cursor. Falls back to a single select if there is no anchor
/// or either endpoint is off the visible list.
export function fbSelectRange(path: string, ordered: string[], selection: BrowserSelectionState = browserSelection): void {
  const anchor = selection.anchor ?? selection.path;
  if (!anchor) {
    fbSelectSingle(path, selection);
    return;
  }
  const a = ordered.indexOf(anchor);
  const b = ordered.indexOf(path);
  if (a === -1 || b === -1) {
    fbSelectSingle(path, selection);
    return;
  }
  const lo = Math.min(a, b);
  const hi = Math.max(a, b);
  selection.paths = ordered.slice(lo, hi + 1);
  selection.path = path;
  // Anchor stays put: shift again pivots from the original origin.
  selection.anchor = anchor;
}

/// Replace the multi-selection with `paths` (rubber-band / select-all).
/// `active` becomes the cursor (defaults to the last entry); the anchor
/// is set to the first entry so a following shift gesture has an origin.
export function fbSelectSet(paths: string[], active?: string, selection: BrowserSelectionState = browserSelection): void {
  selection.paths = paths;
  selection.path = active ?? (paths.length ? paths[paths.length - 1] : null);
  selection.anchor = paths.length ? paths[0] : null;
}

/// Clear the whole selection (e.g. clicking empty tree space).
export function fbClearSelection(selection: BrowserSelectionState = browserSelection): void {
  selection.path = null;
  selection.paths = [];
  selection.anchor = null;
}

/// File Browser clipboard. Module-level (NOT per-instance) so a
/// copy/cut in one File Browser can be pasted into another - the spec
/// explicitly allows cross-instance paste on the same workspace. `mode`
/// distinguishes copy (duplicate) from cut (move on paste). `paths` is
/// the snapshot of the selection at copy/cut time, so a later selection
/// change does not retarget a pending paste. A cut's source rows render
/// dimmed (\"marked for move\") until the paste lands or the clipboard is
/// replaced.
export const fbClipboard = $state<{
  mode: "copy" | "cut" | null;
  paths: string[];
}>({ mode: null, paths: [] });

/// Capture the current multi-selection into the clipboard as a copy or
/// a cut. A no-op when nothing is selected.
export function fbClipboardSet(mode: "copy" | "cut", paths: string[]): void {
  if (paths.length === 0) return;
  fbClipboard.mode = mode;
  fbClipboard.paths = [...paths];
}

/// Clear the clipboard (after a successful cut+paste, or on Escape).
export function fbClipboardClear(): void {
  fbClipboard.mode = null;
  fbClipboard.paths = [];
}

/// Paste the clipboard into `destDir` (workspace-rooted POSIX, "" = root).
/// copy duplicates; cut moves (and clears the clipboard on success so a
/// second paste does not move-from-a-now-empty source). Routes through
/// `performTransferInto`, so a cut onto an occupied name is refused by name
/// the way a single move is, while a copy keeps the route's " copy" suffix.
/// Returns the destination paths the entries landed at.
export async function fbClipboardPaste(destDir: string): Promise<string[]> {
  const mode = fbClipboard.mode;
  const sources = [...fbClipboard.paths];
  if (!mode || sources.length === 0) return [];
  const op = mode === "cut" ? "move" : "copy";
  const landed = await performTransferInto(op, sources, destDir, "paste");
  // A cut is a one-shot move: clear so the source can't be re-moved. A refused
  // paste keeps the clipboard, so the user can retry into another directory.
  if (mode === "cut" && landed.length > 0) fbClipboardClear();
  return landed;
}

let widthsPersistTimer: ReturnType<typeof setTimeout> | null = null;
let finishPendingWidths: (() => void) | null = null;
const PANE_WIDTHS_DEBOUNCE_MS = 200;

function cancelPaneWidthPersist(): void {
  if (widthsPersistTimer !== null) clearTimeout(widthsPersistTimer);
  widthsPersistTimer = null;
  finishPendingWidths?.();
  finishPendingWidths = null;
}

/// Persist the current widths. Called by ResizeHandle's onChange on
/// every drag tick; debounced so a sweep across the screen lands as
/// one PATCH instead of dozens.
export function persistPaneWidths(): void {
  cancelPaneWidthPersist();
  finishPendingWidths = beginPreferenceWrite();
  widthsPersistTimer = setTimeout(() => {
    widthsPersistTimer = null;
    const snapshot = {
      inspector: clamp(paneWidths.inspector),
      graph: clamp(paneWidths.graph),
      browser: clamp(paneWidths.browser),
      search: clamp(paneWidths.search),
      outline: clamp(paneWidths.outline),
    };
    void updateGlobalConfigSerial((prefs) => {
      const cur = prefs.pane_widths;
      if (
        cur &&
        cur.inspector === snapshot.inspector &&
        cur.graph === snapshot.graph &&
        cur.browser === snapshot.browser &&
        cur.search === snapshot.search &&
        cur.outline === snapshot.outline
      ) {
        return null;
      }
      return { pane_widths: snapshot };
    });
    finishPendingWidths?.();
    finishPendingWidths = null;
  }, PANE_WIDTHS_DEBOUNCE_MS);
}

function clamp(n: number): number {
  if (!Number.isFinite(n)) return DEFAULT_PANE_WIDTHS.inspector;
  return Math.max(PANE_WIDTH_MIN, Math.min(PANE_WIDTH_MAX, Math.round(n)));
}

/// Persist the chosen date format so the next `@today` / `@date`
/// expansion uses it as the default. Called by the date popover's
/// format-change callback (commit path).
export function persistDateFormat(formatId: string): void {
  void updateGlobalConfigSerial((prefs) =>
    prefs.date_format === formatId ? null : { date_format: formatId },
  ).then(() => {
    // Mirror the accepted value into workspace.info so the next macro
    // expansion does not need a fresh /api/workspace round-trip.
    if (workspace.info) {
      workspace.info = {
        ...workspace.info,
        preferences: {
          ...workspace.info.preferences,
          date_format: formatId,
        },
      };
    }
  });
}

/// The dock whose close is running held the keyboard when the element
/// holding it is inside the dock or in its open menu, or when the keyboard
/// is at large (nothing holds it that can take focus, as canTakeFocus reads
/// it). The pulse that follows reaches only surfaces that ask the keyboard's
/// owner, so it moves nothing while Search, Settings, a dialog or a survey
/// holds the keyboard. Anything else holding it moves nothing either: the
/// open command deck hands the keyboard on as it closes, and the dock's
/// dispose empties the target until a file browser is focused.
function dockHeldKeyboard(side: "left" | "right"): boolean {
  if (typeof document === "undefined") return true;
  const holder = document.activeElement;
  if (holder === null || !canTakeFocus(holder)) return true;
  const root = document.querySelector(`.browser-side-pane.${side}`);
  if (root === null) return false;
  if (root.contains(holder)) return true;
  return root.querySelector('.hamburger-trigger[aria-expanded="true"]') !== null && holder.closest(".hamburger-menu") !== null;
}

export function setBrowserSidePane(side: "left" | "right", open: boolean): void {
  if (browserSidePanes[side] === open) return;
  // Closing the target-holding dock returns the keyboard to the focused
  // pane's active tab before the side pane unmounts, and only when the dock
  // held it. The chord, the launcher toggle and the dock menu row all run
  // through this setter. A close from the preference mirror (another
  // window, `chan config set`) bypasses the setter and hands nothing over;
  // the dock's dispose then empties the target. Direct writes of the flag
  // (prefs hydration, standalone bootstrap, tests) bypass it the same way.
  // The pulse hands the keyboard to the focused pane's active tab: it
  // becomes the target only through the existing focus path, when its
  // surface asks for the keyboard and its focus effect activates it (a Files
  // tab; terminal and editor surfaces answer without taking the target), and
  // a background pane never takes the keyboard. The target follows it.
  if (!open && browserFocus.instanceId === `fb-dock-${side}` && dockHeldKeyboard(side)) bumpTabFocusPulse();
  browserSidePanes[side] = open;
  persistBrowserSidePanes();
}

export function toggleBrowserSidePane(side: "left" | "right"): void {
  setBrowserSidePane(side, !browserSidePanes[side]);
}

function persistBrowserSidePanes(): void {
  const snapshot = {
    left: browserSidePanes.left,
    right: browserSidePanes.right,
  };
  void updateGlobalConfigSerial((prefs) => {
    const cur = prefs.browser_side_panes;
    if (cur && cur.left === snapshot.left && cur.right === snapshot.right) {
      return null;
    }
    return { browser_side_panes: snapshot };
  });
}

/// Expanded-directory map for the file browser tree. Lifted out of
/// `FileTree.svelte` so the state survives tab switches (the
/// component unmounts every time the active tab changes). Shared
/// across all browser tabs in the window; per-window because two
/// windows on the same workspace may be navigating different directories.
///
/// Lives inside the per-window `session.json` payload (round-tripped
/// through `serializeLayout` / `restoreLayout`) so it survives
/// chan-app close + reopen without bloating the user's workspace
/// directory.
export const treeExpanded = $state<{ map: Record<string, boolean> }>({
  map: { "": true },
});

// ---------------------------------------------------------------------------
// Per-File-Browser-instance tree metadata.
//
// Expanding/collapsing in one instance must not affect others. The
// `treeExpanded` singleton above is window-shared; two simultaneously-visible
// File Browser instances (a dock pane plus another pane) fight over it. This
// registry is the keyed structure those instances own. Each File Browser
// instance gets its own `FbTreeInstance` keyed by a stable id; the instance
// owns its expand/collapse map, selection, scroll, and the set of directory
// scopes it has subscribed to over `/ws`. The `treeExpanded` singleton
// stays as a session-persistence mirror.
//
// Subscription refcounting: each instance records the dirs IT subscribed to
// in `subscribedDirs`. The client-side cross-instance refcount (so the second
// instance to expand a dir reuses the subscription and the last to collapse
// it unsubscribes) is derived from the union of all instances'
// `subscribedDirs`; the server keeps its own authoritative per-socket
// refcount in the `ScopeRegistry`. See `fbDirSubscriberCount`.

/// Per-instance File Browser / Graph tree metadata. Owned by exactly one
/// instance id; never shared. The workspace root (`""`) is always conceptually
/// expanded, so `expanded[""]` is kept true.
export interface FbTreeInstance {
  selection: BrowserSelectionState;
  /// Workspace-relative dir path -> expanded. `""` (root) stays true.
  expanded: Record<string, boolean>;
  /// The instance's current selection (workspace-relative path) or null.
  selected: string | null;
  /// Whether the synthetic "workspace" row is selected (vs a real entry).
  showWorkspace: boolean;
  /// Last known scroll offset of the instance's tree viewport, in px.
  scrollTop: number;
  /// Directory scopes this instance has an active `/ws` subscription on.
  /// Used to derive the cross-instance refcount and to unsubscribe on
  /// dispose. Always contains `""` (the implicit root scope) once the
  /// instance is registered.
  subscribedDirs: Record<string, boolean>;
}

/// Registry of live File Browser / Graph tree instances, keyed by a stable
/// per-instance id (a pane id, tab id, or graph-panel id chosen by the
/// caller). `$state` so component effects react to instance create/dispose
/// and to per-instance metadata changes.
export const fbTreeInstances = $state<{ byId: Record<string, FbTreeInstance> }>({
  byId: {},
});

/// Get-or-create the metadata for a File Browser / Graph instance. Idempotent:
/// returns the existing record if the id is already registered, so a
/// component effect can call it on every (re)mount without clobbering state.
export function ensureFbTreeInstance(id: string): FbTreeInstance {
  const existing = fbTreeInstances.byId[id];
  if (existing) return existing;
  const created: FbTreeInstance = {
    selection: { path: null, paths: [], anchor: null, showWorkspace: false },
    expanded: { "": true },
    selected: null,
    showWorkspace: false,
    scrollTop: 0,
    subscribedDirs: { "": true },
  };
  fbTreeInstances.byId = { ...fbTreeInstances.byId, [id]: created };
  // Return the registry's proxied record, not the raw literal: `$state`
  // deep-proxies on assignment, so callers must mutate the proxy in the
  // map for reactivity (and for `fbDirSubscriberCount`) to see it.
  return fbTreeInstances.byId[id];
}

/// Read an instance's metadata without creating it. Null when the id is not
/// registered (e.g. before mount or after dispose).
export function fbTreeInstance(id: string): FbTreeInstance | null {
  return fbTreeInstances.byId[id] ?? null;
}

/// Dispose an instance: drop its record from the registry. Callers should
/// unsubscribe the instance's `subscribedDirs` from the watcher socket
/// BEFORE calling this (the File Browser does); this only forgets the
/// client-side metadata so a closed pane / collapsed graph stops counting
/// toward the cross-instance refcount.
export function disposeFbTreeInstance(id: string): void {
  if (!(id in fbTreeInstances.byId)) return;
  if (browserFocus.instanceId === id) browserFocus.instanceId = null;
  const { [id]: _gone, ...rest } = fbTreeInstances.byId;
  fbTreeInstances.byId = rest;
}

/// How many live instances currently subscribe to `dir`. This is the
/// client-side cross-instance refcount: the first instance to reach 1
/// triggers a `sub` frame, and the transition back to 0 triggers `unsub`
/// (the File Browser owns those transitions). The server keeps its own per-socket
/// refcount, so this is purely a client-side dedupe of redundant frames.
export function fbDirSubscriberCount(dir: string): number {
  let n = 0;
  for (const inst of Object.values(fbTreeInstances.byId)) {
    if (inst.subscribedDirs[dir]) n += 1;
  }
  return n;
}

export function restoreTreeExpandedMap(next: Record<string, boolean>): void {
  for (const k of Object.keys(treeExpanded.map)) {
    delete treeExpanded.map[k];
  }
  treeExpanded.map[""] = true;
  for (const [k, v] of Object.entries(next)) {
    if (v) treeExpanded.map[k] = true;
  }
  treeExpanded.map[""] = true;
}

type TreeExpandedReloadSnapshot = {
  map: Record<string, boolean>;
};

const TREE_EXPANDED_RELOAD_KEY = "chan.fileBrowser.treeExpanded";

function treeExpandedReloadKey(): string {
  const workspaceKey = workspace.info?.root ?? window.location.pathname;
  return `${TREE_EXPANDED_RELOAD_KEY}:${sessionWindowId()}:${workspaceKey}`;
}

function treeExpandedPayload(): Record<string, boolean> {
  const map: Record<string, boolean> = {};
  for (const [k, v] of Object.entries(treeExpanded.map)) {
    if (v) map[k] = true;
  }
  map[""] = true;
  return map;
}

function writeTreeExpandedReloadSnapshot(): void {
  if (typeof window === "undefined") return;
  const payload: TreeExpandedReloadSnapshot = { map: treeExpandedPayload() };
  try {
    window.sessionStorage.setItem(treeExpandedReloadKey(), JSON.stringify(payload));
  } catch {
    // Server-side session persistence remains the canonical path.
  }
}

function applyTreeExpandedReloadSnapshot(): boolean {
  if (typeof window === "undefined") return false;
  let raw: string | null = null;
  try {
    raw = window.sessionStorage.getItem(treeExpandedReloadKey());
  } catch {
    return false;
  }
  if (!raw) return false;
  try {
    const parsed = JSON.parse(raw) as Partial<TreeExpandedReloadSnapshot>;
    if (!parsed.map || typeof parsed.map !== "object") return false;
    restoreTreeExpandedMap(parsed.map);
    markTreeExpansionRestored();
    return true;
  } catch {
    return false;
  }
}

// ---- all-terminal reload reattach snapshot --------------------------------
//
// An all-terminal window (its only tabs are terminals -- e.g. a terminal plus
// the file-browser dock, which is not a layout tab) is NOT a durable saved
// window: `serializeSession()` returns null so no on-disk session blob is
// written (that is what stops it lingering as a `cs window list` phantom after
// close). But Cmd+R must still RE-ATTACH the surviving server-side
// PTYs, and the reload tsid graft (tabs.svelte.ts) sources tsids from the
// server session blob -- which such a window does not have. So we mirror the live layout
// (WITH tsids, plus the rich-prompt pp/rpv) into sessionStorage, which
// survives a reload but is cleared when the window/tab closes. Same channel as
// the treeExpanded reload snapshot above: reload reattaches, a real close
// leaves nothing behind (no phantom, no durable blob).
const LAYOUT_RELOAD_KEY = "chan.layout.reload";

/// Canonical per-window key. `workspace.info.root` arrives after the async
/// workspace read, so it cannot scope the first save and bootstrap read.
/// `sessionWindowId()` is stable from first paint and scopes both to this
/// window, allowing a terminal-only reload to reattach its existing PTY.
function layoutReloadKey(): string {
  return `${LAYOUT_RELOAD_KEY}:${sessionWindowId()}`;
}

function writeLayoutReloadSnapshot(layout: ReturnType<typeof serializeLayout>): void {
  if (typeof window === "undefined") return;
  try {
    if (layout) {
      window.sessionStorage.setItem(layoutReloadKey(), JSON.stringify(layout));
    } else {
      window.sessionStorage.removeItem(layoutReloadKey());
    }
  } catch {
    // sessionStorage unavailable: an all-terminal window degrades to a fresh
    // PTY on reload (durable windows are unaffected -- they use the on-disk blob).
  }
}

function readLayoutReloadSnapshot(): ReturnType<typeof serializeLayout> {
  if (typeof window === "undefined") return null;
  let raw: string | null = null;
  try {
    raw = window.sessionStorage.getItem(layoutReloadKey());
  } catch {
    return null;
  }
  if (!raw) return null;
  try {
    return JSON.parse(raw) as ReturnType<typeof serializeLayout>;
  } catch {
    return null;
  }
}

/// Keep the all-terminal reattach snapshot in sync with each session save.
/// Called from both save paths BEFORE their on-disk dedup so a tsid change
/// updates the snapshot even when the on-disk payload is unchanged.
///
/// The on-disk blob is the durable cross-load source (close→reopen, reconnect,
/// and a Cmd+R once it has been written), but its `keepalive` PUT can race a
/// fast reload's GET, so a reattachable-terminal layout is ALSO mirrored (with
/// tsids) into sessionStorage -- the same-tab reload reads that synchronously
/// and can never lose the surviving PTYs:
///   - layout WITH a reattachable tsid (terminal-only OR terminal+durable):
///     persist the snapshot, even when the blob is also PUT;
///   - durable window with NO terminal (payload non-null): the on-disk blob is
///     the sole source → clear;
///   - truly empty window (no layout): nothing to reattach → clear;
///   - all-terminal layout with NO reattachable tsid (an early save before the
///     terminal's session frame, or a session that ended): leave any prior good
///     snapshot intact -- never persist a tsid-less terminal (restoring it would
///     spawn a stray fresh PTY).
function syncLayoutReloadSnapshot(payload: SessionPayload | null): void {
  const layout = serializeLayout({ terminalSessions: true });
  if (layout && layoutHasReattachableTerminal(layout)) {
    writeLayoutReloadSnapshot(layout);
    return;
  }
  if (payload || !layout) {
    writeLayoutReloadSnapshot(null);
  }
}

export const __testReadLayoutReloadSnapshot = readLayoutReloadSnapshot;

// ---- the page's own reload --------------------------------------------------
//
// A page marks its tab at pagehide, in sessionStorage, so the next load of this
// window in the same tab knows the URL hash as its own: a reload, or a return
// through the tab's history. A copied URL opens in a tab without the mark.
const OWN_RELOAD_KEY = "chan.layout.ownReload";

function ownReloadKey(): string {
  return `${OWN_RELOAD_KEY}:${sessionWindowId()}`;
}

function markOwnReload(): void {
  try {
    window.sessionStorage.setItem(ownReloadKey(), "1");
  } catch {
    // Unavailable storage: the next load counts as a copied URL.
  }
}

function readAndConsumeOwnReload(): boolean {
  try {
    const own = window.sessionStorage.getItem(ownReloadKey()) !== null;
    window.sessionStorage.removeItem(ownReloadKey());
    return own;
  } catch {
    return false;
  }
}

/// This window's live terminal sessions by name, which a restore grafts onto a
/// terminal no saved layout gives an id. A failed read is an empty roster.
async function readWindowRoster(): Promise<{ id: string; name: string }[]> {
  try {
    const windowId = sessionWindowId();
    return (await api.terminalRoster()).flatMap((entry) =>
      entry.window_id === windowId && entry.tab_name ? [{ id: entry.id, name: entry.tab_name }] : [],
    );
  } catch {
    return [];
  }
}

/// Record the layout a boot restored from the server's blob as held by the
/// server, so the page writes nothing until it changes something and its first
/// read takes a newer peer layout instead of saving the older one over it. A
/// restore that leaves nothing to save records nothing, so an emptied blob is
/// still deleted.
function seedRestoredSession(): void {
  const payload = serializeSession();
  if (payload) seedSessionSnapshot(JSON.stringify(payload));
}

/// Trigger a session save so the change reaches disk. Pane / tab
/// edits already call `scheduleSessionSave`; this thin wrapper keeps
/// the call site at the toggle point semantically clear.
export function persistTreeExpanded(): void {
  writeTreeExpandedReloadSnapshot();
  scheduleSessionSave();
}

// ---- per-instance reload persistence ----------------------------------------
//
// FileTree.svelte renders off the per-instance `expanded` map, so the
// global reload snapshot above does not feed it. Each surface gets its
// own sessionStorage snapshot keyed by workspace + instance id so a full
// browser reload restores that surface's expansion. The TAB variant's
// authoritative store is the layout tab's `expanded` field (round-tripped
// through the hash + session.json and re-seeded by FileBrowserSurface on
// mount); the dock variants have no layout home, so this
// snapshot is what survives their reload.

const FB_INSTANCE_RELOAD_KEY = "chan.fileBrowser.instanceExpanded";

function fbInstanceReloadKey(id: string): string {
  const workspaceKey = workspace.info?.root ?? window.location.pathname;
  return `${FB_INSTANCE_RELOAD_KEY}:${sessionWindowId()}:${workspaceKey}:${id}`;
}

function fbInstanceExpandedPayload(id: string): Record<string, boolean> {
  const inst = fbTreeInstance(id);
  const map: Record<string, boolean> = { "": true };
  if (inst) {
    for (const [k, v] of Object.entries(inst.expanded)) {
      if (v) map[k] = true;
    }
  }
  return map;
}

/// Persist one File Browser surface's expansion: write its reload
/// snapshot and schedule a session save. Called from FileTree on every
/// toggle. The tab variant additionally mirrors the map into its layout
/// tab via FileBrowserSurface's effects.
export function persistFbTreeInstanceExpansion(id: string): void {
  if (typeof window !== "undefined") {
    try {
      window.sessionStorage.setItem(
        fbInstanceReloadKey(id),
        JSON.stringify({ map: fbInstanceExpandedPayload(id) }),
      );
    } catch {
      // Best-effort only; the tab variant still restores from its layout.
    }
  }
  scheduleSessionSave();
}

/// Seed an instance's expansion from its reload snapshot if one exists.
/// Returns true when a snapshot was applied. The dock / overlay surfaces
/// call this on mount; the tab variant seeds from `tab.expanded` instead
/// (that path is authoritative and survives app restart, not just reload).
export function seedFbTreeInstanceFromReloadSnapshot(id: string): boolean {
  if (typeof window === "undefined") return false;
  let raw: string | null = null;
  try {
    raw = window.sessionStorage.getItem(fbInstanceReloadKey(id));
  } catch {
    return false;
  }
  if (!raw) return false;
  try {
    const parsed = JSON.parse(raw) as { map?: Record<string, boolean> };
    if (!parsed.map || typeof parsed.map !== "object") return false;
    const inst = ensureFbTreeInstance(id);
    for (const k of Object.keys(inst.expanded)) {
      if (k !== "") delete inst.expanded[k];
    }
    inst.expanded[""] = true;
    for (const [k, v] of Object.entries(parsed.map)) {
      if (v) inst.expanded[k] = true;
    }
    inst.expanded[""] = true;
    return true;
  } catch {
    return false;
  }
}

/// True once we've established the initial tree-expansion state for
/// this session (either from session.json or from the fresh-session
/// auto-expand seed). Skips the auto-expand on subsequent
/// `refreshTree` calls so a user who collapsed everything doesn't
/// have it re-expanded behind their back on the next watcher tick.
let treeExpansionSeeded = false;

/// Mark the expansion state as "owned" by the user (or the
/// session-restore path). Called by restoreSession when a
/// treeExpanded payload is present so the auto-seed doesn't
/// override it.
export function markTreeExpansionRestored(): void {
  treeExpansionSeeded = true;
}

/// First-paint default: keep only the workspace root expanded. A restored
/// session still wins through `markTreeExpansionRestored`; fresh
/// browser opens should not explode the whole tree.
function seedTreeExpansionIfFresh(): void {
  if (treeExpansionSeeded) return;
  treeExpansionSeeded = true;
  treeExpanded.map[""] = true;
}

/// Reveal a path in the file browser tree: expand every ancestor
/// directory so the row is visible, then set the browser selection to
/// it. FileTree's selection-change effect scrolls the row into
/// view. Called after a successful create / move so the user lands
/// next to whatever they just produced instead of having to hunt
/// for it. Walks the path segment-by-segment rather than the
/// entries list because the new entry may not be in the snapshot
/// yet (the tree refresh may still be in flight).
export function revealAndSelect(path: string, selection: BrowserSelectionState = activeBrowserSelection()): void {
  path = path.replace(/\/+$/, "");
  // A workspace's draft has no row to reveal, and its marked directory
  // must not enter the expansion map, which is persisted.
  if (isDraftClientPath(path)) return;
  const parts = path.split("/");
  let acc = "";
  for (let i = 0; i < parts.length - 1; i++) {
    acc = acc ? `${acc}/${parts[i]}` : parts[i];
    treeExpanded.map[acc] = true;
  }
  treeExpanded.map[""] = true;
  // FileTree renders off per-instance maps, so a reveal must reach
  // every live surface (the dock + the active tab) rather than only the
  // global singleton; the entry should appear wherever the user is
  // looking. Expand ancestors only (not the file itself).
  expandAncestorsInAllInstances(path);
  // Programmatic reveal is a single-select: reset the multi-set + anchor
  // so a later shift+click ranges from the revealed entry.
  fbSelectSingle(path, selection);
  selection.showWorkspace = false;
  // The expansion change counts as a user action - persist it so
  // the next launch keeps the new entry in view.
  persistTreeExpanded();
}

// ---- per-instance expansion helpers ------------------------------------------
//
// FileTree.svelte renders + toggles off the per-instance `expanded` map in
// `fbTreeInstances` so two visible File Browser surfaces (a dock side + a
// tab, or two split panes) keep independent expand/collapse state. These
// target one instance's map. The FB header menu calls them with the
// surface's own instance id.

/// Expand every directory in the current tree for one instance.
export function expandAllFoldersForInstance(id: string): void {
  const inst = ensureFbTreeInstance(id);
  inst.expanded[""] = true;
  for (const e of tree.entries) {
    if (e.is_dir) inst.expanded[e.path] = true;
  }
}

/// Collapse every directory for one instance (root stays expanded so
/// the pre-order walk in FileTree stays consistent).
export function collapseAllFoldersForInstance(id: string): void {
  const inst = ensureFbTreeInstance(id);
  for (const k of Object.keys(inst.expanded)) {
    if (k !== "") delete inst.expanded[k];
  }
  inst.expanded[""] = true;
}

/// Expand the ancestor chain of `path` across EVERY live File Browser
/// instance. Programmatic reveals (after create / move / upload) must
/// surface the new entry in whatever surface is on screen; unlike a user
/// toggle, a reveal is not scoped to one instance. Always keeps each
/// instance's root expanded.
function expandAncestorsInAllInstances(path: string): void {
  const parts = path.split("/");
  const upto = parts.length - 1;
  for (const inst of Object.values(fbTreeInstances.byId)) {
    inst.expanded[""] = true;
    let acc = "";
    for (let i = 0; i < upto; i++) {
      acc = acc ? `${acc}/${parts[i]}` : parts[i];
      if (acc) inst.expanded[acc] = true;
    }
  }
}

/// Poll cadence: fast while the indexer is doing work or has errored,
/// slow when idle (so we still pick up CLI-driven `chan index` runs
/// in the background without hammering the server every second).
///
/// Single-file watcher reindexes are server-side visible for ~10ms
/// (`Reindexing` -> `Idle`). The transient cadence catches the
/// post-reindex idle within a fraction of a second so the pill clears
/// in real time; the full-build (multi-file) cadence stays slower
/// since those passes legitimately take seconds.
const FAST_POLL_MS = 1500;
const TRANSIENT_POLL_MS = 250;
const SLOW_POLL_MS = 10_000;

let indexPollTimer: ReturnType<typeof setTimeout> | null = null;
let graphReloadWhenReady = false;

/// The index states in which the graph route can answer gated (empty): a
/// recovery and a full build. A per-file reindex applies one file into the
/// live graph, the route keeps answering, and the shared graph's apply frames
/// refresh an ungated view, so a reindex that returns to idle reloads nothing.
function graphIndexUnavailable(state: IndexStatus["state"] | undefined): boolean {
  return state === "recovering" || state === "building";
}

/// Kick off the polling loop. Idempotent: calling it twice keeps a
/// single chain alive.
export function startIndexStatusPoller(): void {
  if (indexPollTimer) return;
  void pollIndexStatusOnce();
}

export function stopIndexStatusPoller(): void {
  if (indexPollTimer) {
    clearTimeout(indexPollTimer);
    indexPollTimer = null;
  }
  graphReloadWhenReady = false;
}

async function pollIndexStatusOnce(): Promise<void> {
  let nextDelay = SLOW_POLL_MS;
  try {
    const s = await api.indexStatus();
    const wasRebuilding = graphIndexUnavailable(indexStatus.value?.state);
    if (wasRebuilding || graphIndexUnavailable(s.state) || graphData.gated) {
      graphReloadWhenReady = true;
    }
    indexStatus.value = s;
    // A rebuild ends idle, or in error with the index left as it was; the
    // graph is fetched again either way, so what waits on it (a tab's
    // selection of a tag) lands or is dropped rather than waiting on an idle
    // that may not come. An error that is no rebuild's end reloads nothing.
    const settled = s.state === "idle" || (s.state === "error" && wasRebuilding);
    if (settled && graphReloadWhenReady) {
      graphReloadWhenReady = false;
      // The graph route can answer empty during recovery, even between
      // two idle polls; refresh a cached view marked gated as well.
      if (graphData.view !== null) void reloadGraph();
    }
    // Idle → slow poll. Single-file Reindexing → transient cadence
    // so the post-reindex idle is caught within ~250ms.
    // Multi-file Building → fast cadence (the pass takes seconds
    // and per-tick UI churn isn't useful). Error → fast cadence so
    // an operator-visible recovery surfaces quickly.
    if (s.state === "idle") nextDelay = SLOW_POLL_MS;
    else if (s.state === "reindexing") nextDelay = TRANSIENT_POLL_MS;
    else nextDelay = FAST_POLL_MS;
  } catch {
    // Server unreachable or 503 (search disabled): slow-poll. Don't
    // surface as a status-bar error; the pill itself shows "n/a".
    indexStatus.value = null;
    nextDelay = SLOW_POLL_MS;
  } finally {
    indexPollTimer = setTimeout(() => void pollIndexStatusOnce(), nextDelay);
  }
}

// ---- in-page prompt -----------------------------------------------------
//
// `window.prompt()` is not implemented by macOS WKWebView; Tauri silently
// drops it. We replace the few prompt-driven flows (new file / directory /
// rename) with a small in-page modal driven by this state. Same code path
// works in regular browsers too, so there's only one prompt UX to design.

type PromptState = {
  open: boolean;
  /// Bumped by every prompt, so the modal starts afresh for one asked over
  /// an open prompt, the same default or not.
  seq: number;
  title: string;
  defaultValue: string;
  resolve: ((value: string | null) => void) | null;
};

export const promptState = $state<PromptState>({
  open: false,
  seq: 0,
  title: "",
  defaultValue: "",
  resolve: null,
});

/// Show a single-input modal. Resolves with the user's text on OK or
/// `null` on Cancel / dismiss. Replaces `window.prompt`.
export function uiPrompt(
  title: string,
  defaultValue = "",
): Promise<string | null> {
  return new Promise((resolve) => {
    // If a prompt is already open, reject the previous one as cancelled.
    promptState.resolve?.(null);
    promptState.title = title;
    promptState.defaultValue = defaultValue;
    promptState.resolve = resolve;
    promptState.seq += 1;
    promptState.open = true;
  });
}

/// Called by the modal component on OK / Cancel.
export function resolvePrompt(value: string | null): void {
  const r = promptState.resolve;
  promptState.resolve = null;
  promptState.open = false;
  r?.(value);
}

// ---- in-page path prompt ------------------------------------------------
//
// Richer cousin of uiPrompt for typing relative paths: live directory
// autocomplete from the loaded tree, parent-creation hints, overwrite
// warnings, and client-side validation. Used by file create / move /
// rename. The plain uiPrompt stays around for label-only inputs.
//
// `kind` distinguishes the two entity classes the user can be naming:
// a file (default `.md` will be appended on submit if no extension) or
// a directory. The modal uses it to label the status row and to decide
// what the autocomplete should suggest.
//
// `mode` controls how an existing target at the typed path is treated:
//   - "create": existing target is a hard error (cannot overwrite via
//     create; the user should rename or pick a different name).
//   - "move":   existing target is a soft warning; the caller will
//     fire a separate uiConfirm before performing the destructive
//     action.

/// `"either"` lets the unified "New File or Directory" prompt accept
/// both shapes. The modal detects file-vs-dir from the path's trailing
/// slash: `foo/bar/` is a directory, `foo/bar` (or with an extension)
/// is a file.
export type PathPromptKind = "file" | "folder" | "either";
/// `attach` is the watcher-dialog mode: the user picks a path to
/// attach a long-running watcher to,
/// which is neither "create the entity" nor "move into it". The
/// modal status row treats an existing directory as a normal
/// attach (no overwrite warning) and a missing path as "create
/// + attach" (silent backend create). Absolute paths outside the
/// workspace root are first-class - watcher event files are infra
/// traffic, not user content, so the workspace sandbox doesn't apply.
/// `open` is the command-launcher Open dialog: the target rides
/// `POST /api/open` (cs open semantics), so an existing file or
/// directory is the normal case (opens), a missing path is disclosed
/// as "creates and opens", a `chan://graph?...` link bypasses path
/// validation (parseGraphLink judges it instead), and NO extension is
/// ever auto-appended (extensionless files must reach the server's
/// content sniff verbatim).
export type PathPromptMode = "create" | "move" | "attach" | "open";

type PathPromptState = {
  open: boolean;
  title: string;
  defaultValue: string;
  kind: PathPromptKind;
  mode: PathPromptMode;
  /// Set on "move": the path being renamed. The modal hides this from
  /// the autocomplete (no point suggesting "move to itself") and the
  /// "overwrites" check ignores it (renaming `a` → `a` is a no-op,
  /// not an overwrite).
  sourcePath: string | null;
  /// Optional caller-supplied validator run against the effective
  /// (post-extension-resolution) path. Returns a human-readable
  /// reason when the path should be rejected, or null when it's
  /// fine. The modal surfaces the reason in the red status row and
  /// disables Submit, so the user fixes the input in-place instead
  /// of bouncing through a status-bar error after the dialog
  /// closes. Used today by createFile to enforce the .md/.txt
  /// editable-text gate up front.
  validate: ((effectivePath: string) => string | null) | null;
  allowAbsolute: boolean;
  /// Optional informational line rendered above the input. Unlike the
  /// caller `validate` (which can reject), this never gates submit; it
  /// just explains an intent the path alone can't convey. Used by the
  /// save-from-draft flow to tell the user the WHOLE draft directory is
  /// being saved as a directory (the `folder` Dir-only mode), since the
  /// path field only shows the destination, not "the entire workspace
  /// moves here".
  notice: string | null;
  resolve: ((value: string | null) => void) | null;
};

export const pathPromptState = $state<PathPromptState>({
  open: false,
  title: "",
  defaultValue: "",
  kind: "file",
  mode: "create",
  sourcePath: null,
  validate: null,
  allowAbsolute: false,
  notice: null,
  resolve: null,
});

export function uiPathPrompt(opts: {
  title: string;
  defaultValue?: string;
  kind: PathPromptKind;
  mode: PathPromptMode;
  sourcePath?: string | null;
  validate?: (effectivePath: string) => string | null;
  allowAbsolute?: boolean;
  notice?: string | null;
}): Promise<string | null> {
  return new Promise((resolve) => {
    pathPromptState.resolve?.(null);
    pathPromptState.title = opts.title;
    pathPromptState.defaultValue = opts.defaultValue ?? "";
    pathPromptState.kind = opts.kind;
    pathPromptState.mode = opts.mode;
    pathPromptState.sourcePath = opts.sourcePath ?? null;
    pathPromptState.validate = opts.validate ?? null;
    pathPromptState.allowAbsolute = opts.allowAbsolute ?? false;
    pathPromptState.notice = opts.notice ?? null;
    pathPromptState.resolve = resolve;
    pathPromptState.open = true;
  });
}

export function resolvePathPrompt(value: string | null): void {
  const r = pathPromptState.resolve;
  pathPromptState.resolve = null;
  pathPromptState.validate = null;
  pathPromptState.allowAbsolute = false;
  pathPromptState.notice = null;
  pathPromptState.open = false;
  r?.(value);
}

/// File CRUD helpers shared by the sidebar header and the tree's
/// context menu / hover actions. They wrap the raw API with prompts,
/// confirmations, and a tree refresh, plus opening the new file in the
/// active pane on create. Surfacing one set of behaviors via several
/// affordances keeps the actions consistent regardless of which entry
/// point the user reaches for.

/// List what `backslashReason` reads from the tree to judge `path`: every
/// directory above the deepest name that holds a `\`, so the tree says
/// whether that name and each one that holds a `\` on the way to it is there.
/// A listing in flight is waited for. Answers the directory that could not be
/// listed, and null once the tree holds every listing or knows that a
/// directory on the way is not there.
async function listForBackslashRule(path: string): Promise<string | null> {
  const names = path.split("/");
  let deepest = 0;
  names.forEach((name, i) => {
    if (name.includes("\\")) deepest = i;
  });
  let acc = "";
  for (const name of names.slice(0, deepest)) {
    acc = acc ? `${acc}/${name}` : name;
    if (!tree.entries.some((e) => e.is_dir && e.path === acc)) return null;
    if (!(await treeDirListed(acc))) return acc;
  }
  return null;
}

/// The root a typed path is mapped against before the backslash rule judges
/// it: the workspace's as its server spells it, or `/` on the standalone
/// files surface, whose paths sit under the machine's root.
export function typedPathRoot(): string | null {
  return workspace.info?.root ?? filesContext.current?.rootDisplay ?? null;
}

/// Why a typed or dropped path may not be sent, by `backslashReason` read on
/// a tree that holds every listing the rule reads: the rule's refusal, or
/// that a directory it reads could not be listed. Null when the path may go,
/// which it may wherever the rule does not speak (`backslashRuleSubject`).
/// `source` is the entry a move is about; without one the path is sent to a
/// route that creates what is missing, as an open is.
export async function backslashRefusal(path: string, source: string | null = null): Promise<string | null> {
  const judged = backslashRuleSubject(path, typedPathRoot());
  if (judged === null) return null;
  const unlisted = await listForBackslashRule(judged);
  if (unlisted !== null) return `'${unlisted}' could not be listed`;
  return backslashReason(judged, { source, exists: (at) => tree.entries.some((e) => e.path === at) });
}

/// Perform a move from `path` -> `target`. Shared by rename (CLI-style
/// prompt), the editor's inline rename and drag-and-drop. No-ops if
/// source == target. An occupied target is refused by name:
/// `preflight_rename` in chan-workspace answers 409 for any destination that
/// already exists and is not the same file, so there is nothing to offer the
/// user beyond saying which path is taken. Refreshes the tree and re-keys
/// open tabs so in-memory state follows the rename without a refetch
/// round-trip.
///
/// A target that holds a `\` is held to `backslashReason`, the path prompt's
/// rule, before anything is sent: the server takes a `\` as a character of a
/// name on Unix, so nothing after this would refuse a name that gains one.
/// The rule passes a name that exists, so a move onto one is refused as
/// occupied, whatever the name holds.
///
/// `failed` opens each refusal's sentence but the two every caller words as
/// a move's: a rename says "rename failed", a drop "move failed".
///
/// The server runs the rename + link-rewrite pass synchronously. For a
/// single-file rename with few backlinks this is sub-100ms; for a
/// directory rename touching dozens of inbound references it can take a
/// few hundred ms. We show a "Moving..." status indicator after a 200ms
/// delay so a fast rename doesn't flash an indicator, but a slow one
/// still tells the user the UI hasn't frozen.
const MOVING_STATUS_DELAY_MS = 200;
async function performMove(
  path: string,
  target: string,
  action: "rename" | "move" = "rename",
  selection: BrowserSelectionState = activeBrowserSelection(),
): Promise<void> {
  if (target === path) return;
  const failed = `${action} failed`;
  const draftsReason =
    fileBrowserDraftsPathReason(path) ?? fileBrowserDraftsPathReason(target);
  if (draftsReason) {
    ui.status = `move failed: ${draftsReason}`;
    return;
  }
  const backslash = await backslashRefusal(target, path);
  if (backslash) {
    ui.status = `${failed}: ${backslash}`;
    return;
  }
  const existing = tree.entries.find((e) => e.path === target);
  if (existing) {
    if (existing.is_dir) {
      ui.status = `${failed}: '${target}' is an existing directory`;
      return;
    }
    ui.status = occupiedNameStatus("move failed", target);
    return;
  }
  let movingTimer: ReturnType<typeof setTimeout> | null = setTimeout(() => {
    ui.status = "Moving...";
    movingTimer = null;
  }, MOVING_STATUS_DELAY_MS);
  // Mark both endpoints so the watcher handler ignores echoes of
  // this rename while the move is in flight (see `movingPaths`).
  movingPaths.add(path);
  movingPaths.add(target);
  // The server's session at the path the file leaves says `removed` once the
  // rename is done, before this request is answered: until the tabs have
  // followed the answer, or its failure is heard, that word marks none of
  // them missing (`ownMoveIsOut`).
  ownMoveIsOut([path], true);
  try {
    const resp = await api.move(path, target);
    forgetLinkKinds();
    // The server made the move. A listing that fails from here leaves a stale
    // view, not a failed move, and must not be reported as one or keep the
    // tabs from following the file: `refreshTree` records its own failure in
    // `tree.error`, and the watcher refreshes again behind it.
    try {
      await refreshTree();
    } catch {
      // Read from `tree.error`, where refreshTree put it.
    }
    rekeyTabsForRename(path, target);
    // A word that the file went, heard from the path it left while the
    // move was on its way (a watcher event that slipped past `movingPaths`,
    // a read of that path), is not of the file the tab went with. A load's
    // error is the tab's own and stays (`clearMovedTabMissing`).
    for (const { tabId } of tabsForPath(target)) {
      clearMovedTabMissing(tabId);
    }
    revealAndSelect(target, selection);
    // Nudge open tabs to re-check their underlying file. Server-side
    // self_writes dedupe suppresses the watcher echo for our own
    // rewrites, so without this bump a tab pointing at a rewritten
    // source would keep its stale buffer until the next save (which
    // would then surface as a CAS conflict).
    if (resp.rewritten.length > 0) {
      ui.lastWatch = Date.now();
    }
    const linkBits: string[] = [];
    if (resp.rewritten.length > 0) {
      linkBits.push(
        `${resp.rewritten.length} link${resp.rewritten.length === 1 ? "" : "s"} updated`,
      );
    }
    if (resp.conflicts.length > 0) {
      linkBits.push(conflictSummary(resp.conflicts));
    }
    // Route the success message through the transient helper so
    // it auto-dismisses. Error path stays persistent so the user
    // notices failures.
    const moveMsg =
      linkBits.length > 0
        ? `Moved '${target}' (${linkBits.join(", ")})`
        : null;
    if (moveMsg) {
      setTransientStatus(moveMsg);
    } else {
      // No link updates worth surfacing - clear any prior
      // status so the user isn't left looking at "Moving...".
      ui.status = null;
    }
  } catch (e) {
    ui.status =
      reportUncertainOutcome(action, e, settleChanged) ?? `${failed}: ${(e as Error).message}`;
  } finally {
    if (movingTimer) clearTimeout(movingTimer);
    if (ui.status === "Moving...") ui.status = null;
    movingPaths.delete(path);
    movingPaths.delete(target);
    ownMoveIsOut([path], false);
  }
}

/// How many paths a notice names before it starts counting. These lists come
/// from the server and have no bound, while `ui.status` is one line, so a
/// notice says how many there are, shows enough to start looking, and counts
/// the rest. Three is what fits beside the count without pushing the scale off
/// the end of the line.
const NAMED_IN_NOTICE = 3;

/// One sentence for a server-shaped list: the count leads because it is the
/// scale, the first few paths follow because they are where to go and look.
function boundedNotice(lead: string, items: string[]): string {
  const shown = items.slice(0, NAMED_IN_NOTICE);
  const rest = items.length - shown.length;
  return `${lead}: ${shown.join(", ")}${rest > 0 ? `, and ${rest} more` : ""}`;
}

/// The link rewrites a move could not apply, the same for one file and many.
function conflictSummary(conflicts: string[]): string {
  return boundedNotice(
    `${conflicts.length} link conflict${conflicts.length === 1 ? "" : "s"}`,
    conflicts,
  );
}

/// One sentence for a destination name that is already taken, so every
/// gesture that can hit one says the same thing. A move onto an occupied name
/// is refused rather than confirmed: `preflight_rename` in chan-workspace
/// answers 409 for it, and the transfer route would resolve it to a " copy"
/// suffix, so offering to overwrite offers something the product never does.
function occupiedNameStatus(label: string, target: string): string {
  return `${label}: '${target}' already exists`;
}

/// Where `source` lands when it is moved or copied into `destDir`.
function transferLandingPath(source: string, destDir: string): string {
  const base = basename(source);
  return destDir === "" ? base : `${destDir}/${base}`;
}

/// Move or copy many entries into `destDir` through the transfer route, with
/// everything a single move does around it.
///
/// The route resolves a name collision to a " copy" suffix and reports the
/// link-rewrite conflicts it could not apply. A move must not let it do the
/// first silently, so an occupied landing name is refused here by name, and it
/// must never drop the second, so whatever comes back in `conflicts` is named
/// to the user. A copy keeps the suffix: duplicating beside the original is
/// what a copy is for.
///
/// The collision check is only as good as what it can see, and `tree.entries`
/// holds only directories that were listed, so the destination's listing is
/// loaded first. A destination that cannot be listed is its own refusal: the
/// alternative is treating "unknown" as "free" and moving into it blind.
async function performTransferInto(
  op: TransferOp,
  sources: string[],
  destDir: string,
  action: "paste" | "move",
): Promise<string[]> {
  if (sources.length === 0) return [];
  const label = `${action} failed`;
  const draftsReason =
    fileBrowserDraftsPathReason(destDir) ??
    sources.map((s) => fileBrowserDraftsPathReason(s)).find((r) => r !== null) ??
    null;
  if (draftsReason) {
    ui.status = `${label}: ${draftsReason}`;
    return [];
  }
  // Refusing here saves a round trip when the collision is already visible,
  // and it is only that. `tree.entries` is a cache: `loadTreeDir` returns at
  // once when a listing is loaded or in flight, so it can be stale or absent
  // when this runs, and a listing read before the transfer could not speak for
  // the moment of the transfer anyway. The response below is the authority.
  if (op === "move") {
    try {
      await loadTreeDir(destDir);
    } catch (e) {
      ui.status = `${label}: cannot list '${destDir}': ${(e as Error).message}`;
      return [];
    }
    // A source already sitting in the destination is a no-op the server skips,
    // not a name taken by something else. The drop gesture never reaches this
    // because `isInvalidDrop` filters it out, but a paste resolves a file
    // selection to its own parent, so cutting and pasting without moving the
    // selection arrives here and would otherwise collide with itself.
    const occupied = sources
      .filter((source) => parentDir(source) !== destDir)
      .map((source) => transferLandingPath(source, destDir))
      .find((landing) => tree.entries.some((e) => e.path === landing));
    if (occupied) {
      ui.status = occupiedNameStatus(label, occupied);
      return [];
    }
  }
  // A transfer can publish its rename before the response and root relist.
  // Keep source tabs out of missing-file checks until they follow the move.
  const movingSources = op === "move"
    ? sources.filter((source) => parentDir(source) !== destDir)
    : [];
  for (const source of movingSources) movingPaths.add(source);
  ownMoveIsOut(movingSources, true);
  try {
    let resp: TransferResponse;
    try {
      resp = await api.fsTransfer(op, sources, destDir);
    } catch (err) {
      ui.status =
        reportUncertainOutcome(action, err, settleChanged) ?? `${label}: ${(err as Error).message}`;
      return [];
    }
    // A transfer frame may miss this window while its socket is down, and
    // a pill may name a path the transfer vacated or filled.
    if (resp.moved.length > 0) forgetLinkKinds();
    // The entries have moved. Anything that fails from here leaves a stale
    // view, not a failed move, and must not be reported as one: `refreshTree`
    // records its own failure in `tree.error` for the tree to render, and the
    // watcher refreshes again behind it.
    try {
      await refreshTree();
    } catch {
      // Read from `tree.error`, where refreshTree put it.
    }
    if (op === "move") {
      for (const { from, to } of resp.moved) {
        rekeyTabsForRename(from, to);
        for (const { tabId } of tabsForPath(to)) clearMovedTabMissing(tabId);
      }
    }
    // What the server did that the caller did not ask for. `moved[].to` is the
    // final destination after collision suffixing, so a `to` that is not the
    // landing path requested is a name that was taken and resolved; the user
    // asked for a move and got one under a different name, which they are told.
    // A copy is left out of that on purpose: landing beside the original under a
    // suffix is what a copy is for. `skipped` is a source the server did not
    // move at all, a no-op into its own parent or a path that escaped the
    // workspace, and the two are one field on the wire, so it is named rather
    // than explained.
    const notices: string[] = [];
    if (op === "move") {
      const resolved = resp.moved.filter(
        ({ from, to }) => to !== transferLandingPath(from, destDir),
      );
      if (resolved.length > 0) {
        notices.push(
          boundedNotice(
            `${resolved.length} name${resolved.length === 1 ? "" : "s"} already taken`,
            resolved.map(
              ({ from, to }) => `${transferLandingPath(from, destDir)} landed as ${to}`,
            ),
          ),
        );
      }
    }
    if (resp.skipped.length > 0) {
      notices.push(
        boundedNotice(
          `${resp.skipped.length} not moved`,
          resp.skipped,
        ),
      );
    }
    if (resp.conflicts.length > 0) notices.push(conflictSummary(resp.conflicts));
    ui.status = notices.length > 0 ? notices.join("; ") : null;
    return resp.moved.map((m) => m.to);
  } finally {
    for (const source of movingSources) movingPaths.delete(source);
    ownMoveIsOut(movingSources, false);
  }
}

function uploadCancelledError(): Error {
  const err = new Error("upload cancelled");
  err.name = "AbortError";
  return err;
}

/// Run `landed` when an aborted upload's cancel reached the server only after
/// its writer had published, so the file the cancel meant to stop landed, and
/// `maybeLanded` when the server found no request to cancel: the abort's own
/// close ended the request before its writer published, or the cancel arrived
/// after the request had finished, and the answer does not say which. Either
/// answer arrives after the abort has already shown the cancel.
function whenCancelLost(
  error: unknown,
  landed: () => Promise<void>,
  maybeLanded: () => Promise<void> = async () => {},
): void {
  if (!(error instanceof UploadAbortError) || !error.cancelOutcome) return;
  void error.cancelOutcome
    .then((answer) => {
      if (answer === "not_cancellable") return landed();
      if (answer === "not_found") return maybeLanded();
      return undefined;
    })
    .catch(() => {});
}

function uploadLeafName(name: string): string {
  return name.trim().split(/[\\/]/).pop()?.trim() ?? "";
}

function uploadTargetPath(dir: string, name: string): string {
  const leaf = uploadLeafName(name);
  return dir ? `${dir}/${leaf}` : leaf;
}

function downloadFilename(path: string, isDir: boolean): string {
  const name = path.split("/").filter(Boolean).pop() || "download";
  return isDir ? `${name}.tar` : name;
}

function uploadNameReason(name: string): string | null {
  const leaf = uploadLeafName(name);
  if (!leaf) return "file has no name";
  if (leaf === "." || leaf === "..") return "file name is not allowed";
  return null;
}

/// Whether `path` is a directory in the loaded tree: its own entry says so, or
/// an entry sits under it.
function isTreeDirectory(path: string): boolean {
  const prefix = `${path}/`;
  return tree.entries.some((e) => (e.path === path && e.is_dir) || e.path.startsWith(prefix));
}

/// `paths` ordered so every path comes before the directories that hold it
/// (deepest first; the sort is stable, so paths at one depth keep their order).
function deepestFirst(paths: readonly string[]): string[] {
  const depth = (path: string) => path.split("/").length;
  return [...paths].sort((a, b) => depth(b) - depth(a));
}

/// After a delete: refresh the tree (and the workspace summary where there is
/// one), and close every file tab showing a deleted path or a path under one.
/// The tabs close even when the refresh fails, since the paths are gone
/// either way; the refresh's error is thrown after.
async function settleDeleted(paths: readonly string[]): Promise<void> {
  forgetLinkKinds();
  try {
    await Promise.all(
      windowCaps.workspace
        ? [refreshTree(), refreshWorkspace()]
        : [refreshTree()],
    );
  } finally {
    const underDeleted = (p: string) =>
      paths.some((path) => p === path || p.startsWith(`${path}/`));
    // Snapshot (paneId, tabId) pairs to close BEFORE mutating
    // layout, since closeTab may collapse the pane mid-iteration.
    const toClose: Array<[string, string]> = [];
    for (const node of Object.values(layout.nodes)) {
      if (node.kind !== "leaf") continue;
      for (const t of allPaneTabs(node)) {
        if (t.kind !== "file") continue;
        if (underDeleted(t.path)) {
          toClose.push([node.id, t.id]);
        }
      }
    }
    // The file is gone, which is what a draft's reopen has to know: it mints
    // a new draft rather than open the deleted path.
    for (const [paneId, tabId] of toClose) {
      await closeTab(paneId, tabId, { force: true, file: "gone" });
    }
  }
}

export const fileOps = {
  downloadPath(path: string, isDir: boolean, root?: TransferRoot): void {
    const link = document.createElement("a");
    link.href = api.downloadUrl(path, root);
    link.download = downloadFilename(path, isDir);
    link.rel = "noopener";
    link.style.display = "none";
    document.body.appendChild(link);
    link.click();
    link.remove();
  },
  /// Inspector Download action. In the browser the native download
  /// manager handles progress + the Downloads folder + reveal, so we
  /// keep the `<a download>` path, which a phone app's WebView hands to
  /// the app. chan-desktop's webview has no such
  /// manager, so on desktop we route through `runDesktopDownload`
  /// (api/desktop.ts): Rust streams the authenticated response to the
  /// Downloads folder while the SPA polls bounded native progress,
  /// driving the transfer bubble (the single download surface).
  /// Fire-and-forget: the transfer model carries progress / error /
  /// savedPath so callers don't await.
  downloadPathWithProgress(path: string, isDir: boolean, root?: TransferRoot): void {
    if (hostRunsTransfer("download_file_native")) {
      const url = new URL(
        api.downloadUrl(path, root),
        window.location.href,
      ).toString();
      // Pass the source so an interrupted download (window reload) can offer
      // Retry from the transfer bubble, under the same root.
      void runDesktopDownload(url, downloadFilename(path, isDir), {
        path,
        isDir,
        root,
      }).catch(() => {});
      return;
    }
    this.downloadPath(path, isDir, root);
  },
  /// The Retry a reload rebuilds for an interrupted or failed download: it
  /// asks for the recorded source again, under the root it was started with.
  downloadRetry(source: TransferSource): () => void {
    return () => fileOps.downloadPathWithProgress(source.path, source.isDir, source.root);
  },
  async replaceFileAt(targetPath: string, picked: File): Promise<void> {
    const selection = activeBrowserSelection();
    const draftsReason = fileBrowserDraftsPathReason(targetPath);
    if (draftsReason) {
      ui.status = `upload failed: ${draftsReason}`;
      ui.statusKind = "persistent";
      return;
    }
    const activeAbort = new AbortController();
    const cancel = (): void => activeAbort.abort();
    // The replace drives the transfer bubble (the single transfer surface)
    // the same way a new upload does; the bubble row is keyed to the file
    // being replaced.
    const xferId = beginTransfer({
      kind: "upload",
      filename: targetPath.split("/").pop() || targetPath,
      cancel,
    });
    try {
      if (!(await waitForTransferSlot(xferId))) return;
      await api.replaceFile(picked, targetPath, {
        signal: activeAbort.signal,
        transferId: xferId,
        onProgress: (progress) => {
          const loaded = Math.min(Math.max(progress.loaded, 0), picked.size);
          setTransferProgress(xferId, picked.size > 0 ? Math.min(1, loaded / picked.size) : 1);
        },
      });
      await refreshTreeForPath(targetPath);
      const ends = await refreshReplacedTabs(targetPath);
      finishTransfer(xferId);
      revealAndSelect(targetPath, selection);
      setTransientStatus(replacedStatus(targetPath, ends));
    } catch (e) {
      if ((e as Error).name === "AbortError") {
        cancelTransfer(xferId);
        setTransientStatus("Upload cancelled");
        whenCancelLost(e, async () => {
          await refreshTreeForPath(targetPath);
          const ends = await refreshReplacedTabs(targetPath);
          transferFinishedBeforeCancel(xferId, targetPath.split("/").pop() || targetPath, true);
          setTransientStatus(replacedStatus(targetPath, ends, ": it finished before the cancel"));
        });
      } else {
        failTransfer(xferId, (e as Error).message);
        ui.status = `upload failed: ${(e as Error).message}`;
        ui.statusKind = "persistent";
      }
    }
  },
  async uploadFilesTo(
    destDir: string,
    dropped: FileList | File[],
    root?: TransferRoot,
  ): Promise<void> {
    const selection = activeBrowserSelection();
    const files = Array.from(dropped);
    if (files.length === 0) return;
    const seen = new Set<string>();
    for (const file of files) {
      const reason = uploadNameReason(file.name);
      if (reason) {
        ui.status = `upload failed: ${reason}`;
        ui.statusKind = "persistent";
        return;
      }
      const target = uploadTargetPath(destDir, file.name);
      const draftsReason = root === "filesystem" ? null : fileBrowserDraftsPathReason(target);
      if (draftsReason) {
        ui.status = `upload failed: ${draftsReason}`;
        ui.statusKind = "persistent";
        return;
      }
      if (
        seen.has(target) ||
        (root !== "filesystem" && tree.entries.some((entry) => entry.path === target))
      ) {
        ui.status = `upload failed: '${target}' already exists`;
        ui.statusKind = "persistent";
        return;
      }
      seen.add(target);
    }

    let cancelRequested = false;
    let activeAbort: AbortController | null = null;
    const totalBytes = files.reduce((sum, file) => sum + file.size, 0);
    let completedBytes = 0;
    const cancel = (): void => {
      cancelRequested = true;
      activeAbort?.abort();
    };
    // The transfer bubble (the single transfer surface) carries one aggregate
    // row for this upload op.
    const transferLabel = uploadTransferName(files[0]!.name, files.length);
    const xferId = beginTransfer({ kind: "upload", filename: transferLabel, cancel });
    const reportProgress = (file: File, loaded: number): void => {
      const currentLoaded = Math.min(Math.max(loaded, 0), file.size);
      const frac =
        totalBytes > 0 ? Math.min(1, (completedBytes + currentLoaded) / totalBytes) : 1;
      setTransferProgress(xferId, frac);
    };

    const uploaded: string[] = [];
    // The file whose request is in flight, so a cancel the server answers too
    // late for can name the file that landed.
    let inFlight: { file: File; index: number } | null = null;
    // The upload lists its destination once, when it ends with a file landed:
    // done, failed or cancelled. The watch relists show its rows meanwhile.
    const listLanded = async (): Promise<void> => {
      if (uploaded.length > 0 && uploadShowsInTree(root)) {
        await refreshTreeForPath(uploaded[uploaded.length - 1]!);
      }
    };
    try {
      if (!(await waitForTransferSlot(xferId))) return;
      for (let i = 0; i < files.length; i++) {
        if (cancelRequested) throw uploadCancelledError();
        const file = files[i]!;
        activeAbort = new AbortController();
        inFlight = { file, index: i };
        reportProgress(file, 0);
        const result = await api.uploadFile(file, destDir, {
          signal: activeAbort.signal,
          transferId: xferId,
          root,
          onProgress: (progress) => reportProgress(file, progress.loaded),
        });
        activeAbort = null;
        inFlight = null;
        // A request that answered landed its file, a cancel asked meanwhile
        // included.
        completedBytes += file.size;
        uploaded.push(result.path);
        if (cancelRequested) throw uploadCancelledError();
      }
      await listLanded();
      finishTransfer(xferId);
      if (uploaded.length > 0) {
        forgetLinkKinds();
        if (uploadShowsInTree(root)) {
          revealAndSelect(uploaded[uploaded.length - 1]!, selection);
        }
        setTransientStatus(
          uploaded.length === 1
            ? `Uploaded '${uploaded[0]}'`
            : `Uploaded ${uploaded.length} files`,
        );
      }
    } catch (e) {
      await listLanded();
      if ((e as Error).name === "AbortError") {
        cancelTransfer(xferId);
        setTransientStatus("Upload cancelled");
        const lost = inFlight;
        if (lost) {
          whenCancelLost(
            e,
            async () => {
              const landed = uploadTargetPath(destDir, lost.file.name);
              uploaded.push(landed);
              await listLanded();
              forgetLinkKinds();
              transferFinishedBeforeCancel(xferId, lost.file.name, lost.index === files.length - 1);
              setTransientStatus(`Uploaded '${landed}': it finished before the cancel`);
            },
            async () => {
              // The file may have landed, and the abort's listing, which needs
              // a file that answered, did not run: the one listing is made here.
              if (uploaded.length === 0 && uploadShowsInTree(root)) {
                await refreshTreeAtOrAbove(destDir);
              }
            },
          );
        }
      } else {
        failTransfer(xferId, (e as Error).message);
        ui.status = `upload failed: ${(e as Error).message}`;
        ui.statusKind = "persistent";
      }
    } finally {
      activeAbort = null;
    }
  },
  async createFile(parentPath: string): Promise<void> {
    // Start directly on a concrete editable target. The modal
    // selects only the stem, so typing replaces "untitled" while
    // Enter accepts the proposed Markdown file immediately.
    const defaultValue = proposeDefaultFilename(parentPath);
    const name = await uiPathPrompt({
      title: "new file (relative path; .md added if no extension)",
      defaultValue,
      kind: "file",
      mode: "create",
      // Enforce the editable-text gate inline. The modal calls this
      // against the effective path (post `.md` auto-append) so a
      // user who types `foo.foo` sees the rejection in the dialog
      // and can correct it, instead of submitting and getting a
      // status-bar error after the prompt closes.
      validate: (path) =>
        fileBrowserDraftsPathReason(path) ??
        (isEditableText(path)
          ? null
          : `'${path}' is not an editable text file`),
    });
    if (!name) return;
    // The modal already validated against `isEditableText`, but
    // appendDefaultMd is idempotent and the cost is trivial; keep it
    // here as a defensive backstop in case any caller bypasses the
    // modal validator in the future.
    const path = appendDefaultMd(name);
    try {
      await api.create(path, false, "");
      await settleCreated();
      await openInActivePane(path, { landAtTop: true });
    } catch (e) {
      ui.status =
        reportUncertainOutcome("create", e, settleCreated) ??
        `create failed: ${(e as Error).message}`;
    }
  },
  async createDir(parentPath: string): Promise<void> {
    const selection = activeBrowserSelection();
    const defaultValue = parentPath ? `${parentPath}/` : "";
    const path = await uiPathPrompt({
      title: "new directory",
      defaultValue,
      kind: "folder",
      mode: "create",
      validate: fileBrowserDraftsPathReason,
    });
    if (!path) return;
    try {
      await api.create(path, true);
      await settleCreated();
      // Directory creation leaves the user inside the file browser
      // (unlike file creation, which jumps straight into an editor
      // tab), so reveal the new directory and select it. Expands every
      // ancestor along the way so a `a/b/new-directory` create lands
      // visible even if `a` and `b` were collapsed.
      revealAndSelect(path, selection);
    } catch (e) {
      ui.status =
        reportUncertainOutcome("create", e, settleCreated) ??
        `create failed: ${(e as Error).message}`;
    }
  },
  /// Unified "New File or Directory" dialog. Opens a single
  /// PathPromptModal with `kind: "either"`; the user types a path
  /// ending in `/` for a directory or without the trailing slash for a
  /// file. On submit, dispatches to the API + UI flow that matches the
  /// detected kind: directories get `revealAndSelect`'d; files get
  /// `.md` auto-appended + opened in the active pane. The dialog owns
  /// kind detection via `effectiveKind`; this caller re-detects on the
  /// resolved path so the dispatch matches what the modal validated.
  async createFileOrDir(parentPath: string): Promise<void> {
    const selection = activeBrowserSelection();
    const defaultValue = parentPath ? `${parentPath}/` : "";
    const next = await uiPathPrompt({
      title: "new file or directory (trailing / = directory)",
      defaultValue,
      kind: "either",
      mode: "create",
      // Mirror createFile's editable-text gate for the file branch so an
      // unknown extension (e.g. `foo.zzz`) is rejected inline instead of
      // round-tripping to a server 415 that then sticks in the status bar.
      // A directory target keeps its trailing slash and is always allowed.
      validate: (path) =>
        fileBrowserDraftsPathReason(path) ??
        (path.endsWith("/") || isEditableText(path)
          ? null
          : `'${path}' is not an editable text file`),
    });
    if (!next) return;
    const isDir = next.endsWith("/");
    if (isDir) {
      try {
        await api.create(next, true);
        await settleCreated();
        revealAndSelect(next, selection);
      } catch (e) {
        ui.status =
          reportUncertainOutcome("create", e, settleCreated) ??
          `create failed: ${(e as Error).message}`;
      }
      return;
    }
    // File branch: apply the same `.md` auto-append + editable-
    // text gate as `createFile` for consistency. The modal's
    // resolved value already includes the suffix (it was
    // validated there), so this is just an idempotent backstop.
    const path = appendDefaultMd(next);
    try {
      await api.create(path, false, "");
      await settleCreated();
      revealAndSelect(path, selection);
      await openInActivePane(path, { landAtTop: true });
    } catch (e) {
      ui.status =
        reportUncertainOutcome("create", e, settleCreated) ??
        `create failed: ${(e as Error).message}`;
    }
  },
  /// Rename or move a file / directory. `isDir` toggles the
  /// extension-preservation step: for files, if the user drops the
  /// existing extension during the prompt (typed `note` instead of
  /// `note.md`), put it back so the resulting path still routes
  /// through the editor's text gate. Directories don't have
  /// extensions so the input is taken verbatim.
  ///
  /// If the resolved target collides with an existing file, we
  /// stop for a uiConfirm before issuing the move. Existing directory
  /// targets are refused because chan-workspace will not replace them.
  /// The PathPrompt modal already shows a warning row, but the user
  /// might commit past it on Enter, so the confirm dialog is the
  /// second gate before any destructive overwrite.
  async rename(path: string, isDir = false): Promise<void> {
    const selection = activeBrowserSelection();
    const next = await uiPathPrompt({
      title: "new path",
      defaultValue: path,
      kind: isDir ? "folder" : "file",
      mode: "move",
      sourcePath: path,
    });
    if (!next || next === path) return;
    const target = isDir ? next : preserveExtension(path, next);
    await performMove(path, target, "rename", selection);
  },
  /// Move a file or directory to a new path without prompting. Used
  /// by drag-and-drop in the file browser. Same file overwrite
  /// confirm and post-move bookkeeping as rename.
  async moveTo(from: string, to: string): Promise<void> {
    await performMove(from, to, "move");
  },
  /// Multi-entry drop target. One atomic transfer for the whole set, with the
  /// drafts refusal, the occupied-name refusal, the tab re-key and the
  /// conflict report a single move runs. Returns where the entries landed so
  /// the caller can select them.
  async moveManyTo(sources: string[], destDir: string): Promise<string[]> {
    return await performTransferInto("move", sources, destDir, "move");
  },
  /// Inline-rename entry point for the FileEditorTab's header-band UX.
  /// Same `performMove` machinery (occupied-name refusal, link rewrite, tab
  /// rekey, watcher suppression) as `rename` above; just bypasses the
  /// modal so the header band can drive the input directly. Preserves
  /// the source extension when `next` lacks one.
  async renameInPlace(path: string, next: string, isDir = false): Promise<void> {
    const trimmed = next.trim();
    if (!trimmed || trimmed === path) return;
    const target = isDir ? trimmed : preserveExtension(path, trimmed);
    await performMove(path, target);
  },
  /// Delete a file (or directory) from the workspace.
  ///
  /// Closes any open tabs pointing at the deleted path (or paths
  /// under it, for directory deletes).
  ///
  /// Prompts via uiConfirm with destructive styling. For directories
  /// the message includes the descendant count so the user sees the
  /// blast radius before confirming. Resolves true once the path is
  /// deleted.
  async remove(path: string, isDir = false): Promise<boolean> {
    const name = basename(path);
    let message: string;
    if (isDir) {
      const prefix = `${path}/`;
      const descendants = tree.entries.filter((e) =>
        e.path.startsWith(prefix),
      ).length;
      message =
        descendants === 0
          ? `Delete directory "${name}"?`
          : `Delete directory "${name}" and its ${descendants} item${descendants === 1 ? "" : "s"}?`;
    } else {
      message = `Delete "${name}"?`;
    }
    // Without a workspace there is no trash behind a delete: say so, and
    // never imply a recoverable remove.
    if (!windowCaps.workspace) {
      message = `Permanently delete "${name}"? This cannot be undone.`;
    }
    const ok = await uiConfirm({
      title: windowCaps.workspace ? "Delete" : "Permanently delete",
      message,
      confirmLabel: "Delete",
      destructive: true,
    });
    if (!ok) return false;
    try {
      await api.remove(path);
    } catch (e) {
      ui.status =
        reportUncertainOutcome("delete", e, settleChanged) ??
        `delete failed: ${(e as Error).message}`;
      return false;
    }
    // Drop the persisted caret for the deleted file (and its descendants on
    // a directory delete) so a later file reusing the path never restores a
    // ghost position.
    clearCaretsUnder(path);
    try {
      await settleDeleted([path]);
    } catch (e) {
      ui.status = `deleted "${name}"; refresh failed: ${(e as Error).message}`;
    }
    return true;
  },
  /// Delete a multi-selection behind one confirm that names the count. In a
  /// workspace each delete moves a whole subtree to the trash, so a path under
  /// a selected directory goes with the directory rather than on its own, and
  /// a single path left is `remove`, with the confirm that names it. Without
  /// a workspace the route deletes only a file or an empty directory, so every
  /// selected path is a target, deleted deepest first: a directory selected
  /// with all its contents empties and then goes, and one that still holds an
  /// unselected path is refused. A refused delete does not stop the rest: the
  /// status line says how many went and names the first refusal, by the
  /// server's sentence alone when that sentence names the path (a directory
  /// that is not empty, a protected path), and the selection keeps the paths
  /// that were refused, less any the server no longer has. A delete of every
  /// path clears the selection.
  async removeSelection(paths: readonly string[]): Promise<void> {
    const selection = activeBrowserSelection();
    const unique = [...new Set(paths)];
    const targets = windowCaps.workspace
      ? unique.filter((p) => !unique.some((q) => p.startsWith(`${q}/`)))
      : deepestFirst(unique);
    if (targets.length === 0) return;
    if (targets.length === 1) {
      const path = targets[0]!;
      if (await this.remove(path, isTreeDirectory(path))) fbClearSelection(selection);
      return;
    }
    const dirs = targets.filter(isTreeDirectory).length;
    const count =
      dirs === 0
        ? `${targets.length} files`
        : `${targets.length} items, including ${dirs === 1 ? "1 directory" : `${dirs} directories`}`;
    // Only a workspace delete takes a directory's contents with it.
    const what =
      windowCaps.workspace && dirs > 0
        ? `${count} and everything in ${dirs === 1 ? "it" : "them"}`
        : count;
    const ok = await uiConfirm({
      title: windowCaps.workspace ? "Delete" : "Permanently delete",
      message: windowCaps.workspace
        ? `Delete ${what}?`
        : `Permanently delete ${what}? This cannot be undone.`,
      confirmLabel: "Delete",
      destructive: true,
    });
    if (!ok) return;
    const deleted: string[] = [];
    const refused: Array<{ path: string; reason: string; gone: boolean }> = [];
    let uncertain = false;
    for (const path of targets) {
      try {
        await api.remove(path);
        clearCaretsUnder(path);
        deleted.push(path);
      } catch (e) {
        // A delete with no answer may have landed: it stays selected and
        // named, as a refusal does, and the tree is listed again below.
        if (isUncertainOutcome(e)) {
          uncertain = true;
          refused.push({ path, reason: `${path}: ${uncertainOutcomeText("delete", e)}`, gone: false });
          continue;
        }
        const gone = e instanceof ApiError && e.status === 404;
        // The sentence of either no-workspace conflict names the path itself.
        const code = e instanceof ApiError && e.status === 409 ? apiErrorCode(e) : null;
        const namesPath = code === "directory_not_empty" || code === "protected_path";
        const sentence = (e as Error).message;
        refused.push({ path, reason: namesPath ? sentence : `${path}: ${sentence}`, gone });
      }
    }
    // A path the server no longer has is not left selected: it is not in
    // the tree either.
    const kept = refused.filter((r) => !r.gone).map((r) => r.path);
    if (kept.length === 0) fbClearSelection(selection);
    else fbSelectSet(kept, undefined, selection);
    let refreshError: string | null = null;
    try {
      if (deleted.length > 0) await settleDeleted(deleted);
      else if (uncertain) await settleChanged();
    } catch (e) {
      refreshError = (e as Error).message;
    }
    // A full delete followed by a good refresh needs no status line.
    const first = refused[0];
    if (!first && refreshError === null) return;
    const outcome = first
      ? `deleted ${deleted.length} of ${targets.length}; ${first.reason}`
      : `deleted ${deleted.length}`;
    ui.status = refreshError === null ? outcome : `${outcome}; refresh failed: ${refreshError}`;
  },
  /// Duplicate a file in-place. Reads the source via the API so any
  /// unsaved buffer in the open tab is intentionally ignored - the
  /// duplicate mirrors what's on disk, not what's in the editor.
  /// Resolves the next free `name-copy.ext`, `name-copy-2.ext`, ...
  /// under the same directory, creates the file, refreshes the tree,
  /// and opens the new tab next to the source.
  async duplicateFile(path: string): Promise<void> {
    const selection = activeBrowserSelection();
    try {
      const src = await api.read(path);
      const target = nextDuplicateName(path);
      await api.create(target, false, src.content);
      await settleCreated();
      await openInActivePane(target, { landAtTop: true });
      revealAndSelect(target, selection);
    } catch (e) {
      ui.status =
        reportUncertainOutcome("duplicate", e, settleCreated) ??
        `duplicate failed: ${(e as Error).message}`;
    }
  },
};

/// What follows a create of this window's own: every link pill asks its kind
/// again, since the new path may be what one of them names, and the tree is
/// brought up to date.
async function settleCreated(): Promise<void> {
  forgetLinkKinds();
  await refreshTree();
}

/// What follows a move or a delete of this window's own that got no answer:
/// the change may have landed, so every link pill asks its kind again and the
/// tree is listed; the watch frame that announces a landed change lists it
/// again.
async function settleChanged(): Promise<void> {
  forgetLinkKinds();
  await refreshTree();
}

/// Compute the next available "name-copy{,-N}.ext" sibling for
/// `path`. Looks at the current tree to avoid collisions; the
/// server still owns the final word (a concurrent create elsewhere
/// could race), and the create call will surface that error.
function nextDuplicateName(path: string): string {
  const slash = path.lastIndexOf("/");
  const dir = slash < 0 ? "" : path.slice(0, slash + 1);
  const base = slash < 0 ? path : path.slice(slash + 1);
  const dot = base.lastIndexOf(".");
  const stem = dot > 0 ? base.slice(0, dot) : base;
  const ext = dot > 0 ? base.slice(dot) : "";
  const has = (p: string): boolean => tree.entries.some((e) => e.path === p);
  let candidate = `${dir}${stem}-copy${ext}`;
  if (!has(candidate)) return candidate;
  for (let n = 2; n < 1000; n++) {
    candidate = `${dir}${stem}-copy-${n}${ext}`;
    if (!has(candidate)) return candidate;
  }
  // Fall through with a timestamp suffix to break the unlikely tie.
  return `${dir}${stem}-copy-${Date.now()}${ext}`;
}
